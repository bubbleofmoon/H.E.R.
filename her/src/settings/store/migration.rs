//! Retire registry members from the bootstrap document only after SQLite can supply them.
//! The raw document and its private recovery copy identify retries by the same content digest.

use super::{
    now_ms, open_for_write, parse_config, raw_config, read_endpoint_write_guard, read_harness_key,
    read_store_snapshot_until, registry, remove_setting, seed, store_gate, stored_row_sqlite,
    write_config, InspectError, Seed, CONFIG, CONFIG_ERROR, SEED_ACTOR, STORAGE_ERROR,
    WAL_SWITCH_WAIT,
};
use crate::guarded_fs::{read_verified_private_file, stage_protected_file, AclPolicy};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};

const OBSOLETE_COPY: &str = "config.json.pre-settings";
const BACKUP_ERROR: &str = "cannot preserve the original settings configuration";
pub(super) const STORE_REQUIRED: &str = "settingsStoreRequired";

fn original_digest(document: &Value) -> Result<Option<&str>, String> {
    let Some(marker) = document.get(STORE_REQUIRED) else {
        return Ok(None);
    };
    marker
        .as_str()
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
        .map(Some)
        .ok_or_else(|| CONFIG_ERROR.to_owned())
}

fn backup_name(digest: &str) -> String {
    format!("config.json.before-settings-{digest}.bak")
}

/// A policy can be set on a bootstrap-only install without ever rewriting config.json.
/// This fixed-size local binding is included in full backups even when state is excluded.
pub(crate) const POLICY_BINDING: &str = "settings-store.required";

fn require_binding(binding: &[u8], conn: Option<&Connection>) -> Result<(), String> {
    if binding.len() != 64 || !binding.iter().all(u8::is_ascii_hexdigit) {
        return Err(STORAGE_ERROR.to_owned());
    }
    let conn = conn.ok_or_else(|| STORAGE_ERROR.to_owned())?;
    let digest = std::str::from_utf8(binding).map_err(|_| STORAGE_ERROR)?;
    let marker =
        stored_row_sqlite(conn, &format!("__migrated.{digest}")).map_err(|_| STORAGE_ERROR)?;
    if !matches!(marker, Some((value, 1)) if value == "true") {
        return Err(STORAGE_ERROR.to_owned());
    }
    Ok(())
}

/// A full restore brings the marker and the database together. A legacy archive has neither.
fn require_store(document: &Value, conn: Option<&Connection>) -> Result<(), String> {
    if let Some(digest) = original_digest(document)? {
        require_binding(digest.as_bytes(), conn)?;
    }
    Ok(())
}

/// The snapshot can come from a later instant than its file inventory. A new policy
/// without either binding is an incomplete backup. Older databases have no required set.
pub(crate) fn verify_archive_store(
    document: &Value,
    binding: Option<&[u8]>,
    conn: Option<&Connection>,
) -> Result<(), String> {
    require_store(document, conn)?;
    if let Some(binding) = binding {
        return require_binding(binding, conn);
    }
    if let Some(conn) = conn {
        if original_digest(document)?.is_none()
            && super::check_store_schema(conn)?
            && !super::policy::required(conn)
                .map_err(InspectError::into_message)?
                .is_empty()
        {
            return Err("backup settings store is missing its binding".to_owned());
        }
    }
    Ok(())
}

fn live_binding(context: &RuntimeContext) -> Result<Option<String>, String> {
    context
        .read_optional_text(RuntimeArea::Data, POLICY_BINDING)
        .map_err(|_| STORAGE_ERROR.to_owned())
}

pub(super) fn require_live_store(
    context: &RuntimeContext,
    document: &Value,
    conn: Option<&Connection>,
) -> Result<(), String> {
    require_store(document, conn)?;
    if let Some(binding) = live_binding(context)? {
        require_binding(binding.as_bytes(), conn)?;
    }
    Ok(())
}

fn register_binding(conn: &Connection, digest: &str, at: i64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings(key, value, revision, updated_ms, updated_by)
         VALUES(?1, 'true', 1, ?2, ?3) ON CONFLICT(key) DO NOTHING",
        params![format!("__migrated.{digest}"), at, SEED_ACTOR],
    )
    .map_err(|_| STORAGE_ERROR)?;
    require_binding(digest.as_bytes(), Some(conn))
}

/// Under the writer gate, establish the binding before a policy can commit. A crash between
/// the two writes leaves either an unused row or a valid binding to the unchanged database.
pub(super) fn bind_policy_store(
    context: &RuntimeContext,
    document: &Value,
    conn: &Connection,
) -> Result<(), String> {
    if original_digest(document)?.is_some() || live_binding(context)?.is_some() {
        return Ok(());
    }
    let digest: String = conn
        .query_row("SELECT lower(hex(randomblob(32)))", [], |row| row.get(0))
        .map_err(|_| STORAGE_ERROR)?;
    register_binding(conn, &digest, now_ms())?;
    context
        .write_atomic(RuntimeArea::Data, POLICY_BINDING, digest.as_bytes())
        .map_err(|_| STORAGE_ERROR.to_owned())
}

/// Only legacy console audit comparison needs the original spellings. The private local recovery
/// copy is not required for live reads or for restoring a backup on another machine.
pub(crate) fn original_settings_config(context: &RuntimeContext) -> Result<Option<String>, String> {
    let document = raw_config(context)?;
    let Some(digest) = original_digest(&document)? else {
        return Ok(None);
    };
    let path = context.resolve_path(
        RuntimeArea::Config,
        &backup_name(digest),
        PathIntent::ReadOptionalFile,
    )?;
    if !path.try_exists().map_err(|_| BACKUP_ERROR)? {
        return Ok(None);
    }
    let bytes = read_verified_private_file(&path, AclPolicy::OwnerOnly)?;
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(BACKUP_ERROR.to_owned());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| BACKUP_ERROR.to_owned())
}

fn preserve_original(context: &RuntimeContext, text: &str, digest: &str) -> Result<(), String> {
    let name = backup_name(digest);
    let target = context.resolve_path(RuntimeArea::Config, &name, PathIntent::WriteFile)?;
    if !target.try_exists().map_err(|_| BACKUP_ERROR)? {
        let staged = stage_protected_file(&target, &mut text.as_bytes(), AclPolicy::OwnerOnly)
            .map_err(|_| BACKUP_ERROR)?;
        staged
            .commit(&mut || {
                context.revalidate_atomic_target(RuntimeArea::Config, &name, &target)?;
                if target.try_exists().map_err(|_| BACKUP_ERROR)? {
                    return Err(BACKUP_ERROR.to_owned());
                }
                Ok(())
            })
            .map_err(|_| BACKUP_ERROR)?;
    }
    if read_verified_private_file(&target, AclPolicy::OwnerOnly)? != text.as_bytes() {
        return Err(BACKUP_ERROR.to_owned());
    }
    Ok(())
}

/// A legacy process could commit policy and stop before copying it to config.json.
/// Probe read-only before opening a writer so empty and already protected installs stay idle.
fn legacy_policy_needs_protection(
    context: &RuntimeContext,
    document: &Value,
) -> Result<bool, String> {
    let bound = original_digest(document)?.is_some() || live_binding(context)?.is_some();
    read_store_snapshot_until(
        context,
        std::time::Instant::now() + WAL_SWITCH_WAIT,
        |conn| {
            require_live_store(context, document, conn).map_err(InspectError::Fatal)?;
            let Some(conn) = conn else { return Ok(false) };
            let required = super::policy::required(conn)?;
            Ok(super::read_stored_values_checked(conn)?
                .iter()
                .any(|(setting, _)| {
                    setting.confirmed() && (!bound || !required.contains(setting.key))
                }))
        },
    )
}

struct Migration {
    text: String,
    document: Value,
    candidates: Vec<&'static super::Setting>,
    has_copy: bool,
    adopt_policy: bool,
}

/// Run once before opening the persistent gate and again under the gate. No plan
/// crosses a lock boundary and a pristine installation needs no lock file.
fn plan(context: &RuntimeContext) -> Result<Option<Migration>, String> {
    let Some(text) = context.read_optional_text(RuntimeArea::Config, CONFIG)? else {
        return Ok(None);
    };
    let document = parse_config(&text)?;
    let obsolete = context.resolve_path(
        RuntimeArea::Config,
        OBSOLETE_COPY,
        PathIntent::ReadOptionalFile,
    )?;
    let has_copy = obsolete.try_exists().map_err(|_| CONFIG_ERROR)?;
    if has_copy {
        super::refuse_hard_links_checked(&obsolete).map_err(InspectError::into_message)?;
    }
    let candidates: Vec<_> = registry()
        .filter(|setting| !setting.secret && setting.found_in(&document).is_some())
        .collect();
    let adopt_policy = candidates.is_empty() && legacy_policy_needs_protection(context, &document)?;
    if candidates.is_empty() && !adopt_policy && !has_copy {
        return Ok(None);
    }
    Ok(Some(Migration {
        text,
        document,
        candidates,
        has_copy,
        adopt_policy,
    }))
}

pub(crate) fn migration_needed(context: &RuntimeContext) -> Result<bool, String> {
    Ok(plan(context)?.is_some())
}

/// Called with the configuration gate held. Never inspect an in-progress restore's half-published pair.
pub(crate) fn migrate_settings_under_config_gate(context: &RuntimeContext) -> Result<(), String> {
    if crate::restore::recovery_pending(context) {
        return Ok(());
    }
    let Some(Migration {
        text,
        mut document,
        candidates,
        has_copy,
        adopt_policy,
    }) = plan(context)?
    else {
        return Ok(());
    };
    if !candidates.is_empty() || adopt_policy {
        let key = if adopt_policy {
            None
        } else {
            read_harness_key(context)?
        };
        let authority = context.authority_gate()?;
        let changed = {
            let _gate = store_gate(context, std::time::Instant::now() + WAL_SWITCH_WAIT)?;
            if adopt_policy && !matches!(super::inspect(context)?, super::Inspection::Ready(_)) {
                return Err(STORAGE_ERROR.to_owned());
            }
            let mut conn = open_for_write(context, &document)?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| STORAGE_ERROR)?;
            let at = now_ms();
            // Verify existing policy before any seed can fill in a missing row.
            let existing =
                super::read_stored_values_checked(&tx).map_err(InspectError::into_message)?;
            let mut has_policy = false;
            for (setting, _) in existing
                .into_iter()
                .filter(|(setting, _)| setting.confirmed())
            {
                super::policy::mark_required(&tx, setting, true, at).map_err(|(_, error)| error)?;
                has_policy = true;
            }
            let mut changed = false;
            if !adopt_policy {
                seed(&tx, &document, at, Seed::Startup, key.as_deref())
                    .map_err(|(_, error)| error)?;
                let guard = read_endpoint_write_guard(&tx, key.as_deref(), true)
                    .map_err(InspectError::into_message)?;
                changed = guard.scrub(&mut document);
            }
            for setting in candidates {
                let Some((text, _)) =
                    stored_row_sqlite(&tx, setting.key).map_err(|_| STORAGE_ERROR)?
                else {
                    continue;
                };
                // A refused ordinary value can be using the file as its fallback. A policy
                // value that fails validation can never safely be ignored.
                let valid = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| setting.storable(&value))
                    .is_some();
                if valid {
                    changed |= remove_setting(&mut document, setting);
                } else if setting.confirmed() {
                    return Err(STORAGE_ERROR.to_owned());
                }
            }
            if changed {
                let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
                preserve_original(context, &text, &digest)?;
                register_binding(&tx, &digest, at)?;
                document[STORE_REQUIRED] = Value::String(digest);
            }
            tx.commit().map_err(|_| STORAGE_ERROR)?;
            if has_policy && !changed {
                bind_policy_store(context, &document, &conn)?;
            }
            changed
        };
        if changed {
            write_config(context, &document, Some(&authority))?;
        }
    }
    if has_copy {
        context.remove_file(RuntimeArea::Config, OBSOLETE_COPY)?;
    }
    Ok(())
}
