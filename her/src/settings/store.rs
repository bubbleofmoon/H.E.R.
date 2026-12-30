//! The settings store `data/settings.db`: its gate, inspection, schema, seed, apply, reset, undo, history and
//! view, the overlay the configuration loader applies, and the registry helpers of the console's `config.json` writers
//! (`console_changes`, `apply_changes`, `keep_file_members`, `keep_registry_values`, `registry_free`). The values kept per
//! conversation (#218, schema version 2) are in `store/conversation.rs`. The module root (`settings.rs`) re-exports what
//! callers use; the contract is described there.

#[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
use crate::runtime::submission_trace::{stage, transient, Stage};

mod conversation;
mod edit_revision;
mod migration;
mod policy;

pub(crate) use edit_revision::REVISION_CONFLICT;
pub(crate) use migration::{migrate_settings_under_config_gate, migration_needed, original_settings_config, verify_archive_store, POLICY_BINDING};
pub(crate) use policy::{apply_policy_changes, apply_policy_undo, policy_undo_changes, PolicyChange, PolicyReceipt};
use migration::STORE_REQUIRED;

#[cfg(test)]
pub(crate) use conversation::{apply_conversation, reset_conversation};
pub(crate) use conversation::{
    canonical_conversation, conversation_admitted, conversation_value, conversation_value_checked,
    conversation_value_checked_now, conversation_view, edit_conversation, learning_allowed, learning_allowed_now, temporary, learning_scope_within, CONVERSATION_ERROR,
};
pub(crate) use conversation::{LearningScope, visual_input, visual_input_for, VisualPolicy, VisualPermission, VisualRead};

use super::{
    find, find_conversation, registry, Setting, ADMINISTRATOR_PASSWORD,
    HARNESS_API_BASE_URL, HARNESS_API_KEY, HARNESS_ROUTES, OWNER, VOICE_TTS_EMOTION_REFS, WEB_SEARCH_API_KEY,
    WEB_SEARCH_API_KEYS_DEEPSEEK, WEB_SEARCH_API_KEYS_TAVILY,
};
use super::registry::{ALLOW_GROUPS, ALLOW_PRIVATE, ROLLOUT_GROUPS};
use crate::guarded_fs::file_link_count;
use crate::media::visual::wake::tool_index;
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

const DB: &str = "settings.db";
const SIDECARS: [&str; 3] = ["settings.db-wal", "settings.db-shm", "settings.db-journal"];
pub(crate) const STORE_SIDECARS: [&str; 3] = SIDECARS;
/// Global settings start at v1, conversation settings need v2, and durable console authentication needs v3.
const SCHEMA_VERSION: i64 = 3;
const SECRET_MARKER: &str = "(hidden)";
const SNOWLUMA_AUDIT_SECRET_MARKER: &str = "(已隐藏)";
const SNOWLUMA_ACTOR: &str = "snowluma-heal";
const SNOWLUMA_ACCESS_TOKEN_KEY: &str = "snowluma.accessToken";
const SNOWLUMA_WS_ACCESS_TOKEN_KEY: &str = "snowluma.wsAccessToken";
const SNOWLUMA_WS_URL_KEY: &str = "snowluma.wsUrl";
const SNOWLUMA_HTTP_URL_KEY: &str = "snowluma.httpUrl";
const SNOWLUMA_FIELDS: [(&str, &str); 4] = [
    (SNOWLUMA_ACCESS_TOKEN_KEY, "/snowluma/accessToken"),
    (SNOWLUMA_WS_ACCESS_TOKEN_KEY, "/snowluma/wsAccessToken"),
    (SNOWLUMA_WS_URL_KEY, "/snowluma/wsUrl"),
    (SNOWLUMA_HTTP_URL_KEY, "/snowluma/httpUrl"),
];
const SCRUBBED_ENDPOINT_HASHES_KEY: &str = "__scrubbed.harness.apiBaseUrl";
const KNOWN_SECRET_HASHES_KEY: &str = "__scrubbed.knownSecretHashes";
const SCRUB_CLEANUP_PENDING_KEY: &str = "__scrubbed.pendingCleanup";
const UNSEEDED_ROUTES_MARKER_KEY: &str = "__unseeded.harness.routes";
const MANAGED_PASSWORD_ERROR: &str = "setting is managed by console authentication";
pub(crate) const STORAGE_ERROR: &str = "settings storage is unavailable";
pub(crate) const NEWER_SCHEMA_ERROR: &str = "settings database is newer than this release";
const UNSUPPORTED_SCHEMA_ERROR: &str = "settings database version is not supported";
/// The configuration file the store seeds from (`RuntimeArea::Config`).
const CONFIG: &str = "config.json";
const CONFIG_ERROR: &str = "runtime config is unavailable";
/// Who a seeded value is recorded as (`updated_by` and the audit actor); the audit source is `migration`.
const SEED_ACTOR: &str = "system";

#[cfg(test)]
type SchemaReadProbe = Box<dyn FnOnce(&Connection) -> rusqlite::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Makes the next change (`apply`, `reset` or `undo`) on this thread fail after it wrote the value and before the
    /// audit row.
    pub(crate) static FAIL_BEFORE_AUDIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Publish a first schema between the reader's version and table checks.
    pub(crate) static BEFORE_FRESH_SCHEMA_CHECK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    static AFTER_SCHEMA_VERSION: std::cell::Cell<Option<SchemaReadProbe>> =
        const { std::cell::Cell::new(None) };
    /// Makes the next store write on this thread panic just before its commit, as a crash there would (#154).
    pub(crate) static PANIC_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the next look at an undo's entry (`preview`) on this thread fail as a store that cannot be read right now
    /// would (503); the look after it succeeds (#154).
    pub(crate) static FAIL_UNDO_LOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the next migration to schema version 2 on this thread fail after it created `conversation_settings` and
    /// before its transaction commits, as a crash midway would (#218).
    pub(crate) static FAIL_MIGRATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the next clear of unadmitted conversations' values on this thread fail after it removed them and before
    /// the commit, as a crash there would (#218).
    pub(crate) static FAIL_AFTER_CLEAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the post-delete second `checkpoint_wal_truncate` inside `write_store` fail on this thread.
    pub(crate) static FAIL_SECOND_WAL_TRUNCATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Counts attempts to switch the store to WAL that met another connection's lock (test hook for the retry).
#[cfg(test)]
pub(crate) static WAL_SWITCH_BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The result of one `apply` or `reset`.
pub(crate) struct Applied {
    pub value: Value,
    pub revision: i64,
    pub changed: bool,
    /// Populated when a `harness.routes` change removes the configured `harness.decision.route` from the active chain.
    pub removed_decision_route: Option<String>,
}

/// Applies a pre-read set of registry values over `document`, leaving non-object parents untouched.
pub(crate) fn overlay_values(document: &mut Value, values: &[(&'static Setting, Value)]) {
    if document.is_object() {
        for (setting, value) in values {
            set_at(document, setting.pointer, value.clone());
        }
    }
}

/// A parent which cannot carry a policy row must never turn a durable guard into its default.
fn check_policy_parents(document: &Value) -> Result<(), String> {
    if !document.is_object() {
        return Err(CONFIG_ERROR.to_owned());
    }
    for setting in registry().filter(|setting| setting.confirmed()) {
        let mut pointer = setting.pointer;
        while let Some((parent, _)) = pointer.rsplit_once('/') {
            if parent.is_empty() {
                break;
            }
            if document.pointer(parent).is_some_and(|v| !v.is_object()) {
                return Err(format!("config.json cannot hold {}", setting.key));
            }
            pointer = parent;
        }
    }
    Ok(())
}

fn check_policy_fields(document: &Value) -> Result<(), String> {
    for setting in registry().filter(|s| s.confirmed()) {
        let Some(value) = setting.found_in(document) else { continue };
        // Oversized and noncanonical lists remain file-backed with their legacy semantics.
        // A non-array allow or deny list must never be interpreted as unrestricted.
        let invalid = if setting.access() {
            setting.key != OWNER.key && !value.is_null() && !value.is_array()
        } else {
            setting.key != ROLLOUT_GROUPS.key && !value.is_boolean()
        };
        if invalid {
            return Err(format!("invalid policy value for {}", setting.key));
        }
    }
    Ok(())
}

/// Validate the same policy before and after applying live or archived settings.
pub(crate) fn overlay_policy_checked(document: &mut Value, values: &[(&'static Setting, Value)]) -> Result<(), String> {
    check_policy_parents(document)?;
    overlay_values(document, values);
    check_policy_fields(document)
}

/// A rejected scalar stays on disk for correction. It must not become a live prompt,
/// model name or search parameter just because no SQLite row has replaced it.
fn retained_text(setting: &Setting, document: &Value) -> bool {
    !setting.secret && !setting.confirmed() && setting.key != HARNESS_API_BASE_URL.key
        && setting.found_in(document).is_some_and(Value::is_string)
}

const WAKE_READ_EXPIRED: &str = "wake briefing read budget expired";

fn check_read_deadline(deadline: Option<std::time::Instant>) -> Result<(), InspectError> {
    if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        stage(Stage::Deadline);
        return Err(InspectError::Fatal(WAKE_READ_EXPIRED.to_string()));
    }
    Ok(())
}

pub(crate) fn overlay_checked(context: &RuntimeContext, document: &mut Value) -> Result<(), String> {
    overlay_checked_inner(
        context,
        document,
        std::time::Instant::now() + WAL_SWITCH_WAIT,
        None,
        true,
        None,
        None,
    )
    .map(|_| ())
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static OVERLAY_SNAPSHOT_SQL_HOOK: std::cell::RefCell<
        Option<Box<dyn FnMut(&Connection) -> Result<(), rusqlite::Error>>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn check_overlay_hook(conn: &Connection) -> Result<(), InspectError> {
    OVERLAY_SNAPSHOT_SQL_HOOK
        .with(|slot| slot.borrow_mut().as_mut().map(|hook| hook(conn)))
        .transpose()
        .map_err(InspectError::from_sqlite)?;
    Ok(())
}

/// Deadline-bounded variant of [`overlay_checked`] that bounds retries, busy waits, and SQLite
/// statement execution inside a single Wake deadline.
pub(crate) fn overlay_checked_within(
    context: &RuntimeContext,
    document: &mut Value,
    deadline: std::time::Instant,
) -> Result<(), String> {
    if std::time::Instant::now() >= deadline {
        return Err(WAKE_READ_EXPIRED.to_string());
    }
    overlay_checked_inner(context, document, deadline, Some(deadline), true, None, None)
        .map(|_| ())
}

/// Resolve the Wake's optional speech grant without starting a fresh retry
/// allowance. A missing row can inherit the global grant. A failed read cannot.
pub(crate) fn wake_voice_enabled(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let global = super::VOICE_TTS_ENABLED.switch(cfg);
    read_store_bounded(context, deadline, Some(deadline), false, |conn| {
        let Some(conn) = conn else {
            migration::require_live_store(context, cfg, None).map_err(InspectError::Fatal)?;
            return Ok(global);
        };
        her_memory::run_sql_within(conn, deadline, || {
            read_snapshot_tx(conn, |tx| {
                migration::require_live_store(context, cfg, Some(tx)).map_err(InspectError::Fatal)?;
                Ok(conversation::submitted_voice_override(tx, key)?.unwrap_or(global))
            })
        })
        .map_err(|_| InspectError::Fatal(WAKE_READ_EXPIRED.into()))?
    })
}

/// The final authorization snapshot must not queue behind a writer.
/// An interrupted SQLite open gets at most one immediate fresh snapshot.
pub(crate) fn overlay_checked_now(
    context: &RuntimeContext,
    document: &mut Value,
    deadline: std::time::Instant,
    voice_conversation: Option<&str>,
    learning_conversation: Option<&str>,
) -> Result<Option<LearningScope>, String> {
    overlay_checked_inner(
        context, document, deadline, Some(deadline), false, voice_conversation, learning_conversation,
    )
}

fn overlay_checked_inner(
    context: &RuntimeContext,
    document: &mut Value,
    retry_deadline: std::time::Instant,
    hard_deadline: Option<std::time::Instant>,
    retry: bool,
    voice_conversation: Option<&str>,
    learning_conversation: Option<&str>,
) -> Result<Option<LearningScope>, String> {
    let retained: Vec<_> = registry().filter(|s| retained_text(s, document)).collect();
    let overlay = read_store_bounded(context, retry_deadline, hard_deadline, retry, |conn| {
        check_read_deadline(hard_deadline)?;
        match conn {
            None => {
                migration::require_live_store(context, document, None)
                    .map_err(InspectError::Fatal)?;
                Ok((Vec::new(), Vec::new(), Vec::new(), learning_conversation.map(|_| LearningScope::default())))
            }
            Some(conn) => {
                let guard = match hard_deadline {
                    Some(dl) => Some(
                        her_memory::SqlDeadlineGuard::arm(conn, dl)
                            .map_err(|_| {
                                #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
                                stage(Stage::Deadline);
                                InspectError::Fatal(WAKE_READ_EXPIRED.to_string())
                            })?,
                    ),
                    None => None,
                };
                let res = read_snapshot_tx(conn, |tx| {
                    check_read_deadline(hard_deadline)?;
                    migration::require_live_store(context, document, Some(tx))
                        .map_err(InspectError::Fatal)?;
                    check_read_deadline(hard_deadline)?;
                    #[cfg(test)]
                    check_overlay_hook(tx)?;
                    check_read_deadline(hard_deadline)?;
                    let hashes = if retained.is_empty() {
                        Vec::new()
                    } else {
                        read_known_secret_hashes(tx)?
                    };
                    check_read_deadline(hard_deadline)?;
                    let mut values = read_stored_values_checked_within(tx, hard_deadline)?;
                    check_read_deadline(hard_deadline)?;
                    if let Some(key) = voice_conversation {
                        if let Some(enabled) = conversation::submitted_voice_override(tx, key)? {
                            let setting = &super::VOICE_TTS_ENABLED;
                            values.retain(|(stored, _)| stored.key != setting.key);
                            values.push((setting, json!(enabled)));
                        }
                        check_read_deadline(hard_deadline)?;
                    }
                    let snowluma = read_snowluma_overrides_checked_within(tx, hard_deadline)?;
                    let learning = learning_conversation
                        .map(|key| conversation::learning_scope_snapshot(tx, key, false))
                        .transpose()?;
                    Ok((values, snowluma, hashes, learning))
                });
                if guard.is_some_and(her_memory::SqlDeadlineGuard::finish)
                    || hard_deadline.is_some_and(|dl| std::time::Instant::now() >= dl)
                {
                    #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
                    stage(Stage::Deadline);
                    return Err(InspectError::Fatal(WAKE_READ_EXPIRED.to_string()));
                }
                res
            }
        }
    })?;
    #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
    stage(Stage::Overlay);
    let (values, snowluma, hashes, learning) = overlay;
    if !retained.is_empty() {
        let credentials = bootstrap_credentials(document);
        for setting in retained {
            if let Some(text) = setting.found_in(document).and_then(Value::as_str) {
                if crate::harness::routes::redact_credentials_and_hashes(text, &credentials, &hashes) != text {
                    remove_setting(document, setting);
                    report_refused_text(setting.key);
                }
            }
        }
    }
    overlay_policy_checked(document, &values)?;
    apply_snowluma_overrides(document, &snowluma);
    Ok(learning)
}

pub(crate) fn snowluma_overrides(context: &RuntimeContext) -> Result<Vec<(&'static str, Option<String>)>, String> {
    read_store(context, |conn| match conn {
        None => Ok(Vec::new()),
        Some(conn) => read_snapshot_tx(conn, read_snowluma_overrides_checked),
    })
}

fn read_snowluma_overrides_checked(conn: &Connection) -> Result<Vec<(&'static str, Option<String>)>, InspectError> {
    read_snowluma_overrides_checked_within(conn, None)
}

fn read_snowluma_overrides_checked_within(
    conn: &Connection,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<(&'static str, Option<String>)>, InspectError> {
    let mut out = Vec::new();
    for (key, pointer) in SNOWLUMA_FIELDS {
        check_read_deadline(deadline)?;
        let Some((text, _)) = stored_row_sqlite(conn, key).map_err(InspectError::from_sqlite)? else {
            continue;
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::String(value)) if !value.is_empty() => out.push((pointer, Some(value))),
            Ok(Value::Null) if key == SNOWLUMA_WS_ACCESS_TOKEN_KEY => out.push((pointer, None)),
            _ => {}
        }
    }
    Ok(out)
}

fn read_snowluma_secrets(conn: &Connection) -> Result<Vec<String>, InspectError> {
    let mut out = Vec::new();
    for key in [SNOWLUMA_ACCESS_TOKEN_KEY, SNOWLUMA_WS_ACCESS_TOKEN_KEY] {
        let Some((text, _)) =
            stored_row_sqlite(conn, key).map_err(InspectError::from_sqlite)?
        else {
            continue;
        };
        if let Some(secret) = serde_json::from_str::<String>(&text)
            .ok()
            .filter(|s| !s.is_empty())
        {
            if !out.contains(&secret) {
                out.push(secret);
            }
        }
    }
    Ok(out)
}

fn apply_snowluma_overrides(
    document: &mut Value,
    overrides: &[(&'static str, Option<String>)],
) -> bool {
    if !document.is_object() {
        return false;
    }
    let mut changed = false;
    for (pointer, value) in overrides {
        match value {
            Some(value) => {
                if document.pointer(pointer).and_then(Value::as_str) != Some(value.as_str())
                    && set_at(document, pointer, json!(value))
                {
                    changed = true;
                }
            }
            None => {
                if document.pointer(pointer).is_some() {
                    remove_at(document, pointer);
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Fill the timing settings in the effective runtime snapshot. Raw documents keep their spelling.
pub(crate) fn complete_timing(document: &mut Value) {
    use super::send::{first_gap_setting, FIRST_BASE, FIRST_PER_CHAR, GAP_BASE, GAP_PER_CHAR};
    for (first, fallback) in [(FIRST_BASE, GAP_BASE), (FIRST_PER_CHAR, GAP_PER_CHAR)] {
        let value = first_gap_setting(document, &first, &fallback);
        set_at(document, first.pointer, json!(value));
    }
    for setting in super::reply::SETTINGS.iter().chain(super::wake_timing::SETTINGS).chain(super::send::SETTINGS) {
        let value = setting.read(document);
        if !value.is_null() {
            set_at(document, setting.pointer, value);
        }
    }
}

/// Materialize the settings managed by the live controls in a read-only configuration view.
pub(crate) fn resolve_live_batch(document: &mut Value) {
    for setting in super::registry::live_batch() {
        let value = setting.read(document);
        set_at(document, setting.pointer, value);
    }
}

fn validate_timing(
    conn: &Connection,
    document: &Value,
    written: &[&str],
    removed: Option<&Setting>,
) -> Result<(), (u16, String)> {
    let turn = super::wake_timing::TURN_FIELDS.iter().any(|setting| written.contains(&setting.key));
    let mut ordered = super::send::ORDERED
        .iter()
        .chain(&super::wake_timing::ORDERED)
        .filter(|pair| pair.iter().any(|setting| written.contains(&setting.key)))
        .peekable();
    if !turn && ordered.peek().is_none() && !super::reply::WINDOWS.iter().flatten().any(|setting| written.contains(&setting.key)) {
        return Ok(());
    }
    let mut candidate = document.clone();
    if let Some(setting) = removed {
        remove_at(&mut candidate, setting.pointer);
    }
    for (setting, value) in read_stored_values(conn).map_err(|error| (503, error))? {
        if !set_at(&mut candidate, setting.pointer, value) && written.contains(&setting.key) {
            return Err((400, format!("config.json cannot hold {}", setting.key)));
        }
    }
    if turn {
        crate::wake::validate_turn_settings(&candidate).map_err(|error| (400, error.to_string()))?;
    }
    for [min, max] in ordered {
        if min.integer(&candidate) > max.integer(&candidate) {
            return Err((400, format!("{} <= {} is required", min.key, max.key)));
        }
    }
    for [min, median, max] in &super::reply::WINDOWS {
        if [min, median, max].iter().any(|setting| written.contains(&setting.key))
            && !(min.integer(&candidate)..=max.integer(&candidate)).contains(&median.integer(&candidate))
        {
            return Err((400, format!("{} <= {} <= {} is required", min.key, median.key, max.key)));
        }
    }
    Ok(())
}

/// Resolves settings owned by the batches that use the normalized configuration snapshot.
pub(crate) fn resolve_config(document: &mut Value) {
    let material_items = super::registry::material_item_limit(document);
    for setting in super::registry::RESOLVED_GROUPS.iter().flat_map(|group| group.iter()) {
        let value = if setting.key == super::registry::MATERIAL_ITEMS.key {
            Value::from(material_items)
        } else {
            setting.read(document)
        };
        set_at(document, setting.pointer, value);
    }
}

/// Sets the member a pointer names, creating missing or null objects on the way. Returns false, and changes nothing
/// below the first non-object, when a member on the way is not an object.
fn set_at(document: &mut Value, pointer: &str, value: Value) -> bool {
    let names: Vec<&str> = pointer.split('/').skip(1).collect();
    let Some((last, parents)) = names.split_last() else { return false };
    let mut slot = document;
    for name in parents {
        let Some(object) = slot.as_object_mut() else { return false };
        let next = object.entry(name.to_string()).or_insert(Value::Null);
        // An explicit null on the way reads as absent, so it is replaced by an object.
        if next.is_null() {
            *next = json!({});
        }
        slot = next;
    }
    match slot.as_object_mut() {
        Some(object) => {
            object.insert(last.to_string(), value);
            true
        }
        None => false,
    }
}

/// Resolves a store or gate file with detailed I/O error classification so transient sidecar
/// transitions retry cleanly while symlink/containment policy refusals fail immediately.
fn resolve_store_file_checked(
    context: &RuntimeContext,
    name: &str,
    intent: PathIntent,
) -> Result<std::path::PathBuf, InspectError> {
    context
        .resolve_path_detailed(RuntimeArea::Data, name, intent)
        .map_err(|error| {
            if is_transient_resolve_error(&error) {
                InspectError::Retry(STORAGE_ERROR.to_string())
            } else {
                InspectError::Fatal(STORAGE_ERROR.to_string())
            }
        })
}

/// Validates the store and its sidecars through the runtime's containment checks, retrying
/// transient sidecar transitions up to `deadline`.
fn check_write_paths(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<std::path::PathBuf, String> {
    retry_until(deadline, || {
        for name in SIDECARS {
            resolve_store_file_checked(context, name, PathIntent::WriteFile)?;
        }
        resolve_store_file_checked(context, DB, PathIntent::WriteFile)
    })
}

fn resolve_store_db_checked(context: &RuntimeContext) -> Result<std::path::PathBuf, InspectError> {
    check_gate_file_checked(context)?;
    resolve_store_file_checked(context, DB, PathIntent::ReadOptionalFile)
}

/// The store's path for a restore's file set: the gate and store pass containment (no link; a
/// plain file or missing), and the sidecar checks retry transient concurrent-writer transitions up
/// to `WAL_SWITCH_WAIT`, without taking the store gate. A missing store is a path that does not
/// exist.
pub(crate) fn store_path(context: &RuntimeContext) -> Result<std::path::PathBuf, String> {
    retry_until(std::time::Instant::now() + WAL_SWITCH_WAIT, || {
        let path = resolve_store_db_checked(context)?;
        check_sidecars(context)?;
        Ok(path)
    })
}

/// The store gate for a restore, taken with the same wait as a settings write. A writer that holds it makes the restore
/// wait and then refuse; the gate is held until the returned file is dropped.
pub(crate) fn restore_gate(context: &RuntimeContext) -> Result<std::fs::File, String> {
    store_gate(context, std::time::Instant::now() + WAL_SWITCH_WAIT)
}

/// A read-only connection to the store for the backup's online snapshot, `None` when there is no store (or no
/// selected runtime). The store and its sidecars pass the same checks as every other open (contained, and a plain
/// file with one link or missing), and the connection never checkpoints on close, so a backup never changes the
/// store. Schema inspection and authentication sanitation happen on the private copy. A store SQLite cannot read
/// (a leftover journal, a file that is not a database) fails the snapshot.
///
/// A writer's last connection removes the WAL and its index when it closes, and the next writer creates them again,
/// so a sidecar check can meet one halfway (on Windows a removed file refuses every open until its last handle
/// closes). The sidecar checks, read-only open, and initial WAL open retry transient concurrent-writer
/// transitions up to `WAL_SWITCH_WAIT`; genuine hard-link, containment, leftover-journal, or non-database refusals
/// fail at once.
pub(crate) fn backup_source(context: &RuntimeContext) -> Result<Option<Connection>, String> {
    let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
    retry_until(deadline, || backup_source_attempt(context, deadline))
}

fn backup_source_attempt(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<Option<Connection>, InspectError> {
    let path = resolve_store_db_checked(context)?;
    let [wal_len, shm_len, _journal_len] = check_sidecars(context)?;
    let wal_len = wal_len.unwrap_or(0);
    let shm_present = shm_len.unwrap_or(0) > 0;
    let Some(len) = file_len_checked(&path)? else {
        return Ok(None);
    };
    refuse_hard_links_checked(&path)?;
    if len == 0 && wal_len > 0 {
        return Err(InspectError::Retry(STORAGE_ERROR.to_string()));
    }
    if wal_len > 0 && !shm_present {
        return Err(InspectError::Retry(STORAGE_ERROR.to_string()));
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(InspectError::from_sqlite)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(InspectError::from_sqlite)?;
    if len > 0 {
        set_bounded_read_busy_timeout(&conn, deadline)?;
        let _ = schema_version_checked(&conn)?;
    }
    Ok(Some(conn))
}

pub(crate) enum InspectError {
    Retry(String),
    Fatal(String),
}

impl InspectError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Retry(error) | Self::Fatal(error) => error,
        }
    }

    pub(crate) fn from_sqlite(error: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(ffi, _) = &error {
            #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
            if ffi.code == rusqlite::ErrorCode::OperationInterrupted {
                stage(Stage::Interrupted);
            }
            if ffi.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK {
                return Self::Fatal(LEFTOVER_JOURNAL_ERROR.to_string());
            }
            if is_transient_sqlite(ffi) {
                return Self::Retry(STORAGE_ERROR.to_string());
            }
        }
        Self::Fatal(STORAGE_ERROR.to_string())
    }
}

fn is_transient_sqlite(error: &rusqlite::ffi::Error) -> bool {
    matches!(
        error.code,
        rusqlite::ErrorCode::DatabaseBusy
            | rusqlite::ErrorCode::DatabaseLocked
            | rusqlite::ErrorCode::CannotOpen
            | rusqlite::ErrorCode::SystemIoFailure
            | rusqlite::ErrorCode::ReadOnly
            | rusqlite::ErrorCode::FileLockingProtocolFailed
            | rusqlite::ErrorCode::SchemaChanged
    )
}

fn is_transient_io(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || error.kind() == std::io::ErrorKind::Interrupted
        || matches!(error.raw_os_error(), Some(5 | 32 | 33 | 303))
}

fn is_transient_resolve_error(error: &str) -> bool {
    (error.starts_with("class=leaf/metadata ") || error.starts_with("class=path/canonicalize "))
        && (error.contains("kind=PermissionDenied")
            || error.contains("kind=NotFound")
            || error.contains("os=Some(5)")
            || error.contains("os=Some(32)")
            || error.contains("os=Some(33)")
            || error.contains("os=Some(303)"))
}

fn resolve_optional_store_file(
    context: &RuntimeContext,
    name: &str,
) -> Result<std::path::PathBuf, InspectError> {
    resolve_store_file_checked(context, name, PathIntent::ReadOptionalFile)
}

fn check_optional_store_file(
    context: &RuntimeContext,
    name: &str,
) -> Result<Option<u64>, InspectError> {
    let sidecar = resolve_optional_store_file(context, name)?;
    let len = file_len_checked(&sidecar)?;
    refuse_hard_links_checked(&sidecar)?;
    Ok(len)
}

/// The store's `-wal`, `-shm` and `-journal`: contained, and each a plain file with one link or
/// missing.
fn check_sidecars(context: &RuntimeContext) -> Result<[Option<u64>; 3], InspectError> {
    Ok([
        check_optional_store_file(context, SIDECARS[0])?,
        check_optional_store_file(context, SIDECARS[1])?,
        check_optional_store_file(context, SIDECARS[2])?,
    ])
}

fn retry_until<T>(
    deadline: std::time::Instant,
    mut attempt: impl FnMut() -> Result<T, InspectError>,
) -> Result<T, String> {
    if std::time::Instant::now() >= deadline {
        return Err(STORAGE_ERROR.to_string());
    }
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(InspectError::Retry(error)) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
                if std::time::Instant::now() >= deadline {
                    return Err(error);
                }
            }
            Err(InspectError::Fatal(error)) => return Err(error),
        }
    }
}

pub(crate) fn schema_version_checked(conn: &Connection) -> Result<i64, InspectError> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(InspectError::from_sqlite)
}

pub(crate) fn store_schema_version(conn: &Connection) -> Result<i64, String> {
    schema_version(conn)
}

fn schema_version(conn: &Connection) -> Result<i64, String> {
    schema_version_checked(conn).map_err(InspectError::into_message)
}

fn refuse_version(version: i64) -> String {
    let message = if version > SCHEMA_VERSION { NEWER_SCHEMA_ERROR } else { UNSUPPORTED_SCHEMA_ERROR };
    message.to_string()
}

/// What a read-only look at the store found. Nothing here opens the store for writing, so a store this release
/// refuses is never checkpointed, rolled back or switched to WAL.
pub(crate) enum StoreInspection {
    /// No `settings.db` yet.
    Missing,
    /// No schema yet: an empty file, or version 0 without any schema object.
    Fresh,
    /// Version 1..=3 with this release's schema, open read-only and with no checkpoint on close.
    Ready(Connection),
}

type Inspection = StoreInspection;

/// The store gate, a file under `data/`: every write holds it from its inspection until its connection closes
/// (`write_store`).
const STORE_GATE: &str = "locks/settings-store.lock";

/// A rollback journal needs operator recovery. Never discard authoritative settings or credentials.
const LEFTOVER_JOURNAL_ERROR: &str =
    "settings storage has a leftover journal. Preserve settings.db and settings.db-journal for recovery";

fn file_len_checked(path: &std::path::Path) -> Result<Option<u64>, InspectError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if is_transient_io(&error) => {
            Err(InspectError::Retry(STORAGE_ERROR.to_string()))
        }
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        _ => Err(InspectError::Fatal(STORAGE_ERROR.to_string())),
    }
}

fn classify_link_count(links: std::io::Result<u64>) -> Result<(), InspectError> {
    match links {
        Ok(1) => Ok(()),
        // On Windows, a file unlinked between `File::open` and `GetFileInformationByHandle`
        // reports zero links while delete-pending; treat that as a transient transition, not
        // a hard link.
        Ok(0) => Err(InspectError::Retry(STORAGE_ERROR.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) if is_transient_io(&error) => {
            Err(InspectError::Retry(STORAGE_ERROR.to_string()))
        }
        _ => Err(InspectError::Fatal(STORAGE_ERROR.to_string())),
    }
}

/// Refuses a store file with another hard link: the containment checks see paths, not files, so
/// another name for another database would pass them. A missing file passes.
fn refuse_hard_links_checked(path: &std::path::Path) -> Result<(), InspectError> {
    classify_link_count(link_count(path))
}

#[cfg(unix)]
fn link_count(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).map(|metadata| metadata.nlink())
}

#[cfg(windows)]
fn link_count(path: &std::path::Path) -> std::io::Result<u64> {
    file_link_count(&std::fs::File::open(path)?)
}

/// The gate file (`locks/settings-store.lock`) must be a plain file with one link or missing, whether or not the store
/// exists: a second name for another file would otherwise pass the store's checks and keep an invalid gate.
fn check_gate_file_checked(context: &RuntimeContext) -> Result<(), InspectError> {
    let path = resolve_store_file_checked(context, STORE_GATE, PathIntent::ReadOptionalFile)?;
    file_len_checked(&path)?;
    refuse_hard_links_checked(&path)
}

/// Takes the store gate, waiting until `deadline`. The gate file is opened read-write and locked, so it must be a
/// plain file with one link before it is opened, and still have one once it is open; a second name for another file
/// is refused. `open_gate` now checks hard links for all `Gate` callers too, and `open_file_lock` rechecks after locking.
fn store_gate(context: &RuntimeContext, deadline: std::time::Instant) -> Result<std::fs::File, String> {
    retry_until(deadline, || check_gate_file_checked(context))?;
    loop {
        match context.open_locked_file(RuntimeArea::Data, STORE_GATE) {
            Ok(gate) if file_link_count(&gate).is_ok_and(|links| links == 1) => return Ok(gate),
            Ok(_) => return Err(STORAGE_ERROR.to_string()),
            Err(error) if error == "runtime file is already locked" && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return Err(STORAGE_ERROR.to_string()),
        }
    }
}

/// Whitespace runs made one space, and no space next to `(`, `)`, `,` or `;`, so stored CREATE text compares equal
/// whatever its layout.
fn normalized_sql(sql: &str) -> String {
    let mut normalized = String::with_capacity(sql.len());
    let mut space = false;
    for c in sql.trim().chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && !normalized.ends_with(['(', ')', ',', ';']) && !matches!(c, '(' | ')' | ',' | ';') {
            normalized.push(' ');
        }
        space = false;
        normalized.push(c);
    }
    normalized
}

pub(crate) fn check_store_schema(conn: &Connection) -> Result<bool, String> {
    check_schema(conn)
}

/// The schema on an open connection: `Ok(false)` for version 0 with no schema object, `Ok(true)` for versions 1 through 3
/// with exactly this release's schema of that version (`has_settings_schema`); anything else is refused.
fn check_schema_checked(conn: &Connection) -> Result<bool, InspectError> {
    match schema_version_checked(conn)? {
        0 => {
            #[cfg(test)]
            if let Some(publish) = BEFORE_FRESH_SCHEMA_CHECK.take() {
                publish();
            }
            let objects: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
                .map_err(InspectError::from_sqlite)?;
            if objects == 0 {
                Ok(false)
            } else {
                Err(InspectError::Fatal(STORAGE_ERROR.to_string()))
            }
        }
        version @ 1..=SCHEMA_VERSION => {
            #[cfg(test)]
            if let Some(probe) = AFTER_SCHEMA_VERSION.take() {
                probe(conn).map_err(InspectError::from_sqlite)?;
            }
            if has_settings_schema(conn, version)? {
                Ok(true)
            } else {
                Err(InspectError::Fatal(STORAGE_ERROR.to_string()))
            }
        }
        version => Err(InspectError::Fatal(refuse_version(version))),
    }
}

pub(crate) fn inspect_store(context: &RuntimeContext) -> Result<StoreInspection, String> {
    inspect(context)
}

fn check_schema(conn: &Connection) -> Result<bool, String> {
    check_schema_checked(conn).map_err(InspectError::into_message)
}

/// Looks at the store without opening it for writing. Every store file (the database, its `-wal`,
/// `-shm` and `-journal`, and the store gate) must be a plain file with one link or missing,
/// whether or not the database exists. A leftover rollback journal (beside a missing database, or
/// hot: no connection holds the write lock) is refused, and nothing recovers it; a live writer's
/// journal is waited for. Invalid database bytes, an unsupported version, or a schema that differs
/// from the declared version are refused too. Otherwise a read-only connection that never
/// checkpoints on close reads the schema, retrying transient concurrent-writer sidecar,
/// initialization, and WAL/SHM close transitions up to `WAL_SWITCH_WAIT`.
fn inspect(context: &RuntimeContext) -> Result<Inspection, String> {
    inspect_at(context, std::time::Instant::now() + WAL_SWITCH_WAIT)
}

fn inspect_at(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<Inspection, String> {
    retry_until(deadline, || {
        let path = resolve_store_db_checked(context)?;
        inspect_attempt(context, &path, deadline, None)
    })
}

fn bounded_read_busy_timeout_ms(deadline: std::time::Instant) -> Result<u64, InspectError> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(InspectError::Retry(STORAGE_ERROR.to_string()));
    }
    let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
    Ok(remaining_ms.min(READ_BUSY_TIMEOUT_MS))
}

fn set_bounded_read_busy_timeout(
    conn: &Connection,
    deadline: std::time::Instant,
) -> Result<(), InspectError> {
    let busy_ms = bounded_read_busy_timeout_ms(deadline)?;
    conn.execute_batch(&format!("PRAGMA busy_timeout={busy_ms};"))
        .map_err(InspectError::from_sqlite)
}

fn inspect_attempt(
    context: &RuntimeContext,
    path: &std::path::Path,
    deadline: std::time::Instant,
    hard_deadline: Option<std::time::Instant>,
) -> Result<Inspection, InspectError> {
    // SQLite opens, truncates or removes the sidecars even when it creates the database.
    let [wal_len, shm_len, journal_len] = check_sidecars(context)?;
    let journal_len = journal_len.unwrap_or(0);
    let wal_len = wal_len.unwrap_or(0);
    let shm_present = shm_len.unwrap_or(0) > 0;
    let Some(len) = file_len_checked(path)? else {
        return if journal_len > 0 {
            Err(InspectError::Fatal(LEFTOVER_JOURNAL_ERROR.to_string()))
        } else {
            Ok(Inspection::Missing)
        };
    };
    refuse_hard_links_checked(path)?;
    if len == 0 {
        // An empty database has no page a journal could restore: a journal beside it is a live writer's (`BEGIN
        // IMMEDIATE` on a new store writes one) or one SQLite discards, and the writer's open waits for a live lock.
        // If a fresh store already has WAL frames while a writer creates its schema, retry until it
        // checkpoints.
        return if wal_len == 0 {
            Ok(Inspection::Fresh)
        } else {
            Err(InspectError::Retry(STORAGE_ERROR.to_string()))
        };
    }
    let header = header_version_checked(path)?;
    if wal_len == 0 {
        // The header is current while no WAL holds later commits.
        if !(0..=SCHEMA_VERSION).contains(&header) {
            return Err(InspectError::Fatal(refuse_version(header)));
        }
    } else if !shm_present {
        // A read-only connection would create a missing index; retry via `retry_until` so a closing
        // or starting writer can finish updating the WAL sidecars before we open read-only.
        return Err(InspectError::Retry(STORAGE_ERROR.to_string()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(InspectError::from_sqlite)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(InspectError::from_sqlite)?;
    // SQLite counts busy-handler sleeps, excluding time spent acquiring Windows file locks.
    // Let retry_until own contention during schema inspection and recheck the sidecars.
    if std::time::Instant::now() >= deadline {
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        stage(Stage::Deadline);
        return Err(InspectError::Retry(STORAGE_ERROR.to_string()));
    }
    conn.busy_timeout(std::time::Duration::ZERO)
        .map_err(InspectError::from_sqlite)?;
    // A journal is hot when no connection holds the store's write lock: a leftover
    // (`SQLITE_READONLY_ROLLBACK`), which this read-only connection refuses to play back. A live
    // writer's journal is retried across `WAL_SWITCH_WAIT`.
    // The first writer may publish its schema between the version and table queries.
    let inspect_schema = || read_snapshot_tx(&conn, check_schema_checked);
    let ready = match hard_deadline {
        Some(limit) => her_memory::run_sql_within(&conn, limit, inspect_schema)
            .map_err(|_| {
                #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
                stage(Stage::Deadline);
                InspectError::Fatal(WAKE_READ_EXPIRED.to_string())
            })??,
        None => inspect_schema()?,
    };
    if ready {
        // A Wake retries contention on its original clock, including after inspection.
        // SQLite's connection-wide busy timeout would restart on each later statement.
        if hard_deadline.is_none() {
            set_bounded_read_busy_timeout(&conn, deadline)?;
        }
        Ok(Inspection::Ready(conn))
    } else {
        Ok(Inspection::Fresh)
    }
}

fn read_snapshot_tx<T>(
    conn: &Connection,
    read: impl FnOnce(&Connection) -> Result<T, InspectError>,
) -> Result<T, InspectError> {
    let tx = conn.unchecked_transaction().map_err(InspectError::from_sqlite)?;
    let value = read(&tx)?;
    tx.rollback().map_err(InspectError::from_sqlite)?;
    Ok(value)
}

pub(crate) fn read_store_until<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    read_store_bounded(context, deadline, None, true, read)
}

fn read_store_bounded<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    hard_deadline: Option<std::time::Instant>,
    retry: bool,
    mut read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    let mut attempt = || {
        check_read_deadline(hard_deadline)?;
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        stage(Stage::Admission);
        let path = resolve_store_db_checked(context)?;
        let conn = match inspect_attempt(context, &path, deadline, hard_deadline)? {
            Inspection::Missing | Inspection::Fresh => None,
            Inspection::Ready(conn) => Some(conn),
        };
        check_read_deadline(hard_deadline)?;
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        stage(if conn.is_some() { Stage::Sql } else { Stage::Overlay });
        read(conn.as_ref())
    };
    if retry {
        retry_until(deadline, attempt)
    } else {
        // A writer may retire WAL sidecars between inspection and the
        // read-only open. Retry only a classified transient failure after
        // dropping the entire failed snapshot. Keep the original deadline
        // and zero SQLite busy timeout on both attempts.
        let result = match attempt() {
            Err(InspectError::Retry(_)) if std::time::Instant::now() < deadline => {
                #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
                transient(true);
                attempt()
            }
            other => other,
        };
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        if matches!(result, Err(InspectError::Retry(_))) {
            transient(false);
        }
        result.map_err(InspectError::into_message)
    }
}

pub(crate) fn read_store_snapshot_until<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    mut read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    read_store_until(context, deadline, |conn| match conn {
        None => read(None),
        Some(conn) => read_snapshot_tx(conn, |tx| read(Some(tx))),
    })
}

pub(crate) fn read_store<T>(
    context: &RuntimeContext,
    read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    read_store_until(context, std::time::Instant::now() + WAL_SWITCH_WAIT, read)
}

/// Final dispatch reads do not wait for a writer or restart their read budget.
fn read_store_now<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    read_store_timed(context, deadline, false, read)
}

fn read_store_timed<T>(
    context: &RuntimeContext,
    deadline: std::time::Instant,
    retry: bool,
    mut read: impl FnMut(Option<&Connection>) -> Result<T, InspectError>,
) -> Result<T, String> {
    read_store_bounded(context, deadline, Some(deadline), retry, |conn| {
        let value = match conn {
            Some(conn) => her_memory::run_sql_within(conn, deadline, || read(Some(conn)))
                .map_err(|message| InspectError::Fatal(message.to_string()))?,
            None => read(None),
        }?;
        check_read_deadline(Some(deadline))?;
        Ok(value)
    })
}

/// The schema version in a SQLite file's header (bytes 60-63); a file without the SQLite magic is refused.
fn header_version_checked(path: &std::path::Path) -> Result<i64, InspectError> {
    let mut header = [0u8; 100];
    let mut file = std::fs::File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound || is_transient_io(&error) {
            InspectError::Retry(STORAGE_ERROR.to_string())
        } else {
            InspectError::Fatal(STORAGE_ERROR.to_string())
        }
    })?;
    std::io::Read::read_exact(&mut file, &mut header).map_err(|error| {
        if is_transient_io(&error) {
            InspectError::Retry(STORAGE_ERROR.to_string())
        } else {
            InspectError::Fatal(STORAGE_ERROR.to_string())
        }
    })?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err(InspectError::Fatal(STORAGE_ERROR.to_string()));
    }
    Ok(i64::from(i32::from_be_bytes([header[60], header[61], header[62], header[63]])))
}

/// The stored values of registry settings, read through the inspection's read-only connection. No store or no schema
/// yet is an empty list; a store with a journal is unreadable. Rows with a key the registry does not have are skipped,
/// and so are rows with a value their setting does not keep (`storable`), except for a text setting: its last good
/// version (`last_good`) stands in, and the refusal is reported once per key and process on stderr.
fn stored_values(context: &RuntimeContext) -> Result<Vec<(&'static Setting, Value)>, String> {
    read_store(context, |conn| match conn {
        None => Ok(Vec::new()),
        Some(conn) => read_stored_values_checked(conn),
    })
}

/// Reads storable non-secret global settings from an already-verified archive `settings.db`.
pub(crate) fn read_archive_values(
    conn: &Connection,
) -> Result<Vec<(&'static Setting, Value)>, String> {
    read_stored_values(conn)
}

/// The stored values of registry settings on an open connection of the store; rows with a key the registry does not
/// have, or a value its setting does not accept, are skipped.
fn read_stored_values(conn: &Connection) -> Result<Vec<(&'static Setting, Value)>, String> {
    read_stored_values_checked(conn).map_err(InspectError::into_message)
}

pub(super) fn read_stored_values_checked(
    conn: &Connection,
) -> Result<Vec<(&'static Setting, Value)>, InspectError> {
    read_stored_values_checked_within(conn, None)
}

pub(super) fn read_stored_values_checked_within(
    conn: &Connection,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<(&'static Setting, Value)>, InspectError> {
    read_overlay(conn, deadline, false)
}

// Legacy reads can enable malformed switches, drop a route limit or clamp
// a media cap. Neither migration nor the visual snapshot may do that.
fn requires_visual_validation(key: &str) -> bool {
    key == super::HARNESS_CONTEXT_TOKENS.key || key.starts_with("socialV2.media.") || tool_index(key).is_some()
}

fn read_overlay(
    conn: &Connection,
    deadline: Option<std::time::Instant>,
    strict_visual: bool,
) -> Result<Vec<(&'static Setting, Value)>, InspectError> {
    check_read_deadline(deadline)?;
    let mut statement = conn
        .prepare("SELECT key, value FROM settings")
        .map_err(InspectError::from_sqlite)?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(InspectError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(InspectError::from_sqlite)?;
    let mut values = Vec::new();
    for (key, text) in rows {
        check_read_deadline(deadline)?;
        let Some(setting) = find(&key).filter(|setting| !setting.secret) else { continue };
        match serde_json::from_str::<Value>(&text).ok().and_then(|value| setting.storable(&value)) {
            Some(value) => values.push((setting, value)),
            // Null is invalid for these kinds. Carry it only in the visual
            // snapshot so the affected read or primary can decline the grant.
            None if strict_visual && requires_visual_validation(setting.key) => values.push((setting, Value::Null)),
            None if setting.confirmed() || (strict_visual && matches!(
                setting.key,
                "harness.model" | "harness.routes" | "harness.firstRoute" | "harness.apiBaseUrl"
            )) => return Err(InspectError::Fatal(STORAGE_ERROR.to_owned())),
            None if setting.kind.text_default().is_some() => {
                report_refused_text(setting.key);
                if let Some(value) = last_good_within(conn, setting, |_| true, deadline)? {
                    values.push((setting, value));
                }
            }
            None => {}
        }
    }
    check_read_deadline(deadline)?;
    policy::check_policy_rows(conn, &values)?;
    Ok(values)
}

/// Only the credential readers and redaction use these rows. Ordinary settings never decode them.
fn read_secrets(context: &RuntimeContext) -> Result<Vec<(&'static str, String, String)>, String> {
    read_store(context, |conn| match conn {
        None => Ok(Vec::new()),
        Some(conn) => secrets_in_checked(conn),
    })
}

const ENDPOINT_SECRETS: [&Setting; 4] = [
    &WEB_SEARCH_API_KEY,
    &WEB_SEARCH_API_KEYS_DEEPSEEK,
    &WEB_SEARCH_API_KEYS_TAVILY,
    &HARNESS_API_KEY,
];

fn is_pool_secret(setting: &Setting) -> bool {
    setting.key == WEB_SEARCH_API_KEYS_DEEPSEEK.key
        || setting.key == WEB_SEARCH_API_KEYS_TAVILY.key
}

fn decode_secret_row(
    setting: &Setting,
    text: &str,
) -> Result<Option<(String, Vec<String>)>, InspectError> {
    if text == "null" {
        return Ok(None);
    }
    if is_pool_secret(setting) {
        let (endpoint, credentials): (String, Vec<String>) = serde_json::from_str(text)
            .map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_string()))?;
        if endpoint.is_empty() || setting.normalize(&json!(credentials)).is_none() {
            return Err(InspectError::Fatal(STORAGE_ERROR.to_string()));
        }
        Ok(Some((endpoint, credentials)))
    } else {
        let (endpoint, credential): (String, String) = serde_json::from_str(text)
            .map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_string()))?;
        if endpoint.is_empty() || setting.normalize(&json!(credential)).is_none() {
            return Err(InspectError::Fatal(STORAGE_ERROR.to_string()));
        }
        Ok(Some((endpoint, vec![credential])))
    }
}

fn secret_row_checked(
    conn: &Connection,
    setting: &Setting,
) -> Result<Option<(String, Vec<String>)>, InspectError> {
    let Some((text, _)) = stored_row_sqlite(conn, setting.key).map_err(InspectError::from_sqlite)?
    else {
        return Ok(None);
    };
    decode_secret_row(setting, &text)
}

pub(crate) fn secret_row_with_revision_checked(
    conn: &Connection,
    setting: &Setting,
) -> Result<Option<(i64, Result<Option<(String, Vec<String>)>, String>)>, InspectError> {
    let Some((text, revision)) =
        stored_row_sqlite(conn, setting.key).map_err(InspectError::from_sqlite)?
    else {
        return Ok(None);
    };
    let decoded = decode_secret_row(setting, &text).map_err(InspectError::into_message);
    Ok(Some((revision, decoded)))
}

fn secrets_in_checked(
    conn: &Connection,
) -> Result<Vec<(&'static str, String, String)>, InspectError> {
    let mut secrets = Vec::new();
    for setting in ENDPOINT_SECRETS {
        if let Some((endpoint, credentials)) = secret_row_checked(conn, setting)? {
            for credential in credentials {
                secrets.push((setting.key, endpoint.clone(), credential));
            }
        }
    }
    Ok(secrets)
}

fn secrets_in(conn: &Connection) -> Result<Vec<(&'static str, String, String)>, String> {
    secrets_in_checked(conn).map_err(InspectError::into_message)
}

#[cfg(test)]
pub(crate) fn secret_values(
    context: &RuntimeContext,
    setting: &Setting,
    endpoint: &str,
) -> Result<Vec<String>, String> {
    if !ENDPOINT_SECRETS.iter().any(|candidate| candidate.key == setting.key) {
        return Ok(Vec::new());
    }
    let is_model = setting.key == HARNESS_API_KEY.key;
    let target = if is_model {
        crate::runtime::canonical_model_endpoint(endpoint)
    } else {
        endpoint.to_string()
    };
    read_store(context, |conn| {
        let Some(conn) = conn else {
            return Ok(Vec::new());
        };
        Ok(secret_row_checked(conn, setting)?
            .filter(|(bound, _)| {
                if is_model {
                    crate::runtime::canonical_model_endpoint(bound) == target
                } else {
                    bound == &target
                }
            })
            .map(|(_, credentials)| credentials)
            .unwrap_or_default())
    })
}

#[cfg(test)]
pub(crate) fn secret_value(
    context: &RuntimeContext,
    setting: &Setting,
    endpoint: &str,
) -> Result<Option<String>, String> {
    Ok(secret_values(context, setting, endpoint)?.into_iter().next())
}

pub(crate) fn has_endpoint_credentials(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key IN (?1, ?2, ?3, ?4) AND value <> 'null')",
        params![
            WEB_SEARCH_API_KEY.key,
            WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            WEB_SEARCH_API_KEYS_TAVILY.key,
            HARNESS_API_KEY.key,
        ],
        |row| row.get(0),
    )
    .map_err(|_| STORAGE_ERROR.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelEndpointSource {
    Settings,
    Config,
    Dependencies,
}

impl ModelEndpointSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Config => "config",
            Self::Dependencies => "dependencies.json",
        }
    }
}

pub(crate) struct ModelEndpointSnapshot {
    pub default_endpoint: Option<String>,
    pub effective_endpoint: Option<String>,
    pub effective_source: Option<ModelEndpointSource>,
    pub stored_url_suppressed: bool,
    pub harness_db_key: Option<String>,
    pub harness_disk_key: Option<String>,
    pub harness_bound_elsewhere: bool,
    pub all_secrets: Vec<String>,
    pub known_secret_hashes: Vec<(usize, String)>,
}

impl ModelEndpointSnapshot {
    pub(crate) fn matches_default(&self) -> bool {
        matches!(
            (&self.effective_endpoint, &self.default_endpoint),
            (Some(e), Some(d)) if e == d
        )
    }

    /// Resolves the active `HARNESS_API_KEY` from the snapshot:
    /// 1. Stored `harness.apiKey` row bound to `canonical(E)`
    /// 2. Else if `canonical(E) == canonical(D)` and non-empty `config/harness-api-key` exists on disk
    /// 3. Else `None` (fail closed)
    pub(crate) fn harness_api_key(&self) -> Option<&str> {
        if let Some(key) = self.harness_db_key.as_deref() {
            return Some(key);
        }
        if self.matches_default() {
            return self.harness_disk_key.as_deref();
        }
        None
    }

    pub(crate) fn harness_key_source(&self) -> Option<&'static str> {
        if self.harness_db_key.is_some() {
            Some("settings")
        } else if self.matches_default() && self.harness_disk_key.is_some() {
            Some("file")
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StoredEndpointOverride {
    Reset,
    Suppressed,
    Value { raw_text: String, raw: String, canonical: String },
    Malformed { raw_text: String, parsed: Option<Value> },
}

fn stored_model_endpoint_override(
    conn: &Connection,
) -> Result<Option<StoredEndpointOverride>, InspectError> {
    let Some((text, _)) = stored_row_sqlite(conn, HARNESS_API_BASE_URL.key).map_err(InspectError::from_sqlite)?
    else {
        return Ok(None);
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Ok(Some(StoredEndpointOverride::Malformed {
            raw_text: text,
            parsed: None,
        }));
    };
    if parsed.is_null() {
        return Ok(Some(StoredEndpointOverride::Reset));
    }
    let Some(raw) = parsed.as_str().map(str::to_string) else {
        return Ok(Some(StoredEndpointOverride::Malformed {
            raw_text: text,
            parsed: Some(parsed),
        }));
    };
    if raw == SECRET_MARKER {
        return Ok(Some(StoredEndpointOverride::Suppressed));
    }
    let Some(canonical) = HARNESS_API_BASE_URL
        .normalize(&parsed)
        .and_then(|v| v.as_str().map(str::to_string))
    else {
        return Ok(Some(StoredEndpointOverride::Malformed {
            raw_text: text,
            parsed: Some(parsed),
        }));
    };
    Ok(Some(StoredEndpointOverride::Value { raw_text: text, raw, canonical }))
}

fn value_override_is_scrubbed(
    raw_text: &str,
    raw: &str,
    canonical: &str,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> bool {
    endpoint_value_is_scrubbed(raw_text, Some(known_secrets), Some(scrubbed_hashes))
        || endpoint_value_is_scrubbed(raw, Some(known_secrets), Some(scrubbed_hashes))
        || endpoint_value_is_scrubbed(canonical, Some(known_secrets), Some(scrubbed_hashes))
}

fn malformed_override_is_scrubbed(
    raw_text: &str,
    parsed: Option<&Value>,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> bool {
    endpoint_value_is_scrubbed(raw_text, Some(known_secrets), Some(scrubbed_hashes))
        || parsed.is_some_and(|value| {
            value_has_leaked_endpoint(value, Some(known_secrets), Some(scrubbed_hashes))
        })
}

fn classify_stored_endpoint_override(
    stored: Option<StoredEndpointOverride>,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> Result<Option<StoredEndpointOverride>, InspectError> {
    match stored {
        Some(StoredEndpointOverride::Value { raw_text, raw, canonical }) => {
            if value_override_is_scrubbed(
                &raw_text,
                &raw,
                &canonical,
                known_secrets,
                scrubbed_hashes,
            ) {
                Ok(Some(StoredEndpointOverride::Suppressed))
            } else {
                Ok(Some(StoredEndpointOverride::Value {
                    raw_text,
                    raw,
                    canonical,
                }))
            }
        }
        Some(StoredEndpointOverride::Malformed { raw_text, parsed }) => {
            if malformed_override_is_scrubbed(
                &raw_text,
                parsed.as_ref(),
                known_secrets,
                scrubbed_hashes,
            ) {
                Ok(Some(StoredEndpointOverride::Suppressed))
            } else {
                Err(InspectError::Fatal(STORAGE_ERROR.to_string()))
            }
        }
        other => Ok(other),
    }
}

pub(crate) fn classify_archive_model_endpoint_override(
    stored: Option<StoredEndpointOverride>,
    archive_secrets: &[String],
    archive_scrubbed_hashes: &[String],
    host_disk_key: Option<&str>,
) -> Result<Option<StoredEndpointOverride>, String> {
    let known_secrets = archive_known_secrets(archive_secrets, host_disk_key);
    classify_stored_endpoint_override(stored, &known_secrets, archive_scrubbed_hashes)
        .map_err(InspectError::into_message)
}

pub(crate) fn read_archive_secrets(conn: &Connection) -> Result<Vec<String>, String> {
    Ok(secrets_in(conn)?.into_iter().map(|(_, _, credential)| credential).collect())
}

pub(crate) fn read_archive_scrubbed_hashes(conn: &Connection) -> Result<Vec<String>, String> {
    read_scrubbed_endpoint_hashes(conn).map_err(InspectError::into_message)
}

pub(crate) fn archive_model_endpoint_override(
    conn: &Connection,
) -> Result<Option<StoredEndpointOverride>, String> {
    stored_model_endpoint_override(conn).map_err(InspectError::into_message)
}

fn config_model_endpoint_override(document: &Value) -> Option<(String, String)> {
    let found = HARNESS_API_BASE_URL.found_in(document)?;
    let raw = found.as_str()?.to_string();
    let canonical = HARNESS_API_BASE_URL
        .normalize(found)
        .and_then(|v| v.as_str().map(str::to_string))?;
    Some((raw, canonical))
}

fn collect_known_secrets(
    secrets: &[(&'static str, String, String)],
    harness_key: Option<&str>,
) -> Vec<String> {
    let mut known: Vec<String> = secrets
        .iter()
        .map(|(_, _, credential)| credential.clone())
        .chain(harness_key.map(str::to_string))
        .collect();
    known.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    known.dedup();
    known
}

fn text_contains_any_secret(text: &str, known_secrets: &[String]) -> bool {
    known_secrets.iter().any(|key| text.contains(key))
}

fn endpoint_text_matches_secret(text: &str, secret: &str) -> bool {
    if text.contains(secret) {
        return true;
    }
    let stripped = secret.trim_end_matches('/');
    !stripped.is_empty() && stripped != secret && text.contains(stripped)
}

fn endpoint_contains_any_secret(text: &str, known_secrets: &[String]) -> bool {
    known_secrets
        .iter()
        .any(|key| endpoint_text_matches_secret(text, key))
}

fn collect_known_secrets_and_hashes(
    conn: &Connection,
    harness_key: Option<&str>,
) -> Result<(Vec<String>, Vec<String>), InspectError> {
    let secrets = secrets_in_checked(conn)?;
    let mut known_secrets = collect_known_secrets(&secrets, harness_key);
    for snowluma_secret in read_snowluma_secrets(conn)? {
        if !known_secrets.contains(&snowluma_secret) {
            known_secrets.push(snowluma_secret);
        }
    }
    known_secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    let scrubbed_hashes = read_scrubbed_endpoint_hashes(conn)?;
    Ok((known_secrets, scrubbed_hashes))
}

fn redact_unknown_route_value(value: &mut Value) -> bool {
    match value {
        Value::String(text) => {
            let changed = text != "[REDACTED]";
            *text = "[REDACTED]".to_string();
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                if redact_unknown_route_value(item) {
                    changed = true;
                }
            }
            changed
        }
        Value::Object(fields) => {
            let mut changed = false;
            let old = std::mem::take(fields);
            for (name, mut val) in old {
                if redact_unknown_route_value(&mut val) {
                    changed = true;
                }
                let safe_name = if name == "[REDACTED]" {
                    name
                } else {
                    changed = true;
                    "[REDACTED]".to_string()
                };
                fields.insert(safe_name, val);
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
pub(crate) fn redact_route_array(value: &mut Value, credentials: Option<&[String]>) -> bool {
    redact_route_array_with_hashes(value, credentials, &[])
}

pub(crate) fn redact_route_array_with_hashes(
    value: &mut Value,
    credentials: Option<&[String]>,
    hashes: &[(usize, String)],
) -> bool {
    match credentials {
        Some(keys) => {
            let before = value.clone();
            crate::harness::routes::redact_with_hashes(value, keys, hashes);
            *value != before
        }
        None => {
            if crate::harness::routes::parse_list(value).is_ok() {
                let mut redacted = false;
                if let Some(routes) = value.as_array_mut() {
                    for route in routes {
                        if let Some(fields) = route.as_object_mut() {
                            let old = std::mem::take(fields);
                            for (name, mut val) in old {
                                match name.as_str() {
                                    "id" | "model" => {
                                        if val.as_str().is_some_and(|text| text != "[REDACTED]") {
                                            val = json!("[REDACTED]");
                                            redacted = true;
                                        }
                                        fields.insert(name, val);
                                    }
                                    "protocol" | "search" | "reasoningEffort" | "maxOutputTokens" | "retry429" => {
                                        fields.insert(name, val);
                                    }
                                    _ => {
                                        if redact_unknown_route_value(&mut val) {
                                            redacted = true;
                                        }
                                        let safe_name = if name == "[REDACTED]" {
                                            name
                                        } else {
                                            redacted = true;
                                            "[REDACTED]".to_string()
                                        };
                                        fields.insert(safe_name, val);
                                    }
                                }
                            }
                        } else if redact_unknown_route_value(route) {
                            redacted = true;
                        }
                    }
                }
                redacted
            } else {
                redact_unknown_route_value(value)
            }
        }
    }
}

fn endpoint_value_is_scrubbed(
    raw: &str,
    known_secrets: Option<&[String]>,
    scrubbed_hashes: Option<&[String]>,
) -> bool {
    if raw == SECRET_MARKER {
        return true;
    }
    let normalized = HARNESS_API_BASE_URL
        .normalize(&Value::String(raw.to_string()))
        .and_then(|v| v.as_str().map(str::to_string));
    let matches_secrets = known_secrets.is_some_and(|secrets| {
        endpoint_contains_any_secret(raw, secrets)
            || normalized
                .as_deref()
                .is_some_and(|canonical| endpoint_contains_any_secret(canonical, secrets))
    });
    let matches_hashes = scrubbed_hashes.is_some_and(|hashes| {
        hashes.iter().any(|h| *h == endpoint_text_hash(raw))
            || normalized
                .as_deref()
                .is_some_and(|canonical| hashes.iter().any(|h| *h == endpoint_text_hash(canonical)))
    });
    matches_secrets || matches_hashes
}

fn safe_config_model_endpoint_override(
    document: &Value,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> Option<String> {
    let (raw, canonical) = config_model_endpoint_override(document)?;
    (!endpoint_value_is_scrubbed(&raw, Some(known_secrets), Some(scrubbed_hashes))
        && !endpoint_value_is_scrubbed(&canonical, Some(known_secrets), Some(scrubbed_hashes)))
    .then_some(canonical)
}

fn effective_endpoint_from_overrides(
    stored_override: Option<StoredEndpointOverride>,
    document: Option<&Value>,
    default_endpoint: Option<String>,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> (Option<String>, Option<ModelEndpointSource>) {
    let override_ep = match stored_override {
        Some(StoredEndpointOverride::Value { raw_text, raw, canonical }) => {
            (!value_override_is_scrubbed(
                &raw_text,
                &raw,
                &canonical,
                known_secrets,
                scrubbed_hashes,
            ))
            .then_some((canonical, ModelEndpointSource::Settings))
        }
        Some(
            StoredEndpointOverride::Reset
            | StoredEndpointOverride::Suppressed
            | StoredEndpointOverride::Malformed { .. },
        ) => None,
        None => document
            .and_then(|doc| safe_config_model_endpoint_override(doc, known_secrets, scrubbed_hashes))
            .map(|url| (url, ModelEndpointSource::Config)),
    };
    match override_ep {
        Some((url, source)) => (Some(url), Some(source)),
        None => (
            default_endpoint.clone(),
            default_endpoint.map(|_| ModelEndpointSource::Dependencies),
        ),
    }
}

pub(crate) fn archive_known_secrets(
    archive_secrets: &[String],
    host_disk_key: Option<&str>,
) -> Vec<String> {
    let mut known_secrets = archive_secrets.to_vec();
    if let Some(key) = host_disk_key {
        known_secrets.push(key.to_string());
    }
    known_secrets
}

pub(crate) fn archive_effective_model_endpoint(
    archive_stored_override: Option<StoredEndpointOverride>,
    archive_config: &Value,
    default_raw: Option<&str>,
    archive_secrets: &[String],
    archive_scrubbed_hashes: &[String],
    host_disk_key: Option<&str>,
) -> Option<String> {
    let known_secrets = archive_known_secrets(archive_secrets, host_disk_key);
    let default_endpoint = default_raw.map(crate::runtime::canonical_model_endpoint);
    effective_endpoint_from_overrides(
        archive_stored_override,
        Some(archive_config),
        default_endpoint,
        &known_secrets,
        archive_scrubbed_hashes,
    )
    .0
}

pub(crate) fn scrub_archived_config_endpoint(
    raw: &mut Value,
    archive_stored_override: Option<&StoredEndpointOverride>,
    archive_secrets: &[String],
    archive_scrubbed_hashes: &[String],
    host_disk_key: Option<&str>,
) -> bool {
    let known_secrets = archive_known_secrets(archive_secrets, host_disk_key);
    let stored_suppressed = match archive_stored_override {
        Some(StoredEndpointOverride::Suppressed) => true,
        Some(StoredEndpointOverride::Value { raw_text, raw, canonical }) => {
            value_override_is_scrubbed(
                raw_text,
                raw,
                canonical,
                &known_secrets,
                archive_scrubbed_hashes,
            )
        }
        _ => false,
    };
    let has_clean_stored =
        matches!(archive_stored_override, Some(StoredEndpointOverride::Value { .. }))
            && !stored_suppressed;
    let should_scrub = (!has_clean_stored
        && stored_suppressed
        && raw.pointer(HARNESS_API_BASE_URL.pointer).is_some())
        || config_has_leaked_endpoint(raw, Some(&known_secrets), Some(archive_scrubbed_hashes));
    if should_scrub {
        remove_at(raw, HARNESS_API_BASE_URL.pointer);
        true
    } else {
        false
    }
}

fn resolve_model_endpoint_from_parts(
    conn: Option<&Connection>,
    document: Option<&Value>,
    default_raw: Option<&str>,
    harness_disk_key: Option<String>,
    secrets: Vec<(&'static str, String, String)>,
    extra_secret: Option<&str>,
) -> Result<ModelEndpointSnapshot, InspectError> {
    let mut all_secrets = collect_known_secrets(&secrets, harness_disk_key.as_deref());
    if let Some(conn) = conn {
        for snowluma_secret in read_snowluma_secrets(conn)? {
            if !all_secrets.contains(&snowluma_secret) {
                all_secrets.push(snowluma_secret);
            }
        }
    }
    if let Some(doc) = document {
        all_secrets.extend(bootstrap_credentials(doc));
    }
    if let Some(extra) = extra_secret.filter(|s| !s.is_empty()) {
        all_secrets.push(extra.to_string());
    }
    all_secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    all_secrets.dedup();
    let (raw_stored_override, scrubbed_hashes) = match conn {
        Some(conn) => (
            stored_model_endpoint_override(conn)?,
            read_scrubbed_endpoint_hashes(conn)?,
        ),
        None => (None, Vec::new()),
    };
    let stored_override = classify_stored_endpoint_override(
        raw_stored_override,
        &all_secrets,
        &scrubbed_hashes,
    )?;
    let stored_url_suppressed = matches!(
        &stored_override,
        Some(StoredEndpointOverride::Suppressed)
    ) || matches!(
        &stored_override,
        Some(StoredEndpointOverride::Value { raw_text, raw, canonical })
            if value_override_is_scrubbed(
                raw_text,
                raw,
                canonical,
                &all_secrets,
                &scrubbed_hashes,
            )
    );
    let default_endpoint = default_raw.map(crate::runtime::canonical_model_endpoint);
    let (effective_endpoint, effective_source) = effective_endpoint_from_overrides(
        stored_override,
        document,
        default_endpoint.clone(),
        &all_secrets,
        &scrubbed_hashes,
    );

    let mut harness_db_key = None;
    let mut harness_bound_elsewhere = false;
    for (key, bound, credential) in secrets {
        let matches_effective = effective_endpoint
            .as_deref()
            .is_some_and(|e| crate::runtime::canonical_model_endpoint(&bound) == e);
        if key == HARNESS_API_KEY.key {
            if matches_effective {
                harness_db_key = Some(credential);
            } else {
                harness_bound_elsewhere = true;
            }
        }
    }

    Ok(ModelEndpointSnapshot {
        default_endpoint,
        effective_endpoint,
        effective_source,
        stored_url_suppressed,
        harness_db_key,
        harness_disk_key,
        harness_bound_elsewhere,
        all_secrets,
        known_secret_hashes: conn.map(read_known_secret_hashes).transpose()?.unwrap_or_default(),
    })
}

fn resolve_model_endpoint_in_conn(
    conn: Option<&Connection>,
    document: Option<&Value>,
    default_raw: Option<&str>,
    harness_disk_key: Option<String>,
) -> Result<ModelEndpointSnapshot, InspectError> {
    resolve_model_endpoint_in_conn_with_pending(conn, document, default_raw, harness_disk_key, None)
}

fn resolve_model_endpoint_in_conn_with_pending(
    conn: Option<&Connection>,
    document: Option<&Value>,
    default_raw: Option<&str>,
    harness_disk_key: Option<String>,
    extra_secret: Option<&str>,
) -> Result<ModelEndpointSnapshot, InspectError> {
    let secrets = match conn {
        Some(conn) => secrets_in_checked(conn)?,
        None => Vec::new(),
    };
    resolve_model_endpoint_from_parts(
        conn,
        document,
        default_raw,
        harness_disk_key,
        secrets,
        extra_secret,
    )
}

pub(crate) fn resolve_model_endpoint_and_key(
    context: &RuntimeContext,
) -> Result<ModelEndpointSnapshot, String> {
    resolve_model_binding(context, None)
}

pub(crate) fn resolve_model_endpoint_and_key_now(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<ModelEndpointSnapshot, String> {
    resolve_model_binding(&context.without_read_retries(), Some(deadline))
}

fn resolve_model_binding(
    context: &RuntimeContext,
    deadline: Option<std::time::Instant>,
) -> Result<ModelEndpointSnapshot, String> {
    check_read_deadline(deadline).map_err(InspectError::into_message)?;
    let document = raw_config(context)?;
    let harness_disk_key = if deadline.is_some() {
        read_harness_key_within(context, deadline)?
    } else {
        harness_credential(context)
    };
    let default_raw = context.dependency_url("model");
    let read = |conn: Option<&Connection>| match conn {
        None => resolve_model_endpoint_from_parts(
            None,
            Some(&document),
            default_raw,
            harness_disk_key.clone(),
            Vec::new(),
            None,
        ),
        Some(conn) => read_snapshot_tx(conn, |tx| {
            resolve_model_endpoint_in_conn(
                Some(tx),
                Some(&document),
                default_raw,
                harness_disk_key.clone(),
            )
        }),
    };
    match deadline {
        Some(deadline) => read_store_now(context, deadline, read),
        None => read_store(context, read),
    }
}

pub(crate) fn has_stored_setting(conn: &Connection, key: &str) -> Result<bool, (u16, String)> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1)",
        [key],
        |row| row.get(0),
    )
    .map_err(|_| (503, STORAGE_ERROR.to_string()))
}

pub(crate) fn stored_secrets(context: &RuntimeContext) -> Result<Vec<String>, String> {
    let mut secrets: Vec<_> = read_secrets(context)?
        .into_iter()
        .map(|(_, _, credential)| credential)
        .collect();
    secrets.extend(read_store(context, |conn| match conn {
        None => Ok(Vec::new()),
        Some(conn) => read_snowluma_secrets(conn),
    })?);
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.dedup();
    Ok(secrets)
}

pub(crate) fn route_redaction_material(
    context: &RuntimeContext,
) -> Result<(Vec<String>, Vec<(usize, String)>), String> {
    route_redaction_material_inner(context, None)
}

/// Deadline-bounded sibling of [`route_redaction_material`] used by Wake Briefing verbatim reads.
pub(crate) fn route_redaction_material_within(
    context: &RuntimeContext,
    deadline: std::time::Instant,
) -> Result<(Vec<String>, Vec<(usize, String)>), String> {
    route_redaction_material_inner(context, Some(deadline))
}

fn route_redaction_material_inner(
    context: &RuntimeContext,
    hard_deadline: Option<std::time::Instant>,
) -> Result<(Vec<String>, Vec<(usize, String)>), String> {
    #[cfg(test)]
    super::REDACTION_DEADLINES.with(|trace| {
        if let Some(deadlines) = trace.borrow_mut().as_mut() {
            deadlines.push(hard_deadline);
        }
    });
    read_redaction_snapshot(context, hard_deadline, |_, keys, hashes| Ok((keys, hashes)))
}

// An audit fallback may see a newer row than the initial prompt selection.
// Derive its current credentials and retired hashes in that same read transaction.
fn read_redaction_snapshot<T>(
    context: &RuntimeContext,
    hard_deadline: Option<std::time::Instant>,
    read: impl Fn(Option<&Connection>, Vec<String>, Vec<(usize, String)>) -> Result<T, InspectError>,
) -> Result<T, String> {
    let deadline = hard_deadline.unwrap_or_else(|| std::time::Instant::now() + WAL_SWITCH_WAIT);
    if std::time::Instant::now() >= deadline {
        return Err(WAKE_READ_EXPIRED.to_string());
    }
    let disk_key = read_harness_key_within(context, hard_deadline)?;
    if std::time::Instant::now() >= deadline {
        return Err(WAKE_READ_EXPIRED.to_string());
    }
    read_store_bounded(context, deadline, hard_deadline, true, |conn| match conn {
        None => {
            let mut keys = Vec::new();
            keys.extend(disk_key.clone());
            read(None, keys, Vec::new())
        }
        Some(conn) => {
            let guard = her_memory::SqlDeadlineGuard::arm(conn, deadline)
                .map_err(|msg| InspectError::Fatal(msg.to_string()))?;
            let res = read_snapshot_tx(conn, |tx| {
                check_read_deadline(Some(deadline))?;
                let (keys, _) = collect_known_secrets_and_hashes(tx, disk_key.as_deref())?;
                check_read_deadline(Some(deadline))?;
                let hashes = read_known_secret_hashes(tx)?;
                check_read_deadline(hard_deadline)?;
                read(Some(tx), keys, hashes)
            });
            if guard.finish() || std::time::Instant::now() >= deadline {
                return Err(InspectError::Fatal(WAKE_READ_EXPIRED.to_string()));
            }
            res
        }
    })
}

pub(crate) fn harness_credential(context: &RuntimeContext) -> Option<String> {
    read_harness_key(context).ok().flatten()
}

fn read_harness_key(context: &RuntimeContext) -> Result<Option<String>, String> {
    read_harness_key_within(context, None)
}

fn read_harness_key_within(
    context: &RuntimeContext,
    deadline: Option<std::time::Instant>,
) -> Result<Option<String>, String> {
    let text = if deadline.is_some() {
        context.read_optional_text_for_wait(
            RuntimeArea::Config,
            "harness-api-key",
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
    } else {
        context.read_optional_text(RuntimeArea::Config, "harness-api-key")
    }
    .map_err(|_| CONFIG_ERROR.to_string())?;
    Ok(text
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty()))
}

fn reject_credential_text(
    conn: &Connection,
    setting: &Setting,
    raw_value: Option<&Value>,
    value: &Value,
    harness_key: Option<&str>,
) -> Result<(), (u16, String)> {
    let prompt_text = value.as_str().filter(|_| setting.kind.text_default().is_some());
    let is_endpoint = setting.key == HARNESS_API_BASE_URL.key;
    let routes = value.as_array().filter(|_| setting.key == HARNESS_ROUTES.key);
    if prompt_text.is_none() && !is_endpoint && routes.is_none() {
        return Ok(());
    }
    let secrets = secrets_in(conn).map_err(|error| (503, error))?;
    let known_secrets = collect_known_secrets(&secrets, harness_key);
    let scrubbed_hashes = if is_endpoint {
        read_scrubbed_endpoint_hashes(conn).map_err(|error| (503, error.into_message()))?
    } else {
        Vec::new()
    };
    let has_endpoint_key = |text: &str| secrets.iter().any(|(_, _, key)| text.contains(key));
    let has_any_credential = |text: &str| text_contains_any_secret(text, &known_secrets);
    let endpoint_has_credential = |v: &Value| {
        value_has_leaked_endpoint(v, Some(&known_secrets), Some(&scrubbed_hashes))
    };
    if prompt_text.is_some_and(has_any_credential)
        || (is_endpoint
            && (endpoint_has_credential(value)
                || raw_value.is_some_and(endpoint_has_credential)))
        || routes.is_some_and(|routes| {
            routes.iter().any(|route| {
                ["id", "model"]
                    .iter()
                    .filter_map(|field| route[*field].as_str())
                    .any(has_endpoint_key)
            })
        })
    {
        return Err((400, "setting text contains a credential".to_string()));
    }
    Ok(())
}

/// The last good version of a text setting whose stored value is refused (a row changed outside `apply`, or a denied
/// term a later release added): the newest value in the global audit that the setting accepts, such as the default a
/// reset stored. A global audit row without a new value (an undo that removed the stored value) ends the search.
/// When there is no usable row, the file's value or the default applies.
fn last_good(conn: &Connection, setting: &Setting, accepted: impl Fn(&Value) -> bool) -> Option<Value> {
    last_good_within(conn, setting, accepted, None).ok().flatten()
}

fn last_good_within(
    conn: &Connection,
    setting: &Setting,
    accepted: impl Fn(&Value) -> bool,
    deadline: Option<std::time::Instant>,
) -> Result<Option<Value>, InspectError> {
    #[cfg(test)]
    if setting.key == "prompt.repeat" {
        super::PROMPT_AUDIT_DEADLINE.with(|observed| observed.set(deadline));
    }
    check_read_deadline(deadline)?;
    let mut statement = match conn
        .prepare("SELECT new_value FROM settings_audit WHERE scope='global' AND key=?1 ORDER BY id DESC")
    {
        Ok(stmt) => stmt,
        Err(err) if deadline.is_some() => return Err(InspectError::from_sqlite(err)),
        Err(_) => return Ok(None),
    };
    let mut rows = match statement.query([setting.key]) {
        Ok(rows) => rows,
        Err(err) if deadline.is_some() => return Err(InspectError::from_sqlite(err)),
        Err(_) => return Ok(None),
    };
    loop {
        check_read_deadline(deadline)?;
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(None),
            Err(err) if deadline.is_some() => return Err(InspectError::from_sqlite(err)),
            Err(_) => return Ok(None),
        };
        let text: Option<String> = match row.get(0) {
            Ok(val) => val,
            Err(err) if deadline.is_some() => return Err(InspectError::from_sqlite(err)),
            Err(_) => return Ok(None),
        };
        let Some(raw) = text else {
            return Ok(None);
        };
        let value = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|value| setting.normalize(&value))
            .filter(|value| accepted(value));
        if value.is_some() {
            return Ok(value);
        }
    }
}

/// The newest audited text of text setting `key` that the registry accepts and that `accepted` takes, read through the
/// store's read-only connection; `None` when there is no store, no such row, or the search ends (`last_good`). Used when
/// a text that passed the load check fails the delivery credential check.
pub(crate) fn last_good_text(
    context: &RuntimeContext,
    key: &str,
    accepted: impl Fn(&str) -> bool,
) -> Option<String> {
    let setting = find(key)?;
    read_store(context, |conn| {
        let Some(conn) = conn else { return Ok(None) };
        Ok(last_good(conn, setting, |value| value.as_str().is_some_and(&accepted))
            .and_then(|value| value.as_str().map(str::to_string)))
    })
    .ok()
    .flatten()
}

/// Recheck the complete rule group, its audit candidates and compiled
/// fallbacks in one fresh snapshot under the original Wake deadline.
pub(crate) fn wake_text_fallback(
    context: &RuntimeContext,
    values: &[(&'static str, String)],
    deadline: std::time::Instant,
    accepted: impl Fn(&str, &str, &[String], &[(usize, String)]) -> bool,
) -> Result<Vec<(&'static str, String)>, String> {
    read_redaction_snapshot(context, Some(deadline), |conn, keys, hashes| {
        let mut verified = values.to_vec();
        for (key, value) in &mut verified {
            check_read_deadline(Some(deadline))?;
            let setting = find(key).ok_or_else(|| InspectError::Fatal(CONFIG_ERROR.into()))?;
            let default = setting
                .kind
                .text_default()
                .ok_or_else(|| InspectError::Fatal(CONFIG_ERROR.into()))?;
            let safe = |s: &str| accepted(s, default, &keys, &hashes);
            if safe(value) {
                continue;
            }
            if let Some(conn) = conn {
                let prior = last_good_within(
                    conn,
                    setting,
                    |v| v.as_str().is_some_and(safe),
                    Some(deadline),
                )?;
                if let Some(text) = prior.as_ref().and_then(Value::as_str) {
                    *value = text.to_owned();
                    continue;
                }
            }
            *value = if safe(default) {
                default.to_owned()
            } else {
                String::new()
            };
        }
        check_read_deadline(Some(deadline))?;
        Ok(verified)
    })
}

/// One stderr line per text setting and process when its stored value is refused at load.
fn report_refused_text(key: &'static str) {
    static REPORTED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut reported = REPORTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !reported.contains(&key) {
        reported.push(key);
        crate::safe_eprintln!("[settings] {key}: the text is refused; its last good version or the default applies");
    }
}

/// How long a writer waits for the store gate and for other connections to let go while it switches a new store to
/// WAL (the same as `busy_timeout`).
pub(crate) const WAL_SWITCH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Per-attempt busy wait for read-only inspection and backup connections inside `retry_until`, so
/// a single busy wait cannot consume the full `WAL_SWITCH_WAIT` budget before sidecars are re-checked.
const READ_BUSY_TIMEOUT_MS: u64 = 100;

/// Puts the store in WAL mode. The switch asks for the write lock while it holds a read lock, and SQLite then answers
/// SQLITE_BUSY at once, without `busy_timeout`, when another connection in any process holds the write lock. The
/// caller holds `locks/settings-store.lock` (`write_store`), so a store not yet in WAL is switched one writer at a
/// time, and the switch is retried while another connection holds a lock, until `WAL_SWITCH_WAIT`. A store already in
/// WAL is left as it is.
fn enable_wal(conn: &Connection) -> Result<(), String> {
    let mode = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, String>(0));
    if mode("PRAGMA journal_mode").is_ok_and(|mode| mode.eq_ignore_ascii_case("wal")) {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
    loop {
        let busy = match mode("PRAGMA journal_mode=WAL") {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => true,
            Err(rusqlite::Error::SqliteFailure(error, _)) => {
                matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                        | rusqlite::ErrorCode::FileLockingProtocolFailed
                )
            }
            Err(_) => false,
        };
        #[cfg(test)]
        if busy {
            WAL_SWITCH_BUSY.fetch_add(1, Ordering::SeqCst);
        }
        if !busy || std::time::Instant::now() >= deadline {
            return Err(STORAGE_ERROR.to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

const SETTINGS_AUDIT_NO_UPDATE_SQL: &str = "CREATE TRIGGER settings_audit_no_update BEFORE UPDATE ON settings_audit \
 BEGIN SELECT RAISE(ABORT,'settings audit is append only'); END";

/// Schema version 1 as (type, name, table, CREATE text): the statements this release runs, in order.
const SCHEMA_V1: [(&str, &str, &str, &str); 4] = [
    (
        "table",
        "settings",
        "settings",
        "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, revision INTEGER NOT NULL, \
         updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL)",
    ),
    (
        "table",
        "settings_audit",
        "settings_audit",
        "CREATE TABLE settings_audit (id INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL, \
         actor TEXT NOT NULL, source TEXT NOT NULL, scope TEXT NOT NULL, key TEXT NOT NULL, old_value TEXT, \
         new_value TEXT, request_id TEXT NOT NULL)",
    ),
    (
        "trigger",
        "settings_audit_no_update",
        "settings_audit",
        SETTINGS_AUDIT_NO_UPDATE_SQL,
    ),
    (
        "trigger",
        "settings_audit_no_delete",
        "settings_audit",
        "CREATE TRIGGER settings_audit_no_delete BEFORE DELETE ON settings_audit \
         BEGIN SELECT RAISE(ABORT,'settings audit is append only'); END",
    ),
];

/// The objects SQLite adds for schema version 1: the primary-key index of `settings` (no text) and `sqlite_sequence`
/// for the AUTOINCREMENT key of `settings_audit`.
const SCHEMA_V1_IMPLICIT: [(&str, &str, &str, Option<&str>); 2] = [
    ("index", "sqlite_autoindex_settings_1", "settings", None),
    ("table", "sqlite_sequence", "sqlite_sequence", Some("CREATE TABLE sqlite_sequence(name,seq)")),
];

/// What schema version 2 adds to version 1 (#218), as (type, name, table, CREATE text): the values kept per
/// conversation, one row per conversation and setting (`store/conversation.rs`).
const SCHEMA_V2_ADDED: [(&str, &str, &str, &str); 1] = [(
    "table",
    "conversation_settings",
    "conversation_settings",
    "CREATE TABLE conversation_settings (conversation TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, \
     revision INTEGER NOT NULL, updated_ms INTEGER NOT NULL, updated_by TEXT NOT NULL, PRIMARY KEY (conversation, key))",
)];

/// The object SQLite adds for schema version 2: the primary-key index of `conversation_settings` (no text).
const SCHEMA_V2_IMPLICIT: [(&str, &str, &str, Option<&str>); 1] =
    [("index", "sqlite_autoindex_conversation_settings_1", "conversation_settings", None)];

/// Whether `sqlite_master` holds exactly the declared schema version: the same objects
/// (type, name, table) with the same CREATE text after `normalized_sql`, and nothing else. A store that claims the
/// version without it is refused before it is touched, so the WAL switch never rewrites its header.
fn has_settings_schema(conn: &Connection, version: i64) -> Result<bool, InspectError> {
    type Object = (String, String, String, Option<String>);
    let mut statement = conn
        .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master")
        .map_err(InspectError::from_sqlite)?;
    let mut found = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<Object>, _>>())
        .map_err(InspectError::from_sqlite)?;
    let v2 = SCHEMA_V2_ADDED.iter().filter(|_| version >= 2);
    let v2_indexes = SCHEMA_V2_IMPLICIT.iter().filter(|_| version >= 2);
    let v3 = crate::console_auth::SCHEMA_V3_ADDED.iter().filter(|_| version >= 3);
    let v3_indexes = crate::console_auth::SCHEMA_V3_IMPLICIT.iter().filter(|_| version >= 3);
    let mut expected: Vec<Object> = SCHEMA_V1
        .iter()
        .chain(v2)
        .chain(v3)
        .map(|(kind, name, table, sql)| {
            (kind.to_string(), name.to_string(), table.to_string(), Some(sql.to_string()))
        })
        .chain(
            SCHEMA_V1_IMPLICIT
                .iter()
                .chain(v2_indexes)
                .chain(v3_indexes)
                .map(|(kind, name, table, sql)| {
                    (
                        kind.to_string(),
                        name.to_string(),
                        table.to_string(),
                        sql.map(str::to_string),
                    )
                }),
        )
        .collect();
    for objects in [&mut found, &mut expected] {
        for object in objects.iter_mut() {
            object.3 = object.3.as_deref().map(normalized_sql);
        }
        objects.sort();
    }
    Ok(found == expected)
}

pub(crate) fn open_store_for_write(context: &RuntimeContext) -> Result<Connection, String> {
    open_for_write(context, &raw_config(context)?)
}

fn is_transient_acl_error(reason: &str) -> bool {
    reason.contains("Win32 error 5)")
        || reason.contains("Win32 error 32)")
        || reason.contains("Win32 error 33)")
        || reason.contains("Win32 error 303)")
}

fn restrict_store_file(
    file: &std::path::Path,
    optional: bool,
    deadline: std::time::Instant,
) -> Result<(), String> {
    retry_until(deadline, || {
        match crate::guarded_fs::restrict_file(file, crate::guarded_fs::AclPolicy::OwnerSystemAdmins) {
            Ok(()) => Ok(()),
            Err(crate::guarded_fs::AclError::Missing(_)) if optional => Ok(()),
            Err(crate::guarded_fs::AclError::Refused(reason)) if is_transient_acl_error(&reason) => {
                Err(InspectError::Retry(STORAGE_ERROR.to_string()))
            }
            Err(_) => Err(InspectError::Fatal(STORAGE_ERROR.to_string())),
        }
    })
}

/// Opens the store for a write: created when missing, given its schema in one transaction when new, refused when its
/// schema is newer than this release's (checked before anything is written). A new store gets schema version 1; a
/// write that keeps a conversation's value migrates it to version 2 inside its own transaction (`migrate`). The caller
/// holds the store gate (`write_store`).
fn open_for_write(context: &RuntimeContext, document: &Value) -> Result<Connection, String> {
    // Refuse what this release cannot use before any connection that can write opens the store.
    match inspect(context)? {
        Inspection::Ready(conn) => migration::require_live_store(context, document, Some(&conn))?,
        Inspection::Missing | Inspection::Fresh => migration::require_live_store(context, document, None)?,
    }
    let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
    let path = check_write_paths(context, deadline)?;
    // Protect existing files before opening a write connection. SQLite's Unix sidecars use the database mode.
    match crate::guarded_fs::create_protected_file(
        &path,
        crate::guarded_fs::AclPolicy::OwnerSystemAdmins,
    ) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(STORAGE_ERROR.to_string()),
    }
    for file in std::iter::once(path.clone()).chain(SIDECARS.map(|name| path.with_file_name(name))) {
        restrict_store_file(&file, file != path, deadline)?;
    }
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| STORAGE_ERROR.to_string())?;
    // No checkpoint on close until the store is known to be usable, so a refusal below leaves it as it was.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true).map_err(|_| STORAGE_ERROR.to_string())?;
    conn.execute_batch("PRAGMA busy_timeout=5000;").map_err(|_| STORAGE_ERROR.to_string())?;
    // The same checks again, for a store changed since the inspection.
    retry_until(deadline, || check_schema_checked(&conn))?;
    enable_wal(&conn)?;
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;")
        .map_err(|_| STORAGE_ERROR.to_string())?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|_| STORAGE_ERROR.to_string())?;
    // BEGIN IMMEDIATE opens and pins the Windows WAL and its index before any row is written.
    // The journal used for switching to WAL carries SQLite's database header page only.
    #[cfg(windows)]
    for name in &SIDECARS[..2] {
        restrict_store_file(&path.with_file_name(name), false, deadline)?;
    }
    match retry_until(deadline, || schema_version_checked(&tx))? {
        0 => {
            for (_, _, _, sql) in SCHEMA_V1 {
                tx.execute_batch(sql).map_err(|_| STORAGE_ERROR.to_string())?;
            }
            tx.execute_batch("PRAGMA user_version=1;").map_err(|_| STORAGE_ERROR.to_string())?;
        }
        1..=SCHEMA_VERSION => {}
        version => return Err(refuse_version(version)),
    }
    tx.commit().map_err(|_| STORAGE_ERROR.to_string())?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false).map_err(|_| STORAGE_ERROR.to_string())?;
    Ok(conn)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// A request id for audit rows: the time, the process and a per-process sequence.
fn request_id(at: i64) -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!("{at}-{}-{}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed))
}

/// The stored `config.json` as a JSON object (a leading UTF-8 BOM accepted), never the overlaid view.
pub(super) fn raw_config(context: &RuntimeContext) -> Result<Value, String> {
    let text = context.read_text(RuntimeArea::Config, CONFIG).map_err(|_| CONFIG_ERROR.to_string())?;
    parse_config(&text)
}

fn parse_config(text: &str) -> Result<Value, String> {
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| CONFIG_ERROR.to_string())
}

/// Startup takes all eligible global values. An interactive write can only take ownership of
/// security policy that it explicitly changes, and must be able to undo that change.
enum Seed<'a> {
    Startup,
    Write(&'a [&'static str]),
    Undo,
}

pub(crate) fn bootstrap_credentials(document: &Value) -> Vec<String> {
    super::bootstrap_credential_pointers()
        .filter_map(|pointer| document.pointer(pointer))
        .flat_map(|value| value.as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(value)))
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty() && !matches!(*key, "(已隐藏)" | "(hidden)" | "[redacted]"))
        .map(str::to_owned)
        .collect()
}

/// Copy each never-stored setting and its migration audit row in one transaction. Finish with
/// rollout so its eligibility check sees every access row, regardless of registry order.
fn seed(
    conn: &Connection, document: &Value, at: i64, mode: Seed<'_>, harness_key: Option<&str>,
) -> Result<(), (u16, String)> {
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let previous = read_known_secret_hashes(conn).map_err(|e| (503, e.into_message()))?;
    if let Some(disk_key) = harness_key {
        record_known_secret_hashes(conn, &[disk_key], SEED_ACTOR)?;
    }
    if matches!(mode, Seed::Undo) {
        return Ok(());
    }
    let mut credentials = bootstrap_credentials(document);
    if matches!(mode, Seed::Startup) {
        let stored = secrets_in(conn).map_err(|error| (503, error))?;
        credentials.extend(collect_known_secrets(&stored, harness_key));
        credentials.extend(read_snowluma_secrets(conn).map_err(|e| (503, e.into_message()))?);
    }
    // Record both spellings before normalization can drop a credential's trailing slash.
    // A retry after key rotation must still suppress the original URL.
    remember_config_endpoint(conn, document, &credentials, SEED_ACTOR)?;
    let request = request_id(at);
    let ordinary = registry().filter(|setting| !setting.secret && setting.key != ROLLOUT_GROUPS.key);
    for setting in ordinary.chain([&ROLLOUT_GROUPS]) {
        let own_write_only = setting.confirmed() && setting.key != ROLLOUT_GROUPS.key;
        if let Seed::Write(written) = mode {
            if own_write_only && !written.contains(&setting.key) {
                continue;
            }
        }
        let Some(found) = setting.found_in(document) else { continue };
        // A legacy prompt or route may repeat a key that has never been stored in SQLite.
        // Keep it out of the migration audit, including on retries after key rotation.
        if !setting.confirmed() && !found.is_number() {
            let mut fields = Vec::new();
            collect_value_strings(found, &mut fields);
            let matched: Vec<_> = credentials.iter().map(String::as_str)
                .filter(|key| fields.iter().any(|text| text.contains(*key)))
                .collect();
            if !matched.is_empty() {
                record_known_secret_hashes(conn, &matched, SEED_ACTOR)?;
                continue;
            }
            if !previous.is_empty() && fields.iter().any(|text| {
                crate::harness::routes::redact_credentials_and_hashes(text, &[], &previous) != *text
            }) {
                continue;
            }
        }
        let known: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1) OR EXISTS(SELECT 1 FROM settings_audit WHERE key=?1)",
                [setting.key],
                |row| row.get(0),
            )
            .map_err(failed)?;
        if known {
            continue;
        }
        if setting.key == ROLLOUT_GROUPS.key && !rollout_can_seed(conn, document, found)? {
            continue;
        }
        let strict_list = matches!(mode, Seed::Startup)
            || (setting.key.starts_with("allow.") && found.as_array().is_some_and(|items| {
                !items.is_empty() && setting.read(document).as_array().is_some_and(Vec::is_empty)
            }));
        let candidate = if requires_visual_validation(setting.key)
            || (own_write_only && setting.key != OWNER.key && (!setting.access() || strict_list))
        {
            // The legacy runtime compares IDs as strings. A lossy conversion such as
            // ["07001"] to [] would enable allowAllWhenEmpty.
            setting.normalize(found)
        } else {
            setting.kind.seed(found)
        };
        let Some(value) = candidate else {
            if own_write_only && matches!(mode, Seed::Write(_)) {
                return Err((
                    409,
                    format!(
                        "config.json holds a value of {} the settings store cannot keep ({}); correct it there first",
                        setting.key,
                        setting.refusal(found)
                    ),
                ));
            }
            continue;
        };
        match reject_credential_text(conn, setting, Some(found), &value, harness_key) {
            Ok(()) => {}
            Err((400, _)) => continue,
            Err(error) => return Err(error),
        }
        let text = value.to_string();
        conn.execute(
            "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, 1, ?3, ?4)",
            params![setting.key, text, at, SEED_ACTOR],
        )
        .map_err(failed)?;
        conn.execute(
            "INSERT INTO settings_audit(at_ms, actor, source, scope, key, old_value, new_value, request_id)
             VALUES(?1, ?2, 'migration', 'global', ?3, NULL, ?4, ?5)",
            params![at, SEED_ACTOR, setting.key, text, request],
        )
        .map_err(failed)?;
        if setting.confirmed() {
            policy::mark_required(conn, setting, true, at)?;
        }
    }
    Ok(())
}

struct EndpointWriteGuard {
    known_secrets: Vec<String>,
    scrubbed_hashes: Vec<String>,
    endpoint_suppressed: bool,
}

impl EndpointWriteGuard {
    fn from_disk_key(harness_disk_key: Option<&str>) -> Self {
        Self {
            known_secrets: harness_disk_key.map(str::to_string).into_iter().collect(),
            scrubbed_hashes: Vec::new(),
            endpoint_suppressed: false,
        }
    }

    fn scrub(&self, document: &mut Value) -> bool {
        if self.endpoint_suppressed
            || config_has_leaked_endpoint(document, Some(&self.known_secrets), Some(&self.scrubbed_hashes))
            || config_has_leaked_endpoint(document, Some(&bootstrap_credentials(document)), None)
        {
            return remove_member(document, HARNESS_API_BASE_URL.pointer);
        }
        false
    }
}

fn read_endpoint_write_guard(
    conn: &Connection,
    harness_disk_key: Option<&str>,
    fail_on_unscrubbed_malformed: bool,
) -> Result<EndpointWriteGuard, InspectError> {
    let (known_secrets, scrubbed_hashes) =
        collect_known_secrets_and_hashes(conn, harness_disk_key)?;
    let endpoint_suppressed = match stored_model_endpoint_override(conn)? {
        Some(StoredEndpointOverride::Suppressed) => true,
        Some(StoredEndpointOverride::Value { raw_text, raw, canonical }) => {
            value_override_is_scrubbed(
                &raw_text,
                &raw,
                &canonical,
                &known_secrets,
                &scrubbed_hashes,
            )
        }
        Some(StoredEndpointOverride::Malformed { raw_text, parsed }) => {
            if malformed_override_is_scrubbed(
                &raw_text,
                parsed.as_ref(),
                &known_secrets,
                &scrubbed_hashes,
            ) {
                true
            } else if fail_on_unscrubbed_malformed {
                return Err(InspectError::Fatal(STORAGE_ERROR.to_string()));
            } else {
                false
            }
        }
        _ => false,
    };
    Ok(EndpointWriteGuard {
        known_secrets,
        scrubbed_hashes,
        endpoint_suppressed,
    })
}

/// Guard a bootstrap edit against publishing an endpoint containing a credential, including
/// malformed values and entries whose credentials have since been rotated.
pub(crate) fn scrub_config_endpoint(context: &RuntimeContext, document: &mut Value) -> Result<bool, String> {
    let key = read_harness_key(context)?;
    let guard = read_store(context, |conn| match conn {
        None => Ok(EndpointWriteGuard::from_disk_key(key.as_deref())),
        Some(conn) => read_snapshot_tx(conn, |tx| read_endpoint_write_guard(tx, key.as_deref(), true)),
    })?;
    Ok(guard.scrub(document))
}

fn collect_value_strings<'a>(value: &'a Value, out: &mut Vec<std::borrow::Cow<'a, str>>) {
    match value {
        Value::String(s) => out.push(std::borrow::Cow::Borrowed(s.as_str())),
        Value::Number(n) => out.push(std::borrow::Cow::Owned(n.to_string())),
        Value::Array(items) => {
            for item in items {
                collect_value_strings(item, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                out.push(std::borrow::Cow::Borrowed(k.as_str()));
                collect_value_strings(v, out);
            }
        }
        _ => {}
    }
}

fn value_has_leaked_endpoint(
    value: &Value,
    known_secrets: Option<&[String]>,
    scrubbed_hashes: Option<&[String]>,
) -> bool {
    let mut strings = Vec::new();
    collect_value_strings(value, &mut strings);
    strings
        .into_iter()
        .any(|s| endpoint_value_is_scrubbed(s.as_ref(), known_secrets, scrubbed_hashes))
}

fn config_has_leaked_endpoint(
    document: &Value,
    known_secrets: Option<&[String]>,
    scrubbed_hashes: Option<&[String]>,
) -> bool {
    HARNESS_API_BASE_URL
        .found_in(document)
        .filter(|v| !v.is_null())
        .is_some_and(|value| value_has_leaked_endpoint(value, known_secrets, scrubbed_hashes))
}

/// Creates the store with its schema and no value, as a crash after the schema commit leaves it (test seam). It takes
/// the store gate like every writer.
#[cfg(test)]
pub(crate) fn create_store(context: &RuntimeContext) -> Result<(), String> {
    let _gate = store_gate(context, std::time::Instant::now() + WAL_SWITCH_WAIT)?;
    open_for_write(context, &raw_config(context)?).map(drop)
}

fn write_config(
    context: &RuntimeContext,
    document: &Value,
    authority: Option<&crate::runtime::AuthorityGuard<'_>>,
) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(document).map_err(|_| CONFIG_ERROR.to_owned())?;
    context.write_atomic_from(RuntimeArea::Config, CONFIG, &mut text.as_slice(), authority)
        .map_err(|_| CONFIG_ERROR.to_owned())
}

/// An undo to SQL absence must not resurrect the file's old fallback value. Remove both
/// spellings before committing, while the old row still protects reads if the commit fails.
fn remove_from_config<'a>(
    context: &RuntimeContext,
    conn: &Connection,
    document: &mut Value,
    removed: impl IntoIterator<Item = &'a Setting>,
    key: Option<&str>,
    authority: &crate::runtime::AuthorityGuard<'_>,
) -> Result<(), (u16, String)> {
    let guard = read_endpoint_write_guard(conn, key, true)
        .map_err(|error| (503, error.into_message()))?;
    let mut changed = guard.scrub(document);
    for setting in removed {
        changed |= remove_setting(document, setting);
    }
    if changed {
        let mut effective = document.clone();
        overlay_values(&mut effective, &read_stored_values(conn).map_err(|e| (503, e))?);
        crate::config::canonical_config(&effective).map_err(|_| (503, CONFIG_ERROR.to_owned()))?;
        write_config(context, document, Some(authority)).map_err(|error| (503, error))?;
    }
    Ok(())
}

/// The durable transaction can succeed even when the subsequent physical cleanup fails.
/// Policy callers also need the committed revision receipt in that case.
struct Committed<T> {
    value: T,
    cleanup_error: Option<String>,
}

impl<T> Committed<T> {
    fn finish(self) -> Result<T, (u16, String)> {
        match self.cleanup_error {
            Some(error) => Err((503, error)),
            None => Ok(self.value),
        }
    }
}

fn write_conversation<T>(
    context: &RuntimeContext,
    write: impl FnOnce(&Connection) -> Result<T, (u16, String)>,
) -> Result<T, (u16, String)> {
    write_store(context, false, &[], true, None, None, |conn, _, _| {
        write(conn).map(|result| (result, false))
    })?.finish()
}

pub(crate) fn checkpoint_wal_truncate(
    conn: &Connection,
    deadline: std::time::Instant,
) -> Result<(), String> {
    retry_until(deadline, || {
        let (busy, log, checkpointed): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(InspectError::from_sqlite)?;
        if busy == 0 && (log == 0 || checkpointed >= log) {
            Ok(())
        } else {
            Err(InspectError::Retry(STORAGE_ERROR.to_string()))
        }
    })
}

fn upsert_scrub_cleanup_pending(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
         updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
        params![SCRUB_CLEANUP_PENDING_KEY, "true", 1_i64, now_ms(), SEED_ACTOR],
    )
    .map(|_| ())
    .map_err(|_| STORAGE_ERROR.to_string())
}

/// The caller holds the configuration gate. Publish policy under transport authority, then
/// the settings gate. Scoped revocation and audit rows share the immediate transaction.
/// Any config scrub uses the held authority or runs after the store gate is released.
fn write_store<T>(
    context: &RuntimeContext,
    existing_only: bool,
    written: &[&'static str],
    conversations: bool,
    authority: Option<&crate::runtime::AuthorityGuard<'_>>,
    expected_revision: Option<(&str, &str)>,
    write: impl FnOnce(&Connection, &mut Value, Option<&str>) -> Result<(T, bool), (u16, String)>,
) -> Result<Committed<T>, (u16, String)> {
    let unavailable = |error: String| -> (u16, String) { (503, error) };
    let harness_key = read_harness_key(context).map_err(unavailable)?;
    let mut document = raw_config(context).map_err(unavailable)?;
    let policy = written.iter().any(|key| find(key).is_some_and(Setting::confirmed));
    if policy {
        check_policy_parents(&document).map_err(unavailable)?;
    }
    // Undo never takes ownership of unrelated file settings, including rollout.
    let may_publish_policy = policy || (!existing_only && ROLLOUT_GROUPS.found_in(&document).is_some());
    let acquired = if authority.is_none() && may_publish_policy {
        Some(context.authority_gate().map_err(unavailable)?)
    } else {
        None
    };
    let authority = authority.or(acquired.as_ref());
    let mut cleanup_failed = false;
    let (result, scrub_config) = {
        let _gate = store_gate(context, std::time::Instant::now() + WAL_SWITCH_WAIT)
            .map_err(unavailable)?;
        if existing_only && matches!(inspect(context).map_err(unavailable)?, Inspection::Missing | Inspection::Fresh) {
            return Err((404, UNKNOWN_ENTRY_ERROR.to_string()));
        }
        let mut conn = open_for_write(context, &document).map_err(unavailable)?;
        if may_publish_policy {
            migration::bind_policy_store(context, &document, &conn).map_err(unavailable)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| unavailable(STORAGE_ERROR.to_string()))?;
        if let Some((key, expected)) = expected_revision {
            edit_revision::check(&tx, key, expected)?;
        }
        if conversations {
            migrate(&tx).map_err(unavailable)?;
        }
        let mode = if existing_only { Seed::Undo } else { Seed::Write(written) };
        seed(&tx, &document, now_ms(), mode, harness_key.as_deref())?;
        let access_before = access_rows(&tx)?;
        let pending_before = stored_row(&tx, SCRUB_CLEANUP_PENDING_KEY)?;
        let (result, scrubbed) = write(&tx, &mut document, harness_key.as_deref())?;
        let scrub_config = document.pointer(HARNESS_API_BASE_URL.pointer).is_some()
            && read_endpoint_write_guard(&tx, harness_key.as_deref(), false)
                .map_err(|e| unavailable(e.into_message()))?.scrub(&mut document);
        let needs_cleanup = scrubbed || pending_before.is_some();
        if scrubbed && pending_before.is_none() {
            upsert_scrub_cleanup_pending(&tx).map_err(unavailable)?;
        }
        if access_rows(&tx)? != access_before {
            conversation::clear_unadmitted(&tx, context, &document)?;
        }
        #[cfg(test)]
        if PANIC_BEFORE_COMMIT.with(|panic| panic.replace(false)) {
            panic!("settings: simulated crash before the store commit");
        }
        tx.commit().map_err(|_| unavailable(STORAGE_ERROR.to_string()))?;
        if needs_cleanup {
            let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
            let pre_delete = conn
                .execute_batch("VACUUM;")
                .map_err(|_| STORAGE_ERROR.to_string())
                .and_then(|_| checkpoint_wal_truncate(&conn, deadline))
                .and_then(|_| {
                    conn.execute(
                        "DELETE FROM settings WHERE key=?1",
                        [SCRUB_CLEANUP_PENDING_KEY],
                    )
                    .map(|_| ())
                    .map_err(|_| STORAGE_ERROR.to_string())
                });
            if pre_delete.is_err() {
                cleanup_failed = true;
            } else {
                let second_truncate = {
                    #[cfg(test)]
                    if FAIL_SECOND_WAL_TRUNCATE.with(|fail| fail.replace(false)) {
                        Err(STORAGE_ERROR.to_string())
                    } else {
                        checkpoint_wal_truncate(&conn, deadline)
                    }
                    #[cfg(not(test))]
                    checkpoint_wal_truncate(&conn, deadline)
                };
                if second_truncate.is_err() {
                    let _ = upsert_scrub_cleanup_pending(&conn);
                    cleanup_failed = true;
                }
            }
        }
        (result, scrub_config)
    };
    // Always remove a credential-bearing endpoint, even after a failed WAL truncate.
    let cleanup_error = if scrub_config {
        write_config(context, &document, authority).err()
    } else {
        None
    }.or_else(|| cleanup_failed.then(|| STORAGE_ERROR.to_owned()));
    Ok(Committed { value: result, cleanup_error })
}

/// Authoritatively commits healed SnowLuma credentials/endpoints to `settings.db` (Step 1)
/// without writing `config.json` yet; `config_tx::persist_snowluma_endpoint` performs the
/// `config.json` mirror write as Step 2 after this transaction commits.
/// Caller holds `config_gate` -> `authority.lock`; this helper acquires `store_gate` (#6).
pub(crate) fn persist_snowluma_settings(
    context: &RuntimeContext,
    access_token: &str,
    ws_access_token: Option<&str>,
    ws_url: Option<&str>,
    http_url: Option<&str>,
) -> Result<(), String> {
    let distinct_ws_token = ws_access_token.filter(|s| !s.is_empty() && *s != access_token);
    let has_any_non_ws_entry = [access_token]
        .into_iter()
        .chain(ws_url)
        .chain(http_url)
        .any(|s| !s.is_empty())
        || distinct_ws_token.is_some();
    let harness_key = read_harness_key(context)?;
    let _gate = store_gate(context, std::time::Instant::now() + WAL_SWITCH_WAIT)?;
    let document = raw_config(context)?;
    let had_cfg_ws = document
        .pointer("/snowluma/wsAccessToken")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    if !has_any_non_ws_entry && !had_cfg_ws {
        return Ok(());
    }
    let mut conn = open_for_write(context, &document)?;
    if ROLLOUT_GROUPS.found_in(&document).is_some() {
        migration::bind_policy_store(context, &document, &conn)?;
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR.to_string())?;
    seed(&tx, &document, now_ms(), Seed::Write(&[]), harness_key.as_deref())
        .map_err(|(_, error)| error)?;
    let mut snowluma_secrets: Vec<String> = Vec::new();
    for tok in [Some(access_token), distinct_ws_token].into_iter().flatten() {
        if !tok.is_empty() && !snowluma_secrets.iter().any(|s| s == tok) {
            snowluma_secrets.push(tok.to_string());
        }
    }
    for prev in read_snowluma_secrets(&tx).map_err(InspectError::into_message)? {
        if !snowluma_secrets.contains(&prev) {
            snowluma_secrets.push(prev);
        }
    }
    for pointer in ["/snowluma/accessToken", "/snowluma/wsAccessToken"] {
        if let Some(cfg_tok) = document
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if !snowluma_secrets.iter().any(|s| s == cfg_tok) {
                snowluma_secrets.push(cfg_tok.to_string());
            }
        }
    }
    if !snowluma_secrets.is_empty() {
        let refs: Vec<&str> = snowluma_secrets.iter().map(String::as_str).collect();
        record_known_secret_hashes(&tx, &refs, SNOWLUMA_ACTOR).map_err(|(_, error)| error)?;
        for secret in &snowluma_secrets {
            let _ = scrub_leaked_endpoint_for_secret(&tx, secret, SNOWLUMA_ACTOR)
                .map_err(|(_, error)| error)?;
            let _ = scrub_routes_for_secret(&tx, secret, SNOWLUMA_ACTOR)
                .map_err(|(_, error)| error)?;
        }
    }

    let mut entries: Vec<(&'static str, Value)> = [
        (SNOWLUMA_ACCESS_TOKEN_KEY, Some(access_token)),
        (SNOWLUMA_WS_URL_KEY, ws_url),
        (SNOWLUMA_HTTP_URL_KEY, http_url),
    ]
    .into_iter()
    .filter_map(|(key, val)| val.filter(|s| !s.is_empty()).map(|s| (key, json!(s))))
    .collect();
    if let Some(ws_tok) = distinct_ws_token {
        entries.push((SNOWLUMA_WS_ACCESS_TOKEN_KEY, json!(ws_tok)));
    } else {
        let had_db_ws = stored_row(&tx, SNOWLUMA_WS_ACCESS_TOKEN_KEY)
            .map_err(|(_, error)| error)?
            .is_some_and(|(prev, _)| prev != "null");
        if had_db_ws || had_cfg_ws {
            entries.push((SNOWLUMA_WS_ACCESS_TOKEN_KEY, Value::Null));
        }
    }
    if entries.is_empty() {
        drop(tx);
        let _ = conn.close();
        return Ok(());
    }

    let at = now_ms();
    let req_id = request_id(at);
    let marker = json!(SNOWLUMA_AUDIT_SECRET_MARKER).to_string();
    for (key, value) in entries {
        let old = stored_row(&tx, key).map_err(|(_, error)| error)?;
        let text = value.to_string();
        if old.as_ref().map(|(prev, _)| prev.as_str()) == Some(text.as_str()) {
            continue;
        }
        let revision = match &old {
            Some((_, rev)) => rev + 1,
            None => {
                let count: i64 = tx
                    .query_row(
                        "SELECT count(*) FROM settings_audit WHERE scope='global' AND key=?1",
                        [key],
                        |row| row.get(0),
                    )
                    .map_err(|_| STORAGE_ERROR.to_string())?;
                count + 1
            }
        };
        tx.execute(
            "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
             updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
            params![key, text, revision, at, SNOWLUMA_ACTOR],
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
        let is_secret_key =
            key == SNOWLUMA_ACCESS_TOKEN_KEY || key == SNOWLUMA_WS_ACCESS_TOKEN_KEY;
        let (old_audit, new_audit): (Option<&str>, Option<&str>) = if is_secret_key {
            (old.as_ref().map(|_| marker.as_str()), Some(marker.as_str()))
        } else {
            (old.as_ref().map(|(prev, _)| prev.as_str()), Some(text.as_str()))
        };
        tx.execute(
            "INSERT INTO settings_audit(at_ms, actor, source, scope, key, old_value, new_value, request_id)
             VALUES(?1, ?2, ?3, 'global', ?4, ?5, ?6, ?7)",
            params![at, SNOWLUMA_ACTOR, SNOWLUMA_ACTOR, key, old_audit, new_audit, req_id],
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
    }

    tx.commit().map_err(|_| STORAGE_ERROR.to_string())?;
    let _ = conn.close();
    Ok(())
}

pub(crate) fn migrate_store_v2(conn: &Connection) -> Result<(), String> {
    migrate(conn)
}

/// Migrates a version-1 store to schema version 2 inside the caller's immediate transaction: `conversation_settings`
/// is created and `user_version` set to 2 together, so a crash or a refusal before the commit leaves version 1 as it
/// was (`PRAGMA user_version` is part of the transaction). A version-2 store is left as it is. Only a write that keeps a
/// conversation's value migrates, so a store that never held one stays at version 1, which the previous release opens.
fn migrate(conn: &Connection) -> Result<(), String> {
    if schema_version(conn)? >= 2 {
        return Ok(());
    }
    for (_, _, _, sql) in SCHEMA_V2_ADDED {
        conn.execute_batch(sql).map_err(|_| STORAGE_ERROR.to_string())?;
    }
    #[cfg(test)]
    if FAIL_MIGRATION.with(|fail| fail.replace(false)) {
        return Err(STORAGE_ERROR.to_string());
    }
    conn.execute_batch("PRAGMA user_version=2;").map_err(|_| STORAGE_ERROR.to_string())
}

/// The stored rows of the access settings (`Setting::access`), as (key, stored text), ordered by key, read in the
/// caller's transaction: a write whose rows differ after it changed access.
fn access_rows(conn: &Connection) -> Result<Vec<(String, String)>, (u16, String)> {
    let mut statement =
        conn.prepare("SELECT key, value FROM settings ORDER BY key").map_err(|_| (503, STORAGE_ERROR.to_string()))?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|_| (503, STORAGE_ERROR.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| (503, STORAGE_ERROR.to_string()))?;
    Ok(rows.into_iter().filter(|(key, _)| find(key).is_some_and(Setting::access)).collect())
}

pub(crate) fn stored_setting_row(
    conn: &Connection,
    key: &str,
) -> Result<Option<(String, i64)>, (u16, String)> {
    stored_row(conn, key)
}

pub(crate) fn stored_setting_row_checked(
    conn: &Connection,
    key: &str,
) -> Result<Option<(String, i64)>, InspectError> {
    stored_row_sqlite(conn, key).map_err(InspectError::from_sqlite)
}

fn stored_row_sqlite(
    conn: &Connection,
    key: &str,
) -> Result<Option<(String, i64)>, rusqlite::Error> {
    conn.query_row("SELECT value, revision FROM settings WHERE key=?1", [key], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()
}

/// The stored text and revision of a global setting, read in the caller's transaction.
fn stored_row(conn: &Connection, key: &str) -> Result<Option<(String, i64)>, (u16, String)> {
    stored_row_sqlite(conn, key).map_err(|_| (503, STORAGE_ERROR.to_string()))
}

const ROLLOUT_ALLOW_LISTS: [(&str, &Setting); 2] = [("group", &ALLOW_GROUPS), ("private", &ALLOW_PRIVATE)];

/// The file with the three scope rows applied using this write transaction's view of the store.
fn scope_document(conn: &Connection, document: &Value) -> Result<Value, (u16, String)> {
    let mut effective = document.clone();
    for setting in [&ALLOW_GROUPS, &ALLOW_PRIVATE, &ROLLOUT_GROUPS] {
        if let Some(value) = stored_row(conn, setting.key)?
            .and_then(|(text, _)| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| setting.storable(&value))
        {
            set_at(&mut effective, setting.pointer, value);
        }
    }
    Ok(effective)
}

fn allow_ids(setting: &Setting, document: &Value) -> HashSet<u64> {
    setting.read(document).as_array().into_iter().flatten().filter_map(Value::as_u64).collect()
}

fn unallowed_rollout_key<'a>(keys: &'a [String], kind: &str, allowed: &HashSet<u64>) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        let (entry_kind, id) = key.split_once(':')?;
        let id = id.parse::<u64>().ok()?;
        (entry_kind == kind && !allowed.contains(&id)).then_some(key.as_str())
    })
}

fn rollout_can_seed(conn: &Connection, document: &Value, found: &Value) -> Result<bool, (u16, String)> {
    let Ok(keys) = crate::watchdog::rollout_groups(found) else { return Ok(false) };
    let effective = scope_document(conn, document)?;
    Ok(ROLLOUT_ALLOW_LISTS.iter().all(|(kind, setting)| {
        unallowed_rollout_key(&keys, kind, &allow_ids(setting, &effective)).is_none()
    }))
}

/// Validate the proposal after the in-transaction seed, before publishing any change.
/// A file without a usable rollout list has no launch target. A change of rollout checks both kinds.
fn validate_voice_emotion_refs_change<'a>(
    context: &RuntimeContext,
    document: &Value,
    changes: impl IntoIterator<Item = (&'static Setting, Option<&'a Value>)>,
) -> Result<(), (u16, String)> {
    for (setting, value) in changes {
        if setting.key == VOICE_TTS_EMOTION_REFS.key {
            if let Some(val) = value {
                crate::voice_delivery::validate_emotion_refs_paths(context, document, val)?;
            }
        }
    }
    Ok(())
}

fn validate_rollout_change<'a>(
    conn: &Connection,
    document: &Value,
    changes: impl IntoIterator<Item = (&'a Setting, Option<&'a Value>)>,
) -> Result<(), (u16, String)> {
    let mut scope = changes.into_iter().filter(|(setting, _)| {
        matches!(setting.key, "allow.groups" | "allow.private" | "rollout.rustGroups")
    }).peekable();
    if scope.peek().is_none() {
        return Ok(());
    }
    let before = scope_document(conn, document)?;
    let mut after = before.clone();
    let mut rollout_written = false;
    for (setting, value) in scope {
        rollout_written |= setting.key == ROLLOUT_GROUPS.key;
        if let Some(value) = value {
            if !set_at(&mut after, setting.pointer, value.clone()) {
                return Err((400, format!("config.json cannot hold {}", setting.key)));
            }
        } else {
            remove_setting(&mut after, setting);
        }
    }
    let Ok(keys) = crate::watchdog::rollout_groups(&after["rollout"]["rustGroups"]) else { return Ok(()) };
    for (kind, setting) in ROLLOUT_ALLOW_LISTS {
        let allowed = allow_ids(setting, &after);
        if rollout_written || allowed != allow_ids(setting, &before) {
            if let Some(key) = unallowed_rollout_key(&keys, kind, &allowed) {
                return Err((409, format!(
                    "{} requires {key} to be in {}. To revoke access immediately, use conversation scope `remove` or add a deny entry.",
                    ROLLOUT_GROUPS.key, setting.key
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn record_setting_change(
    conn: &Connection,
    setting: &Setting,
    old: Option<(String, i64)>,
    new: Option<&str>,
    actor: &str,
    source: &str,
) -> Result<i64, (u16, String)> {
    record_change(conn, setting, old, new, actor, source)
}

/// Writes one change of a global setting and its audit row in the caller's transaction: `new` is the text to store,
/// `None` removes the stored value. Returns the stored revision (0 when removed). A revision continues from the stored
/// row, or, without one (never set, or removed by an undo), after the setting's audit rows, so it is never reused. A
/// seeded value is revision 1 with its one `migration` audit row (`seed`), so the rule holds for seeded settings too.
fn record_change(
    conn: &Connection,
    setting: &Setting,
    old: Option<(String, i64)>,
    new: Option<&str>,
    actor: &str,
    source: &str,
) -> Result<i64, (u16, String)> {
    record_with_request(conn, setting, old, new, actor, source, request_id(now_ms()))
}

fn record_with_request(
    conn: &Connection,
    setting: &Setting,
    old: Option<(String, i64)>,
    new: Option<&str>,
    actor: &str,
    source: &str,
    request: String,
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
                            "SELECT count(*) FROM settings_audit WHERE scope='global' AND key=?1",
                            [setting.key],
                            |row| row.get(0),
                        )
                        .map_err(failed)?;
                    changes + 1
                }
            };
            conn.execute(
                "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
                 updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
                params![setting.key, text, revision, at, actor],
            )
            .map_err(failed)?;
            revision
        }
        None => {
            conn.execute("DELETE FROM settings WHERE key=?1", [setting.key]).map_err(failed)?;
            0
        }
    };
    #[cfg(test)]
    if FAIL_BEFORE_AUDIT.with(|fail| fail.replace(false)) {
        return Err((503, STORAGE_ERROR.to_string()));
    }
    if setting.confirmed() {
        policy::mark_required(conn, setting, new.is_some(), at)?;
    }
    let mut old_value = old.map(|(old_text, _)| old_text);
    let mut new_value = new.map(str::to_string);
    if setting.secret {
        let marker = json!(SECRET_MARKER).to_string();
        (old_value, new_value) = (Some(marker.clone()), Some(marker));
    }
    conn.execute(
        "INSERT INTO settings_audit(at_ms, actor, source, scope, key, old_value, new_value, request_id)
         VALUES(?1, ?2, ?3, 'global', ?4, ?5, ?6, ?7)",
        params![at, actor, source, setting.key, old_value, new_value, request],
    )
    .map_err(failed)?;
    Ok(revision)
}

fn generic_setting(key: &str) -> Result<&'static Setting, (u16, String)> {
    if key == ADMINISTRATOR_PASSWORD.key {
        return Err((409, MANAGED_PASSWORD_ERROR.to_string()));
    }
    find(key).ok_or((400, "unknown setting".to_string()))
}

fn sync_unseeded_routes_marker(
    conn: &Connection,
    setting: &Setting,
    old: Option<&(String, i64)>,
    new: Option<&str>,
    document: &Value,
    actor: &str,
) -> Result<(), (u16, String)> {
    if setting.key != HARNESS_ROUTES.key {
        return Ok(());
    }
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    if new == Some("null") {
        conn.execute("DELETE FROM settings WHERE key=?1", [UNSEEDED_ROUTES_MARKER_KEY])
            .map_err(failed)?;
    } else if old.is_none() && HARNESS_ROUTES.found_in(document).is_some_and(|v| !v.is_null()) {
        conn.execute(
            "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, 1, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
            params![UNSEEDED_ROUTES_MARKER_KEY, "true", now_ms(), actor],
        )
        .map_err(failed)?;
    }
    Ok(())
}

fn detect_removed_decision_route(
    conn: &Connection,
    document: &Value,
    old_row: Option<&(String, i64)>,
    new_value: &Value,
) -> Result<Option<String>, (u16, String)> {
    let mut before_doc = document.clone();
    for setting in [&super::HARNESS_DECISION_ROUTE, &super::HARNESS_MODEL] {
        if let Some(val) = stored_row(conn, setting.key)?
            .and_then(|(text, _)| serde_json::from_str::<Value>(&text).ok())
        {
            set_at(&mut before_doc, setting.pointer, val);
        }
    }
    let Some(decision_id) = crate::harness::decision::configured_route_id(&before_doc) else {
        return Ok(None);
    };
    if let Some(val) = old_row.and_then(|(text, _)| serde_json::from_str::<Value>(text).ok()) {
        set_at(&mut before_doc, HARNESS_ROUTES.pointer, val);
    }
    let was_in_chain = crate::harness::routes::chain(&before_doc)
        .is_ok_and(|chain| chain.iter().any(|route| route.id == decision_id));
    if !was_in_chain {
        return Ok(None);
    }
    let mut after_doc = before_doc;
    set_at(&mut after_doc, HARNESS_ROUTES.pointer, new_value.clone());
    let now_in_chain = crate::harness::routes::chain(&after_doc)
        .is_ok_and(|chain| chain.iter().any(|route| route.id == decision_id));
    Ok((!now_in_chain).then_some(decision_id))
}

/// Sets one global setting: validated against the registry, then written with one audit row (`store`). The same value
/// again writes no value and no audit row. A refused value leaves the stored value as it was.
pub(crate) fn apply(
    context: &RuntimeContext,
    key: &str,
    value: &Value,
    actor: &str,
    source: &str,
) -> Result<Applied, (u16, String)> {
    apply_checked(context, key, value, actor, source, WriteChecks::default())
}

/// Preconditions taken from the editor's checked snapshot.
#[derive(Default)]
pub(crate) struct WriteChecks<'a> {
    pub(crate) endpoint: Option<&'a str>,
    pub(crate) revision: Option<&'a str>,
}

/// Like apply, with optional revision and model endpoint checks in the write transaction.
pub(crate) fn apply_checked(
    context: &RuntimeContext,
    key: &str,
    value: &Value,
    actor: &str,
    source: &str,
    checks: WriteChecks<'_>,
) -> Result<Applied, (u16, String)> {
    let setting = generic_setting(key)?;
    let normalized = setting.normalize(value).ok_or_else(|| (400, setting.refusal(value)))?;
    store(context, setting, Some(value), normalized, actor, source, checks)
}

pub(crate) const TIMING_CONFLICT: &str = "The schedule changed. Review its three current values before saving.";

/// Called inside the administrator's configuration gate, before publishing any changes.
/// Compare effective values, including defaults. Unrelated writes and restored values are fine.
pub(crate) fn check_expected_timing(
    context: &RuntimeContext,
    expected: Option<&Value>,
) -> Result<(), (u16, String)> {
    let Some(expected) = expected else { return Ok(()) };
    let normalized = normalize_expected_timing(expected)?;

    let document = raw_config(context).map_err(|error| (503, error))?;
    let stored = stored_values(context).map_err(|error| (503, error))?;
    check_effective_timing(&document, &stored, &normalized)
}

fn normalize_expected_timing(expected: &Value) -> Result<serde_json::Map<String, Value>, (u16, String)> {
    let keys = [&super::DIGEST_TIME, &super::BACKUP_TIME, &super::DIGEST_CHECK_MINUTE];
    let invalid = || (400, "expectedTiming must contain all three valid schedule times".to_string());
    let values = expected.as_object().filter(|values| values.len() == keys.len()).ok_or_else(invalid)?;
    let mut normalized = serde_json::Map::with_capacity(keys.len());
    for key in keys {
        let value = values.get(key.key).and_then(|raw| key.normalize(raw)).ok_or_else(invalid)?;
        normalized.insert(key.key.to_string(), value);
    }
    Ok(normalized)
}

fn check_effective_timing(
    document: &Value,
    stored: &[(&'static Setting, Value)],
    normalized: &serde_json::Map<String, Value>,
) -> Result<(), (u16, String)> {
    let keys = [&super::DIGEST_TIME, &super::BACKUP_TIME, &super::DIGEST_CHECK_MINUTE];
    let mut effective = document.clone();
    overlay_values(&mut effective, stored);
    if keys.iter().any(|key| key.read(&effective) != normalized[key.key]) {
        return Err((409, TIMING_CONFLICT.to_string()));
    }
    Ok(())
}

fn check_expected_timing_in_transaction(
    conn: &Connection,
    document: &Value,
    expected: &Value,
) -> Result<(), (u16, String)> {
    let normalized = normalize_expected_timing(expected)?;
    let stored = read_stored_values(conn).map_err(|error| (503, error))?;
    check_effective_timing(document, &stored, &normalized)
}

/// Tests the effective schedule after applying all writes in this request. Callers hold the configuration gate.
fn check_schedule_change(
    mut document: Value,
    stored: Vec<(&'static Setting, Value)>,
    changes: impl IntoIterator<Item = (&'static Setting, Option<Value>)>,
) -> Result<(), (u16, String)> {
    overlay_values(&mut document, &stored);
    for (setting, value) in changes {
        if let Some(value) = value {
            if !set_at(&mut document, setting.pointer, value) {
                return Err((409, format!("config.json cannot hold {}", setting.key)));
            }
        } else {
            remove_at(&mut document, setting.pointer);
        }
    }
    super::registry::check_schedule(&document)
}

fn endpoint_text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn read_scrubbed_endpoint_hashes(conn: &Connection) -> Result<Vec<String>, InspectError> {
    let Some((text, _)) = stored_row_sqlite(conn, SCRUBBED_ENDPOINT_HASHES_KEY)
        .map_err(InspectError::from_sqlite)?
    else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<String>>(&text)
        .map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_string()))
}

fn record_scrubbed_endpoint_hashes(
    conn: &Connection,
    new_hashes: Vec<String>,
    actor: &str,
) -> Result<(), (u16, String)> {
    if new_hashes.is_empty() {
        return Ok(());
    }
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let (mut hashes, revision) = match stored_row(conn, SCRUBBED_ENDPOINT_HASHES_KEY)? {
        Some((text, rev)) => {
            let parsed = serde_json::from_str::<Vec<String>>(&text)
                .map_err(|_| (503, STORAGE_ERROR.to_string()))?;
            (parsed, rev + 1)
        }
        None => (Vec::new(), 1),
    };
    let mut added = false;
    for hash in new_hashes {
        if !hashes.contains(&hash) {
            hashes.push(hash);
            added = true;
        }
    }
    if !added {
        return Ok(());
    }
    let payload = json!(hashes).to_string();
    conn.execute(
        "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
         updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
        params![SCRUBBED_ENDPOINT_HASHES_KEY, payload, revision, now_ms(), actor],
    )
    .map_err(failed)?;
    Ok(())
}

fn push_endpoint_hashes(hashes: &mut Vec<String>, text: &str) {
    hashes.push(endpoint_text_hash(text));
    if let Some(canonical) = HARNESS_API_BASE_URL
        .normalize(&Value::String(text.to_string()))
        .and_then(|v| v.as_str().map(str::to_string))
    {
        if canonical != text {
            hashes.push(endpoint_text_hash(&canonical));
        }
    }
}

fn remember_config_endpoint(
    conn: &Connection,
    document: &Value,
    credentials: &[String],
    actor: &str,
) -> Result<bool, (u16, String)> {
    let Some(endpoint) = HARNESS_API_BASE_URL.found_in(document) else { return Ok(false) };
    let mut fields = Vec::new();
    collect_value_strings(endpoint, &mut fields);
    let mut hashes = Vec::new();
    for field in fields {
        if endpoint_value_is_scrubbed(&field, Some(credentials), None) {
            push_endpoint_hashes(&mut hashes, &field);
        }
    }
    let leaked = !hashes.is_empty();
    record_scrubbed_endpoint_hashes(conn, hashes, actor)?;
    Ok(leaked)
}

fn extract_leaked_endpoint_texts(
    text: &str,
    mut should_scrub: impl FnMut(&str) -> bool,
) -> Vec<String> {
    let marker = json!(SECRET_MARKER).to_string();
    let parsed = serde_json::from_str::<Value>(text)
        .unwrap_or_else(|_| Value::String(text.to_string()));
    let mut strings = Vec::new();
    collect_value_strings(&parsed, &mut strings);
    let mut matched: Vec<String> = strings
        .into_iter()
        .filter(|s| s.as_ref() != SECRET_MARKER && should_scrub(s.as_ref()))
        .map(|s| s.into_owned())
        .collect();
    if text != marker && should_scrub(text) && !matched.iter().any(|m| m == text) {
        matched.push(text.to_string());
    }
    matched
}

fn scrub_endpoint_in_tx(
    conn: &Connection,
    actor: &str,
    mut should_scrub: impl FnMut(&str) -> bool,
) -> Result<bool, (u16, String)> {
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let marker = json!(SECRET_MARKER).to_string();
    let mut scrubbed = false;
    let mut hashes = Vec::new();
    if let Some((row_text, revision)) = stored_row(conn, HARNESS_API_BASE_URL.key)? {
        let leaked = extract_leaked_endpoint_texts(&row_text, &mut should_scrub);
        if !leaked.is_empty() {
            for s in &leaked {
                push_endpoint_hashes(&mut hashes, s);
            }
            conn.execute(
                "UPDATE settings SET value=?1, revision=?2, updated_ms=?3, updated_by=?4 WHERE key=?5",
                params![marker, revision + 1, now_ms(), actor, HARNESS_API_BASE_URL.key],
            )
            .map_err(failed)?;
            scrubbed = true;
        }
    }
    let mut statement = conn
        .prepare("SELECT id, old_value, new_value FROM settings_audit WHERE scope='global' AND key=?1")
        .map_err(failed)?;
    let rows = statement
        .query_map([HARNESS_API_BASE_URL.key], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?;
    drop(statement);
    let mut audit_updates = Vec::new();
    for (id, old_val, new_val) in rows {
        let mut row_changed = false;
        let mut scrub_col = |col: Option<String>| -> Option<String> {
            col.map(|text| {
                let leaked = extract_leaked_endpoint_texts(&text, &mut should_scrub);
                if !leaked.is_empty() {
                    for s in &leaked {
                        push_endpoint_hashes(&mut hashes, s);
                    }
                    row_changed = true;
                    marker.clone()
                } else {
                    text
                }
            })
        };
        let next_old = scrub_col(old_val);
        let next_new = scrub_col(new_val);
        if row_changed {
            audit_updates.push((id, next_old, next_new));
        }
    }
    if !audit_updates.is_empty() {
        scrubbed = true;
        conn.execute("DROP TRIGGER IF EXISTS settings_audit_no_update", [])
            .map_err(failed)?;
        for (id, next_old, next_new) in audit_updates {
            conn.execute(
                "UPDATE settings_audit SET old_value=?1, new_value=?2 WHERE id=?3",
                params![next_old, next_new, id],
            )
            .map_err(failed)?;
        }
        conn.execute(SETTINGS_AUDIT_NO_UPDATE_SQL, [])
            .map_err(failed)?;
    }
    record_scrubbed_endpoint_hashes(conn, hashes, actor)?;
    Ok(scrubbed)
}

fn scrub_old_endpoint_before_write(
    conn: &Connection,
    old: &mut Option<(String, i64)>,
    harness_key: Option<&str>,
    actor: &str,
) -> Result<bool, (u16, String)> {
    let Some((old_text, old_rev)) = old.as_mut() else {
        return Ok(false);
    };
    let (known_secrets, scrubbed_hashes) = collect_known_secrets_and_hashes(conn, harness_key)
        .map_err(|error| (503, error.into_message()))?;
    let matched = extract_leaked_endpoint_texts(old_text, |s| {
        endpoint_value_is_scrubbed(s, Some(&known_secrets), Some(&scrubbed_hashes))
    });
    if matched.is_empty() {
        return Ok(false);
    }
    let mut hashes = Vec::new();
    for s in &matched {
        push_endpoint_hashes(&mut hashes, s);
    }
    record_scrubbed_endpoint_hashes(conn, hashes, actor)?;
    let _ = scrub_endpoint_in_tx(conn, actor, |s| {
        endpoint_value_is_scrubbed(s, Some(&known_secrets), Some(&scrubbed_hashes))
    })?;
    *old_text = json!(SECRET_MARKER).to_string();
    *old_rev += 1;
    Ok(true)
}

fn read_known_secret_hashes(conn: &Connection) -> Result<Vec<(usize, String)>, InspectError> {
    let Some((text, _)) = stored_row_sqlite(conn, KNOWN_SECRET_HASHES_KEY)
        .map_err(InspectError::from_sqlite)?
    else {
        return Ok(Vec::new());
    };
    let mut parsed = serde_json::from_str::<Vec<(usize, String)>>(&text)
        .map_err(|_| InspectError::Fatal(STORAGE_ERROR.to_string()))?;
    parsed.sort_unstable_by_key(|(len, _)| std::cmp::Reverse(*len));
    Ok(parsed)
}

fn record_known_secret_hashes(
    conn: &Connection,
    secrets: &[&str],
    actor: &str,
) -> Result<(), (u16, String)> {
    let new_entries: Vec<(usize, String)> = secrets
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| (s.len(), endpoint_text_hash(s)))
        .collect();
    if new_entries.is_empty() {
        return Ok(());
    }
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let (mut hashes, revision) = match stored_row(conn, KNOWN_SECRET_HASHES_KEY)? {
        Some((text, rev)) => {
            let parsed = serde_json::from_str::<Vec<(usize, String)>>(&text)
                .map_err(|_| (503, STORAGE_ERROR.to_string()))?;
            (parsed, rev + 1)
        }
        None => (Vec::new(), 1),
    };
    let mut added = false;
    for entry in new_entries {
        if !hashes.contains(&entry) {
            hashes.push(entry);
            added = true;
        }
    }
    if !added {
        return Ok(());
    }
    hashes.sort_unstable_by_key(|(len, _)| std::cmp::Reverse(*len));
    let payload = json!(hashes).to_string();
    conn.execute(
        "INSERT INTO settings(key, value, revision, updated_ms, updated_by) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, revision=excluded.revision,
         updated_ms=excluded.updated_ms, updated_by=excluded.updated_by",
        params![KNOWN_SECRET_HASHES_KEY, payload, revision, now_ms(), actor],
    )
    .map_err(failed)?;
    Ok(())
}

fn scrub_route_json_text(text: &str, secret: &str) -> Option<String> {
    if !text.contains(secret) {
        return None;
    }
    if let Ok(mut val) = serde_json::from_str::<Value>(text) {
        let before = val.clone();
        crate::harness::routes::redact(&mut val, &[secret.to_string()]);
        if val != before {
            return Some(val.to_string());
        }
    }
    let redacted = crate::harness::routes::redact_credential(text, secret);
    (redacted != text).then_some(redacted)
}

fn scrub_routes_for_secret(
    conn: &Connection,
    secret: &str,
    actor: &str,
) -> Result<bool, (u16, String)> {
    if secret.is_empty() {
        return Ok(false);
    }
    let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
    let mut scrubbed = false;
    if let Some((row_text, revision)) = stored_row(conn, HARNESS_ROUTES.key)? {
        if let Some(next) = scrub_route_json_text(&row_text, secret) {
            conn.execute(
                "UPDATE settings SET value=?1, revision=?2, updated_ms=?3, updated_by=?4 WHERE key=?5",
                params![next, revision + 1, now_ms(), actor, HARNESS_ROUTES.key],
            )
            .map_err(failed)?;
            scrubbed = true;
        }
    }
    let mut statement = conn
        .prepare("SELECT id, old_value, new_value FROM settings_audit WHERE scope='global' AND key=?1")
        .map_err(failed)?;
    let rows = statement
        .query_map([HARNESS_ROUTES.key], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?;
    drop(statement);
    let mut audit_updates = Vec::new();
    for (id, old_val, new_val) in rows {
        let mut row_changed = false;
        let next_old = old_val.map(|text| match scrub_route_json_text(&text, secret) {
            Some(next) => {
                row_changed = true;
                next
            }
            None => text,
        });
        let next_new = new_val.map(|text| match scrub_route_json_text(&text, secret) {
            Some(next) => {
                row_changed = true;
                next
            }
            None => text,
        });
        if row_changed {
            audit_updates.push((id, next_old, next_new));
        }
    }
    if !audit_updates.is_empty() {
        scrubbed = true;
        conn.execute("DROP TRIGGER IF EXISTS settings_audit_no_update", [])
            .map_err(failed)?;
        for (id, next_old, next_new) in audit_updates {
            conn.execute(
                "UPDATE settings_audit SET old_value=?1, new_value=?2 WHERE id=?3",
                params![next_old, next_new, id],
            )
            .map_err(failed)?;
        }
        conn.execute(SETTINGS_AUDIT_NO_UPDATE_SQL, [])
            .map_err(failed)?;
    }
    Ok(scrubbed)
}

/// Permanently tombstones stored `harness.apiBaseUrl` and records scrubbed audit-text hashes when they contain `secret`.
fn scrub_leaked_endpoint_for_secret(
    conn: &Connection,
    secret: &str,
    actor: &str,
) -> Result<bool, (u16, String)> {
    scrub_endpoint_in_tx(conn, actor, |s| endpoint_text_matches_secret(s, secret))
}

/// Scrubs any credential-bearing or tombstoned `harness.apiBaseUrl` rows and audit entries in a staged restore
/// `settings.db` before publishing it to the live runtime.
pub(crate) fn scrub_restored_settings_db(
    path: &std::path::Path,
    known_secrets: &[String],
    scrubbed_hashes: &[String],
) -> Result<bool, String> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| STORAGE_ERROR.to_string())?;
    conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA secure_delete=ON;")
        .map_err(|_| STORAGE_ERROR.to_string())?;
    let has_settings: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='settings')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| STORAGE_ERROR.to_string())?;
    if !has_settings {
        conn.close().map_err(|(_, _)| STORAGE_ERROR.to_string())?;
        return Ok(false);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| STORAGE_ERROR.to_string())?;
    let changed = scrub_endpoint_in_tx(&tx, "restore", |s| {
        endpoint_value_is_scrubbed(s, Some(known_secrets), Some(scrubbed_hashes))
    })
    .map_err(|(_, error)| error)?;
    if changed {
        tx.commit().map_err(|_| STORAGE_ERROR.to_string())?;
    } else {
        drop(tx);
    }
    conn.execute_batch("PRAGMA journal_mode=DELETE; VACUUM;")
        .map_err(|_| STORAGE_ERROR.to_string())?;
    conn.close().map_err(|(_, _)| STORAGE_ERROR.to_string())?;
    for name in SIDECARS {
        if path
            .with_file_name(name)
            .try_exists()
            .map_err(|_| STORAGE_ERROR.to_string())?
        {
            return Err(STORAGE_ERROR.to_string());
        }
    }
    Ok(true)
}

type StoreOutcome = Result<Applied, (u16, String)>;

fn fail_preserving_scrub(
    err: (u16, String),
    scrubbed_before: bool,
) -> Result<(StoreOutcome, bool), (u16, String)> {
    if scrubbed_before {
        Ok((Err(err), true))
    } else {
        Err(err)
    }
}

/// Writes one valid stored value and its audit row.
fn store(
    context: &RuntimeContext,
    setting: &'static Setting,
    raw_value: Option<&Value>,
    value: Value,
    actor: &str,
    source: &str,
    checks: WriteChecks<'_>,
) -> Result<Applied, (u16, String)> {
    let expected_endpoint = checks.endpoint;
    if super::registry::checks_schedule(setting.key) {
        let unavailable = |error| (503, error);
        check_schedule_change(
            raw_config(context).map_err(unavailable)?,
            stored_values(context).map_err(unavailable)?,
            [(setting, Some(value.clone()))],
        )?;
    }
    let expected = checks.revision.map(|version| (setting.key, version));
    let applied = write_store(context, false, &[setting.key], false, None, expected, |conn, document, harness_key| {
        let old = stored_row(conn, setting.key)?;
        let raw_secrets: Vec<String> = if setting.secret {
            match &value {
                Value::String(s) if !s.is_empty() => vec![s.clone()],
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let previous_secrets: Vec<String> = if setting.secret {
            old.as_ref()
                .and_then(|(old_text, _)| serde_json::from_str::<Value>(old_text).ok())
                .map(|parsed| match parsed {
                    Value::Array(items) => match items.get(1) {
                        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                        Some(Value::Array(pool)) => pool
                            .iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect(),
                        _ => Vec::new(),
                    },
                    Value::String(s) if !s.is_empty() => vec![s],
                    _ => Vec::new(),
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut secrets_to_scrub: Vec<String> = Vec::new();
        for candidate in raw_secrets.iter().chain(previous_secrets.iter()) {
            if !secrets_to_scrub.iter().any(|s| s == candidate) {
                secrets_to_scrub.push(candidate.clone());
            }
        }
        let mut scrubbed_before = false;
        let secret_refs: Vec<&str> = secrets_to_scrub.iter().map(String::as_str).collect();
        record_known_secret_hashes(conn, &secret_refs, actor)?;
        for secret in &secrets_to_scrub {
            if scrub_leaked_endpoint_for_secret(conn, secret, actor)? {
                scrubbed_before = true;
            }
            if scrub_routes_for_secret(conn, secret, actor)? {
                scrubbed_before = true;
            }
        }
        scrubbed_before |= remember_config_endpoint(conn, document, &secrets_to_scrub, actor)?;
        let is_model_secret = setting.key == HARNESS_API_KEY.key;
        let snapshot = if expected_endpoint.is_some() || (setting.secret && !value.is_null() && is_model_secret) {
            match resolve_model_endpoint_in_conn_with_pending(
                Some(conn),
                Some(document),
                context.dependency_url("model"),
                harness_key.map(str::to_owned),
                raw_secrets.first().map(String::as_str),
            ) {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    return fail_preserving_scrub((503, error.into_message()), scrubbed_before);
                }
            }
        } else {
            None
        };
        if let Some(expected) = expected_endpoint {
            let expected = crate::runtime::canonical_model_endpoint(expected);
            let actual = snapshot.as_ref().and_then(|s| s.effective_endpoint.as_deref());
            if actual != Some(expected.as_str()) {
                return fail_preserving_scrub(
                    (
                        409,
                        "model endpoint changed before credential save; refresh and re-enter the key".to_string(),
                    ),
                    scrubbed_before,
                );
            }
        }
        // The configuration gate keeps the endpoint stable until the store commits.
        let text = if setting.secret && !value.is_null() {
            let Some(endpoint) = (if setting.key == WEB_SEARCH_API_KEY.key
                || setting.key == WEB_SEARCH_API_KEYS_DEEPSEEK.key
            {
                crate::aux_search::settings_endpoint(document)
            } else if setting.key == WEB_SEARCH_API_KEYS_TAVILY.key {
                crate::aux_search::tavily_settings_endpoint(document)
            } else {
                snapshot.and_then(|s| s.effective_endpoint)
            }) else {
                return fail_preserving_scrub(
                    (400, "the credential endpoint is unavailable".to_string()),
                    scrubbed_before,
                );
            };
            for secret in &raw_secrets {
                if endpoint_text_matches_secret(&endpoint, secret) {
                    return fail_preserving_scrub(
                        (400, "credential endpoint contains the secret".to_string()),
                        scrubbed_before,
                    );
                }
            }
            json!([endpoint, value]).to_string()
        } else {
            value.to_string()
        };
        if let Err(err) = reject_credential_text(conn, setting, raw_value, &value, harness_key) {
            return fail_preserving_scrub(err, scrubbed_before);
        }
        let value = if setting.secret { json!(!value.is_null()) } else { value };
        if let Some((old_text, revision)) = &old {
            if *old_text == text {
                let mut scrubbed_after = false;
                for secret in &raw_secrets {
                    if scrub_leaked_endpoint_for_secret(conn, secret, actor)? {
                        scrubbed_after = true;
                    }
                }
                return Ok((
                    Ok(Applied {
                        value,
                        revision: *revision,
                        changed: false,
                        removed_decision_route: None,
                    }),
                    scrubbed_before || scrubbed_after,
                ));
            }
        }
        validate_rollout_change(conn, document, [(setting, Some(&value))])?;
        validate_voice_emotion_refs_change(context, document, [(setting, Some(&value))])?;
        let removed_decision_route = if setting.key == HARNESS_ROUTES.key {
            detect_removed_decision_route(conn, document, old.as_ref(), &value)?
        } else {
            None
        };
        let mut old = old;
        if setting.key == HARNESS_API_BASE_URL.key
            && scrub_old_endpoint_before_write(conn, &mut old, harness_key, actor)?
        {
            scrubbed_before = true;
        }
        sync_unseeded_routes_marker(conn, setting, old.as_ref(), Some(&text), document, actor)?;
        let revision = record_change(conn, setting, old, Some(&text), actor, source)?;
        let mut scrubbed_after = false;
        for secret in &raw_secrets {
            if scrub_leaked_endpoint_for_secret(conn, secret, actor)? {
                scrubbed_after = true;
            }
        }
        validate_timing(conn, document, &[setting.key], None)?;
        Ok((
            Ok(Applied {
                value,
                revision,
                changed: true,
                removed_decision_route,
            }),
            scrubbed_before || scrubbed_after,
        ))
    })?.finish()??;
    if applied.changed {
        if setting.key == WEB_SEARCH_API_KEY.key || setting.key == WEB_SEARCH_API_KEYS_DEEPSEEK.key
        {
            crate::aux_search::clear_provider_cooldowns(context, "deepseek");
        } else if setting.key == WEB_SEARCH_API_KEYS_TAVILY.key {
            crate::aux_search::clear_provider_cooldowns(context, "tavily");
        }
    }
    Ok(applied)
}

/// Returns a global setting to its registry default: the default is stored, so it wins over `config.json`, with one
/// audit row (source `reset`). A model id without a default stores JSON null.
pub(crate) fn reset(context: &RuntimeContext, key: &str, actor: &str) -> Result<Applied, (u16, String)> {
    reset_checked(context, key, actor, None)
}

pub(crate) fn reset_checked(
    context: &RuntimeContext,
    key: &str,
    actor: &str,
    revision: Option<&str>,
) -> Result<Applied, (u16, String)> {
    let setting = generic_setting(key)?;
    let checks = WriteChecks {
        endpoint: None,
        revision,
    };
    store(
        context,
        setting,
        None,
        setting.default_value(),
        actor,
        "reset",
        checks,
    )
}

const UNKNOWN_ENTRY_ERROR: &str = "unknown history entry";
const CHANGED_SINCE_ERROR: &str = "the setting changed after this entry; undo the later change first";
const NOT_UNDOABLE_ERROR: &str = "this entry cannot be undone";
const OLD_VALUE_REFUSED_ERROR: &str = "the old value of this entry is no longer accepted";

/// What `undo` restored.
pub(crate) struct Undone {
    pub key: &'static str,
    /// The conversation whose value it restored (#218); `None` for a global setting.
    pub conversation: Option<String>,
    /// The stored value now; `None` when the undo removed it.
    pub stored: Option<Value>,
}

/// Undoes one history entry (`settings_audit.id`): restores its old value (none removes the stored value) with one
/// audit row (source `undo`), so undoing that row redoes the change. In the same transaction it refuses with 409 and
/// writes nothing unless the entry names a global setting the registry still has and is not a seeded copy of
/// `config.json` (source `migration`: undoing it would only drop the store's copy of the file's own value), no later
/// audit row names that setting, the stored value is still the entry's new value and the registry still accepts the
/// entry's old value. An undo that removes the stored value also removes the setting's member from `config.json`
/// before the commit (`remove_from_config`); rollout refuses that undo with 409 to keep an explicit launch list,
/// and `harness.routes` refuses it with 409 when that first set overwrote an unseeded non-null file value.
/// When the file write fails the undo is 503 and writes nothing. An entry that
/// does not exist, and any entry while there is no store yet, is 404 (and creates no store). `permit` is asked, inside the
/// transaction, about the setting the entry names; its error refuses the undo with nothing written (#154: the console's
/// plain path, which looked at the entry before it existed or before it was known, refuses a security setting here).
/// An entry whose scope is not `global` is a conversation's (#218, `conversation::undo_entry`, the same rules for that
/// conversation; `permit` is not asked, no conversation setting being a security setting). An undo never migrates.
/// `expected_timing` is the console's optional schedule guard, checked from the transaction's own store snapshot.
pub(crate) fn undo_with_timing(
    context: &RuntimeContext,
    entry: i64,
    actor: &str,
    expected_timing: Option<&Value>,
    permit: &dyn Fn(&Setting) -> Result<(), (u16, String)>,
) -> Result<Undone, (u16, String)> {
    // An undone setting has audit rows, which the seed skips, so an undo names no key to seed.
    // Lock order: `locks/authority.lock` before `locks/settings-store.lock` (`store_gate`), matching
    // `restore.rs`, because `remove_from_config` writes `config.json` inside the transaction.
    let authority = context.authority_gate().map_err(|error| (503, error))?;
    write_store(context, true, &[], false, Some(&authority), None, |conn, document, harness_key| {
        let failed = |_: rusqlite::Error| (503, STORAGE_ERROR.to_string());
        let row: Option<(String, String, String, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT scope, key, source, old_value, new_value FROM settings_audit WHERE id=?1",
                [entry],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()
            .map_err(failed)?;
        let (scope, key, source, old_text, new_text) = row.ok_or((404, UNKNOWN_ENTRY_ERROR.to_string()))?;
        if scope != "global" {
            if expected_timing.is_some() {
                return Err((400, "expectedTiming requires a schedule time".to_string()));
            }
            return conversation::undo_entry(conn, context, document, entry, (scope, key, source, old_text, new_text), actor)
                .map(|undone| (undone, false));
        }
        let candidate = find(&key);
        if expected_timing.is_some() && !candidate.is_some_and(|setting| super::checks_schedule(setting.key)) {
            return Err((400, "expectedTiming requires a schedule time".to_string()));
        }
        let raw_old = old_text
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        if key == HARNESS_API_BASE_URL.key {
            if let Some(setting) = candidate {
                permit(setting)?;
            }
            let scrubbed_hashes =
                read_scrubbed_endpoint_hashes(conn).map_err(|e| (503, e.into_message()))?;
            let secrets = secrets_in(conn).map_err(|error| (503, error))?;
            let known_secrets = collect_known_secrets(&secrets, harness_key);
            let is_scrubbed = [old_text.as_deref(), new_text.as_deref()]
                .into_iter()
                .flatten()
                .any(|raw_text| {
                    let parsed = serde_json::from_str::<Value>(raw_text)
                        .unwrap_or_else(|_| Value::String(raw_text.to_string()));
                    value_has_leaked_endpoint(&parsed, Some(&known_secrets), Some(&scrubbed_hashes))
                        || endpoint_value_is_scrubbed(
                            raw_text,
                            Some(&known_secrets),
                            Some(&scrubbed_hashes),
                        )
                });
            if is_scrubbed {
                return Err((400, "setting text contains a credential".to_string()));
            }
        }
        let setting = candidate
            .filter(|setting| !setting.secret && scope == "global" && source != "migration")
            .ok_or((409, NOT_UNDOABLE_ERROR.to_string()))?;
        if let Some(expected) = expected_timing {
            check_expected_timing_in_transaction(conn, document, expected)?;
        }
        permit(setting)?;
        let later: i64 = conn
            .query_row(
                "SELECT count(*) FROM settings_audit WHERE scope='global' AND key=?1 AND id>?2",
                params![setting.key, entry],
                |row| row.get(0),
            )
            .map_err(failed)?;
        let current = stored_row(conn, setting.key)?;
        if later > 0 || current.as_ref().map(|(text, _)| text.as_str()) != new_text.as_deref() {
            return Err((409, CHANGED_SINCE_ERROR.to_string()));
        }
        let restored = old_text
            .map(|text| {
                serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| setting.storable(&value))
                    .ok_or((409, OLD_VALUE_REFUSED_ERROR.to_string()))
            })
            .transpose()?;
        if setting.key == ROLLOUT_GROUPS.key && restored.is_none() {
            return Err((
                409,
                "This entry has no previous rollout list to restore. Set or reset rollout.rustGroups explicitly.".to_string(),
            ));
        }
        if setting.key == HARNESS_ROUTES.key
            && restored.is_none()
            && stored_row(conn, UNSEEDED_ROUTES_MARKER_KEY)?.is_some()
        {
            return Err((
                409,
                "This entry overwrote an unseeded harness.routes value in config.json. Set or reset harness.routes explicitly.".to_string(),
            ));
        }
        if let Some(restored) = &restored {
            reject_credential_text(
                conn,
                setting,
                raw_old.as_ref(),
                restored,
                harness_key,
            )?;
        }
        if super::registry::checks_schedule(setting.key) {
            let unavailable = |error| (503, error);
            check_schedule_change(
                document.clone(),
                read_stored_values(conn).map_err(unavailable)?,
                [(setting, restored.clone())],
            )?;
        }
        let restored_text = restored.as_ref().map(Value::to_string);
        validate_rollout_change(conn, document, [(setting, restored.as_ref())])?;
        validate_voice_emotion_refs_change(context, document, [(setting, restored.as_ref())])?;
        record_change(conn, setting, current, restored_text.as_deref(), actor, "undo")?;
        validate_timing(conn, document, &[setting.key], restored.is_none().then_some(setting))?;
        if restored.is_none() {
            remove_from_config(context, conn, document, [setting], harness_key, &authority)?;
        }
        Ok((Undone { key: setting.key, conversation: None, stored: restored }, false))
    })?.finish()
}

#[cfg(test)]
pub(crate) fn undo(
    context: &RuntimeContext,
    entry: i64,
    actor: &str,
    permit: &dyn Fn(&Setting) -> Result<(), (u16, String)>,
) -> Result<Undone, (u16, String)> {
    undo_with_timing(context, entry, actor, None, permit)
}

/// Maximum number of settings audit entries returned at once.
pub(crate) const HISTORY_PAGE: usize = 100;

#[derive(Default)]
pub(crate) struct RuleHistory {
    pub(crate) latest: std::collections::HashMap<String, Value>,
    pub(crate) recent: Vec<Value>,
}

/// Read the switches and their retained audit in one SQLite snapshot. Corrupt history
/// is independent of the live setting values.
pub(crate) fn rule_snapshot(context: &RuntimeContext) -> Result<(Value, Option<RuleHistory>), String> {
    let mut raw = raw_config(context)?;
    let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
    let (stored, snowluma, history) = read_store_snapshot_until(context, deadline, |conn| {
        migration::require_live_store(context, &raw, conn).map_err(InspectError::Fatal)?;
        let Some(conn) = conn else {
            return Ok((Vec::new(), Vec::new(), Some(RuleHistory::default())));
        };
        let stored = read_stored_values_checked(conn)?;
        let snowluma = read_snowluma_overrides_checked(conn)?;
        let history = match read_rule_history(conn, None) {
            Ok(history) => Some(history),
            Err(error) => {
                eprintln!("[rules] 规则历史暂不可用：{}", error.into_message());
                None
            }
        };
        Ok((stored, snowluma, history))
    })?;
    overlay_policy_checked(&mut raw, &stored)?;
    apply_snowluma_overrides(&mut raw, &snowluma);
    Ok((context.normalized_config(&raw)?, history))
}

/// After releasing the writer gate, include only the audit row for this commit.
pub(crate) fn rule_receipt(context: &RuntimeContext, key: &str, revision: i64) -> Result<Value, String> {
    let deadline = std::time::Instant::now() + WAL_SWITCH_WAIT;
    read_store_now(context, deadline, |conn| {
        let conn = conn.ok_or_else(|| InspectError::Fatal(STORAGE_ERROR.into()))?;
        read_snapshot_tx(conn, |tx| {
            let current: i64 = tx.query_row("SELECT revision FROM settings WHERE key=?1", [key], |r| r.get(0))
                .map_err(InspectError::from_sqlite)?;
            if current != revision {
                return Err(InspectError::Fatal("rule changed after commit".into()));
            }
            read_rule_history(tx, Some(key))?.latest.remove(key)
                .ok_or_else(|| InspectError::Fatal("missing rule receipt".into()))
        })
    })
}

fn read_rule_history(tx: &Connection, only: Option<&str>) -> Result<RuleHistory, InspectError> {
    #[cfg(test)]
    crate::console_rules::BEFORE_RULE_HISTORY.with(|slot| {
        if let Some(run) = slot.take() {
            run();
        }
    });
    const LIMIT: usize = 20;
    fn recorded(text: Option<String>) -> Result<(Value, bool), InspectError> {
        let Some(text) = text else { return Ok((Value::Null, false)) };
        let value: Option<bool> = serde_json::from_str(&text)
            .map_err(|_| InspectError::Fatal("invalid rule history value".into()))?;
        Ok((json!(value), value.is_none()))
    }

    let keys: Vec<_> = crate::rules::CATALOG.iter().map(|rule| rule.setting.key)
        .filter(|key| only.is_none_or(|wanted| *key == wanted)).collect();
    let marks = std::iter::repeat_n("?", keys.len()).collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT key, id, at_ms, actor, source, old_value, new_value
         FROM settings_audit WHERE scope = 'global' AND key IN ({marks}) ORDER BY id DESC"
    );
    let mut history = RuleHistory::default();
    let mut stmt = tx.prepare(&sql).map_err(InspectError::from_sqlite)?;
    let params = rusqlite::params_from_iter(keys.iter());
    let mut rows = stmt.query(params).map_err(InspectError::from_sqlite)?;
    while let Some(row) = rows.next().map_err(InspectError::from_sqlite)? {
        let key: String = row.get(0).map_err(InspectError::from_sqlite)?;
        if history.recent.len() == LIMIT && history.latest.contains_key(&key) {
            continue;
        }
        let (old, old_none) = recorded(row.get(5).map_err(InspectError::from_sqlite)?)?;
        let (new, new_none) = recorded(row.get(6).map_err(InspectError::from_sqlite)?)?;
        let entry = json!({
            "entry": row.get::<_, i64>(1).map_err(InspectError::from_sqlite)?,
            "atMs": row.get::<_, i64>(2).map_err(InspectError::from_sqlite)?,
            "actor": row.get::<_, String>(3).map_err(InspectError::from_sqlite)?,
            "source": row.get::<_, String>(4).map_err(InspectError::from_sqlite)?,
            "scope": "global", "setting": key,
            "old": old, "oldStoredNone": old_none, "new": new, "newStoredNone": new_none,
        });
        if history.recent.len() < LIMIT {
            history.recent.push(entry.clone());
        }
        history.latest.entry(key).or_insert(entry);
        if history.latest.len() == keys.len() && history.recent.len() == LIMIT {
            break;
        }
    }
    Ok(history)
}

/// The change history (`settings_audit`), newest first: at most `HISTORY_PAGE` entries with an id below `before` (from
/// the newest when `None`), only `setting`'s when given (a key of either scope; an unknown setting is 400), and only
/// `conversation`'s when given (#218: a canonical conversation key, the audit `scope` of its values; anything else is
/// 400). Each entry has its id (`entry`, what undo takes), `atMs`, `actor`, `source`, `scope` (`global`, or the
/// conversation), `setting`, `old` and `new` (`null`: no stored value or stored JSON `null`; text that is not JSON is
/// shown as a string), and `oldStoredNone` / `newStoredNone` (`true` when the recorded value is an explicit stored JSON
/// `null`, `false` when absent or non-null). `next` is the `before` of the next page, `null` on the last. Read through
/// the inspection's read-only connection: no store yet is an empty history, a store this release cannot read is 503.
pub(crate) fn history(
    context: &RuntimeContext,
    setting: Option<&str>,
    conversation: Option<&str>,
    before: Option<i64>,
) -> Result<Value, (u16, String)> {
    let key = setting
        .map(|key| {
            find(key)
                .map(|found| found.key)
                .or_else(|| find_conversation(key).map(|found| found.key))
                .ok_or((400, "unknown setting".to_string()))
        })
        .transpose()?;
    let scope = conversation
        .map(|conversation| {
            conversation::is_canonical(conversation).then_some(conversation).ok_or((400, CONVERSATION_ERROR.to_string()))
        })
        .transpose()?;
    let harness_disk_key = harness_credential(context);
    let entries = read_store(context, |conn| {
        let Some(conn) = conn else { return Ok(Vec::new()) };
        read_snapshot_tx(conn, |tx| {
            let (known_secrets, scrubbed_hashes) =
                collect_known_secrets_and_hashes(tx, harness_disk_key.as_deref())?;
            let known_secret_hashes = read_known_secret_hashes(tx)?;
            let shown = |entry_key: &str, text: Option<String>| -> (Value, bool) {
                text.map_or((Value::Null, false), |raw_text| {
                    let parsed = serde_json::from_str::<Value>(&raw_text)
                        .unwrap_or_else(|_| Value::String(raw_text.clone()));
                    if entry_key == HARNESS_API_BASE_URL.key
                        && (value_has_leaked_endpoint(
                            &parsed,
                            Some(&known_secrets),
                            Some(&scrubbed_hashes),
                        ) || endpoint_value_is_scrubbed(
                            &raw_text,
                            Some(&known_secrets),
                            Some(&scrubbed_hashes),
                        ))
                    {
                        (json!(SECRET_MARKER), false)
                    } else {
                        let stored_none = parsed.is_null();
                        (parsed, stored_none)
                    }
                })
            };
            let mut statement = tx
                .prepare(
                    "SELECT id, at_ms, actor, source, scope, key, old_value, new_value
                     FROM settings_audit
                     WHERE id < ?1 AND (?2 IS NULL OR key = ?2) AND (?4 IS NULL OR scope = ?4)
                     ORDER BY id DESC LIMIT ?3",
                )
                .map_err(InspectError::from_sqlite)?;
            let entries = statement
                .query_map(
                    params![before.unwrap_or(i64::MAX), key, HISTORY_PAGE as i64, scope],
                    |row| {
                        let id: i64 = row.get(0)?;
                        let at: i64 = row.get(1)?;
                        let actor: String = row.get(2)?;
                        let source: String = row.get(3)?;
                        let scope: String = row.get(4)?;
                        let key: String = row.get(5)?;
                        let old: Option<String> = row.get(6)?;
                        let new: Option<String> = row.get(7)?;
                        let (old, old_stored_none, new, new_stored_none) =
                            if find(&key).is_some_and(|setting| setting.secret)
                                || crate::config_tx::setting_is_secret(&key)
                            {
                                (json!(SECRET_MARKER), false, json!(SECRET_MARKER), false)
                            } else {
                                let ((mut old, old_stored_none), (mut new, new_stored_none)) =
                                    (shown(&key, old), shown(&key, new));
                                if key == HARNESS_ROUTES.key {
                                    redact_route_array_with_hashes(
                                        &mut old,
                                        Some(&known_secrets),
                                        &known_secret_hashes,
                                    );
                                    redact_route_array_with_hashes(
                                        &mut new,
                                        Some(&known_secrets),
                                        &known_secret_hashes,
                                    );
                                }
                                (old, old_stored_none, new, new_stored_none)
                            };
                        Ok(json!({
                            "entry": id, "atMs": at, "actor": actor, "source": source, "scope": scope,
                            "setting": key, "old": old, "oldStoredNone": old_stored_none,
                            "new": new, "newStoredNone": new_stored_none,
                        }))
                    },
                )
                .map_err(InspectError::from_sqlite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(InspectError::from_sqlite)?;
            Ok(entries)
        })
    })
    .map_err(|error| (503, error))?;
    let next = if entries.len() == HISTORY_PAGE { entries.last().map(|entry| entry["entry"].clone()) } else { None };
    Ok(json!({"ok": true, "entries": entries, "next": next}))
}

/// Retain both spellings of every registry setting during a file undo. A missing member
/// stays missing, including its newly empty parent chain. Never replace the store marker
/// with the marker from a historical bootstrap document.
pub(crate) fn keep_registry_values(current: &Value, restored: &mut Value) -> Result<Vec<&'static str>, &'static str> {
    let mut kept = Vec::new();
    for setting in registry().filter(|setting| !setting.secret) {
        for pointer in setting_pointers(setting) {
            if current.pointer(pointer) == restored.pointer(pointer) {
                continue;
            }
            if !keep_pointer(current, restored, pointer) {
                return Err(setting.key);
            }
            if kept.last() != Some(&setting.key) {
                kept.push(setting.key);
            }
        }
    }
    for pointer in super::RETIRED_HARNESS_POINTERS {
        if !keep_pointer(current, restored, pointer) {
            return Err(pointer);
        }
    }
    if !keep_pointer(current, restored, "/settingsStoreRequired") {
        return Err(STORE_REQUIRED);
    }
    Ok(kept)
}

pub(crate) fn keep_pointer(current: &Value, restored: &mut Value, pointer: &str) -> bool {
    match current.pointer(pointer) {
        Some(value) => set_at(restored, pointer, value.clone()),
        None => {
            remove_member(restored, pointer);
            true
        }
    }
}

/// The registry settings a console configuration page's save changes (#177): each setting whose member `carried`, the
/// document of the members the request sends, holds (not `null`) and whose value differs from the value in effect
/// (`base`, the stored `config.json` the page read under the configuration gate, with the stored values applied), paired
/// with the value the store keeps. A value the registry refuses is 400 with its refusal, before anything is written,
/// unless `base` holds that same value already (an old or hand-edited file's value passes through unchanged). A member
/// the request omits or sends as `null` is no change: a console page never removes a registry setting (the settings
/// page's reset and undo do), and a member it does not send keeps the file's value. The page
/// stores the changes (`apply_changes`), then keeps the file's registry members (`keep_registry_values`) and writes it.
pub(crate) fn console_changes(
    context: &RuntimeContext,
    base: &Value,
    carried: &Value,
) -> Result<Vec<(&'static Setting, Value)>, (u16, String)> {
    let mut now = base.clone();
    overlay_checked(context, &mut now).map_err(|error| (503, error))?;
    complete_timing(&mut now);
    let mut changes = Vec::new();
    for setting in registry().filter(|setting| !setting.secret) {
        // The member the setting reads (`Setting::found_in`), so an id list sent under its alias spelling counts.
        let Some(posted) = setting.found_in(carried).filter(|value| !value.is_null()) else { continue };
        if setting.key == HARNESS_API_BASE_URL.key {
            let harness_key = harness_credential(context);
            let (known, scrubbed_hashes) = read_store(context, |conn| match conn {
                None => Ok((
                    collect_known_secrets(&[], harness_key.as_deref()),
                    Vec::new(),
                )),
                Some(conn) => read_snapshot_tx(conn, |tx| {
                    collect_known_secrets_and_hashes(tx, harness_key.as_deref())
                }),
            })
            .map_err(|error| (503, error))?;
            if value_has_leaked_endpoint(posted, Some(&known), Some(&scrubbed_hashes)) {
                return Err((400, "setting text contains a credential".to_string()));
            }
        }
        let Some(value) = setting.normalize(posted) else {
            if setting.found_in(base) == Some(posted) {
                continue;
            }
            return Err((400, setting.refusal(posted)));
        };
        let unchanged = if setting.key == ROLLOUT_GROUPS.key {
            setting.found_in(&now) == Some(&value)
        } else {
            value == setting.read(&now)
        };
        if !unchanged {
            changes.push((setting, value));
        }
    }
    Ok(changes)
}

/// Stores a console page's registry changes in a single transaction.
pub(crate) fn apply_changes(
    context: &RuntimeContext,
    changes: Vec<(&'static Setting, Value)>,
    actor: &str,
    source: &str,
) -> Result<(), (u16, String)> {
    store_batch(context, &changes, actor, source).map(drop)
}

/// Validates and applies multiple schedule timing settings (`memory.digest.time`, `backup.time`,
/// `memory.digest.checkMinute`) in one store transaction so a 3-way collision can be repaired atomically.
pub(crate) fn apply_schedule(
    context: &RuntimeContext,
    updates: &[(&str, &Value)],
    actor: &str,
    source: &str,
) -> Result<Vec<(&'static str, Applied)>, (u16, String)> {
    if updates.is_empty() {
        return Err((400, "at least one schedule setting is required".to_string()));
    }
    let mut seen = HashSet::new();
    let mut changes = Vec::with_capacity(updates.len());
    for (key, raw_value) in updates {
        let setting = generic_setting(key)?;
        if !super::registry::checks_schedule(setting.key) {
            return Err((400, format!("{} is not a schedule timing setting", setting.key)));
        }
        if !seen.insert(setting.key) {
            return Err((400, format!("duplicate setting {}", setting.key)));
        }
        let value = setting
            .normalize(raw_value)
            .ok_or_else(|| (400, setting.refusal(raw_value)))?;
        changes.push((setting, value));
    }
    let applied = store_batch(context, &changes, actor, source)?;
    let results = applied
        .into_iter()
        .map(|(setting, item)| (setting.key, item))
        .collect();
    Ok(results)
}

fn store_batch(
    context: &RuntimeContext,
    changes: &[(&'static Setting, Value)],
    actor: &str,
    source: &str,
) -> Result<Vec<(&'static Setting, Applied)>, (u16, String)> {
    if changes.iter().any(|(setting, _)| setting.key == ADMINISTRATOR_PASSWORD.key) {
        return Err((409, MANAGED_PASSWORD_ERROR.to_string()));
    }
    if changes.iter().any(|(setting, _)| setting.secret) {
        return Err((400, "credentials require the settings route".to_string()));
    }
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    if changes.iter().any(|(setting, _)| super::registry::checks_schedule(setting.key)) {
        let unavailable = |error| (503, error);
        check_schedule_change(
            raw_config(context).map_err(unavailable)?,
            stored_values(context).map_err(unavailable)?,
            changes.iter().map(|(setting, value)| (*setting, Some(value.clone()))),
        )?;
    }
    let written: Vec<&'static str> = changes.iter().map(|(setting, _)| setting.key).collect();
    write_store(context, false, &written, false, None, None, |conn, document, harness_key| {
        validate_rollout_change(conn, document, changes.iter().map(|(setting, value)| (*setting, Some(value))))?;
        validate_voice_emotion_refs_change(context, document, changes.iter().map(|(setting, value)| (*setting, Some(value))))?;
        let mut scrubbed = false;
        let mut applied = Vec::with_capacity(changes.len());
        for (setting, value) in changes {
            reject_credential_text(conn, setting, Some(value), value, harness_key)?;
            let text = value.to_string();
            let mut old = stored_row(conn, setting.key)?;
            if let Some((old_text, revision)) = old.as_ref() {
                if *old_text == text {
                    applied.push((
                        *setting,
                        Applied {
                            value: value.clone(),
                            revision: *revision,
                            changed: false,
                            removed_decision_route: None,
                        },
                    ));
                    continue;
                }
            }
            if setting.key == HARNESS_API_BASE_URL.key
                && scrub_old_endpoint_before_write(conn, &mut old, harness_key, actor)?
            {
                scrubbed = true;
            }
            sync_unseeded_routes_marker(conn, setting, old.as_ref(), Some(&text), document, actor)?;
            let revision = record_change(conn, setting, old, Some(&text), actor, source)?;
            applied.push((
                *setting,
                Applied {
                    value: value.clone(),
                    revision,
                    changed: true,
                    removed_decision_route: None,
                },
            ));
        }
        validate_timing(conn, document, &written, None)?;
        Ok((applied, scrubbed))
    })?.finish()
}

/// The refusal of a console write that would change a registry setting's member in `config.json` itself
/// (`keep_file_members`).
pub(crate) fn direct_change_error(key: &str) -> String {
    format!("{key} changes only through the settings store")
}

/// Bootstrap edits cannot introduce a setting, including an alias or explicit null.
/// Retain omitted legacy members until the startup migration takes ownership of them.
pub(crate) fn keep_file_members(current: &Value, next: &mut Value) -> Result<bool, &'static str> {
    let mut changed = false;
    let members = registry().filter(|setting| !setting.secret)
        .flat_map(|setting| setting_pointers(setting).map(move |pointer| (setting.key, pointer)))
        .chain([(STORE_REQUIRED, "/settingsStoreRequired")]);
    for (key, pointer) in members {
        let written = next.pointer(pointer);
        if current.pointer(pointer) == written {
            continue;
        }
        if written.is_some() || !keep_pointer(current, next, pointer) {
            return Err(key);
        }
        changed = true;
    }
    Ok(changed)
}

fn setting_pointers(setting: &Setting) -> impl Iterator<Item = &'static str> {
    std::iter::once(setting.pointer).chain(setting.kind.alias())
}

fn remove_setting(document: &mut Value, setting: &Setting) -> bool {
    let mut changed = false;
    for pointer in setting_pointers(setting) {
        changed |= remove_member(document, pointer);
    }
    changed
}

/// Prune only parents made empty by the removal. Unrelated empty or null objects are bootstrap data.
fn remove_member(document: &mut Value, pointer: &str) -> bool {
    if document.pointer(pointer).is_none() {
        return false;
    }
    let mut below = pointer;
    while let Some((above, _)) = below.rsplit_once('/') {
        remove_at(document, below);
        if above.is_empty() || !document.pointer(above).and_then(Value::as_object).is_some_and(|o| o.is_empty()) {
            break;
        }
        below = above;
    }
    true
}

/// Removes the member a pointer of plain member names ends at, if its parent is an object.
fn remove_at(document: &mut Value, pointer: &str) {
    let Some((parent, last)) = pointer.rsplit_once('/') else { return };
    if let Some(object) = document.pointer_mut(parent).and_then(Value::as_object_mut) {
        object.remove(last);
    }
}

/// Audit snapshots and digests must also protect fields masked by earlier releases.
pub(crate) fn ordinary_registry_pointers() -> Vec<&'static str> {
    let mut pointers: Vec<&'static str> = registry()
        .filter(|setting| !setting.confirmed() && !setting.secret)
        .map(|setting| setting.pointer)
        .chain(super::RETIRED_HARNESS_POINTERS)
        .collect();
    pointers.sort_unstable();
    pointers
}

/// `document` as the console audit compares a configuration, removing the specified ordinary registry pointers along
/// with every member on their paths that is missing, null or an empty object (`null` and `{}` read as absent).
pub(crate) fn registry_free_for<'a>(
    document: &Value,
    pointers: impl IntoIterator<Item = &'a str>,
) -> Value {
    let mut stripped = document.clone();
    remove_at(&mut stripped, "/settingsStoreRequired");
    for pointer in pointers {
        remove_at(&mut stripped, pointer);
        let mut below = pointer;
        while let Some((above, _)) = below.rsplit_once('/') {
            if above.is_empty() {
                break;
            }
            match stripped.pointer(above) {
                None => {}
                Some(member) if member.is_null() || member.as_object().is_some_and(|object| object.is_empty()) => {
                    remove_at(&mut stripped, above);
                }
                Some(_) => break,
            }
            below = above;
        }
    }
    sorted(stripped)
}

/// `document` as the console audit compares a configuration: ordinary registry pointers are removed, along with every
/// member on their paths that is missing, null or an empty object (null and empty read as
/// absent, `set_at` fills them), from the deepest to the shallowest, up to the first member that holds something; the
/// members of every object in sorted order, so its serialization is canonical. Legacy credential literals remain
/// in the digest. The settings migration marker is excluded. The security settings
/// (#154) stay: an audit undo restores them through the store (`security_restore`), so any later change of one, on the
/// settings page included, makes an older record stale.
pub(crate) fn registry_free(document: &Value) -> Value {
    registry_free_for(document, ordinary_registry_pointers())
}

fn sorted(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut members: Vec<(String, Value)> = object.into_iter().collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(members.into_iter().map(|(name, member)| (name, sorted(member))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// Every registry setting with its label, hint, group, when it applies, type and bounds (`SettingKind::view`), default,
/// stored value (`null` when none), `value`, what the next use reads (`Setting::read`; `null` for a model id that is
/// not configured or for no owner), and `confirm: true` for a security setting (#154). `storeError` says why stored
/// values are not applied. While the admin agent mode puts another owner in force (`RuntimeContext::load_config`), the
/// owner's entry has `overriddenBy` with that owner.
pub(crate) fn view(context: &RuntimeContext) -> Result<Value, (u16, String)> {
    let raw_doc = raw_config(context).map_err(|_| (503, "runtime config is unavailable".to_string()))?;
    let harness_disk_key = harness_credential(context);
    let default_raw = context.dependency_url("model");
    let snapshot_read = read_store(context, |conn| match conn {
        None => {
            migration::require_live_store(context, &raw_doc, None).map_err(InspectError::Fatal)?;
            check_policy_parents(&raw_doc).map_err(InspectError::Fatal)?;
            let snapshot = resolve_model_endpoint_from_parts(
                None,
                Some(&raw_doc),
                default_raw,
                harness_disk_key.clone(),
                Vec::new(),
                None,
            )?;
            Ok((
                Vec::new(),
                Vec::new(),
                Some(snapshot),
                false,
                Default::default(),
            ))
        }
        Some(conn) => read_snapshot_tx(conn, |tx| {
            migration::require_live_store(context, &raw_doc, Some(tx)).map_err(InspectError::Fatal)?;
            check_policy_parents(&raw_doc).map_err(InspectError::Fatal)?;
            let stored = read_stored_values_checked(tx)?;
            let secrets = secrets_in_checked(tx)?;
            let snapshot = resolve_model_endpoint_from_parts(
                Some(tx),
                Some(&raw_doc),
                default_raw,
                harness_disk_key.clone(),
                secrets.clone(),
                None,
            )?;
            let password_is_set = crate::console_auth::administrator_password_is_set_in(tx)?;
            let versions = edit_revision::snapshot(tx)?;
            Ok((stored, secrets, Some(snapshot), password_is_set, versions))
        }),
    });
    let (stored, secrets, endpoint_snapshot, password_is_set, versions, store_error) = match snapshot_read {
        Ok((stored, secrets, snapshot, password_is_set, versions)) => {
            (stored, secrets, snapshot, password_is_set, versions, None)
        }
        Err(error) => (Vec::new(), Vec::new(), None, false, Default::default(), Some(error)),
    };
    let known_secret_hashes = endpoint_snapshot.as_ref()
        .map(|snap| snap.known_secret_hashes.as_slice()).unwrap_or_default();
    let mut document = raw_doc;
    let store_error = store_error.or_else(|| overlay_policy_checked(&mut document, &stored).err());
    complete_timing(&mut document);
    let effective_owner = context.normalized_config(&document).ok().map(|effective| OWNER.read(&effective));
    let search_endpoint = crate::aux_search::settings_endpoint(&document);
    let tavily_endpoint = crate::aux_search::tavily_settings_endpoint(&document);
    let known_secrets = endpoint_snapshot
        .as_ref()
        .map(|snap| snap.all_secrets.clone())
        .unwrap_or_else(|| collect_known_secrets(&secrets, harness_disk_key.as_deref()));
    let route_credentials = if store_error.is_none() {
        Some(known_secrets.as_slice())
    } else {
        None
    };
    let model_fallback = endpoint_snapshot
        .as_ref()
        .and_then(|snap| snap.default_endpoint.clone())
        .or_else(|| default_raw.map(crate::runtime::canonical_model_endpoint));
    let settings: Vec<Value> = registry()
        .map(|setting| {
            let mut entry = json!({
                "key": setting.key,
                "scope": "global",
                "group": setting.group,
                "label": setting.label,
                "hint": setting.hint,
                "applies": setting.applies,
                "kind": setting.kind.view(),
            });
            if setting.key == ADMINISTRATOR_PASSWORD.key {
                entry["isSet"] = json!(password_is_set);
                entry["managedBy"] = json!("consoleAuth");
                return entry;
            }
            if store_error.is_none() {
                entry["editRevision"] = json!(versions.revision(setting.key));
            }
            if setting.secret {
                if setting.key == HARNESS_API_KEY.key {
                    if let Some(snap) = &endpoint_snapshot {
                        entry["isSet"] = json!(snap.harness_db_key.is_some());
                        if snap.harness_bound_elsewhere {
                            entry["boundElsewhere"] = json!(true);
                        }
                        entry["source"] = json!(snap.harness_key_source());
                    } else {
                        entry["isSet"] = json!(false);
                        entry["source"] = Value::Null;
                    }
                } else {
                    let expected_endpoint = if setting.key == WEB_SEARCH_API_KEYS_TAVILY.key {
                        tavily_endpoint.as_deref()
                    } else {
                        search_endpoint.as_deref()
                    };
                    let matching_count = secrets
                        .iter()
                        .filter(|(key, bound, _)| {
                            *key == setting.key && expected_endpoint == Some(bound.as_str())
                        })
                        .count();
                    let bound_elsewhere = matching_count == 0
                        && secrets.iter().any(|(key, _, _)| *key == setting.key);
                    entry["isSet"] = json!(matching_count > 0);
                    if is_pool_secret(setting) {
                        entry["keyCount"] = json!(matching_count);
                    }
                    if bound_elsewhere {
                        entry["boundElsewhere"] = json!(true);
                    }
                }
                return entry;
            }
            let mut stored_value = stored.iter().find(|(entry, _)| entry.key == setting.key).map(|(_, value)| value.clone());
            if setting.key == HARNESS_API_BASE_URL.key
                && (endpoint_snapshot.as_ref().is_some_and(|s| s.stored_url_suppressed)
                    || stored_value
                        .as_ref()
                        .and_then(Value::as_str)
                        .is_some_and(|s| endpoint_contains_any_secret(s, &known_secrets)))
            {
                stored_value = Some(json!(SECRET_MARKER));
            }
            let mut value = if setting.key == HARNESS_API_BASE_URL.key {
                match &endpoint_snapshot {
                    Some(snap)
                        if matches!(
                            snap.effective_source,
                            Some(ModelEndpointSource::Settings | ModelEndpointSource::Config)
                        ) =>
                    {
                        json!(snap.effective_endpoint)
                    }
                    _ => Value::Null,
                }
            } else if setting.key == ROLLOUT_GROUPS.key {
                setting.found_in(&document).cloned().unwrap_or(Value::Null)
            } else {
                setting.read(&document)
            };
            if setting.key == HARNESS_ROUTES.key || retained_text(setting, &document) {
                if let Some(stored_text) = stored_value.as_mut() {
                    redact_route_array_with_hashes(
                        stored_text,
                        route_credentials,
                        known_secret_hashes,
                    );
                }
                if redact_route_array_with_hashes(
                    &mut value,
                    route_credentials,
                    known_secret_hashes,
                ) {
                    entry["redacted"] = json!(true);
                }
            }
            entry["default"] = setting.default_value();
            entry["stored"] = json!(stored_value);
            entry["value"] = value.clone();
            if setting.key == HARNESS_API_BASE_URL.key {
                entry["fallback"] = json!({"source": "dependencies.json", "value": model_fallback});
            }
            if setting.confirmed() {
                entry["confirm"] = json!(true);
            }
            if let Some(owner) = effective_owner.as_ref().filter(|owner| setting.key == OWNER.key && **owner != value) {
                entry["overriddenBy"] = json!({"source": "admin agent mode", "value": owner});
            }
            entry
        })
        .collect();
    let mut reply = json!({"ok": true, "settings": settings});
    if let Some(error) = store_error {
        reply["storeError"] = json!(error);
    } else {
        reply["searchPolicy"] = crate::harness::search_policy_preview(&document);
    }
    Ok(reply)
}

pub(crate) struct ModelsSnapshot {
    pub cfg: Value,
    pub endpoint_snapshot: Option<ModelEndpointSnapshot>,
    pub conversations: Value,
    pub store_error: Option<String>,
}

/// Reads effective runtime config, model endpoint/secrets snapshot, and conversation routes in one SQLite read transaction.
pub(crate) fn models_snapshot(
    context: &RuntimeContext,
    admitted: impl FnOnce(&Value) -> Vec<String>,
) -> Result<ModelsSnapshot, (u16, String)> {
    let raw_doc = raw_config(context).map_err(|_| (503, "runtime config is unavailable".to_string()))?;
    let harness_disk_key = harness_credential(context);
    let default_raw = context.dependency_url("model");
    let snapshot_read = read_store(context, |conn| match conn {
        None => {
            migration::require_live_store(context, &raw_doc, None).map_err(InspectError::Fatal)?;
            check_policy_parents(&raw_doc).map_err(InspectError::Fatal)?;
            let endpoint_snapshot = resolve_model_endpoint_from_parts(
                None,
                Some(&raw_doc),
                default_raw,
                harness_disk_key.clone(),
                Vec::new(),
                None,
            )?;
            Ok((Vec::new(), Vec::new(), Some(endpoint_snapshot), Vec::new()))
        }
        Some(conn) => read_snapshot_tx(conn, |tx| {
            migration::require_live_store(context, &raw_doc, Some(tx)).map_err(InspectError::Fatal)?;
            check_policy_parents(&raw_doc).map_err(InspectError::Fatal)?;
            let stored = read_stored_values_checked(tx)?;
            let snowluma = read_snowluma_overrides_checked(tx)?;
            let secrets = secrets_in_checked(tx)?;
            let endpoint_snapshot = resolve_model_endpoint_from_parts(
                Some(tx),
                Some(&raw_doc),
                default_raw,
                harness_disk_key.clone(),
                secrets,
                None,
            )?;
            let conv_values = conversation::read_values_checked(tx)?;
            Ok((stored, snowluma, Some(endpoint_snapshot), conv_values))
        }),
    });
    let (stored, snowluma, endpoint_snapshot, conv_values, store_error) = match snapshot_read {
        Ok((stored, snowluma, snapshot, conv_values)) => (stored, snowluma, snapshot, conv_values, None),
        Err(error) => (Vec::new(), Vec::new(), None, Vec::new(), Some(error)),
    };
    let mut effective_doc = raw_doc;
    overlay_values(&mut effective_doc, &stored);
    apply_snowluma_overrides(&mut effective_doc, &snowluma);
    complete_timing(&mut effective_doc);
    resolve_live_batch(&mut effective_doc);
    let cfg = context
        .normalized_config(&effective_doc)
        .map_err(|_| (503, "runtime config is unavailable".to_string()))?;
    let admitted_list = admitted(&cfg);
    let conversations = conversation::build_view(&cfg, &conv_values, &admitted_list, store_error.clone());
    Ok(ModelsSnapshot {
        cfg,
        endpoint_snapshot,
        conversations,
        store_error,
    })
}

/// #154: the security settings a console audit undo restores from `restored`, the whole `config.json` of a backup:
/// each security setting whose value there, as the next use would read it (`Setting::read`: a missing member is the
/// default), differs from the value in effect (`current`, the stored `config.json` the undo read under the
/// configuration gate, with the stored values applied), paired with the value the store keeps. A value the store
/// cannot keep (an id list over its limit) is 409, before anything is written. The undo stores them
/// (`apply_changes`) after it recorded its revocation; every other registry setting keeps its current value.
pub(crate) fn security_restore(
    context: &RuntimeContext,
    current: &Value,
    restored: &Value,
) -> Result<Vec<(&'static Setting, Value)>, (u16, String)> {
    let mut now = current.clone();
    overlay_checked(context, &mut now).map_err(|error| (503, error))?;
    check_policy_parents(restored).and_then(|()| check_policy_fields(restored))
        .map_err(|error| (409, error))?;
    let mut changes = Vec::new();
    for setting in registry().filter(|setting| setting.confirmed()) {
        if setting.key == ROLLOUT_GROUPS.key {
            let Some(value) = setting.found_in(restored) else { continue };
            if setting.found_in(&now) == Some(value) {
                continue;
            }
            let value = setting.normalize(value).ok_or_else(|| {
                (409, format!("the backup's {} cannot be stored ({}); nothing was undone", setting.key, setting.refusal(value)))
            })?;
            changes.push((setting, value));
            continue;
        }
        if setting.found_in(&now) == setting.found_in(restored) {
            continue;
        }
        let value = match setting.found_in(restored) {
            None => setting.default_value(),
            Some(found) => {
                let stored = if setting.key == OWNER.key {
                    setting.kind.seed(found)
                } else {
                    setting.normalize(found)
                };
                stored.ok_or_else(|| {
                    (409, format!("the backup's {} cannot be stored ({}); nothing was undone", setting.key, setting.refusal(found)))
                })?
            }
        };
        if value != setting.read(&now) {
            changes.push((setting, value));
        }
    }
    Ok(changes)
}

/// #154: one change on the settings routes, previewed (`preview`) before an access change records its revocation.
pub(crate) enum Change<'a> {
    Set { key: &'a str, value: &'a Value },
    Reset { key: &'a str },
    Undo { entry: i64 },
}

/// #154: what `change` would store, without writing: for a set the accepted value (400 with the refusal otherwise),
/// for a reset the default, for an undo the entry's old value as the store keeps it, or `None` when the undo would
/// remove the stored value. An unknown setting is 400; an unknown entry, and any entry while there is no store yet, is
/// 404; an entry whose setting the registry no longer has is 409. Read through the inspection's read-only connection.
/// The caller holds the configuration gate, so no other writer changes the store before its own write, which checks
/// everything again.
pub(crate) fn preview(
    context: &RuntimeContext,
    change: &Change<'_>,
) -> Result<Vec<(&'static Setting, Option<Value>)>, (u16, String)> {
    match change {
        Change::Set { key, value } => {
            let setting = generic_setting(key)?;
            let value = setting.normalize(value).ok_or_else(|| (400, setting.refusal(value)))?;
            Ok(vec![(setting, Some(value))])
        }
        Change::Reset { key } => {
            let setting = generic_setting(key)?;
            Ok(vec![(setting, Some(setting.default_value()))])
        }
        Change::Undo { entry } => {
            #[cfg(test)]
            if FAIL_UNDO_LOOK.with(|fail| fail.replace(false)) {
                return Err((503, STORAGE_ERROR.to_string()));
            }
            let row: Option<(String, Option<String>)> = read_store(context, |conn| {
                let Some(conn) = conn else { return Ok(None) };
                conn.query_row(
                    "SELECT key, old_value FROM settings_audit WHERE id=?1",
                    [entry],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(InspectError::from_sqlite)
            })
            .map_err(|error| (503, error))?;
            let (key, old) = row.ok_or((404, UNKNOWN_ENTRY_ERROR.to_string()))?;
            let setting = find(&key).ok_or((409, NOT_UNDOABLE_ERROR.to_string()))?;
            if setting.secret {
                return Ok(vec![(setting, None)]);
            }
            let restored = old
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| setting.storable(&value));
            Ok(vec![(setting, restored)])
        }
    }
}

/// #154: puts each previewed change at its registry pointer in `document`: a value is set (missing or null objects on
/// the way are created), `None` removes the member, so the file's own value or the default applies again.
pub(crate) fn place_changes(document: &mut Value, changes: &[(&'static Setting, Option<Value>)]) {
    for (setting, value) in changes.iter().filter(|(setting, _)| !setting.secret) {
        match value {
            Some(value) => {
                set_at(document, setting.pointer, value.clone());
            }
            None => {
                remove_setting(document, setting);
            }
        }
    }
}

/// #154: whether the store holds any of `changes` (`None`: no stored value) as its stored value now, after a failed
/// write: a commit the caller did not see succeed. A store that cannot be read is an error.
pub(crate) fn holds_any(context: &RuntimeContext, changes: &[(&'static Setting, Option<Value>)]) -> Result<bool, String> {
    let stored = stored_values(context)?;
    Ok(changes.iter().any(|(setting, value)| {
        let now = stored.iter().find(|(entry, _)| entry.key == setting.key).map(|(_, value)| value);
        now == value.as_ref()
    }))
}

/// #154: the newest audit row id, a mark that changes with every stored change, for what the console keys on the
/// configuration (`console_access.rs`). No store yet is 0; a store that cannot be read is `None`.
pub(crate) fn store_mark(context: &RuntimeContext) -> Option<i64> {
    read_store(context, |conn| {
        let Some(conn) = conn else { return Ok(0) };
        conn.query_row("SELECT coalesce(max(id), 0) FROM settings_audit", [], |row| row.get(0))
            .map_err(InspectError::from_sqlite)
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{
        classify_link_count, is_transient_acl_error, is_transient_resolve_error, InspectError,
        LEFTOVER_JOURNAL_ERROR, STORAGE_ERROR,
    };

    #[test]
    fn wake_schema_read_interrupts_an_active_statement_before_loading_values() {
        use serde_json::json;
        use std::{
            cell::Cell,
            rc::Rc,
            time::{Duration, Instant},
        };

        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-schema-{}", crate::turn_ledger::mint_id(""))),
            &json!({"consoleToken": "settings-probe"}),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = super::RuntimeContext::from_root(&fixture.0).unwrap();
        super::apply(
            &context,
            "memory.inject.relatedTopK",
            &json!(1),
            "fixture",
            "console",
        )
        .unwrap();
        let outcome = Rc::new(Cell::new(None));
        let observed = Rc::clone(&outcome);
        super::AFTER_SCHEMA_VERSION.set(Some(Box::new(move |conn| {
            let result = conn.query_row(
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<20*1000*1000) SELECT count(*) FROM n",
                [],
                |row| row.get::<_, i64>(0),
            );
            observed.set(Some(matches!(&result, Err(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::OperationInterrupted)));
            result.map(|_| ())
        })));
        let result =
            context.load_config_document_within(Instant::now() + Duration::from_millis(100));
        drop(super::AFTER_SCHEMA_VERSION.take());
        assert_eq!(
            outcome.get(),
            Some(true),
            "the schema statement must be interrupted in flight"
        );
        assert!(result.is_err());
        assert_eq!(
            context.load_config_document().unwrap()["memory"]["inject"]["relatedTopK"],
            1
        );
    }

    #[test]
    fn final_binding_and_conversation_reads_refuse_repeated_busy_snapshots() {
        use serde_json::json;
        use std::{
            cell::Cell,
            rc::Rc,
            time::{Duration, Instant},
        };

        fn publish_busy_schema(attempts: Rc<Cell<usize>>) {
            super::AFTER_SCHEMA_VERSION.set(Some(Box::new(move |_| {
                let count = attempts.get() + 1;
                attempts.set(count);
                if count < 3 {
                    publish_busy_schema(attempts);
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        None,
                    ));
                }
                Ok(())
            })));
        }

        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-final-read-{}", crate::turn_ledger::mint_id(""))),
            &json!({"consoleToken": "synthetic-settings-reader", "ownerQQ": 7001, "allow": {"private": ["7001"]}}),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let context = super::RuntimeContext::from_root(&root.0).unwrap();
        let key = "fixture-final-binding-key";
        context
            .write_atomic(crate::runtime::RuntimeArea::Config, "harness-api-key", key.as_bytes())
            .unwrap();
        super::apply_conversation(
            &context, "private:7001", "conversation.search", &json!("off"), "fixture", "console",
        )
        .unwrap();

        for binding in [true, false] {
            let attempts = Rc::new(Cell::new(0));
            publish_busy_schema(Rc::clone(&attempts));
            let deadline = Instant::now() + Duration::from_secs(3);
            let refused = if binding {
                super::resolve_model_endpoint_and_key_now(&context, deadline).is_err()
            } else {
                super::conversation_value_checked_now(&context, "private:7001", "conversation.search", deadline)
                    .is_err()
            };
            drop(super::AFTER_SCHEMA_VERSION.take());
            assert!(refused, "the third snapshot must not be reached");
            assert_eq!(attempts.get(), 2, "one immediate retry is permitted");
        }

        let binding = super::resolve_model_endpoint_and_key_now(
            &context,
            Instant::now() + Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(binding.effective_endpoint.as_deref(), Some("http://127.0.0.1:1"));
        assert!(binding.harness_api_key() == Some(key));
        assert_eq!(
            super::conversation_value_checked_now(
                &context, "private:7001", "conversation.search", Instant::now() + Duration::from_secs(3)
            ).unwrap(),
            Some(json!("off"))
        );
    }

    #[test]
    fn settings_no_retry_after_wait_exhausts_the_deadline() {
        let limit = std::time::Instant::now() + std::time::Duration::from_millis(3);
        let mut calls = 0;
        let result = super::retry_until::<()>(limit, || {
            calls += 1;
            Err(InspectError::Retry(STORAGE_ERROR.to_string()))
        });
        assert_eq!(result.unwrap_err(), STORAGE_ERROR);
        assert!(calls <= 1, "store reopened after retry budget elapsed");
    }

    #[test]
    fn sqlite_error_classification_keeps_leftover_journal_and_corruption_fatal() {
        let hot = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ReadOnly,
                extended_code: rusqlite::ffi::SQLITE_READONLY_ROLLBACK,
            },
            None,
        );
        assert!(matches!(
            InspectError::from_sqlite(hot),
            InspectError::Fatal(message) if message == LEFTOVER_JOURNAL_ERROR
        ));

        for code in [
            rusqlite::ErrorCode::DatabaseBusy,
            rusqlite::ErrorCode::DatabaseLocked,
            rusqlite::ErrorCode::CannotOpen,
            rusqlite::ErrorCode::SystemIoFailure,
            rusqlite::ErrorCode::ReadOnly,
            rusqlite::ErrorCode::FileLockingProtocolFailed,
            rusqlite::ErrorCode::SchemaChanged,
        ] {
            let err = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error { code, extended_code: 0 },
                None,
            );
            assert!(
                matches!(
                    InspectError::from_sqlite(err),
                    InspectError::Retry(m) if m == STORAGE_ERROR
                ),
                "{code:?}"
            );
        }

        for code in [
            rusqlite::ErrorCode::DatabaseCorrupt,
            rusqlite::ErrorCode::NotADatabase,
            rusqlite::ErrorCode::PermissionDenied,
        ] {
            let corrupt = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error { code, extended_code: 0 },
                None,
            );
            assert!(
                matches!(
                    InspectError::from_sqlite(corrupt),
                    InspectError::Fatal(message) if message == STORAGE_ERROR
                ),
                "{code:?}"
            );
        }
    }

    #[test]
    fn resolve_error_classification_retries_only_transient_sidecar_io() {
        assert!(is_transient_resolve_error("class=leaf/metadata kind=PermissionDenied os=Some(5)"));
        assert!(is_transient_resolve_error("class=path/canonicalize kind=NotFound os=Some(2)"));
        assert!(is_transient_resolve_error("class=leaf/metadata kind=Uncategorized os=Some(32)"));
        assert!(is_transient_resolve_error("class=leaf/metadata kind=Uncategorized os=Some(303)"));
        assert!(!is_transient_resolve_error("runtime path policy rejected class=path"));
        assert!(!is_transient_resolve_error(
            "runtime path has non-file leaf or non-directory parent"
        ));
        assert!(!is_transient_resolve_error(
            "class=root/metadata kind=PermissionDenied os=Some(5)"
        ));
    }

    #[test]
    fn link_count_classification_retries_delete_pending_zero_and_refuses_hard_links() {
        assert!(classify_link_count(Ok(1)).is_ok());
        assert!(classify_link_count(Err(std::io::Error::from(std::io::ErrorKind::NotFound))).is_ok());
        assert!(matches!(
            classify_link_count(Ok(0)),
            Err(InspectError::Retry(message)) if message == STORAGE_ERROR
        ));
        assert!(matches!(
            classify_link_count(Err(std::io::Error::from_raw_os_error(32))),
            Err(InspectError::Retry(message)) if message == STORAGE_ERROR
        ));
        assert!(matches!(
            classify_link_count(Ok(2)),
            Err(InspectError::Fatal(message)) if message == STORAGE_ERROR
        ));
        assert!(matches!(
            classify_link_count(Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))),
            Err(InspectError::Fatal(message)) if message == STORAGE_ERROR
        ));
    }

    #[test]
    fn acl_error_classification_retries_only_transient_win32_sharing_and_delete_errors() {
        assert!(is_transient_acl_error("private ACL settings.db-wal: CreateFileW failed (Win32 error 5)"));
        assert!(is_transient_acl_error("private ACL settings.db-wal: CreateFileW failed (Win32 error 32)"));
        assert!(is_transient_acl_error("private ACL settings.db-shm: CreateFileW failed (Win32 error 33)"));
        assert!(is_transient_acl_error("private ACL settings.db-shm: CreateFileW failed (Win32 error 303)"));
        assert!(!is_transient_acl_error("private ACL settings.db: reparse points are refused"));
        assert!(!is_transient_acl_error("private ACL settings.db: unexpected entry type"));
    }

    #[test]
    fn redact_route_array_without_credentials_redacts_extra_unknown_keys() {
        use super::redact_route_array;
        use serde_json::json;
        let mut value = json!([{
            "id": "primary",
            "model": "gpt-test",
            "reasoningEffort": "high",
            "maxOutputTokens": 2048,
            "retry429": true,
            "extraSecretKey": "sk-leaked-in-extra-field"
        }]);
        assert!(redact_route_array(&mut value, None));
        let route = value[0].as_object().unwrap();
        assert_eq!(route.get("id"), Some(&json!("[REDACTED]")));
        assert_eq!(route.get("model"), Some(&json!("[REDACTED]")));
        assert_eq!(route.get("reasoningEffort"), Some(&json!("high")));
        assert_eq!(route.get("maxOutputTokens"), Some(&json!(2048)));
        assert_eq!(route.get("retry429"), Some(&json!(true)));
        assert!(!route.contains_key("extraSecretKey"));
        assert_eq!(route.get("[REDACTED]"), Some(&json!("[REDACTED]")));
        assert!(!value.to_string().contains("sk-leaked-in-extra-field"));
    }
}
