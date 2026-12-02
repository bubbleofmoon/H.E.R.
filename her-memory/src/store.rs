//! Reader-bound access to the memory database. ACL scope, the private rule and owner authority are
//! applied here; callers name a conversation, never an `is_owner` flag.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use super::{Hit, MemoryInput, Provenance, UpsertOutcome};

pub struct MemoryStore {
    conn: Connection,
    owner: Option<String>,
    has_provenance: bool,
    _guard: Option<Box<dyn std::any::Any + Send>>,
}

/// One conversation's view: search, write, forget and index see only what it may read.
pub struct Reader<'a> {
    pub(super) conn: &'a Connection,
    pub(super) key: String,
    pub(super) is_owner: bool,
    pub(super) has_provenance: bool,
}

/// ACL and archive administration, for callers that authorized first.
pub struct Admin<'a> {
    conn: &'a Connection,
    has_provenance: bool,
}

/// A memory a conversation writes; its owner is always the reader's conversation.
pub struct NewMemory<'a> {
    pub owner_type: &'a str,
    /// `None`: `private` for a private conversation, otherwise `group`.
    pub scope: Option<&'a str>,
    pub kind: &'a str,
    pub subject: Option<&'a str>,
    pub content: &'a str,
    pub tags: Option<&'a str>,
    pub source: &'a str,
    pub importance: f64,
}

/// A verbatim incoming message resolved by the bridge in the reader's own conversation.
pub struct VerifiedMessage<'a> {
    pub id: &'a str,
    pub text: &'a str,
    pub author_id: &'a str,
    pub position: (i64, i64),
}

/// Digest progress of one conversation in one sequence space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DigestCursor {
    /// Last consumed sequence; 0 before the first digest.
    pub through: i64,
    /// When a digest last moved the cursor (ms); 0 never.
    pub digested_at: i64,
    /// Creation time (ms) of the last HER harness reply a digest consumed; 0 none yet.
    pub replies_ms: i64,
    /// Event sequence of that reply (ties of one millisecond); 0 none yet.
    pub replies_seq: i64,
    /// When the last model call or answer failed (ms); 0 when the last attempt succeeded.
    pub failed_at: i64,
}

/// Error returned by `Reader::forget`; both stages execute inside a single atomic transaction.
#[derive(Debug)]
pub enum ForgetError {
    /// The visibility check could not be read; nothing was deleted.
    Check(rusqlite::Error),
    /// The delete or its index removal failed; the transaction rolled back.
    Delete(rusqlite::Error),
}

impl MemoryStore {
    /// Prepare an open connection to the current memory schema version and enable provenance queries.
    pub fn open_prepared(conn: Connection, owner: Option<String>) -> Result<Self, String> {
        Ok(Self {
            conn: super::prepare_connection(conn)?,
            owner,
            has_provenance: true,
            _guard: None,
        })
    }

    /// Bind an initialized connection and the optional owner conversation (probes and tests; no migration runs).
    pub fn from_connection(conn: Connection, owner: Option<String>) -> Self {
        Self {
            conn,
            owner,
            has_provenance: false,
            _guard: None,
        }
    }

    /// Attach an opaque lock/resource guard kept alive for the lifetime of this store handle.
    pub fn with_guard<G: std::any::Any + Send + 'static>(mut self, guard: G) -> Self {
        self._guard = Some(Box::new(guard));
        self
    }

    pub fn for_reader(&self, conversation: &str) -> Reader<'_> {
        Reader {
            conn: &self.conn,
            key: conversation.to_string(),
            is_owner: self.owner.as_deref() == Some(conversation),
            has_provenance: self.has_provenance,
        }
    }

    pub fn admin(&self) -> Admin<'_> {
        Admin {
            conn: &self.conn,
            has_provenance: self.has_provenance,
        }
    }

    /// Count one hit (`hits` +1, `last_used_at` updated) for each delivered memory ID.
    pub fn record_hits(&self, ids: &[i64]) -> rusqlite::Result<()> {
        super::record_hits(&self.conn, ids)
    }
}

impl Reader<'_> {
    pub fn is_owner(&self) -> bool {
        self.is_owner
    }

    /// Explicit search; counts a hit on every returned memory.
    pub fn search(
        &self,
        query: &str,
        kinds: &[String],
        limit: usize,
    ) -> rusqlite::Result<Vec<Hit>> {
        let mut hits = super::search(self.conn, &self.key, self.is_owner, query, kinds, limit)?;
        self.attach_provenance(&mut hits)?;
        Ok(hits)
    }

    pub(super) fn attach_provenance(&self, hits: &mut [Hit]) -> rusqlite::Result<()> {
        if !self.has_provenance || hits.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT message_id, attributed_to FROM memory_provenance WHERE memory_id=?1",
        )?;
        for hit in hits {
            if let Some((message_id, attributed_to)) = stmt
                .query_row([hit.id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
            {
                hit.message_id = message_id;
                hit.attributed_to = attributed_to;
                if hit.message_id.is_some() && hit.attributed_to.is_none() {
                    hit.provenance = Provenance::Fact;
                }
            }
        }
        Ok(())
    }

    /// A correction and its predecessor update commit together. Only the original speaker
    /// can correct a linked message. The owner can also correct an unlinked private note.
    pub fn write_message(
        &self,
        message: VerifiedMessage<'_>,
        supersedes: Option<i64>,
    ) -> rusqlite::Result<Option<UpsertOutcome>> {
        self.write_message_with_policy(message, supersedes, true)
    }

    pub fn write_message_with_policy(
        &self,
        message: VerifiedMessage<'_>,
        supersedes: Option<i64>,
        enforce_attribution: bool,
    ) -> rusqlite::Result<Option<UpsertOutcome>> {
        let attribution = (enforce_attribution && !self.is_owner).then_some(message.author_id);
        let content = match attribution {
            Some(speaker) => format!("{speaker}说：{}", message.text),
            None => message.text.to_string(),
        };
        let scope = if self.key.starts_with("private:") {
            "private"
        } else {
            "group"
        };
        super::atomic(self.conn, |conn| {
            let existing = conn.query_row(
                "SELECT m.id, m.archived FROM memory m JOIN memory_provenance p ON p.memory_id=m.id
                 WHERE m.owner_id=?1 AND p.message_id=?2",
                params![self.key, message.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
            ).optional()?;
            let existing_id = existing.map(|(id, _)| id);
            if let Some(previous) = supersedes {
                let predecessor = conn.query_row(
                    "SELECT m.archived, p.author_id, p.message_at, p.message_seq, p.superseded_by
                     FROM memory m LEFT JOIN memory_provenance p ON p.memory_id=m.id
                     WHERE m.id=?1 AND m.owner_id=?2 AND m.owner_type='session' AND m.scope=?3",
                    params![previous, self.key, scope],
                    |r| Ok((r.get::<_, bool>(0)?, r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?.zip(r.get::<_, Option<i64>>(3)?),
                        r.get::<_, Option<i64>>(4)?)),
                ).optional()?;
                let Some((archived, author, at, replacement)) = predecessor else {
                    return Ok(None);
                };
                if replacement.is_some() && replacement == existing_id {
                    return Ok(existing.map(|(id, archived)| UpsertOutcome {
                        id,
                        deduped: true,
                        archived,
                    }));
                }
                let same_author = author.as_deref() == Some(message.author_id)
                    || (author.is_none() && self.is_owner);
                if archived
                    || replacement.is_some()
                    || !same_author
                    || existing_id == Some(previous)
                    || existing.is_some_and(|(_, archived)| archived)
                    || at.is_some_and(|old| message.position <= old)
                {
                    return Ok(None);
                }
            }

            let written = if let Some((id, archived)) = existing {
                UpsertOutcome {
                    id,
                    deduped: true,
                    archived,
                }
            } else {
                let id = super::write_memory(
                    conn,
                    &MemoryInput {
                        owner_type: "session",
                        owner_id: &self.key,
                        scope,
                        kind: if attribution.is_some() {
                            "inference"
                        } else {
                            "fact"
                        },
                        subject: None,
                        content: &content,
                        tags: None,
                        source: "verified-message",
                        importance: 0.5,
                    },
                )?;
                conn.execute(
                    "INSERT INTO memory_provenance(memory_id,message_id,attributed_to,author_id,message_at,message_seq)
                     VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id, message.id, attribution, message.author_id,
                        message.position.0, message.position.1],
                )?;
                super::audit(conn, &self.key, "write-message", Some(id), None)?;
                UpsertOutcome {
                    id,
                    deduped: false,
                    archived: false,
                }
            };
            if let Some(previous) = supersedes {
                conn.execute(
                    "INSERT INTO memory_provenance(memory_id,superseded_by) VALUES(?1,?2)
                     ON CONFLICT(memory_id) DO UPDATE SET superseded_by=excluded.superseded_by",
                    params![previous, written.id],
                )?;
                conn.execute("UPDATE memory SET archived=1 WHERE id=?1", [previous])?;
                super::audit(conn, &self.key, "supersede", Some(previous), None)?;
            }
            Ok(Some(written))
        })
    }

    pub fn correction_history(&self, id: i64) -> rusqlite::Result<Option<Value>> {
        if !self.has_provenance {
            return Ok(None);
        }
        self.conn.query_row(
            "SELECT m.content, p.superseded_by FROM memory m
             JOIN memory_provenance p ON p.memory_id=m.id
             WHERE m.id=?1 AND m.owner_id=?2 AND p.superseded_by IS NOT NULL",
            params![id, self.key],
            |r| Ok(serde_json::json!({
                "id": id, "content": r.get::<_, String>(0)?, "superseded_by": r.get::<_, i64>(1)?
            })),
        ).optional()
    }

    pub fn index(&self, max_terms: usize) -> rusqlite::Result<(i64, Vec<String>)> {
        super::index_hint(self, &[], max_terms)
    }

    pub fn write(&self, m: &NewMemory<'_>) -> rusqlite::Result<UpsertOutcome> {
        let default_scope = if self.key.starts_with("private:") {
            "private"
        } else {
            "group"
        };
        super::upsert_memory(
            self.conn,
            &MemoryInput {
                owner_type: m.owner_type,
                owner_id: &self.key,
                scope: m.scope.unwrap_or(default_scope),
                kind: m.kind,
                subject: m.subject,
                content: m.content,
                tags: m.tags,
                source: if m.source == "verified-message" {
                    "agent"
                } else {
                    m.source
                },
                importance: m.importance,
            },
        )
    }

    /// Digest progress in one sequence space (`msg`, `inbound`); `None` before any digest or failure.
    pub fn digest_cursor(&self, space: &str) -> rusqlite::Result<Option<DigestCursor>> {
        use rusqlite::OptionalExtension;
        self.conn.query_row("SELECT through_seq, updated_at, replies_ms, replies_seq, failed_at FROM digest_cursor WHERE conversation=?1 AND space=?2",
            rusqlite::params![self.key, space],
            |r| Ok(DigestCursor { through: r.get(0)?, digested_at: r.get(1)?, replies_ms: r.get(2)?, replies_seq: r.get(3)?, failed_at: r.get(4)? })).optional()
    }

    /// Write a digest's memories and move its cursor to `through` (HER's replies to `replies_ms`) in one
    /// transaction; a success clears the failure time. `Ok(None)`: the stored sequence (0 when there is none)
    /// is no longer `expected` because another run digested first; nothing is written.
    pub fn write_digest(
        &self,
        space: &str,
        expected: i64,
        through: i64,
        replies: (i64, i64),
        memories: &[NewMemory<'_>],
    ) -> rusqlite::Result<Option<Vec<UpsertOutcome>>> {
        super::atomic(self.conn, |conn| {
            use rusqlite::OptionalExtension;
            let current: Option<i64> = conn
                .query_row(
                    "SELECT through_seq FROM digest_cursor WHERE conversation=?1 AND space=?2",
                    rusqlite::params![self.key, space],
                    |r| r.get(0),
                )
                .optional()?;
            if current.unwrap_or(0) != expected {
                return Ok(None);
            }
            let mut written = Vec::with_capacity(memories.len());
            for memory in memories {
                written.push(self.write(memory)?);
            }
            conn.execute("INSERT INTO digest_cursor(conversation,space,through_seq,updated_at,replies_ms,replies_seq,failed_at) VALUES(?1,?2,?3,?4,?5,?6,0)
                ON CONFLICT(conversation,space) DO UPDATE SET through_seq=excluded.through_seq, updated_at=excluded.updated_at,
                replies_ms=excluded.replies_ms, replies_seq=excluded.replies_seq, failed_at=0",
                rusqlite::params![self.key, space, through, super::now_ms(), replies.0, replies.1])?;
            Ok(Some(written))
        })
    }

    /// Record that a digest's model call or answer failed now; its progress stays as it was.
    pub fn digest_failed(&self, space: &str) -> rusqlite::Result<()> {
        self.conn.execute("INSERT INTO digest_cursor(conversation,space,through_seq,updated_at,replies_ms,failed_at) VALUES(?1,?2,0,0,0,?3)
            ON CONFLICT(conversation,space) DO UPDATE SET failed_at=excluded.failed_at",
            rusqlite::params![self.key, space, super::now_ms()]).map(|_| ())
    }

    /// Delete one memory this conversation can read, checking and deleting in one transaction.
    /// `Ok(None)`: absent or not visible; nothing changed.
    pub fn forget(&self, id: i64) -> Result<Option<bool>, ForgetError> {
        let mut deleting = false;
        super::atomic(self.conn, |conn| {
            if !super::can_read_id(conn, &self.key, self.is_owner, id)? {
                return Ok(None);
            }
            deleting = true;
            let deleted = super::forget_memory(conn, id, &self.key)?;
            if deleted && self.has_provenance {
                conn.execute(
                    "UPDATE memory_provenance SET superseded_by=NULL WHERE superseded_by=?1",
                    [id],
                )?;
            }
            Ok(Some(deleted))
        })
        .map_err(|error| {
            if deleting {
                ForgetError::Delete(error)
            } else {
                ForgetError::Check(error)
            }
        })
    }
}

impl Admin<'_> {
    pub fn grant(
        &self,
        reader_type: &str,
        reader_id: &str,
        read_type: &str,
        read_id: &str,
        level: &str,
        actor: &str,
    ) -> rusqlite::Result<i64> {
        super::grant_acl(
            self.conn,
            reader_type,
            reader_id,
            read_type,
            read_id,
            level,
            actor,
        )
    }

    pub fn revoke(
        &self,
        reader_type: &str,
        reader_id: &str,
        read_type: &str,
        read_id: &str,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        super::revoke_acl(self.conn, reader_type, reader_id, read_type, read_id, actor)
    }

    pub fn acl(&self) -> rusqlite::Result<Vec<Value>> {
        super::list_acl_json(self.conn)
    }

    pub fn archive(&self, id: i64, archived: bool, actor: &str) -> rusqlite::Result<bool> {
        let has_provenance = self.has_provenance;
        super::atomic(self.conn, |conn| {
            if !archived && has_provenance && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_provenance WHERE memory_id=?1 AND superseded_by IS NOT NULL)",
                [id], |r| r.get::<_, bool>(0),
            )? {
                return Ok(false);
            }
            super::archive_memory(conn, id, archived, actor)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "private:9";

    /// Rows 1 group:1 (group), 2 private:2 (private), 3 group:3 (group), 4 the owner's private row.
    /// ACL: group:1 reads group:3; group:7 holds a wildcard grant.
    fn store(owner: Option<&str>) -> MemoryStore {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../spec/memory-schema.sql"))
            .unwrap();
        for (owner_id, scope) in [
            ("group:1", "group"),
            ("private:2", "private"),
            ("group:3", "group"),
            (OWNER, "private"),
        ] {
            crate::write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id,
                    scope,
                    kind: "fact",
                    subject: None,
                    content: &format!("needle {owner_id}"),
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                },
            )
            .unwrap();
        }
        conn.execute_batch("INSERT INTO memory_acl(reader_type,reader_id,read_type,read_id,level,created_at) VALUES
            ('session','group:1','session','group:3','read',1),
            ('session','group:7','*','*','read',1);").unwrap();
        MemoryStore::from_connection(conn, owner.map(str::to_string))
    }

    fn visible(store: &MemoryStore, reader: &str) -> Vec<i64> {
        let mut ids: Vec<i64> = store
            .for_reader(reader)
            .search("needle", &[], 50)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        ids.sort();
        ids
    }

    fn exists(store: &MemoryStore, id: i64) -> bool {
        store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM memory WHERE id=?1)",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn private_rule_hides_other_private_rows_even_with_wildcard_grant() {
        let store = store(Some(OWNER));
        assert_eq!(visible(&store, "group:7"), vec![1, 3]);
        let reader = store.for_reader("group:7");
        assert_eq!(reader.index(12).unwrap().0, 2);
        assert_eq!(reader.forget(2).unwrap(), None);
        assert_eq!(reader.forget(4).unwrap(), None);
        assert!(exists(&store, 2) && exists(&store, 4));
        assert_eq!(
            visible(&store, "private:2"),
            vec![2],
            "a private conversation reads only its own private rows"
        );
    }

    #[test]
    fn scope_rule_limits_reader_to_its_rows_and_grants() {
        let store = store(Some(OWNER));
        assert_eq!(visible(&store, "group:1"), vec![1, 3]);
        assert_eq!(visible(&store, "group:3"), vec![3]);
        let reader = store.for_reader("group:3");
        assert_eq!(reader.index(12).unwrap().0, 1);
        assert_eq!(reader.forget(1).unwrap(), None);
        assert!(exists(&store, 1));
        assert_eq!(reader.forget(3).unwrap(), Some(true));
        assert!(!exists(&store, 3));
    }

    #[test]
    fn owner_rule_reads_everything_only_for_the_configured_owner() {
        let owned = store(Some(OWNER));
        assert_eq!(visible(&owned, OWNER), vec![1, 2, 3, 4]);
        assert_eq!(owned.for_reader(OWNER).index(12).unwrap().0, 4);
        assert_eq!(owned.for_reader(OWNER).forget(2).unwrap(), Some(true));
        let unowned = store(None);
        assert_eq!(
            visible(&unowned, OWNER),
            vec![4],
            "without a configured owner it is an ordinary private reader"
        );
        assert_eq!(unowned.for_reader(OWNER).forget(2).unwrap(), None);
    }

    #[test]
    fn writes_belong_to_the_reader_conversation() {
        let store = store(Some(OWNER));
        let new = |scope: Option<&'static str>| NewMemory {
            owner_type: "session",
            scope,
            kind: "fact",
            subject: None,
            content: "written",
            tags: None,
            source: "fixture",
            importance: 0.5,
        };
        let group = store.for_reader("group:3").write(&new(None)).unwrap();
        let private = store.for_reader("private:2").write(&new(None)).unwrap();
        let row = |id: i64| -> (String, String) {
            store
                .conn
                .query_row(
                    "SELECT owner_id, scope FROM memory WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        assert_eq!(row(group.id), ("group:3".to_string(), "group".to_string()));
        assert_eq!(
            row(private.id),
            ("private:2".to_string(), "private".to_string())
        );
    }

    #[test]
    fn digest_write_commits_memories_with_its_cursor_and_refuses_a_moved_cursor() {
        let store = store(Some(OWNER));
        store.conn.execute_batch(crate::DIGEST_CURSOR_V2).unwrap();
        let new = |content: &'static str| NewMemory {
            owner_type: "session",
            scope: None,
            kind: "inference",
            subject: Some("s"),
            content,
            tags: None,
            source: "digest:group:3:msg:1-4",
            importance: 0.5,
        };
        let reader = store.for_reader("group:3");
        assert_eq!(reader.digest_cursor("msg").unwrap(), None);
        assert_eq!(
            reader
                .write_digest("msg", 0, 4, (7, 3), &[new("digested")])
                .unwrap()
                .map(|w| w.len()),
            Some(1)
        );
        let stored = reader.digest_cursor("msg").unwrap().unwrap();
        assert_eq!(
            (
                stored.through,
                stored.replies_ms,
                stored.replies_seq,
                stored.failed_at
            ),
            (4, 7, 3, 0)
        );
        assert!(
            reader
                .write_digest("msg", 0, 9, (7, 3), &[new("stale")])
                .unwrap()
                .is_none(),
            "a stale expected cursor writes nothing"
        );
        let rows: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM memory WHERE source LIKE 'digest:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
        reader.digest_failed("msg").unwrap();
        let failed = reader.digest_cursor("msg").unwrap().unwrap();
        assert!(
            failed.through == 4 && failed.failed_at > 0,
            "a failure keeps the progress: {failed:?}"
        );
        assert_eq!(
            reader
                .write_digest("msg", 4, 6, (8, 1), &[])
                .unwrap()
                .map(|w| w.len()),
            Some(0)
        );
        assert_eq!(
            reader
                .digest_cursor("msg")
                .unwrap()
                .map(|c| (c.through, c.failed_at)),
            Some((6, 0)),
            "a success clears the failure"
        );
        assert_eq!(
            store.for_reader("group:1").digest_cursor("msg").unwrap(),
            None,
            "cursors are per conversation"
        );
        assert_eq!(
            reader.digest_cursor("inbound").unwrap(),
            None,
            "cursors are per sequence space"
        );
    }

    #[test]
    fn a_fault_after_the_memory_insert_rolls_back_the_memories_and_the_cursor() {
        let store = store(Some(OWNER));
        store.conn.execute_batch(crate::DIGEST_CURSOR_V2).unwrap();
        let new = |content: &'static str| NewMemory {
            owner_type: "session",
            scope: None,
            kind: "inference",
            subject: Some("s"),
            content,
            tags: None,
            source: "digest:group:3:msg:1-4",
            importance: 0.5,
        };
        let reader = store.for_reader("group:3");
        reader
            .write_digest("msg", 0, 4, (0, 0), &[new("kept")])
            .unwrap();
        let counts = || -> (i64, i64) {
            (
                store
                    .conn
                    .query_row(
                        "SELECT count(*) FROM memory WHERE source LIKE 'digest:%'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap(),
                store
                    .conn
                    .query_row("SELECT count(*) FROM memory_fts", [], |r| r.get(0))
                    .unwrap(),
            )
        };
        let before = counts();
        // The cursor statement fails after this digest's memory rows were inserted.
        store.conn.execute_batch("CREATE TEMP TRIGGER digest_fault_insert BEFORE INSERT ON digest_cursor BEGIN SELECT RAISE(ABORT, 'injected'); END;
            CREATE TEMP TRIGGER digest_fault_update BEFORE UPDATE ON digest_cursor BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        assert!(reader
            .write_digest("msg", 4, 9, (0, 0), &[new("lost one"), new("lost two")])
            .is_err());
        assert_eq!(counts(), before, "a failed cursor commit kept memory rows");
        assert_eq!(
            reader.digest_cursor("msg").unwrap().map(|c| c.through),
            Some(4),
            "a failed commit moved the cursor"
        );
    }

    #[test]
    fn pre_v3_from_connection_guards_correction_history_and_archive() {
        let store = store(Some(OWNER));
        assert_eq!(store.for_reader(OWNER).correction_history(1).unwrap(), None);
        assert!(store.admin().archive(1, true, "fixture").unwrap());
        assert!(store.admin().archive(1, false, "fixture").unwrap());
    }

    #[test]
    fn rewriting_an_archived_message_reports_its_archived_state() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        let reader = store.for_reader(OWNER);
        let msg = || VerifiedMessage {
            id: "msg-1",
            text: "我喜欢热茶",
            author_id: "9",
            position: (10, 0),
        };
        let first = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            first,
            UpsertOutcome {
                id: 1,
                deduped: false,
                archived: false
            }
        );

        assert!(store.admin().archive(first.id, true, "console").unwrap());
        let while_archived = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            while_archived,
            UpsertOutcome {
                id: first.id,
                deduped: true,
                archived: true
            }
        );
        assert!(reader.search("热茶", &[], 10).unwrap().is_empty());

        assert!(store.admin().archive(first.id, false, "console").unwrap());
        let after_unarchive = reader.write_message(msg(), None).unwrap().unwrap();
        assert_eq!(
            after_unarchive,
            UpsertOutcome {
                id: first.id,
                deduped: true,
                archived: false
            }
        );
        assert_eq!(reader.search("热茶", &[], 10).unwrap().len(), 1);
    }

    #[test]
    fn retrying_an_archived_correction_reports_archived_and_refuses_new_supersession() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), Some(OWNER.into()))
                .unwrap();
        let reader = store.for_reader(OWNER);
        let first = reader
            .write_message(
                VerifiedMessage {
                    id: "m1",
                    text: "热茶",
                    author_id: "9",
                    position: (10, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        let second_msg = || VerifiedMessage {
            id: "m2",
            text: "冷茶",
            author_id: "9",
            position: (11, 0),
        };
        let second = reader
            .write_message(second_msg(), Some(first.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            second,
            UpsertOutcome {
                id: 2,
                deduped: false,
                archived: false
            }
        );

        assert!(store.admin().archive(second.id, true, "console").unwrap());
        let retried = reader
            .write_message(second_msg(), Some(first.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            retried,
            UpsertOutcome {
                id: second.id,
                deduped: true,
                archived: true
            }
        );

        let third = reader
            .write_message(
                VerifiedMessage {
                    id: "m3",
                    text: "乌龙茶",
                    author_id: "9",
                    position: (12, 0),
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.write_message(second_msg(), Some(third.id)).unwrap(),
            None,
            "an archived message cannot supersede a fresh memory"
        );
    }

    #[test]
    fn memory_store_record_hits_increments_delivered_rows_only() {
        let store =
            MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), None).unwrap();
        let reader = store.for_reader("group:1");
        let first = reader
            .write(&NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: None,
                content: "alpha tea preference",
                tags: None,
                source: "fixture",
                importance: 0.5,
            })
            .unwrap()
            .id;
        let second = reader
            .write(&NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: None,
                content: "beta coffee preference",
                tags: None,
                source: "fixture",
                importance: 0.5,
            })
            .unwrap()
            .id;

        store.record_hits(&[]).unwrap();
        let before = super::super::recall(&reader, "preference", None, 5, &[]).unwrap();
        assert_eq!(before.len(), 2);
        assert!(before
            .iter()
            .all(|h| h.hits == 0 && h.last_used_at.is_none()));

        store.record_hits(&[first]).unwrap();
        let after = super::super::recall(&reader, "preference", None, 5, &[]).unwrap();
        let hit_first = after.iter().find(|h| h.id == first).unwrap();
        let hit_second = after.iter().find(|h| h.id == second).unwrap();
        assert_eq!(hit_first.hits, 1, "delivered memory hit must increment");
        assert!(
            hit_first.last_used_at.is_some(),
            "delivered memory must record last_used_at"
        );
        assert_eq!(
            hit_second.hits, 0,
            "undelivered memory hit must remain zero"
        );
        assert!(hit_second.last_used_at.is_none());
    }
}
