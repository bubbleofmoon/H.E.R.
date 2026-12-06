// The owner's chat settings tools (`settings_get`, `settings_set`) on registry settings (#149).
use super::*;

#[test]
fn settings_followups_model_id_chat_requirement_passes_the_denied_term_check() {
    let setting = crate::settings::find("webSearch.model").unwrap();
    let requirement = setting.chat_requirement();
    let denied = crate::model_text_policy::denied_terms(&requirement);
    assert!(denied.is_empty(), "model-id chat requirement contains denied terms: {denied:?}");
}

const CHAT_WRITE_REFUSED: &str = "禁止在对话中更改此项（仅允许调整 settings_get 列出的配置；白名单、访问令牌及路径类须本地修改）";
const CHAT_STORE_UNAVAILABLE: &str = "设置存储暂时不可用，这次没有改动";
const CHAT_OWNER_ONLY: &str = "配置调整仅限管理员私聊";

/// What the model reads back from one chat settings tool call, as the MCP server renders it.
fn chat_text(context: &RuntimeContext, tool: &str, fields: Value) -> String {
    let outcome = crate::mcp::call_prepared(tool, &owner_chat_args(fields), context);
    outcome["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn chat_settings_set_validates_and_audits_through_the_registry() {
    let mut now = 1_790_000_000_000_i64;
    let _clock = TestClockGuard::install(now);
    let (root, context) = chat_fixture("chat settings set");
    let config_path = root.0.join("config/config.json");
    let stored_file = std::fs::read(&config_path).unwrap();
    let text = chat_text(&context, "settings_set", json!({"settingKey": CHAT_NAME, "value": 4500}));
    assert_eq!(text, format!("已改 {CHAT_NAME} = 4500。下次唤醒时生效"));
    assert_eq!(next_use_quiet(&context), Some(4500), "the next use reads the chat's value");
    assert_eq!(quiet_view(&context)["stored"], 4500, "the console shows the chat's value");
    assert_eq!(file_quiet(&root), Some(4500), "a registry setting is written to the store and back into config.json");
    assert_eq!(std::fs::read(pre_settings_copy(&root)).unwrap(), stored_file, "config.json from before the first write is kept");
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0]["actor"].clone(), rows[0]["source"].clone()), (json!("owner"), json!("chat")));
    assert_eq!((rows[0]["scope"].clone(), rows[0]["key"].clone()), (json!("global"), json!(QUIET_KEY)));
    assert_eq!((rows[0]["old"].clone(), rows[0]["new"].clone()), (Value::Null, json!("4500")));

    let reply = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 4500})).unwrap();
    assert_eq!((reply["value"].clone(), reply["changed"].clone(), reply["hot"].clone()), (json!(4500), json!(false), json!(true)));
    assert_eq!(audit_rows(&root).len(), 1, "the same value again is not a change");
    let padded = format!(" {CHAT_NAME} ");
    let reply = chat(&context, "settings-set", json!({"settingKey": padded, "value": 1})).unwrap();
    assert_eq!((reply["key"].clone(), reply["value"].clone(), reply["changed"].clone()), (json!(CHAT_NAME), json!(1), json!(true)));
    let reply = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 30000})).unwrap();
    assert_eq!(reply["value"], 30000);
    assert!(reply.get("mirrorError").is_none(), "a write-back that succeeded adds nothing: {reply}");

    // An invalid value is refused under the chat's name with the registry's bounds, and changes nothing.
    let requirement = format!("{CHAT_NAME} 必须是 1 到 30000 的整数");
    for value in [
        json!(0),
        json!(30001),
        json!(-1),
        json!(4500.5),
        json!(3000.0),
        json!("4500"),
        json!(true),
        Value::Null,
        json!([4500]),
        json!({"ms": 4500}),
        json!(1e30),
        json!(u64::MAX),
        json!("x".repeat(100_000)),
    ] {
        now += 10_000;
        crate::console::test_clock::set(now);
        let refused = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": value.clone()}));
        assert_eq!(refused, Err(requirement.clone()), "{}", &value.to_string()[..value.to_string().len().min(40)]);
    }
    now += 10_000;
    crate::console::test_clock::set(now);
    assert_eq!(chat(&context, "settings-set", json!({"settingKey": CHAT_NAME})), Err(requirement.clone()), "no value");
    now += 10_000;
    crate::console::test_clock::set(now);
    let refusal = chat_text(&context, "settings_set", json!({"settingKey": CHAT_NAME, "value": 0}));
    assert_eq!(refusal, format!("改配置失败：{requirement}"));
    for model_text in [&text, &refusal] {
        assert!(crate::model_text_policy::denied_terms(model_text).is_empty(), "{model_text}");
    }
    // Only the configuration path names it: not the registry key, the pointer, another case, a parent or a child.
    for name in [QUIET_KEY, "/socialV2/reply/wakeQuietMs", "SOCIALV2.REPLY.WAKEQUIETMS", "socialV2.reply", "socialV2", "socialV2.reply.wakeQuietMs.x"] {
        now += 10_000;
        crate::console::test_clock::set(now);
        let refused = chat(&context, "settings-set", json!({"settingKey": name, "value": 4500}));
        assert_eq!(refused, Err(CHAT_WRITE_REFUSED.to_string()), "{name}");
    }
    // Only the owner's private chat writes: not a group chat's token, nor that token presented for the owner's chat.
    for (key, token) in [("group:101", GROUP_CHAT_TOKEN), (OWNER_CHAT, GROUP_CHAT_TOKEN), (OWNER_CHAT, "")] {
        let args = json!({"key": key, "token": token, "settingKey": CHAT_NAME, "value": 4500});
        assert_eq!(memory_tool_action(&context, "settings-set", &args), Err(CHAT_OWNER_ONLY.to_string()), "{key}");
    }
    assert_eq!(audit_rows(&root).len(), 3, "a refusal writes no audit row");
    assert_eq!(next_use_quiet(&context), Some(30000), "every refusal keeps the old value");
    assert_eq!(file_quiet(&root), Some(30000), "config.json holds the last stored value");
}

#[test]
fn chat_settings_get_reads_registry_settings_as_the_next_use_and_hides_everything_else() {
    let (root, context) = chat_fixture("chat settings get");
    // No stored and no file value: the registry default, in the list and alone.
    let all = chat(&context, "settings-get", json!({})).unwrap();
    assert_eq!(all["settings"][CHAT_NAME], 3000, "{all}");
    assert!(all["writable"].as_array().unwrap().contains(&json!(CHAT_NAME)), "{all}");
    let one = chat(&context, "settings-get", json!({"settingKey": CHAT_NAME})).unwrap();
    assert_eq!(one, json!({"ok": true, "key": CHAT_NAME, "writable": true, "value": 3000}));
    assert_eq!(chat_text(&context, "settings_get", json!({"settingKey": CHAT_NAME})), format!("{CHAT_NAME} = 3000"));
    let listed = chat_text(&context, "settings_get", json!({}));
    assert!(listed.lines().any(|line| line == format!("{CHAT_NAME} = 3000")), "{listed}");

    // The file's value, a stored value over it, then a stored value the registry refuses: always what the next use reads.
    let read = |context: &RuntimeContext| chat(context, "settings-get", json!({"settingKey": CHAT_NAME})).unwrap()["value"].clone();
    let listed = |context: &RuntimeContext| chat(context, "settings-get", json!({})).unwrap()["settings"][CHAT_NAME].clone();
    write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": 9000, "apiKey": "fixture-reply-value-149"}}));
    assert_eq!((read(&context), listed(&context)), (json!(9000), json!(9000)));
    assert_eq!(next_use_quiet(&context), Some(9000));
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert_eq!((read(&context), listed(&context)), (json!(4500), json!(4500)), "a stored value wins over the file's");
    assert_eq!(next_use_quiet(&context), Some(4500));
    StoreProbe::at(&root.0).set_value("reply.wakeQuietMs", "50000");
    assert_eq!(
        (read(&context), listed(&context)),
        (json!(4500), json!(4500)),
        "a stored value the registry refuses is not applied; the file's written-back value is read"
    );
    assert_eq!(next_use_quiet(&context), Some(4500));
    write_config(&root, |config| config["socialV2"] = json!({"reply": {"wakeQuietMs": 90000, "apiKey": "fixture-reply-value-149"}}));
    assert_eq!((read(&context), listed(&context)), (json!(3000), json!(3000)), "an out-of-bounds file value reads as the default");
    assert_eq!(next_use_quiet(&context), Some(3000));

    // Nothing else reads: not the registry key, the pointer, a parent, a sibling, a secret beside it or a long name.
    let long = "x".repeat(10_000);
    for name in [
        QUIET_KEY,
        "/socialV2/reply/wakeQuietMs",
        "SOCIALV2.REPLY.WAKEQUIETMS",
        "socialV2.reply",
        "socialV2",
        "socialV2.reply.apiKey",
        "socialV2.reply.quietMinMs",
        long.as_str(),
    ] {
        let refused = chat(&context, "settings-get", json!({"settingKey": name}));
        assert_eq!(refused, Err(SETTINGS_READ_REFUSED.to_string()), "{}", &name[..name.len().min(40)]);
    }
    let listed = chat_text(&context, "settings_get", json!({}));
    assert!(!listed.contains("fixture-") && !listed.contains("apiKey"), "{listed}");
    let all = chat(&context, "settings-get", json!({})).unwrap();
    assert!(!all.to_string().contains("fixture-"), "{all}");
    for name in all["writable"].as_array().unwrap() {
        assert!(!crate::config_tx::setting_is_secret(name.as_str().unwrap()), "{name}");
    }
}

#[test]
fn chat_settings_answer_store_trouble_without_its_details() {
    // A store this release cannot use: not a database, a newer schema, a leftover journal.
    for trouble in ["garbage", "newer", "journal"] {
        let (root, context) = chat_fixture(&format!("chat settings trouble {trouble}"));
        match trouble {
            "garbage" => std::fs::write(settings_db(&root), vec![b'x'; 4096]).unwrap(),
            "newer" => StoreProbe::at(&root.0).build("CREATE TABLE later (x INTEGER); PRAGMA user_version=4;"),
            _ => {
                StoreProbe::at(&root.0).build("CREATE TABLE scratch (x INTEGER); DROP TABLE scratch;");
                std::fs::write(root.0.join("data/settings.db-journal"), vec![0xff_u8; 512]).unwrap();
            }
        }
        let before = std::fs::read(settings_db(&root)).unwrap();
        let text = chat_text(&context, "settings_set", json!({"settingKey": CHAT_NAME, "value": 4500}));
        assert_eq!(text, format!("改配置失败：{CHAT_STORE_UNAVAILABLE}"), "{trouble}");
        assert!(crate::model_text_policy::denied_terms(&text).is_empty(), "{trouble}: {text}");
        assert_eq!(std::fs::read(settings_db(&root)).unwrap(), before, "{trouble}: the store keeps every byte");
        let read = chat(&context, "settings-get", json!({"settingKey": CHAT_NAME})).unwrap();
        assert_eq!(read["value"], 3000, "{trouble}: a read shows what the next use reads");
        assert_eq!(next_use_quiet(&context), Some(3000), "{trouble}");
    }
    // A change cut off before its audit row (a crash midway) leaves no value and no row; the next change continues.
    let (root, context) = chat_fixture("chat settings cut off");
    assert_eq!(chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 4500})).unwrap()["value"], 4500);
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let cut = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 5000}));
    assert_eq!(cut, Err(CHAT_STORE_UNAVAILABLE.to_string()));
    assert_eq!(next_use_quiet(&context), Some(4500), "the cut-off change left no value");
    assert_eq!(audit_rows(&root).len(), 1, "and no audit row");
    assert_eq!(chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 5000})).unwrap()["value"], 5000);
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[1]["old"].clone(), rows[1]["new"].clone()), (json!("4500"), json!("5000")));
}

#[test]
fn chat_settings_and_the_console_write_one_setting_at_once() {
    let (root, context) = chat_fixture("chat settings concurrent");
    let (from_chat, from_console) = std::thread::scope(|scope| {
        let from_chat = scope.spawn(|| chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 4000})));
        let from_console =
            scope.spawn(|| crate::settings::apply(&context, QUIET_KEY, &json!(5000), "administrator", "console"));
        (from_chat.join().unwrap(), from_console.join().unwrap())
    });
    assert_eq!(from_chat.unwrap()["changed"], true);
    assert!(from_console.unwrap().changed);
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let mut sources: Vec<String> = rows.iter().map(|row| row["source"].as_str().unwrap().to_string()).collect();
    sources.sort();
    assert_eq!(sources, ["chat", "console"]);
    assert_eq!(rows[1]["old"], rows[0]["new"], "the later writer saw the earlier commit");
    let last: i64 = rows[1]["new"].as_str().unwrap().parse().unwrap();
    assert_eq!(next_use_quiet(&context), Some(last));
    assert_eq!(chat(&context, "settings-get", json!({"settingKey": CHAT_NAME})).unwrap()["value"], last);
}

#[test]
fn chat_settings_legacy_set_replies_without_the_value() {
    let (_root, context) = chat_fixture("chat settings legacy reply");
    // A config.json setting the owner writes: the model's reply names the key, never the value the owner sent.
    let text = chat_text(&context, "settings_set", json!({"settingKey": "role.maxInjectChars", "value": 5000}));
    assert_eq!(text, "已改 role.maxInjectChars。已立即生效", "{text}");
    assert!(!text.contains("5000"), "{text}");
    assert!(crate::model_text_policy::denied_terms(&text).is_empty(), "{text}");

    let refused = chat_text(&context, "settings_set", json!({"settingKey": "role.maxInjectChars", "value": "owner raw marker"}));
    assert_eq!(refused, "改配置失败：role.maxInjectChars 必须是 1000 到 20000 的整数", "{refused}");
    assert!(!refused.contains("owner raw marker"), "{refused}");
    assert!(crate::model_text_policy::denied_terms(&refused).is_empty(), "{refused}");
}

#[test]
fn chat_settings_writable_validates_bounds_and_rejects_invalid_values() {
    let mut now = 1_790_000_000_000_i64;
    let _clock = TestClockGuard::install(now);
    let (root, context) = chat_fixture("chat settings writable validation");

    for (key, min, max, valid_sample) in [
        ("socialV2.context.wakeMaxChars", 500_i64, 20_000_i64, 8000_i64),
        ("socialV2.context.wakeRecentLimit", 0_i64, 20_i64, 6_i64),
        ("role.maxInjectChars", 1000_i64, 20_000_i64, 7000_i64),
    ] {
        let requirement = format!("{key} 必须是 {min} 到 {max} 的整数");
        let before = std::fs::read(root.0.join("config/config.json")).unwrap();
        let mut invalid_values = vec![
            json!(min - 1),
            json!(max + 1),
            json!(-1),
            json!(format!("{valid_sample}")),
            json!("abc"),
            json!("owner raw marker"),
            json!(true),
            Value::Null,
            json!(6000.5),
            json!(6000.0),
            json!([valid_sample]),
            json!({"value": valid_sample}),
        ];
        if min > 0 {
            invalid_values.push(json!(0));
        }
        for invalid in invalid_values {
            now += 15_000;
            crate::console::test_clock::set(now);
            let refused = chat(&context, "settings-set", json!({"settingKey": key, "value": invalid.clone()}));
            assert_eq!(refused, Err(requirement.clone()), "{key} should reject {invalid}");
            assert_eq!(
                std::fs::read(root.0.join("config/config.json")).unwrap(),
                before,
                "{key} invalid value {invalid} must not mutate config.json"
            );
        }
        now += 15_000;
        crate::console::test_clock::set(now);
        let refusal_text = chat_text(&context, "settings_set", json!({"settingKey": key, "value": "owner raw marker"}));
        assert_eq!(refusal_text, format!("改配置失败：{requirement}"), "{key}");
        assert!(!refusal_text.contains("owner raw marker"), "{refusal_text}");

        for ok_value in [min, valid_sample, max] {
            now += 15_000;
            crate::console::test_clock::set(now);
            let reply = chat(&context, "settings-set", json!({"settingKey": key, "value": ok_value}))
                .unwrap_or_else(|e| panic!("{key}={ok_value} failed: {e}"));
            assert_eq!(reply["key"], key);
            assert_eq!(reply["value"], ok_value);
        }
    }

    let cfg = stored_config(&root);
    assert_eq!(cfg["socialV2"]["context"]["wakeMaxChars"], 20_000);
    assert_eq!(cfg["socialV2"]["context"]["wakeRecentLimit"], 20);
    assert_eq!(cfg["role"]["maxInjectChars"], 20_000);
}

#[test]
fn chat_settings_come_from_the_registry_and_are_never_secret() {
    let (_root, context) = chat_fixture("chat settings registry");
    let all = chat(&context, "settings-get", json!({})).unwrap();
    let offered: Vec<String> =
        all["writable"].as_array().unwrap().iter().map(|name| name.as_str().unwrap().to_string()).collect();
    let registry: Vec<_> = crate::settings::registry().collect();
    assert!(registry.iter().any(|setting| setting.chat), "the registry has a chat setting");
    for setting in registry.iter().filter(|setting| setting.chat) {
        let name = setting.chat_name();
        assert!(offered.contains(&name), "{name} is marked chat but settings_get does not offer it: {offered:?}");
        assert_eq!(crate::settings::chat_setting(&name).map(|found| found.key), Some(setting.key), "{name}");
        assert!(
            setting.pointer.split('/').skip(1).all(|part| !part.contains('.')),
            "{}: a dot in a member name makes the chat name ambiguous",
            setting.pointer
        );
        assert!(
            !crate::config_tx::setting_is_secret(&name)
                && !crate::config_tx::setting_is_secret(setting.key),
            "{name} is a secret"
        );
        let lower = name.to_lowercase();
        for refused in ["allow", "token", "secret", "password", "path", "ownerqq", "consoletoken"] {
            assert!(!lower.contains(refused), "{name} names {refused}");
        }
        assert!(!name.starts_with("dsh.") && !name.starts_with("snowluma."), "{name}");
    }
    for setting in registry.iter().filter(|setting| !setting.chat) {
        let name = setting.chat_name();
        assert!(!offered.contains(&name) && crate::settings::chat_setting(&name).is_none(), "{} is not for the chat", setting.key);
    }
    // A path in both lists would be written to config.json under the store's value, and lost.
    for path in SETTINGS_WRITABLE {
        let pointer = format!("/{}", path.replace('.', "/"));
        assert!(
            registry.iter().all(|setting| setting.pointer != pointer && setting.chat_name() != path),
            "{path} is registered: mark its registry setting chat and delete it from SETTINGS_WRITABLE"
        );
    }
}

#[test]
fn chat_settings_set_reply_carries_a_failed_write_back_as_a_fixed_text() {
    let (root, context) = chat_fixture("chat settings mirror error");
    assert_eq!(chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 4500})).unwrap()["value"], 4500);
    // The write-back's own error names files, so the chat gets one fixed text; the change stands.
    crate::settings::FAIL_WRITE_BACK.with(|fail| fail.set(true));
    let reply = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 5000})).unwrap();
    assert_eq!((reply["value"].clone(), reply["changed"].clone()), (json!(5000), json!(true)));
    assert_eq!(reply["mirrorError"], SETTINGS_MIRROR_UNFINISHED, "{reply}");
    assert_eq!(reply["note"], format!("下次唤醒时生效；{SETTINGS_MIRROR_UNFINISHED}"), "{reply}");
    assert_eq!(next_use_quiet(&context), Some(5000));
    assert_eq!(file_quiet(&root), Some(4500), "config.json still holds the earlier value");
    crate::settings::FAIL_WRITE_BACK.with(|fail| fail.set(true));
    let text = chat_text(&context, "settings_set", json!({"settingKey": CHAT_NAME, "value": 6000}));
    assert_eq!(text, format!("已改 {CHAT_NAME} = 6000。下次唤醒时生效；{SETTINGS_MIRROR_UNFINISHED}"));
    assert!(!text.contains("config.json") && !text.contains("runtime config"), "{text}");
    assert!(crate::model_text_policy::denied_terms(&text).is_empty(), "{text}");
    let reply = chat(&context, "settings-set", json!({"settingKey": CHAT_NAME, "value": 6000})).unwrap();
    assert_eq!(reply["changed"], false);
    assert!(reply.get("mirrorError").is_none(), "{reply}");
    assert_eq!(file_quiet(&root), Some(6000), "the next settings change finished the write-back");
}

const CHAT_RATE_LIMITED: &str = "配置修改过于频繁，请稍后再试";

struct TestClockGuard;

impl TestClockGuard {
    fn install(start_ms: i64) -> Self {
        crate::console::test_clock::install(start_ms, |_| {});
        Self
    }
}

impl Drop for TestClockGuard {
    fn drop(&mut self) {
        crate::console::test_clock::uninstall();
    }
}

#[test]
fn chat_settings_set_rate_limits_rapid_writes_and_isolates_scope_conversation_and_auth() {
    let t0 = 1_790_000_000_000_i64;
    let _clock = TestClockGuard::install(t0);
    let (root, context) = chat_fixture("chat settings rate cap");

    // 1. Unauthorized callers must be rejected with 403 and must NOT consume the owner's write quota.
    for (key, token) in [
        ("group:101", GROUP_CHAT_TOKEN),
        (OWNER_CHAT, GROUP_CHAT_TOKEN),
        (OWNER_CHAT, ""),
    ] {
        for _ in 0..4 {
            let args = json!({"key": key, "token": token, "settingKey": CHAT_NAME, "value": 4500});
            assert_eq!(
                crate::memory_actions::tool_action_with_status(&context, "settings-set", &args),
                Err((403, CHAT_OWNER_ONLY.to_string())),
                "{key}"
            );
        }
    }

    // 2. The owner's first 6 rapid writes within the window succeed.
    for i in 1..=6 {
        let body = json!({"key": OWNER_CHAT, "settingKey": CHAT_NAME, "value": 4000 + i});
        let (status, reply) = agent_request(
            &context,
            "POST",
            "/api/memory/settings-set",
            Some(&body),
            OWNER_CHAT_TOKEN,
        );
        assert_eq!(status, 200, "write {i} should succeed: {reply}");
    }
    let db_before = std::fs::read(settings_db(&root)).unwrap();
    let cfg_before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let audit_before = audit_rows(&root).len();
    assert_eq!(audit_before, 6);

    // 3. The 7th rapid write for the same (runtime, conversation) is refused with 429 and fixed message,
    //    without touching settings.db, config.json, or the audit table.
    let (status, reply) = agent_request(
        &context,
        "POST",
        "/api/memory/settings-set",
        Some(&json!({"key": OWNER_CHAT, "settingKey": CHAT_NAME, "value": 4007})),
        OWNER_CHAT_TOKEN,
    );
    assert_eq!(status, 429, "7th write must be rate-limited: {reply}");
    assert_eq!(reply["error"], CHAT_RATE_LIMITED, "{reply}");
    assert_eq!(std::fs::read(settings_db(&root)).unwrap(), db_before, "settings.db must remain unchanged");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), cfg_before, "config.json must remain unchanged");
    assert_eq!(audit_rows(&root).len(), audit_before, "no audit row on 429");
    assert_eq!(next_use_quiet(&context), Some(4006));

    // 4. Read and memory actions are NOT throttled when settings-set is rate-limited.
    assert_eq!(
        chat(&context, "settings-get", json!({"settingKey": CHAT_NAME})).unwrap()["value"],
        4006
    );
    let mem_write = crate::memory_actions::tool_action_with_status(
        &context,
        "write",
        &json!({"key": OWNER_CHAT, "token": OWNER_CHAT_TOKEN, "content": "rate cap does not block memory"}),
    );
    assert!(mem_write.is_ok(), "memory write must not be throttled: {mem_write:?}");

    // 5. Via MCP settings_set, rate limit surfaces as isError: true, structuredContent.class == "refusal", fixed text.
    let outcome = crate::mcp::call_prepared(
        "settings_set",
        &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4008})),
        &context,
    );
    assert_eq!(outcome["isError"], true, "{outcome}");
    assert_eq!(outcome["structuredContent"]["class"], "refusal", "{outcome}");
    let text = outcome["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, format!("改配置失败：{CHAT_RATE_LIMITED}"), "{outcome}");
    assert!(crate::model_text_policy::denied_terms(text).is_empty(), "{text}");

    // 6. Another runtime root with the same conversation key is NOT throttled.
    let (_other_root, other_ctx) = chat_fixture("chat settings rate cap other root");
    let other_reply = crate::memory_actions::tool_action_with_status(
        &other_ctx,
        "settings-set",
        &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4100})),
    );
    assert!(other_reply.is_ok(), "other runtime root must not be throttled: {other_reply:?}");

    // 7. Another conversation key on the SAME runtime root is NOT throttled.
    let other_owner = "private:7002";
    let other_token = "fixture-owner-chat-token-7002";
    write_config(&root, |cfg| cfg["ownerQQ"] = json!(7002));
    let mut state = context.read_social_state().unwrap();
    state["conversations"][other_owner] = json!({"agentToken": other_token});
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes())
        .unwrap();
    let other_conv_reply = crate::memory_actions::tool_action_with_status(
        &context,
        "settings-set",
        &json!({"key": other_owner, "token": other_token, "settingKey": CHAT_NAME, "value": 4200}),
    );
    assert!(other_conv_reply.is_ok(), "other conversation key must not be throttled: {other_conv_reply:?}");

    // Restore original ownerQQ = 7001 and verify clock advance restores OWNER_CHAT's quota.
    write_config(&root, |cfg| cfg["ownerQQ"] = json!(7001));
    crate::console::test_clock::set(t0 + 9_999);
    assert_eq!(
        crate::memory_actions::tool_action_with_status(
            &context,
            "settings-set",
            &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4300})),
        ),
        Err((429, CHAT_RATE_LIMITED.to_string())),
        "before 10s replenish interval expires, still limited"
    );
    crate::console::test_clock::set(t0 + 10_000);
    assert!(
        crate::memory_actions::tool_action_with_status(
            &context,
            "settings-set",
            &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4301})),
        )
        .is_ok(),
        "advancing clock by 10s replenishes 1 write slot"
    );
    assert_eq!(
        crate::memory_actions::tool_action_with_status(
            &context,
            "settings-set",
            &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4302})),
        ),
        Err((429, CHAT_RATE_LIMITED.to_string())),
        "immediate second write after 1-slot replenish is still limited"
    );
    crate::console::test_clock::set(t0 + 70_000);
    for i in 1..=6 {
        assert!(
            crate::memory_actions::tool_action_with_status(
                &context,
                "settings-set",
                &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 4400 + i})),
            )
            .is_ok(),
            "full 60s advance restores full burst (call {i})"
        );
    }
}

#[cfg(feature = "parity-clock")]
#[test]
fn chat_settings_set_rate_limit_follows_parity_clock_advance_file() {
    const WORKER: &str = "HER_CHAT_SETTINGS_PARITY_CLOCK_WORKER";
    if std::env::var_os(WORKER).is_some() {
        let advance_file = std::path::PathBuf::from(std::env::var_os("HER_PARITY_ADVANCE_FILE").unwrap());
        let (_root, context) = chat_fixture("chat settings parity clock worker");
        for i in 1..=6 {
            crate::memory_actions::tool_action_with_status(
                &context,
                "settings-set",
                &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 5000 + i})),
            )
            .unwrap();
        }
        assert_eq!(
            crate::memory_actions::tool_action_with_status(
                &context,
                "settings-set",
                &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 5007})),
            ),
            Err((429, CHAT_RATE_LIMITED.to_string())),
        );
        let tmp = advance_file.with_extension("tmp");
        std::fs::write(&tmp, b"60000").unwrap();
        std::fs::rename(&tmp, &advance_file).unwrap();
        let after = crate::memory_actions::tool_action_with_status(
            &context,
            "settings-set",
            &owner_chat_args(json!({"settingKey": CHAT_NAME, "value": 5008})),
        );
        assert!(after.is_ok(), "advancing HER_PARITY_ADVANCE_FILE must restore quota: {after:?}");
        return;
    }

    let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
        "her-221-parity-clock-{}",
        crate::turn_ledger::mint_id("")
    )));
    std::fs::create_dir_all(&dir).unwrap();
    let advance_file = dir.join("advance.txt");
    let output = crate::subprocess::command_without_console(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "console::tests::settings_tests::chat::chat_settings_set_rate_limit_follows_parity_clock_advance_file",
            "--nocapture",
        ])
        .env(WORKER, "1")
        .env("HER_PARITY_EPOCH_MS", 1_790_000_000_000_i64.to_string())
        .env("HER_PARITY_ADVANCE_FILE", &advance_file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
