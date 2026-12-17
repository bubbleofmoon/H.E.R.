//! One-time consolidation of scoped, identified traits from legacy social documents.

use super::{
    check_migration_stop, memory_db_exists, migration_permitted, open_existing_reader,
    open_migration_writer, InitialStoreIdentity,
};
use crate::conversation_state::{self, canonical_member_id};
use crate::runtime::RuntimeContext;
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

const AMBIGUITY_DOMAIN: &[u8] = b"her:legacy-member-ambiguity:v1\0";
const CREATE_AMBIGUITIES_SQL: &str =
    "CREATE TABLE IF NOT EXISTS legacy_member_ambiguities (fingerprint BLOB PRIMARY KEY NOT NULL) WITHOUT ROWID;";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Identity {
    Identified(String),
    Conflict,
    Insufficient,
}

struct Member<'a> {
    key: &'a str,
    label: &'a str,
    id: String,
    original: &'a Value,
    traits: Vec<&'a str>,
    last_seen: Option<i64>,
}

fn ambiguity_fingerprint(key: &str, label: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(AMBIGUITY_DOMAIN);
    hasher.update(key.as_bytes());
    hasher.update(b"\0");
    hasher.update(label.as_bytes());
    hasher.finalize().to_vec()
}

fn classify_member(key: &str, conv: &Value, label: &str, entry: &Value) -> Identity {
    if !entry.is_object() {
        return Identity::Insufficient;
    }
    let explicit_raw = entry.get("userId").filter(|v| !v.is_null());
    let explicit = explicit_raw
        .filter(|v| v.is_string() || v.is_i64() || v.is_u64())
        .map(|v| crate::chat::scalar_raw(Some(v)));
    let malformed_explicit = explicit_raw.is_some() && explicit.is_none();

    let id = if canonical_member_id(label) {
        if malformed_explicit {
            return Identity::Insufficient;
        }
        if let Some(given) = explicit.as_deref() {
            if given != label {
                return Identity::Conflict;
            }
        }
        label.to_string()
    } else {
        // A display name alone is never proof. In particular a padded number must not
        // become a different principal by normalizing its spelling.
        if label.trim().bytes().all(|b| b.is_ascii_digit()) {
            return Identity::Insufficient;
        }
        let mut msg_ids = HashSet::new();
        for source in ["recentMessages", "unread"] {
            for message in conv[source].as_array().into_iter().flatten() {
                if message["sender"].as_str() == Some(label) {
                    let uid = crate::chat::scalar_raw(message.get("userId"));
                    if !uid.is_empty() {
                        msg_ids.insert(uid);
                    }
                }
            }
        }
        if msg_ids.len() > 1 {
            return Identity::Conflict;
        }
        let Some(id) = explicit.filter(|id| canonical_member_id(id)) else {
            return Identity::Insufficient;
        };
        id
    };

    if key.strip_prefix("private:").is_some_and(|peer| id != peer) {
        return Identity::Conflict;
    }
    for source in ["recentMessages", "unread"] {
        for message in conv[source].as_array().into_iter().flatten() {
            if message["sender"].as_str() == Some(label)
                && crate::chat::scalar_raw(message.get("userId")) != id
            {
                return Identity::Conflict;
            }
        }
    }
    Identity::Identified(id)
}

fn identified_member(key: &str, conv: &Value, label: &str, entry: &Value) -> Option<String> {
    match classify_member(key, conv, label, entry) {
        Identity::Identified(id) => Some(id),
        Identity::Conflict | Identity::Insufficient => None,
    }
}

fn has_entries(state: &Value) -> bool {
    state["conversations"]
        .as_object()
        .is_some_and(|conversations| {
            conversations.values().any(|conv| {
                conv["memberImpressions"]
                    .as_object()
                    .is_some_and(|entries| !entries.is_empty())
            })
        })
}

pub(super) fn pending(context: &RuntimeContext) -> Result<bool, String> {
    conversation_state::read_optional_document(context).map(|state| has_entries(&state))
}

fn trait_is_clean(
    trait_text: &str,
    known: &[String],
    hashes: &[(usize, String)],
    extra_mask: impl Fn(&str) -> bool,
) -> bool {
    !trait_text.trim().is_empty()
        && !trait_text.contains('\0')
        && crate::pipeline::outbound_violation(trait_text, known).is_none()
        && crate::activity::session_token_ranges(trait_text, known).is_empty()
        && (hashes.is_empty()
            || crate::harness::routes::redact_credentials_and_hashes(trait_text, &[], hashes)
                == trait_text)
        && extra_mask(trait_text)
}

#[cfg(test)]
fn candidates<'a>(
    state: &'a Value,
    secrets: &[String],
    hashes: &[(usize, String)],
) -> Vec<Member<'a>> {
    collect_plan(state, &HashSet::new(), |t| {
        trait_is_clean(t, secrets, hashes, |_| true)
    })
    .0
}

fn collect_plan<'a>(
    state: &'a Value,
    exclusions: &HashSet<Vec<u8>>,
    trait_allowed: impl Fn(&str) -> bool,
) -> (Vec<Member<'a>>, Vec<Vec<u8>>) {
    let mut members = Vec::new();
    let mut conflicts = Vec::new();
    for (key, conv) in state["conversations"].as_object().into_iter().flatten() {
        if crate::settings::canonical_conversation(key).as_deref() != Some(key.as_str()) {
            continue;
        }
        for (label, entry) in conv["memberImpressions"].as_object().into_iter().flatten() {
            let fp = ambiguity_fingerprint(key, label);
            if exclusions.contains(&fp) {
                continue;
            }
            let id = match classify_member(key, conv, label, entry) {
                Identity::Identified(id) => id,
                Identity::Conflict => {
                    conflicts.push(fp);
                    continue;
                }
                Identity::Insufficient => continue,
            };
            let traits: Vec<_> = entry["traits"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|t| trait_allowed(t))
                .collect();
            let last_seen = entry["lastSeenAt"]
                .as_i64()
                .filter(|&at| at > 0 && key.starts_with("group:"));
            if !traits.is_empty() || last_seen.is_some() {
                members.push(Member {
                    key,
                    label,
                    id,
                    original: entry,
                    traits,
                    last_seen,
                });
            }
        }
    }
    (members, conflicts)
}

pub(crate) fn read_ambiguity_fingerprints(
    context: &RuntimeContext,
) -> Result<Vec<Vec<u8>>, String> {
    if !memory_db_exists(context)? {
        return Ok(Vec::new());
    }
    read_ambiguities_on_conn(&open_existing_reader(context)?)
}

fn read_ambiguities_on_conn(conn: &Connection) -> Result<Vec<Vec<u8>>, String> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='legacy_member_ambiguities')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| "legacy ambiguity lookup failed".to_string())?;
    if !has_table {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT fingerprint FROM legacy_member_ambiguities")
        .map_err(|_| "legacy ambiguity lookup failed".to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .map_err(|_| "legacy ambiguity lookup failed".to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "legacy ambiguity lookup failed".to_string())?;
    Ok(rows)
}

fn write_ambiguities_on_conn(
    conn: &mut Connection,
    fingerprints: &[Vec<u8>],
) -> Result<(), String> {
    if fingerprints.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| "legacy ambiguity persistence failed".to_string())?;
    tx.execute_batch(CREATE_AMBIGUITIES_SQL)
        .map_err(|_| "legacy ambiguity persistence failed".to_string())?;
    {
        let mut stmt = tx
            .prepare("INSERT OR IGNORE INTO legacy_member_ambiguities(fingerprint) VALUES(?1)")
            .map_err(|_| "legacy ambiguity persistence failed".to_string())?;
        for fp in fingerprints {
            stmt.execute(params![fp])
                .map_err(|_| "legacy ambiguity persistence failed".to_string())?;
        }
    }
    tx.commit()
        .map_err(|_| "legacy ambiguity persistence failed".to_string())?;
    Ok(())
}

pub(crate) fn merge_ambiguity_fingerprints_in_file(
    staged_db: &std::path::Path,
    fingerprints: &[Vec<u8>],
) -> Result<(), String> {
    if fingerprints.is_empty() {
        return Ok(());
    }
    let mut conn = Connection::open_with_flags(
        staged_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "staged memory database open failed".to_string())?;
    // Preserve the archive's schema and incarnation until normal migration
    // preflight. This restore step owns only the ambiguity table.
    super::read_db_incarnation_readonly(&conn)?;
    write_ambiguities_on_conn(&mut conn, fingerprints)?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
        .map_err(|_| "staged memory database checkpoint failed".to_string())?;
    Ok(())
}

pub(super) fn preflight_credentials_if_pending(context: &RuntimeContext) -> Result<(), String> {
    let source = conversation_state::read_optional_document(context)?;
    if has_entries(&source) {
        let _ = crate::harness::store::verbatim::Credentials::load(context)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn merge_ambiguity_fingerprints(
    context: &RuntimeContext,
    fingerprints: &[Vec<u8>],
) -> Result<(), String> {
    if fingerprints.is_empty() {
        return Ok(());
    }
    let mut conn = her_memory::prepare_connection(super::open_for_runtime_unlocked(context)?)?;
    write_ambiguities_on_conn(&mut conn, fingerprints)
}

/// Operate on the current raw JSON, preserving malformed values and all unrelated fields.
#[cfg(test)]
fn cleanup(state: &mut Value, imported: &[Member<'_>]) -> bool {
    cleanup_with_exclusions(state, imported, &HashSet::new())
}

fn cleanup_with_exclusions(
    state: &mut Value,
    imported: &[Member<'_>],
    exclusions: &HashSet<Vec<u8>>,
) -> bool {
    let mut changed = false;
    for member in imported {
        if exclusions.contains(&ambiguity_fingerprint(member.key, member.label)) {
            continue;
        }
        let Some(conv) = state["conversations"].get_mut(member.key) else {
            continue;
        };
        let Some(entry) = conv["memberImpressions"].get(member.label) else {
            continue;
        };
        if entry != member.original
            || identified_member(member.key, conv, member.label, entry).as_ref() != Some(&member.id)
        {
            continue;
        }
        let Some(fields) = conv.as_object_mut() else {
            continue;
        };
        if let Some(at) = member.last_seen {
            if fields
                .get("memberLastSeenAt")
                .is_some_and(|v| !v.is_object())
            {
                continue;
            }
            let before = fields.get("memberLastSeenAt").cloned();
            conversation_state::record_member_seen(fields, &member.id, at);
            changed |= fields.get("memberLastSeenAt") != before.as_ref();
        }
        let Some(entries) = fields
            .get_mut("memberImpressions")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        let Some(entry) = entries.get_mut(member.label).and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(remaining) = entry.get_mut("traits").and_then(Value::as_array_mut) else {
            continue;
        };
        if member.traits.is_empty() && !remaining.is_empty() {
            continue;
        }
        remaining.retain(|v| !v.as_str().is_some_and(|t| member.traits.contains(&t)));
        if remaining.is_empty() {
            entry.shift_remove("traits");
            if entry.iter().all(|(k, v)| match k.as_str() {
                "userId" => true, // Revalidated by identified_member.
                "lastSeenAt" => v.as_i64().is_some_and(|at| at > 0),
                "interactionCount" => v.as_u64().is_some(),
                _ => false,
            }) {
                entries.shift_remove(member.label);
            }
        }
        changed = true;
    }
    changed
}

/// Keep restore excluded until the committed SQL rows and the conditional source cleanup agree.
/// Do not hold the social gate across a memory write, nor a SQLite transaction during cleanup.
pub(super) fn import_with_identity(
    context: &RuntimeContext,
    stop: &AtomicBool,
    expected: &InitialStoreIdentity,
) -> Result<(bool, Option<String>), String> {
    let source = conversation_state::read_optional_document(context)?;
    if !has_entries(&source) {
        return Ok((false, None));
    }
    let credentials = crate::harness::store::verbatim::Credentials::load(context)?;
    // Loading registry settings may block. Verify the actual credential again
    // under the social gate before publishing any cleanup.
    let policy = if context.console_authority.is_some() {
        let (policy, _) = conversation_state::PolicyRead::begin(context, std::time::Instant::now(), || {
            context.load_console_proof_config().map_err(|e| (503, e.to_string()))
        }).map_err(|(_, message)| message)?;
        Some(policy)
    } else {
        None
    };
    let context = &context.without_read_retries();
    let _restore = crate::restore::writer_gate_shared(context)?;
    migration_permitted(context, stop)?;
    if source != conversation_state::read_optional_document(context)? {
        return Err("social state changed during legacy memory preflight".into());
    }
    let reader = expected.checked_reader(context)?;
    let initially_absent = reader.is_none();
    let mut exclusions: HashSet<Vec<u8>> = match reader {
        Some(conn) => read_ambiguities_on_conn(&conn)?.into_iter().collect(),
        None => HashSet::new(),
    };
    let (members, new_conflicts) = collect_plan(&source, &exclusions, |t| {
        trait_is_clean(t, credentials.known(), &[], |orig| {
            credentials.mask(orig) == orig
        })
    });
    if members.is_empty() && new_conflicts.is_empty() {
        return Ok((false, None));
    }
    migration_permitted(context, stop)?;
    let writes_traits = members.iter().any(|m| !m.traits.is_empty());
    let mut observed_inc = None;
    if writes_traits || !new_conflicts.is_empty() {
        let mut conn = open_migration_writer(context, initially_absent)?;
        observed_inc = Some(her_memory::db_incarnation(&conn).map_err(|e| e.to_string())?);
        if !new_conflicts.is_empty() {
            migration_permitted(context, stop)?;
            write_ambiguities_on_conn(&mut conn, &new_conflicts)?;
            exclusions.extend(new_conflicts);
        }
        if writes_traits {
            migration_permitted(context, stop)?;
            let migrator = her_memory::MemoryMigrator::new(&conn)
                .map_err(|_| "memory migration unavailable")?;
            for member in &members {
                migration_permitted(context, stop)?;
                if !member.traits.is_empty() {
                    migrator
                        .import_member_traits(member.key, &member.id, &member.traits)
                        .map_err(|_| "legacy member trait import failed")?;
                }
            }
        }
    }
    // Finish lifecycle checks before the nonwaiting publication step. Recheck
    // the selected authority without opening settings under the social gate.
    if members.is_empty() {
        return Ok((writes_traits, observed_inc));
    }
    migration_permitted(context, stop)?;
    let gate = match policy {
        Some(policy) => policy.try_finish(context)
            .map_err(|(_, message)| message)?
            .ok_or("social policy changed during legacy memory import")?,
        None => conversation_state::try_acquire(context).map_err(|(_, message)| message)?,
    };
    let mut latest = conversation_state::read_optional_document(context)?;
    if cleanup_with_exclusions(&mut latest, &members, &exclusions) {
        let bytes = serde_json::to_vec_pretty(&latest).map_err(|_| "cannot encode social state")?;
        check_migration_stop(stop)?;
        context.write_social_once(&gate, &bytes)?;
    }
    Ok((writes_traits, observed_inc))
}

#[cfg(test)]
mod tests {
    use super::super::{
        open_read_only_for_runtime, open_ready_for_runtime, open_store, run_migration_once,
        tests::isolated_fixture,
    };
    use crate::runtime::{RuntimeArea, RuntimeContext};
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn r6_restore_merges_ambiguities_without_upgrading_the_archived_schema() {
        let (_root, context) = isolated_fixture();
        let staged = context.runtime_root().join("staged-memory.db");
        let db = rusqlite::Connection::open(&staged).unwrap();
        db.execute_batch("CREATE TABLE original(value TEXT); INSERT INTO original VALUES('pear');")
            .unwrap();
        drop(db);
        super::merge_ambiguity_fingerprints_in_file(&staged, &[vec![1, 2, 3]]).unwrap();
        let db = rusqlite::Connection::open(&staged).unwrap();
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 0);
        let value: String = db.query_row("SELECT value FROM original", [], |r| r.get(0)).unwrap();
        assert_eq!(value, "pear");
        let count: i64 = db
            .query_row("SELECT count(*) FROM legacy_member_ambiguities", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        db.pragma_update(None, "user_version", her_memory::SCHEMA_VERSION + 1).unwrap();
        drop(db);
        assert!(super::merge_ambiguity_fingerprints_in_file(&staged, &[vec![4]]).is_err());
    }

    fn migrate(context: &RuntimeContext) -> Result<(), String> {
        run_migration_once(context, &AtomicBool::new(false), None).map(|_| ())
    }

    fn save(context: &RuntimeContext, state: &Value) {
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                state.to_string().as_bytes(),
            )
            .unwrap();
    }

    fn rows(context: &RuntimeContext) -> Vec<(String, String, String)> {
        let conn = open_read_only_for_runtime(context).unwrap();
        let mut stmt = conn.prepare(
            "SELECT owner_id, subject, content FROM memory WHERE owner_type='session' AND kind='impression' ORDER BY owner_id, subject, content",
        ).unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn imports_identified_traits_without_a_database_and_keeps_unresolved_values_private() {
        let (_root, context) = isolated_fixture();
        let state = json!({"untouched": 7, "conversations": {
            "group:101": {
                "agentToken": "agent-fixture-secret",
                "memberLastSeenAt": {"1001": 80},
                "memberImpressions": {
                    "1001": {"traits": ["violet", "violet", 7, null, "agent-fixture-secret", "synthetic-memory-fixture-token", ""], "lastSeenAt": 70, "custom": true},
                    "1002": {"traits": ["violet"], "lastSeenAt": 90},
                    "1003": {"userId": "1004", "traits": ["conflicting"]},
                    "1004": {"traits": ["ambiguous"]},
                    "01005": {"traits": ["leading"]},
                    "1006": {"userId": false, "traits": ["malformed"]},
                    "1007": {"traits": "scalar"},
                    "1008": 71,
                    "shared": {"traits": ["unresolved"]},
                    "named": {"userId": "1011", "traits": ["identified"]}
                },
                "recentMessages": [
                    {"sender": "1004", "userId": "1003"},
                    {"sender": "shared", "userId": "1001"},
                    {"sender": "shared", "userId": "1002"}
                ]
            },
            "private:101": {"memberImpressions": {
                "101": {"traits": ["hazelnut"]},
                "102": {"traits": ["foreign"]}
            }},
            "group:0101": {"memberImpressions": {"1001": {"traits": ["other"]}}}
        }});
        save(&context, &state);
        migrate(&context).unwrap();
        assert!(
            super::super::memory_db_exists(&context).unwrap(),
            "pending traits need a memory database"
        );
        let mut expected = state;
        let group = &mut expected["conversations"]["group:101"];
        group["memberLastSeenAt"]["1002"] = json!(90);
        let entries = &mut group["memberImpressions"];
        entries["1001"]["traits"] = json!([
            7,
            null,
            "agent-fixture-secret",
            "synthetic-memory-fixture-token",
            ""
        ]);
        entries.as_object_mut().unwrap().remove("1002");
        entries.as_object_mut().unwrap().remove("named");
        expected["conversations"]["private:101"]["memberImpressions"]
            .as_object_mut()
            .unwrap()
            .remove("101");
        assert_eq!(context.read_social_state().unwrap(), expected);
        let imported = rows(&context);
        assert_eq!(
            imported,
            [
                ("group:101".into(), "1001".into(), "violet".into()),
                ("group:101".into(), "1002".into(), "violet".into()),
                ("group:101".into(), "1011".into(), "identified".into()),
                ("private:101".into(), "101".into(), "hazelnut".into()),
            ]
        );
        let store = open_store(&context, &context.load_config().unwrap()).unwrap();
        let lookup = |key, query| store.for_reader(key).search(query, &[], 20).unwrap();
        assert_eq!(lookup("group:101", "violet").len(), 2);
        assert!(lookup("group:102", "violet").is_empty());
        assert!(lookup("group:101", "hazelnut")
            .iter()
            .all(|hit| hit.owner_id == "group:101" && hit.content != "hazelnut"));
        assert_eq!(lookup("private:101", "hazelnut").len(), 1);
        drop(store);
        migrate(&context).unwrap();
        assert_eq!(rows(&context), imported);
        assert_eq!(context.read_social_state().unwrap(), expected);
    }

    #[test]
    fn completed_migration_retries_failed_social_cleanup_without_resurrecting_forgotten_rows() {
        let (_root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        migrate(&context).unwrap();
        let state = json!({"conversations": {"group:101": {"memberImpressions": {
            "1001": {"traits": ["first", "second"]}, "1002": {"traits": ["first"]}
        }}}});
        save(&context, &state);
        let blocked = context.data_dir().join("locks/social-v2.lock");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(
            migrate(&context).is_err(),
            "the social gate refused cleanup"
        );
        assert_eq!(context.read_social_state().unwrap(), state);
        let imported = rows(&context);
        assert_eq!(imported.len(), 3, "the SQL commit must precede cleanup");
        std::fs::remove_dir(blocked).unwrap();
        let store = open_store(&context, &context.load_config().unwrap()).unwrap();
        let reader = store.for_reader("group:101");
        let id = reader.search("second", &[], 1).unwrap()[0].id;
        assert_eq!(reader.forget(id).unwrap(), Some(true));
        drop(store);
        migrate(&context).unwrap();
        assert_eq!(rows(&context).len(), 2);
        assert!(rows(&context)
            .iter()
            .all(|(_, _, content)| content == "first"));
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"],
            json!({})
        );
    }

    fn pending_cleanup(context: &RuntimeContext) -> Value {
        let source = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["violet"]}
        }}}});
        save(context, &source);
        source
    }

    fn assert_cleanup_resumes(context: &RuntimeContext, source: &Value) {
        assert_eq!(&context.read_social_state().unwrap(), source);
        let committed = rows(context);
        assert_eq!(committed.len(), 1, "the import must already be durable");
        for path in [
            "locks/restore-writers.lock",
            "locks/social-v2.lock",
            "locks/authority.lock",
        ] {
            drop(
                context
                    .open_locked_file(RuntimeArea::Data, path)
                    .expect("cleanup retained a gate"),
            );
        }
        assert!(!std::fs::read_dir(context.data_dir())
            .unwrap()
            .map(Result::unwrap)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".social-v2.json.her-tmp.")));
        migrate(context).unwrap();
        assert_eq!(
            rows(context),
            committed,
            "retry duplicated an imported trait"
        );
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"],
            json!({})
        );
    }

    #[test]
    fn r6_cleanup_must_release_gates_after_one_authority_conflict() {
        use std::{cell::Cell, rc::Rc};

        let (_root, context) = isolated_fixture();
        let source = pending_cleanup(&context);
        let blocker = context
            .open_locked_file(RuntimeArea::Data, "locks/authority.lock")
            .unwrap();
        let observed = Rc::new(Cell::new(false));
        let attempted = Rc::clone(&observed);
        // Disarm on the first actual WouldBlock. A queued retry would now succeed.
        crate::runtime::ON_AUTHORITY_CONTENTION.set(Some(Box::new(move || {
            attempted.set(true);
            drop(blocker);
        })));
        let result = migrate(&context);
        drop(crate::runtime::ON_AUTHORITY_CONTENTION.take());
        assert!(
            observed.get(),
            "migration never encountered the held authority gate"
        );
        assert!(
            result.is_err(),
            "cleanup retried transport authority under social and restore gates"
        );
        assert_cleanup_resumes(&context, &source);
    }

    #[cfg(windows)]
    #[test]
    fn r6_cleanup_does_not_retry_a_failed_replace_under_authority() {
        use std::{cell::Cell, rc::Rc};

        let (_root, context) = isolated_fixture();
        let source = pending_cleanup(&context);
        let count = Rc::new(Cell::new(0));
        let attempts = Rc::clone(&count);
        crate::guarded_file::STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "leaf/replace" {
                    attempts.set(attempts.get() + 1);
                    if attempts.get() == 1 {
                        return Err(std::io::Error::from_raw_os_error(32));
                    }
                }
                Ok(())
            }));
        });
        let result = migrate(&context);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(
            count.get(),
            1,
            "cleanup retried a Windows sharing conflict inside publication"
        );
        assert!(result.is_err());
        assert_cleanup_resumes(&context, &source);
    }

    #[cfg(windows)]
    #[test]
    fn r6_cleanup_defers_a_transient_post_stage_resolution_failure() {
        use std::{cell::Cell, rc::Rc};

        let (_root, context) = isolated_fixture();
        let source = pending_cleanup(&context);
        let staged = Rc::new(Cell::new(false));
        let failed = Rc::new(Cell::new(false));
        let arm = Rc::clone(&staged);
        crate::guarded_file::STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "temp/sync" {
                    arm.set(true);
                }
                Ok(())
            }));
        });
        let signal = Rc::clone(&failed);
        crate::runtime::BEFORE_CANONICALIZE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path| {
                if path.ends_with("social-v2.json") && staged.replace(false) {
                    signal.set(true);
                    return Err(std::io::Error::from_raw_os_error(32));
                }
                Ok(())
            }));
        });
        let result = migrate(&context);
        crate::runtime::BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(failed.get(), "the staged target recheck was not reached");
        assert!(
            result.is_err(),
            "cleanup retried a post-stage resolution while holding gates"
        );
        assert_cleanup_resumes(&context, &source);
    }

    fn browser_cleanup_context(context: &mut RuntimeContext) {
        use crate::console_auth;
        let token = context.effective_console_token(&context.load_config().unwrap());
        let id = [72; 32];
        let port = 3999;
        let last = crate::parity_clock::now_ms();
        console_auth::seed_browser_session(context, port, &token, id, last).unwrap();
        let token_digest = console_auth::credential_digest(&token);
        let session = console_auth::admit_browser(
            context,
            &console_auth::canonical_origin(port),
            Some(token_digest),
            &[id],
            false,
        )
        .unwrap()
        .unwrap();
        context.console_authority = Some(console_auth::ConsoleAuthority::Browser {
            token_digest,
            grant: session.proof,
        });
    }

    #[test]
    fn r6_cleanup_browser_preflight_does_not_hold_social_or_restore_while_waiting() {
        use std::{cell::Cell, rc::Rc};
        let (_root, mut context) = isolated_fixture();
        pending_cleanup(&context);
        browser_cleanup_context(&mut context);
        let blocker = context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock").unwrap();
        let probe = context.clone();
        let contended = Rc::new(Cell::new(false));
        let seen = contended.clone();
        crate::runtime::ON_SETTINGS_CONTENTION.set(Some(Box::new(move || {
            seen.set(true);
            for path in ["locks/restore-writers.lock", "locks/social-v2.lock"] {
                drop(probe.open_locked_file(RuntimeArea::Data, path).unwrap());
            }
            drop(blocker);
        })));
        let result = migrate(&context);
        drop(crate::runtime::ON_SETTINGS_CONTENTION.take());
        result.unwrap();
        assert!(contended.get());
    }

    #[test]
    fn r6_cleanup_browser_preflight_cannot_cross_a_completed_logout() {
        use crate::conversation_state::PolicyRead;
        let (_root, mut context) = isolated_fixture();
        let other = context.clone();
        browser_cleanup_context(&mut context);
        let begin = || {
            PolicyRead::begin(&context, std::time::Instant::now(), || {
                context.load_console_proof_config().map_err(|e| (503, e.to_string()))
            })
        };
        let (policy, _) = begin().unwrap();
        crate::console_auth::auth_logout(&other, context.console_authority.as_ref()).unwrap();
        assert!(policy.try_finish(&context).unwrap().is_none());
        assert!(matches!(begin(), Err((401, _))));
    }

    #[test]
    fn r6_cleanup_browser_reads_settings_before_restore_and_social() {
        use std::{cell::Cell, rc::Rc};

        let (_root, mut context) = isolated_fixture();
        pending_cleanup(&context);
        browser_cleanup_context(&mut context);
        let probe = context.clone();
        let held = Rc::new(Cell::new(false));
        let busy = held.clone();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_| {
                for path in ["locks/restore-writers.lock", "locks/social-v2.lock"] {
                    if probe.open_locked_file(RuntimeArea::Data, path).is_err() {
                        busy.set(true);
                    }
                }
                Ok(())
            }));
        });
        let result = migrate(&context);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        result.unwrap();
        assert!(!held.get(), "browser cleanup opened settings under an outer gate");
    }

    #[test]
    fn r6_cleanup_console_proof_reads_settings_outside_restore_and_social() {
        use std::{cell::Cell, rc::Rc};

        let (_root, mut context) = isolated_fixture();
        pending_cleanup(&context);
        crate::settings::apply(
            &context,
            "memory.inject.relatedTopK",
            &json!(1),
            "fixture",
            "console",
        )
        .unwrap();
        let probe = context.clone();
        let token = context.load_config().unwrap()["consoleToken"]
            .as_str()
            .unwrap()
            .to_owned();
        context.console_authority = Some(crate::console_auth::ConsoleAuthority::Machine {
            token_digest: crate::console_auth::credential_digest(&token),
        });
        let held = Rc::new(Cell::new(false));
        let violation = Rc::clone(&held);
        let reads = Rc::new(Cell::new(0));
        let observed = Rc::clone(&reads);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_| {
                observed.set(observed.get() + 1);
                for path in ["locks/restore-writers.lock", "locks/social-v2.lock"] {
                    if probe.open_locked_file(RuntimeArea::Data, path).is_err() {
                        violation.set(true);
                    }
                }
                Ok(())
            }));
        });
        let result = migrate(&context);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        result.unwrap();
        assert!(
            reads.get() >= 2,
            "both credentials and console proof need fresh reads"
        );
        assert!(
            !held.get(),
            "console proof opened settings under restore or social during cleanup"
        );
        assert_eq!(rows(&context).len(), 1);
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"],
            json!({})
        );
    }

    #[test]
    fn a_busy_social_gate_defers_cleanup_without_queuing_under_restore() {
        let (_root, context) = isolated_fixture();
        let source = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["violet"]}
        }}}});
        save(&context, &source);
        let blocker = crate::conversation_state::acquire(&context).unwrap();
        // The first failed attempt releases the synthetic competing writer. Retrying in
        // place would now succeed, but restore writers must get their gate back first.
        crate::conversation_state::on_gate_contention(move || drop(blocker));
        assert!(
            migrate(&context).is_err(),
            "cleanup queued under the restore gate"
        );
        assert_eq!(context.read_social_state().unwrap(), source);
        assert_eq!(rows(&context).len(), 1);
        migrate(&context).unwrap();
        assert_eq!(rows(&context).len(), 1);
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"],
            json!({})
        );
    }

    #[test]
    fn migration_requires_both_credential_sources_and_keeps_retired_secrets_private() {
        let (_root, context) = isolated_fixture();
        let retired = "af".repeat(24);
        let retained = json!(["concealed", "synthetic-memory-fixture-token", retired]);
        let mut entries = retained.clone();
        entries.as_array_mut().unwrap().push(json!("violet"));
        let state = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":entries}
        }}}});
        save(&context, &state);
        std::fs::write(context.data_dir().join("console-token"), "concealed").unwrap();
        for _ in 0..2 {
            migrate(&context).unwrap();
            assert_eq!(
                rows(&context),
                [("group:101".into(), "1001".into(), "violet".into())]
            );
            assert_eq!(
                context.read_social_state().unwrap()["conversations"]["group:101"]
                    ["memberImpressions"]["1001"]["traits"],
                retained
            );
        }
    }

    #[test]
    fn migration_requires_readable_disk_credentials_even_with_a_configured_token() {
        let (_root, context) = isolated_fixture();
        let state = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["violet"]}
        }}}});
        save(&context, &state);
        std::fs::create_dir(context.data_dir().join("console-token")).unwrap();
        assert!(migrate(&context).is_err());
        assert!(!super::super::memory_db_exists(&context).unwrap());
        assert_eq!(context.read_social_state().unwrap(), state);
    }

    #[test]
    fn migration_remembers_ambiguous_identities_after_recent_messages_expire() {
        let (_root, context) = isolated_fixture();
        let state = json!({"conversations":{"group:101":{
            "memberImpressions":{"1001":{"traits":["safe"]},"1004":{"traits":["ambiguous"]}},
            "recentMessages":[{"sender":"1004","userId":"1003"}]
        }}});
        save(&context, &state);
        migrate(&context).unwrap();
        let mut current = context.read_social_state().unwrap();
        current["conversations"]["group:101"]["recentMessages"] = json!([]);
        save(&context, &current);
        let reopened = RuntimeContext::from_root(context.runtime_root()).unwrap();
        migrate(&reopened).unwrap();
        assert_eq!(
            rows(&reopened),
            [("group:101".into(), "1001".into(), "safe".into())]
        );
        assert_eq!(
            reopened.read_social_state().unwrap()["conversations"]["group:101"]
                ["memberImpressions"]["1004"]["traits"],
            json!(["ambiguous"])
        );
    }

    #[test]
    fn unreadable_credential_inventory_prevents_migration_until_retry() {
        let (_root, context) = isolated_fixture();
        let state = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["safe","concealed"]}
        }}}});
        save(&context, &state);
        let credential = context.runtime_root().join("config/harness-api-key");
        std::fs::create_dir(&credential).unwrap();
        assert!(migrate(&context).is_err());
        assert_eq!(context.read_social_state().unwrap(), state);
        assert!(!super::super::memory_db_exists(&context).unwrap());
        std::fs::remove_dir(&credential).unwrap();
        std::fs::write(credential, b"concealed").unwrap();
        migrate(&context).unwrap();
        assert_eq!(
            rows(&context),
            [("group:101".into(), "1001".into(), "safe".into())]
        );
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:101"]["memberImpressions"]
                ["1001"]["traits"],
            json!(["concealed"])
        );
    }

    #[test]
    fn rotated_secret_fingerprints_keep_the_original_trait_private() {
        use sha2::{Digest, Sha256};
        let mut state = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["safe","prefix concealed suffix"]}
        }}}});
        let original = state.clone();
        let retired = "concealed";
        let hashes = [(retired.len(), format!("{:x}", Sha256::digest(retired)))];
        let entries = super::candidates(&original, &[], &hashes);
        assert_eq!(entries[0].traits, ["safe"]);
        assert!(super::cleanup(&mut state, &entries));
        assert_eq!(
            state["conversations"]["group:101"]["memberImpressions"]["1001"]["traits"],
            json!(["prefix concealed suffix"])
        );
    }

    #[test]
    fn imported_traits_keep_malformed_siblings() {
        let (_root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        migrate(&context).unwrap();
        let mut state = json!({"conversations":{"group:101":{"memberImpressions":{
            "1001":{"traits":["safe"],"lastSeenAt":"bad","interactionCount":null}
        }}}});
        save(&context, &state);
        migrate(&context).unwrap();
        state["conversations"]["group:101"]["memberImpressions"]["1001"]
            .as_object_mut()
            .unwrap()
            .remove("traits");
        assert_eq!(context.read_social_state().unwrap(), state);
    }

    #[test]
    fn imported_traits_keep_unverified_provenance_after_a_completed_migration() {
        let (_root, context) = isolated_fixture();
        drop(open_ready_for_runtime(&context).unwrap());
        migrate(&context).unwrap();
        save(
            &context,
            &json!({"conversations":{"group:101":{"memberImpressions":{
                "1001":{"traits":["safe"]}
            }}}}),
        );
        migrate(&context).unwrap();
        let conn = open_read_only_for_runtime(&context).unwrap();
        assert_eq!(conn.query_row(
            "SELECT count(*) FROM memory m JOIN memory_provenance p ON p.memory_id=m.id
             WHERE m.source='legacy-member-trait' AND p.message_id IS NULL AND p.attributed_to IS NULL",
            [], |row| row.get::<_, i64>(0),
        ).unwrap(), 1);
    }

    #[test]
    fn a_failed_insert_preserves_the_source_and_retry_imports_only_missing_traits() {
        let (_root, context) = isolated_fixture();
        let conn = open_ready_for_runtime(&context).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON memory WHEN new.content='second' BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
        drop(conn);
        let state = json!({"conversations": {"group:101": {"memberImpressions": {
            "1001": {"traits": ["first", "second"]}
        }}}});
        save(&context, &state);
        assert!(migrate(&context).is_err());
        assert_eq!(context.read_social_state().unwrap(), state);
        open_ready_for_runtime(&context)
            .unwrap()
            .execute_batch("DROP TRIGGER fail_second")
            .unwrap();
        migrate(&context).unwrap();
        assert_eq!(rows(&context).len(), 2);
    }

    #[test]
    fn cleanup_rechecks_originals_and_preserves_neighbors_after_an_intervening_edit() {
        let original = json!({"conversations": {"group:101": {"memberImpressions": {
            "1001": {"traits": ["first", "second"]}, "1002": {"traits": ["first"]},
            "1003": {"traits": ["done"], "custom": 7}
        }}}});
        let mut current = original.clone();
        let conv = &mut current["conversations"]["group:101"];
        conv["memberImpressions"]["1001"]["traits"] = json!(["first", "changed"]);
        conv["recentMessages"] = json!([{"sender":"1002", "userId":"1009"}]);
        let mut expected = current.clone();
        expected["conversations"]["group:101"]["memberImpressions"]["1003"] = json!({"custom":7});
        assert!(super::cleanup(
            &mut current,
            &super::candidates(&original, &[], &[])
        ));
        assert_eq!(current, expected);
    }

    #[test]
    fn only_exact_promotions_cover_traits_and_affinity_stays_independent() {
        let (_root, context) = isolated_fixture();
        let conn = open_ready_for_runtime(&context).unwrap();
        conn.execute_batch("
            INSERT INTO person_affinity VALUES('1001','group:101',82,1,3,1,2,3);
            INSERT INTO impression_cards(id, person_id, scope, active_version, updated_at)
                VALUES(1,'1001','group:101',1,1);
            INSERT INTO impression_card_versions(card_id, version, summary, provenance, status, created_at)
                VALUES(1,1,'violet petals' || char(10) || 'covered','inference','active',1);
            INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,source,importance,created_at,archived)
                VALUES('session','group:101','group','impression','1001','archived','fixture',0.5,1,1),
                      ('session','group:101','group','impression','1001','previous','fixture',0.5,1,0);
            INSERT INTO memory_provenance(memory_id,superseded_by)
                SELECT id, 9 FROM memory WHERE content='previous';
        ").unwrap();
        drop(conn);
        save(
            &context,
            &json!({"conversations": {
                "group:101": {"memberImpressions": {
                    "1001": {"traits": ["violet", "covered", "archived", "previous"]},
                    "1002": {"traits": ["covered"]}}},
                "group:102": {"memberImpressions": {"1001": {"traits": ["covered"]}}}
            }}),
        );
        migrate(&context).unwrap();
        let imported = rows(&context);
        assert_eq!(imported.len(), 5, "{imported:?}");
        assert_eq!(
            imported
                .iter()
                .filter(|(_, _, content)| content == "covered")
                .count(),
            2
        );
        assert!(imported.iter().any(|(_, _, content)| content == "violet"));
        let conn = open_read_only_for_runtime(&context).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM person_affinity WHERE score=82 AND pinned=1 AND version=3 AND last_interaction_at=2", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM memory WHERE content='archived' AND archived=1",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn identified_last_seen_is_independent_of_trait_shape_and_does_not_create_memory() {
        let (_root, context) = isolated_fixture();
        let mut state = json!({"conversations":{"group:101":{
            "agentToken":"held-secret",
            "memberLastSeenAt":{"1001":50},
            "memberImpressions":{
                "1001":{"lastSeenAt":42},
                "1002":{"lastSeenAt":71},
                "1003":{"lastSeenAt":83,"traits":"unreadable"},
                "1004":{"lastSeenAt":94,"traits":[null,7,"held-secret"]},
                "1005":{"lastSeenAt":97,"traits":[]},
                "shared":{"lastSeenAt":98,"traits":[]}
            }
        }}});
        save(&context, &state);
        migrate(&context).unwrap();
        let group = &mut state["conversations"]["group:101"];
        group["memberLastSeenAt"] = json!({"1001":50,"1002":71,"1003":83,"1004":94,"1005":97});
        group["memberImpressions"]
            .as_object_mut()
            .unwrap()
            .remove("1005");
        let mut actual = context.read_social_state().unwrap();
        assert_eq!(actual, state);
        assert!(!super::super::memory_db_exists(&context).unwrap());
        let retry = super::candidates(&state, &["held-secret".to_string()], &[]);
        assert!(
            !super::cleanup(&mut actual, &retry),
            "unchanged unresolved data must not trigger a rewrite"
        );
        migrate(&context).unwrap();
        assert!(!super::super::memory_db_exists(&context).unwrap());
        assert_eq!(context.read_social_state().unwrap(), state);
    }

    #[test]
    fn wave_e_ambiguity_persists_without_eligible_traits_and_blocks_last_seen_promotion() {
        let (_root, context) = isolated_fixture();
        // Only a conflicting identity (no eligible traits anywhere in social state).
        let state = json!({"conversations": {"group:101": {
            "memberImpressions": {
                "1004": {"lastSeenAt": 99, "traits": ["ambiguous"]}
            },
            "recentMessages": [{"sender": "1004", "userId": "1003"}]
        }}});
        save(&context, &state);
        migrate(&context).unwrap();
        assert!(
            super::super::memory_db_exists(&context).unwrap(),
            "conflicting ambiguity must persist even with zero eligible traits"
        );
        let fps = super::read_ambiguity_fingerprints(&context).unwrap();
        assert_eq!(fps.len(), 1);
        let conn = open_read_only_for_runtime(&context).unwrap();
        let stored_blob_only: Vec<u8> = conn
            .query_row(
                "SELECT fingerprint FROM legacy_member_ambiguities",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_blob_only.len(), 32);

        // Once recentMessages expires, the excluded label must remain blocked from BOTH
        // trait import and lastSeenAt promotion.
        let after_expire = json!({"conversations": {"group:101": {
            "memberImpressions": {
                "1004": {"lastSeenAt": 120, "traits": ["ambiguous"]}
            },
            "recentMessages": []
        }}});
        save(&context, &after_expire);
        migrate(&context).unwrap();
        assert!(rows(&context).is_empty());
        let doc = context.read_social_state().unwrap();
        assert!(doc["conversations"]["group:101"]["memberLastSeenAt"].is_null());
        assert_eq!(
            doc["conversations"]["group:101"]["memberImpressions"]["1004"]["traits"],
            json!(["ambiguous"])
        );
    }
}
