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
