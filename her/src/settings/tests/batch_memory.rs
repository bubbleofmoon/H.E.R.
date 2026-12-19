use super::*;

#[test]
fn recall_toggle_is_independent_of_scheduled_digest_and_summary_settings() {
    let (root, context) = settings_fixture("automatic recall");
    let view = || {
        let (status, body) = admin_request(&context, "GET", "/api/settings", None);
        assert_eq!(status, 200);
        let items = body["settings"].as_array().unwrap();
        let item = |key: &str| items.iter().find(|r| r["key"] == key).unwrap()["value"].clone();
        (item("memory.enabled"), item("memory.autoFlush.enabled"), item("harness.summaries"))
    };
    assert_eq!(view(), (json!(true), json!(true), json!(true)));
    assert!(!settings_db(&root).exists());
    write_config(&root, |cfg| cfg["memory"] = json!({"enabled":false, "autoFlush":{"enabled":false}}));
    let original = stored_config(&root);
    assert_eq!(view(), (json!(false), json!(false), json!(true)));
    let post = |action, body: Value| {
        let (status, reply) = admin_request(&context, "POST", action, Some(&body));
        assert_eq!(status, 200, "{reply}");
    };
    post("/api/settings/set", json!({"setting":"memory.enabled","value":true}));
    let reopened = crate::runtime::RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(reopened.load_config().unwrap()["memory"]["enabled"], true);
    assert_eq!(view(), (json!(true), json!(false), json!(true)));
    post("/api/settings/set", json!({"setting":"memory.autoFlush.enabled","value":true}));
    post("/api/settings/set", json!({"setting":"memory.enabled","value":false}));
    assert_eq!(view(), (json!(false), json!(true), json!(true)));
    assert_eq!(stored_config(&root), original);
}

#[test]
fn recall_setting_takes_effect_without_rewriting_legacy_values() {
    let (root, context) = chat_fixture("memory settings storage");
    write_config(&root, |cfg| cfg["memory"] = json!({"inject": {"relatedTopK": " 7 "}}));
    let previous = context.load_config().unwrap();
    assert_eq!(previous.pointer("/memory/inject/relatedTopK"), Some(&json!(7)));
    assert_eq!(crate::briefing::Budgets::from_cfg(&previous).material_items, 5);
    let args = json!({"settingKey": "memory.inject.relatedTopK", "value": 14});
    let reply = chat(&context, "settings-set", args.clone()).unwrap();
    assert_eq!(reply["value"], 14);
    assert_eq!(stored_config(&root)["memory"]["inject"]["relatedTopK"], " 7 ");
    let next = context.load_config().unwrap();
    assert_eq!(crate::prompt::recall_top_k(&next), 14, "next wake must read the committed recall depth");
    assert_eq!(crate::briefing::Budgets::from_cfg(&next).material_items, 5, "Material layer cap clamps inherited depth to 5");
    assert_eq!(chat(&context, "settings-set", args).unwrap()["changed"], false);
    assert_eq!(stored_config(&root)["memory"]["inject"]["relatedTopK"], " 7 ");
}

#[test]
fn effective_memory_snapshot_resolves_legacy_ranges_and_missing_members() {
    let (root, context) = settings_fixture("memory settings ranges");
    write_config(&root, |cfg| cfg["memory"] = json!({
        "autoFlush":{"enabled":null,"contextPct":"101","maxSessionsPerDay":"2.8","minIntervalMinutes":-1},
        "digest":{"maxInputChars":999}, "layers":{"identityTokens":0,"materialItems":21}
    }));
    let cfg = context.load_config().unwrap();
    let memory = &cfg["memory"];
    assert_eq!(memory["digest"]["maxInputChars"], 1000, "normalized snapshot must clamp input size");
    assert_eq!(memory["autoFlush"], json!({"enabled":true,"contextPct":100,"maxSessionsPerDay":2,"minIntervalMinutes":0}));
    assert_eq!(memory["layers"], json!({
        "identityTokens":1500,"relationshipTokens":1500,"conversationTokens":800,"materialTokens":1000,"materialItems":5
    }));
    assert_eq!(stored_config(&root)["memory"]["digest"]["maxInputChars"], 999);
    assert!(!settings_db(&root).exists());
}
