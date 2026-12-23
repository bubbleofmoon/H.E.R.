// Migration and explicit settings writes through startup, console and runtime readers.
use super::*;

#[test]
fn settings_migration_keeps_unseedable_policy_and_strips_aliases_after_a_private_backup() {
    let (root, context) = settings_fixture("partial settings migration");
    let denied = json!((1..=10_001_u64).collect::<Vec<_>>());
    write_config(&root, |cfg| {
        cfg["allow"] = json!({"groups":null,"group":["7003"],"privates":[" 7001 "],"other":{}});
        cfg["deny"] = json!({"group": denied.clone()});
        cfg["rollout"] = json!({"rustGroups":["group:7004"]});
        cfg["rules"] = json!({"redLines":{"noLeaks":false}});
        cfg["security"] = json!({"requirePasswordLocally":true});
        cfg["harness"] = json!({"apiKey":"legacy-literal"});
        cfg["socialV2"] = json!({"reply":{"wakeQuietMs":4500},"empty":{}});
    });
    let path = root.0.join("config/config.json");
    let original = std::fs::read(&path).unwrap();
    context.migrate_settings_from_config_json().unwrap();
    let raw = stored_config(&root);
    assert_eq!(raw["allow"], json!({"other":{}}), "remove both spellings and preserve untouched empties");
    assert_eq!(raw["socialV2"], json!({"empty":{}}));
    for key in ["ownerQQ", "rules", "security"] {
        assert!(raw.get(key).is_none(), "{key} should have migrated");
    }
    assert_eq!(raw["deny"]["group"], denied);
    assert_eq!(raw["rollout"]["rustGroups"], json!(["group:7004"]));
    assert_eq!(raw["harness"]["apiKey"], "legacy-literal");
    let effective = context.load_config_requiring_settings().unwrap();
    assert_eq!(effective["security"]["requirePasswordLocally"], true);
    assert_eq!(effective["rules"]["redLines"]["noLeaks"], false);
    assert_eq!(effective["allow"]["groups"], json!(["7003"]));
    assert_eq!(effective["deny"]["groups"].as_array().unwrap().len(), 10_001);
    let copy = std::fs::read_dir(root.0.join("config")).unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            path.file_name()?.to_str()?.starts_with("config.json.before-settings-").then_some(path)
        })
        .collect::<Vec<_>>();
    assert_eq!(copy.len(), 1);
    assert_eq!(crate::guarded_fs::read_verified_private_file(
        &copy[0], crate::guarded_fs::AclPolicy::OwnerOnly
    ).unwrap(), original);
    let rows = audit_rows(&root);
    assert!(rows.iter().all(|row| row["source"] == "migration"));
    assert_eq!(rows.len(), 6);
    let bootstrap = std::fs::read(&path).unwrap();
    context.migrate_settings_from_config_json().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), bootstrap);
    assert_eq!(audit_rows(&root), rows);
}

#[test]
fn settings_migration_never_turns_unrepresentable_ids_into_an_open_allow_list() {
    let (root, context) = settings_fixture("legacy id spelling");
    write_config(&root, |cfg| {
        cfg["allow"] = json!({"groups":["07001"],"privates":[7001]});
        cfg["allowAllWhenEmpty"] = json!(true);
        cfg["rollout"] = json!({"rustGroups":["private:7001"]});
    });
    context.migrate_settings_from_config_json().unwrap();
    let effective = context.load_config_requiring_settings().unwrap();
    assert!(!crate::chat::allowed(&effective, "group", "7001"));
    assert!(!crate::chat::allowed(&effective, "group", "7002"));
    assert_eq!(stored_config(&root)["allow"], json!({"groups":["07001"]}));
    assert!(stored_config(&root).get("rollout").is_none());
}

#[test]
fn settings_migration_rejects_unavailable_or_corrupt_policy_instead_of_defaults() {
    for cause in ["parent", "value", "deleted", "store"] {
        let (root, context) = settings_fixture("fail closed after migration");
        crate::settings::apply(&context, "security.requirePasswordLocally", &json!(true), "owner", "console").unwrap();
        context.migrate_settings_from_config_json().unwrap();
        let db = StoreProbe::at(&root.0);
        match cause {
            "parent" => write_config(&root, |cfg| cfg["security"] = json!("invalid")),
            "value" => db.set_value("security.requirePasswordLocally", "null"),
            "deleted" => db.edit("DELETE FROM settings WHERE key='security.requirePasswordLocally'"),
            _ => std::fs::remove_file(db.path()).unwrap(),
        }
        assert!(context.load_config_requiring_settings().is_err(), "accepted {cause}");
    }
}

#[test]
fn settings_migration_recovers_after_the_store_commit_without_a_second_audit_entry() {
    let (root, context) = settings_fixture("settings migration interrupted");
    write_config(&root, |cfg| cfg["socialV2"] = json!({"reply":{"wakeQuietMs":6000}}));
    let config = root.0.join("config/config.json");
    let raw = std::fs::read(&config).unwrap();
    std::fs::write(pre_settings_copy(&root), &raw).unwrap();
    let dir = root.0.join("config");
    let expected = raw.clone();
    let interrupted = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = interrupted.clone();
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(move |phase| {
        if phase == "leaf/replace" {
            if let Some(copy) = std::fs::read_dir(&dir)?.map(|item| item.unwrap().path())
                .find(|path| path.file_name().unwrap().to_string_lossy().starts_with("config.json.before-settings-"))
            {
                assert_eq!(crate::guarded_fs::read_verified_private_file(
                    &copy, crate::guarded_fs::AclPolicy::OwnerOnly).unwrap(), expected);
                observed.set(true);
                return Err(std::io::Error::other("fixture interrupted bootstrap replacement"));
            }
        }
        Ok(())
    })));
    let result = context.migrate_settings_from_config_json();
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert!(interrupted.get() && result.is_err(), "expected interruption after private backup");
    assert_eq!(std::fs::read(&config).unwrap(), raw);
    assert_eq!(std::fs::read(pre_settings_copy(&root)).unwrap(), raw);
    let rows = audit_rows(&root);
    assert_eq!(rows.iter().filter(|row| row["key"] == QUIET_KEY).count(), 1);
    assert_eq!(StoreProbe::at(&root.0).value(QUIET_KEY).as_deref(), Some("6000"));
    context.migrate_settings_from_config_json().unwrap();
    assert_eq!(next_use_quiet(&context), Some(6000));
    assert!(stored_config(&root).get("socialV2").is_none());
    assert!(!pre_settings_copy(&root).exists());
    assert_eq!(audit_rows(&root), rows);
}

#[test]
fn settings_first_write_seeds_the_store_from_config_json_once() {
    let (root, context) = settings_fixture("settings seed");
    write_config(&root, |config| config["socialV2"] = json!({"enabled": true, "reply": {"wakeQuietMs": 7000}}));
    let original = std::fs::read(root.0.join("config/config.json")).unwrap();
    assert_eq!(next_use_quiet(&context), Some(7000), "before the store exists the file's value is read");
    assert!(!settings_db(&root).exists() && !pre_settings_copy(&root).exists());

    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"ok": true, "setting": QUIET_KEY, "value": 4500, "revision": 2, "changed": true}));
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "one migration row, then the change: {rows:?}");
    assert_eq!(rows[0]["actor"], "system");
    assert_eq!(rows[0]["source"], "migration");
    assert_eq!(rows[0]["scope"], "global");
    assert_eq!(rows[0]["key"], QUIET_KEY);
    assert_eq!((rows[0]["old"].clone(), rows[0]["new"].clone()), (Value::Null, json!("7000")));
    assert_eq!(rows[1]["source"], "console");
    assert_eq!((rows[1]["old"].clone(), rows[1]["new"].clone()), (json!("7000"), json!("4500")));
    assert_ne!(rows[0]["request"], rows[1]["request"]);
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), original, "explicit writes leave config.json untouched");
    assert_eq!(stored_config(&root)["socialV2"], json!({"enabled": true, "reply": {"wakeQuietMs": 7000}}));
    let version = StoreProbe::at(&root.0).user_version();
    assert_eq!(version, 1, "seeding keeps schema version 1, which the previous release opens");

    // A restart: a fresh context over the same root never seeds again, even when the file holds another value.
    let context = RuntimeContext::from_root(&root.0).unwrap();
    write_config(&root, |config| config["socialV2"]["reply"]["wakeQuietMs"] = json!(9000));
    let (status, body) = set_quiet(&context, json!(5000));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 3);
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 3, "no second migration row: {rows:?}");
    assert_eq!((rows[2]["old"].clone(), rows[2]["new"].clone()), (json!("4500"), json!("5000")));
    assert_eq!(file_quiet(&root), Some(9000), "the file is not rewritten");
    assert_eq!(next_use_quiet(&context), Some(5000));
}

#[test]
fn settings_seeding_copies_only_values_the_registry_accepts() {
    for (file_value, seeded) in [
        (json!(1), true),
        (json!(30000), true),
        (json!(0), false),
        (json!(30001), false),
        (json!("7000"), false),
        (json!(7000.5), false),
        (Value::Null, false),
    ] {
        let (root, context) = settings_fixture("settings seed bounds");
        write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": file_value.clone()}}));
        let (status, body) = set_quiet(&context, json!(4500));
        assert_eq!(status, 200, "{file_value}: {body}");
        let migrated: Vec<Value> = audit_rows(&root).into_iter().filter(|row| row["source"] == "migration").collect();
        if seeded {
            assert_eq!(migrated.len(), 1, "{file_value}: {migrated:?}");
            assert_eq!(migrated[0]["new"], json!(file_value.to_string()), "{file_value}");
            assert_eq!(body["revision"], 2, "{file_value}");
        } else {
            assert!(migrated.is_empty(), "{file_value} is not copied: {migrated:?}");
            assert_eq!(body["revision"], 1, "{file_value}");
        }
        assert_eq!(stored_config(&root)["socialV2"]["reply"]["wakeQuietMs"], file_value);
        assert_eq!(next_use_quiet(&context), Some(4500));
    }
}

#[test]
fn settings_a_set_to_the_seeded_value_keeps_the_migration_and_changes_nothing() {
    let (root, context) = settings_fixture("settings seed same");
    write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": 7000}}));
    let (status, body) = set_quiet(&context, json!(7000));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"ok": true, "setting": QUIET_KEY, "value": 7000, "revision": 1, "changed": false}));
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["source"], "migration");
    assert_eq!(quiet_view(&context)["stored"], 7000, "the migration commits although the value did not change");
}

#[test]
fn settings_a_store_cut_off_before_its_first_change_is_seeded_by_the_next_write() {
    // A crash after the schema commit and before the first change leaves a version-1 store with no value.
    let (root, context) = settings_fixture("settings seed cut off");
    write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": 7000}}));
    let original = std::fs::read(root.0.join("config/config.json")).unwrap();
    crate::settings::create_store(&context).unwrap();
    assert!(settings_db(&root).is_file());
    assert!(audit_rows(&root).is_empty());
    assert_eq!(quiet_view(&context)["stored"], Value::Null);
    assert_eq!(next_use_quiet(&context), Some(7000));
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0]["source"].clone(), rows[0]["new"].clone()), (json!("migration"), json!("7000")));
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), original);
}

#[test]
fn settings_startup_is_a_noop_without_registry_members() {
    let (root, context) = settings_fixture("bootstrap only");
    write_config(&root, |cfg| *cfg = json!({"consoleToken":"test","harness":{"apiKey":"compat"}}));
    let path = root.0.join("config/config.json");
    let original = std::fs::read(&path).unwrap();
    let lock = root.0.join("data/locks/social-v2.lock");
    assert!(!lock.exists());
    context.migrate_settings_from_config_json().unwrap();
    assert!(!lock.exists(), "a no-op must not create a lock");
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!settings_db(&root).exists());
    assert!(!pre_settings_copy(&root).exists());
    std::fs::write(pre_settings_copy(&root), &original).unwrap();
    context.migrate_settings_from_config_json().unwrap();
    assert!(!pre_settings_copy(&root).exists());
    assert!(!settings_db(&root).exists());
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn settings_config_must_be_readable_before_seeding() {
    let (root, context) = settings_fixture("settings config unreadable");
    std::fs::write(root.0.join("config/config.json"), b"{not json").unwrap();
    let applied = crate::settings::apply(&context, QUIET_KEY, &json!(4500), "administrator", "console");
    assert_eq!(applied.err(), Some((503, "runtime config is unavailable".to_string())));
    assert!(!settings_db(&root).exists());
}

#[test]
fn settings_undo_to_absence_removes_legacy_alias_and_canonical_pointer_atomically() {
    let (root, context) = settings_fixture("undo unseeded access");
    write_config(&root, |cfg| {
        cfg["allow"].as_object_mut().unwrap().remove("groups");
    });
    let (status, reply) = post(&context, "/api/settings/set", json!({
        "setting":"allow.groups","value":[7002],"confirm":true
    }));
    assert_eq!(status, 200, "{reply}");
    let (entries, _) = history_page(&context, "?setting=allow.groups");
    let entry = entries[0]["entry"].as_i64().unwrap();
    write_config(&root, |cfg| {
        cfg["allow"]["group"] = json!([7003]);
        cfg["allow"]["groups"] = json!([7004]);
    });
    let before = stored_config(&root);
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(|phase| {
        if phase == "leaf/replace" {
            Err(std::io::Error::other("fixture refused config replacement"))
        } else {
            Ok(())
        }
    })));
    let result = crate::settings::undo(&context, entry, "administrator", None, &|_| Ok(()));
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert_eq!(result.err().unwrap().0, 503);
    assert_eq!(stored_config(&root), before);
    assert_eq!(setting_view(&context, "allow.groups")["stored"], json!([7002]));
    let (status, reply) = post(&context, "/api/settings/undo", json!({"entry":entry, "confirm":true}));
    assert_eq!(status, 200, "{reply}");
    let after = stored_config(&root);
    assert!(after.pointer("/allow/groups").is_none() && after.pointer("/allow/group").is_none());
    assert!(!crate::chat::allowed(&context.load_config().unwrap(), "group", "7003"));
}

#[test]
fn settings_concurrent_console_sets_leave_bootstrap_unchanged() {
    let (root, context) = settings_fixture("settings concurrent writes");
    for round in 0..5 {
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| set_quiet(&context, json!(1000 + round)));
            let second = scope.spawn(|| set_quiet(&context, json!(2000 + round)));
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!((first.0, second.0), (200, 200), "{first:?} {second:?}");
        let stored = quiet_view(&context)["stored"].as_i64();
        assert!(stored.is_some(), "round {round}");
        assert_eq!(next_use_quiet(&context), stored, "round {round}");
        assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    }
    assert_eq!(audit_rows(&root).len(), 10);
}

#[test]
fn settings_every_writer_closes_the_store_without_sidecars() {
    let (root, context) = chat_fixture("settings writers leave no sidecar");
    write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": 9000}}));
    let no_sidecars = |writer: &str| {
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!root.0.join(format!("data/settings.db{suffix}")).exists(), "{writer} left settings.db{suffix}");
        }
    };
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    no_sidecars("a set that seeds");
    let (status, body) = post(&context, "/api/settings/reset", json!({"setting": QUIET_KEY}));
    assert_eq!(status, 200, "{body}");
    no_sidecars("a reset");
    // The history read is a reader; the undo's own close comes after it.
    let (entries, _) = history_page(&context, "");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "{body}");
    no_sidecars("an undo");
    assert_eq!(chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 6000})).unwrap()["value"], 6000);
    no_sidecars("a chat set");
    assert_eq!(file_quiet(&root), Some(9000), "writes leave legacy values alone");
}

#[test]
fn settings_migration_tracks_policy_already_in_an_older_store() {
    let (root, context) = settings_fixture("stored policy without a file member");
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    let store = StoreProbe::at(&root.0);
    store.insert_value("security.requirePasswordLocally", "true");
    context.migrate_settings_from_config_json().unwrap();
    assert!(crate::console_auth::require_password_locally(&context.load_config().unwrap()));
    store.edit("DELETE FROM settings WHERE key='security.requirePasswordLocally'");
    assert!(context.load_config().is_err());
}

#[test]
fn settings_migration_diagnoses_invalid_bootstrap_policy_and_rejects_unsafe_archives() {
    for security in [json!(true), json!({"requirePasswordLocally":"invalid"})] {
        let (root, context) = settings_fixture("invalid bootstrap policy");
        write_config(&root, |doc| doc["security"] = security);
        assert!(context.load_config().is_err());
        let (status, body) = admin_request(&context, "GET", "/api/settings", None);
        assert_eq!(status, 200, "{body}");
        assert!(body["storeError"].is_string(), "missing policy diagnostic");
        assert!(crate::backup::validate_archive_config(&root.0, stored_config(&root), &[]).is_err());
    }
}

#[test]
fn settings_migration_rejects_a_page_edit_blocking_the_effective_quota_before_commit() {
    let (root, context) = settings_fixture("effective quota");
    write_config(&root, |doc| doc["socialV2"] = json!({"quotaBackoff":{"dailyTokensCap":100}}));
    context.migrate_settings_from_config_json().unwrap();
    let before = stored_config(&root);
    let rows = audit_rows(&root);
    let (status, reply) = post(&context, "/api/socialV2/config", json!({"quotaBackoff":false,"reply":{"wakeQuietMs":4500}}));
    assert_eq!(status, 400, "{reply}");
    assert_eq!(stored_config(&root), before);
    assert_eq!(audit_rows(&root), rows);
    assert_eq!(context.load_config().unwrap()["socialV2"]["quotaBackoff"]["dailyTokensCap"], 100);
}

#[test]
fn settings_migration_protects_unbound_database_only_policy_once_without_touching_bootstrap() {
    for cause in ["legacy", "interrupted", "unseedable"] {
        let (root, context) = settings_fixture("database-only legacy policy");
        write_config(&root, |doc| {
            *doc = json!({"consoleToken":"fixture-settings-token-abcdefghij"});
            if cause == "unseedable" {
                doc["allow"] = json!({"groups":["07001"]});
            }
        });
        let path = root.0.join("config/config.json");
        let raw = std::fs::read(&path).unwrap();
        if cause == "interrupted" {
            std::fs::write(pre_settings_copy(&root), &raw).unwrap();
        }
        crate::settings::create_store(&context).unwrap();
        let store = StoreProbe::at(&root.0);
        store.insert_value("security.requirePasswordLocally", "true");
        context.migrate_settings_from_config_json().unwrap();
        let binding = root.0.join("data").join(crate::settings::POLICY_BINDING);
        assert!(binding.exists(), "no durable protection for {cause}");
        let proof = std::fs::read(&binding).unwrap();
        let saved = std::fs::read(settings_db(&root)).unwrap();
        context.migrate_settings_from_config_json().unwrap();
        assert_eq!(std::fs::read(&binding).unwrap(), proof);
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        assert_eq!(std::fs::read(settings_db(&root)).unwrap(), saved);
        assert!(!pre_settings_copy(&root).exists());
        assert!(audit_rows(&root).is_empty(), "adoption is not a change of value");
        assert!(crate::console_auth::require_password_locally(&context.load_config().unwrap()));
        if cause == "legacy" {
            store.edit("DELETE FROM settings WHERE key='security.requirePasswordLocally'");
        } else {
            std::fs::remove_file(settings_db(&root)).unwrap();
        }
        assert!(context.load_config().is_err(), "{cause}");
    }
    // An unrelated, pre-existing store remains optional and untouched.
    let (root, context) = settings_fixture("nonpolicy legacy");
    write_config(&root, |doc| *doc = json!({"consoleToken":"fixture-settings-token-abcdefghij"}));
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    let before = std::fs::read(settings_db(&root)).unwrap();
    context.migrate_settings_from_config_json().unwrap();
    assert!(!root.0.join("data").join(crate::settings::POLICY_BINDING).exists());
    assert_eq!(std::fs::read(settings_db(&root)).unwrap(), before);
}

#[test]
fn settings_audit_accepts_a_bootstrap_time_shadowed_by_a_valid_schedule() {
    let (root, context) = settings_fixture("shadowed setting on undo");
    assert_eq!(post(&context, "/api/settings/set", json!({"setting":"backup.time","value":"06:30"})).0, 200);
    write_config(&root, |doc| doc["backup"] = json!({"time":"99:99"}));
    let (status, body) = post(&context, "/api/socialV2/config", json!({"initialPromptMaxChars":4500}));
    assert_eq!(status, 200, "{body}");
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let entry = recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap();
    let (status, reply) = post(&context, "/api/audit/undo", json!({"id":entry["id"],"confirm":true}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(context.load_config().unwrap()["backup"]["time"], "06:30");
    assert_eq!(stored_config(&root)["backup"]["time"], "99:99");
}

#[test]
fn settings_ordinary_undo_never_binds_a_store_without_policy() {
    let (root, context) = settings_fixture("ordinary settings undo");
    write_config(&root, |doc| *doc = json!({"consoleToken":"fixture-settings-token-abcdefghij"}));
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    // A legacy list added after this write belongs to startup migration, never to an undo.
    write_config(&root, |doc| doc["rollout"] = json!({"rustGroups":[]}));
    let before = std::fs::read(settings_db(&root)).unwrap();
    let refused = crate::settings::undo(&context, 99, "administrator", None, &|_| Ok(()));
    assert_eq!(refused.err().unwrap().0, 404);
    let marker = root.0.join("data").join(crate::settings::POLICY_BINDING);
    assert!(!marker.exists(), "a refused undo created a binding");
    assert_eq!(std::fs::read(settings_db(&root)).unwrap(), before);
    let entry = history_page(&context, "").0[0]["entry"].as_i64().unwrap();
    crate::settings::undo(&context, entry, "administrator", None, &|_| Ok(())).unwrap();
    assert!(!marker.exists());
    assert_eq!(audit_rows(&root).len(), 2, "an undo must not seed unrelated settings");
}

#[test]
fn settings_first_schema_commit_cannot_mix_a_fresh_version_with_new_tables() {
    let (root, context) = chat_fixture("concurrent settings schema");
    StoreProbe::at(&root.0).build_wal("PRAGMA user_version=0;", false);
    let writer = context.clone();
    crate::settings::BEFORE_FRESH_SCHEMA_CHECK.set(Some(Box::new(move || {
        let (status, reply) = set_quiet(&writer, json!(5000));
        assert_eq!(status, 200, "{reply}");
    })));
    let reply = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 4000})).unwrap();
    assert_eq!(reply["changed"], true);
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["old"], rows[0]["new"]);
    assert_eq!(next_use_quiet(&context), Some(4000));
}

#[test]
fn settings_first_schema_policy_publication_revokes_unbound_memory_write() {
    let (root, context) = chat_fixture("concurrent memory policy schema");
    StoreProbe::at(&root.0).build_wal("PRAGMA user_version=0;", false);
    let writer = context.clone();
    crate::settings::BEFORE_FRESH_SCHEMA_CHECK.set(Some(Box::new(move || {
        let (status, reply) = post(
            &writer,
            "/api/settings/set",
            json!({"setting":"memory.learning.mode","value":"disabled"}),
        );
        assert_eq!(status, 200, "{reply}");
    })));
    let (status, reason) = crate::memory_actions::tool_action_with_status(
        &context,
        "write",
        &owner_chat_args(json!({"kind":"event","content":"synthetic memory item"})),
    )
    .unwrap_err();
    assert_eq!(status, 403, "{reason}");
    assert_eq!(reason, "此会话已停用长期记忆写入");
    assert!(!root.0.join("data/memory.db").exists());
}

#[test]
fn scoped_memory_learning_preflight_rechecks_temporary_revocation_before_dispatch() {
    let (root, context) = chat_fixture("scoped memory preflight revoke");
    let route = "/api/settings/conversation/set";
    let update = |value| json!({"conversation": OWNER_CHAT, "setting":"conversation.temporary", "value":value});
    let (status, reply) = post(&context, route, update(false));
    assert_eq!(status, 200, "{reply}");

    let writer = context.clone();
    crate::memory_actions::AFTER_SCOPED_LEARNING_READ.set(Some(Box::new(move || {
        // The scoped settings reader has taken neither gate. Probe the
        // existing locks without clearing the optimistic policy marker.
        let restore = writer
            .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
            .expect("scoped lookup held restore protection");
        let social = writer
            .open_locked_file(RuntimeArea::Data, crate::conversation_state::SOCIAL_STATE_GATE)
            .expect("scoped lookup held the social gate");
        drop(social);
        drop(restore);

        let (status, reply) = post(&writer, route, update(true));
        assert_eq!(status, 200, "{reply}");
    })));

    let cfg = context.load_config().unwrap();
    let headers = std::collections::HashMap::from([
        ("x-agent-token".into(), OWNER_CHAT_TOKEN.into()),
        ("x-agent-call".into(), "fixture".into()),
    ]);
    let query = std::collections::HashMap::from([("key".into(), "group:101".into())]);
    let body = json!({"key":format!(" {OWNER_CHAT} "), "kind":"event", "content":"synthetic memory item"});
    let (status, reason) =
        crate::memory_actions::handle("write", &headers, &query, &body.to_string(), &cfg, &context)
            .unwrap_err();
    assert_eq!(status, 403, "{reason}");
    assert_eq!(reason, "此会话已停用长期记忆写入");
    // Canonical settings lookup cannot authorize another token spelling.
    let mut alias = body;
    alias["key"] = json!("private:07001");
    let (status, reason) = crate::memory_actions::handle(
        "write", &headers, &query, &alias.to_string(), &cfg, &context,
    ).unwrap_err();
    assert_eq!(status, 403);
    assert!(reason.contains("令牌校验失败"));
    assert!(crate::memory_actions::AFTER_SCOPED_LEARNING_READ.take().is_none());
    assert!(!root.0.join("data/memory.db").exists());
}

#[test]
fn settings_migration_does_not_import_embedded_bootstrap_credentials_into_audit() {
    let (root, context) = settings_fixture("settings bootstrap credential redaction");
    let token = "fixture-gateway-key";
    let search = "fixture-search-key";
    write_config(&root, |doc| {
        doc["gateway"] = json!({"kind":"onebot11","accessToken":token});
        doc["webSearch"] = json!({"apiKeys":{"tavily":[search]}});
        doc["harness"] = json!({
            "apiBaseUrl":format!("https://example.invalid/{token}"),
            "routes":[{"id":"main","model":format!("model-{token}")}]
        });
        doc["prompts"] = json!({"behaviour":{"notAClerk":format!("prompt {search}")}});
        doc["backup"] = json!({"time":"06:30"});
    });
    context.migrate_settings_from_config_json().unwrap();
    let raw = stored_config(&root);
    assert!(raw.pointer("/backup/time").is_none());
    write_config(&root, |doc| {
        // An older file can return after a restore or interrupted bootstrap replacement.
        doc["harness"]["apiBaseUrl"] = json!(format!("https://example.invalid/{token}"));
        doc["gateway"]["accessToken"] = json!("replacement");
        doc["webSearch"]["apiKeys"]["tavily"] = json!([]);
    });
    context.migrate_settings_from_config_json().unwrap();
    let history = json!(history_page(&context, "").0).to_string();
    let audit = json!(audit_rows(&root)).to_string();
    for secret in [token, search] {
        assert!(!history.contains(secret), "history exposed a bootstrap credential");
        assert!(!audit.contains(secret), "a migration audit row recorded a bootstrap credential");
    }
    assert!(raw.pointer("/harness/apiBaseUrl").is_none());
    assert!(stored_config(&root).pointer("/harness/apiBaseUrl").is_none(), "a retried import revived a credential");
    assert!(raw.pointer("/harness/routes").is_some());
    assert!(raw.pointer("/prompts/behaviour/notAClerk").is_some());
}

#[test]
fn settings_migration_checks_bootstrap_credentials_before_endpoint_normalization() {
    let (root, context) = settings_fixture("migration strips credential-bearing endpoint");
    let token = "fixture-gateway-ws-key/";
    let default = context.dependency_url("model").unwrap();
    write_config(&root, |doc| {
        doc["gateway"] = json!({"kind":"onebot11","wsAccessToken":token});
        doc["harness"] = json!({"apiBaseUrl":format!("https://example.invalid/{token}")});
    });
    context.migrate_settings_from_config_json().unwrap();
    assert!(stored_config(&root).pointer("/harness/apiBaseUrl").is_none());
    assert!(history_page(&context, "?setting=harness.apiBaseUrl").0.is_empty());
    assert!(!json!(audit_rows(&root)).to_string().contains(token.trim_end_matches('/')));
    let endpoint = crate::settings::resolve_model_endpoint_and_key(&context).unwrap();
    assert_eq!(endpoint.effective_endpoint.as_deref(), Some(default.trim_end_matches('/')));
}

#[test]
fn settings_migration_fences_retained_text_before_and_after_token_rotation() {
    let (root, context) = settings_fixture("migration protects rejected credentials");
    let token = "fixture-gateway-key";
    let search = "fixture-search-key";
    std::fs::write(root.0.join("config/harness-api-key"), "fixture-model-key").unwrap();
    write_config(&root, |doc| {
        doc["gateway"] = json!({"kind":"onebot11","accessToken":token});
        doc["webSearch"] = json!({"apiKeys":{"deepseek":[search]}});
        doc["harness"] = json!({"routes":[{"id":"main","model":format!("model-{token}"),"retry429":"bad"}]});
        doc["prompts"] = json!({"behaviour":{"notAClerk":format!("prompt {search}")}});
    });
    for rotated in [false, true] {
        if rotated {
            write_config(&root, |doc| {
                doc["gateway"]["accessToken"] = json!("replacement");
                doc["webSearch"]["apiKeys"]["deepseek"] = json!([]);
                doc["harness"]["routes"][0]["retry429"] = json!(true);
            });
        }
        context.migrate_settings_from_config_json().unwrap();
        let cfg = context.load_config().unwrap();
        let text = crate::prompt_text::model_text(&context, &cfg, "prompt.notAClerk");
        assert!(!text.contains(search), "a retained prompt exposed the search key");
        assert!(!setting_view(&context, "prompt.notAClerk").to_string().contains(search));
        assert!(!setting_view(&context, "harness.routes").to_string().contains(token));
        assert!(!json!(audit_rows(&root)).to_string().contains(token));
        if rotated {
            let result = crate::harness::ModelRoute::from_runtime(&context, &cfg);
            assert!(matches!(result, Err(error) if error.contains("credential")));
        }
    }
}

#[test]
fn settings_migration_protects_restored_file_text_after_an_undo_and_rotation() {
    let (root, context) = settings_fixture("legacy prompt after undo");
    let key = "prompt.notAClerk";
    let token = "fixture-old-gateway-key";
    let (status, reply) = post(&context, "/api/settings/set", json!({"setting":key,"value":"Safe text"}));
    assert_eq!(status, 200, "{reply}");
    let entry = history_page(&context, "?setting=prompt.notAClerk").0[0]["entry"].clone();
    assert_eq!(post(&context, "/api/settings/undo", json!({"entry":entry})).0, 200);
    write_config(&root, |doc| {
        doc["gateway"] = json!({"accessToken":token});
        doc["prompts"] = json!({"behaviour":{"notAClerk":format!("restored {token}")}});
    });
    context.migrate_settings_from_config_json().unwrap();
    write_config(&root, |doc| doc["gateway"]["accessToken"] = json!("new-credential"));
    context.migrate_settings_from_config_json().unwrap();
    let cfg = context.load_config().unwrap();
    assert!(!crate::prompt_text::text(&cfg, key).contains(token), "playbook baseline exposed a credential");
    assert!(!crate::prompt_text::model_text(&context, &cfg, key).contains(token));
    assert!(!setting_view(&context, key).to_string().contains(token));
    assert!(stored_config(&root).pointer("/prompts/behaviour/notAClerk").is_some());
}

#[test]
fn settings_migration_protects_model_names_and_route_ids_on_every_projection() {
    let (root, context) = settings_fixture("retained model ids after rotation");
    let token = "fixture-model-token";
    let id = format!("id-{token}");
    let model = format!("model-{token}");
    write_config(&root, |doc| {
        doc["gateway"] = json!({"accessToken":token});
        doc["harness"] = json!({
            "model":model, "routes":[{"id":id,"model":"safe-model"}],
            "firstRoute":id, "decision":{"route":id}
        });
        doc["webSearch"] = json!({"model":model});
        doc["memory"] = json!({"digest":{"model":model}});
    });
    for rotated in [false, true] {
        if rotated {
            write_config(&root, |doc| doc["gateway"]["accessToken"] = json!("new-credential"));
        }
        context.migrate_settings_from_config_json().unwrap();
        let cfg = context.load_config().unwrap();
        let (status, settings) = admin_request(&context, "GET", "/api/settings", None);
        assert_eq!(status, 200);
        assert!(!settings.to_string().contains(token), "a setting exposed a credential");
        for path in ["/webSearch/model", "/memory/digest/model", "/harness/model", "/harness/firstRoute", "/harness/decision/route"] {
            assert!(!cfg.pointer(path).is_some_and(|v| v.to_string().contains(token)), "{path} uses the credential");
        }
        let report = crate::harness::route_health::report(&context, &cfg).unwrap();
        assert!(!report.to_string().contains(token), "health exposed a credential");
    }
}
