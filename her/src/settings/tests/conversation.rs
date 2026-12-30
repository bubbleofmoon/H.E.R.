// #218/#162: settings kept per conversation (schema version 2) and the global default they fall back to;
// their console page and routes; the migration from version 1; the clear of a conversation's value when it
// loses access; and the cases the plan's threats name.
use super::*;
use crate::social_state::inbound_admitted;

const ROUTE: &str = "conversation.route";
const FIRST_ROUTE_KEY: &str = "harness.firstRoute";
const NOT_ADMITTED: &str = "conversation is not admitted; admit it first";
const CONVERSATION_REFUSED: &str = "conversation must be group:<id> or private:<id>";
const CHAT_WRITE_REFUSED_TEXT: &str = "禁止在对话中更改此项（仅允许调整 settings_get 列出的配置；白名单、访问令牌及路径类须本地修改）";
const KEPT_GROUP: &str = "group:7001";
const LOST_GROUP: &str = "group:7002";

fn set_route(context: &RuntimeContext, conversation: &str, value: Value) -> (u16, Value) {
    post(context, "/api/settings/conversation/set", json!({"conversation": conversation, "setting": ROUTE, "value": value}))
}

fn reset_route(context: &RuntimeContext, conversation: &str) -> (u16, Value) {
    post(context, "/api/settings/conversation/reset", json!({"conversation": conversation, "setting": ROUTE}))
}

/// `GET /api/settings/conversations`.
fn conversations_view(context: &RuntimeContext) -> Value {
    let (status, body) = admin_request(context, "GET", "/api/settings/conversations", None);
    assert_eq!(status, 200, "{body}");
    body
}

/// The `conversation` entry of `GET /api/settings/conversations`, `None` when it is not listed.
fn conversation_entry(context: &RuntimeContext, conversation: &str) -> Option<Value> {
    conversations_view(context)["conversations"].as_array().unwrap().iter().find(|entry| entry["conversation"] == conversation).cloned()
}

#[test]
fn automatic_visual_input_defaults_on_and_tracks_live_permissions() {
    let (root, context) = settings_fixture("automatic visual input");
    std::fs::write(root.0.join("config/harness-api-key"), "local-fixture-credential").unwrap();
    let key = "conversation.automaticVisualInput";
    let status = "automaticVisualInputStatus";
    write_config(&root, |cfg| {
        cfg["harness"] = json!({"routes":[
            {"id":"flash","model":"qwen3.8-flash"},
            {"id":"max","model":"qwen4-max"},
            {"id":"other","model":"qwen4-max-preview"},
            {"id":"responses","model":"qwen4-max","protocol":"responses"}
        ]});
    });
    let row = |ctx| conversation_entry(ctx, OWNER_CHAT).unwrap();
    assert_eq!(row(&context)["settings"][key]["value"], true);
    assert_eq!(row(&context)[status], "enabled");
    let rev = || conversations_view(&context)["editRevisions"][OWNER_CHAT][key].clone();
    let before = rev();
    let change = |action: &str, revision: Value| {
        let mut body = json!({"conversation": OWNER_CHAT, "setting":key, "expectedRevision":revision});
        if action == "set" {
            body["value"] = json!(false);
        }
        post(&context, &format!("/api/settings/conversation/{action}"), body)
    };
    assert_eq!(change("set", before.clone()).0, 200);
    assert_eq!(change("reset", before).0, 409);
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(row(&reopened)["settings"][key]["stored"], false);
    assert_eq!(row(&reopened)[status], "disabled");
    admit_groups(&root, json!([7001]));
    assert_eq!(conversation_entry(&context, KEPT_GROUP).unwrap()[status], "enabled");
    assert_eq!(change("reset", rev()).0, 200);
    assert_eq!(row(&context)["settings"][key], json!({"stored":null,"storedNone":false,"value":true}));
    for (route, expected) in [("other","ineligibleRoute"), ("responses","ineligibleRoute"), ("max","enabled")] {
        assert_eq!(set_route(&context, OWNER_CHAT, json!(route)).0, 200);
        assert_eq!(row(&context)[status], expected);
    }
    write_config(&root, |cfg| cfg["harness"]["imageInput"] = json!(false));
    assert_eq!(row(&context)[status], "globalDisabled");
    let db = rusqlite::Connection::open(settings_db(&root)).unwrap();
    db.execute("UPDATE conversation_settings SET value='42' WHERE key=?1", [ROUTE]).unwrap();
    assert_eq!(row(&context)[status], "unavailable");
}

#[test]
fn automatic_visual_input_excludes_subscription_hosts() {
    let (root, _) = settings_fixture("visual subscription hosts");
    std::fs::write(root.0.join("config/harness-api-key"), "local-fixture-credential").unwrap();
    write_config(&root, |cfg| cfg["harness"] = json!({"model":"qwen4-max"}));
    for (host, expected) in [
        ("dashscope.aliyuncs.com", "enabled"),
        ("token-plan.cn-beijing.maas.aliyuncs.com", "ineligibleRoute"),
        ("tokenplan.example.test", "ineligibleRoute"),
        ("coding-intl.dashscope.aliyuncs.com", "ineligibleRoute"),
        ("llm-fixture.cn-beijing.maas.aliyuncs.com", "enabled"),
    ] {
        // The file credential is bound to the default endpoint.
        let deps = json!({"model":format!("https://{host}/v1"),"onebot":"http://127.0.0.1:49103"});
        std::fs::write(root.0.join("dependencies.json"), deps.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let row = conversation_entry(&context, OWNER_CHAT).unwrap();
        assert_eq!(row["automaticVisualInputStatus"], expected, "{host}");
    }
}

#[test]
fn conversation_revision_two_editors_have_one_winner_and_one_audit() {
    let (root, context) = settings_fixture("two scoped editors");
    let setting = "conversation.voiceTts";
    let revision = conversations_view(&context)["editRevisions"][OWNER_CHAT][setting].clone();
    let start = std::sync::Arc::new(std::sync::Barrier::new(3));
    let handles = [true, false].map(|value| {
        let start = start.clone();
        let context = context.clone();
        let body = json!({
            "setting":setting, "value":value, "expectedRevision":revision,
            "conversation":OWNER_CHAT
        });
        std::thread::spawn(move || {
            start.wait();
            (post(&context, "/api/settings/conversation/set", body), value)
        })
    });
    start.wait();
    let mut results = handles.map(|handle| handle.join().unwrap());
    results.sort_by_key(|((status, _), _)| *status);
    let [((winner, _), value), ((loser, error), _)] = results;
    assert_eq!((winner, loser), (200, 409));
    assert_eq!(error["code"], "settingsRevisionConflict");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let entry = conversation_entry(&reopened, OWNER_CHAT).unwrap();
    assert_eq!(entry["settings"][setting]["stored"], value);
    let db = rusqlite::Connection::open(settings_db(&root)).unwrap();
    let count: i64 = db.query_row(
        "SELECT count(*) FROM settings_audit WHERE key=?1", [setting], |r| r.get(0)
    ).unwrap();
    assert_eq!(count, 1);
}

#[test]
fn conversation_revision_rejects_stale_set_reset_and_aba_without_touching_other_keys() {
    let (root, context) = settings_fixture("scoped revisions");
    admit_groups(&root, json!([7001,7002]));
    let setting = "conversation.voiceTts";
    let revision = |key: &str| {
        conversations_view(&context)["editRevisions"][key][setting].as_str()
            .expect("checked edit revision").to_owned()
    };
    let change = |key, expected: &str, value: Option<bool>| {
        let mut body = json!({"setting":setting,"conversation":key,"expectedRevision":expected});
        let path = if let Some(value) = value {
            body["value"] = json!(value);
            "/api/settings/conversation/set"
        } else {
            "/api/settings/conversation/reset"
        };
        post(&context, path, body)
    };
    let first = revision(KEPT_GROUP);
    let other = revision(LOST_GROUP);
    assert_ne!(first, other);
    assert!(!settings_db(&root).exists());
    assert_eq!(change(KEPT_GROUP, &first, Some(true)).0, 200);
    let second = revision(KEPT_GROUP);
    assert_ne!(second, first);
    assert_eq!(change(KEPT_GROUP, &first, Some(false)).0, 409);
    assert_eq!(change(KEPT_GROUP, &first, None).0, 409);
    assert_eq!(revision(KEPT_GROUP), second);
    assert_eq!(change(LOST_GROUP, &second, Some(true)).0, 409);
    assert_eq!(change(LOST_GROUP, &other, Some(true)).0, 200);
    assert_eq!(revision(KEPT_GROUP), second);
    assert_eq!(change(KEPT_GROUP, &second, Some(true)).0, 200);
    assert_eq!(revision(KEPT_GROUP), second);
    assert_eq!(change(KEPT_GROUP, &second, None).0, 200);
    let third = revision(KEPT_GROUP);
    assert_ne!(third, first);
    assert_eq!(change(KEPT_GROUP, &first, Some(true)).0, 409);
    assert_eq!(change(KEPT_GROUP, "wrong", Some(true)).0, 400);
    assert_eq!(revision(KEPT_GROUP), third);
    let db = rusqlite::Connection::open(settings_db(&root)).unwrap();
    let edits: i64 = db.query_row(
        "SELECT count(*) FROM settings_audit WHERE key=?1", [setting], |r| r.get(0)
    ).unwrap();
    assert_eq!(edits, 3);
}

/// The stored conversations of `conversation_settings`, in order.
fn stored_conversations(root: &FixtureRoot) -> Vec<String> {
    StoreProbe::at(&root.0).conversation_rows().into_iter().map(|row| row.0).collect()
}

/// Sets `allow.groups` in `config.json` by hand (the fixture admits only the owner's private chat, `private:7001`).
fn admit_groups(root: &FixtureRoot, groups: Value) {
    write_config(root, |config| config["allow"]["groups"] = groups);
}

/// A reserved2 settings fixture whose config allows groups 7001 and 7002 (both served by `rollout.rustGroups`, both
/// with an agent token) and the owner's private chat 7001.
fn access_fixture(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = settings_fixture(label);
    write_config(&root, |config| {
        config["allow"] = json!({"private": ["7001"], "groups": [7001, 7002]});
        config["deny"] = json!({"private": [], "groups": []});
        config["rollout"] = json!({"enabled": true, "rustGroups": [KEPT_GROUP, LOST_GROUP]});
    });
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let state = json!({"conversations": {
        KEPT_GROUP: {"agentToken": "fixture-conversation-token-7001"},
        LOST_GROUP: {"agentToken": "fixture-conversation-token-7002"},
    }});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    (root, context)
}

fn seed_private_token(context: &RuntimeContext, key: &str) {
    let mut state = context.read_social_state().unwrap();
    state["conversations"][key] = json!({"agentToken": "fixture-private-credential"});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
}

fn assert_retired(context: &RuntimeContext, previous: &[(&str, String)], expected: &[&str]) {
    let mut rotated = Vec::new();
    for (key, old) in previous {
        let current = conversation_token(context, key).unwrap().expect("conversation credential");
        if current != *old {
            rotated.push(*key);
        }
    }
    let mut resets: Vec<_> = crate::turn_ledger::read_resets(context).unwrap().into_iter().map(|row| row.key).collect();
    resets.sort();
    let reset_keys: Vec<_> = expected.iter().map(|k| k.to_string()).collect();
    assert_eq!((rotated, resets), (expected.to_vec(), reset_keys),
        "rotated credentials and persisted reset keys");
}

fn service_edit(private: Option<&str>, next: Option<&[&str]>, retired: &[&str]) {
    let (root, context) = access_fixture("settings service coverage");
    let mut served = vec![KEPT_GROUP, LOST_GROUP];
    if let Some(key) = private {
        served.push(key);
        write_config(&root, |cfg| {
            if key != OWNER_CHAT {
                cfg["allow"]["private"] = json!(["7001", "7003"]);
            }
            cfg["rollout"]["rustGroups"] = json!(served);
        });
        seed_private_token(&context, key);
    }
    let before = context.load_config().unwrap();
    assert!(crate::chat::is_owner_key(&before, OWNER_CHAT));
    assert_eq!(before["rollout"]["rustGroups"], json!(served));
    let mut previous = Vec::new();
    for &key in &served {
        assert!(inbound_admitted(&before, key));
        let token = conversation_token(&context, key).unwrap().unwrap();
        assert_eq!(set_route(&context, key, json!("primary")).0, 200);
        assert_eq!(conversation_entry(&context, key).unwrap()["settings"][ROUTE]["stored"], "primary");
        previous.push((key, token));
    }
    assert_retired(&context, &previous, &[]);
    let setting = "rollout.rustGroups";
    let (status, reply) = match next {
        Some(keys) => post(&context, "/api/settings/set", json!({"setting":setting,"value":keys,"confirm":true})),
        None => post(&context, "/api/settings/reset", json!({"setting":setting,"confirm":true})),
    };
    assert_eq!(status, 200, "{reply}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let after = reopened.load_config().unwrap();
    assert_eq!(after["rollout"]["rustGroups"], json!(next.unwrap_or_default()));
    for field in ["allow", "deny"] {
        assert_eq!(after[field], before[field]);
    }
    for key in served {
        assert!(inbound_admitted(&after, key));
        assert_eq!(conversation_entry(&reopened, key).unwrap()["settings"][ROUTE]["stored"], "primary");
    }
    assert!(!audit_rows(&root).iter().any(|row| row["source"] == "access"));
    assert_retired(&reopened, &previous, retired);
}

#[test]
fn service_loss_group() {
    service_edit(None, Some(&[KEPT_GROUP]), &[LOST_GROUP]);
}

#[test]
fn service_loss_private() {
    service_edit(Some("private:7003"), Some(&[KEPT_GROUP, LOST_GROUP]), &["private:7003"]);
}

#[test]
fn service_loss_configured_owner_in_simulation() {
    service_edit(Some(OWNER_CHAT), Some(&[KEPT_GROUP, LOST_GROUP]), &[OWNER_CHAT]);
}

#[test]
fn service_loss_reset_both() {
    service_edit(None, None, &[KEPT_GROUP, LOST_GROUP]);
}

#[test]
fn service_loss_undo_retires_only_the_removed_chat() {
    let (root, context) = access_fixture("settings undo service admission");
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"chatonly"}"#).unwrap();
    write_config(&root, |cfg| cfg["rollout"]["rustGroups"] = json!([KEPT_GROUP]));
    let setting = "rollout.rustGroups";
    let (status, reply) = post(&context, "/api/settings/set",
        json!({"setting":setting, "value":[KEPT_GROUP, LOST_GROUP], "confirm":true}));
    assert_eq!(status, 200, "{reply}");
    let before = context.load_config().unwrap();
    assert_eq!(before["rollout"]["rustGroups"], json!([KEPT_GROUP, LOST_GROUP]));
    let previous = [KEPT_GROUP, LOST_GROUP].map(|key| (key, conversation_token(&context, key).unwrap().unwrap()));
    assert_retired(&context, &previous, &[]);
    assert_eq!(set_route(&context, LOST_GROUP, json!("primary")).0, 200);
    let (history, _) = history_page(&context, "?setting=rollout.rustGroups");
    let undo = json!({"entry":history[0]["entry"], "confirm":true});
    let (status, reply) = post(&context, "/api/settings/undo", undo);
    assert_eq!(status, 200, "{reply}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let after = reopened.load_config().unwrap();
    assert_eq!(after["rollout"]["rustGroups"], json!([KEPT_GROUP]));
    assert_eq!(after["allow"], before["allow"]);
    assert_eq!(after["deny"], before["deny"]);
    assert_eq!(conversation_entry(&reopened, LOST_GROUP).unwrap()["settings"][ROUTE]["stored"], "primary");
    assert_retired(&reopened, &previous, &[LOST_GROUP]);
    assert_eq!(reply["revoked"], json!([LOST_GROUP]));
}

#[test]
fn service_control_same_membership() {
    service_edit(None, Some(&[KEPT_GROUP, LOST_GROUP]), &[]);
    service_edit(None, Some(&[LOST_GROUP, KEPT_GROUP]), &[]);
}

#[test]
fn service_control_admin_owner_survives_ordinary_reset() {
    let (root, context) = access_fixture("settings admin service reset");
    let owner = "private:515151";
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"closed-agent"}"#).unwrap();
    context.write_atomic(RuntimeArea::Data, "closed-agent-owner.json", br#"{"ownerQQ":515151}"#).unwrap();
    seed_private_token(&context, owner);
    let before = context.load_config().unwrap();
    assert!(crate::chat::is_owner_key(&before, owner));
    let previous = [owner, KEPT_GROUP, LOST_GROUP].map(|key| (key, conversation_token(&context, key).unwrap().unwrap()));
    for key in [owner, OWNER_CHAT] {
        assert_eq!(set_route(&context, key, json!("primary")).0, 200);
    }
    assert_retired(&context, &previous, &[]);
    let (status, reply) = post(&context, "/api/settings/reset", json!({"setting":"rollout.rustGroups","confirm":true}));
    assert_eq!(status, 200, "{reply}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let cfg = reopened.load_config().unwrap();
    assert_eq!(cfg["rollout"]["rustGroups"], json!([]));
    for field in ["allow", "deny"] {
        assert_eq!(cfg[field], before[field]);
    }
    assert!(crate::chat::is_owner_key(&cfg, owner));
    assert!(!crate::chat::is_owner_key(&cfg, OWNER_CHAT));
    for key in [owner, OWNER_CHAT] {
        assert_eq!(conversation_entry(&reopened, key).unwrap()["settings"][ROUTE]["stored"], "primary");
    }
    assert!(!audit_rows(&root).iter().any(|row| row["source"] == "access"));
    assert_retired(&reopened, &previous, &[]);
}

#[test]
fn service_loss_simulation_half_pair() {
    let (root, context) = access_fixture("settings simulation half pair");
    write_config(&root, |cfg| {
        cfg["allowAllWhenEmpty"] = json!(true);
        cfg["allow"]["groups"] = json!([7002]);
        cfg["rollout"]["rustGroups"] = json!([]);
    });
    let before = context.load_config().unwrap();
    assert!(inbound_admitted(&before, LOST_GROUP));
    let previous = [(LOST_GROUP, conversation_token(&context, LOST_GROUP).unwrap().unwrap())];
    assert_eq!(set_route(&context, LOST_GROUP, json!("primary")).0, 200);
    assert_eq!(stored_conversations(&root), [LOST_GROUP]);
    assert_retired(&context, &previous, &[]);
    let (status, reply) = post(&context, "/api/settings/set", json!({"setting":"allow.groups","value":[],"confirm":true}));
    assert_eq!(status, 200, "{reply}");
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let after = reopened.load_config().unwrap();
    assert!(!inbound_admitted(&after, LOST_GROUP));
    assert!(stored_conversations(&root).is_empty());
    let mode = crate::config::Mode::Mimic;
    for cfg in [&before, &after] {
        eprintln!("half pair access={} scope={}", crate::social_state::access_allowed(cfg, mode, LOST_GROUP),
            crate::social_state::scope_admitted(cfg, mode, LOST_GROUP));
    }
    assert_retired(&reopened, &previous, &[LOST_GROUP]);
}

#[test]
fn service_control_last_entry_without_rollout() {
    use crate::config::Mode;
    for mode in [Mode::Mimic, Mode::ChatOnly] {
        for implicit in [false, true] {
            let (root, context) = settings_fixture("settings last entry");
            context.write_atomic(RuntimeArea::Data, "mode.json", json!({"mode":mode}).to_string().as_bytes()).unwrap();
            write_config(&root, |cfg| {
                cfg["allowAllWhenEmpty"] = json!(implicit);
                cfg["allow"]["groups"] = json!([7002]);
                cfg["deny"] = json!({"groups":[7001]});
            });
            let before = context.load_config().unwrap();
            assert!(before.pointer("/rollout/rustGroups").is_none());
            assert!(crate::live_bridge::replay_admitted(mode, &before, LOST_GROUP));
            let (status, reply) = post(&context, "/api/settings/set", json!({"setting":"allow.groups","value":[],"confirm":true}));
            assert_eq!(status, 200, "{reply}");
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let after = reopened.load_config().unwrap();
            assert!(after.pointer("/rollout/rustGroups").is_none());
            assert_eq!(crate::live_bridge::replay_admitted(mode, &after, LOST_GROUP), mode == Mode::ChatOnly && implicit);
            assert!(!crate::live_bridge::replay_admitted(mode, &after, KEPT_GROUP));
        }
    }
}

#[test]
fn conversation_settings_set_is_stored_for_that_conversation_only() {
    let (root, context) = settings_fixture("conversation settings stored");
    admit_groups(&root, json!([101]));
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({"ok": true, "conversation": OWNER_CHAT, "setting": ROUTE, "value": "primary", "revision": 1, "changed": true})
    );
    let owner = conversation_entry(&context, OWNER_CHAT).expect("the owner's private chat is listed");
    assert_eq!(owner["settings"][ROUTE], json!({"stored": "primary", "storedNone": false, "value": "primary"}), "the stored choice is listed");
    let group = conversation_entry(&context, "group:101").expect("an admitted group is listed");
    assert_eq!(group["settings"][ROUTE], json!({"stored": null, "storedNone": false, "value": null}), "another conversation keeps the default");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "a conversation's value is never written into config.json");
    let rows = audit_rows(&root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0]["actor"].clone(), rows[0]["source"].clone()), (json!("administrator"), json!("console")));
    assert_eq!((rows[0]["scope"].clone(), rows[0]["key"].clone()), (json!(OWNER_CHAT), json!(ROUTE)), "the audit scope is the conversation");
    assert_eq!((rows[0]["old"].clone(), rows[0]["new"].clone()), (Value::Null, json!("\"primary\"")));
    assert_eq!(
        StoreProbe::at(&root.0).conversation_rows(),
        vec![(OWNER_CHAT.to_string(), ROUTE.to_string(), "\"primary\"".to_string(), 1, "administrator".to_string())]
    );
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!((status, body["revision"].clone(), body["changed"].clone()), (200, json!(1), json!(false)), "{body}");
    assert_eq!(audit_rows(&root).len(), 1, "the same value again is not a change");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("backup"));
    assert_eq!((status, body["revision"].clone()), (200, json!(2)), "{body}");
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE]["stored"], "backup");
}

#[test]
fn conversation_settings_global_default_applies_to_conversations_without_their_own_choice() {
    let (root, context) = settings_fixture("conversation settings global default");
    admit_groups(&root, json!([101]));
    let global = setting_view(&context, FIRST_ROUTE_KEY);
    assert_eq!(
        (global["scope"].clone(), global["applies"].clone(), global["default"].clone()),
        (json!("global"), json!("live"), Value::Null)
    );
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": FIRST_ROUTE_KEY, "value": "primary"}));
    assert_eq!(status, 200, "{body}");
    let entry = conversation_entry(&context, "group:101").unwrap();
    assert_eq!(entry["settings"][ROUTE], json!({"stored": null, "storedNone": false, "value": "primary"}), "a conversation without a choice uses the global default");
    let (status, body) = set_route(&context, "group:101", json!("backup"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(conversation_entry(&context, "group:101").unwrap()["settings"][ROUTE]["value"], "backup", "its own choice wins");
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE]["value"], "primary");
    let (status, body) = reset_route(&context, OWNER_CHAT);
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(true)), "{body}");
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE], json!({"stored": null, "storedNone": true, "value": null}));
    assert!(stored_config(&root).pointer("/harness/firstRoute").is_none());
}

#[test]
fn conversation_settings_global_writes_keep_a_version_one_store() {
    let (root, context) = settings_fixture("conversation settings v1 stays");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let store = StoreProbe::at(&root.0);
    assert_eq!(
        store.user_version(),
        1,
        "a store that never held a conversation's value stays at version 1, which the previous release opens"
    );
    assert_eq!(store.objects_named("conversation_settings"), 0, "and has no part of version 2");
    let entry = conversation_entry(&context, OWNER_CHAT).expect("the owner's private chat is listed");
    assert_eq!(entry["settings"][ROUTE], json!({"stored": null, "storedNone": false, "value": null}), "a version-1 store is readable");
    // An entry of a conversation scope in a version-1 store (a hand edit or a later release's row) cannot be undone.
    let id = store.insert_audit(&[AuditRow {
        at_ms: 1,
        actor: "test",
        source: "console",
        scope: "private:7001",
        key: ROUTE,
        old: None,
        new: Some("\"primary\"".to_string()),
        request: "v1-scoped".to_string(),
    }]);
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": id}));
    assert_eq!((status, body["error"].clone()), (409, json!("this entry cannot be undone")), "{body}");
    assert_eq!(store.user_version(), 1, "an undo never migrates the store");
}

#[test]
fn conversation_settings_first_conversation_write_migrates_a_version_one_store_once() {
    let (root, context) = settings_fixture("conversation settings migrate");
    for value in [4500, 5000] {
        let (status, body) = set_quiet(&context, json!(value));
        assert_eq!(status, 200, "{body}");
    }
    let store = StoreProbe::at(&root.0);
    let global_rows = audit_rows(&root);
    assert_eq!((store.user_version(), global_rows.len()), (1, 2), "global writes leave version 1");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(store.user_version(), 2, "the first conversation write migrates the store");
    assert_eq!(store.objects_named("conversation_settings"), 1);
    assert_eq!(&audit_rows(&root)[..2], &global_rows[..], "the audit history is kept as it was");
    assert_eq!(next_use_quiet(&context), Some(5000), "the global values are kept");
    let (entries, _) = history_page(&context, "");
    let latest_global = entries.iter().find(|entry| entry["scope"] == "global").unwrap()["entry"].clone();
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": latest_global}));
    assert_eq!(status, 200, "a global entry from before the migration is still undone: {body}");
    assert_eq!(next_use_quiet(&context), Some(4500));
    let (status, body) = set_route(&context, OWNER_CHAT, json!("backup"));
    assert_eq!((status, body["revision"].clone()), (200, json!(2)), "{body}");
    let (status, body) = set_quiet(&context, json!(6000));
    assert_eq!(status, 200, "{body}");
    assert_eq!(store.user_version(), 2, "a global write keeps version 2");
    assert_eq!(next_use_quiet(&context), Some(6000));
}

#[test]
fn conversation_settings_migration_cut_off_leaves_version_one() {
    // A crash between creating `conversation_settings` and the commit: the migration is part of the write's transaction.
    let (root, context) = settings_fixture("conversation settings migration cut off");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let rows_before = audit_rows(&root);
    crate::settings::FAIL_MIGRATION.with(|fail| fail.set(true));
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    crate::settings::FAIL_MIGRATION.with(|fail| fail.set(false));
    assert_eq!(status, 503, "a migration cut off midway refuses the write: {body}");
    let store = StoreProbe::at(&root.0);
    assert_eq!(store.user_version(), 1, "a migration cut off midway leaves version 1");
    assert_eq!(store.objects_named("conversation_settings"), 0, "and no part of version 2");
    assert_eq!(audit_rows(&root), rows_before, "and no audit row");
    assert_eq!(next_use_quiet(&context), Some(4500), "the store still applies");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "the next write migrates: {body}");
    assert_eq!(store.user_version(), 2);
}

#[test]
fn conversation_settings_store_refuses_a_version_two_store_that_is_not_exactly_its_schema() {
    for (label, edit) in [
        ("extra index", "CREATE INDEX conversation_by_value ON conversation_settings (value);"),
        ("no table", "DROP TABLE conversation_settings;"),
    ] {
        let (root, context) = settings_fixture(&format!("conversation settings v2 {label}"));
        let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
        assert_eq!(status, 200, "{label}: {body}");
        StoreProbe::at(&root.0).edit(edit);
        let before = std::fs::read(settings_db(&root)).unwrap();
        let (status, body) = set_route(&context, OWNER_CHAT, json!("backup"));
        assert_eq!((status, body["error"].clone()), (503, json!("settings storage is unavailable")), "{label}: refused");
        let (status, body) = set_quiet(&context, json!(4500));
        assert_eq!(status, 503, "{label}: a global write is refused too: {body}");
        assert_eq!(std::fs::read(settings_db(&root)).unwrap(), before, "{label}: a refused store is never touched");
        let (status, body) = admin_request(&context, "GET", "/api/settings/conversations", None);
        assert_eq!((status, &body["error"]), (503, &json!(crate::settings::STORAGE_ERROR)), "{label}");
        let (status, body) = admin_request(&context, "GET", "/api/settings", None);
        assert_eq!((status, &body["storeError"]), (200, &json!(crate::settings::STORAGE_ERROR)), "{label}");
    }
    // A newer release's store (version 4) is refused as newer by a conversation write too, and never migrated down.
    let (root, context) = settings_fixture("conversation settings v4");
    StoreProbe::at(&root.0).build("CREATE TABLE later (x INTEGER); PRAGMA user_version=4;");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!((status, body["error"].clone()), (503, json!(crate::settings::NEWER_SCHEMA_ERROR)), "{body}");
    assert_eq!(StoreProbe::at(&root.0).user_version(), 4, "a newer store is never migrated down");
}

#[test]
fn conversation_settings_skip_rows_with_a_non_canonical_conversation() {
    let (root, context) = settings_fixture("conversation settings rows");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let store = StoreProbe::at(&root.0);
    for (conversation, key, text) in [
        ("group:1/x", ROUTE, "\"primary\""),
        ("group:~1", ROUTE, "\"primary\""),
        ("private:07001", ROUTE, "\"primary\""),
        ("", ROUTE, "\"primary\""),
        ("/conversationEngines", ROUTE, "\"primary\""),
        ("group:5", "conversation.retired", "\"primary\""),
        ("group:6", ROUTE, "\"default\""),
        ("group:7", ROUTE, "not json"),
    ] {
        store.insert_conversation_value(conversation, key, text);
    }
    let listed: Vec<Value> =
        conversations_view(&context)["conversations"].as_array().unwrap().iter().map(|entry| entry["conversation"].clone()).collect();
    assert_eq!(listed, vec![json!(OWNER_CHAT)], "only the canonical, accepted row is listed");
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let after = stored_config(&root);
    assert!(after.get("conversationEngines").is_none() && after.get("group:1").is_none(), "no row reaches config.json: {after}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before);
    for conversation in ["group:1/x", "group:~0", "group:~1"] {
        let (status, body) = set_route(&context, conversation, json!("primary"));
        assert_eq!((status, body["error"].clone()), (400, json!(CONVERSATION_REFUSED)), "{conversation}");
        let (status, body) = admin_request(&context, "GET", &format!("/api/settings/history?conversation={conversation}"), None);
        assert_eq!((status, body["error"].clone()), (400, json!(CONVERSATION_REFUSED)), "history {conversation}");
    }
    let id = store.insert_audit(&[AuditRow {
        at_ms: 1,
        actor: "test",
        source: "console",
        scope: "group:1/x",
        key: ROUTE,
        old: None,
        new: Some("\"primary\"".to_string()),
        request: "odd-scope".to_string(),
    }]);
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": id}));
    assert_eq!((status, body["error"].clone()), (409, json!("this entry cannot be undone")), "{body}");
}

#[test]
fn conversation_settings_refuse_malformed_unknown_and_unadmitted_requests() {
    let owner_set = r#"{"conversation":"private:7001","setting":"conversation.route","value":"primary"}"#;
    let owner_reset = r#"{"conversation":"private:7001","setting":"conversation.route"}"#;
    let (root, context) = settings_fixture("conversation settings refusals");
    admit_groups(&root, json!([101]));
    let revoked = crate::console_front::revoked_admin_context(&context);
    for (path, body) in [("/api/settings/conversation/set", owner_set), ("/api/settings/conversation/reset", owner_reset)] {
        let (status, _, reply, _) = crate::console_settings::route(
            crate::console_front::AdminCaller::new(&revoked),
            "POST",
            path,
            &HashMap::new(),
            body,
        );
        assert_eq!(status, 401, "{path}: the authority re-checks the credential before anything is written: {reply}");
    }
    let mut requests = Vec::new();
    for conversation in [json!(null), json!(7001), json!(""), json!("group:"), json!("group:abc"), json!("friend:1"),
        json!("group:1/x"), json!("group:~0"), json!("group:0"), json!("group:-1"), json!("group:1.5")]
    {
        requests.push((json!({"conversation": conversation, "setting": ROUTE, "value": "primary"}), 400, CONVERSATION_REFUSED));
    }
    requests.extend([
        (json!({"conversation": OWNER_CHAT, "setting": "conversation.engine", "value": "harness"}), 400, "unknown setting"),
        (json!({"conversation": OWNER_CHAT, "setting": "conversation.other", "value": "primary"}), 400, "unknown setting"),
        (json!({"conversation": OWNER_CHAT, "setting": FIRST_ROUTE_KEY, "value": "primary"}), 400, "unknown setting"),
        (json!({"conversation": OWNER_CHAT, "value": "primary"}), 400, "setting is required"),
        (json!({"conversation": OWNER_CHAT, "setting": ROUTE}), 400, "value is required"),
        (json!({"conversation": OWNER_CHAT, "setting": ROUTE, "value": "primary", "pad": 1}), 400, "unknown settings field"),
        (json!({"conversation": "group:999", "setting": ROUTE, "value": "primary"}), 409, NOT_ADMITTED),
        (json!({"conversation": "group:999", "setting": ROUTE, "value": "default"}), 409, NOT_ADMITTED),
    ]);
    for value in [json!("default"), json!("a b"), json!(""), json!(" a"), json!(null), json!(1), json!(true)] {
        requests.push((json!({"conversation": "group:101", "setting": ROUTE, "value": value}), 400, ROUTE_REFUSED));
    }
    for (request, status, error) in requests {
        let (got, body) = post(&context, "/api/settings/conversation/set", request.clone());
        assert_eq!((got, body["error"].clone()), (status, json!(error)), "{request}");
    }
    let (status, body) = post(&context, "/api/settings/conversation/switch", json!({"conversation": OWNER_CHAT, "engine": "harness"}));
    assert_eq!(status, 404, "retired switch endpoint returns 404: {body}");
    let (status, body) = reset_route(&context, "group:999");
    assert_eq!((status, body["error"].clone()), (409, json!(NOT_ADMITTED)), "a reset of a conversation that is not admitted");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": ROUTE, "value": "primary"}));
    assert_eq!((status, body["error"].clone()), (400, json!("unknown setting")), "the global set route takes no conversation setting");
    let (status, body) = post(
        &context,
        "/api/settings/conversation/set",
        json!({"conversation": OWNER_CHAT, "setting": ROUTE, "value": "primary", "pad": "x".repeat(1_000_001)}),
    );
    assert_eq!(status, 413, "{body}");
    for (method, path, body) in [
        ("GET", "/api/settings/conversations", None),
        ("POST", "/api/settings/conversation/set", Some(json!({"conversation": OWNER_CHAT, "setting": ROUTE, "value": "primary"}))),
        ("POST", "/api/settings/conversation/reset", Some(json!({"conversation": OWNER_CHAT, "setting": ROUTE}))),
    ] {
        let (status, reply) = agent_request(&context, method, path, body.as_ref(), "fixture-agent-token");
        assert_eq!(status, 403, "{path}: {reply}");
    }
    assert!(!settings_db(&root).exists(), "no refusal created the store");
    // A conversation key is canonicalized, as the persona routes do.
    let (status, body) = set_route(&context, "group:0101", json!("primary"));
    assert_eq!((status, body["conversation"].clone()), (200, json!("group:101")), "{body}");
    assert_eq!(stored_conversations(&root), vec!["group:101".to_string()]);
    assert_eq!(audit_rows(&root).len(), 1, "no refusal wrote an audit row");
}

#[test]
fn conversation_settings_removing_a_conversation_from_its_allow_list_clears_its_choice() {
    let (root, context) = access_fixture("conversation settings removal");
    write_config(&root, |config| config["rollout"]["rustGroups"] = json!([LOST_GROUP]));
    for conversation in [KEPT_GROUP, LOST_GROUP, OWNER_CHAT] {
        let (status, body) = set_route(&context, conversation, json!("primary"));
        assert_eq!(status, 200, "{conversation}: {body}");
    }
    let (status, body) = post(&context, "/api/conversations/scope", json!({"conversation": LOST_GROUP, "action": "remove", "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        stored_conversations(&root),
        vec![KEPT_GROUP.to_string(), OWNER_CHAT.to_string()],
        "the removed conversation's choice is cleared"
    );
    let rows = audit_rows(&root);
    let cleared = rows.iter().find(|row| row["scope"] == LOST_GROUP && row["source"] == "access").expect("the clear is audited").clone();
    assert_eq!(
        (cleared["actor"].clone(), cleared["key"].clone(), cleared["old"].clone(), cleared["new"].clone()),
        (json!("system"), json!(ROUTE), json!("\"primary\""), Value::Null)
    );
    let (entries, _) = history_page(&context, &format!("?conversation={LOST_GROUP}"));
    assert_eq!(entries[0]["source"], "access");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!((status, body["error"].clone()), (409, json!("this entry cannot be undone")), "a clear is never undone: {body}");
    let (status, body) = post(&context, "/api/whitelist", json!({"allow": {"groups": [], "private": []}, "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored_conversations(&root), vec![OWNER_CHAT.to_string()], "every conversation that lost access is cleared");
    let (status, body) = post(&context, "/api/conversations/scope", json!({"conversation": LOST_GROUP, "action": "admit", "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(conversation_entry(&context, LOST_GROUP).unwrap()["settings"][ROUTE]["stored"], Value::Null);
}

#[test]
fn conversation_settings_access_change_on_the_settings_page_clears_too_and_keeps_the_configured_owner() {
    let (root, context) = access_fixture("conversation settings access page");
    write_config(&root, |config| {
        config["allow"]["private"] = json!([]);
        config["rollout"]["rustGroups"] = json!([KEPT_GROUP]);
    });
    for conversation in [KEPT_GROUP, LOST_GROUP, OWNER_CHAT] {
        let (status, body) = set_route(&context, conversation, json!("primary"));
        assert_eq!(status, 200, "{conversation}: {body}");
    }
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"closed-agent"}"#).unwrap();
    context.write_atomic(RuntimeArea::Data, "closed-agent-owner.json", br#"{"ownerQQ":515151}"#).unwrap();
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001], "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        stored_conversations(&root),
        vec![KEPT_GROUP.to_string(), OWNER_CHAT.to_string()],
        "a settings-page access change clears the lost conversation and keeps the configured owner's chat"
    );
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001, 7003], "confirm": true}));
    assert_eq!(status, 200, "{body}");
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored_conversations(&root), vec![KEPT_GROUP.to_string(), OWNER_CHAT.to_string()]);
    assert_eq!(audit_rows(&root).iter().filter(|row| row["source"] == "access").count(), 1, "one clear, one audit row");
}

#[test]
fn conversation_settings_clear_is_atomic_with_its_access_change() {
    let (root, context) = access_fixture("conversation settings clear atomic");
    write_config(&root, |config| config["rollout"]["rustGroups"] = json!([KEPT_GROUP]));
    let (status, body) = set_route(&context, LOST_GROUP, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let rows_before = audit_rows(&root);
    crate::settings::FAIL_AFTER_CLEAR.with(|fail| fail.set(true));
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001], "confirm": true}));
    crate::settings::FAIL_AFTER_CLEAR.with(|fail| fail.set(false));
    assert_eq!(status, 503, "an access change whose clear fails is refused whole: {body}");
    assert_eq!(stored_conversations(&root), vec![LOST_GROUP.to_string()], "the choice stays when the access change does not commit");
    assert_eq!(audit_rows(&root), rows_before, "and no audit row is written");
    assert!(inbound_admitted(&context.load_config().unwrap(), LOST_GROUP), "the access change did not happen either");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001], "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert!(stored_conversations(&root).is_empty(), "the next access change clears it");
}

#[test]
fn conversation_settings_a_hand_edited_allow_list_leaves_values_listed_until_the_next_access_change() {
    let (root, context) = access_fixture("conversation settings many");
    let (status, body) = set_route(&context, KEPT_GROUP, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let store = StoreProbe::at(&root.0);
    for id in 10_000..10_500 {
        store.insert_conversation_value(&format!("group:{id}"), ROUTE, "\"primary\"");
    }
    let view = conversations_view(&context);
    let rows = view["conversations"].as_array().unwrap();
    assert_eq!(rows.len(), 503, "the stored values and the admitted conversations are listed");
    assert_eq!(rows.iter().filter(|row| row["admitted"] == false).count(), 500, "the hand-edited ones as not admitted");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001, 7002], "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored_conversations(&root).len(), 501, "no access change, no clear");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "allow.groups", "value": [7001, 7002, 7003], "confirm": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(stored_conversations(&root), vec![KEPT_GROUP.to_string()], "the next access change clears every one");
    assert_eq!(audit_rows(&root).iter().filter(|row| row["source"] == "access").count(), 500);
}

#[test]
fn conversation_settings_undo_and_history_are_kept_per_conversation() {
    let (root, context) = settings_fixture("conversation settings undo");
    admit_groups(&root, json!([101]));
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={OWNER_CHAT}"));
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(
        (entries[0]["scope"].clone(), entries[0]["setting"].clone(), entries[0]["new"].clone()),
        (json!(OWNER_CHAT), json!(ROUTE), json!("primary"))
    );
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "the latest entry of a conversation is undone");
    assert_eq!(body, json!({"ok": true, "entry": entries[0]["entry"], "setting": ROUTE, "conversation": OWNER_CHAT, "stored": null}));
    assert!(stored_conversations(&root).is_empty(), "the undo removed the stored value");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!((status, body["revision"].clone()), (200, json!(3)), "{body}");
    for (conversation, value) in [(OWNER_CHAT, "backup"), ("group:101", "primary")] {
        let (status, body) = set_route(&context, conversation, json!(value));
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = set_quiet(&context, json!(4500));
    assert_eq!(status, 200, "{body}");
    let (owner, _) = history_page(&context, &format!("?conversation={OWNER_CHAT}"));
    assert_eq!(owner.len(), 4, "{owner:?}");
    assert!(owner.iter().all(|entry| entry["scope"] == OWNER_CHAT), "{owner:?}");
    let (group, _) = history_page(&context, "?conversation=group:0101");
    assert_eq!(group.len(), 1, "a conversation key is canonicalized: {group:?}");
    let (route_hist, _) = history_page(&context, &format!("?setting={ROUTE}"));
    assert_eq!(route_hist.len(), 5, "{route_hist:?}");
    let (global, _) = history_page(&context, &format!("?setting={QUIET_KEY}"));
    assert_eq!(global.len(), 1, "{global:?}");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": owner[1]["entry"]}));
    assert_eq!((status, body["error"].clone()), (409, json!("the setting changed after this entry; undo the later change first")));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": owner[0]["entry"]}));
    assert_eq!(status, 200, "{body}");
    assert_eq!((body["conversation"].clone(), body["stored"].clone()), (json!(OWNER_CHAT), json!("primary")));
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE]["stored"], "primary", "the restored value is stored");
    assert_eq!(conversation_entry(&context, "group:101").unwrap()["settings"][ROUTE]["stored"], "primary", "another conversation is untouched");
    assert_eq!(next_use_quiet(&context), Some(4500), "and so is the global setting");
    StoreProbe::at(&root.0).edit("UPDATE conversation_settings SET value='\"backup\"' WHERE conversation='group:101'");
    let (group, _) = history_page(&context, "?conversation=group:101");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": group[0]["entry"]}));
    assert_eq!((status, body["error"].clone()), (409, json!("the setting changed after this entry; undo the later change first")));
}

#[test]
fn conversation_undo_refuses_expected_timing_without_mutating() {
    let (root, context) = settings_fixture("conversation undo timing guard");
    admit_groups(&root, json!([101]));
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let entry = history_page(&context, &format!("?conversation={OWNER_CHAT}")).0[0]["entry"].clone();
    let before = audit_rows(&root);

    let (status, body) = post(
        &context,
        "/api/settings/undo",
        json!({
            "entry": entry,
            "expectedTiming": {"memory.digest.time":"03:00","backup.time":"04:00","memory.digest.checkMinute":21}
        }),
    );

    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "expectedTiming requires a schedule time");
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE]["stored"], "primary");
    assert_eq!(audit_rows(&root), before);

    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entry}));
    assert_eq!(status, 200, "{body}");
    assert!(stored_conversations(&root).is_empty());
}

#[test]
fn conversation_settings_change_cut_off_before_its_audit_row_changes_nothing() {
    let (root, context) = settings_fixture("conversation settings cut off");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let (status, body) = set_route(&context, OWNER_CHAT, json!("backup"));
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));
    assert_eq!(status, 503, "a change cut off before its audit row is refused: {body}");
    assert_eq!(StoreProbe::at(&root.0).conversation_rows()[0].2, "\"primary\"", "the cut-off change left no value");
    assert_eq!(audit_rows(&root).len(), 1, "and no audit row");
    let (entries, _) = history_page(&context, "");
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));
    assert_eq!(status, 503, "{body}");
    assert_eq!(StoreProbe::at(&root.0).conversation_rows().len(), 1, "the cut-off undo left the stored value");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("backup"));
    assert_eq!((status, body["revision"].clone()), (200, json!(2)), "the next change continues: {body}");
}

#[test]
fn conversation_settings_concurrent_sets_each_store_one_change() {
    let (root, context) = settings_fixture("conversation settings concurrent");
    admit_groups(&root, json!([101, 102]));
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let writes = [(OWNER_CHAT, "primary"), ("group:101", "primary"), ("group:102", "primary"), (OWNER_CHAT, "backup"), ("group:101", "backup")];
    let context = &context;
    std::thread::scope(|scope| {
        let running: Vec<_> = writes
            .iter()
            .map(|(conversation, value)| scope.spawn(move || set_route(context, conversation, json!(value))))
            .collect();
        for writer in running {
            let (status, body) = writer.join().unwrap();
            assert_eq!(status, 200, "{body}");
        }
    });
    let stored = StoreProbe::at(&root.0).conversation_rows();
    assert_eq!(stored.len(), 3, "{stored:?}");
    let view = conversations_view(context);
    for (conversation, _, text, _, _) in &stored {
        let value: Value = serde_json::from_str(text).unwrap();
        let entry = view["conversations"].as_array().unwrap().iter().find(|entry| entry["conversation"] == conversation.as_str()).unwrap();
        assert_eq!(entry["settings"][ROUTE]["stored"], value, "{conversation}: the list shows the stored value");
    }
    assert_eq!(audit_rows(&root).len(), 5, "every write was one change with one audit row");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "no write touched config.json");
}

#[test]
fn conversation_settings_writes_take_the_configuration_gate_before_the_store_gate() {
    let (_root, context) = settings_fixture("conversation settings gate order");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    for writer in ["set", "reset", "undo"] {
        let (entries, _) = history_page(&context, "");
        let latest = entries[0]["entry"].clone();
        let config_gate = acquire_social_state_gate(&context).unwrap();
        let status = std::thread::scope(|scope| {
            let running = scope.spawn(|| match writer {
                "set" => set_route(&context, OWNER_CHAT, json!("backup")).0,
                "reset" => reset_route(&context, OWNER_CHAT).0,
                _ => post(&context, "/api/settings/undo", json!({"entry": latest})).0,
            });
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!running.is_finished(), "{writer} went ahead while another writer held the configuration gate");
            let store_gate = context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock");
            assert!(store_gate.is_ok(), "{writer} holds the store gate while it waits for the configuration gate");
            drop(store_gate);
            drop(config_gate);
            running.join().unwrap()
        });
        assert_eq!(status, 200, "{writer}");
    }
    assert_eq!(conversation_entry(&context, OWNER_CHAT).unwrap()["settings"][ROUTE]["stored"], "backup", "the undo restored the value before the reset");
}

#[test]
fn conversation_settings_are_never_chat_visible_or_writable() {
    let (root, context) = chat_fixture("conversation settings chat");
    let listed = chat(&context, "settings-get", json!({})).unwrap();
    for name in listed["writable"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        assert!(!name.starts_with("conversation") && !name.starts_with("engine"), "{name} is chat-writable");
    }
    assert!(listed["settings"].as_object().unwrap().keys().all(|name| !name.starts_with("conversation") && !name.starts_with("engine")), "{listed}");
    for name in ["conversationEngines", "conversationEngines.private:7001", "conversation.engine", "engineDefault", "engine.default", ROUTE] {
        let set = chat(&context, "settings-set", json!({"settingKey": name, "value": "harness"}));
        assert_eq!(set, Err(CHAT_WRITE_REFUSED_TEXT.to_string()), "{name}");
        let get = chat(&context, "settings-get", json!({"settingKey": name}));
        assert_eq!(get, Err(SETTINGS_READ_REFUSED.to_string()), "{name}");
    }
    assert!(!settings_db(&root).exists(), "no chat call created the store");
}

#[test]
fn conversation_settings_registry_agrees_with_the_engine_reader() {
    let globals: Vec<_> = crate::settings::registry().collect();
    let scoped: Vec<_> = crate::settings::conversation_registry().collect();
    assert!(!scoped.is_empty(), "the conversation scope has settings");
    for setting in &scoped {
        assert!(globals.iter().all(|global| global.key != setting.key), "{} is not a global key", setting.key);
        assert!(crate::settings::find(setting.key).is_none(), "{} is not a global setting", setting.key);
        assert_eq!(crate::settings::find_conversation(setting.key).map(|found| found.key), Some(setting.key));
        assert!(
            matches!(setting.key, "conversation.forwardLongReplies" | "conversation.automaticVisualInput")
                || globals.iter().any(|global| global.key == setting.global.key),
            "{}: its global setting is registered",
            setting.key
        );
        assert!(!setting.global.chat, "{}: never chat-writable", setting.key);
        assert!(!setting.label.is_empty() && !setting.hint.is_empty(), "{}", setting.key);
    }
    let mut keys: Vec<&str> = scoped.iter().map(|setting| setting.key).collect();
    let all = keys.len();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), all, "conversation keys are unique");
    assert!(crate::settings::find("engine.default").is_none());
    assert!(crate::settings::find_conversation("conversation.engine").is_none());
    assert_eq!(crate::turn_engine::Engine::parse(&json!("harness")).map(crate::turn_engine::Engine::id), Ok("harness"));
    for refused in [json!("dsh"), json!("other"), json!("HARNESS"), json!(1), Value::Null] {
        assert!(crate::turn_engine::Engine::parse(&refused).is_err(), "the reader fails closed on {refused}");
    }
}

#[test]
fn conversation_settings_page_lists_and_sets_through_the_routes() {
    let (root, context) = settings_fixture("conversation settings page");
    let (status, _) = admin_request(&context, "GET", "/settings/conversations", None);
    assert_eq!(status, 302, "legacy path redirects behind the console front");
    let (status, _) = admin_request(&context, "GET", "/conversations", None);
    assert_eq!(status, 200, "canonical SPA route is served behind the console front");
    let (status, body) = agent_request(&context, "GET", "/settings/conversations", None, "fixture-agent-token");
    assert_eq!(status, 403, "{body}");
    let body = conversations_view(&context);
    assert_eq!(
        body["settings"],
        json!([
            {
                "key": ROUTE, "scope": "conversation", "group": "model and cost", "label": "Model route",
                "hint": crate::settings::CONVERSATION_ROUTE.hint, "applies": "live",
                "kind": {"type": "route id", "maxChars": 64}, "default": null, "global": "harness.firstRoute",
            },
            {
                "key": "conversation.search", "scope": "conversation", "group": "model and cost", "label": "Search permission",
                "hint": crate::settings::CONVERSATION_SEARCH.hint, "applies": "live",
                "kind": {"type":"choice", "options":["route","managed","off"]}, "default":"route", "global":"webSearch.mode",
            },
            {
                "key": "conversation.automaticVisualInput", "scope":"conversation", "group":"model and cost",
                "label":"Automatic visual input", "hint":crate::settings::AUTOMATIC_VISUAL_INPUT.hint,
                "applies":"live", "kind":{"type":"switch"}, "default":true, "global":"conversation.automaticVisualInput",
            },
            {
                "key": crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.key,
                "scope": "conversation",
                "group": "voice",
                "label": crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.label,
                "hint": crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.hint,
                "applies": "live",
                "kind": {"type": "switch"},
                "default": false,
                "global": crate::settings::VOICE_STT_ENABLED.key,
            },
            {
                "key": crate::settings::CONVERSATION_VOICE_TTS.key,
                "scope": "conversation",
                "group": "voice",
                "label": crate::settings::CONVERSATION_VOICE_TTS.label,
                "hint": crate::settings::CONVERSATION_VOICE_TTS.hint,
                "applies": "live",
                "kind": {"type": "switch"},
                "default": false,
                "global": crate::settings::VOICE_TTS_ENABLED.key,
            },
            {
                "key": crate::settings::CONVERSATION_FORWARD_LONG_REPLIES.key,
                "scope": "conversation",
                "group": "send limits",
                "label": crate::settings::CONVERSATION_FORWARD_LONG_REPLIES.label,
                "hint": crate::settings::CONVERSATION_FORWARD_LONG_REPLIES.hint,
                "applies": "live",
                "kind": {"type": "choice", "options": ["inherit", "on", "off"]},
                "default": "inherit",
                "global": "conversation.forwardLongReplies",
            },
            {
                "key":"conversation.temporary","scope":"conversation","group":"memory and digest",
                "label":"Temporary conversation","applies":"live","global":"memory.temporary",
                "hint":"Exclude new messages from long-term learning, including after this is switched off.",
                "kind":{"type":"switch"},"default":false
            }
        ]),
        "the list names the conversation scope"
    );
    assert_eq!(
        body["conversations"],
        json!([{"conversation": OWNER_CHAT, "admitted": true, "automaticVisualInputStatus":"unavailable", "settings": {
            "conversation.automaticVisualInput": {"stored": null, "storedNone": false, "value": true},
            ROUTE: {"stored": null, "storedNone": false, "value": null},
            "conversation.search": {"stored": null, "storedNone": false, "value": "route"},
            "conversation.voiceTranscription": {"stored": null, "storedNone": false, "value": false},
            "conversation.voiceTts": {"stored": null, "storedNone": false, "value": false},
            "conversation.forwardLongReplies": {"stored": null, "storedNone": false, "value": "inherit"},
            "conversation.temporary":{"stored":null,"storedNone":false,"value":false},
        }}])
    );
    assert!(body["note"].as_str().unwrap().contains("harness"), "the page explains the setting: {body}");
    assert!(!settings_db(&root).exists(), "listing conversation settings creates no store");
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let entry = conversation_entry(&context, OWNER_CHAT).unwrap();
    assert_eq!(entry["settings"][ROUTE], json!({"stored": "primary", "storedNone": false, "value": "primary"}), "the next list shows the new value");
    let routes = include_str!("../../console_settings/conversation.rs");
    assert!(!routes.contains("write_atomic(RuntimeArea::Config"), "console_settings/conversation.rs writes config.json itself");
}

#[test]
fn forward_long_replies_conversation_setting_resolves_inherit_only_for_owner_private() {
    let (_root, context) = access_fixture("forward long replies conversation setting");
    let cfg = context.load_config().unwrap();

    // Default / inherit resolves on ONLY for private:<ownerQQ>.
    assert!(crate::settings::send::forward_long_replies_enabled(&context, &cfg, OWNER_CHAT));
    assert!(!crate::settings::send::forward_long_replies_enabled(&context, &cfg, KEPT_GROUP));
    assert!(!crate::settings::send::forward_long_replies_enabled(&context, &cfg, "private:99999"));

    // Without ownerQQ configured, inherit stays off.
    let mut no_owner = cfg.clone();
    no_owner.as_object_mut().unwrap().remove("ownerQQ");
    assert!(!crate::settings::send::resolve_forward_long_replies(&no_owner, Some("inherit"), OWNER_CHAT));

    // Set group -> on and owner private -> off via console routes.
    let (status, body) = post(
        &context,
        "/api/settings/conversation/set",
        json!({"conversation": KEPT_GROUP, "setting": "conversation.forwardLongReplies", "value": "on"}),
    );
    assert_eq!(status, 200, "{body}");
    assert!(crate::settings::send::forward_long_replies_enabled(&context, &cfg, KEPT_GROUP));

    let (status, body) = post(
        &context,
        "/api/settings/conversation/set",
        json!({"conversation": OWNER_CHAT, "setting": "conversation.forwardLongReplies", "value": "off"}),
    );
    assert_eq!(status, 200, "{body}");
    assert!(!crate::settings::send::forward_long_replies_enabled(&context, &cfg, OWNER_CHAT));

    // Reject invalid choice values.
    let (status, body) = post(
        &context,
        "/api/settings/conversation/set",
        json!({"conversation": KEPT_GROUP, "setting": "conversation.forwardLongReplies", "value": "yes"}),
    );
    assert_eq!(status, 400, "{body}");

    // Reset restores inherit behavior.
    let (status, body) = post(
        &context,
        "/api/settings/conversation/reset",
        json!({"conversation": KEPT_GROUP, "setting": "conversation.forwardLongReplies"}),
    );
    assert_eq!(status, 200, "{body}");
    assert!(!crate::settings::send::forward_long_replies_enabled(&context, &cfg, KEPT_GROUP));
}

#[test]
fn conversation_settings_undo_never_stores_a_value_for_a_conversation_that_is_not_admitted() {
    let (root, context) = access_fixture("conversation settings undo admission");
    let (status, body) = set_route(&context, LOST_GROUP, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={LOST_GROUP}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "the set is undone while the conversation is admitted: {body}");
    // The conversation leaves its allow list with no value stored, so the clear has nothing to remove.
    let (status, body) = post(&context, "/api/conversations/scope", json!({"conversation": LOST_GROUP, "action": "remove", "confirm": true}));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={LOST_GROUP}"));
    assert_eq!(entries.len(), 2, "the removal wrote no clear: {entries:?}");
    let audit = audit_rows(&root).len();
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!((status, body["error"].clone()), (409, json!(NOT_ADMITTED)), "an undo that would store a value for a conversation that is not admitted: {body}");
    assert!(stored_conversations(&root).is_empty(), "no value is stored for a conversation that is not admitted");
    assert_eq!(audit_rows(&root).len(), audit, "and the refused undo wrote no audit row");
    // Admitted again, the same undo stores the value.
    let (status, body) = post(&context, "/api/conversations/scope", json!({"conversation": LOST_GROUP, "action": "admit", "confirm": true}));
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "an admitted conversation gets its value back: {body}");
    assert_eq!(stored_conversations(&root), vec![LOST_GROUP.to_string()]);
    // An undo that removes a value stays allowed after a hand edit denied the conversation, which the stored allow list cannot override.
    write_config(&root, |config| config["deny"]["groups"] = json!([7002]));
    assert_eq!(
        conversation_entry(&context, LOST_GROUP).unwrap()["admitted"],
        json!(false),
        "the conversation must be unadmitted under the effective overlay before the removing undo"
    );
    let (entries, _) = history_page(&context, &format!("?conversation={LOST_GROUP}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "removing a value needs no admission: {body}");
    assert!(stored_conversations(&root).is_empty(), "the value is removed");
}

#[test]
fn conversation_settings_undo_admission_matches_set_and_reset() {
    let (root, context) = settings_fixture("conversation settings undo parity");
    write_config(&root, |config| config["allow"]["private"] = json!([]));
    // Create a removable->restorable entry for OWNER_CHAT while it is admitted as configured owner.
    let (status, body) = set_route(&context, OWNER_CHAT, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={OWNER_CHAT}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={OWNER_CHAT}"));
    let restore_owner_entry = entries[0]["entry"].clone();

    // In closed-agent mode, closed-agent-owner.json overrides ownerQQ: set, reset, and undo must agree.
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"closed-agent"}"#).unwrap();
    context.write_atomic(RuntimeArea::Data, "closed-agent-owner.json", br#"{"ownerQQ":515151}"#).unwrap();
    assert!(
        conversation_entry(&context, OWNER_CHAT).is_none(),
        "configured owner is neither admitted nor stored when closed-agent owner wins"
    );
    let (set_status, set_body) = set_route(&context, OWNER_CHAT, json!("primary"));
    let (reset_status, reset_body) = reset_route(&context, OWNER_CHAT);
    let (undo_status, undo_body) = post(&context, "/api/settings/undo", json!({"entry": restore_owner_entry}));
    assert_eq!(
        (set_status, set_body["error"].clone()),
        (409, json!(NOT_ADMITTED)),
        "{set_body}"
    );
    assert_eq!(
        (reset_status, reset_body["error"].clone()),
        (set_status, set_body["error"].clone()),
        "{reset_body}"
    );
    assert_eq!(
        (undo_status, undo_body["error"].clone()),
        (set_status, set_body["error"].clone()),
        "undo must match set when closed-agent owner overrides ownerQQ: {undo_body}"
    );

    // The active admin-agent owner is admitted for set, reset, and restoring undo.
    let admin_owner = "private:515151";
    let (status, body) = set_route(&context, admin_owner, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let (status, body) = set_route(&context, admin_owner, json!("backup"));
    assert_eq!(status, 200, "{body}");
    let (admin_entries, _) = history_page(&context, &format!("?conversation={admin_owner}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": admin_entries[0]["entry"]}));
    assert_eq!((status, body["stored"].clone()), (200, json!("primary")), "{body}");

    // When runtime configuration is unnormalizable (invalid closed-agent-owner.json), set, reset, and undo all return 503.
    let (admin_entries, _) = history_page(&context, &format!("?conversation={admin_owner}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": admin_entries[0]["entry"]}));
    assert_eq!(status, 200, "{body}");
    let (admin_entries, _) = history_page(&context, &format!("?conversation={admin_owner}"));
    let restore_admin_entry = admin_entries[0]["entry"].clone();
    context.write_atomic(RuntimeArea::Data, "closed-agent-owner.json", br#"{"ownerQQ":"not-an-id"}"#).unwrap();

    let route_post = |path: &str, payload: Value| -> (u16, Value) {
        let (status, _, reply, _) = crate::console_settings::route(
            crate::console_front::AdminCaller::new(&context),
            "POST",
            path,
            &HashMap::new(),
            &payload.to_string(),
        );
        (status, serde_json::from_str(&reply).unwrap_or(Value::Null))
    };
    let (set_status, set_body) = route_post(
        "/api/settings/conversation/set",
        json!({"conversation": admin_owner, "setting": ROUTE, "value": "primary"}),
    );
    let (reset_status, reset_body) = route_post(
        "/api/settings/conversation/reset",
        json!({"conversation": admin_owner, "setting": ROUTE}),
    );
    let (undo_status, undo_body) = route_post(
        "/api/settings/undo",
        json!({"entry": restore_admin_entry}),
    );
    assert_eq!(set_status, 503, "{set_body}");
    assert_eq!((reset_status, reset_body["error"].clone()), (set_status, set_body["error"].clone()), "{reset_body}");
    assert_eq!(
        (undo_status, undo_body["error"].clone()),
        (set_status, set_body["error"].clone()),
        "undo must return 503 on unnormalizable config just like set: {undo_body}"
    );
}

/// #162: the refusal of a value that is not a route id.
const ROUTE_REFUSED: &str = "conversation.route must be a route id of 1 to 64 ASCII letters, digits, '.', '_' or '-', not default";

/// #162: the `conversation` row of `GET /api/settings/models`.
fn model_row(body: &Value, conversation: &str) -> Value {
    body["conversations"].as_array().unwrap().iter().find(|row| row["conversation"] == conversation).cloned().unwrap_or_else(|| panic!("{conversation} is listed: {body}"))
}

#[test]
fn model_route_list_exposes_checked_turn_limits_without_writing_defaults() {
    let (root, context) = settings_fixture("route turn limits");
    let read_limits = || {
        let (status, body) = admin_request(&context, "GET", "/api/settings/models", None);
        assert_eq!(status, 200);
        body["turnLimits"].clone()
    };
    let initial = read_limits();
    assert_eq!(initial["chatSeconds"], 180);
    assert_eq!(initial["chatSource"], "default");
    write_config(&root, |cfg| {
        cfg["socialV2"]["turnTimeoutSecs"] = json!(1);
        cfg["socialV2"]["wake"]["turnHardCapMs"] = json!(510_000);
        cfg["socialV2"]["wake"]["turnCeilingMs"] = json!(600_000);
    });
    let config = root.0.join("config/config.json");
    let before = std::fs::read(&config).unwrap();
    let saved = read_limits();
    assert_eq!(saved, json!({
        "chatSeconds":3, "chatSource":"file", "mimicHardCapMs":510_000, "mimicCeilingMs":600_000
    }));
    assert_eq!(std::fs::read(config).unwrap(), before);
}

#[test]
fn model_route_list_shows_the_chain_health_prices_and_each_conversations_order_with_no_dsh_running() {
    // The fixture's DSH address has nothing listening: the list reads only the configuration, the store and route health.
    let (root, context) = settings_fixture("model route list");
    admit_groups(&root, json!([101]));
    write_config(&root, |config| {
        config["harness"] = json!({"routes": [
            {"id": "a", "model": "deepseek-v4-pro", "reasoningEffort": "high"},
            {"id": "b", "model": "m-synthetic-model-key-162", "maxOutputTokens": 1000, "retry429": false},
        ]});
    });
    std::fs::write(root.0.join("config/harness-api-key"), "synthetic-model-key-162").unwrap();
    let chain = crate::harness::routes::chain(&context.load_config().unwrap()).unwrap();
    crate::harness::route_health::observe(&context, &chain, 1, crate::harness::route_health::Seen::Failed { class: "quota" });
    let (status, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{body}");
    let routes = body["routes"].as_array().unwrap().clone();
    assert_eq!((routes[1]["health"]["state"].clone(), routes[1]["health"]["class"].clone()), (json!("failed"), json!("quota")), "{body}");
    assert!(routes[1]["health"]["since"].is_i64(), "{body}");
    assert_eq!(routes[0]["health"], json!({"state": "unknown"}), "nothing observed for route a");
    assert_eq!(
        (routes[0]["id"].clone(), routes[0]["model"].clone(), routes[0]["reasoningEffort"].clone(), routes[0]["maxOutputTokens"].clone(), routes[0]["retry429"].clone()),
        (json!("a"), json!("deepseek-v4-pro"), json!("high"), json!(4096), json!(true))
    );
    assert_eq!(
        (routes[1]["model"].clone(), routes[1]["maxOutputTokens"].clone(), routes[1]["retry429"].clone()),
        (json!("m-[REDACTED]"), json!(1000), json!(false)),
        "the harness credential is never returned"
    );
    assert!(!body.to_string().contains("synthetic-model-key-162"), "{body}");
    assert_eq!((routes[0]["price"]["label"].clone(), routes[0]["price"]["estimated"].clone()), (json!("DeepSeek-V4-Pro-0813"), json!(false)));
    assert_eq!(routes[1]["price"]["estimated"], true, "a model the price table lacks is priced as an estimate");
    assert_eq!((body["allFailed"].clone(), body["firstRoute"].clone(), body["setting"].clone()), (json!(false), Value::Null, json!(ROUTE)));
    assert_eq!(
        model_row(&body, OWNER_CHAT),
        json!({"conversation": OWNER_CHAT, "admitted": true, "stored": null, "storedNone": false, "route": null, "inChain": false, "order": ["a", "b"]})
    );
    // A conversation's route is set through the settings routes and listed with the order its next turn walks.
    let (status, reply) = post(&context, "/api/settings/conversation/set", json!({"conversation": "group:101", "setting": ROUTE, "value": "b"}));
    assert_eq!(status, 200, "{reply}");
    let (_, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(
        model_row(&body, "group:101"),
        json!({"conversation": "group:101", "admitted": true, "stored": "b", "storedNone": false, "route": "b", "inChain": true, "order": ["b", "a"]})
    );
    assert_eq!(model_row(&body, OWNER_CHAT)["order"], json!(["a", "b"]), "another conversation keeps the configured order");
    // The global first route applies to a conversation without its own.
    let (status, reply) = post(&context, "/api/settings/set", json!({"setting": "harness.firstRoute", "value": "b"}));
    assert_eq!(status, 200, "{reply}");
    let (_, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!((body["firstRoute"].clone(), model_row(&body, OWNER_CHAT)["order"].clone()), (json!("b"), json!(["b", "a"])));
    // The setting was seeded on the first settings write. A hand edit cannot replace its chain.
    write_config(&root, |config| config["harness"]["routes"][1]["id"] = json!("b2"));
    let (_, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(model_row(&body, "group:101")["order"], json!(["b", "a"]));
    // When a settings write removes a conversation's selected route, the selection is still listed and ignored.
    let routes = stored_config(&root)["harness"]["routes"].clone();
    let (status, reply) = post(&context, "/api/settings/set", json!({"setting": "harness.routes", "value": routes}));
    assert_eq!(status, 200, "{reply}");
    let (_, body) = admin_request(&context, "GET", "/api/settings/models", None);
    let row = model_row(&body, "group:101");
    assert_eq!((row["route"].clone(), row["inChain"].clone(), row["order"].clone()), (json!("b"), json!(false), json!(["a", "b2"])));
    // The legacy path redirects, canonical SPA route is served, and the list requires admin + selected runtime.
    let (status, _) = admin_request(&context, "GET", "/settings/models", None);
    assert_eq!(status, 302, "legacy path redirects behind the console front");
    let (status, _) = admin_request(&context, "GET", "/models", None);
    assert_eq!(status, 200, "canonical SPA route is served behind the console front");
    for path in ["/settings/models", "/api/settings/models"] {
        let (status, reply) = agent_request(&context, "GET", path, None, "fixture-agent-token");
        assert_eq!(status, 403, "{path}: {reply}");
    }
    let source = include_str!("../../console_settings/models.rs");
    assert!(!source.contains("write_atomic(RuntimeArea::Config") && !source.contains("dsh"), "the list writes nothing and asks no DSH");

    let (legacy_root, legacy) = settings_fixture("model route list with legacy engine map");
    write_config(&legacy_root, |config| config["conversationEngines"] = json!({OWNER_CHAT: "harness"}));
    let config_path = legacy_root.0.join("config/config.json");
    let before = std::fs::read(&config_path).unwrap();
    let (status, _) = admin_request(&legacy, "GET", "/api/settings/models", None);
    assert_eq!(status, 200);
    assert_eq!(std::fs::read(config_path).unwrap(), before, "model route reads must leave the legacy map alone");
    assert!(!settings_db(&legacy_root).exists(), "model route reads must leave the store absent");
}

#[test]
fn model_route_setting_is_kept_per_conversation_and_a_reset_stores_none_that_an_undo_restores() {
    let (root, context) = settings_fixture("model route setting");
    let set = |value: Value| post(&context, "/api/settings/conversation/set", json!({"conversation": OWNER_CHAT, "setting": ROUTE, "value": value}));
    let (status, body) = set(json!("b"));
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&context, "/api/settings/conversation/reset", json!({"conversation": OWNER_CHAT, "setting": ROUTE}));
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(true)), "{body}");
    assert_eq!(crate::settings::conversation_value(&context, OWNER_CHAT, ROUTE), Some(Value::Null), "a reset stores none");
    let (status, body) = set(json!("c"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={OWNER_CHAT}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!((status, body["stored"].clone()), (200, Value::Null), "undoing the change after a reset restores none: {body}");
    assert_eq!(crate::settings::conversation_value(&context, OWNER_CHAT, ROUTE), Some(Value::Null));
    assert_eq!(model_row(&admin_request(&context, "GET", "/api/settings/models", None).1, OWNER_CHAT)["route"], Value::Null);
    for value in [json!("default"), json!("a b"), json!(""), json!(" a"), json!("x".repeat(65)), Value::Null, json!(1)] {
        let (status, body) = set(value.clone());
        assert_eq!((status, body["error"].clone()), (400, json!(ROUTE_REFUSED)), "{value}");
    }
    // Both scopes leave the bootstrap file unchanged.
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "harness.firstRoute", "value": "b"}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(context.load_config().unwrap()["harness"]["firstRoute"], "b");
    assert!(!std::fs::read_to_string(root.0.join("config/config.json")).unwrap().contains(ROUTE), "no conversation's route reaches config.json");
    assert_eq!(crate::settings::conversation_value(&context, "group:101", ROUTE), None, "a conversation without a value");
    assert_eq!(crate::settings::conversation_value(&context, "group:1/x", ROUTE), None, "not a conversation key");
    assert_eq!(crate::settings::conversation_value(&context, OWNER_CHAT, "harness.firstRoute"), None, "not a conversation setting");
    assert_eq!(setting_view(&context, "harness.firstRoute")["kind"], json!({"type": "route id", "maxChars": 64}));
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "harness.firstRoute", "value": "a/b"}));
    assert_eq!((status, body["error"].clone()), (400, json!("harness.firstRoute must be a route id of 1 to 64 ASCII letters, digits, '.', '_' or '-', not default")));
    // Old and newer stores: a version-1 store holds no conversation value, and a store this release cannot read gives
    // none, so the global setting applies and no turn fails.
    let (old_root, old) = settings_fixture("model route old store");
    let (status, body) = set_quiet(&old, json!(4500));
    assert_eq!(status, 200, "{body}");
    assert_eq!((StoreProbe::at(&old_root.0).user_version(), crate::settings::conversation_value(&old, OWNER_CHAT, ROUTE)), (1, None));
    let (newer_root, newer) = settings_fixture("model route newer store");
    StoreProbe::at(&newer_root.0).build("CREATE TABLE later (x INTEGER); PRAGMA user_version=4;");
    assert_eq!(crate::settings::conversation_value(&newer, OWNER_CHAT, ROUTE), None, "a newer store reads as no value");
}

#[test]
fn conversation_voice_transcription_inherits_global_resets_to_inherit_and_clears_on_removal() {
    let (root, context) = access_fixture("conversation voice transcription");
    let stt_key = crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.key;
    let global_key = crate::settings::VOICE_STT_ENABLED.key;
    let set_stt = |conv: &str, value: Value| {
        post(&context, "/api/settings/conversation/set", json!({"conversation": conv, "setting": stt_key, "value": value}))
    };
    let reset_stt = |conv: &str| {
        post(&context, "/api/settings/conversation/reset", json!({"conversation": conv, "setting": stt_key}))
    };

    // Unset conversation inherits global switch (default false, then true when global enabled).
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][stt_key],
        json!({"stored": null, "storedNone": false, "value": false})
    );
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": global_key, "value": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][stt_key],
        json!({"stored": null, "storedNone": false, "value": true})
    );

    // Explicit false overrides global true; reset removes override so it inherits global true again.
    let (status, body) = set_stt(KEPT_GROUP, json!(false));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][stt_key],
        json!({"stored": false, "storedNone": false, "value": false})
    );
    assert_eq!(crate::settings::conversation_value(&context, KEPT_GROUP, stt_key), Some(json!(false)));

    let (status, body) = reset_stt(KEPT_GROUP);
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(true)), "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][stt_key],
        json!({"stored": null, "storedNone": false, "value": true})
    );
    assert_eq!(crate::settings::conversation_value(&context, KEPT_GROUP, stt_key), None);

    // Second reset while already unset is a no-op.
    let (status, body) = reset_stt(KEPT_GROUP);
    assert_eq!((status, body["changed"].clone()), (200, json!(false)), "{body}");

    // Undo after reset restores the previous stored false override.
    let (entries, _) = history_page(&context, &format!("?conversation={KEPT_GROUP}"));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entries[0]["entry"]}));
    assert_eq!((status, body["stored"].clone()), (200, json!(false)), "{body}");
    assert_eq!(crate::settings::conversation_value(&context, KEPT_GROUP, stt_key), Some(json!(false)));

    // Invalid values are refused.
    for invalid in [Value::Null, json!("true"), json!(1), json!([])] {
        let (status, body) = set_stt(KEPT_GROUP, invalid.clone());
        assert_eq!(status, 400, "{invalid}: {body}");
        assert_eq!(body["error"], "conversation.voiceTranscription must be true or false");
    }

    // Removing an admitted conversation clears its conversation.voiceTranscription override.
    let (status, body) = set_stt(LOST_GROUP, json!(true));
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &context,
        "/api/conversations/scope",
        json!({"conversation": LOST_GROUP, "action": "remove", "confirm": true}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(crate::settings::conversation_value(&context, LOST_GROUP, stt_key), None);
    let _ = root;
}

#[test]
fn voice_tts_settings_conversation_override_inherits_global_resets_and_clears_on_removal() {
    let (root, context) = access_fixture("conversation voice tts");
    let tts_key = "conversation.voiceTts";
    let global_key = "socialV2.voice.tts.enabled";
    let set_tts = |conv: &str, value: Value| {
        post(&context, "/api/settings/conversation/set", json!({"conversation": conv, "setting": tts_key, "value": value}))
    };
    let reset_tts = |conv: &str| {
        post(&context, "/api/settings/conversation/reset", json!({"conversation": conv, "setting": tts_key}))
    };

    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][tts_key],
        json!({"stored": null, "storedNone": false, "value": false})
    );
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": global_key, "value": true}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][tts_key],
        json!({"stored": null, "storedNone": false, "value": true})
    );

    let (status, body) = set_tts(KEPT_GROUP, json!(false));
    assert_eq!(status, 200, "{body}");
    assert_eq!(crate::settings::conversation_value(&context, KEPT_GROUP, tts_key), Some(json!(false)));

    let (status, body) = reset_tts(KEPT_GROUP);
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(true)), "{body}");
    assert_eq!(crate::settings::conversation_value(&context, KEPT_GROUP, tts_key), None);

    for invalid in [Value::Null, json!("true"), json!(1)] {
        let (status, body) = set_tts(KEPT_GROUP, invalid.clone());
        assert_eq!(status, 400, "{invalid}: {body}");
        assert_eq!(body["error"], "conversation.voiceTts must be true or false");
    }

    let (status, body) = set_tts(LOST_GROUP, json!(true));
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &context,
        "/api/conversations/scope",
        json!({"conversation": LOST_GROUP, "action": "remove", "confirm": true}),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(crate::settings::conversation_value(&context, LOST_GROUP, tts_key), None);
    let _ = root;
}

#[test]
fn conversation_settings_and_models_distinguish_unset_from_stored_none() {
    let (root, context) = access_fixture("stored-none markers");
    write_config(&root, |config| {
        config["harness"] = json!({
            "firstRoute": "b",
            "routes": [
                {"id": "a", "model": "deepseek-v4-pro"},
                {"id": "b", "model": "gpt-5"},
            ]
        });
    });

    // Unset conversation: stored is null, storedNone is false, inherits global firstRoute ("b").
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][ROUTE],
        json!({"stored": null, "storedNone": false, "value": "b"})
    );
    let (status, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        model_row(&body, KEPT_GROUP),
        json!({
            "conversation": KEPT_GROUP,
            "admitted": true,
            "stored": null,
            "storedNone": false,
            "route": "b",
            "inChain": true,
            "order": ["b", "a"]
        })
    );

    // First set ("a"): history records absent old (oldStoredNone=false) -> "a" (newStoredNone=false).
    let (status, body) = set_route(&context, KEPT_GROUP, json!("a"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={KEPT_GROUP}&setting={ROUTE}"));
    assert_eq!(
        (
            entries[0]["old"].clone(),
            entries[0]["oldStoredNone"].clone(),
            entries[0]["new"].clone(),
            entries[0]["newStoredNone"].clone()
        ),
        (Value::Null, json!(false), json!("a"), json!(false)),
        "{entries:?}"
    );

    // Reset stores JSON null (storedNone=true), overriding harness.firstRoute to walk configured order.
    let (status, body) = reset_route(&context, KEPT_GROUP);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][ROUTE],
        json!({"stored": null, "storedNone": true, "value": null})
    );
    let (_, body) = admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(
        model_row(&body, KEPT_GROUP),
        json!({
            "conversation": KEPT_GROUP,
            "admitted": true,
            "stored": null,
            "storedNone": true,
            "route": null,
            "inChain": false,
            "order": ["a", "b"]
        })
    );
    let (entries, _) = history_page(&context, &format!("?conversation={KEPT_GROUP}&setting={ROUTE}"));
    assert_eq!(
        (
            entries[0]["old"].clone(),
            entries[0]["oldStoredNone"].clone(),
            entries[0]["new"].clone(),
            entries[0]["newStoredNone"].clone()
        ),
        (json!("a"), json!(false), Value::Null, json!(true)),
        "{entries:?}"
    );

    // Setting after reset shows oldStoredNone=true on the audit entry.
    let (status, body) = set_route(&context, KEPT_GROUP, json!("b"));
    assert_eq!(status, 200, "{body}");
    let (entries, _) = history_page(&context, &format!("?conversation={KEPT_GROUP}&setting={ROUTE}"));
    assert_eq!(
        (
            entries[0]["old"].clone(),
            entries[0]["oldStoredNone"].clone(),
            entries[0]["new"].clone(),
            entries[0]["newStoredNone"].clone()
        ),
        (Value::Null, json!(true), json!("b"), json!(false)),
        "{entries:?}"
    );

    // A non-null-default setting reset removes the row (newStoredNone=false, storedNone=false).
    let stt_key = crate::settings::CONVERSATION_VOICE_TRANSCRIPTION.key;
    let (status, body) = post(&context, "/api/settings/conversation/set", json!({"conversation": KEPT_GROUP, "setting": stt_key, "value": true}));
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&context, "/api/settings/conversation/reset", json!({"conversation": KEPT_GROUP, "setting": stt_key}));
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        conversation_entry(&context, KEPT_GROUP).unwrap()["settings"][stt_key],
        json!({"stored": null, "storedNone": false, "value": false})
    );
    let (entries, _) = history_page(&context, &format!("?conversation={KEPT_GROUP}&setting={stt_key}"));
    assert_eq!(
        (
            entries[0]["old"].clone(),
            entries[0]["oldStoredNone"].clone(),
            entries[0]["new"].clone(),
            entries[0]["newStoredNone"].clone()
        ),
        (json!(true), json!(false), Value::Null, json!(false)),
        "{entries:?}"
    );
}

#[test]
fn conversation_settings_undo_restoring_stored_none_refuses_unadmitted_conversation_with_409() {
    let (root, context) = access_fixture("undo stored-none unadmitted");
    let (status, body) = set_route(&context, LOST_GROUP, json!("primary"));
    assert_eq!(status, 200, "{body}");
    let (status, body) = reset_route(&context, LOST_GROUP);
    assert_eq!(status, 200, "{body}");
    let (status, body) = set_route(&context, LOST_GROUP, json!("backup"));
    assert_eq!(status, 200, "{body}");

    let (entries, _) = history_page(&context, &format!("?conversation={LOST_GROUP}&setting={ROUTE}"));
    let entry_id = entries[0]["entry"].clone();

    // Unadmit LOST_GROUP without clearing stored rows (deny list).
    write_config(&root, |config| config["deny"]["groups"] = json!([7002]));
    let audit_before = audit_rows(&root).len();

    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entry_id}));
    assert_eq!(
        (status, body["error"].clone()),
        (409, json!(NOT_ADMITTED)),
        "undo restoring stored-none must refuse unadmitted conversation: {body}"
    );
    assert_eq!(
        crate::settings::conversation_value(&context, LOST_GROUP, ROUTE),
        Some(json!("backup"))
    );
    assert_eq!(audit_rows(&root).len(), audit_before);

    // Re-admitting allows the same undo to restore stored-none (Some(Value::Null)).
    write_config(&root, |config| config["deny"]["groups"] = json!([]));
    let (status, body) = post(&context, "/api/settings/undo", json!({"entry": entry_id}));
    assert_eq!((status, body["stored"].clone()), (200, Value::Null), "{body}");
    assert_eq!(
        crate::settings::conversation_value(&context, LOST_GROUP, ROUTE),
        Some(Value::Null)
    );
}

#[test]
fn temporary_scope_is_independent_of_recall_and_exposes_a_revocation_revision() {
    let (_root, context) = settings_fixture("temporary conversation");
    let cfg = context.load_config().unwrap();
    let (initial, revision) = crate::settings::temporary(&context, &cfg, OWNER_CHAT).unwrap();
    assert!(!initial);
    let scoped = |value| {
        post(
            &context,
            "/api/settings/conversation/set",
            json!({"conversation":OWNER_CHAT,"setting":"conversation.temporary","value":value}),
        )
    };
    assert_eq!(scoped(true).0, 200);
    let (temporary, revoked) = crate::settings::temporary(&context, &cfg, OWNER_CHAT).unwrap();
    assert!(temporary && revoked > revision);
    assert_eq!(scoped(false).0, 200);
    let (temporary, restored) = crate::settings::temporary(&context, &cfg, OWNER_CHAT).unwrap();
    assert!(!temporary && restored > revoked);
    assert_eq!(crate::settings::LEARNING_MODE.read(&cfg), "scheduled");
}

#[test]
fn automatic_visual_input_requires_a_known_policy_even_when_the_file_has_a_working_primary() {
    let (root, context) = settings_fixture("visual invalid policy");
    std::fs::write(root.0.join("config/harness-api-key"), "local-fixture-credential").unwrap();
    write_config(&root, |cfg| {
        cfg["harness"] = json!({"routes":[{"id":"a","model":"qwen3.8-flash"}]});
    });
    let status = || conversation_entry(&context, OWNER_CHAT).unwrap()["automaticVisualInputStatus"].clone();
    assert_eq!(status(),"enabled");
    assert_eq!(post(&context,"/api/settings/set",json!({"setting":"harness.firstRoute","value":"a"})).0,200);
    let db = rusqlite::Connection::open(settings_db(&root)).unwrap();
    db.execute("UPDATE settings SET value='false' WHERE key='harness.firstRoute'", []).unwrap();
    assert_eq!(status(),"unavailable");
    db.execute("UPDATE settings SET value='null' WHERE key='harness.firstRoute'", []).unwrap();
    assert_eq!(status(),"enabled");
    let setting = "conversation.automaticVisualInput";
    assert_eq!(post(&context,"/api/settings/conversation/set",json!({"setting":setting,"value":true,"conversation":OWNER_CHAT})).0,200);
    db.execute("UPDATE conversation_settings SET value='null' WHERE key=?1",[setting]).unwrap();
    assert_eq!(status(),"unavailable");
}

fn visual_fixture() -> (FixtureRoot, RuntimeContext) {
    let (root, context) = settings_fixture("visual permissions");
    std::fs::write(root.0.join("config/harness-api-key"), "local-fixture-credential").unwrap();
    write_config(&root, |cfg| {
        cfg["harness"] = json!({"routes":[{"id":"a","model":"qwen3.8-flash"}]});
    });
    (root, context)
}

fn visual_access(context: &RuntimeContext) -> crate::media::visual::wake::Access {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let (policy, access) = crate::settings::visual_input_for(context, OWNER_CHAT, end, true, crate::settings::VisualRead::Preflight).unwrap();
    assert!(matches!(policy, crate::settings::VisualPolicy::Enabled(_)));
    access
}

fn visual_policy(context: &RuntimeContext) -> crate::settings::VisualPolicy {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
    crate::settings::visual_input(context, OWNER_CHAT, end).unwrap()
}

fn visual_unavailable(context: &RuntimeContext) -> bool {
    let row = conversation_entry(context, OWNER_CHAT).unwrap();
    row["automaticVisualInputStatus"] == "unavailable"
        && matches!(visual_policy(context), crate::settings::VisualPolicy::Denied("unavailable"))
}

#[test]
fn automatic_visual_input_requires_readable_explicit_caps_before_and_after_seeding() {
    use crate::settings::VisualPolicy::{Enabled, Other};
    let (root, context) = visual_fixture();
    let Enabled(uncapped) = visual_policy(&context) else { panic!("absent limits") };
    assert_eq!((uncapped.bytes, uncapped.count, uncapped.pixels), (None, 314, 64_000_000));
    let mut granted = Vec::new();
    for (name, min, max) in [("maxBytes", 262_144, 20_971_520), ("maxCount", 1, 8), ("maxPixels", 1_000_000, 64_000_000)] {
        for bad in [Value::Null, json!("2"), json!(false), json!(0), json!(-1), json!(min - 1), json!(max + 1)] {
            write_config(&root, |cfg| cfg["socialV2"] = json!({"media":{(name):bad}}));
            if !visual_unavailable(&context) {
                granted.push(format!("{name}={bad}"));
            }
        }
    }
    let invalid = json!({"maxBytes":1,"maxCount":9,"maxPixels":3});
    write_config(&root, |cfg| cfg["socialV2"]["media"] = invalid.clone());
    context.migrate_settings_from_config_json().unwrap();
    if !visual_unavailable(&context) || stored_config(&root)["socialV2"]["media"] != invalid {
        granted.push("migration".into());
    }
    let set = |key, value| { crate::settings::apply(&context, key, &value, "owner", "console").unwrap(); };
    set("socialV2.media.maxCount", json!(2));
    if !visual_unavailable(&context) {
        granted.push("partial repair".into());
    }
    set("socialV2.media.maxBytes", json!(262_144));
    set("socialV2.media.maxPixels", json!(1_000_000));
    let Enabled(capped) = visual_policy(&context) else { panic!("valid overrides") };
    assert_eq!((capped.bytes, capped.count, capped.pixels), (Some(262_144), 2, 1_000_000));
    for bad in [Value::Null, json!(false), json!({"media":null}), json!({"media":[]})] {
        write_config(&root, |cfg| cfg["socialV2"] = bad.clone());
        if !visual_unavailable(&context) {
            granted.push(format!("parent {bad}"));
        }
    }
    write_config(&root, |cfg| cfg["socialV2"] = json!({}));
    let db = StoreProbe::at(&root.0);
    for (key, valid) in [
        ("socialV2.media.maxBytes", 262_144), ("socialV2.media.maxCount", 2), ("socialV2.media.maxPixels", 1_000_000)
    ] {
        db.set_value(key, "null");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        assert!(!matches!(crate::settings::visual_input(&context, OWNER_CHAT, end), Ok(Enabled(_))));
        db.set_value(key, &valid.to_string());
    }
    set("harness.routes", json!([{"id":"a","model":"other"}]));
    write_config(&root, |cfg| cfg["socialV2"] = json!({"media":null}));
    assert!(matches!(visual_policy(&context), Other));
    assert!(granted.is_empty(), "invalid visual caps accepted: {granted:?}");
}

#[test]
fn automatic_visual_input_requires_an_explicit_endpoint_to_take_effect() {
    use crate::settings::VisualPolicy::{Enabled, Other};
    let (root, context) = visual_fixture();
    let key = "harness.apiBaseUrl";
    let baseline = json!(context.dependency_url("model").unwrap());
    let file = |value| write_config(&root, |cfg| cfg["harness"]["apiBaseUrl"] = value);
    for valid in [Value::Null, baseline.clone()] {
        file(valid);
        assert!(matches!(visual_policy(&context), Enabled(_)));
    }
    let mut granted = Vec::new();
    for (name, bad) in [
        ("empty", json!("")), ("type", json!(false)),
        ("suppressed", json!("https://example.test/local-fixture-credential")),
        ("unbound", json!("https://example.test/other")), ("url", json!("bad")),
    ] {
        file(bad);
        if !visual_unavailable(&context) {
            granted.push(name);
        }
    }
    context.migrate_settings_from_config_json().unwrap();
    if !visual_unavailable(&context) {
        granted.push("migration");
    }
    crate::settings::apply(&context, key, &baseline, "owner", "console").unwrap();
    assert!(matches!(visual_policy(&context), Enabled(_)), "valid managed override");
    crate::settings::reset(&context, key, "owner").unwrap();
    file(json!(false));
    assert!(matches!(visual_policy(&context), Enabled(_)), "committed reset overrides file");
    write_config(&root, |cfg| cfg["harness"] = Value::Null);
    if !visual_unavailable(&context) {
        granted.push("null parent with stored routes");
    }
    write_config(&root, |cfg| { cfg.as_object_mut().unwrap().remove("harness"); });
    assert!(matches!(visual_policy(&context), Enabled(_)), "missing parent with stored routes");
    crate::settings::apply(&context, "harness.routes", &json!([{"id":"a","model":"other"}]), "owner", "console").unwrap();
    assert!(matches!(visual_policy(&context), Other));
    assert!(granted.is_empty(), "invalid visual destination accepted: {granted:?}");
}

#[test]
fn automatic_visual_input_retires_grants_after_a_context_window_is_restored() {
    let (_root, context) = visual_fixture();
    let set = |n| {
        crate::settings::apply(&context, "harness.contextTokens", &json!({"a":n}), "owner", "console").unwrap();
    };
    let grant = || {
        let crate::settings::VisualPolicy::Enabled(permission) = visual_policy(&context) else { panic!("grant") };
        permission
    };
    set(32_000);
    let before = grant();
    assert!(before == grant(), "a read alone must keep the grant");
    set(16_000);
    assert!(grant().input_capacity < before.input_capacity);
    set(32_000);
    let restored = grant();
    assert_eq!(restored.input_capacity, before.input_capacity);
    assert!(before != restored, "restoring a window cannot revive the previous grant");
}

#[test]
fn automatic_visual_input_retries_transient_contention_only_before_dispatch() {
    use crate::media::visual::{Batch, Intake};
    use crate::settings::{OVERLAY_SNAPSHOT_SQL_HOOK, VisualPolicy, VisualRead};
    use rusqlite::ffi::{SQLITE_BUSY_RECOVERY, SQLITE_CORRUPT};
    use std::time::{Duration, Instant};

    let (_root, context) = visual_fixture();
    context.migrate_settings_from_config_json().unwrap();
    let cfg = context.load_config().unwrap();
    let end = || Instant::now() + Duration::from_secs(1);
    let VisualPolicy::Enabled(permission) = crate::settings::visual_input(&context, OWNER_CHAT, end()).unwrap()
    else { panic!("expected visual route") };
    let batch = Batch::new(permission.into(), None);
    let probe = |code, read: &dyn Fn() -> bool| {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = calls.clone();
        OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |tx| {
                let busy: i64 = tx.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
                assert_eq!(busy, 0);
                count.set(count.get() + 1);
                if count.get() <= 2 {
                    return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None));
                }
                Ok(())
            }));
        });
        let allowed = read();
        OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        (allowed, calls.get())
    };
    let capture = || matches!(Intake::capture(
        &context, &cfg, OWNER_CHAT, "receipt".into(), &crate::social_state::ModeStamp::default(), true,
    ), Intake::Live { .. });
    assert_eq!(probe(SQLITE_CORRUPT, &capture), (false, 1));
    assert_eq!(probe(SQLITE_BUSY_RECOVERY, &capture), (true, 3), "receipt lost to transient readers");
    let preflight = || batch.current(&context, end(), true, VisualRead::Preflight);
    assert_eq!(probe(SQLITE_BUSY_RECOVERY, &preflight), (true, 3));
    let dispatch = || batch.current(&context, end(), true, VisualRead::Immediate);
    assert_eq!(probe(SQLITE_BUSY_RECOVERY, &dispatch), (false, 2));
    assert!(!preflight(), "dispatch refusal must remain sticky");
}

#[test]
fn automatic_visual_input_distinguishes_missing_wake_switches_from_malformed_ones() {
    use crate::media::visual::wake::{Guard, INLINE, RECENT, UNREAD};
    let (root, context) = visual_fixture();
    let guard = Guard::new(visual_access(&context));
    assert!(guard.allows(INLINE | UNREAD | RECENT));
    for (social, expected) in [
        (json!({"tools":{"getUnread":"false"}}), INLINE | RECENT),
        (json!({"tools":{"getRecent":null}}), INLINE | UNREAD),
        (json!({"tools":[]}), INLINE),
        (json!({"context":{"inlineWakeMessages":1}}), UNREAD | RECENT),
        (json!({"context":null}), UNREAD | RECENT),
        (json!({"tools":{},"context":{}}), INLINE | UNREAD | RECENT),
    ] {
        write_config(&root, |cfg| cfg["socialV2"] = social.clone());
        let access = visual_access(&context);
        assert_eq!(Guard::new(access).mask() & (INLINE | UNREAD | RECENT), expected, "{social}");
        guard.observe(access);
    }
    assert!(!guard.allows(UNREAD), "repair cannot renew a withdrawn read in this Wake");
    write_config(&root, |cfg| cfg["socialV2"] = json!(false));
    assert!(visual_unavailable(&context), "an unreadable socialV2 parent denies the whole grant");
}

#[test]
fn automatic_visual_input_never_inherits_corrupt_wake_permissions_through_the_store() {
    use crate::media::visual::wake::{sender, Guard, RECENT, UNREAD, WAIT};
    let (root, context) = visual_fixture();
    write_config(&root, |cfg| {
        cfg["socialV2"] = json!({"tools":{"getUnread":null,"getImages":true}});
    });
    context.migrate_settings_from_config_json().unwrap();
    let mut granted = Vec::new();
    let allows_unread = || Guard::new(visual_access(&context)).allows(UNREAD);
    if allows_unread() {
        granted.push("migration");
    }
    assert!(crate::settings::tool_enabled(&context.load_config().unwrap(), "getUnread"));
    write_config(&root, |cfg| cfg["socialV2"] = json!({"tools":null}));
    if allows_unread() {
        granted.push("null tools with stored sibling");
    }
    write_config(&root, |cfg| cfg["socialV2"] = json!({}));
    let db = StoreProbe::at(&root.0);
    let initial = Guard::new(visual_access(&context)).mask();
    for (name, bit, invalid) in [
        ("getUnread", UNREAD, "null"),
        ("getRecent", RECENT, "42"),
        ("waitMessages", WAIT, "invalid"),
        ("sendMessage", sender("qq_send_message").unwrap(), "[]"),
        ("sendBurst", sender("qq_send_burst").unwrap(), "null"),
        ("sendGroup", sender("qq_send_group_message").unwrap(), "42"),
        ("sendPrivate", sender("qq_send_private_message").unwrap(), "{}"),
        ("reply", sender("qq_reply").unwrap(), "0"),
    ] {
        let key = format!("socialV2.tools.{name}");
        crate::settings::apply(&context, &key, &json!(true), "owner", "console").unwrap();
        let guard = Guard::new(visual_access(&context));
        assert_eq!(guard.mask(), initial);
        db.set_value(&key, invalid);
        guard.observe(visual_access(&context));
        db.set_value(&key, "true");
        let repaired = visual_access(&context);
        guard.observe(repaired);
        assert_eq!(Guard::new(repaired).mask(), initial);
        if guard.allows(bit) {
            granted.push(name);
        }
        assert!(guard.allows(initial & !bit), "unrelated permissions changed for {name}");
    }
    assert!(granted.is_empty(), "corrupt settings granted visual reads: {granted:?}");
}

#[test]
fn automatic_visual_input_requires_a_readable_primary_context_window() {
    use crate::media::visual::Intake;
    let (root, context) = visual_fixture();
    let capture = || Intake::capture(
        &context, &context.load_config().unwrap(), OWNER_CHAT, "receipt".into(),
        &crate::social_state::ModeStamp::default(), true,
    );
    let status = || conversation_entry(&context, OWNER_CHAT).unwrap()["automaticVisualInputStatus"].clone();
    let mut granted = Vec::new();
    let mut check = |case| {
        if !matches!(capture(), Intake::Restricted) || status() != "unavailable" {
            granted.push(case);
        }
    };
    for tokens in [json!({}), json!({"other":999}), json!({"a":32_000,"other":null})] {
        write_config(&root, |cfg| cfg["harness"]["contextTokens"] = tokens);
        assert!(matches!(capture(), Intake::Live { .. }));
    }
    for tokens in [Value::Null, json!([]), json!({"a":"32000"}), json!({"a":999})] {
        write_config(&root, |cfg| cfg["harness"]["contextTokens"] = tokens);
        check("file");
    }
    context.migrate_settings_from_config_json().unwrap();
    check("migration");
    let key = "harness.contextTokens";
    crate::settings::apply(&context, key, &json!({"a":32_000}), "owner", "console").unwrap();
    let Intake::Live { permission, .. } = capture() else { panic!("valid override") };
    assert!(permission.input_capacity <= 32_000);
    let db = StoreProbe::at(&root.0);
    for bad in ["null", "invalid", r#"{"a":999}"#] {
        db.set_value(key, bad);
        check("store");
    }
    crate::settings::apply(&context, "harness.routes", &json!([{"id":"a","model":"other"}]), "owner", "console").unwrap();
    assert!(matches!(capture(), Intake::Other), "unrelated model keeps its legacy path");
    assert!(granted.is_empty(), "invalid visual window accepted: {granted:?}");
}
