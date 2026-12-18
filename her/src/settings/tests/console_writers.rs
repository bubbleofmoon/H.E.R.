// The console's writers of `config.json` with registry settings: its one write path, its configuration pages (#177),
// the audit undo of a whole file, and the gate order of every writer of the store.
use super::*;

#[test]
fn audit_undo_keeps_the_current_value_of_every_registry_setting() {
    // A whole-file audit undo restores `config.json`, but registry settings change and undo through the store only.
    let (root, context) = settings_fixture("settings audit undo");
    let config_post = |body: Value| {
        let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
        assert_eq!(status, 200, "{reply}");
    };
    let latest_config_entry = || {
        let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
        assert_eq!(status, 200, "{recent}");
        recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap()["id"]
            .clone()
    };
    let file = || stored_config(&root);
    config_post(json!({"reply": {"wakeQuietMs": 7000}, "initialPromptMaxChars": 4000}));
    config_post(json!({"reply": {"wakeQuietMs": 8000}, "initialPromptMaxChars": 5000}));
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": latest_config_entry()})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["settingsKept"], json!([]), "neither file contains the live setting");
    assert_eq!(file()["socialV2"]["initialPromptMaxChars"], 4000, "other members are restored");
    assert!(file().pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(next_use_quiet(&context), Some(8000), "the registry setting keeps its current value");
    // An independent setting change also survives an undo of the page's bootstrap edit.
    config_post(json!({"reply": {}, "initialPromptMaxChars": 6000}));
    assert!(file().pointer("/socialV2/reply/wakeQuietMs").is_none());
    let (status, body) = set_quiet(&context, json!(9000));
    assert_eq!(status, 200, "{body}");
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": latest_config_entry()})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["settingsKept"], json!([]), "{reply}");
    assert_eq!(next_use_quiet(&context), Some(9000), "the registry setting keeps its current value");
    assert_eq!(file()["socialV2"]["initialPromptMaxChars"], 4000, "other members are restored");
    // An undo whose backup holds the current registry values keeps nothing.
    config_post(json!({"initialPromptMaxChars": 6000}));
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": latest_config_entry()})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["settingsKept"], json!([]), "{reply}");
    assert_eq!(file()["socialV2"]["initialPromptMaxChars"], 4000);
}

#[test]
fn audit_undo_refuses_a_backup_that_cannot_hold_a_current_registry_value() {
    // A backup whose `reply` is not an object cannot hold `reply.wakeQuietMs`: the undo refuses and writes nothing,
    // instead of reporting a kept value that the restored file lacks.
    let (root, context) = settings_fixture("settings audit undo scalar");
    // A legacy file can contain a scalar even though the configuration page now preserves the reply object.
    write_config(&root, |config| config["socialV2"] = json!({"reply": false}));
    let (status, reply) = post(&context, "/api/socialV2/config", json!({"reply": {"wakeQuietMs": 8000}}));
    assert_eq!(status, 200, "{reply}");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(next_use_quiet(&context), Some(8000));
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let latest = recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap()
        ["id"]
        .clone();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": latest})));
    assert_eq!(status, 409, "{reply}");
    assert_eq!(reply["error"], "the backup cannot keep the current value of reply.wakeQuietMs; nothing was undone");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "a refused undo writes nothing");
}

#[test]
fn settings_config_writers_leave_live_settings_in_the_store() {
    let (root, context) = settings_fixture("settings config writer");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let mut edited = stored_config(&root);
    edited["socialV2"] = json!({"enabled": true});
    edited["dsh"]["model"] = json!("fixture-model-edited");
    let written = crate::config_tx::write_selected_config_text(
        &context,
        &serde_json::to_string_pretty(&edited).unwrap(),
    );
    assert!(written.is_ok(), "{written:?}");
    let file = stored_config(&root);
    assert_eq!(
        file["socialV2"],
        json!({"enabled": true}),
        "a writer without the member leaves it absent"
    );
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(file["dsh"]["model"], "fixture-model-edited", "the writer's own change is kept");
    // #177: a writer that changes the member in the file itself is refused and writes nothing.
    edited["socialV2"] = json!({"enabled": true, "reply": {"wakeQuietMs": 9000}});
    edited["dsh"]["model"] = json!("fixture-model-other");
    let written = crate::config_tx::write_selected_config_text(
        &context,
        &serde_json::to_string_pretty(&edited).unwrap(),
    );
    assert_eq!(written, Err("reply.wakeQuietMs changes only through the settings store".to_string()));
    assert_eq!(stored_config(&root), file, "nothing is written");
}

#[test]
fn settings_migration_console_rejects_access_aliases_before_writing() {
    let (root, context) = settings_fixture("settings alias guard");
    let before = stored_config(&root);
    for (section, alias, key) in [
        ("allow", "group", "allow.groups"),
        ("allow", "privates", "allow.private"),
        ("deny", "group", "deny.groups"),
        ("deny", "privates", "deny.private"),
    ] {
        let mut edited = before.clone();
        edited[section][alias] = json!([7003]);
        let written = crate::config_tx::write_selected_config_text(&context, &edited.to_string());
        assert_eq!(written, Err(format!("{key} changes only through the settings store")));
        assert_eq!(stored_config(&root), before);
    }
}

#[test]
fn settings_migration_backup_edits_keep_the_effective_time_out_of_the_file() {
    let (root, context) = settings_fixture("settings backup bootstrap");
    let (status, reply) = post(&context, "/api/backups/settings", json!({"time": "06:30", "keepDays": 9}));
    assert_eq!(status, 200, "{reply}");
    let stored = stored_config(&root);
    assert_eq!(stored["backup"]["keepDays"], 9);
    assert!(stored.pointer("/backup/time").is_none(), "the live schedule belongs to the store");
    let (status, reply) = post(&context, "/api/backups/settings", json!({"keepDays": 10}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(context.load_config().unwrap()["backup"]["time"], "06:30");
    assert!(stored_config(&root).pointer("/backup/time").is_none(), "do not reinsert the default");
}

#[test]
fn settings_writers_take_the_configuration_gate_before_the_store_gate() {
    // Gate order: every writer of the store holds the configuration gate (`social_state::acquire_config_gate`: the
    // authority, the chat tools' `memory_actions::handle`) and takes the store gate inside it. The settings module
    // never takes the configuration gate, so no writer holds the store gate while it waits for the configuration gate.
    for (file, source) in SETTINGS_SOURCES {
        for name in source.lines().filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(|line| line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')) {
            assert!(!matches!(name, "acquire_social_state_gate" | "acquire_config_gate" | "config_gate"),
                "{file} takes the configuration gate ({name})");
        }
        assert!(!source.contains("conversation_state::acquire"), "{file} acquires conversation state");
    }
    let (_root, context) = chat_fixture("settings gate order");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    for writer in ["set", "reset", "undo", "chat"] {
        let (entries, _) = history_page(&context, "");
        let latest = entries[0]["entry"].clone();
        let config_gate = acquire_social_state_gate(&context).unwrap();
        let status = std::thread::scope(|scope| {
            let running = blocked_writer(scope, || match writer {
                "set" => set_quiet(&context, json!(5000)).0,
                "reset" => post(&context, "/api/settings/reset", json!({"setting": QUIET_KEY})).0,
                "undo" => post(&context, "/api/settings/undo", json!({"entry": latest})).0,
                _ => chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 6000})).map_or(503, |_| 200),
            });
            assert!(!running.is_finished(), "{writer} went ahead while another writer held the configuration gate");
            let store_gate = context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock");
            assert!(store_gate.is_ok(), "{writer} holds the store gate while it waits for the configuration gate");
            drop(store_gate);
            drop(config_gate);
            running.join().unwrap()
        });
        assert_eq!(status, 200, "{writer}");
    }
    assert_eq!(next_use_quiet(&context), Some(6000));
}

#[test]
fn audit_undo_of_a_bootstrap_edit_keeps_an_earlier_stored_value() {
    let (root, context) = settings_fixture("settings audit undo stored");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    let config_post = |body: Value| {
        let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
        assert_eq!(status, 200, "{reply}");
    };
    config_post(json!({"initialPromptMaxChars": 4000}));
    config_post(json!({"reply": {}, "initialPromptMaxChars": 5000}));
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let latest = recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap()
        ["id"]
        .clone();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": latest})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["settingsKept"], json!([]), "the backup and the current file both omit the stored value: {reply}");
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 4000, "other members are restored");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(audit_rows(&root).len(), 1, "an audit undo writes nothing to the store");
}

#[test]
fn audit_undo_keeps_null_and_empty_parents_while_the_store_supplies_a_setting() {
    const SOCIAL: usize = 0;
    const SLANG: usize = 1;
    // The console route, its body and the member its write adds, which the undo removes again.
    let consoles: [(&str, Value, &str, Value); 2] = [
        ("/api/socialV2/config", json!({"initialPromptMaxChars": 4000}), "/socialV2/initialPromptMaxChars", json!(4000)),
        ("/api/slang/config", json!({"injectMax": 5}), "/slang/injectMax", json!(5)),
    ];
    // Where the file starts with a null or an empty object, the setting written afterwards and the console route.
    let cases: [(&str, Value, &str, Value, usize); 7] = [
        ("/webSearch", Value::Null, "webSearch.model", json!("model-x"), SOCIAL),
        ("/harness", Value::Null, "harness.model", json!("model-x"), SOCIAL),
        ("/memory", Value::Null, "memory.digest.model", json!("model-x"), SOCIAL),
        ("/socialV2/reply", Value::Null, QUIET_KEY, json!(4500), SOCIAL),
        ("/memory/digest", Value::Null, "memory.digest.model", json!("model-x"), SLANG),
        ("/memory", json!({}), "memory.digest.model", json!("model-x"), SLANG),
        ("/socialV2/reply", Value::Null, QUIET_KEY, json!(4500), SLANG),
    ];
    let mut failures = Vec::new();
    for (at, initial, key, value, console) in cases {
        let (route, body, marker, marker_value) = &consoles[console];
        let label = format!("{at} {initial} then {key} through {route}");
        let (root, context) = settings_fixture("settings audit undo null parent");
        write_config(&root, |config| {
            let mut slot = config;
            for name in at.split('/').skip(1) {
                slot = &mut slot[name];
            }
            *slot = initial.clone();
        });
        let (status, reply) = admin_request(&context, "POST", route, Some(body));
        assert_eq!(status, 200, "{label}: {reply}");
        assert_eq!(stored_config(&root).pointer(at), Some(&initial), "{label}: the console write keeps it");
        let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
        assert_eq!(status, 200, "{recent}");
        let entry = recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == *route).unwrap()["id"].clone();
        let (status, reply) = admin_request(&context, "POST", "/api/settings/set", Some(&json!({"setting": key, "value": value})));
        assert_eq!(status, 200, "{label}: {reply}");
        assert_eq!(stored_config(&root).pointer(at), Some(&initial), "{label}: the parent is unchanged");
        assert_eq!(setting_view(&context, key)["value"], value, "{label}: the new setting is effective");
        let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry})));
        if status != 200 {
            failures.push(format!("{label}: undo answered {status}: {reply}"));
        } else if stored_config(&root).pointer(marker) == Some(marker_value) {
            failures.push(format!("{label}: the console member was not restored"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn audit_undo_of_a_console_write_survives_a_later_setting_change() {
    let (root, context) = settings_fixture("settings audit undo independent setting");
    let config_post = |body: Value| {
        let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
        assert_eq!(status, 200, "{reply}");
    };
    let latest_config_entry = || {
        let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
        assert_eq!(status, 200, "{recent}");
        recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap()["id"]
            .clone()
    };
    config_post(json!({"initialPromptMaxChars": 4000}));
    let entry = latest_config_entry();
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 4000);
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry})));
    assert_eq!(status, 200, "the new setting leaves the record usable: {reply}");
    assert_ne!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 4000, "the console member is restored");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(next_use_quiet(&context), Some(4500));
}

#[test]
fn audit_undo_is_still_refused_after_a_later_non_registry_change() {
    let (root, context) = settings_fixture("settings audit undo later change");
    let config_post = |body: Value| {
        let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
        assert_eq!(status, 200, "{reply}");
    };
    config_post(json!({"initialPromptMaxChars": 4000}));
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let entry = recent["entries"].as_array().unwrap().iter().find(|entry| entry["path"] == "/api/socialV2/config").unwrap()
        ["id"]
        .clone();
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    config_post(json!({"initialPromptMaxChars": 5000}));
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry})));
    assert_eq!(status, 409, "{reply}");
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 5000, "a refused undo changes nothing");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
}

#[test]
fn retired_harness_limits_survive_versioned_config_undo() {
    undo_with_retired_harness_limits(true, false);
}

#[test]
fn retired_harness_limits_survive_legacy_config_undo() {
    undo_with_retired_harness_limits(false, false);
}

#[test]
fn retired_harness_limits_stay_absent_after_migration_and_config_undo() {
    undo_with_retired_harness_limits(true, true);
}

fn undo_with_retired_harness_limits(with_pointers: bool, migrated: bool) {
    let (root, context) = settings_fixture("retired harness config undo");
    write_config(&root, |cfg| {
        cfg["harness"] = json!({"maxSteps": 8, "maxTokens": 512_000, "imageInput": false});
        cfg["socialV2"] = json!({"initialPromptMaxChars": 3000});
        cfg["security"] = json!({"outboundGuard": true});
    });
    let route = "/api/socialV2/config";
    let (status, reply) = post(&context, route, json!({"initialPromptMaxChars": 4000}));
    assert_eq!(status, 200, "{reply}");
    let mut entry = crate::console::audit_recent(&context, 1).unwrap().pop().unwrap();
    assert_eq!(entry["path"], route);
    let file = entry["files"].as_array_mut().unwrap().iter_mut().find(|f| f["file"] == "config/config.json").unwrap();
    let data = root.0.join("data");
    let backup = data.join(file["backup"].as_str().unwrap());
    let original: Value = serde_json::from_slice(&std::fs::read(&backup).unwrap()).unwrap();

    // Recreate the previous release's digest independently of today's registry.
    let mut pointers = crate::settings::ordinary_registry_pointers();
    pointers.extend(["/harness/maxSteps", "/harness/maxTokens"]);
    pointers.sort_unstable();
    pointers.dedup();
    let after = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
    file["afterRegistryFreeSha"] = json!(crate::console::config_registry_free_sha_for(&after, pointers.iter().copied()).unwrap());
    if with_pointers {
        file["afterRegistryPointers"] = json!(pointers);
    } else {
        file.as_object_mut().unwrap().remove("afterRegistryPointers");
    }
    std::fs::write(data.join("audit/audit.jsonl"), format!("{entry}\n")).unwrap();

    if migrated {
        assert!(context.migrate_settings_from_config_json().unwrap());
        assert!(stored_config(&root).pointer("/security/outboundGuard").is_none());
    }
    write_config(&root, |cfg| {
        cfg["harness"] = json!({"imageInput": false});
        if !migrated {
            cfg["harness"]["maxSteps"] = json!(12);
        }
    });
    let current = stored_config(&root);
    let undo = || post(&context, "/api/audit/undo", json!({"id": entry["id"]}));
    write_config(&root, |cfg| cfg["harness"]["imageInput"] = json!(true));
    assert_eq!(undo().0, 409, "a later unrelated edit must still block undo");
    write_config(&root, |cfg| cfg["harness"]["imageInput"] = json!(false));
    let (status, reply) = undo();
    assert_eq!(status, 200, "{reply}");
    let restored = stored_config(&root);
    assert_eq!(restored["socialV2"]["initialPromptMaxChars"], 3000);
    assert_eq!(restored["harness"], current["harness"]);
    assert_eq!(restored["settingsStoreRequired"], current["settingsStoreRequired"]);
    for key in ["maxSteps", "maxTokens"] {
        assert_eq!(original["harness"][key], "[redacted]");
    }
}

#[test]
fn audit_undo_tolerates_pre_upgrade_and_versioned_registry_free_digests_across_registry_additions() {
    // Part A: A pre-existing unversioned audit record written before `/harness/routes` joined `registry()`
    // holds an `afterRegistryFreeSha` that still contains `/harness/routes`. Even after a later ordinary
    // registry edit changes `config.json`, undo must still succeed without spurious 409.
    let (root, context) = settings_fixture("audit undo legacy registry free");
    let routes = json!([{"id": "primary", "model": "fixture-model"}]);
    write_config(&root, |cfg| {
        cfg["socialV2"] = json!({"initialPromptMaxChars": 3000});
        cfg["harness"] = json!({"routes": routes.clone()});
    });
    let before_text = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
    let (status, reply) = admin_request(
        &context,
        "POST",
        "/api/socialV2/config",
        Some(&json!({"initialPromptMaxChars": 4000})),
    );
    assert_eq!(status, 200, "{reply}");
    let after_text = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
    let after_doc: Value = serde_json::from_str(&after_text).unwrap();

    // Build an unversioned pre-#237 `afterRegistryFreeSha` (all current ordinary registry pointers except `/harness/routes`).
    let mut legacy_stripped = crate::settings::registry_free(&after_doc);
    legacy_stripped["harness"] = json!({"routes": routes.clone()});
    let legacy_sha = crate::console::sha256_hex(&serde_json::to_string(&legacy_stripped).unwrap());
    // Re-sort keys canonically via roundtrip through registry_free on a doc without routes? Easier: build from sorted Value.
    let legacy_sorted_sha = {
        let mut doc_without_routes = after_doc.clone();
        doc_without_routes["harness"].as_object_mut().unwrap().remove("routes");
        let mut stripped = crate::settings::registry_free(&doc_without_routes);
        if let Some(obj) = stripped.as_object_mut() {
            let mut harness_obj = obj.remove("harness").and_then(|v| v.as_object().cloned()).unwrap_or_default();
            harness_obj.insert("routes".to_string(), routes.clone());
            // Re-insert in sorted order by serializing through a BTreeMap-backed serde_json::Value.
            let mut sorted_harness = serde_json::Map::new();
            let mut keys: Vec<_> = harness_obj.keys().cloned().collect();
            keys.sort();
            for k in keys {
                sorted_harness.insert(k.clone(), harness_obj.remove(&k).unwrap());
            }
            obj.insert("harness".to_string(), Value::Object(sorted_harness));
            let mut root_keys: Vec<_> = obj.keys().cloned().collect();
            root_keys.sort();
            let mut sorted_root = serde_json::Map::new();
            for k in root_keys {
                sorted_root.insert(k.clone(), obj.remove(&k).unwrap());
            }
            stripped = Value::Object(sorted_root);
        }
        let _ = legacy_sha;
        crate::console::sha256_hex(&stripped.to_string())
    };

    std::fs::create_dir_all(root.0.join("data/audit/blobs/legacy-1")).unwrap();
    std::fs::write(root.0.join("data/audit/blobs/legacy-1/config.json"), &before_text).unwrap();
    let legacy_entry = json!({
        "id": "legacy-1",
        "ts": 1000,
        "method": "POST",
        "path": "/api/socialV2/config",
        "status": 200,
        "files": [{
            "file": "config/config.json",
            "backup": "audit/blobs/legacy-1/config.json",
            "beforeSha": crate::console::sha256_hex(&before_text),
            "afterSha": crate::console::sha256_hex(&after_text),
            "afterRegistryFreeSha": legacy_sorted_sha,
        }]
    });
    std::fs::write(
        root.0.join("data/audit/audit.jsonl"),
        format!("{legacy_entry}\n"),
    )
    .unwrap();

    // A historical ordinary edit changed the raw file after the record. Only the registry-free digest matches.
    write_config(&root, |cfg| cfg["socialV2"]["reply"]["wakeQuietMs"] = json!(4200));
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": "legacy-1"})));
    assert_eq!(status, 200, "pre-upgrade unversioned audit undo must succeed: {reply}");
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 3000);
    assert_eq!(stored_config(&root)["socialV2"]["reply"]["wakeQuietMs"], 4200);
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert_eq!(stored_config(&root)["harness"]["routes"][0]["id"], "primary");

    // Part B: A new console config edit records versioned pointer metadata (`afterRegistryPointers`),
    // and tolerates future ordinary registry additions while still rejecting real non-registry edits with 409.
    let (status, reply) = admin_request(
        &context,
        "POST",
        "/api/socialV2/config",
        Some(&json!({"initialPromptMaxChars": 4200})),
    );
    assert_eq!(status, 200, "{reply}");
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let latest = recent["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "/api/socialV2/config")
        .unwrap();
    let cfg_diff = latest["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["file"] == "config/config.json")
        .unwrap();
    assert!(
        cfg_diff["afterRegistryPointers"].as_array().is_some_and(|arr| arr.iter().any(|p| p == "/harness/routes")),
        "new config audit records must carry versioned pointer scope: {cfg_diff}"
    );

    // Simulate a versioned audit record whose `afterRegistryPointers` omitted a newly-added pointer (`/harness/routes`)
    // plus a later ordinary setting change (`reply.wakeQuietMs`): undo must still succeed (200),
    // while editing a non-registry field or the omitted `/harness/routes` directly must refuse (409).
    let versioned_before = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
    let (status, reply) = admin_request(
        &context,
        "POST",
        "/api/socialV2/config",
        Some(&json!({"initialPromptMaxChars": 4300})),
    );
    assert_eq!(status, 200, "{reply}");
    let versioned_after = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
    let subset_pointers: Vec<&str> = crate::settings::ordinary_registry_pointers()
        .into_iter()
        .filter(|ptr| *ptr != "/harness/routes")
        .collect();
    let subset_sha = crate::console::config_registry_free_sha_for(&versioned_after, subset_pointers.iter().copied()).unwrap();
    std::fs::create_dir_all(root.0.join("data/audit/blobs/ver-1")).unwrap();
    std::fs::write(root.0.join("data/audit/blobs/ver-1/config.json"), &versioned_before).unwrap();
    let ver_entry = json!({
        "id": "ver-1",
        "ts": 2000,
        "method": "POST",
        "path": "/api/socialV2/config",
        "status": 200,
        "files": [{
            "file": "config/config.json",
            "backup": "audit/blobs/ver-1/config.json",
            "beforeSha": crate::console::sha256_hex(&versioned_before),
            "afterSha": crate::console::sha256_hex(&versioned_after),
            "afterRegistryFreeSha": subset_sha,
            "afterRegistryPointers": subset_pointers,
        }]
    });
    std::fs::write(root.0.join("data/audit/audit.jsonl"), format!("{ver_entry}\n")).unwrap();
    // Changing a real non-registry field refuses with 409.
    write_config(&root, |cfg| cfg["notes"] = json!("tampered"));
    let (status, _) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": "ver-1"})));
    assert_eq!(status, 409, "non-registry change must still refuse with 409");
    // Restoring `notes` and changing an ordinary setting via Settings still allows undo (200).
    std::fs::write(root.0.join("config/config.json"), &versioned_after).unwrap();
    assert_eq!(set_quiet(&context, json!(4600)).0, 200);
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": "ver-1"})));
    assert_eq!(status, 200, "versioned audit undo must tolerate ordinary setting change: {reply}");
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 4200);
    assert_eq!(stored_config(&root)["socialV2"]["reply"]["wakeQuietMs"], 4200);
    assert_eq!(next_use_quiet(&context), Some(4600));
}

#[test]
fn settings_console_config_page_changes_a_registry_setting_through_the_store() {
    let (root, context) = settings_fixture("settings console config write");
    let config_post = |body: Value| admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
    // The page's value is stored with one audit row and read on the next use.
    let (status, reply) = config_post(json!({"reply": {"wakeQuietMs": 4500}, "initialPromptMaxChars": 4000}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(quiet_view(&context)["stored"], 4500, "the page's value is in the store");
    assert_eq!(next_use_quiet(&context), Some(4500), "the next use reads the page's value");
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 4000, "the page's other members are written");
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0]["actor"].clone(), rows[0]["source"].clone(), rows[0]["key"].clone()),
        (json!("administrator"), json!("console"), json!(QUIET_KEY))
    );
    assert_eq!((rows[0]["old"].clone(), rows[0]["new"].clone()), (Value::Null, json!("4500")));
    // Over a stored value: the page's new value replaces it.
    let (status, reply) = config_post(json!({"reply": {"wakeQuietMs": 8000}}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(next_use_quiet(&context), Some(8000));
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[1]["old"].clone(), rows[1]["new"].clone()), (json!("4500"), json!("8000")));
    // The stored value again, or a save without the member or with it null, is no change: no audit row.
    for body in [
        json!({"reply": {"wakeQuietMs": 8000}}),
        json!({"initialPromptMaxChars": 5000}),
        json!({"reply": {}}),
        json!({"reply": null}),
        json!({"reply": {"wakeQuietMs": null}}),
    ] {
        let (status, reply) = config_post(body.clone());
        assert_eq!(status, 200, "{body}: {reply}");
        assert_eq!(next_use_quiet(&context), Some(8000), "{body}");
        assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
    }
    assert_eq!(audit_rows(&root).len(), 2, "no change, no audit row");
    // The page's change is undone on the settings page like any other.
    let (entries, _) = history_page(&context, "");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(next_use_quiet(&context), Some(4500));
    assert!(stored_config(&root).pointer("/socialV2/reply/wakeQuietMs").is_none());
}

#[test]
fn settings_console_config_page_refuses_an_invalid_registry_value_and_writes_nothing() {
    let (root, context) = settings_fixture("settings console config refused");
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    for value in [json!(0), json!(30001), json!("4500"), json!(4500.5), json!(true), json!([4500])] {
        let body = json!({"reply": {"wakeQuietMs": value}, "initialPromptMaxChars": 4000});
        let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
        assert_eq!(status, 400, "{value}: {reply}");
        assert_eq!(reply["error"], "reply.wakeQuietMs must be an integer from 1 to 30000", "{value}");
        assert_eq!(
            std::fs::read(root.0.join("config/config.json")).unwrap(),
            before,
            "{value}: nothing is written, the page's other members included"
        );
    }
    assert!(!settings_db(&root).exists(), "a refusal creates no store");
    // The default is no change: nothing is stored and the file gets no member.
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"reply": {"wakeQuietMs": 3000}})));
    assert_eq!(status, 200, "{reply}");
    assert!(!settings_db(&root).exists(), "what the next use already reads is no change");
    assert_eq!(
        stored_config(&root).pointer("/socialV2/reply/wakeQuietMs"),
        None,
        "the file gets no registry member from the page"
    );
    // A store that cannot take the change: 503 and nothing written, the page's other members included.
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let body = json!({"reply": {"wakeQuietMs": 4500}, "initialPromptMaxChars": 4000});
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&body));
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));
    assert_eq!(status, 503, "{reply}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "nothing is written");
    assert_eq!(next_use_quiet(&context), Some(3000));
}

#[test]
fn settings_console_config_page_takes_the_configuration_gate_before_the_store_gate() {
    let (root, context) = settings_fixture("settings console config gate order");
    let config_gate = acquire_social_state_gate(&context).unwrap();
    let status = std::thread::scope(|scope| {
        let running = blocked_writer(scope, || {
            admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"reply": {"wakeQuietMs": 7000}}))).0
        });
        assert!(!running.is_finished(), "the page went ahead while another writer held the configuration gate");
        assert!(!settings_db(&root).exists(), "the page wrote the store before it held the configuration gate");
        let store_gate = context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock");
        assert!(store_gate.is_ok(), "the page holds the store gate while it waits for the configuration gate");
        drop(store_gate);
        drop(config_gate);
        running.join().unwrap()
    });
    assert_eq!(status, 200);
    assert_eq!(next_use_quiet(&context), Some(7000));
}

#[test]
fn settings_no_console_writer_changes_an_ordinary_registry_setting_in_config_json_itself() {
    // Every ordinary registry setting, through the console's one config.json write path: a change to its member is
    // refused and nothing is written; the same document with the member as the file holds it is written.
    let probes = [
        json!(0.5),
        json!(1),
        json!(2),
        json!(7),
        json!(1_234),
        json!(456_789),
        json!(0.37),
        // #152: an integer range that starts at 1000.
        json!(5000),
        json!("06:30"),
        json!("07:30"),
        json!("Asia/Shanghai"),
        json!("UTC"),
        json!("probe-model-a"),
        json!("probe-model-b"),
        json!("plain probe text one"),
        json!("plain probe text two"),
        // #154: an id list and a switch.
        json!([1]),
        json!([{"id": "first", "model": "probe-model"}]),
        json!(["tavily", "bing"]),
        json!(false),
        json!(true),
        json!(["group:1"]),
        json!({"primary": 2_000}),
        json!({"happy": {"refAudioPath": "happy.wav", "promptText": "probe"}}),
        json!("https://probe-endpoint.example.test/v1"),
        json!("http://127.0.0.1:19090"),
    ];
    for setting in crate::settings::registry().filter(|setting| !setting.secret) {
        let (root, context) = settings_fixture("settings direct write refused");
        let now = setting.read(&context.load_config_document().unwrap());
        let kind = setting.kind.view();
        let value = probes
            .iter()
            .chain(kind["options"].as_array().into_iter().flatten())
            .chain([&kind["min"], &kind["max"]].into_iter().filter(|bound| !bound.is_null()))
            .find(|probe| setting.normalize(probe).is_some_and(|value| value != now))
            .unwrap_or_else(|| panic!("{}: no probe value", setting.key))
            .clone();
        let before = std::fs::read(root.0.join("config/config.json")).unwrap();
        let mut edited = stored_config(&root);
        let mut slot = &mut edited;
        for name in setting.pointer.split('/').skip(1) {
            slot = &mut slot[name];
        }
        *slot = value;
        let written = crate::config_tx::write_selected_config_text(
            &context,
            &serde_json::to_string_pretty(&edited).unwrap(),
        );
        assert_eq!(written, Err(format!("{} changes only through the settings store", setting.key)));
        assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "{}: untouched", setting.key);
        assert!(!settings_db(&root).exists(), "{}", setting.key);
        let mut unchanged = stored_config(&root);
        unchanged["notes"] = json!("console writer");
        let written = crate::config_tx::write_selected_config_text(
            &context,
            &serde_json::to_string_pretty(&unchanged).unwrap(),
        );
        assert!(written.is_ok(), "{}: {written:?}", setting.key);
    }
    // `config_tx.rs` is the sole product writer of `config.json` across social_state & console.
    let config_tx = include_str!("../../config_tx.rs");
    let config_tx_product = config_tx.split("mod tests {").next().unwrap();
    let compact_tx: String = config_tx_product.chars().filter(|c| !c.is_whitespace()).collect();
    let tx_config_writes = compact_tx.matches("write_atomic(RuntimeArea::Config").count()
        + compact_tx.matches("write_atomic_from(RuntimeArea::Config").count();
    assert_eq!(
        tx_config_writes,
        1,
        "config_tx.rs writes config.json once"
    );
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut entries = std::fs::read_dir(&src_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let is_target = name == "console.rs"
                || (name.starts_with("console_") && name.ends_with(".rs"))
                || name == "social_state.rs"
                || name == "memory_actions.rs";
            // `console_auth.rs` reconciles `consoleToken` rotation directly in `config.json`.
            (is_target && name != "console_auth.rs").then(|| (name, entry.path()))
        })
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        entries.len() >= 15,
        "expected at least 15 console/writer files, found {}",
        entries.len()
    );
    for (name, path) in entries {
        if name.ends_with("_tests.rs") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let source = raw.split("mod tests {").next().unwrap();
        let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            !compact.contains("write_atomic(RuntimeArea::Config")
                && !compact.contains("write_atomic_from(RuntimeArea::Config"),
            "{name} writes config.json itself"
        );
    }
}

#[test]
fn settings_console_writer_leaves_endpoint_keys_in_the_store() {
    let (root, context) = settings_fixture("settings credential config writer");
    let credential = "fixture-stored-console-probe";
    for setting in [
        crate::settings::WEB_SEARCH_API_KEY,
        crate::settings::HARNESS_API_KEY,
    ] {
        let (status, reply) = post(&context, "/api/settings/set", json!({"setting": setting.key, "value": credential}));
        assert_eq!((status, &reply["isSet"]), (200, &json!(true)), "{}", setting.key);
    }
    let mut edited = stored_config(&root);
    edited["webSearch"]["apiKey"] = json!("fixture-legacy-console-probe");
    let written = crate::config_tx::write_selected_config_text(
        &context,
        &serde_json::to_string(&edited).unwrap(),
    );
    written.unwrap();
    let file = stored_config(&root);
    assert_eq!(file["webSearch"]["apiKey"], "fixture-legacy-console-probe");
    assert!(file.pointer("/harness/apiKey").is_none());
    assert!(!file.to_string().contains(credential));
    for setting in [
        crate::settings::WEB_SEARCH_API_KEY,
        crate::settings::HARNESS_API_KEY,
    ] {
        assert_eq!(setting_view(&context, setting.key)["isSet"], true, "{}", setting.key);
    }

    let config_path = root.0.join("config/config.json");
    let before_config = std::fs::read(&config_path).unwrap();
    let probe = StoreProbe::at(&root.0);
    let before_audit = probe.audit_count();
    let key = "console.administratorPassword";
    let supported_phc = crate::console_auth::tests::supported_phc();
    for value in [json!(supported_phc), json!("公开输入样本密码"), Value::Null] {
        let (status, reply) = post(&context, "/api/settings/set", json!({"setting": key, "value": value}));
        assert_eq!(status, 409, "generic Settings set must refuse the managed key");
        assert_eq!(reply["error"], "setting is managed by console authentication");
        assert!(!reply.to_string().contains(&supported_phc));
        assert!(!reply.to_string().contains("公开输入样本密码"));
    }
    assert_eq!(post(&context, "/api/settings/reset", json!({"setting": key})).0, 409);
    let view = setting_view(&context, key);
    assert_eq!(view["isSet"], false);
    assert_eq!(view["managedBy"], "consoleAuth");
    for field in ["value", "stored", "default"] {
        assert!(view.get(field).is_none());
    }
    assert!(probe.value(key).is_none());
    assert_eq!(probe.audit_count(), before_audit);
    assert!(std::fs::read(config_path).unwrap() == before_config, "managed-key refusals must leave config.json intact");
}

#[test]
fn settings_console_config_page_takes_the_posted_value_when_the_file_lags_the_store() {
    let (root, context) = settings_fixture("settings console config lagging file");
    let (status, body) = set_quiet(&context, json!(8000));
    assert_eq!(status, 200, "{body}");
    // A hand edit matches the posted value but differs from the setting in effect.
    write_config(&root, |config| config["socialV2"]["reply"]["wakeQuietMs"] = json!(4500));
    let (status, reply) =
        admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"reply": {"wakeQuietMs": 4500}})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(quiet_view(&context)["stored"], 4500, "the posted value replaces the stored one");
    assert_eq!(next_use_quiet(&context), Some(4500), "the next use reads the posted value");
    assert_eq!(stored_config(&root)["socialV2"]["reply"]["wakeQuietMs"], 4500, "the hand edit remains");
}

#[test]
fn settings_console_config_page_refuses_a_non_canonical_file_before_the_store_takes_a_change() {
    let (root, context) = settings_fixture("settings console config non canonical");
    write_config(&root, |config| config["ownerQQ"] = json!(true));
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    // The router's front check refuses such a file before any console handler runs, so the handler is called directly:
    // its own check must refuse before the store takes the change.
    let reply = handle_social_config_post(&context, &json!({"reply": {"wakeQuietMs": 4500}}).to_string());
    assert_eq!(reply, Err((503, "runtime config is invalid".to_string())));
    assert!(!settings_db(&root).exists(), "nothing is stored");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "nothing is written");
}

#[test]
fn settings_console_config_page_saves_without_a_registry_change_on_a_non_canonical_file() {
    let (root, context) = settings_fixture("settings console config non canonical plain save");
    write_config(&root, |config| config["ownerQQ"] = json!(true));
    // Called directly, as above: the handler runs no canonical check of its own when no registry setting changes.
    let reply = handle_social_config_post(&context, &json!({"initialPromptMaxChars": 5000}).to_string());
    assert!(reply.is_ok(), "{reply:?}");
    assert_eq!(stored_config(&root)["socialV2"]["initialPromptMaxChars"], 5000);
    assert!(!settings_db(&root).exists(), "no registry change, no store");
}
