use super::*;

fn schedule_setting(context: &RuntimeContext, key: &str, value: Value) -> (u16, Value) {
    post(context, "/api/settings/set", json!({"setting":key,"value":value}))
}

fn timing(digest: &str, backup: &str) -> Value {
    json!({"memory.digest.time": digest, "backup.time": backup, "memory.digest.checkMinute": 21})
}

#[test]
fn timing_reset_rejects_stale_or_colliding_values_and_only_restores_one_key() {
    let (root, context) = settings_fixture("reset-guard");
    let key = "memory.digest.time";
    let (status, payload) = post(&context, "/api/settings/reset", json!({"setting": key, "expectedTiming": "03:00"}));
    assert_eq!(status, 400, "{payload}");
    assert!(!settings_db(&root).exists());
    assert_eq!(setting_view(&context, key)["value"], json!("03:00"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("04:00"));
    assert_eq!(setting_view(&context, "memory.digest.checkMinute")["value"], json!(21));

    assert_eq!(schedule_setting(&context, key, json!("05:20")).0, 200);
    assert_eq!(schedule_setting(&context, "backup.time", json!("03:10")).0, 200);
    let before = audit_rows(&root);
    let stale = timing("05:20", "04:00");
    let (status, payload) = post(&context, "/api/settings/reset", json!({"setting": key, "expectedTiming": stale}));
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["code"], json!("scheduleTimingConflict"));
    assert_eq!(setting_view(&context, key)["value"], json!("05:20"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("03:10"));
    assert_eq!(audit_rows(&root), before);

    let colliding = timing("05:20", "03:10");
    let (status, payload) = post(&context, "/api/settings/reset", json!({"setting": key, "expectedTiming": colliding}));
    assert_eq!(status, 409, "{payload}");
    assert_ne!(payload["code"], json!("scheduleTimingConflict"));
    assert_eq!(setting_view(&context, key)["value"], json!("05:20"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("03:10"));
    assert_eq!(audit_rows(&root), before);

    assert_eq!(schedule_setting(&context, "backup.time", json!("04:00")).0, 200);
    let (status, payload) = post(&context, "/api/settings/reset", json!({"setting": key, "expectedTiming": stale}));
    assert_eq!(status, 200, "{payload}");
    assert_eq!(setting_view(&context, key)["value"], json!("03:00"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("04:00"));
    assert_eq!(setting_view(&context, "memory.digest.checkMinute")["value"], json!(21));
    let (status, _) = post(&context, "/api/settings/reset", json!({"setting": key}));
    assert_eq!(status, 200);
}

#[test]
fn timing_undo_absent_predecessor_honors_guards_and_refuses_stale_entry() {
    let (root, context) = settings_fixture("undo-absent-predecessor");
    let key = "memory.digest.time";
    assert_eq!(schedule_setting(&context, key, json!("06:10")).0, 200);
    let entry = history_page(&context, "?setting=memory.digest.time").0[0]["entry"].as_i64().unwrap();
    assert_eq!(schedule_setting(&context, "backup.time", json!("03:10")).0, 200);
    let before = audit_rows(&root);
    let (status, payload) = post(&context, "/api/settings/undo", json!({"entry": entry, "expectedTiming": "03:00"}));
    assert_eq!(status, 400, "{payload}");
    assert_eq!(setting_view(&context, key)["value"], json!("06:10"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("03:10"));
    assert_eq!(audit_rows(&root), before);
    let colliding = timing("06:10", "03:10");
    let (status, payload) = post(&context, "/api/settings/undo", json!({"entry": entry, "expectedTiming": colliding}));
    assert_eq!(status, 409, "{payload}");
    assert_ne!(payload["code"], json!("scheduleTimingConflict"));
    assert_eq!(setting_view(&context, key)["value"], json!("06:10"));
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("03:10"));
    assert_eq!(audit_rows(&root), before);
    let stale = timing("06:10", "04:00");
    let (status, payload) = post(&context, "/api/settings/undo", json!({"entry": entry, "expectedTiming": stale}));
    assert_eq!(status, 409, "{payload}");
    assert_eq!(payload["code"], json!("scheduleTimingConflict"));
    assert_eq!(setting_view(&context, key)["value"], json!("06:10"));
    assert_eq!(audit_rows(&root), before);

    assert_eq!(schedule_setting(&context, "backup.time", json!("04:00")).0, 200);
    let (status, payload) = post(&context, "/api/settings/undo", json!({"entry": entry, "expectedTiming": stale}));
    assert_eq!(status, 200, "{payload}");
    let view = setting_view(&context, key);
    assert_eq!(view["value"], json!("03:00"));
    assert!(view["stored"].is_null());
    let history = history_page(&context, "?setting=memory.digest.time").0;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["source"], "undo");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(history_page(&reopened, "?setting=memory.digest.time").0, history);
    let reopened_view = setting_view(&reopened, key);
    assert_eq!(reopened_view["value"], json!("03:00"));
    assert!(reopened_view["stored"].is_null());
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("04:00"));

    let after = audit_rows(&root);
    let (status, payload) = post(&context, "/api/settings/undo", json!({"entry": entry}));
    assert_eq!(status, 409, "{payload}");
    assert_eq!(setting_view(&context, key)["value"], json!("03:00"));
    assert_eq!(audit_rows(&root), after);
}

#[test]
fn timing_undo_resolves_its_target_after_the_first_look_under_the_commit_gate() {
    let (_root, context) = settings_fixture("undo-authoritative-target");
    let key = "memory.digest.time";
    assert_eq!(schedule_setting(&context, key, json!("05:00")).0, 200);
    let entry = history_page(&context, "?setting=memory.digest.time").0[0]["entry"]
        .as_i64()
        .unwrap()
        + 1;
    let other = context.clone();
    crate::console_settings::AFTER_UNDO_LOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            assert_eq!(schedule_setting(&other, key, json!("06:10")).0, 200);
        }));
    });

    let (status, body) = post(
        &context,
        "/api/settings/undo",
        json!({"entry": entry, "expectedTiming": timing("06:10", "04:00")}),
    );

    assert_eq!(status, 200, "{body}");
    assert_eq!(setting_view(&context, key)["value"], json!("05:00"));

    let (status, body) = post(
        &context,
        "/api/settings/undo",
        json!({"entry": entry + 100, "expectedTiming": timing("05:00", "04:00")}),
    );
    assert_eq!(status, 404, "unknown entries must win over expectedTiming validation: {body}");
}

#[test]
fn timing_reset_refuses_a_non_schedule_setting_without_mutating() {
    let (root, context) = settings_fixture("reset-non-schedule");
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    let query = format!("?setting={QUIET_KEY}");
    let history = history_page(&context, &query);
    let before = audit_rows(&root);

    let (status, body) = post(
        &context,
        "/api/settings/reset",
        json!({"setting": QUIET_KEY, "expectedTiming": timing("03:00", "04:00")}),
    );
    assert_eq!(status, 400);
    assert_eq!(body["error"], "expectedTiming requires a schedule time");
    assert_eq!(quiet_view(&context)["stored"], 4500);
    assert_eq!(history_page(&context, &query), history);
    assert_eq!(audit_rows(&root), before);

    let (status, _) = post(&context, "/api/settings/reset", json!({"setting": QUIET_KEY}));
    assert_eq!(status, 200);
    assert_eq!(quiet_view(&context)["stored"], 3000);
}

#[test]
fn timing_undo_refuses_a_non_schedule_entry_without_mutating() {
    let (root, context) = settings_fixture("undo-non-schedule");
    assert_eq!(set_quiet(&context, json!(4500)).0, 200);
    let entry = history_page(&context, &format!("?setting={QUIET_KEY}")).0[0]["entry"].clone();
    let before = audit_rows(&root);

    let (status, body) = post(
        &context,
        "/api/settings/undo",
        json!({"entry": entry, "expectedTiming": timing("03:00", "04:00")}),
    );

    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "expectedTiming requires a schedule time");
    assert_eq!(quiet_view(&context)["stored"], 4500);
    assert_eq!(audit_rows(&root), before);

    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entry}));
    assert_eq!(status, 200, "{body}");
}

#[test]
fn schedule_rejects_bad_expected_timing_and_stale_untouched_baseline() {
    let (root, context) = settings_fixture("schedule-conflict");
    let invalid = [
        json!("03:00"),
        Value::Null,
        json!({"memory.digest.time": "03:00", "backup.time": "04:00"}),
        json!({"extra.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21}),
        json!({"memory.digest.time": "03:00", "extra.time": "04:00", "memory.digest.checkMinute": 21}),
        json!({"memory.digest.time": "03:00", "backup.time": "04:00", "extra.minute": 21}),
        json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": null}),
        json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21, "extra.time": "05:00"}),
        json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": "21"}),
        json!({"memory.digest.time": "9:99", "backup.time": "04:00", "memory.digest.checkMinute": 21}),
        json!({"memory.digest.time": "25:00", "backup.time": "04:00", "memory.digest.checkMinute": 21}),
        json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 30}),
    ];
    for expected in invalid {
        let (status, _) = post(
            &context,
            "/api/settings/schedule",
            json!({"settings": {"memory.digest.time": "02:13"}, "expectedTiming": expected}),
        );
        assert_eq!(status, 400);
    }
    assert!(!settings_db(&root).exists());
    assert!(history_page(&context, "").0.is_empty());
    assert_eq!(
        setting_view(&context, "memory.digest.time")["value"],
        json!("03:00")
    );
    assert_eq!(
        setting_view(&context, "backup.time")["value"],
        json!("04:00")
    );
    assert_eq!(
        setting_view(&context, "memory.digest.checkMinute")["value"],
        json!(21)
    );

    assert_eq!(
        schedule_setting(&context, "backup.time", json!("05:00")).0,
        200
    );
    let before = audit_rows(&root);
    let (status, receipt) = post(
        &context,
        "/api/settings/schedule",
        json!({
            "settings": {"memory.digest.time": "02:13"},
            "expectedTiming": {"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21},
        }),
    );
    assert_eq!(status, 409);
    assert_eq!(receipt["code"], "scheduleTimingConflict");
    assert_eq!(audit_rows(&root), before);
    assert_eq!(
        setting_view(&context, "memory.digest.time")["value"],
        json!("03:00")
    );
    assert_eq!(
        setting_view(&context, "backup.time")["value"],
        json!("05:00")
    );
    assert_eq!(
        setting_view(&context, "memory.digest.checkMinute")["value"],
        json!(21)
    );
}

#[test]
fn schedule_accepts_restored_baseline_unrelated_settings_and_legacy_updates() {
    let (root, context) = settings_fixture("schedule-ok");
    assert_eq!(
        schedule_setting(&context, "backup.time", json!("05:00")).0,
        200
    );
    assert_eq!(
        schedule_setting(&context, "backup.time", json!("04:00")).0,
        200
    );
    assert_eq!(schedule_setting(&context, QUIET_KEY, json!(4000)).0, 200);
    let before = audit_rows(&root);
    let (status, receipt) = post(
        &context,
        "/api/settings/schedule",
        json!({
            "settings": {"memory.digest.time": "02:13"},
            "expectedTiming": {"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21},
        }),
    );
    assert_eq!(status, 200);
    assert_eq!(receipt["applied"].as_array().unwrap().len(), 1);
    assert_eq!(audit_rows(&root).len(), before.len() + 1);
    assert_eq!(
        setting_view(&context, "memory.digest.time")["value"],
        json!("02:13")
    );
    assert_eq!(
        setting_view(&context, "backup.time")["value"],
        json!("04:00")
    );
    assert_eq!(
        setting_view(&context, "memory.digest.checkMinute")["value"],
        json!(21)
    );

    let (status, _) = post(
        &context,
        "/api/settings/schedule",
        json!({"settings": {"backup.time": "04:30"}}),
    );
    assert_eq!(status, 200);
    assert_eq!(
        setting_view(&context, "backup.time")["value"],
        json!("04:30")
    );
}

#[test]
fn schedule_collision_checks_cover_set_reset_and_undo() {
    let (root, context) = settings_fixture("schedule settings");
    let (status, body) = schedule_setting(&context, "memory.digest.time", json!("03:31"));
    assert_eq!(status, 409, "a first set at 29 minutes must refuse: {body}");
    assert!(!settings_db(&root).exists());
    assert_eq!(schedule_setting(&context, "memory.digest.time", json!("05:00")).0, 200);
    let (history, _) = history_page(&context, "?setting=memory.digest.time");
    let entry = history[0]["entry"].clone();
    assert_eq!(schedule_setting(&context, "backup.time", json!("03:15")).0, 200);
    let before = audit_rows(&root);
    assert_eq!(post(&context, "/api/settings/reset", json!({"setting":"memory.digest.time"})).0, 409);
    assert_eq!(post(&context, "/api/settings/undo", json!({"entry":entry})).0, 409);
    assert_eq!(audit_rows(&root), before);
    assert_eq!(context.load_config().unwrap()["memory"]["digest"]["time"], "05:00");
    assert_eq!(schedule_setting(&context, "backup.time", json!("03:30")).0, 200);
    assert_eq!(post(&context, "/api/settings/undo", json!({"entry":entry})).0, 200);
    assert_eq!(context.load_config().unwrap()["memory"]["digest"]["time"], "03:00");
}

#[test]
fn expected_timing_accepts_defaults_and_policy_only() {
    let (root, context) = settings_fixture("expected-timing");
    let original = json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21});
    let before = stored_config(&root);
    let (status, _) = post(&context, "/api/backups/settings", json!({"keepDays": 9, "expectedTiming": original}));
    assert_eq!(status, 400);
    assert_eq!(stored_config(&root), before);
    let body = json!({"time": "05:00", "keepDays": 12, "expectedTiming": original});
    assert_eq!(post(&context, "/api/backups/settings", body).0, 200);
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("05:00"));
    let history = history_page(&context, "?setting=backup.time").0;
    let before_policy = stored_config(&root);
    assert_eq!(post(&context, "/api/backups/settings", json!({"keepDays": 7})).0, 200);
    assert_ne!(stored_config(&root), before_policy);
    assert_eq!(stored_config(&root)["backup"]["keepDays"], 7);
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("05:00"));
    assert_eq!(history_page(&context, "?setting=backup.time").0, history);
}

#[test]
fn stale_and_colliding_timing_conflicts_are_distinct() {
    let (root, context) = settings_fixture("stale-timing");
    assert_eq!(schedule_setting(&context, "memory.digest.time", json!("02:00")).0, 200);
    let stale = json!({"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21});
    let before_file = stored_config(&root);
    let before_audit = audit_rows(&root);
    let (status, error) = post(&context, "/api/backups/settings", json!({"time": "05:00", "keepDays": 12, "expectedTiming": stale}));
    assert_eq!(status, 409);
    assert_eq!(error["code"], json!("scheduleTimingConflict"));
    assert_eq!(stored_config(&root), before_file);
    assert_eq!(audit_rows(&root), before_audit);
    let current = json!({"memory.digest.time": "02:00", "backup.time": "04:00", "memory.digest.checkMinute": 21});
    let (status, error) = post(&context, "/api/backups/settings", json!({"time": "02:01", "expectedTiming": current}));
    assert_eq!(status, 409);
    assert_ne!(error["code"], json!("scheduleTimingConflict"));
    assert_eq!(stored_config(&root), before_file);
    assert_eq!(audit_rows(&root), before_audit);
    let fetched = json!({
        "memory.digest.time": setting_view(&context, "memory.digest.time")["value"],
        "backup.time": setting_view(&context, "backup.time")["value"],
        "memory.digest.checkMinute": setting_view(&context, "memory.digest.checkMinute")["value"]
    });
    assert_eq!(fetched, current);
    let write = json!({"time": "05:00", "keepDays": 12, "expectedTiming": fetched});
    assert_eq!(post(&context, "/api/backups/settings", write).0, 200);
    assert_eq!(setting_view(&context, "backup.time")["value"], json!("05:00"));
}

#[test]
fn backup_page_uses_store_and_refuses_collisions_across_midnight() {
    let (root, context) = settings_fixture("backup schedule settings");
    assert_eq!(schedule_setting(&context, "memory.digest.time", json!("23:45")).0, 200);
    let file = stored_config(&root);
    let endpoint = "/api/backups/settings";
    let (status, reply) = post(&context, endpoint, json!({"time":"00:14","keepDays":12}));
    assert_eq!(status, 409, "a backup page collision must refuse both values: {reply}");
    assert_eq!(stored_config(&root), file);
    let (status, reply) = post(&context, endpoint, json!({"time":"00:15","keepDays":12}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["settings"]["time"], "00:15");
    assert_eq!(stored_config(&root)["backup"]["keepDays"], 12);
    assert_eq!(setting_view(&context, "backup.time")["stored"], "00:15");
    let (history, _) = history_page(&context, "?setting=backup.time");
    assert_eq!(history[0]["source"], "console");
}

#[test]
fn digest_schedule_refresh_applies_live_times_without_eating_due_slots() {
    use crate::tasks::{Schedule, Scheduler, TaskId};
    let (_root, context) = settings_fixture("digest schedule refresh");
    let mut scheduler = Scheduler::new(|def| matches!(def.id, TaskId::MemoryDigest | TaskId::MemoryDigestCheck), jiff::tz::TimeZone::UTC, 0);
    let (status, body) = schedule_setting(&context, "memory.digest.time", json!("06:00"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(schedule_setting(&context, "memory.digest.checkMinute", json!(0)).0, 409);
    assert_eq!(schedule_setting(&context, "memory.digest.checkMinute", json!(2)).0, 200);
    let cfg = context.load_config().unwrap();
    scheduler.refresh_schedules(&cfg, 0);
    assert_eq!(scheduler.schedule(TaskId::MemoryDigest), Some(Schedule::Daily { hour: 6, minute: 0 }), "live digest time");
    assert_eq!(scheduler.schedule(TaskId::MemoryDigestCheck), Some(Schedule::Every { minutes: 30, offset: 2 }));
    let due = 6 * 3_600_000;
    scheduler.refresh_schedules(&cfg, due);
    assert!(scheduler.tick(due).iter().any(|run| run.task == TaskId::MemoryDigest && run.slot == due));
    assert!(scheduler.tick(due).is_empty());
}

#[test]
fn three_way_schedule_collision_is_repaired_atomically_without_409() {
    let (root, context) = settings_fixture("three way schedule repair");
    // Seed a 3-way collision in settings.db (04:00 digest, 04:00 backup, 0 checkMinute).
    assert_eq!(schedule_setting(&context, "memory.digest.time", json!("06:00")).0, 200);
    let probe = StoreProbe::at(&root.0);
    probe.set_value("memory.digest.time", "\"04:00\"");
    probe.insert_value("backup.time", "\"04:00\"");
    probe.insert_value("memory.digest.checkMinute", "0");

    // Single-key set and reset are deadlocked with 409 because the other two keys still collide.
    assert_eq!(schedule_setting(&context, "memory.digest.time", json!("03:00")).0, 409);
    assert_eq!(schedule_setting(&context, "backup.time", json!("05:00")).0, 409);
    assert_eq!(schedule_setting(&context, "memory.digest.checkMinute", json!(21)).0, 409);
    assert_eq!(post(&context, "/api/settings/reset", json!({"setting":"memory.digest.time"})).0, 409);

    let (status, body) = post(
        &context,
        "/api/settings/schedule",
        json!({
            "settings": {
                "memory.digest.time": "03:00",
                "backup.time": "04:00",
                "memory.digest.checkMinute": 21
            }
        }),
    );
    assert_eq!(status, 200, "atomic schedule repair must succeed without 409: {body}");
    assert_eq!(setting_view(&context, "memory.digest.time")["stored"], "03:00");
    assert_eq!(setting_view(&context, "backup.time")["stored"], "04:00");
    assert_eq!(setting_view(&context, "memory.digest.checkMinute")["stored"], 21);
    let cfg = context.load_config().unwrap();
    assert_eq!(cfg["memory"]["digest"]["time"], "03:00");
    assert_eq!(cfg["backup"]["time"], "04:00");
    assert_eq!(cfg["memory"]["digest"]["checkMinute"], 21);

    // Invalid combined target still returns 409 and writes nothing.
    let before = probe.audit_count();
    let (status, err_body) = post(
        &context,
        "/api/settings/schedule",
        json!({
            "settings": {
                "memory.digest.time": "04:15",
                "backup.time": "04:00",
                "memory.digest.checkMinute": 10
            }
        }),
    );
    assert_eq!(status, 409, "colliding repair must refuse: {err_body}");
    assert_eq!(probe.audit_count(), before);

    // Non-schedule keys and empty payloads are rejected with 400.
    assert_eq!(post(&context, "/api/settings/schedule", json!({"settings": {}})).0, 400);
    assert_eq!(
        post(&context, "/api/settings/schedule", json!({"settings": {QUIET_KEY: 4000}})).0,
        400
    );
    assert_eq!(
        agent_request(
            &context,
            "POST",
            "/api/settings/schedule",
            Some(&json!({"settings": {"backup.time": "05:00"}})),
            "fixture-agent-token",
        )
        .0,
        403
    );

    // A 3-way collision seeded only in config.json (no settings.db yet) is repaired atomically on first write.
    let (root2, ctx2) = settings_fixture("three way config only");
    write_config(&root2, |cfg| {
        cfg["memory"]["digest"] = json!({"time": "04:00", "checkMinute": 0});
        cfg["backup"] = json!({"time": "04:00"});
    });
    let (status, body) = post(
        &ctx2,
        "/api/settings/schedule",
        json!({"settings": {"memory.digest.time": "03:00", "memory.digest.checkMinute": 21}}),
    );
    assert_eq!(status, 200, "{body}");
    let cfg = ctx2.load_config().unwrap();
    assert_eq!(cfg["memory"]["digest"]["time"], "03:00");
    assert_eq!(cfg["memory"]["digest"]["checkMinute"], 21);
    assert_eq!(stored_config(&root2)["memory"]["digest"]["time"], "04:00");
    assert_eq!(stored_config(&root2)["memory"]["digest"]["checkMinute"], 0);
    assert_eq!(stored_config(&root2)["backup"]["time"], "04:00");
}

#[test]
fn backup_settings_post_surfaces_committed_backup_time_when_config_write_fails() {
    let (root, context) = settings_fixture("backup bootstrap write failure");
    let config_path = root.0.join("config/config.json");
    let original_bytes = std::fs::read(&config_path).unwrap();

    let hook_path = config_path.clone();
    crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            if hook_path.is_file() {
                std::fs::remove_file(&hook_path).unwrap();
                std::fs::create_dir(&hook_path).unwrap();
            }
        }));
    });
    let (status, body) = post(
        &context,
        "/api/backups/settings",
        json!({
            "time": "05:00", "keepDays": 12,
            "expectedTiming": {"memory.digest.time": "03:00", "backup.time": "04:00", "memory.digest.checkMinute": 21}
        }),
    );
    crate::runtime::AUTHORITY_WRITE_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
    if config_path.is_dir() {
        std::fs::remove_dir(&config_path).unwrap();
        std::fs::write(&config_path, &original_bytes).unwrap();
    }

    assert_eq!(status, 503, "{body}");
    assert_eq!(
        body["committed"]["backup.time"], "05:00",
        "503 reply must surface committed backup.time: {body}"
    );
    assert!(
        body["error"].as_str().is_some_and(|e| e.contains("backup.time") && e.contains("05:00")),
        "503 error message must mention committed backup.time: {body}"
    );
    let committed = setting_view(&context, "backup.time");
    assert_eq!(committed["stored"], "05:00");
    assert!(committed["editRevision"].is_string());
    let history = history_page(&context, "?setting=backup.time").0;
    assert_eq!(history[0]["new"], "05:00");
    assert_ne!(stored_config(&root)["backup"]["keepDays"], 12);
    drop(context);

    // Reopen before retrying only the unwritten policy. No new time revision is needed.
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(setting_view(&reopened, "backup.time"), committed);
    assert_eq!(history_page(&reopened, "?setting=backup.time").0, history);
    let (status, receipt) = post(&reopened, "/api/backups/settings", json!({"keepDays": 12}));
    assert_eq!(status, 200, "{receipt}");
    drop(reopened);
    let verified = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(stored_config(&root)["backup"]["keepDays"], 12);
    assert_eq!(setting_view(&verified, "backup.time"), committed);
    assert_eq!(history_page(&verified, "?setting=backup.time").0, history);
}

#[test]
fn scheduler_set_zone_and_set_schedule_keep_strict_greater_than_boundary() {
    use crate::tasks::{Schedule, Scheduler, TaskId};
    use jiff::tz::TimeZone;
    let tz_utc = TimeZone::UTC;
    let tz_ny = TimeZone::get("America/New_York").unwrap();
    // 06:00:00.000Z in UTC is 01:00:00 EST in America/New_York on 2026-01-05.
    let exact_utc = "2026-01-05T06:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond();
    let mut scheduler = Scheduler::new(|def| def.id == TaskId::Backup, tz_utc.clone(), 0);
    // Changing schedule to 06:00 at exact 06:00:00.000Z uses strict `stamp > after`, moving to next day.
    scheduler.set_schedule(TaskId::Backup, Schedule::Daily { hour: 6, minute: 0 }, exact_utc);
    assert_eq!(
        scheduler.next_run(TaskId::Backup),
        Some("2026-01-06T06:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond()),
        "changed schedule drops a slot at or before now"
    );
    // Changing zone at exact 01:00 EST (= 06:00Z) to NY for a 01:00 daily schedule also moves strictly after now.
    scheduler.set_schedule(TaskId::Backup, Schedule::Daily { hour: 1, minute: 0 }, 0);
    scheduler.set_zone(tz_ny, exact_utc);
    assert_eq!(
        scheduler.next_run(TaskId::Backup),
        Some("2026-01-06T06:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond()),
        "changed zone drops a slot at or before now"
    );
}
