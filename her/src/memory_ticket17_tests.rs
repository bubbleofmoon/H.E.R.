use super::*;

#[test]
fn fts_dot_http_and_mcp_search_surface_safe_errors_and_preserve_valid_results() {
    let (_root, context) = fixture_runtime("fts dot callers", "fixture-console-token-17");
    context.write_atomic(RuntimeArea::Data, "social-v2.json",
        br#"{"conversations":{"group:101":{"agentToken":"group-token"}}}"#).unwrap();
    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
        owner_type: "session", owner_id: "group:101", scope: "group", kind: "fact",
        subject: None, content: "deepseek-v4.1-flash v0.2.1", tags: None,
        source: "fixture", importance: 0.5,
    }).unwrap();
    let args = json!({"key":"group:101","token":"group-token","query":"deepseek-v4.1-flash"});
    let valid = crate::mcp::call_tool("memory_search", &args, &context).unwrap();
    assert_eq!(valid, "1. [#1 推断·fact] deepseek-v4.1-flash v0.2.1");
    let block = crate::prompt::recall_block_with_runtime(&context, &context.load_config().unwrap(),
        &json!({"unread":[{"text":"deepseek-v4.1-flash v0.2.1"}]}), "group:101");
    assert!(block.contains("deepseek-v4.1-flash v0.2.1"), "dotted recall must inject: {block}");
    conn.execute_batch("CREATE TRIGGER fail_hits BEFORE UPDATE OF hits ON memory BEGIN SELECT RAISE(FAIL, 'private-query-token-path'); END;").unwrap();
    drop(conn);
    let error = crate::mcp::call_tool("memory_search", &args, &context).unwrap_err();
    assert!(error.contains("memory search failed"), "{error}");
    assert!(!error.contains("private-query-token-path"), "{error}");
    let (port, server) = start_http_fixture(context, 1);
    let (status, body) = http_json_with_agent(port, "POST", "/api/memory/search",
        "fixture-console-token-17", Some("group-token"), Some(&args.to_string()));
    assert_eq!(status, 500, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("memory search failed"), "{error}");
    assert!(!error.contains("private-query-token-path"), "{error}");
    server.join().unwrap();
}

#[test]
fn ticket17_settings_lists_registry_defaults_and_legacy_omissions() {
    let (_root, context) = fixture_runtime("ticket17 all defaults", "fixture-console-token-17");
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            br#"{"conversations":{"private:7001":{"agentToken":"owner-token"}}}"#,
        )
        .unwrap();
    let mut cfg = context.load_config().unwrap();
    for key in ["socialV2", "memory", "role", "sendDelayMs"] {
        cfg.as_object_mut().unwrap().remove(key);
    }
    let defaults = json!({
        "sendDelayMs":300,
        "socialV2.send.burstEnabled":true,
        "socialV2.send.burstIntervalMinMs":1000,
        "socialV2.send.burstIntervalMaxMs":3000,
        "socialV2.send.firstGapEnabled":true,
        "socialV2.send.maxSendPerMinute":8,
        "socialV2.send.maxSendPerHour":60,
        "socialV2.wake.batchWindowMs":8000,
        "socialV2.sticker.collect.maxBytes":8_388_608,
        "socialV2.sticker.stickerEnabled":true,
        "socialV2.context.wakeMaxChars":6000,
        "socialV2.context.wakeRecentLimit":4,
        "memory.inject.relatedTopK":3,
        "memory.autoFlush.enabled":true,
        "memory.autoFlush.contextPct":70,
        "memory.autoFlush.maxSessionsPerDay":8,
        "role.maxInjectChars":6000,
        "socialV2.reply.wakeQuietMs":3000
    });
    let bytes = serde_json::to_vec(&cfg).unwrap();
    context
        .write_atomic(RuntimeArea::Config, "config.json", &bytes)
        .unwrap();
    let args = json!({"key":"private:7001","token":"owner-token"});
    let all = memory_tool_action(&context, "settings-get", &args).unwrap();
    assert_eq!(
        all["settings"], defaults,
        "all-settings includes registered defaults and omits undefined legacy paths"
    );
    for path in SETTINGS_WRITABLE.into_iter().chain([
        "socialV2.sticker.collect.maxBytes",
        "socialV2.sticker.stickerEnabled",
        "memory.inject.relatedTopK",
        "memory.autoFlush.enabled",
        "memory.autoFlush.contextPct",
        "memory.autoFlush.maxSessionsPerDay",
    ]) {
        let mut named = args.clone();
        named["settingKey"] = json!(path);
        let result = memory_tool_action(&context, "settings-get", &named).unwrap();
        assert_eq!(result["value"], defaults[path], "{path}");
        if defaults.get(path).is_none() {
            assert!(
                result.get("value").is_none(),
                "JS omits undefined named values: {path}: {result}"
            );
        }
        let text = crate::mcp::call_tool("settings_get", &named, &context).unwrap();
        let expected = defaults
            .get(path)
            .map(Value::to_string)
            .unwrap_or_else(|| "undefined".into());
        assert_eq!(text, format!("{path} = {expected}"));
    }
    assert_eq!(std::fs::read(context.config_file()).unwrap(), bytes);
    // Legacy sections keep their shallow replacement rules. Sticker and memory values use the registry.
    cfg["socialV2"] = json!({"send":{"burstEnabled":false,"maxSendPerMinute":0},"wake":{},"context":{},"sticker":{"collect":{"maxBytes":null},"stickerEnabled":false}});
    cfg["role"] = json!({"maxInjectChars":null});
    cfg["memory"] = json!({"autoFlush":{"enabled":false}});
    context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            &serde_json::to_vec(&cfg).unwrap(),
        )
        .unwrap();
    let all = memory_tool_action(&context, "settings-get", &args).unwrap();
    assert_eq!(
        all["settings"],
        json!({"sendDelayMs":300,"socialV2.send.burstEnabled":false,"socialV2.send.burstIntervalMinMs":1000,"socialV2.send.burstIntervalMaxMs":3000,"socialV2.send.firstGapEnabled":true,"socialV2.send.maxSendPerMinute":0,"socialV2.send.maxSendPerHour":60,"socialV2.wake.batchWindowMs":8000,"socialV2.sticker.collect.maxBytes":8_388_608,"socialV2.sticker.stickerEnabled":true,"memory.inject.relatedTopK":3,"memory.autoFlush.enabled":false,"memory.autoFlush.contextPct":70,"memory.autoFlush.maxSessionsPerDay":8,"role.maxInjectChars":null,"socialV2.reply.wakeQuietMs":3000}),
        "preserve explicit legacy values and use registry defaults for sticker and memory settings"
    );
}

#[test]
fn ticket17_settings_get_reports_effective_send_delay_before_any_write() {
    let (_root, context) = fixture_runtime("ticket17 settings default", "fixture-console-token-17");
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            br#"{"conversations":{"private:7001":{"agentToken":"owner-token"}}}"#,
        )
        .unwrap();
    let mut config = context.load_config().unwrap();
    let args = json!({"key":"private:7001","token":"owner-token","settingKey":"sendDelayMs"});
    let all_args = json!({"key":"private:7001","token":"owner-token"});
    // A missing or null file member reads as the registered default.
    for (stored, expected) in [
        (None, 300),
        (Some(Value::Null), 300),
        (Some(json!(0)), 0),
        (Some(json!(71)), 71),
    ] {
        config.as_object_mut().unwrap().remove("sendDelayMs");
        if let Some(value) = stored {
            config["sendDelayMs"] = value;
        }
        let bytes = serde_json::to_vec(&config).unwrap();
        context
            .write_atomic(RuntimeArea::Config, "config.json", &bytes)
            .unwrap();
        let result = crate::mcp::call_tool("settings_get", &args, &context).unwrap();
        assert_eq!(result, format!("sendDelayMs = {expected}"));
        let all = crate::mcp::call_tool("settings_get", &all_args, &context).unwrap();
        assert!(all.lines().any(|line| line == result), "{all}");
        assert_eq!(
            std::fs::read(context.config_file()).unwrap(),
            bytes,
            "reading effective settings must not rewrite config"
        );
    }
    let set_args = json!({"key":"private:7001","token":"owner-token","settingKey":"sendDelayMs","value":17});
    assert_eq!(
        crate::mcp::call_tool("settings_set", &set_args, &context).unwrap(),
        "已改 sendDelayMs = 17。已立即生效"
    );
    assert_eq!(
        crate::mcp::call_tool("settings_get", &args, &context).unwrap(),
        "sendDelayMs = 17"
    );
    assert_eq!(context.load_config().unwrap()["sendDelayMs"], 17);
}

#[test]
fn ticket17_frozen_js_history_retrieval_and_acl_oracle_through_http() {
    let oracle: Value =
        serde_json::from_str(include_str!("../tests/fixtures/memory-acl-oracle.json")).unwrap();
    let (_root, context) = fixture_runtime("ticket17 oracle", "fixture-console-token-17");
    context.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"group:101":{"agentToken":"group-token"},"private:202":{"agentToken":"private-token"},"private:7001":{"agentToken":"owner-token"}}}"#).unwrap();
    let conn = initialize_fixture_memory_database(&context);
    conn.execute_batch(oracle["sql"].as_str().unwrap()).unwrap();
    // This oracle checks normal, counted search. Initialize the tagged store
    // before serving requests. The migration fixture covers legacy reads.
    let conn = her_memory::prepare_connection(conn).unwrap();
    drop(conn);
    for segment in oracle["segments"].as_array().unwrap() {
        assert_eq!(
            json!(crate::memory::segment(segment["text"].as_str().unwrap())),
            segment["tokens"]
        );
    }
    let checks = oracle["checks"].as_array().unwrap();
    let (port, server) = start_http_fixture(context.clone(), checks.len() * 2);
    let mut grant: Option<Value> = None;
    for expected in checks {
        if let Some(next) = expected.get("grant") {
            let mut args = next.clone();
            args["key"] = json!("private:7001");
            args["token"] = json!("owner-token");
            args["action"] = json!("grant");
            crate::mcp::call_tool("memory_acl", &args, &context).unwrap();
            grant = Some(args);
        }
        if expected["label"] == "revoked" {
            let mut args = grant.take().unwrap();
            args["action"] = json!("revoke");
            crate::mcp::call_tool("memory_acl", &args, &context).unwrap();
        }
        let key = expected["readerKey"].as_str().unwrap();
        let token = match key {
            "group:101" => "group-token",
            "private:202" => "private-token",
            _ => "owner-token",
        };
        let kinds = expected["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        let body =
            json!({"key":key,"query":expected["query"],"kinds":kinds,"limit":50}).to_string();
        let (status, actual) = http_json_with_agent(
            port,
            "POST",
            "/api/memory/search",
            "fixture-console-token-17",
            Some(token),
            Some(&body),
        );
        assert_eq!(status, 200, "{actual}");
        let projection: Vec<Value> = actual["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let mut result = serde_json::Map::new();
                for field in [
                    "id", "owner_id", "scope", "kind", "subject", "content", "hits",
                ] {
                    result.insert(field.to_string(), m[field].clone());
                }
                Value::Object(result)
            })
            .collect();
        assert_eq!(
            json!(projection),
            expected["memories"],
            "{}",
            expected["label"]
        );
        let (status, index) = http_json_with_agent(
            port,
            "POST",
            "/api/memory/index",
            "fixture-console-token-17",
            Some(token),
            Some(&json!({"key":key}).to_string()),
        );
        assert_eq!(status, 200, "{index}");
        assert_eq!(index["total"], expected["index"]["total"]);
        assert_eq!(index["terms"], expected["index"]["terms"]);
    }
    server.join().unwrap();
}

#[test]
fn ticket17_mcp_cannot_self_grant_or_delete_foreign_memory() {
    let (_root, context) = fixture_runtime("ticket17 permissions", "fixture-console-token-17");
    context.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"group:101":{"agentToken":"group-token"},"private:7001":{"agentToken":"owner-token"}}}"#).unwrap();
    let conn = initialize_fixture_memory_database(&context);
    conn.execute("INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at) VALUES('session','private:202','private','fact','foreign-secret','fixture',1700000000000)", []).unwrap();
    let id = conn.last_insert_rowid();
    drop(conn);
    let grant = crate::mcp::call_tool(
        "memory_acl",
        &json!({"key":"group:101","token":"group-token","action":"grant","readType":"*","readId":"*"}),
        &context,
    );
    assert!(
        grant.is_err(),
        "a group cannot grant itself access: {grant:?}"
    );
    let forget = crate::mcp::call_tool(
        "memory_forget",
        &json!({"key":"group:101","token":"group-token","id":id}),
        &context,
    );
    assert!(
        forget.is_err(),
        "a group cannot delete another scope: {forget:?}"
    );
    let settings = crate::mcp::call_tool(
        "settings_get",
        &json!({"key":"group:101","token":"group-token","settingKey":"consoleToken"}),
        &context,
    );
    assert!(
        settings.is_err(),
        "only the owner can read settings: {settings:?}"
    );
    assert_eq!(fixture_memory_contents(&context), vec!["foreign-secret"]);
}

#[test]
fn ticket17_new_database_and_failed_index_write_are_atomic() {
    let (_root, context) = fixture_runtime("ticket17 new database", "fixture-console-token-17");
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            br#"{"conversations":{"group:101":{"agentToken":"group-token"}}}"#,
        )
        .unwrap();
    let args = json!({"key":"group:101","token":"group-token","content":"first-memory"});
    crate::mcp::call_tool("memory_write", &args, &context).unwrap();
    assert!(
        crate::mcp::call_tool("memory_search", &json!({"key":"group:101","token":"group-token","directory":true}), &context)
            .unwrap()
            .contains("共 1 条")
    );
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_index BEFORE INSERT ON memory_fts_content BEGIN SELECT RAISE(ABORT,'injected index failure'); END;").unwrap();
    let mut fail = args.clone();
    fail["content"] = json!("must-rollback");
    assert!(crate::mcp::call_tool("memory_write", &fail, &context).is_err());
    assert_eq!(fixture_memory_contents(&context), vec!["first-memory"]);
    conn.execute_batch("DROP TRIGGER reject_index;").unwrap();
    assert!(crate::mcp::call_tool(
        "memory_search",
        &json!({"key":"group:101","token":"group-token","query":"first"}),
        &context
    )
    .unwrap()
    .contains("first-memory"));
    let archive = memory_tool_action(
        &context,
        "archive",
        &json!({"key":"group:101","token":"group-token","id":1,"archived":true}),
    );
    assert!(archive.is_err(), "a group cannot archive memory");
}

#[test]
fn ticket17_http_and_mcp_share_history_acl_settings_archive_and_revocation() {
    let (_root, context) = fixture_runtime("ticket17 loop", "fixture-console-token-17");
    allow_preview_group(&context);
    context.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"group:101":{"agentToken":"group-token"},"private:7001":{"agentToken":"owner-token"},"private:202":{"agentToken":"private-token"}}}"#).unwrap();
    let conn = initialize_fixture_memory_database(&context);
    conn.execute_batch("INSERT INTO memory(owner_type,owner_id,scope,kind,subject,content,source,created_at,archived) VALUES('session','group:303','group','fact','history','shared-history','import',1700000000000,0),('session','private:202','private','fact','secret','private-secret','import',1700000000000,0),('person','person:202','group','preference','person','person-history','import',1700000000000,0),('session','group:101','group','fact','archive','archived-history','import',1700000000000,1); INSERT INTO team_member VALUES('readers','session','group:101'),('writers','session','group:303');").unwrap();
    drop(conn);
    let owner = json!({"key":"private:7001","token":"owner-token"});
    let group = json!({"key":"group:101","token":"group-token"});
    let call = |name: &str, base: &Value, extra: Value| {
        let mut args = base.clone();
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        crate::mcp::call_tool(name, &args, &context)
    };
    let (port, server) = start_http_fixture(context.clone(), 6);
    let before = call("memory_search", &group, json!({"query":""})).unwrap();
    assert!(!before.contains("shared-history"));
    let grant = json!({"action":"grant","readerType":"team","readerId":"readers","readType":"team","readId":"writers"}).to_string();
    assert_eq!(
        http_json(
            port,
            "POST",
            "/api/memory/acl",
            "fixture-console-token-17",
            Some(&grant)
        )
        .0,
        200
    );
    assert!(call("memory_search", &group, json!({"query":""}))
        .unwrap()
        .contains("shared-history"));
    let wildcard = call("memory_acl",&owner,json!({"action":"grant","readerType":"session","readerId":"group:101","readType":"*","readId":"*"})).unwrap();
    assert!(wildcard.contains("已授权"));
    let all = call("memory_search", &group, json!({"query":""})).unwrap();
    assert!(all.contains("person-history"));
    assert!(!all.contains("private-secret"));
    assert!(!all.contains("archived-history"));
    assert!(call("memory_search", &owner, json!({"query":""}))
        .unwrap()
        .contains("private-secret"));
    let write = call(
        "memory_write",
        &group,
        json!({"content":"管理员偏好 Alpha_1","subject":"偏好"}),
    )
    .unwrap();
    assert!(write.contains("已记住"));
    let mut state = context.read_social_state().unwrap();
    state["conversations"]["group:101"]["unread"] = json!([{"text":"管理员偏好 Alpha_1"}]);
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            &serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    let preview = http_json_with_agent(
        port,
        "POST",
        "/api/memory/preview",
        "fixture-console-token-17",
        Some("group-token"),
        Some(&json!({"key":"group:101"}).to_string()),
    );
    assert_eq!(preview.0, 200, "{}", preview.1);
    assert!(preview.1["block"]
        .as_str()
        .unwrap()
        .contains("管理员偏好 Alpha_1"));
    assert!(!preview.1["block"]
        .as_str()
        .unwrap()
        .contains("private-secret"));
    let (status, search) = http_json_with_agent(
        port,
        "POST",
        "/api/memory/search",
        "fixture-console-token-17",
        Some("group-token"),
        Some(&json!({"key":"group:101","query":"管理员偏好 Alpha_1"}).to_string()),
    );
    assert_eq!(status, 200, "{search}");
    assert_eq!(search["memories"].as_array().unwrap().len(), 1);
    let id = search["memories"][0]["id"].as_i64().unwrap();
    let archived = http_json(
        port,
        "POST",
        "/api/memory/archive",
        "fixture-console-token-17",
        Some(&json!({"id":id,"archived":true}).to_string()),
    );
    assert_eq!(archived.0, 200, "{}", archived.1);
    assert!(!call("memory_search", &group, json!({"query":""}))
        .unwrap()
        .contains("管理员偏好"));
    let restored = http_json(
        port,
        "POST",
        "/api/memory/archive",
        "fixture-console-token-17",
        Some(&json!({"id":id,"archived":false}).to_string()),
    );
    assert_eq!(restored.0, 200, "{}", restored.1);
    call("memory_forget", &group, json!({"id":id})).unwrap();
    call(
        "settings_set",
        &owner,
        json!({"settingKey":"sendDelayMs","value":1717}),
    )
    .unwrap();
    let settings = http_json_with_agent(
        port,
        "POST",
        "/api/memory/settings-get",
        "fixture-console-token-17",
        Some("owner-token"),
        Some(&json!({"key":"private:7001","settingKey":"sendDelayMs"}).to_string()),
    );
    assert_eq!(settings.1["value"], 1717);
    for (rt, rid, wt, wid) in [
        ("team", "readers", "team", "writers"),
        ("session", "group:101", "*", "*"),
    ] {
        call(
            "memory_acl",
            &owner,
            json!({"action":"revoke","readerType":rt,"readerId":rid,"readType":wt,"readId":wid}),
        )
        .unwrap();
    }
    assert!(!call("memory_search", &group, json!({"query":""}))
        .unwrap()
        .contains("shared-history"));
    // Reopen the store through another call: revocation persists and private ownership remains.
    let private = json!({"key":"private:202","token":"private-token"});
    let own = call("memory_search", &private, json!({"query":""})).unwrap();
    assert!(own.contains("private-secret") && own.contains("person-history"));
    server.join().unwrap();
}

#[test]
fn ticket17_concurrent_writes_deduplicate_and_waiting_token_is_rechecked() {
    let (_root, context) = fixture_runtime("ticket17 concurrency", "fixture-console-token-17");
    context.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"group:101":{"agentToken":"group-token"},"group:202":{"agentToken":"other-token"}}}"#).unwrap();
    drop(initialize_fixture_memory_database(&context));
    let workers: Vec<_> = (0..8).map(|i| {
        let ctx = context.clone();
        std::thread::spawn(move || crate::mcp::call_tool("memory_write", &json!({"key":if i%2==0 {"group:101"} else {"group:202"},"token":if i%2==0 {"group-token"} else {"other-token"},"content":"same-content"}), &ctx).unwrap())
    }).collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        fixture_memory_contents(&context).len(),
        2,
        "one row per owner, with atomic deduplication"
    );
    let held = acquire_social_state_gate(&context).unwrap();
    let ctx = context.clone();
    let worker = std::thread::spawn(move || {
        crate::mcp::call_tool(
            "memory_write",
            &json!({"key":"group:101","token":"group-token","content":"revoked-write"}),
            &ctx,
        )
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    context.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"group:101":{"agentToken":"rotated"},"group:202":{"agentToken":"other-token"}}}"#).unwrap();
    drop(held);
    assert!(worker.join().unwrap().is_err());
    assert_eq!(
        fixture_memory_contents(&context),
        vec!["same-content", "same-content"]
    );
}

const RECALL_KEY: &str = "group:101";

fn allow_preview_group(context: &RuntimeContext) {
    let mut cfg = context.load_config_document().unwrap();
    cfg["allow"]["groups"] = json!([101]);
    context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            cfg.to_string().as_bytes(),
        )
        .unwrap();
}

/// A DSH-ready conversation whose unread message matches two stored memories, `relatedTopK` 1.
fn recall_wake_fixture(label: &str) -> (FixtureRoot, RuntimeContext, Value, rusqlite::Connection, Value) {
    let (root, context) = fixture_runtime(label, "fixture-console-token-17");
    let key = RECALL_KEY;
    let state = json!({"conversations":{key:{
        "agentToken":"epoch-148","bootstrapSent":true,"lastUnreadSeq":1,"lastReadThroughSeq":0,"lastIncomingAt":1_000,
        "unread":[{"seq":1,"sender":"甲","userId":"1001","text":"deepseek-v4.1-flash v0.2.1","time":1_000,"isSelf":false}],
        "recentMessages":[],"wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"atMention":true}}}}});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    allow_preview_group(&context);
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    for (subject, content) in [("评测", "deepseek-v4.1-flash v0.2.1 评测记录一"), ("别的", "deepseek-v4.1-flash v0.2.1 评测记录二")] {
        crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
            owner_type: "session", owner_id: key, scope: "group", kind: "fact",
            subject: Some(subject), content, tags: None, source: "fixture", importance: 0.5,
        }).unwrap();
    }
    let mut cfg = context.load_config().unwrap();
    cfg["memory"] = json!({"enabled":true,"inject":{"relatedTopK":1}});
    (root, context, state, conn, cfg)
}

fn recall_hits(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT SUM(hits) FROM memory", [], |row| row.get(0)).unwrap()
}

#[test]
fn a_wake_whose_snapshot_cannot_be_fetched_counts_no_recall_hit() {
    let (_root, context, _state, conn, cfg) = recall_wake_fixture("harness recall snapshot failure");
    let failing = crate::briefing::InMemoryWakeSnapshot::fixed(Err("wake snapshot unavailable".into()));
    let error = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: RECALL_KEY,
        sid: "sid-148",
        alert_epoch: "epoch-148",
        token: "epoch-148",
        turn_id: "rpc-148",
        receipt_id: "rpc-148",
        reason: "atMention",
        prebuilt: "",
        include_token: true,
        snapshot: &failing,
        memory_store: None,
    })
    .err()
    .unwrap();
    assert!(error.to_string().contains("snapshot"), "{error}");
    assert_eq!(recall_hits(&conn), 0, "a wake that was never delivered used no memory");
}

#[test]
fn the_harness_wake_delivers_the_recall_the_preview_shows_and_counts_a_hit_only_when_delivered() {
    let (_root, context, state, conn, _) = recall_wake_fixture("harness recall delivery");
    let cfg = context.load_config().unwrap();
    let key = RECALL_KEY;
    let st = &state["conversations"][key];
    let before = crate::prompt::recall_block_with_runtime(&context, &cfg, st, key);
    assert_eq!(before.matches("\n- [推断·fact").count(), 2, "both memories fit the starting depth");
    crate::settings::apply(&context, "memory.inject.relatedTopK", &json!(1), "administrator", "console").unwrap();
    let cfg = context.load_config().unwrap();
    let preview = crate::prompt::recall_block_with_runtime(&context, &cfg, st, key);
    assert!(preview.contains("评测记录"), "{preview}");
    assert_eq!(preview.matches("\n- [推断·fact").count(), 1, "relatedTopK is honoured: {preview}");
    assert_eq!(recall_hits(&conn), 0, "reading recall for preview or for a later delivery is not a use");

    let w = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-148", "").unwrap();
    let (delivered, recalled) = (w.text, w.recalled);
    assert!(delivered.contains(preview.trim_end()), "the wake carries exactly the previewed recall:\n{delivered}");
    assert_eq!(recalled.len(), 1, "the ids of the one memory sent are returned");
    assert_eq!(recall_hits(&conn), 0, "preparing the wake counts nothing: Harness has not accepted it");
    crate::prompt::record_recall_hits(&context, &recalled);
    assert_eq!(recall_hits(&conn), 1, "delivery counts one hit for the one memory sent");
}

#[test]
fn a_session_generation_never_receives_the_same_recalled_memory_twice() {
    let (_root, context, _state, conn, cfg) = recall_wake_fixture("harness recall no repeat");
    let key = RECALL_KEY;
    let wake = |rpc: &str| {
        crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", rpc, "").unwrap()
    };
    let unaccepted = wake("rpc-1");
    assert_eq!(unaccepted.recalled.len(), 1, "relatedTopK is 1");
    let first = wake("rpc-1b");
    assert_eq!(first.recalled, unaccepted.recalled, "an unaccepted recall is carried again");
    crate::prompt::deliver_test_wake(&context, &first, 1);
    let second = wake("rpc-2");
    assert_eq!(second.recalled.len(), 1, "the other matching memory is next");
    assert_ne!(first.recalled, second.recalled, "an installed recall is not repeated in the generation");
    let which = |text: &str| ["评测记录一", "评测记录二"].iter().position(|mark| text.contains(mark));
    assert!(which(&first.text).is_some() && which(&second.text).is_some());
    assert_ne!(which(&first.text), which(&second.text));
    crate::prompt::deliver_test_wake(&context, &second, 2);
    assert!(wake("rpc-3").recalled.is_empty(), "both memories were delivered in this generation");
    assert_eq!(recall_hits(&conn), 0, "preparing wakes counts nothing");

    // Compaction starts a new generation: the briefing is full again and the memories return.
    crate::prompt::update_test_briefing(&context, key, "epoch-148", crate::briefing_delivery::next_generation);
    let fresh = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-5", "").unwrap().recalled;
    assert_eq!(fresh.len(), 1, "a new generation recalls again");
}

#[test]
fn a_history_gap_refresh_within_a_generation_keeps_the_memories_already_carried() {
    let (_root, context, _state, _conn, cfg) = recall_wake_fixture("harness recall gap refresh");
    let key = RECALL_KEY;
    let first = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-1", "").unwrap();
    crate::prompt::deliver_test_wake(&context, &first, 1);
    let first = first.recalled;
    // A gap in the observed history demands a full briefing without starting a new generation.
    crate::prompt::update_test_briefing(&context, key, "epoch-148", |r| {
        crate::briefing_delivery::history_gap(r, 5);
    });
    let w2 = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-2", "").unwrap();
    let (text, second) = (w2.text, w2.recalled);
    assert!(text.contains("以下各节是本代会话的当前完整简报"), "the refresh is a full briefing:\n{text}");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first, second, "the same generation does not receive an installed memory again");
}

#[test]
fn the_console_preview_shows_what_the_next_wake_would_deliver_after_an_accepted_wake() {
    let (_root, context, state, _conn, cfg) = recall_wake_fixture("harness recall preview held");
    let key = RECALL_KEY;
    let st = &state["conversations"][key];
    let which = |text: &str| ["评测记录一", "评测记录二"].iter().position(|mark| text.contains(mark));
    let before = crate::prompt::recall_block_with_runtime(&context, &cfg, st, key);
    assert!(which(&before).is_some(), "{before}");
    let delivered = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-1", "").unwrap();
    assert_eq!(which(&delivered.text), which(&before));
    // Prepared but not accepted: the preview is unchanged.
    assert_eq!(which(&crate::prompt::recall_block_with_runtime(&context, &cfg, st, key)), which(&before));
    crate::prompt::deliver_test_wake(&context, &delivered, 1);
    let after = crate::prompt::recall_block_with_runtime(&context, &cfg, st, key);
    assert!(which(&after).is_some() && which(&after) != which(&before), "the preview skips the memory the generation holds:\n{after}");
}

#[test]
fn a_message_that_matches_no_memory_renders_no_recalled_memory() {
    let (_root, context, state, _conn, cfg) = recall_wake_fixture("harness recall unrelated");
    let key = RECALL_KEY;
    let mut st = state["conversations"][key].clone();
    st["unread"][0]["text"] = json!("今天中午吃什么好呢，想不出来");
    let block = crate::prompt::recall_block_with_runtime(&context, &cfg, &st, key);
    assert!(!block.contains("\n- [推断·fact"), "no pinned or recent padding: {block}");
    assert!(!block.contains("【记忆】参考过往记录"), "{block}");
}

#[test]
fn related_top_k_accepts_only_the_depth_a_wake_executes_and_reads_show_that_depth() {
    struct ClockGuard;
    impl Drop for ClockGuard {
        fn drop(&mut self) {
            crate::console::test_clock::uninstall();
        }
    }
    let mut now = 1_790_000_000_000_i64;
    crate::console::test_clock::install(now, |_| {});
    let _clock = ClockGuard;

    let (_root, context) = fixture_runtime("related top k", "fixture-console-token-17");
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"private:7001":{"agentToken":"owner-token"}}}"#)
        .unwrap();
    let call = |context: &RuntimeContext, action: &str, extra: Value| {
        let mut args = json!({"key":"private:7001","token":"owner-token","settingKey":"memory.inject.relatedTopK"});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        memory_tool_action(context, action, &args)
    };
    let stored = || context.load_config_document().unwrap().pointer("/memory/inject/relatedTopK").cloned();
    for bad in [json!(0), json!(21), json!(-3), json!(2.5), json!("many"), json!(null), json!(true), json!(1000), json!("7"), json!(" 12 ")] {
        now += 10_000;
        crate::console::test_clock::set(now);
        let error = call(&context, "settings-set", json!({"value": bad})).expect_err(&format!("{bad} is outside what a wake executes"));
        assert!(error.contains("1") && error.contains("20"), "the error names the range: {error}");
        assert_eq!(stored(), None, "{bad}: a refused write changes nothing");
    }
    for (given, executed) in [(json!(1), 1), (json!(20), 20)] {
        now += 10_000;
        crate::console::test_clock::set(now);
        let reply = call(&context, "settings-set", json!({"value": given})).unwrap();
        assert_eq!(reply["value"], executed);
        assert_eq!(stored(), Some(json!(executed)), "stored as the number the wake executes");
        assert_eq!(call(&context, "settings-get", json!({})).unwrap()["value"], executed);
    }
    // Without a stored setting, old file values read as the depth the wake actually runs.
    let (_legacy_root, legacy) = fixture_runtime("related top k old file", "fixture-console-token-17");
    legacy.write_atomic(RuntimeArea::Data, "social-v2.json", br#"{"conversations":{"private:7001":{"agentToken":"owner-token"}}}"#).unwrap();
    for (edited, executed) in [(json!(50), 20), (json!(0), 1), (json!(-4), 1), (json!("x"), 3), (json!(2.6), 3), (json!(null), 3)] {
        let mut cfg = legacy.load_config_document().unwrap();
        cfg["memory"] = json!({"inject":{"relatedTopK": edited.clone()}});
        legacy.write_atomic(RuntimeArea::Config, "config.json", &serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(call(&legacy, "settings-get", json!({})).unwrap()["value"], executed, "stored {edited}");
        assert_eq!(call(&legacy, "settings-get", json!({"settingKey": null})).unwrap()["settings"]["memory.inject.relatedTopK"], executed, "{edited}");
    }
}

#[test]
fn a_persona_switch_while_a_wake_is_prepared_never_installs_the_old_persona() {
    let (_root, context, _state, _conn, cfg) = recall_wake_fixture("dsh persona switch race");
    let key = RECALL_KEY;
    let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
    let mut ids = Vec::new();
    for (name, core) in [("小鲸鱼", "你是一只爱聊天的小鲸鱼。"), ("会计", "你是会计助手，只讲数字。")] {
        let id = crate::persona::create(&context, &json!({"name": name, "core": core}), open).unwrap()["id"].as_str().unwrap().to_string();
        crate::persona::approve(&context, &json!({"id": id, "version": 1}), open).unwrap();
        ids.push(id);
    }
    crate::persona::assign(&context, &json!({"default": ids[0]}), open).unwrap();
    let (switcher, clerk) = (context.clone(), ids[1].clone());
    // The switch lands after the identity section was rendered with the old persona.
    crate::prompt::AFTER_SECTIONS.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
        crate::persona::assign(&switcher, &json!({"default": clerk}), &crate::persona::open_authority).unwrap();
    })));
    let error = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-1", "").err().unwrap();
    assert_eq!(error, crate::prompt::WAKE_BRIEFING_CHANGED, "a wake rendered with the old persona is never installed");
    let text = crate::prompt::prepare_test_wake(&context, &cfg, key, "sid-148", "epoch-148", "atMention", "rpc-1", "").unwrap().text;
    assert!(text.contains("以下各节是本代会话的当前完整简报"), "the retry is the new generation's full briefing:\n{text}");
    assert!(text.contains("【人设】会计\n你是会计助手，只讲数字。") && !text.contains("【人设】小鲸鱼"), "{text}");
}

#[test]
fn ticket55_forget_visibility_check_failure_answers_search_failed() {
    let (_root, context) = fixture_runtime("ticket55 forget check", "fixture-console-token-17");
    context.write_atomic(RuntimeArea::Data, "social-v2.json",
        br#"{"conversations":{"group:101":{"agentToken":"group-token"}}}"#).unwrap();
    let conn = initialize_fixture_memory_database(&context);
    crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
        owner_type: "session", owner_id: "group:101", scope: "group", kind: "fact",
        subject: None, content: "forget probe", tags: None, source: "fixture", importance: 0.5,
    }).unwrap();
    conn.execute_batch("PRAGMA user_version=1; ALTER TABLE memory_acl RENAME COLUMN reader_type TO reader_kind;").unwrap();
    drop(conn);
    let args = json!({"key":"group:101","token":"group-token","id":1});
    let error = memory_tool_action(&context, "forget", &args).unwrap_err();
    assert!(error.starts_with("检索失败："), "visibility-check failure must answer 检索失败: {error}");
}

#[test]
fn social_state_owner_config_is_store_owner() {
    let (_root, context) = fixture_runtime("ticket55 owner config", "fixture-console-token-17");
    let cfg = json!({"ownerQQ": 2});
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    assert!(!store.for_reader("private:1").is_owner(), "ownerQQ 2 must not make private:1 the owner");
    assert!(store.for_reader("private:2").is_owner(), "the configured integer owner is the owner");
}

const HYBRID_CONSOLE: &str = "hybrid-fixture-console";
const HYBRID_AGENT: &str = "hybrid-fixture-agent";
const HYBRID_QUESTION: &str = "小孩害怕打雷该如何安抚";
const HYBRID_MATCH: &str = "幼童遇到风暴时需要拥抱";
const HYBRID_OTHER_GROUP: &str = "幼童遇到风暴时听白噪声";
const HYBRID_PRIVATE: &str = "幼童遇到风暴时握着毛毯";
const HYBRID_ARCHIVED: &str = "幼童遇到风暴时需要陪伴";

fn hybrid_fixture(
    label: &str,
    question: &str,
    memories: &[(&str, &str, &str)],
) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = fixture_runtime(label, HYBRID_CONSOLE);
    allow_preview_group(&context);
    let state = json!({"conversations":{"group:101":{
        "agentToken":HYBRID_AGENT,
        "unread":[{"sender":"青竹","text":question}],
        "activeTopics":[{"text":"天气","lastMentionAt":2},{"text":"阅读","lastMentionAt":1}]
    }}});
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", &serde_json::to_vec(&state).unwrap())
        .unwrap();
    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    for (owner_id, scope, content) in memories {
        let id = crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id,
            scope,
            kind: "fact",
            subject: None,
            content,
            tags: None,
            source: "fixture",
            importance: 0.5,
        }).unwrap();
        if *content == HYBRID_ARCHIVED {
            conn.execute("UPDATE memory SET archived = 1 WHERE id = ?1", [id]).unwrap();
        }
    }
    (root, context)
}

#[track_caller]
fn hybrid_preview(context: RuntimeContext) -> String {
    let (port, server) = start_http_fixture(context, 1);
    let started = std::time::Instant::now();
    let (status, body) = http_json_with_agent(
        port, "POST", "/api/memory/preview", HYBRID_CONSOLE, Some(HYBRID_AGENT),
        Some(&json!({"key":"group:101"}).to_string()),
    );
    let elapsed = started.elapsed();
    server.join().unwrap();
    eprintln!("hybrid preview status={status} elapsed={elapsed:?}");
    assert_eq!(status, 200, "preview after {elapsed:?}: {body}");
    body["block"].as_str().unwrap().to_string()
}

fn hybrid_fixture_embeddings(texts: &[String]) -> Option<Vec<Vec<f32>>> {
    Some(
        texts
            .iter()
            .map(|text| {
                let mut vector = vec![0.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions];
                let is_query = text.contains("青竹")
                    && !text.contains("天气")
                    && !text.contains("阅读")
                    && text.contains(HYBRID_QUESTION);
                if is_query
                    || text.contains("白噪声")
                    || text.contains("远离窗户")
                {
                    vector[0] = 1.0;
                } else if text.contains("幼童遇到风暴") {
                    vector[0] = 0.97;
                    vector[1] = 0.243;
                } else {
                    vector[1] = 1.0;
                }
                vector
            })
            .collect(),
    )
}

#[test]
fn hybrid_preview_recalls_a_chinese_paraphrase() {
    let (_root, context) = hybrid_fixture("hybrid paraphrase", HYBRID_QUESTION, &[
        ("group:101", "group", HYBRID_MATCH),
        ("group:101", "group", "样本周末整理书柜"),
    ]);
    assert!(!hybrid_preview(context.clone()).contains(HYBRID_MATCH), "the sparse channel must miss the paraphrase");
    let _embedding = crate::memory::install_fixture_embeddings(&context, hybrid_fixture_embeddings);
    let _ = crate::memory::run_migration_once(
        &context,
        &std::sync::atomic::AtomicBool::new(false),
        None,
    );
    let block = hybrid_preview(context);
    assert!(block.contains(HYBRID_MATCH), "a Chinese paraphrase must reach the console preview");
    assert!(!block.contains("样本周末整理书柜"), "an unrelated vector must stay below the relevance bar");
}

#[test]
fn hybrid_preview_limits_dense_recall_to_reader_scope() {
    let (_root, context) = hybrid_fixture("hybrid scope", HYBRID_QUESTION, &[
        ("group:101", "group", HYBRID_MATCH),
        ("group:303", "group", HYBRID_OTHER_GROUP),
        ("private:202", "private", HYBRID_PRIVATE),
        ("group:101", "group", HYBRID_ARCHIVED),
    ]);
    let _embedding = crate::memory::install_fixture_embeddings(&context, hybrid_fixture_embeddings);
    let _ = crate::memory::run_migration_once(
        &context,
        &std::sync::atomic::AtomicBool::new(false),
        None,
    );
    let block = hybrid_preview(context.clone());
    assert!(block.contains(HYBRID_MATCH), "the reader's own paraphrase must be recalled");
    assert!(
        [HYBRID_OTHER_GROUP, HYBRID_PRIVATE, HYBRID_ARCHIVED].iter().all(|content| !block.contains(*content)),
        "dense recall must obey reader scope and exclude private and archived rows"
    );

    let set_wildcard = |action| {
        let (port, server) = start_http_fixture(context.clone(), 1);
        let (status, body) = http_json(
            port, "POST", "/api/memory/acl", HYBRID_CONSOLE,
            Some(&json!({
                "action": action, "readerType": "session", "readerId": "group:101",
                "readType": "*", "readId": "*"
            }).to_string()),
        );
        server.join().unwrap();
        assert_eq!(status, 200, "{body}");
    };
    {
        let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
        conn.execute(
            "UPDATE memory SET archived = 1 WHERE content = ?1",
            [HYBRID_MATCH],
        )
        .unwrap();
    }
    set_wildcard("grant");
    let granted = hybrid_preview(context.clone());
    assert!(granted.contains(HYBRID_OTHER_GROUP), "a grant must make the matching group row eligible");
    assert!(!granted.contains(HYBRID_PRIVATE), "a wildcard grant must still exclude another conversation's private row");
    assert!(!granted.contains(HYBRID_ARCHIVED), "a wildcard grant must still exclude archived rows");
    set_wildcard("revoke");
    assert!(!hybrid_preview(context).contains(HYBRID_OTHER_GROUP), "a cached vector must obey grant revocation");
}

#[test]
fn hybrid_preview_falls_back_to_sparse_when_embedding_fails() {
    let (_root, context) = hybrid_fixture("hybrid fallback", "周末登山看日出", &[
        ("group:101", "group", "周末登山看日出"),
    ]);
    let _embedding = crate::memory::install_fixture_embeddings(&context, |_| None);
    let block = hybrid_preview(context);
    assert!(block.contains("周末登山看日出"), "unavailable embeddings must preserve lexical recall");
}

#[test]
fn hybrid_preview_survives_model_load_error_and_panic() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    for panics in [false, true] {
        let lexical = "周末登山看日出";
        let (_root, context) = hybrid_fixture(
            "hybrid load failure",
            lexical,
            &[("group:101", "group", lexical)],
        );
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&loads);
        let _loader = crate::memory::install_fixture_embedding_loader(&context, move || {
            counted.fetch_add(1, Ordering::SeqCst);
            assert!(!panics, "synthetic runtime incompatibility");
            None
        });
        for _ in 0..2 {
            assert!(
                hybrid_preview(context.clone()).contains(lexical),
                "a loader failure must preserve the wake's sparse recall"
            );
        }
        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "a caught loader failure is cached, including a panic"
        );
    }
}

#[test]
fn hybrid_preview_retries_failed_load_after_model_files_change() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (_root, context) = hybrid_fixture(
        "hybrid load retry",
        HYBRID_QUESTION,
        &[("group:101", "group", HYBRID_MATCH)],
    );
    let loads = AtomicUsize::new(0);
    let _loader = crate::memory::install_fixture_embedding_loader(&context, move || {
        (loads.fetch_add(1, Ordering::SeqCst) > 0).then_some(hybrid_fixture_embeddings)
    });
    assert!(!hybrid_preview(context.clone()).contains(HYBRID_MATCH));
    assert!(
        !hybrid_preview(context.clone()).contains(HYBRID_MATCH),
        "an unchanged failed model must not be reloaded on the next wake"
    );
    context
        .write_atomic(
            RuntimeArea::Resources,
            "recall/multilingual-e5-small/tokenizer.json",
            b"new artifact",
        )
        .unwrap();
    let _ = crate::memory::run_migration_once(
        &context,
        &std::sync::atomic::AtomicBool::new(false),
        None,
    );
    assert!(
        hybrid_preview(context).contains(HYBRID_MATCH),
        "changing one model file must permit a new load"
    );
}

fn write_hybrid_row(conn: &rusqlite::Connection, content: &str) {
    crate::memory::write_memory(
        conn,
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: "group:101",
            scope: "group",
            kind: "fact",
            subject: None,
            content,
            tags: None,
            source: "fixture",
            importance: 0.5,
        },
    )
    .unwrap();
}

#[test]
fn hybrid_preview_reads_committed_rows_while_the_wal_writer_stays_open() {
    use std::time::Instant;

    let (_root, context) = hybrid_fixture("open idle writer", HYBRID_QUESTION, &[]);
    let cfg = context.load_config().unwrap();
    let writer = crate::memory::open_ready_for_runtime(&context).unwrap();
    writer.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
    write_hybrid_row(&writer, HYBRID_QUESTION);
    assert!(writer.is_autocommit());
    assert!(context.data_dir().join("memory.db-wal").metadata().unwrap().len() > 0);
    let version = || writer.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0)).unwrap();
    let before = version();
    let deadline = Instant::now() + crate::briefing::WAKE_RECALL_BUDGET;
    let store = crate::memory::open_read_only_for_wake(&context, &cfg, deadline).unwrap();
    assert!(store.conn().is_readonly(rusqlite::MAIN_DB).unwrap());
    let rows = store.for_reader("group:101").visible_hits_by_ids_within(
        &[1], crate::prompt::now_ms(), Some(deadline),
    ).unwrap();
    drop(store);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, HYBRID_QUESTION);
    let _encoder = crate::memory::install_fixture_embeddings(&context, |_| None);
    assert!(hybrid_preview(context).contains(HYBRID_QUESTION));
    assert!(writer.is_autocommit());
    assert_eq!(before, version(), "preview wrote to the live database");
}

#[test]
fn hybrid_preview_backfills_past_bad_rows_and_keeps_cached_hits() {
    let later_match = "幼童遇到风暴应远离窗户";
    let (_root, context) = hybrid_fixture(
        "hybrid backfill failures",
        HYBRID_QUESTION,
        &[("group:101", "group", HYBRID_MATCH)],
    );
    let _encoder = crate::memory::install_fixture_embeddings(&context, |texts| {
        let mut vectors = hybrid_fixture_embeddings(texts)?;
        for (text, vector) in texts.iter().zip(&mut vectors) {
            if text.contains("坏样本错误") {
                return None;
            }
            if text.contains("坏样本非有限") {
                vector[0] = f32::NAN;
            }
            if text.contains("坏样本零") {
                vector.fill(0.0);
            }
            assert!(!text.contains("坏样本异常"), "synthetic inference panic");
        }
        Some(vectors)
    });
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(crate::memory::run_migration_once(&context, &stop, None).unwrap().complete);
    assert!(hybrid_preview(context.clone()).contains(HYBRID_MATCH));

    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    write_hybrid_row(&conn, later_match);
    for index in 0..16 {
        let kind = ["错误", "非有限", "零", "异常"][index % 4];
        write_hybrid_row(&conn, &format!("坏样本{kind} {index}"));
    }
    conn.execute_batch(
        "CREATE TRIGGER fixture_block_cache BEFORE INSERT ON memory_embedding_cache
                        BEGIN SELECT RAISE(ABORT, 'synthetic cache write failure'); END;",
    )
    .unwrap();
    let failure = crate::memory::run_migration_once(&context, &stop, None)
        .expect_err("the trigger must abort cache publication");
    assert!(failure.contains("synthetic cache write failure"), "unexpected failure: {failure}");
    // Keep the writer open to exercise the live WAL reader after rollback.
    assert!(conn.is_autocommit());
    assert!(
        hybrid_preview(context.clone()).contains(HYBRID_MATCH),
        "a failed cache write must preserve previously cached hits"
    );
    conn.execute_batch("DROP TRIGGER fixture_block_cache;")
        .unwrap();

    assert!(crate::memory::run_migration_once(&context, &stop, None).unwrap().complete);
    assert!(crate::memory::run_migration_once(&context, &stop, None).unwrap().complete);
    {
        let c = crate::memory::open_ready_for_runtime(&context).unwrap();
        c.execute(
            "UPDATE memory SET archived = 1 WHERE content = ?1",
            [HYBRID_MATCH],
        )
        .unwrap();
    }
    let next = hybrid_preview(context);
    assert!(conn.is_autocommit());
    assert!(
        next.contains(later_match),
        "bad vectors must not starve older rows across migration runs"
    );
    assert!(
        !next.contains("坏样本"),
        "failed, non-finite and zero vectors must stay unranked"
    );
}

#[test]
fn hybrid_preview_caps_inference_wait_and_preserves_cached_hits() {
    use std::{
        sync::{atomic::AtomicBool, mpsc, Arc},
        time::{Duration, Instant},
    };

    let later_match = "幼童遇到风暴应远离窗户";
    let (_root, context) = hybrid_fixture(
        "hybrid inference budget",
        HYBRID_QUESTION,
        &[("group:101", "group", HYBRID_MATCH)],
    );
    let db = crate::memory::db_path_for_runtime(&context).unwrap();
    let (release, wait) = mpsc::channel();
    let (write_result, writer) = mpsc::channel();
    let (retired, retirement) = mpsc::channel();
    let mut stall = true;
    let _encoder = crate::memory::install_fixture_embeddings(&context, move |texts| {
        if stall && texts.iter().any(|text| text.contains(later_match)) {
            stall = false;
            let result = rusqlite::Connection::open(&db).and_then(|conn| {
                conn.busy_timeout(Duration::ZERO)?;
                conn.execute_batch("BEGIN IMMEDIATE; COMMIT;")
            });
            write_result.send((Instant::now(), result)).unwrap();
            let signal = wait.recv_timeout(Duration::from_secs(5));
            retired.send((Instant::now(), signal)).unwrap();
        }
        hybrid_fixture_embeddings(texts)
    });
    let stop = AtomicBool::new(false);
    assert!(
        crate::memory::run_migration_once(&context, &stop, None)
            .unwrap()
            .complete
    );
    assert!(hybrid_preview(context.clone()).contains(HYBRID_MATCH));

    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    write_hybrid_row(&conn, "小孩害怕时先慢慢呼吸");
    write_hybrid_row(&conn, HYBRID_QUESTION);
    write_hybrid_row(&conn, later_match);
    drop(conn);
    let cfg = context.load_config().unwrap();
    let view = crate::model_view::with_blacklist_checked(&context, &cfg).unwrap();
    let state = context.read_social_state().unwrap();
    let conversation = &state["conversations"]["group:101"];
    let observe = |ctx: &RuntimeContext, label: &str| {
        let start = Instant::now();
        let preview = crate::briefing::preview_recall(ctx, &view, conversation, "group:101", start);
        let elapsed = start.elapsed();
        eprintln!(
            "{label} elapsed={elapsed:?} path={:?} ids={:?}",
            preview.recall_path, preview.recalled
        );
        assert!(
            preview.ok && elapsed <= Duration::from_millis(250),
            "{label}"
        );
        preview
    };
    let mut sparse = context.clone();
    sparse.shadow = Some(Arc::new(crate::eval::shadow::ShadowCapture::new_for_test(
        crate::prompt::now_ms(),
        false,
        None,
        None,
        her_memory::RecallConfig::default(),
    )));
    let baseline = observe(&sparse, "backfill-sparse");
    assert_eq!(
        baseline.recalled,
        [3, 2],
        "the later exact match must rank first"
    );
    let model = crate::memory::dense_model_for_wake(&context).unwrap();
    std::thread::scope(|scope| {
        // Dropping the sender also unblocks the scoped worker if an assertion unwinds.
        let unblock = release;
        let start = Instant::now();
        let migration = scope.spawn(|| crate::memory::run_migration_once(&context, &stop, None));
        let (admitted, write) = writer.recv_timeout(Duration::from_secs(2)).unwrap();
        write.expect("migration inference must leave the database writable");
        assert!(model.is_busy());
        for attempt in 1..=3 {
            let busy = observe(&context, &format!("backfill-busy-{attempt}"));
            assert_eq!(
                busy.recall_path,
                her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Busy,)
            );
            assert_eq!(busy.recalled, baseline.recalled);
            assert_eq!(busy.block, baseline.block);
        }
        let published = hybrid_preview(context.clone());
        assert_eq!(published, baseline.block);
        assert!(
            model.is_busy(),
            "backfill retired before the caller received the result"
        );
        unblock.send(()).unwrap();
        let (finished, signal) = retirement.recv_timeout(Duration::from_secs(2)).unwrap();
        signal.expect("the worker must see the explicit release");
        let status = migration.join().unwrap().unwrap();
        assert!(status.complete && !model.is_busy());
        eprintln!(
            "backfill entered={:?} retired={:?}",
            admitted.duration_since(start),
            finished.duration_since(start)
        );
    });
    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    assert_eq!(
        conn.execute("UPDATE memory SET archived=1 WHERE id>1", [])
            .unwrap(),
        3
    );
    drop(conn);
    assert!(
        hybrid_preview(context).contains(HYBRID_MATCH),
        "the earlier cached hit survived"
    );
}

#[test]
fn hybrid_preview_prefers_a_match_ranked_by_both_channels() {
    let overlap = "小孩害怕时，幼童遇到风暴需要拥抱";
    let (_root, context) = hybrid_fixture("hybrid fusion", HYBRID_QUESTION, &[
        ("group:101", "group", HYBRID_MATCH),
        ("group:101", "group", HYBRID_QUESTION),
        ("group:101", "group", overlap),
    ]);
    let _embedding = crate::memory::install_fixture_embeddings(&context, hybrid_fixture_embeddings);
    let _ = crate::memory::run_migration_once(
        &context,
        &std::sync::atomic::AtomicBool::new(false),
        None,
    );
    let block = hybrid_preview(context);
    let matches: Vec<_> = block.lines().filter(|line| line.starts_with("- [")).collect();
    assert!(
        matches.first().is_some_and(|line| line.contains(overlap)),
        "a match supported by both channels must rank ahead of sparse-only matches"
    );
    assert!(
        matches.get(1).is_some_and(|line| line.contains(HYBRID_QUESTION)),
        "sparse overlap match must also be preserved: {matches:?}"
    );
    assert_eq!(
        matches.len(),
        2,
        "Wave 1 two-tier RRF suppresses disjoint dense-only items on sparse-overlap queries: {matches:?}"
    );
}

#[test]
fn extraction_model_memory_write_cannot_borrow_the_explicit_console_maintenance_grant() {
    let (root, context) = fixture_runtime("temporary scoped writes", "fixture-console-token-17");
    let path = root.0.join("config/config.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cfg["memory"]["temporary"] = json!(true);
    std::fs::write(&path, cfg.to_string()).unwrap();
    context
        .write_atomic(
            RuntimeArea::Data,
            "social-v2.json",
            br#"{"conversations":{"private:7001":{"agentToken":"owner-token"}}}"#,
        )
        .unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let args =
        json!({"key":"private:7001","token":"owner-token","kind":"event","content":"private note"});
    let blocked = crate::memory_actions::tool_action_with_status(&context, "write", &args);
    assert_eq!(
        blocked.unwrap_err().0,
        403,
        "unbound tool dispatch must recheck the actual scope"
    );
    assert!(crate::memory_actions::prepare_tool_action(
        &context, "write", &args, crate::memory_actions::WriteLearning::Current, |_, _, _| Ok(()),
    ).is_err());
    let (port, server) = start_http_fixture(context.clone(), 1);
    let (status, body) = http_json_with_agent(
        port,
        "POST",
        "/api/memory/write",
        "fixture-console-token-17",
        Some("owner-token"),
        Some(&json!({"key":"private:7001","content":"explicit maintenance"}).to_string()),
    );
    server.join().unwrap();
    assert_eq!(status, 200, "{body}");
    let store = crate::memory::open_store(&context, &context.load_config().unwrap()).unwrap();
    let reader = store.for_reader("private:7001");
    let memories = reader.active_memories_for_hygiene().unwrap();
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].content, "explicit maintenance");
    assert!(reader.dated_events(None, 10).unwrap().is_empty());
}
