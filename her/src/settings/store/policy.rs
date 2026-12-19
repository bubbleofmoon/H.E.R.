//! Policy receipts in the console audit point at immutable settings audit rows. They contain
//! neither credential material nor caller-supplied replacement values.

use super::{
    check_policy_parents, find, now_ms, read_store_snapshot_until, record_with_request,
    remove_from_config, request_id, stored_row, validate_rollout_change, write_store, InspectError,
    Setting, CHANGED_SINCE_ERROR, NOT_UNDOABLE_ERROR, OLD_VALUE_REFUSED_ERROR, ROLLOUT_GROUPS,
    STORAGE_ERROR, WAL_SWITCH_WAIT,
};
use crate::runtime::{AuthorityGuard, RuntimeContext};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

type Error = (u16, String);
type Proposal = Vec<(&'static Setting, Option<Value>)>;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PolicyChange {
    pub(crate) key: String,
    pub(crate) prior_revision: Option<i64>,
    pub(crate) revision: i64,
    request_id: String,
}

#[derive(Default)]
pub(crate) struct PolicyReceipt {
    pub(crate) changes: Vec<PolicyChange>,
    pub(crate) cleanup_error: Option<String>,
}

/// Keep the expected policy keys in one internal row. Absence after a committed undo is
/// intentional, while accidental loss of a row must not expose bootstrap defaults. This
/// avoids scanning the unbounded audit history on every configuration read.
const REQUIRED: &str = "__required.policy";

pub(super) fn required(conn: &Connection) -> Result<BTreeSet<String>, InspectError> {
    match super::stored_row_sqlite(conn, REQUIRED).map_err(InspectError::from_sqlite)? {
        None => Ok(BTreeSet::new()),
        Some((text, _)) => {
            serde_json::from_str(&text).map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_owned()))
        }
    }
}

pub(super) fn mark_required(
    conn: &Connection,
    setting: &Setting,
    present: bool,
    at: i64,
) -> Result<(), Error> {
    let mut keys = required(conn).map_err(|error| (503, error.into_message()))?;
    let changed = if present {
        keys.insert(setting.key.to_owned())
    } else {
        keys.remove(setting.key)
    };
    if changed {
        conn.execute(
            "INSERT INTO settings(key, value, revision, updated_ms, updated_by)
             VALUES(?1, ?2, 1, ?3, ?4) ON CONFLICT(key) DO UPDATE SET
             value=excluded.value, revision=revision+1, updated_ms=excluded.updated_ms",
            params![
                REQUIRED,
                serde_json::json!(keys).to_string(),
                at,
                super::SEED_ACTOR
            ],
        )
        .map_err(unavailable)?;
    }
    Ok(())
}

pub(super) fn check_policy_rows(
    conn: &Connection,
    values: &[(&'static Setting, Value)],
) -> Result<(), InspectError> {
    if required(conn)?
        .iter()
        .any(|key| !values.iter().any(|(s, _)| s.key == key))
    {
        return Err(InspectError::Fatal(STORAGE_ERROR.to_owned()));
    }
    Ok(())
}

fn unavailable(_: rusqlite::Error) -> Error {
    (503, STORAGE_ERROR.to_owned())
}

fn stale() -> Error {
    (409, CHANGED_SINCE_ERROR.to_owned())
}

/// Return the latest audit id and verify the live value and its per-key sequence. This also
/// detects edits behind the store's back while a console undo is waiting for confirmation.
fn latest(
    conn: &Connection,
    setting: &Setting,
    current: Option<&(String, i64)>,
) -> Result<Option<i64>, Error> {
    let (id, text, count): (Option<i64>, Option<String>, i64) = conn.query_row(
        "SELECT max(id), new_value, count(*) FROM settings_audit WHERE scope='global' AND key=?1",
        [setting.key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(unavailable)?;
    if current.map(|(value, _)| value) != text.as_ref()
        || current.is_some_and(|(_, revision)| *revision != count)
    {
        return Err(stale());
    }
    Ok(id)
}

/// Only a confirmed undo may return a key to an earlier revision. A later ordinary write
/// of the same value is a distinct revision, even if its bytes happen to match the target.
fn undo_target(
    conn: &Connection,
    change: &PolicyChange,
) -> Result<(&'static Setting, Option<Value>), Error> {
    let setting = find(&change.key)
        .filter(|s| s.confirmed() && !s.secret)
        .ok_or_else(|| (409, NOT_UNDOABLE_ERROR.to_owned()))?;
    let current = stored_row(conn, setting.key)?;
    let mut revision = latest(conn, setting, current.as_ref())?.ok_or_else(stale)?;
    loop {
        let (source, old, new, request, prior): (
            String,
            Option<String>,
            Option<String>,
            String,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT source, old_value, new_value, request_id,
                    (SELECT max(id) FROM settings_audit WHERE scope='global' AND key=?1 AND id<?2)
                 FROM settings_audit WHERE scope='global' AND key=?1 AND id=?2",
                params![setting.key, revision],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(unavailable)?
            .ok_or_else(stale)?;
        if current.as_ref().map(|(text, _)| text) != new.as_ref() {
            return Err(stale());
        }
        if revision == change.revision {
            if request != change.request_id
                || prior != change.prior_revision
                || !matches!(source.as_str(), "console" | "audit-undo")
            {
                return Err(stale());
            }
            let restored = old
                .map(|text| {
                    serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|value| setting.storable(&value))
                        .ok_or_else(|| (409, OLD_VALUE_REFUSED_ERROR.to_owned()))
                })
                .transpose()?;
            if restored.is_none() && setting.key == ROLLOUT_GROUPS.key {
                return Err((409, NOT_UNDOABLE_ERROR.to_owned()));
            }
            return Ok((setting, restored));
        }
        if source != "audit-undo" {
            return Err(stale());
        }
        revision = request
            .strip_prefix("policy-undo:")
            .and_then(|s| s.split_once(':'))
            .and_then(|(id, _)| id.parse::<i64>().ok())
            .filter(|id| *id > 0 && *id < revision)
            .ok_or_else(stale)?;
    }
}

fn validated_undo(conn: &Connection, changes: &[PolicyChange]) -> Result<Proposal, Error> {
    let mut seen = HashSet::new();
    changes
        .iter()
        .map(|change| {
            if !seen.insert(&change.key) {
                return Err(stale());
            }
            undo_target(conn, change)
        })
        .collect()
}

pub(crate) fn policy_undo_changes(
    context: &RuntimeContext,
    changes: &[PolicyChange],
) -> Result<Proposal, Error> {
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    read_store_snapshot_until(
        context,
        std::time::Instant::now() + WAL_SWITCH_WAIT,
        |conn| {
            Ok(conn
                .ok_or_else(stale)
                .and_then(|conn| validated_undo(conn, changes)))
        },
    )
    .map_err(|error| (503, error))?
}

pub(crate) fn apply_policy_changes(
    context: &RuntimeContext,
    changes: Vec<(&'static Setting, Value)>,
    actor: &str,
    source: &str,
    authority: &AuthorityGuard<'_>,
) -> Result<PolicyReceipt, Error> {
    let proposal = changes
        .into_iter()
        .map(|(setting, value)| (setting, Some(value)))
        .collect();
    commit(context, proposal, &[], actor, source, authority)
}

pub(crate) fn apply_policy_undo(
    context: &RuntimeContext,
    changes: &[PolicyChange],
    actor: &str,
    authority: &AuthorityGuard<'_>,
) -> Result<PolicyReceipt, Error> {
    commit(context, Vec::new(), changes, actor, "audit-undo", authority)
}

fn commit(
    context: &RuntimeContext,
    proposal: Proposal,
    undo: &[PolicyChange],
    actor: &str,
    source: &str,
    authority: &AuthorityGuard<'_>,
) -> Result<PolicyReceipt, Error> {
    if proposal.is_empty() && undo.is_empty() {
        return Ok(PolicyReceipt::default());
    }
    let written: Vec<_> = proposal.iter().map(|(setting, _)| setting.key).collect();
    let committed = write_store(
        context,
        !undo.is_empty(),
        &written,
        false,
        Some(authority),
        None,
        |conn, doc, key| {
            check_policy_parents(doc).map_err(|error| (503, error))?;
            let changes = if undo.is_empty() {
                proposal
            } else {
                validated_undo(conn, undo)?
            };
            validate_rollout_change(
                conn,
                doc,
                changes
                    .iter()
                    .map(|(setting, value)| (*setting, value.as_ref())),
            )?;
            let mut receipt = Vec::new();
            let mut removed = Vec::new();
            for (index, (setting, value)) in changes.into_iter().enumerate() {
                if !setting.confirmed() || setting.secret {
                    return Err((400, NOT_UNDOABLE_ERROR.to_owned()));
                }
                let text = value
                    .map(|value| {
                        setting
                            .storable(&value)
                            .map(|v| v.to_string())
                            .ok_or_else(|| (400, setting.refusal(&value)))
                    })
                    .transpose()?;
                let old = stored_row(conn, setting.key)?;
                if old.as_ref().map(|(value, _)| value) == text.as_ref() {
                    continue;
                }
                let prior_revision = latest(conn, setting, old.as_ref())?;
                let mut request = request_id(now_ms());
                if let Some(change) = undo.get(index) {
                    request = format!(
                        "policy-undo:{}:{request}",
                        change.prior_revision.unwrap_or(0)
                    );
                }
                record_with_request(
                    conn,
                    setting,
                    old,
                    text.as_deref(),
                    actor,
                    source,
                    request.clone(),
                )?;
                receipt.push(PolicyChange {
                    key: setting.key.to_owned(),
                    prior_revision,
                    revision: conn.last_insert_rowid(),
                    request_id: request,
                });
                if text.is_none() {
                    removed.push(setting);
                }
            }
            if !removed.is_empty() {
                remove_from_config(context, conn, doc, removed, key, authority)?;
            }
            Ok((receipt, false))
        },
    )?;
    Ok(PolicyReceipt {
        changes: committed.value,
        cleanup_error: committed.cleanup_error,
    })
}
