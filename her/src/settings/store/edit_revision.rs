//! Console compare-and-set tokens refer only to stored edit identities.

use super::{InspectError, STORAGE_ERROR};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub(crate) const REVISION_CONFLICT: &str =
    "setting revision changed; refresh and review your draft";

fn token(key: &str, row: Option<i64>, audit: Option<(i64, &str)>) -> String {
    let mut digest = Sha256::new();
    digest.update(key.as_bytes());
    digest.update(row.unwrap_or_default().to_le_bytes());
    if let Some((id, request)) = audit {
        digest.update(id.to_le_bytes());
        digest.update(request.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

#[derive(Default)]
pub(super) struct Snapshot(HashMap<String, String>);

impl Snapshot {
    pub(super) fn revision(&self, key: &str) -> String {
        self.0
            .get(key)
            .cloned()
            .unwrap_or_else(|| token(key, None, None))
    }
}

/// Read the row revision and its most recent audit entry on the same snapshot
/// as the settings view. A removed row still has an audit identity after undo.
pub(super) fn snapshot(conn: &Connection) -> Result<Snapshot, InspectError> {
    read_snapshot(
        conn,
        "WITH latest AS (
                SELECT key, max(id) AS id FROM settings_audit WHERE scope='global' GROUP BY key
             )
             SELECT known.key, current.revision, history.id, history.request_id
             FROM (SELECT key FROM settings UNION SELECT key FROM latest) known
             LEFT JOIN settings current ON current.key=known.key
             LEFT JOIN latest ON latest.key=known.key
             LEFT JOIN settings_audit history ON history.id=latest.id",
    )
}

pub(super) fn conversations(conn: &Connection) -> Result<Snapshot, InspectError> {
    if super::schema_version_checked(conn)? < 2 {
        return Ok(Snapshot::default());
    }
    read_snapshot(
        conn,
        "WITH latest AS (
            SELECT scope, key, max(id) AS id FROM settings_audit
            WHERE scope <> 'global' GROUP BY scope, key
         )
         SELECT known.scope || '/' || known.key, current.revision, history.id, history.request_id
         FROM (SELECT conversation AS scope, key FROM conversation_settings
               UNION SELECT scope, key FROM latest) known
         LEFT JOIN conversation_settings current
            ON current.conversation=known.scope AND current.key=known.key
         LEFT JOIN latest ON latest.scope=known.scope AND latest.key=known.key
         LEFT JOIN settings_audit history ON history.id=latest.id",
    )
}

fn read_snapshot(conn: &Connection, sql: &str) -> Result<Snapshot, InspectError> {
    let mut statement = conn.prepare(sql).map_err(InspectError::from_sqlite)?;
    let rows = statement
        .query_map([], |row| {
            let key: String = row.get(0)?;
            let audit = row
                .get::<_, Option<i64>>(2)?
                .zip(row.get::<_, Option<String>>(3)?);
            let revision = token(
                &key,
                row.get(1)?,
                audit.as_ref().map(|(id, request)| (*id, request.as_str())),
            );
            Ok((key, revision))
        })
        .map_err(InspectError::from_sqlite)?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map(Snapshot)
        .map_err(InspectError::from_sqlite)
}

/// Compare before any seeding or edits in the immediate write transaction.
pub(super) fn check(conn: &Connection, key: &str, expected: &str) -> Result<(), (u16, String)> {
    let unavailable = |_| (503, STORAGE_ERROR.to_owned());
    let row: Option<i64> = conn
        .query_row("SELECT revision FROM settings WHERE key=?1", [key], |row| {
            row.get(0)
        })
        .optional()
        .map_err(unavailable)?;
    check_edit(conn, "global", key, row, expected)
}

pub(super) fn check_edit(
    conn: &Connection,
    scope: &str,
    key: &str,
    row: Option<i64>,
    expected: &str,
) -> Result<(), (u16, String)> {
    let unavailable = |_| (503, STORAGE_ERROR.to_owned());
    let audit: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, request_id FROM settings_audit
             WHERE scope=?1 AND key=?2 ORDER BY id DESC LIMIT 1",
            [scope, key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(unavailable)?;
    let scoped;
    let identity = if scope == "global" {
        key
    } else {
        scoped = format!("{scope}/{key}");
        &scoped
    };
    if expected
        == token(
            identity,
            row,
            audit.as_ref().map(|(id, request)| (*id, request.as_str())),
        )
    {
        Ok(())
    } else {
        Err((409, REVISION_CONFLICT.to_owned()))
    }
}
