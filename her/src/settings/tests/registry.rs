// The registry: its entries, each checked through its kind, and the settings API routes that expose them.
use super::*;

#[test]
fn settings_registry_is_complete_and_agrees_with_its_reader() {
    let registry: Vec<_> = crate::settings::registry().collect();
    assert!(!registry.is_empty(), "the registry has settings");
    let mut keys: Vec<&str> = registry.iter().map(|setting| setting.key).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), registry.len(), "registry keys are unique");
    let mut pointers: Vec<&str> = registry.iter().map(|setting| setting.pointer).collect();
    pointers.sort();
    pointers.dedup();
    assert_eq!(pointers.len(), registry.len(), "registry pointers are unique");
    for setting in registry {
        assert!(!setting.label.is_empty() && !setting.hint.is_empty() && !setting.group.is_empty(), "{}", setting.key);
        assert!(matches!(setting.applies, "live" | "next wake" | "restart" | "not read yet"), "{}", setting.key);
        assert!(setting.pointer.starts_with('/') && !setting.pointer.contains('~'), "{}", setting.pointer);
        assert!(setting.pointer.split('/').skip(1).all(|name| !name.is_empty()), "{}", setting.pointer);
        assert!(!setting.secret || !setting.chat, "a credential cannot be chat-visible");
        // Each kind checks its own bounds, default and reader (`SettingKind::check_entry`).
        setting.kind.check_entry(setting);
    }
    // The registry owns the default and bounds the reader applies to the file (`wake_cfg_of`).
    let quiet = crate::settings::find(QUIET_KEY).expect("reply.wakeQuietMs is registered");
    let kind = quiet.kind.view();
    assert_eq!(kind["type"], "integer", "reply.wakeQuietMs is an integer setting");
    let (min, max) = (kind["min"].as_i64().unwrap(), kind["max"].as_i64().unwrap());
    let default = quiet.default_value().as_i64().unwrap();
    for ms in [min - 1, min, default, max, max + 1] {
        let config = json!({"socialV2": {"reply": {"wakeQuietMs": ms}}});
        let expected = quiet.normalize(&json!(ms)).and_then(|value| value.as_i64()).unwrap_or(default);
        assert_eq!(crate::wake_cfg_of(&config).reply_wake_quiet_ms, Some(expected), "{ms}");
    }
    assert_eq!(crate::wake_cfg_of(&json!({})).reply_wake_quiet_ms, Some(default));
}

#[test]
fn no_registry_setting_is_cached_on_the_config_stamp() {
    // `RuntimeContext::config_stamp` sees only the stored file. Values cached on it alone:
    // `console_access.rs` (`allowAllWhenEmpty`; its allow, deny and owner view is keyed on the store's mark too, #154)
    // and `history_log.rs` (`history`).
    let registry: Vec<_> = crate::settings::registry().collect();
    assert!(!registry.is_empty(), "the registry has settings");
    for setting in registry {
        for cached in ["/allowAllWhenEmpty", "/history"] {
            assert!(
                setting.pointer != cached && !setting.pointer.starts_with(&format!("{cached}/")),
                "{} is cached on the config stamp ({cached}); key that cache on the store too",
                setting.key
            );
        }
    }
}

#[test]
fn settings_page_lists_the_registry_and_sets_through_the_route() {
    let (root, context) = settings_fixture("settings page");
    let (status, _) = admin_request(&context, "GET", "/settings", None);
    assert_eq!(status, 200, "the SPA route is served behind the console front");
    let (status, body) = agent_request(&context, "GET", "/settings", None, "fixture-agent-token");
    assert_eq!(status, 403, "{body}");
    let view = quiet_view(&context);
    for field in ["key", "label", "hint", "value", "default", "applies"] {
        assert!(!view[field].is_null(), "the list route returns {field}");
    }
    assert_eq!(view["kind"]["min"], 1);
    let (status, body) = admin_request(&context, "GET", "/api/settings", None);
    assert_eq!(status, 200, "{body}");
    let model = body["settings"].as_array().unwrap().iter().find(|entry| entry["key"] == "harness.model").unwrap();
    assert_eq!(model["kind"], json!({"type": "model id", "maxChars": 200}));
    assert!(!settings_db(&root).exists(), "listing the registry creates no store");
    let request = json!({"setting": QUIET_KEY, "value": 4500});
    let (status, body) = admin_request(&context, "POST", "/api/settings/set", Some(&request));
    assert_eq!(status, 200, "{body}");
    assert_eq!(quiet_view(&context)["value"], 4500, "the next list shows the new value");
}

#[test]
fn harness_history_budget_settings_overlay_live_reads_and_reset_defaults() {
    let (_root, context) = settings_fixture("harness history budget");
    let cfg = context.load_config().unwrap();
    assert_eq!(crate::harness::budget::window(&cfg, "primary"), 64_000);
    assert_eq!(crate::harness::budget::share(&cfg), 0.82);
    assert!(crate::settings::HARNESS_SUMMARIES.switch(&cfg));

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.contextTokens", "value": {"primary": 32_000}})),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.historyShare", "value": 0.5})),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.summaries", "value": false})),
    );
    assert_eq!(status, 200, "{body}");

    let overlaid = context.load_config().unwrap();
    assert_eq!(crate::harness::budget::window(&overlaid, "primary"), 32_000);
    assert_eq!(crate::harness::budget::window(&overlaid, "other"), 64_000);
    assert_eq!(crate::harness::budget::share(&overlaid), 0.5);
    assert_eq!(crate::harness::budget::limit(&overlaid, "primary"), 16_000);
    assert!(!crate::settings::HARNESS_SUMMARIES.switch(&overlaid));

    let (status, _) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "harness.historyShare", "value": 0.99})),
    );
    assert_eq!(status, 400);

    for key in ["harness.contextTokens", "harness.historyShare", "harness.summaries"] {
        let (status, body) = admin_request(
            &context,
            "POST",
            "/api/settings/reset",
            Some(&json!({"setting": key})),
        );
        assert_eq!(status, 200, "{key}: {body}");
    }
    let reset_cfg = context.load_config().unwrap();
    assert_eq!(crate::harness::budget::window(&reset_cfg, "primary"), 64_000);
    assert_eq!(crate::harness::budget::share(&reset_cfg), 0.82);
    assert!(crate::settings::HARNESS_SUMMARIES.switch(&reset_cfg));
}

#[test]
fn gateway_kind_setting_sets_resets_overlays_and_refuses_invalid() {
    let (_root, context) = settings_fixture("gateway kind setting");
    let cfg = context.load_config().unwrap();
    assert_eq!(cfg["gateway"]["kind"], "snowluma");

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "gateway.kind", "value": "onebot11"})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(context.load_config().unwrap()["gateway"]["kind"], "onebot11");

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "gateway.kind", "value": "invalid"})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(context.load_config().unwrap()["gateway"]["kind"], "onebot11");

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/reset",
        Some(&json!({"setting": "gateway.kind"})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(context.load_config().unwrap()["gateway"]["kind"], "snowluma");

    let (_chat_root, chat_ctx) = chat_fixture("gateway kind chat refused");
    assert!(!crate::config_tx::is_setting_writable("gateway.kind"));
    let get_res = crate::mcp::call_prepared(
        "settings_get",
        &owner_chat_args(json!({"settingKey": "gateway.kind"})),
        &chat_ctx,
    );
    assert_eq!(get_res["isError"], true, "{get_res}");
    assert!(
        get_res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(crate::config_tx::SETTINGS_READ_REFUSED),
        "{get_res}"
    );
    let set_res = crate::mcp::call_prepared(
        "settings_set",
        &owner_chat_args(json!({"settingKey": "gateway.kind", "value": "onebot11"})),
        &chat_ctx,
    );
    assert_eq!(set_res["isError"], true, "{set_res}");
    assert!(
        set_res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("禁止在对话中更改此项"),
        "{set_res}"
    );
}

#[test]
fn web_search_provider_order_ordered_list_validates_and_resets() {
    let (_root, context) = settings_fixture("web search provider order");
    let setting = crate::settings::find("webSearch.providerOrder")
        .expect("webSearch.providerOrder must be registered");
    assert_eq!(setting.default_value(), json!(["deepseek", "bing"]));
    assert_eq!(setting.kind.view()["type"], json!("ordered list"));
    assert_eq!(
        setting.kind.view()["options"],
        json!(["deepseek", "tavily", "bing"])
    );

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "webSearch.providerOrder", "value": ["tavily", "deepseek", "bing"]})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        context.load_config().unwrap()["webSearch"]["providerOrder"],
        json!(["tavily", "deepseek", "bing"])
    );

    for invalid in [
        json!([]),
        json!(["deepseek", "deepseek"]),
        json!(["unknown"]),
        json!("deepseek"),
    ] {
        let (status, body) = admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting": "webSearch.providerOrder", "value": invalid})),
        );
        assert_eq!(status, 400, "invalid providerOrder {invalid}: {body}");
    }

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/reset",
        Some(&json!({"setting": "webSearch.providerOrder"})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        context.load_config().unwrap()["webSearch"]["providerOrder"],
        json!(["deepseek", "bing"])
    );
}

#[test]
fn web_search_api_key_pools_bind_mask_collect_outbound_and_refuse_undo() {
    let (_root, context) = settings_fixture("web search api key pools");
    for key in ["webSearch.apiKeys.deepseek", "webSearch.apiKeys.tavily"] {
        let setting = crate::settings::find(key).unwrap_or_else(|| panic!("{key} must exist"));
        assert!(setting.secret && !setting.chat, "{key} must be secret and non-chat");
        assert!(crate::config_tx::setting_is_secret(key), "{key} must match setting_is_secret");
    }

    let ds_keys = ["sk-pool-ds-alpha-1111", "sk-pool-ds-beta-2222"];
    let tv_keys = ["tvly-pool-alpha-1111", "tvly-pool-beta-2222"];
    for (key, pool) in [
        ("webSearch.apiKeys.deepseek", json!(ds_keys)),
        ("webSearch.apiKeys.tavily", json!(tv_keys)),
    ] {
        let (status, reply) = admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting": key, "value": pool})),
        );
        assert_eq!(status, 200, "{key}: {reply}");
        assert_eq!(reply["isSet"], json!(true), "{key}: {reply}");
        assert!(reply.get("value").is_none(), "{key} leaked value: {reply}");
    }

    let (status, view_body) = admin_request(&context, "GET", "/api/settings", None);
    assert_eq!(status, 200, "{view_body}");
    for key in ["webSearch.apiKeys.deepseek", "webSearch.apiKeys.tavily"] {
        let entry = view_body["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["key"] == key)
            .unwrap();
        assert_eq!(entry["isSet"], json!(true), "{entry}");
        assert!(
            ["value", "stored", "default"].iter().all(|f| entry.get(f).is_none()),
            "secret entry exposed value field: {entry}"
        );
    }
    let view_text = view_body.to_string();
    for secret in ds_keys.iter().chain(tv_keys.iter()) {
        assert!(!view_text.contains(secret), "settings view leaked {secret}");
    }

    let (status, hist) = admin_request(
        &context,
        "GET",
        "/api/settings/history?setting=webSearch.apiKeys.tavily",
        None,
    );
    assert_eq!(status, 200, "{hist}");
    let entries = hist["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["old"], json!("(hidden)"));
    assert_eq!(entries[0]["new"], json!("(hidden)"));
    let (undo_status, _) = admin_request(
        &context,
        "POST",
        "/api/settings/undo",
        Some(&json!({"entry": entries[0]["entry"]})),
    );
    assert_eq!(undo_status, 409, "secret pool undo must be refused");

    let cfg = context.load_config().unwrap();
    let stored = crate::settings::stored_secrets(&context).unwrap();
    let collected = crate::model_view::collect_secrets(&context, &cfg);
    let outbound = crate::pipeline::outbound_secrets(&context, &cfg);
    for secret in ds_keys.iter().chain(tv_keys.iter()) {
        assert!(stored.contains(&(*secret).to_string()), "stored_secrets missing {secret}");
        assert!(collected.contains(&(*secret).to_string()), "collect_secrets missing {secret}");
        assert!(outbound.contains(&(*secret).to_string()), "outbound_secrets missing {secret}");
        assert!(
            crate::pipeline::configured_outbound_violation(&cfg, &format!("leaked {secret}"), &outbound).is_some(),
            "outbound_violation failed to block {secret}"
        );
    }

    let (status, reset_reply) = admin_request(
        &context,
        "POST",
        "/api/settings/reset",
        Some(&json!({"setting": "webSearch.apiKeys.tavily"})),
    );
    assert_eq!(status, 200, "{reset_reply}");
    assert_eq!(reset_reply["isSet"], json!(false));
}

#[test]
fn forward_long_replies_settings_have_exact_keys_defaults_and_bounds() {
    let min_chars = crate::settings::find("send.forwardLongReplies.minChars")
        .expect("send.forwardLongReplies.minChars is registered");
    assert_eq!(min_chars.pointer, "/socialV2/send/forwardLongReplies/minChars");
    assert_eq!(min_chars.applies, "live");
    assert!(!min_chars.chat);
    assert_eq!(min_chars.default_value(), json!(800));
    assert_eq!(min_chars.read(&json!({})), json!(800));
    assert!(min_chars.normalize(&json!(200)).is_some());
    assert!(min_chars.normalize(&json!(10_000)).is_some());
    assert!(min_chars.normalize(&json!(199)).is_none());
    assert!(min_chars.normalize(&json!(10_001)).is_none());

    let max_node = crate::settings::find("send.forwardLongReplies.maxNodeChars")
        .expect("send.forwardLongReplies.maxNodeChars is registered");
    assert_eq!(max_node.pointer, "/socialV2/send/forwardLongReplies/maxNodeChars");
    assert_eq!(max_node.applies, "live");
    assert!(!max_node.chat);
    assert_eq!(max_node.default_value(), json!(1500));
    assert_eq!(max_node.read(&json!({})), json!(1500));
    assert!(max_node.normalize(&json!(200)).is_some());
    assert!(max_node.normalize(&json!(10_000)).is_some());
    assert!(max_node.normalize(&json!(199)).is_none());
    assert!(max_node.normalize(&json!(10_001)).is_none());

    for forbidden in [
        "send.forwardLongReplies.enabled",
        "send.forwardLongReplies.thresholdChars",
        "send.forwardLongReplies.maxSegmentChars",
        "send.forwardLongReplies.previewChars",
    ] {
        assert!(crate::settings::find(forbidden).is_none(), "must not invent {forbidden}");
    }
}

#[test]
fn voice_tts_emotion_refs_setting_validates_keys_prompt_and_confinement() {
    let setting = crate::settings::find("socialV2.voice.tts.emotionRefs")
        .expect("socialV2.voice.tts.emotionRefs must be registered");
    assert_eq!(setting.group, "voice");
    assert_eq!(setting.applies, "live");
    assert!(!setting.chat);
    assert!(!setting.secret);
    assert_eq!(setting.pointer, "/socialV2/voice/tts/emotionRefs");
    assert_eq!(setting.default_value(), json!({}));

    let (root, context) = settings_fixture("voice tts emotionRefs");
    std::fs::create_dir_all(root.0.join("resources")).unwrap();
    std::fs::write(root.0.join("resources/happy.wav"), b"RIFF0000WAVE").unwrap();
    let outside_dir = root.0.parent().unwrap().join(format!(
        "outside-emotion-refs-{}",
        crate::turn_ledger::mint_id("")
    ));
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("escape.wav"), b"RIFF0000WAVE").unwrap();
    let linked_dir = root.0.join("resources/linked");
    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&outside_dir, &linked_dir).is_ok();
    #[cfg(windows)]
    let link_created = std::process::Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&linked_dir)
        .arg(&outside_dir)
        .output()
        .is_ok_and(|o| o.status.success());

    if link_created {
        // Hand-edited config.json (before any settings.db override) with a symlink/junction slot
        // is sanitized on load_config() and never exposed by configured_tts_emotion_keys() or prompt guidance.
        let config_file = root.0.join("config/config.json");
        let original_cfg_bytes = std::fs::read(&config_file).unwrap();
        let mut raw_cfg: serde_json::Value = serde_json::from_slice(&original_cfg_bytes).unwrap();
        raw_cfg["socialV2"]["voice"]["enabled"] = json!(true);
        raw_cfg["socialV2"]["voice"]["tts"]["enabled"] = json!(true);
        raw_cfg["socialV2"]["tools"]["sendVoice"] = json!(true);
        raw_cfg["socialV2"]["voice"]["tts"]["emotionRefs"] = json!({
            "happy": {"refAudioPath": "linked/escape.wav", "promptText": "hi"},
            "gentle": {"refAudioPath": "sub/gentle.wav", "promptText": "慢慢说"}
        });
        std::fs::write(&config_file, serde_json::to_string_pretty(&raw_cfg).unwrap()).unwrap();
        let loaded = context.load_config().unwrap();
        let loaded_refs = loaded.pointer("/socialV2/voice/tts/emotionRefs").unwrap();
        assert!(
            loaded_refs.get("happy").is_none() && loaded_refs.get("gentle").is_some(),
            "load_config must strip symlink/junction emotionRefs slot while preserving confined slots: {loaded_refs}"
        );
        assert_eq!(
            crate::voice_delivery::configured_tts_emotion_keys(&context, &raw_cfg),
            vec!["gentle".to_string()]
        );
        let guidance = crate::prompt::voice_tts_line_with_runtime(&context, &raw_cfg, "group:1");
        assert!(
            !guidance.contains("happy") && guidance.contains("gentle"),
            "prompt guidance must never advertise symlinked emotion slot: {guidance}"
        );
        std::fs::write(&config_file, original_cfg_bytes).unwrap();
    }

    let valid = json!({
        "happy": {
            "refAudioPath": "happy.wav",
            "promptText": "哈哈，太好啦！",
            "promptLang": "zh"
        },
        "gentle": {
            "refAudioPath": "sub/gentle.wav",
            "promptText": "慢慢说，我在听呢"
        }
    });
    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "socialV2.voice.tts.emotionRefs", "value": valid})),
    );
    assert_eq!(status, 200, "{body}");
    let overlaid = context.load_config().unwrap();
    assert_eq!(
        overlaid.pointer("/socialV2/voice/tts/emotionRefs/happy/refAudioPath"),
        Some(&json!("happy.wav"))
    );
    assert_eq!(
        overlaid.pointer("/socialV2/voice/tts/emotionRefs/gentle/promptText"),
        Some(&json!("慢慢说，我在听呢"))
    );

    if link_created {
        let (st, resp) = admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({
                "setting": "socialV2.voice.tts.emotionRefs",
                "value": {"happy": {"refAudioPath": "linked/escape.wav", "promptText": "hi"}}
            })),
        );
        assert_eq!(st, 400, "symlink/junction refAudioPath must be rejected: {resp}");
    }
    let _ = std::fs::remove_dir(&linked_dir);
    let _ = std::fs::remove_dir_all(&outside_dir);

    for bad in [
        json!({"excited": {"refAudioPath": "happy.wav", "promptText": "hi"}}),
        json!({"HAPPY": {"refAudioPath": "happy.wav", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "happy.wav", "promptText": "   "}}),
        json!({"happy": {"refAudioPath": "happy.wav", "promptText": "hi", "promptLang": "fr"}}),
        json!({"happy": {"refAudioPath": "happy.wav", "promptText": "hi", "extra": 1}}),
        json!({"happy": {"refAudioPath": "../outside.wav", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "C:\\outside\\happy.wav", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "\\\\server\\share\\happy.wav", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "/etc/passwd", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "http://127.0.0.1/happy.wav", "promptText": "hi"}}),
        json!({"happy": {"refAudioPath": "~/happy.wav", "promptText": "hi"}}),
    ] {
        let (st, resp) = admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting": "socialV2.voice.tts.emotionRefs", "value": bad})),
        );
        assert_eq!(st, 400, "bad emotionRefs must be rejected: {bad} -> {resp}");
        assert_eq!(
            setting.read(&json!({"socialV2": {"voice": {"tts": {"emotionRefs": bad}}}})),
            json!({}),
            "bad config.json emotionRefs must fail validation on read: {bad}"
        );
    }

    let (status, body) = admin_request(
        &context,
        "POST",
        "/api/settings/reset",
        Some(&json!({"setting": "socialV2.voice.tts.emotionRefs"})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        context.load_config().unwrap().pointer("/socialV2/voice/tts/emotionRefs"),
        Some(&json!({}))
    );
}
