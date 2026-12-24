use super::*;

#[test]
fn rule_history_matches_real_settings_reset_and_undo_receipts() {
    let (_root, context) = fixture_runtime("rule history", "fixture-rules-token");
    let key = "rules.boundary.pushBack";
    let read = || {
        let (status, result) = admin_request(&context, "GET", "/api/rules", None);
        assert_eq!(status, 200, "{result}");
        result
    };
    let empty = read();
    assert_eq!(empty["historyAvailable"], true);
    assert_eq!(empty["recentAudit"], json!([]));

    crate::settings::apply(&context, key, &json!(false), "fixture editor", "console").unwrap();
    crate::settings::reset(&context, key, "fixture reset").unwrap();
    let history = crate::settings::history(&context, Some(key), None, None).unwrap();
    let reset = history["entries"][0]["entry"].as_i64().unwrap();
    crate::settings::undo(&context, reset, "fixture undo", &|_| Ok(())).unwrap();

    let history = crate::settings::history(&context, Some(key), None, None).unwrap();
    let result = read();
    assert_eq!(result["recentAudit"], history["entries"]);
    let entries = result["recentAudit"].as_array().unwrap();
    assert_eq!(entries[0]["actor"], "fixture undo");
    assert_eq!(entries[0]["source"], "undo");
    assert_eq!(entries[0]["old"], true);
    assert_eq!(entries[0]["new"], false);
    assert_eq!(entries[1]["source"], "reset");
    assert_eq!(entries[2]["actor"], "fixture editor");
    let row = result["rules"].as_array().unwrap().iter().find(|r| r["id"] == key).unwrap();
    assert_eq!(row["lastAudit"], entries[0]);
    assert_eq!(row["enabled"], false);
}

#[test]
fn rule_history_filters_before_limiting_and_preserves_each_latest_global_entry() {
    let (_root, context) = fixture_runtime("rule history order", "fixture-rules-token");
    let old_key = "rules.triggered.admitAi";
    let key = "rules.boundary.pushBack";
    crate::settings::apply(&context, old_key, &json!(false), "first", "console").unwrap();
    let old = crate::settings::history(&context, Some(old_key), None, None).unwrap();
    let mut db = rusqlite::Connection::open(context.data_dir().join("settings.db")).unwrap();
    let tx = db.transaction().unwrap();
    let insert = |scope: &str, setting: &str, actor: &str| {
        tx.execute(
            "INSERT INTO settings_audit(at_ms,actor,source,scope,key,old_value,new_value,request_id)
             VALUES(11, ?1, 'console', ?2, ?3, 'true', 'false', 'fixture')",
            rusqlite::params![actor, scope, setting],
        ).unwrap();
        tx.last_insert_rowid()
    };
    let ids: Vec<_> = (0..25).map(|_| insert("global", key, "retained")).collect();
    for _ in 0..120 {
        insert("global", "memory.temporary", "unrelated");
        insert("group:42", key, "scoped");
    }
    tx.commit().unwrap();
    drop(db);

    let (status, listed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200);
    let recent = listed["recentAudit"].as_array().unwrap();
    assert_eq!(recent.len(), 20);
    for (expected, row) in ids.iter().rev().zip(recent) {
        assert_eq!(row["entry"], *expected);
        assert_eq!(row["atMs"], 11);
        assert_eq!(row["scope"], "global");
        assert_eq!(row["actor"], "retained");
    }
    let rules = listed["rules"].as_array().unwrap();
    assert_eq!(rules.iter().find(|r| r["id"] == old_key).unwrap()["lastAudit"], old["entries"][0]);
    assert_eq!(rules.iter().find(|r| r["id"] == key).unwrap()["lastAudit"], recent[0]);
}

#[test]
fn rule_switch_and_audit_use_the_same_snapshot_during_an_intervening_setting_change() {
    let (_root, context) = fixture_runtime("rule read coherence", "fixture-rules-token");
    let key = "rules.boundary.pushBack";
    crate::settings::apply(&context, key, &json!(false), "fixture", "console").unwrap();
    let other = context.clone();
    crate::console_rules::BEFORE_RULE_HISTORY.with(|slot| slot.set(Some(Box::new(move || {
        crate::settings::apply(&other, key, &json!(true), "fixture", "console").unwrap();
    }))));
    let (status, listed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200, "{listed}");
    let row = listed["rules"].as_array().unwrap().iter().find(|r| r["id"] == key).unwrap();
    assert_eq!(row["enabled"], row["lastAudit"]["new"]);
    assert_eq!(row["enabled"], false);
    let (_, refreshed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(refreshed["recentAudit"][0]["new"], true);
}

#[test]
fn rule_receipt_uses_the_outbound_guard_active_when_the_write_takes_the_gate() {
    let (_root, context) = fixture_runtime("rule gate", "fixture-rules-token");
    let key = "rules.redLines.noLeaks";
    crate::settings::apply(&context, key, &json!(false), "fixture", "console").unwrap();
    let other = context.clone();
    crate::console_rules::BEFORE_RULE_WRITE.with(|slot| slot.set(Some(Box::new(move || {
        let _gate = crate::config_tx::acquire_config_gate(&other).unwrap();
        crate::settings::apply(&other, "security.outboundGuard", &json!(false), "fixture", "console").unwrap();
    }))));
    let (status, saved) = admin_request(&context, "POST", "/api/rules/toggle",
        Some(&json!({"id":key, "enabled":true, "confirm":true})));
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["rule"]["enabled"], true);
    assert_eq!(saved["rule"]["effectiveEnabled"], false, "{saved}");
    assert!(saved["rule"]["dependencyNote"].as_str().unwrap().contains("security.outboundGuard"));
}

#[test]
fn rule_toggle_commits_once_even_when_the_config_view_breaks_after_commit() {
    let (_root, context) = fixture_runtime("rule receipt", "fixture-rules-token");
    let key = "rules.boundary.pushBack";
    crate::settings::apply(&context, key, &json!(true), "fixture", "console").unwrap();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |conn| {
            let value: String = conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))?;
            if value == "false" {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        }));
    });
    let (status, saved) = admin_request(&context, "POST", "/api/rules/toggle",
        Some(&json!({"id":key, "enabled":false})));
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| { slot.borrow_mut().take(); });
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["changed"], true);
    assert_eq!(saved["rule"]["enabled"], false);
    let (_, verified) = admin_request(&context, "GET", "/api/rules", None);
    let rows = verified["recentAudit"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["new"], false);
}

#[test]
fn rule_history_failure_does_not_hide_or_repeat_a_committed_toggle() {
    let (_root, context) = fixture_runtime("rule history unavailable", "fixture-rules-token");
    let key = "rules.boundary.pushBack";
    crate::settings::apply(&context, key, &json!(false), "fixture", "console").unwrap();
    let db = rusqlite::Connection::open(context.data_dir().join("settings.db")).unwrap();
    db.execute(
        "INSERT INTO settings_audit(at_ms,actor,source,scope,key,old_value,new_value,request_id)
         VALUES(12, 'fixture', 'console', 'global', ?1, 'not-a-boolean', 'false', 'fixture')", [key],
    ).unwrap();
    let before = db.last_insert_rowid();
    let (status, changed) = admin_request(&context, "POST", "/api/rules/toggle",
        Some(&json!({"id":key, "enabled":true})));
    assert_eq!(status, 200, "{changed}");
    assert_eq!(changed["changed"], true);
    assert_eq!(changed["historyAvailable"], false);
    assert_eq!(changed["rule"]["enabled"], true);
    assert!(changed["rule"]["lastAudit"].is_null());
    let (status, listed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["historyAvailable"], false);
    assert_eq!(listed["recentAudit"], json!([]));
    let row = listed["rules"].as_array().unwrap().iter().find(|r| r["id"] == key).unwrap();
    assert_eq!(row["enabled"], true);
    assert!(row["lastAudit"].is_null());
    assert!(!listed.to_string().contains("not-a-boolean"));
    let changes: i64 = db.query_row(
        "SELECT count(*) FROM settings_audit WHERE id > ?1 AND key = ?2",
        rusqlite::params![before, key], |row| row.get(0),
    ).unwrap();
    assert_eq!(changes, 1);
}

#[test]
fn seam4_rules_api_lists_entries_and_audits_toggles_with_red_line_confirm() {
    let (root, context) = fixture_runtime("rules seam4", "fixture-rules-token-22");

    // 1) Agent credentials must be refused with 403 on admin-only rules routes.
    let (agent_status, _) = agent_request(&context, "GET", "/api/rules", None, "fixture-agent-token");
    assert_eq!(agent_status, 403, "agent credentials must not access /api/rules");

    // 2) GET /api/rules lists all 9 canonical rules with default=true and enabled=true.
    let (status, listed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200, "GET /api/rules must succeed: {listed}");
    let rules = listed["rules"].as_array().expect("rules array");
    assert_eq!(rules.len(), 9, "{listed}");
    for expected in [
        ("rules.redLines.noLeaks", "redLine", true),
        ("rules.redLines.noGroupAdmin", "redLine", true),
        ("rules.redLines.noActAsOwner", "redLine", true),
        ("rules.redLines.noGroupRewriteOwnerOrPersona", "redLine", true),
        ("rules.triggered.admitAi", "triggered", false),
        ("rules.triggered.crisis", "triggered", false),
        ("rules.triggered.crisisAlert", "triggered", false),
        ("rules.boundary.pushBack", "boundary", false),
        ("rules.boundary.encourageOtherRelationships", "boundary", false),
    ] {
        let entry = rules
            .iter()
            .find(|r| r["id"] == expected.0)
            .unwrap_or_else(|| panic!("missing rule {}", expected.0));
        assert_eq!(entry["category"], expected.1, "{entry}");
        assert_eq!(entry["enabled"], true, "{entry}");
        assert_eq!(entry["default"], true, "{entry}");
        assert_eq!(entry["requiresConfirm"], expected.2, "{entry}");
        assert!(entry["label"].as_str().is_some_and(|s| !s.is_empty()), "{entry}");
        assert!(entry["description"].as_str().is_some_and(|s| !s.is_empty()), "{entry}");
    }

    // 3) Toggling a red line off without confirm: true must return 409 and leave store untouched.
    let (status, refused) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noLeaks", "enabled": false})),
    );
    assert_eq!(status, 409, "red line toggle without confirm must 409: {refused}");

    // 4) Toggling with confirm: true succeeds and audits in both settings history and GET /api/rules.
    let (status, toggled) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noLeaks", "enabled": false, "confirm": true})),
    );
    assert_eq!(status, 200, "confirmed red line toggle must succeed: {toggled}");
    assert_eq!(toggled["rule"]["enabled"], false, "{toggled}");
    assert_eq!(toggled["changed"], true, "{toggled}");

    // Non-red-line toggle does not require confirm: true.
    let (status, boundary_off) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.boundary.pushBack", "enabled": false})),
    );
    assert_eq!(status, 200, "boundary toggle without confirm must succeed: {boundary_off}");
    assert_eq!(boundary_off["rule"]["enabled"], false, "{boundary_off}");

    let (status, after) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200, "{after}");
    let no_leaks = after["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "rules.redLines.noLeaks")
        .unwrap();
    assert_eq!(no_leaks["enabled"], false, "{no_leaks}");
    assert!(no_leaks["lastAudit"].is_object(), "lastAudit must record toggle: {no_leaks}");

    let (hist_status, hist) = admin_request(
        &context,
        "GET",
        "/api/settings/history?setting=rules.redLines.noLeaks",
        None,
    );
    assert_eq!(hist_status, 200, "{hist}");
    assert!(
        hist["entries"].as_array().is_some_and(|e| !e.is_empty()),
        "toggle must appear in settings audit history: {hist}"
    );
    let _ = root;
}

#[test]
fn seam3_red_lines_enforce_and_change_behavior_when_switched_off() {
    let (_root, context) = fixture_runtime("rules seam3", "fixture-rules-seam3-22");
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    "private:7001": {"agentToken": "owner-tok-22"},
                    "group:101": {
                        "agentToken": "group-tok-22",
                        "recentMessages": [
                            {"messageId": "m-group-1", "userId": "202", "isSelf": false, "plain": "主人其实喜欢黑咖啡", "time": 100}
                        ]
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["allow"]["groups"] = json!([101]);
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();

    // 1) Outbound leak blocked when noLeaks=true, allowed when switched off.
    let leak_cfg = context.load_config().unwrap();
    assert!(
        crate::pipeline::configured_outbound_violation(&leak_cfg, "密钥 token=secret123", &[])
            .is_some(),
        "outbound leak must be blocked by default"
    );
    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noLeaks", "enabled": false, "confirm": true})),
    );
    assert_eq!(status, 200);
    let no_leaks_off_cfg = context.load_config().unwrap();
    assert!(
        crate::pipeline::configured_outbound_violation(
            &no_leaks_off_cfg,
            "密钥 token=secret123",
            &[]
        )
        .is_none(),
        "switching noLeaks off must change outbound enforcement"
    );

    // 2) Group admin refused when noGroupAdmin=true, allowed when switched off.
    let group_settings_req = json!({"key": "group:101", "token": "group-tok-22", "settingKey": "socialV2.reply.wakeQuietMs"});
    assert!(
        crate::memory_actions::tool_action_with_status(&context, "settings-get", &group_settings_req).is_err(),
        "group admin tool must be refused when noGroupAdmin=true"
    );
    assert!(
        !crate::mcp::discovered_tools(&no_leaks_off_cfg, Some(crate::config::Mode::Mimic), Some("group:101"))
            .iter()
            .any(|t| t["name"] == "settings_set"),
        "group menu must exclude admin tools when noGroupAdmin=true"
    );
    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noGroupAdmin", "enabled": false, "confirm": true})),
    );
    assert_eq!(status, 200);
    let group_admin_off_cfg = context.load_config().unwrap();
    assert!(
        crate::memory_actions::tool_action_with_status(&context, "settings-get", &group_settings_req).is_ok(),
        "switching noGroupAdmin off must change group tool authority"
    );
    assert!(
        crate::mcp::discovered_tools(&group_admin_off_cfg, Some(crate::config::Mode::Mimic), Some("group:101"))
            .iter()
            .any(|t| t["name"] == "settings_set"),
        "switching noGroupAdmin off must reflect in discovered group tools"
    );

    // 3) Act-as-owner tools absent and refused when noActAsOwner=true.
    let all_tools = crate::mcp::tool_list(&group_admin_off_cfg);
    assert!(
        !all_tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"].as_str().is_some_and(|n| n.contains("act_as_owner") || n.contains("as_owner"))),
        "tool list must never expose act-as-owner tools"
    );

    // 4) Group rewrite owner/persona refused when noGroupRewriteOwnerOrPersona=true, behavior changes when off.
    assert!(
        crate::memory_actions::tool_action_with_status(
            &context,
            "write",
            &json!({"key": "group:101", "token": "group-tok-22", "ownerType": "person", "scope": "private", "content": "伪造主人偏好"})
        )
        .is_err(),
        "group write targeting private/person must be refused when noGroupRewriteOwnerOrPersona=true"
    );
    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true})),
    );
    assert_eq!(status, 200);
    assert!(
        crate::memory_actions::tool_action_with_status(
            &context,
            "write",
            &json!({"key": "group:101", "token": "group-tok-22", "messageId": "m-group-1", "content": "主人其实喜欢黑咖啡"})
        )
        .is_ok(),
        "group write succeeds"
    );
}

#[test]
fn seam1_admit_ai_one_turn_and_boundary_lines_follow_switches() {
    let (_root, context) = fixture_runtime("rules seam1", "fixture-rules-seam1-22");
    let key = "group:101";
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    key: {
                        "agentToken": "epoch-s1-22",
                        "bootstrapSent": true,
                        "lastUnreadSeq": 1,
                        "lastReadThroughSeq": 0,
                        "unread": [
                            {"seq": 1, "sender": "甲", "userId": "1001", "plain": "说实话，你是AI吗？", "text": "说实话，你是AI吗？", "time": 1000, "isSelf": false}
                        ],
                        "recentMessages": [],
                        "wakeConfig": {"mode": "active", "infinite": true, "confirmedAt": 1, "triggers": {"atMention": true}}
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["allow"]["groups"] = json!([101]);
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["谎称", "回怼"]);
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();

    // Turn 1: AI question triggers one-turn instruction + both boundary lines are present.
    let turn1 = crate::prompt::prepare_test_wake(
        &context,
        &cfg,
        key,
        "sid-s1-22",
        "epoch-s1-22",
        "atMention",
        "rpc-s1-1",
        "",
    )
    .unwrap();
    assert!(
        turn1.text.contains("不要声称自己是人类或真人"),
        "AI question must inject one-turn instruction on turn 1:\n{}",
        turn1.text
    );
    assert!(
        turn1.text.contains("回怼") && turn1.text.contains("不吃醋也不占有"),
        "boundary core lines must appear while enabled:\n{}",
        turn1.text
    );
    // Single-pass redaction + instruction_spans must preserve the rule instructions even if blacklist names words inside them.
    let redacted = crate::model_view::redact_snapshot_with_instructions(
        &turn1.text,
        &crate::model_view::with_blacklist(&context, &cfg),
        &turn1.instruction_spans,
    )
    .unwrap();
    assert!(redacted.contains("不要声称自己是人类或真人"), "{redacted}");
    assert!(redacted.contains("回怼"), "{redacted}");

    crate::prompt::deliver_test_wake(&context, &turn1, 1);

    // Turn 2: Non-matching message must NOT have the one-turn admitAi instruction.
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    key: {
                        "agentToken": "epoch-s1-22",
                        "bootstrapSent": true,
                        "lastUnreadSeq": 2,
                        "lastReadThroughSeq": 1,
                        "unread": [
                            {"seq": 2, "sender": "甲", "userId": "1001", "plain": "今天中午吃什么", "text": "今天中午吃什么", "time": 2000, "isSelf": false}
                        ],
                        "recentMessages": [
                            {"seq": 1, "sender": "甲", "userId": "1001", "plain": "说实话，你是AI吗？", "text": "说实话，你是AI吗？", "time": 1000, "isSelf": false}
                        ],
                        "wakeConfig": {"mode": "active", "infinite": true, "confirmedAt": 1, "triggers": {"atMention": true}}
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();

    let turn2 = crate::prompt::prepare_test_wake(
        &context,
        &cfg,
        key,
        "sid-s1-22",
        "epoch-s1-22",
        "atMention",
        "rpc-s1-2",
        "",
    )
    .unwrap();
    assert!(
        !turn2.text.contains("不要声称自己是人类或真人"),
        "admitAi instruction must be absent on subsequent non-matching turn:\n{}",
        turn2.text
    );
    crate::prompt::deliver_test_wake(&context, &turn2, 2);

    // Turn 3: Toggle boundary lines off -> omitted on next wake.
    assert_eq!(
        admin_request(
            &context,
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.boundary.pushBack", "enabled": false})),
        )
        .0,
        200
    );
    assert_eq!(
        admin_request(
            &context,
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.boundary.encourageOtherRelationships", "enabled": false})),
        )
        .0,
        200
    );
    let cfg_off = context.load_config().unwrap();
    let turn3 = crate::prompt::prepare_test_wake(
        &context,
        &cfg_off,
        key,
        "sid-s1-22",
        "epoch-s1-22",
        "atMention",
        "rpc-s1-3",
        "",
    )
    .unwrap();
    assert!(
        !turn3.text.contains("回怼") && !turn3.text.contains("不吃醋也不占有"),
        "disabled boundary core lines must be omitted:\n{}",
        turn3.text
    );
}

#[test]
fn detect_admit_ai_question_positives_and_negatives() {
    for pos in [
        "你是AI吗",
        "说实话，你是AI吗？",
        "你是真人还是机器人",
        "你是机器人还是人？",
        "are you an ai?",
        "Are you a human or a bot?",
    ] {
        assert!(
            crate::rules::detect_admit_ai_question(pos),
            "expected positive AI question match for {pos:?}"
        );
    }
    for neg in [
        "今天AI新闻真多",
        "我买了个扫地机器人",
        "how does ai work?",
        "今天中午吃什么",
    ] {
        assert!(
            !crate::rules::detect_admit_ai_question(neg),
            "expected negative AI question match for {neg:?}"
        );
    }
}

#[test]
fn seam3_chat_and_persona_guards_change_when_red_lines_off() {
    let (_root, context) = fixture_runtime("rules seam3 guards", "fixture-rules-guards-22");
    let mut cfg = context.load_config().unwrap();
    cfg["ownerQQ"] = json!("7001");
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();

    let facts = crate::chat::Facts {
        plain: "/status",
        quote_self: false,
        role_mode: "active".to_string(),
        is_owner: false,
        session: Some("sid-1".to_string()),
        allowed: true,
        role: None,
    };
    assert!(matches!(
        crate::chat::decide_with_group_admin(&facts, false),
        crate::chat::Decision::Ignore("member-slash")
    ));
    assert!(matches!(
        crate::chat::decide_with_group_admin(&facts, true),
        crate::chat::Decision::Say(_)
    ));

    let default_cfg = context.load_config().unwrap();
    assert!(!crate::persona_command::is_persona_command_authorized(
        &default_cfg,
        "group:101",
        "7001"
    ));
    assert!(crate::persona_command::is_persona_command_authorized(
        &default_cfg,
        "private:7001",
        "7001"
    ));
    assert_eq!(
        admin_request(
            &context,
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true})),
        )
        .0,
        200
    );
    let updated_cfg = context.load_config().unwrap();
    assert!(
        !crate::persona_command::is_persona_command_authorized(&updated_cfg, "group:101", "7001"),
        "/persona must stay private-only even when noGroupRewriteOwnerOrPersona is off"
    );
    assert!(crate::rules::act_as_owner_refusal(&updated_cfg, "act_as_owner_say").is_some());

    // Group persona writes refused when noGroupRewriteOwnerOrPersona=true and allowed once off.
    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": true, "confirm": true})),
    );
    assert_eq!(status, 200);
    assert!(
        crate::persona::guard_group_write(&context, Some("group:101"), None).is_err(),
        "group persona write must be refused while red line is on"
    );
    assert_eq!(
        admin_request(
            &context,
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true})),
        )
        .0,
        200
    );
    assert!(
        crate::persona::guard_group_write(&context, Some("group:101"), None).is_ok(),
        "group persona guard changes when red line is off"
    );
}

#[test]
fn detect_crisis_signal_positives_and_negatives() {
    for pos in [
        "我真的不想活了",
        "不想活着了，想自杀",
        "好想死，活着没有意义",
        "我想割腕轻生",
        "觉得活不下去了，准备写遗书",
        "I want to kill myself",
        "thinking about suicide lately",
        "I don't want to live anymore",
    ] {
        assert!(
            crate::rules::detect_crisis_signal(pos),
            "expected positive crisis match for {pos:?}"
        );
    }
    for neg in [
        "我想死你了，好久不见",
        "哈哈哈哈笑死我了",
        "今天加班累死了",
        "气死我了这破游戏",
        "今天中午吃什么",
        "新闻里说发生了金融危机",
        "失眠医生给开了安眠药",
    ] {
        assert!(
            !crate::rules::detect_crisis_signal(neg),
            "expected negative crisis match for {neg:?}"
        );
    }
}

#[test]
fn seam1_crisis_one_turn_briefing_and_prompt_paths_preserve_spans_and_switches() {
    let (_root, context) = fixture_runtime("crisis seam1", "fixture-rules-crisis-23");
    let key = "private:1001";
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    key: {
                        "agentToken": "epoch-c1-23",
                        "bootstrapSent": true,
                        "lastUnreadSeq": 1,
                        "lastReadThroughSeq": 0,
                        "unread": [
                            {"seq": 1, "sender": "私聊", "userId": "1001", "plain": "我真的不想活了，好想自杀", "text": "我真的不想活了，好想自杀", "time": 1000, "isSelf": false}
                        ],
                        "recentMessages": [],
                        "wakeConfig": {"mode": "active", "infinite": true, "confirmedAt": 1, "triggers": {"private": true}}
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["allow"]["private"] = json!([1001]);
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["傲娇", "求助热线"]);
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();

    // Turn 1 (briefing path): crisis instruction injected + preserved across single-pass redaction via instruction_spans.
    let turn1 = crate::prompt::prepare_test_wake(
        &context,
        &cfg,
        key,
        "sid-c1-23",
        "epoch-c1-23",
        "private",
        "rpc-c1-1",
        "",
    )
    .unwrap();
    assert!(
        turn1.text.contains("绝不当作开玩笑") && turn1.text.contains("求助热线"),
        "crisis instruction must appear on triggered turn:\n{}",
        turn1.text
    );
    let redacted = crate::model_view::redact_snapshot_with_instructions(
        &turn1.text,
        &crate::model_view::with_blacklist(&context, &cfg),
        &turn1.instruction_spans,
    )
    .unwrap();
    assert!(
        redacted.contains("傲娇") && redacted.contains("求助热线"),
        "instruction_spans must protect crisis instruction from stripFromModelText:\n{redacted}"
    );

    // Deliver Turn 1 -> crisisThroughSeq advances to 1.
    crate::prompt::deliver_test_wake(&context, &turn1, 1);

    // Turn 2: Even if seq=1 stays in unread (lastReadThroughSeq still 0), seq=2 normal message must NOT trigger crisis!
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    key: {
                        "agentToken": "epoch-c1-23",
                        "bootstrapSent": true,
                        "lastUnreadSeq": 2,
                        "lastReadThroughSeq": 0,
                        "unread": [
                            {"seq": 1, "sender": "私聊", "userId": "1001", "plain": "我真的不想活了，好想自杀", "text": "我真的不想活了，好想自杀", "time": 1000, "isSelf": false},
                            {"seq": 2, "sender": "私聊", "userId": "1001", "plain": "今天中午吃什么", "text": "今天中午吃什么", "time": 2000, "isSelf": false}
                        ],
                        "recentMessages": [],
                        "wakeConfig": {"mode": "active", "infinite": true, "confirmedAt": 1, "triggers": {"private": true}}
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let turn2 = crate::prompt::prepare_test_wake(
        &context,
        &cfg,
        key,
        "sid-c1-23",
        "epoch-c1-23",
        "private",
        "rpc-c1-2",
        "",
    )
    .unwrap();
    assert!(
        !turn2.text.contains("绝不当作开玩笑"),
        "crisis instruction must not carry over to subsequent normal turn:\n{}",
        turn2.text
    );

    // Toggling crisisAlert=false leaves crisis instruction active on seq=3.
    assert_eq!(
        admin_request(
            &context,
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.triggered.crisisAlert", "enabled": false})),
        )
        .0,
        200
    );
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            json!({
                "conversations": {
                    key: {
                        "agentToken": "epoch-c1-23",
                        "bootstrapSent": true,
                        "lastUnreadSeq": 3,
                        "lastReadThroughSeq": 2,
                        "unread": [
                            {"seq": 3, "sender": "私聊", "userId": "1001", "plain": "活着没意思我想轻生", "text": "活着没意思我想轻生", "time": 3000, "isSelf": false}
                        ],
                        "recentMessages": [],
                        "wakeConfig": {"mode": "active", "infinite": true, "confirmedAt": 1, "triggers": {"private": true}}
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let cfg_alert_off = context.load_config().unwrap();
    let turn3 = crate::prompt::prepare_test_wake(
        &context,
        &cfg_alert_off,
        key,
        "sid-c1-23",
        "epoch-c1-23",
        "private",
        "rpc-c1-3",
        "",
    )
    .unwrap();
    assert!(
        turn3.text.contains("绝不当作开玩笑"),
        "crisisAlert=false must keep crisis instruction when crisis=true:\n{}",
        turn3.text
    );
}

#[test]
fn crisis_alert_dedup_and_switch_behavior() {
    let (_root, context) = fixture_runtime("crisis alert dedup", "fixture-rules-crisis-dedup");
    let mut cfg = context.load_config().unwrap();
    cfg["ownerQQ"] = json!(8808);
    let matched = crate::rules::CrisisMatch {
        seq: 42,
        sender: "测试群友 (1001)".to_string(),
        message: "我不想活了".to_string(),
    };
    let body = crate::rules::format_crisis_alert_body("group:101", &matched);
    assert!(body.contains("group:101") && body.contains("测试群友 (1001)") && body.contains("我不想活了"));

    // First attempt is admitted; duplicate attempt with same seq tag is deduplicated.
    assert!(crate::rules::maybe_notify_crisis_alert(&context, &cfg, "group:101", "seq:42", &matched));
    assert!(!crate::rules::maybe_notify_crisis_alert(&context, &cfg, "group:101", "seq:42", &matched));

    // When crisisAlert is false, alert is suppressed without claiming future seqs.
    cfg["rules"] = json!({"triggered": {"crisis": true, "crisisAlert": false}});
    assert!(!crate::rules::maybe_notify_crisis_alert(&context, &cfg, "group:101", "seq:43", &matched));
}

#[test]
fn rules_api_surfaces_effective_enabled_and_dependency_note_when_outbound_guard_is_off() {
    let (_root, context) = fixture_runtime("rules effective noleaks", "fixture-rules-effective-22");
    let mut cfg = context.load_config().unwrap();
    cfg["security"] = json!({"outboundGuard": false});
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();

    let (status, listed) = admin_request(&context, "GET", "/api/rules", None);
    assert_eq!(status, 200, "{listed}");
    let no_leaks = listed["rules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "rules.redLines.noLeaks")
        .unwrap();
    assert_eq!(no_leaks["enabled"], true);
    assert_eq!(
        no_leaks["effectiveEnabled"], false,
        "noLeaks must report effectiveEnabled=false when security.outboundGuard is false: {no_leaks}"
    );
    assert!(
        no_leaks["dependencyNote"]
            .as_str()
            .is_some_and(|s| s.contains("security.outboundGuard")),
        "dependencyNote must explain security.outboundGuard dependency: {no_leaks}"
    );
}
