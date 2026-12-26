//! #218: the conversation scope of the settings store (schema version 2). A setting of `conversation_registry()` keeps
//! one value per conversation in `conversation_settings`, keyed by the conversation's canonical key (`group:<id>` or
//! `private:<id>`, as `initial_prompts::canonical_key` writes it); its audit rows carry that key as their `scope`.
//!
//! The values live in the store only. A conversation's value resolves as its stored value, else
//! its global setting's value (`ConversationSetting::global`, read on the loader's document:
//! stored, then `config.json`, then the default). A conversation key never becomes part of a JSON
//! pointer, and a row whose conversation is not canonical is skipped.
//!
//! A store of version 1 holds no conversation value; the first write that keeps one migrates it inside its own
//! transaction (`store::migrate`). Only admitted conversations (`conversation_admitted`) get a value, and a write that
//! changes an access setting clears the values of every conversation it leaves unadmitted (`clear_unadmitted`), in its
//! own transaction. Writers hold the configuration gate (the console route's authority) and take the store gate inside
//! it (`write_conversation`), as every settings writer does.

use super::{
    now_ms, read_store, read_store_bounded, read_store_now, read_stored_values_checked, request_id, schema_version,
    schema_version_checked, write_conversation, Applied, InspectError, Undone, CHANGED_SINCE_ERROR,
    CONFIG_ERROR, NOT_UNDOABLE_ERROR, OLD_VALUE_REFUSED_ERROR, SEED_ACTOR, STORAGE_ERROR,
};
use crate::runtime::RuntimeContext;
use crate::settings::{AUTOMATIC_VISUAL_INPUT, CONVERSATION_ROUTE};
use crate::harness::routes;
use crate::settings::{conversation_registry, find_conversation, ConversationSetting, OWNER};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// The refusal of a conversation that is not `group:<id>` or `private:<id>`.
pub(crate) const CONVERSATION_ERROR: &str = "conversation must be group:<id> or private:<id>";

/// The refusal of a write that would store a value for a conversation that is not admitted.
const NOT_ADMITTED_ERROR: &str = "conversation is not admitted; admit it first";

/// The audit source of a value cleared because its conversation lost access; such an entry is never undone.
const ACCESS_SOURCE: &str = "access";

/// One stored conversation value the registry accepts.
pub(super) struct Stored {
    setting: &'static ConversationSetting,
    conversation: String,
    value: Value,
    text: String,
    revision: i64,
}

/// The canonical key of a conversation as the console names it (`group:0042` is `group:42`; JavaScript whitespace
/// around it is trimmed), `None` when it is not a conversation key.
pub(crate) fn canonical_conversation(text: &str) -> Option<String> {
    crate::initial_prompts::canonical_key(text)
}

/// Whether `conversation` is already a canonical conversation key: ASCII letters, one `:` and digits only, so it holds
/// neither `~` nor `/`.
pub(super) fn is_canonical(conversation: &str) -> bool {
    canonical_conversation(conversation).as_deref() == Some(conversation)
}

/// Whether the bridge answers `conversation` under `cfg`, a configuration as `load_config` returns it: the inbound gate
/// admits it (its allow list, not denied), or it is the owner's private chat (closed-agent answers only that one).
pub(crate) fn conversation_admitted(cfg: &Value, conversation: &str) -> bool {
    crate::social_state::inbound_admitted(cfg, conversation)
        || crate::chat::is_owner_key(cfg, conversation)
}

/// The stored conversation values on an open connection, ordered by conversation and key; none on a store of version 1.
/// A row whose key the conversation registry does not have, whose conversation is not canonical, or whose value its
/// setting does not keep (`Setting::storable` of its global setting: a valid value, or none where the default is none,
/// which a reset stores) is skipped.
pub(super) fn read_values_checked(conn: &Connection) -> Result<Vec<Stored>, InspectError> {
    read_scoped_rows(conn, &mut std::collections::HashSet::new())
}

fn read_scoped_rows(conn: &Connection, invalid: &mut std::collections::HashSet<String>) -> Result<Vec<Stored>, InspectError> {
    if schema_version_checked(conn)? < 2 {
        return Ok(Vec::new());
    }
    let mut statement = conn
        .prepare("SELECT conversation, key, value, revision FROM conversation_settings ORDER BY conversation, key")
        .map_err(InspectError::from_sqlite)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)?))
        })
        .map_err(InspectError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(InspectError::from_sqlite)?;
    let mut values = Vec::new();
    for (conversation, key, text, revision) in rows {
        let Some(setting) = find_conversation(&key) else { continue };
        if !is_canonical(&conversation) {
            continue;
        }
        let Some(value) = serde_json::from_str::<Value>(&text).ok().and_then(|value| setting.global.storable(&value)) else {
            if key == AUTOMATIC_VISUAL_INPUT.key || key == CONVERSATION_ROUTE.key {
                invalid.insert(conversation);
            }
            continue;
        };
        values.push(Stored { setting, conversation, value, text, revision });
    }
    Ok(values)
}

fn read_values(conn: &Connection) -> Result<Vec<Stored>, String> {
    read_values_checked(conn).map_err(InspectError::into_message)
}

/// #162: the stored value of the conversation setting `key` for `conversation` (canonicalized), read through the store's
/// read-only connection, for a reader that runs when a turn starts: `Some` with the value its global setting keeps
/// (`Setting::storable`: `null` for none, which a reset stores where the default is none), else `None`:
/// an unknown key, a key that is not a conversation key, no store, a store of version 1, no row, a value the registry
/// does not keep, or a store that cannot be read. The caller then reads the global setting; a store problem never fails a
/// turn. It never writes, migrates or creates the store, and takes no gate.
pub(crate) fn conversation_value(context: &RuntimeContext, conversation: &str, key: &str) -> Option<Value> {
    conversation_value_checked(context, conversation, key).ok().flatten()
}

/// Permission checks must distinguish an absent override from an unreadable one.
pub(crate) fn conversation_value_checked(context: &RuntimeContext, conversation: &str, key: &str) -> Result<Option<Value>, String> {
    conversation_value_inner(context, conversation, key, None)
}

pub(crate) fn conversation_value_checked_now(
    context: &RuntimeContext,
    conversation: &str,
    key: &str,
    deadline: std::time::Instant,
) -> Result<Option<Value>, String> {
    conversation_value_inner(&context.without_read_retries(), conversation, key, Some(deadline))
}

fn conversation_value_inner(
    context: &RuntimeContext,
    conversation: &str,
    key: &str,
    deadline: Option<std::time::Instant>,
) -> Result<Option<Value>, String> {
    let setting = find_conversation(key);
    if setting.is_none() && key != "conversation.engine" {
        return Err(STORAGE_ERROR.into());
    }
    let conversation = canonical_conversation(conversation).ok_or(STORAGE_ERROR)?;
    let stored_key = setting.map_or(key, |s| s.key);
    let read = |conn: Option<&Connection>| {
        let Some(conn) = conn else { return Ok(None) };
        if schema_version_checked(conn)? < 2 {
            return Ok(None);
        }
        Ok(stored_row_sqlite(conn, &conversation, stored_key)
            .map_err(InspectError::from_sqlite)?
            .map(|(text, _)| text))
    };
    let text = match deadline {
        Some(deadline) => read_store_now(context, deadline, read),
        None => read_store(context, read),
    }?;
    let Some(text) = text else { return Ok(None) };
    let parsed = serde_json::from_str::<Value>(&text).map_err(|_| STORAGE_ERROR)?;
    let value = match setting {
        Some(setting) => setting.global.storable(&parsed),
        None => parsed.as_str().map(|s| Value::String(s.to_string())),
    };
    value.map(Some).ok_or_else(|| STORAGE_ERROR.into())
}

/// Invalid state cannot grant a lasting write. Missing overrides inherit
/// the global default in the same way as the conversation settings page.
fn temporary_value(
    db: Option<&Connection>,
    cfg: &Value,
    key: &str,
) -> Result<bool, InspectError> {
    Ok(scoped_switch_override(db, key, "conversation.temporary")?
        .unwrap_or_else(|| crate::settings::TEMPORARY.switch(cfg)))
}

/// Bound discovery and execution both check the current permission. An
/// unbound tool list can only apply the global defaults until a key arrives.
pub(crate) fn learning_allowed(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    key: Option<&str>,
) -> Result<bool, String> {
    learning_allowed_with(context, cfg, key, None)
}

/// Complete the scoped decision inside social approval without a retry wait.
pub(crate) fn learning_allowed_now(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    learning_allowed_with(Some(context), cfg, Some(key), Some(deadline))
}

fn learning_allowed_with(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    key: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<bool, String> {
    if crate::settings::LEARNING_MODE.read(cfg) == "disabled" {
        return Ok(false);
    }
    let Some((context, key)) = context.zip(key) else {
        return Ok(!crate::settings::TEMPORARY.switch(cfg));
    };
    let Some(key) = canonical_conversation(key) else { return Ok(false) };
    let read = |conn: Option<&Connection>| {
        temporary_value(conn, cfg, &key).map(|temporary| !temporary)
    };
    match deadline {
        Some(deadline) => read_store_bounded(context, deadline, Some(deadline), false, read),
        None => read_store(context, read),
    }
}

/// Background jobs bind the permission revision as well as its current
/// value, so a revoke and re-enable cannot revive a pending extraction.
pub(crate) fn temporary(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
) -> Result<(bool, i64), String> {
    read_store(context, |conn| temporary_snapshot(conn, cfg, key, true))
}

/// Deadline-bounded learning permission snapshot for an original's admission.
/// Pause/resume of scheduled Digest affects jobs, not the eligibility of originals.
pub(crate) fn learning_scope_within(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    deadline: std::time::Instant,
) -> Result<(bool, i64), String> {
    read_store_now(&context.without_read_retries(), deadline, |conn| {
        temporary_snapshot(conn, cfg, key, false)
    })
}

fn temporary_snapshot(
    db: Option<&Connection>,
    cfg: &Value,
    key: &str,
    include_schedule: bool,
) -> Result<(bool, i64), InspectError> {
    let scope = match db {
        Some(db) => super::read_snapshot_tx(db, |tx| learning_scope_snapshot(tx, key, include_schedule))?,
        None => LearningScope::default(),
    };
    Ok((scope.temporary(cfg), scope.revision))
}

#[derive(Default)]
pub(crate) struct LearningScope {
    temporary_override: Option<bool>,
    revision: i64,
}

impl LearningScope {
    fn temporary(&self, cfg: &Value) -> bool {
        self.temporary_override
            .unwrap_or_else(|| crate::settings::TEMPORARY.switch(cfg))
    }

    pub(crate) fn revision_if_allowed(&self, cfg: &Value) -> Option<i64> {
        (crate::settings::LEARNING_MODE.read(cfg) != "disabled" && !self.temporary(cfg))
            .then_some(self.revision)
    }
}

pub(super) fn learning_scope_snapshot(
    tx: &Connection,
    key: &str,
    include_schedule: bool,
) -> Result<LearningScope, InspectError> {
    let key = canonical_conversation(key)
        .ok_or_else(|| InspectError::Fatal(CONVERSATION_ERROR.into()))?;
    let temporary_override = scoped_switch_override(Some(tx), &key, "conversation.temporary")?;
    let revision = tx
        .query_row(
            "SELECT coalesce(max(id),0) FROM settings_audit
             WHERE key IN ('memory.learning.mode','memory.temporary')
                OR (scope=?1 AND key='conversation.temporary')
                OR (?2 AND key='memory.autoFlush.enabled')",
            params![key, include_schedule],
            |r| r.get(0),
        )
        .map_err(InspectError::from_sqlite)?;
    Ok(LearningScope { temporary_override, revision })
}

fn stored_row_sqlite(
    conn: &Connection,
    conversation: &str,
    key: &str,
) -> Result<Option<(String, i64)>, rusqlite::Error> {
    conn.query_row(
        "SELECT value, revision FROM conversation_settings WHERE conversation=?1 AND key=?2",
        params![conversation, key],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// A final model menu must distinguish inheritance from unreadable permission.
/// Reuse the global settings transaction, including its original deadline.
pub(super) fn submitted_voice_override(
    conn: &Connection,
    key: &str,
) -> Result<Option<bool>, InspectError> {
    scoped_switch_override(Some(conn), key, crate::settings::CONVERSATION_VOICE_TTS.key)
}

fn scoped_switch_override(
    conn: Option<&Connection>,
    key: &str,
    setting: &str,
) -> Result<Option<bool>, InspectError> {
    let Some(conn) = conn else { return Ok(None) };
    if schema_version_checked(conn)? < 2 {
        return Ok(None);
    }
    let key = canonical_conversation(key)
        .ok_or_else(|| InspectError::Fatal(CONVERSATION_ERROR.to_string()))?;
    let row = stored_row_sqlite(conn, &key, setting)
        .map_err(InspectError::from_sqlite)?;
    row.map(|(text, _)| {
        serde_json::from_str::<bool>(&text)
            .map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_string()))
    })
    .transpose()
}

/// The stored text and revision of `key` for `conversation`, read in the caller's transaction.
fn stored_row(
    conn: &Connection,
    conversation: &str,
    key: &str,
) -> Result<Option<(String, i64)>, (u16, String)> {
    stored_row_sqlite(conn, conversation, key).map_err(|_| (503, STORAGE_ERROR.to_string()))
}

/// Writes one change of `conversation`'s value of `setting` and its audit row (scope: the conversation) in the caller's
/// transaction: `new` is the text to store, `None` removes it. Returns the stored revision (0 when removed). The
/// revision continues from the stored row or, without one, after this conversation's audit rows of the setting, so it
/// is never reused (the global rule of `record_change`, per conversation).
fn record_change(
    conn: &Connection,
    setting: &ConversationSetting,
    conversation: &str,
    old: Option<(String, i64)>,
    new: Option<&str>,
    actor: &str,
    source: &str,
) -> Result<i64, (u16, String)> {
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let at = now_ms();
    let revision = match new {
        Some(text) => {
            let revision = match &old {
                Some((_, revision)) => revision + 1,
                None => {
                    let changes: i64 = conn
                        .query_row(
                            "SELECT count(*) FROM settings_audit WHERE scope=?1 AND key=?2",
                            params![conversation, setting.key],
                            |row| row.get(0),
                        )
                        .map_err(failed)?;
                    changes + 1
                }
            };
            conn.execute(
                "INSERT INTO conversation_settings(conversation, key, value, revision, updated_ms, updated_by)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(conversation, key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
                 updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
                params![conversation, setting.key, text, revision, at, actor],
            )
            .map_err(failed)?;
            revision
        }
        None => {
            conn.execute(
                "DELETE FROM conversation_settings WHERE conversation=?1 AND key=?2",
                params![conversation, setting.key],
            )
            .map_err(failed)?;
            0
        }
    };
    #[cfg(test)]
    if super::FAIL_BEFORE_AUDIT.with(|fail| fail.replace(false)) {
        return Err((503, STORAGE_ERROR.to_string()));
    }
    conn.execute(
        "INSERT INTO settings_audit(at_ms, actor, source, scope, key, old_value, new_value, request_id)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![at, actor, source, conversation, setting.key, old.map(|(old_text, _)| old_text), new, request_id(at)],
    )
    .map_err(failed)?;
    Ok(revision)
}

/// The checks every conversation write makes before it writes: a canonical conversation
/// key (else 400) and a setting of the conversation registry (else 400).
fn conversation_setting(
    _context: &RuntimeContext,
    conversation: &str,
    key: &str,
) -> Result<&'static ConversationSetting, (u16, String)> {
    if !is_canonical(conversation) {
        return Err((400, CONVERSATION_ERROR.to_string()));
    }
    find_conversation(key).ok_or((400, "unknown setting".to_string()))
}

/// Check the identity of the selected override inside its write transaction,
/// including the latest audit change if an earlier reset removed the row.
/// A null route default is explicitly stored. Other resets resume inheritance.
pub(crate) fn edit_conversation(
    context: &RuntimeContext,
    conversation: &str,
    key: &str,
    value: Option<&Value>,
    actor: &str,
    source: &str,
    expected: Option<&str>,
) -> Result<Applied, (u16, String)> {
    let setting = conversation_setting(context, conversation, key)?;
    let value = match value {
        Some(raw) => Some(setting.normalize(raw).ok_or_else(|| (400, setting.refusal(raw)))?),
        None if setting.global.default_value().is_null() => Some(Value::Null),
        None => None,
    };
    let text = value.as_ref().map(Value::to_string);
    write_conversation(context, |conn| {
        let old = stored_row(conn, conversation, key)?;
        if let Some(expected) = expected {
            super::edit_revision::check_edit(conn, conversation, key, old.as_ref().map(|row| row.1), expected)?;
        }
        let changed = old.as_ref().map(|row| &row.0) != text.as_ref();
        let revision = if changed {
            record_change(conn, setting, conversation, old, text.as_deref(), actor, source)?
        } else {
            old.map_or(0, |row| row.1)
        };
        Ok(Applied {
            value: value.unwrap_or(Value::Null),
            revision,
            changed,
            removed_decision_route: None,
        })
    })
}

#[cfg(test)]
pub(crate) fn apply_conversation(
    context: &RuntimeContext,
    conversation: &str,
    key: &str,
    value: &Value,
    actor: &str,
    source: &str,
) -> Result<Applied, (u16, String)> {
    edit_conversation(context, conversation, key, Some(value), actor, source, None)
}

#[cfg(test)]
pub(crate) fn reset_conversation(
    context: &RuntimeContext,
    conversation: &str,
    key: &str,
    actor: &str,
) -> Result<Applied, (u16, String)> {
    edit_conversation(context, conversation, key, None, actor, "reset", None)
}

/// Undoes a conversation's history entry for `store::undo`, in its transaction, with the global rules for that
/// conversation and setting: 409 and nothing written unless the entry's setting is in the conversation registry, its
/// scope is canonical, its source is eligible (`access`, `migration` and `switch-rollback` are excluded), and the store
/// is version 2. A later audit row for the same conversation and setting, a changed stored value, or a prior value
/// the registry cannot store also gives 409. An old value of JSON null is restored where the global setting has no
/// default. An absent old row removes the stored value and needs no admission. Restoring a row requires admission
/// under the loaded runtime configuration (`conversation_admitted` on `load_config`, returning 503 when it is
/// unavailable or cannot be normalized, matching conversation set and reset). A successful undo writes one scoped
/// audit row with source `undo`.
pub(super) fn undo_entry(
    conn: &Connection,
    context: &RuntimeContext,
    file: &Value,
    entry: i64,
    row: (String, String, String, Option<String>, Option<String>),
    actor: &str,
) -> Result<Undone, (u16, String)> {
    let (conversation, key, source, old_text, new_text) = row;
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let setting = find_conversation(&key)
        .filter(|_| is_canonical(&conversation) && !matches!(source.as_str(), ACCESS_SOURCE | "migration" | "switch-rollback"))
        .ok_or((409, NOT_UNDOABLE_ERROR.to_string()))?;
    if schema_version(conn).map_err(|error| (503, error))? < 2 {
        return Err((409, NOT_UNDOABLE_ERROR.to_string()));
    }
    let later: i64 = conn
        .query_row(
            "SELECT count(*) FROM settings_audit WHERE scope=?1 AND key=?2 AND id>?3",
            params![conversation, setting.key, entry],
            |row| row.get(0),
        )
        .map_err(failed)?;
    let current = stored_row(conn, &conversation, setting.key)?;
    if later > 0 || current.as_ref().map(|(text, _)| text.as_str()) != new_text.as_deref() {
        return Err((409, CHANGED_SINCE_ERROR.to_string()));
    }
    let restored = old_text
        .map(|text| {
            serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| setting.global.storable(&value))
                .ok_or((409, OLD_VALUE_REFUSED_ERROR.to_string()))
        })
        .transpose()?;
    if restored.is_some() {
        // Only an admitted conversation gets a value: an undo that would store one checks admission with
        // `conversation_admitted` on `load_config` (the caller holds the configuration gate), returning 503 when the
        // runtime configuration cannot be loaded or normalized, as a set or reset does; one that removes a value stays
        // allowed.
        let (cfg, _) = held_configuration(conn, context, file)?
            .ok_or_else(|| (503, CONFIG_ERROR.to_string()))?;
        if !conversation_admitted(&cfg, &conversation) {
            return Err((409, NOT_ADMITTED_ERROR.to_string()));
        }
    }
    let restored_text = restored.as_ref().map(Value::to_string);
    record_change(conn, setting, &conversation, current, restored_text.as_deref(), actor, "undo")?;
    Ok(Undone { key: setting.key, conversation: Some(conversation), stored: restored })
}

/// Read the transaction's own policy without opening a second connection under the store gate.
fn held_configuration(
    conn: &Connection, context: &RuntimeContext, file: &Value,
) -> Result<Option<(Value, Value)>, (u16, String)> {
    let held = read_stored_values_checked(conn).map_err(|e| (503, e.into_message()))?;
    let mut document = file.clone();
    super::overlay_values(&mut document, &held);
    super::check_policy_parents(file).and_then(|()| super::check_policy_fields(&document))
        .map_err(|error| (503, error))?;
    let Ok(effective) = context.normalized_config(&document) else { return Ok(None) };
    Ok(Some((effective, json!({"ownerQQ": OWNER.read(&document)}))))
}

/// Whether `conversation` is admitted in the held transaction: the inbound gate admits it, or it is the configured
/// owner's private chat (so the admin agent mode's owner never takes the configured owner's chat away).
fn admitted_held(effective: &Value, configured: &Value, conversation: &str) -> bool {
    conversation_admitted(effective, conversation) || crate::chat::is_owner_key(configured, conversation)
}

/// Clears, in the caller's transaction (a write that changed an access setting, `write_conversation`), the stored value of
/// every conversation that is no longer admitted: the row is removed with one audit row each (actor `system`, source
/// `access`, scope the conversation; never undone). Admission is decided on the configuration that write leaves:
/// the bootstrap document with this transaction's overlay, normalized as `load_config` does;
/// the owner's private chat counts by the owner setting too, so the admin agent mode's owner never clears the
/// configured owner's chat. A configuration the runtime cannot normalize clears nothing (the next access change looks
/// again); a `config.json` that cannot be read refuses the write (503).
pub(super) fn clear_unadmitted(conn: &Connection, context: &RuntimeContext, file: &Value) -> Result<(), (u16, String)> {
    let values = read_values(conn).map_err(|error| (503, error))?;
    if values.is_empty() {
        return Ok(());
    }
    let Some((effective, configured)) = held_configuration(conn, context, file)? else { return Ok(()) };
    for stored in values {
        if admitted_held(&effective, &configured, &stored.conversation) {
            continue;
        }
        let old = Some((stored.text, stored.revision));
        record_change(conn, stored.setting, &stored.conversation, old, None, SEED_ACTOR, ACCESS_SOURCE)?;
    }
    #[cfg(test)]
    if super::FAIL_AFTER_CLEAR.with(|fail| fail.replace(false)) {
        return Err((503, STORAGE_ERROR.to_string()));
    }
    Ok(())
}

/// The conversation scope as the console lists it: each conversation setting with its scope, label, hint, group and
/// when it applies (its global setting's), type and options (`SettingKind::view`), default and global setting; and
/// each conversation that is admitted (`admitted`, which the caller works out from the configuration) or holds a
/// stored value, sorted by key. Per conversation: whether it is admitted, and per setting the stored value (`null` when
/// none), `storedNone` (`true` when `null` is explicitly stored to override the global default rather than unset), and
/// `value`, the stored value or else the global setting's value on the loader's document. `storeError` says why stored
/// values cannot be read.
pub(super) fn build_view(
    document: &Value,
    values: &[Stored],
    admitted: &[String],
    store_error: Option<String>,
) -> Value {
    let mut conversations: Vec<String> = admitted.iter().filter(|key| is_canonical(key)).cloned().collect();
    conversations.extend(values.iter().map(|stored| stored.conversation.clone()));
    conversations.sort();
    conversations.dedup();
    let settings: Vec<Value> = conversation_registry()
        .map(|setting| {
            json!({
                "key": setting.key,
                "scope": "conversation",
                "group": setting.global.group,
                "label": setting.label,
                "hint": setting.hint,
                "applies": setting.global.applies,
                "kind": setting.global.kind.view(),
                "default": setting.global.default_value(),
                "global": setting.global.key,
            })
        })
        .collect();
    let rows: Vec<Value> = conversations
        .iter()
        .map(|conversation| {
            let mut entries = Map::new();
            for setting in conversation_registry() {
                let stored = values
                    .iter()
                    .find(|stored| stored.setting.key == setting.key && stored.conversation == *conversation)
                    .map(|stored| stored.value.clone());
                let stored_none = stored.as_ref().is_some_and(Value::is_null);
                let value = stored.clone().unwrap_or_else(|| {
                    if setting.key == AUTOMATIC_VISUAL_INPUT.key {
                        setting.global.default_value()
                    } else if setting.key == crate::settings::CONVERSATION_FORWARD_LONG_REPLIES.key {
                        json!("inherit")
                    } else {
                        setting.global.read(document)
                    }
                });
                entries.insert(
                    setting.key.to_string(),
                    json!({"stored": stored, "storedNone": stored_none, "value": value}),
                );
            }
            let mut row = json!({"conversation": conversation, "admitted": admitted.contains(conversation), "settings": entries});
            if row["admitted"] == true {
                row["automaticVisualInputStatus"] = json!("unavailable");
            }
            row
        })
        .collect();
    let mut reply = json!({"ok": true, "settings": settings, "conversations": rows});
    if let Some(error) = store_error {
        reply["storeError"] = json!(error);
    }
    reply
}

pub(crate) enum VisualPolicy {
    Other,
    Denied(&'static str),
    Enabled(Box<VisualPermission>),
}

// Ephemeral only. Never derive Debug or serialize this binding.
#[derive(PartialEq, Eq)]
pub(crate) struct VisualPermission {
    pub(crate) conversation: String,
    pub(crate) revision: i64,
    pub(crate) id: String,
    pub(crate) model: String,
    pub(crate) endpoint: String,
    pub(crate) credential: [u8; 32],
    pub(crate) bytes: Option<usize>,
    pub(crate) pixels: u64,
    pub(crate) input_capacity: u64,
    pub(crate) count: usize,
}

impl VisualPolicy {
    fn status(&self) -> &'static str {
        match self {
            Self::Other => "ineligibleRoute",
            Self::Denied(reason) => reason,
            Self::Enabled(_) => "enabled",
        }
    }
}

fn visual_policy(
    key: &str,
    revision: i64,
    raw: &Value,
    document: &Value,
    endpoint: Option<&super::ModelEndpointSnapshot>,
    route: &Value,
    enabled: bool,
) -> VisualPolicy {
    use crate::settings::{HARNESS_API_BASE_URL, MEDIA_BYTES, MEDIA_COUNT, MEDIA_PIXELS};
    use sha2::{Digest, Sha256};
    use VisualPolicy::{Denied, Other};
    let first = &crate::settings::HARNESS_FIRST_ROUTE;
    if first.found_in(document).is_some_and(|value| first.storable(value).is_none()) {
        return Denied("unavailable");
    }
    let Ok(chain) = routes::chain(document) else { return Denied("unavailable") };
    let primary = &routes::conversation_order(&chain, route.as_str())[0];
    if !primary.visual_model() {
        return Other;
    }
    if primary.protocol != routes::Protocol::ChatCompletions {
        return Denied("ineligibleRoute");
    }
    match document.pointer("/harness/imageInput") {
        Some(Value::Bool(false)) => return Denied("globalDisabled"),
        Some(Value::Bool(true)) | None => (),
        Some(_) => return Denied("unavailable"),
    }
    if !enabled {
        return Denied("disabled");
    }
    let Some(service) = endpoint.filter(|e| !e.stored_url_suppressed) else { return Denied("unavailable") };
    let Some(base) = service.effective_endpoint.as_deref() else { return Denied("unavailable") };
    // The resolver validates and screens explicit URLs. Only absence or a
    // reset may use the dependency endpoint for automatic visual input.
    if service.effective_source == Some(super::ModelEndpointSource::Dependencies)
        && HARNESS_API_BASE_URL.found_in(document).is_some_and(|v| !v.is_null())
    {
        return Denied("unavailable");
    }
    let Ok(url) = url::Url::parse(base) else { return Denied("unavailable") };
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    if host.split('.').any(|label| label.starts_with("coding") || label.starts_with("token-plan") || label.starts_with("tokenplan")) {
        return Denied("ineligibleRoute");
    }
    let Some(credential) = service.harness_api_key() else { return Denied("unavailable") };
    // The text budget drops invalid entries. Only a genuinely unlisted
    // primary may inherit the default window for automatic visual input.
    let window = crate::harness::budget::window(document, &primary.id);
    if crate::settings::HARNESS_CONTEXT_TOKENS.found_in(document).is_some_and(|limits| {
        !limits.is_object() || limits.get(&primary.id).is_some_and(|n| n.as_u64() != Some(window))
    }) {
        return Denied("unavailable");
    }
    // A stored sibling can replace a null parent. Check the file's structure
    // before trusting the effective settings, which may have valid overrides.
    if ["/harness", "/socialV2", "/socialV2/media"].iter().any(|p| raw.pointer(p).is_some_and(|v| !v.is_object()))
        || [MEDIA_BYTES, MEDIA_COUNT, MEDIA_PIXELS].iter().any(|setting| {
            setting.found_in(document).is_some_and(|v| setting.storable(v).is_none())
        })
    {
        return Denied("unavailable");
    }
    let explicit = |setting: &crate::settings::Setting| setting.found_in(document)
        .map(|_| setting.integer(document) as usize);
    VisualPolicy::Enabled(Box::new(VisualPermission {
        conversation: key.to_owned(),
        revision,
        id: primary.id.clone(),
        model: primary.model.clone(),
        endpoint: crate::runtime::model_openai_endpoint(base),
        credential: Sha256::digest(credential.as_bytes()).into(),
        bytes: explicit(&MEDIA_BYTES),
        pixels: MEDIA_PIXELS.integer(document) as u64,
        input_capacity: crate::harness::budget::input_capacity(window, primary, primary.max_output_tokens),
        count: explicit(&MEDIA_COUNT).unwrap_or(crate::media::visual::MAX_IMAGES + crate::media::visual::MAX_VIDEOS),
    }))
}

// A missing override inherits. An unreadable override or a stale store cannot grant
// access. A reset removes its row but retains its audit identity.
pub(crate) fn visual_input(
    context: &RuntimeContext, key: &str, deadline: std::time::Instant,
) -> Result<VisualPolicy, String> {
    visual_input_for(context, key, deadline, false, VisualRead::Immediate).map(|(policy, _)| policy)
}

#[derive(Clone, Copy)]
pub(crate) enum VisualRead {
    Preflight,
    Immediate,
}

pub(crate) fn visual_input_for(
    context: &RuntimeContext, key: &str, deadline: std::time::Instant, wake: bool, phase: VisualRead,
) -> Result<(VisualPolicy, crate::media::visual::wake::Access), String> {
    let context = context.without_read_retries();
    let raw = super::raw_config(&context)?;
    let disk = super::read_harness_key_within(&context, Some(deadline))?;
    let read = |db: Option<&Connection>| {
        super::migration::require_live_store(&context, &raw, db).map_err(InspectError::Fatal)?;
        let mut document = raw.clone();
        let mut revision = 0;
        let mut access = crate::media::visual::wake::Access::default();
        let mut selected = None;
        if let Some(tx) = db {
            #[cfg(test)]
            super::check_overlay_hook(tx)?;
            let stored = super::read_overlay(tx, Some(deadline), true)?;
            super::overlay_policy_checked(&mut document, &stored).map_err(InspectError::Fatal)?;
            if schema_version_checked(tx)? >= 2 {
                selected = stored_row_sqlite(tx, key, CONVERSATION_ROUTE.key)
                    .map_err(InspectError::from_sqlite)?
                    .map(|(text, _)| serde_json::from_str(&text).ok()
                        .and_then(|v| CONVERSATION_ROUTE.global.storable(&v))
                        .ok_or_else(|| InspectError::Fatal(STORAGE_ERROR.into())))
                    .transpose()?;
            }
            revision = tx.query_row(
                "SELECT coalesce(max(id),0) FROM settings_audit
                 WHERE (scope=?1 AND key IN ('conversation.automaticVisualInput','conversation.route'))
                    OR key IN ('harness.firstRoute','harness.routes','harness.model','harness.apiBaseUrl',
                               'harness.apiKey','harness.contextTokens','socialV2.media.maxBytes','socialV2.media.maxCount',
                               'socialV2.media.maxPixels','allow.private','allow.groups','deny.private',
                               'deny.groups','ownerQQ','rollout.rustGroups')",
                [key], |row| row.get(0),
            ).map_err(InspectError::from_sqlite)?;
            if wake {
                access = crate::media::visual::wake::Access::from_config(&raw, &document);
                let mut query = tx.prepare(
                    "SELECT key,max(id) FROM settings_audit WHERE key GLOB 'socialV2.tools.*' GROUP BY key"
                ).map_err(InspectError::from_sqlite)?;
                let mut rows = query.query([]).map_err(InspectError::from_sqlite)?;
                while let Some(row) = rows.next().map_err(InspectError::from_sqlite)? {
                    let key = row.get::<_, String>(0).map_err(InspectError::from_sqlite)?;
                    access.set_revision(&key, row.get(1).map_err(InspectError::from_sqlite)?);
                }
            }
        } else if wake {
            access = crate::media::visual::wake::Access::from_config(&raw, &document);
        }
        let enabled = scoped_switch_override(db, key, AUTOMATIC_VISUAL_INPUT.key)?.unwrap_or(true);
        let route = selected.unwrap_or_else(|| crate::settings::HARNESS_FIRST_ROUTE.read(&document));
        let service = super::resolve_model_endpoint_in_conn(db, Some(&raw), context.dependency_url("model"), disk.clone())?;
        Ok((visual_policy(key, revision, &raw, &document, Some(&service), &route, enabled), access))
    };
    super::read_store_timed(&context, deadline, matches!(phase, VisualRead::Preflight), |conn| match conn {
        Some(conn) => super::read_snapshot_tx(conn, |tx| read(Some(tx))),
        None => read(None),
    })
}

pub(crate) fn conversation_view(context: &RuntimeContext, admitted: &[String]) -> Result<Value, (u16, String)> {
    let raw = super::raw_config(context).map_err(|_| (503, CONFIG_ERROR.to_string()))?;
    let disk_key = super::harness_credential(context);
    let read = |conn: Option<&Connection>| {
        super::migration::require_live_store(context, &raw, conn).map_err(InspectError::Fatal)?;
        let mut invalid = std::collections::HashSet::new();
        let mut document = raw.clone();
        let (values, edits) = match conn {
            None => (Vec::new(), super::edit_revision::Snapshot::default()),
            Some(tx) => {
                super::overlay_policy_checked(&mut document, &super::read_overlay(tx, None, true)?)
                    .map_err(InspectError::Fatal)?;
                (read_scoped_rows(tx, &mut invalid)?, super::edit_revision::conversations(tx)?)
            }
        };
        let endpoint = super::resolve_model_endpoint_in_conn(
            conn, Some(&raw), context.dependency_url("model"), disk_key.clone(),
        ).ok();
        Ok((document, values, edits, invalid, endpoint))
    };
    let result = read_store(context, |conn| match conn {
        None => read(None),
        Some(conn) => super::read_snapshot_tx(conn, |tx| read(Some(tx))),
    });
    let (document, values, edits, invalid, endpoint) = match result {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(build_view(&raw, &[], admitted, Some(error))),
    };
    let mut view = build_view(&document, &values, admitted, None);
    for row in view["conversations"].as_array_mut().into_iter().flatten() {
        if row["admitted"] == true && row["conversation"].as_str().is_some_and(|key| !invalid.contains(key)) {
            row["automaticVisualInputStatus"] = json!(visual_policy(
                row["conversation"].as_str().unwrap_or_default(), 0,
                &raw, &document, endpoint.as_ref(), &row["settings"][CONVERSATION_ROUTE.key]["value"],
                row["settings"][AUTOMATIC_VISUAL_INPUT.key]["value"] == true,
            ).status());
        }
    }
    let mut revisions = Map::new();
    for conversation in admitted.iter().filter(|key| is_canonical(key)) {
        let mut keys = Map::new();
        for setting in conversation_registry() {
            let identity = format!("{conversation}/{}", setting.key);
            keys.insert(setting.key.into(), Value::String(edits.revision(&identity)));
        }
        revisions.insert(conversation.clone(), Value::Object(keys));
    }
    view["editRevisions"] = Value::Object(revisions);
    Ok(view)
}
