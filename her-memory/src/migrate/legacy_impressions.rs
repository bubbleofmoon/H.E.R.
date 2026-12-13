//! One-way, idempotent consolidation of a member's legacy traits within a single conversation.

use super::MemoryMigrator;
use crate::{atomic, audit, write_memory_inner, MemoryInput};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

impl MemoryMigrator<'_> {
    /// Import one identified member's traits in one transaction. A receipt for each exact trait
    /// survives forgetting it, including a forget between this commit and social-file cleanup.
    pub fn import_member_traits(
        &self,
        conversation: &str,
        member: &str,
        traits: &[&str],
    ) -> rusqlite::Result<()> {
        let Some((scope, id)) = conversation.split_once(':') else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        let valid_id = |s: &str| s.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == s);
        if !valid_id(id)
            || !valid_id(member)
            || !(scope == "group" || (scope == "private" && id == member))
            || traits.iter().any(|t| t.trim().is_empty())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        atomic(self.conn, |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS legacy_member_imports(
                     fingerprint BLOB PRIMARY KEY NOT NULL
                 ) WITHOUT ROWID;",
            )?;
            for &content in traits {
                let fingerprint = Sha256::digest(format!("{conversation}\0{member}\0{content}"));
                let changed = conn.execute(
                    "INSERT OR IGNORE INTO legacy_member_imports(fingerprint) VALUES(?1)",
                    [&fingerprint[..]],
                )?;
                if changed == 0 || already_recorded(conn, conversation, scope, member, content)? {
                    continue;
                }
                let memory = MemoryInput {
                    owner_type: "session",
                    owner_id: conversation,
                    scope,
                    kind: "impression",
                    subject: Some(member),
                    content,
                    tags: None,
                    source: "legacy-member-trait",
                    importance: 0.5,
                };
                let id = write_memory_inner(conn, &memory)?;
                // The general provenance backfill may have finished before this social input appeared.
                conn.execute("INSERT INTO memory_provenance(memory_id) VALUES(?1)", [id])?;
                audit(conn, memory.source, "write", Some(id), Some(memory.kind))?;
            }
            Ok(())
        })
    }
}

/// Include archived and superseded records. A previous rejection or correction is authoritative.
/// A different person, conversation or a partial summary match never covers this trait.
fn already_recorded(
    conn: &Connection,
    conversation: &str,
    scope: &str,
    member: &str,
    content: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM memory
             WHERE owner_type='session' AND owner_id=?1 AND scope=?2 AND subject=?3 AND content=?4
            UNION ALL
            SELECT 1 FROM impression_cards c
              JOIN impression_card_versions v ON v.card_id=c.id
             WHERE c.scope=?1 AND c.person_id=?3
               AND (v.summary=?4 OR instr(char(10) || v.summary || char(10), char(10) || ?4 || char(10))>0
                    OR EXISTS(SELECT 1 FROM impression_card_evidence e
                               WHERE e.card_version_id=v.id AND e.conversation=?1 AND e.scope=?2 AND e.quote=?4))
        )",
        params![conversation, scope, member, content],
        |r| r.get(0),
    )
}
