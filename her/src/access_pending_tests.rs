// #192 console tests: an access change records its revocation before its store commit; a revocation cut off by
// a crash (or a failed step) is finished at console start or before the next access change, by its recorded policies.
use super::*;

const GROUP: &str = "group:420042";
const OLD_TOKEN: &str = "old-pending-token-abcdefghij";

/// A selected reserved2 fixture runtime: `allow.groups` and `rollout.rustGroups` list `GROUP`, which has an agent
/// token and a live session.
fn admitted(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, _) = fixture_runtime(label, "fixture-t192-pending-token-abcdefghij");
    let path = root.0.join("config/config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["allow"] = json!({"groups": [420042], "private": []});
    config["rollout"] = json!({"enabled": true, "rustGroups": [GROUP]});
    std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({"conversations": {GROUP: {"agentToken": OLD_TOKEN, "bootstrapSent": true}}}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "old-session", OLD_TOKEN);
    (root, context)
}

/// The raw `config.json` as written.
fn file(root: &FixtureRoot) -> Value {
    serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap()).unwrap()
}

/// The recorded pending revocations (none without the record file).
fn pending(root: &FixtureRoot) -> Vec<Value> {
    match std::fs::read(root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS)) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap()["pending"].as_array().cloned().unwrap(),
        Err(_) => Vec::new(),
    }
}

/// The `config.json` paths whose access changes stop (panic) between their configuration write and their revocation.
static CRASHING: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Run `change` with `context`'s access changes stopping between their configuration write and their revocation, as
/// a crash there would. True when the change stopped there.
fn crash_after_write<T>(context: &RuntimeContext, change: impl FnOnce() -> T) -> bool {
    let config = context.config_file().to_path_buf();
    *crate::social_state::AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(std::sync::Arc::new(|path: &std::path::Path| {
            if CRASHING.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|crashing| crashing == path) {
                panic!("t192: simulated crash between the configuration write and the revocation");
            }
        }));
    CRASHING.lock().unwrap_or_else(|p| p.into_inner()).push(config.clone());
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(change)).is_err();
    CRASHING.lock().unwrap_or_else(|p| p.into_inner()).retain(|crashing| crashing != &config);
    stopped
}

fn withdraw_service(context: &RuntimeContext) -> (u16, Value) {
    admin_request(context, "POST", "/api/settings/reset", Some(&json!({
        "setting": "rollout.rustGroups", "confirm": true
    })))
}

#[test]
fn service_loss_interrupted_before_publication_preserves_access_with_a_fresh_epoch() {
    let (root, context) = admitted("service withdrawal before commit");
    let cfg = context.load_config().unwrap();
    crate::settings::PANIC_BEFORE_COMMIT.with(|flag| flag.set(true));
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| withdraw_service(&context)));
    crate::settings::PANIC_BEFORE_COMMIT.with(|flag| flag.set(false));
    assert!(stopped.is_err());
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(reopened.load_config().unwrap()["rollout"], cfg["rollout"]);
    assert_eq!(pending(&root).len(), 1);
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    let reply = conversation_scope_change(&reopened, GROUP, "admit").unwrap();
    assert_eq!(reply["changed"], json!([]));
    assert_eq!(reopened.load_config().unwrap()["rollout"]["rustGroups"], json!([GROUP]));
    assert!(pending(&root).is_empty());
    assert_ne!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
    assert!(!crate::social_state::live_sessions(&reopened).unwrap().contains_key(GROUP));
}

#[test]
fn service_loss_interrupted_repair_blocks_readmission_then_preserves_the_new_session() {
    use crate::turn_ledger::{self, Recorder, State};
    let (root, context) = admitted("service withdrawal busy ledger");
    let old = crate::social_state::capture_admission(&context, GROUP).unwrap();
    let epoch = crate::social_state::generation(OLD_TOKEN);
    let paused = Recorder::begin_reserved2(&context, GROUP, "harness", "atMention", &epoch, &[]).unwrap();
    paused.unknown("send-unresolved", "fixture").unwrap();
    assert_eq!(turn_ledger::read_turn(&context, &paused.id).unwrap().unwrap().state, State::Paused);
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let saved = reopened.load_config().unwrap();
    assert_eq!(saved["rollout"]["rustGroups"], json!([]));
    assert!(crate::social_state::inbound_admitted(&saved, GROUP));
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    let records = pending(&root);
    assert_eq!(records.len(), 1);
    for field in ["allow", "deny"] {
        assert_eq!(records[0]["before"][field], records[0]["after"][field]);
    }
    assert_eq!(records[0]["before"]["rollout"]["rustGroups"], json!([GROUP]));
    assert_eq!(records[0]["after"]["rollout"]["rustGroups"], json!([]));

    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let blocked = conversation_scope_change(&reopened, GROUP, "admit");
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);
    assert_eq!(blocked.unwrap_err().0, 503);
    assert_eq!(reopened.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
    assert_eq!(pending(&root)[0]["targets"], json!([GROUP]));
    let reply = conversation_scope_change(&reopened, GROUP, "admit").unwrap();
    assert_eq!(reply["changed"], json!(["rollout.rustGroups"]));
    assert!(pending(&root).is_empty());

    let current = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(turn_ledger::read_turn(&current, &paused.id).unwrap().unwrap().state, State::Cancelled);
    let state = current.read_social_state().unwrap();
    assert_eq!(state["conversations"][GROUP]["bootstrapSent"], false);
    let token = conversation_token(&current, GROUP).unwrap().unwrap();
    assert_ne!(token, OLD_TOKEN);
    let fresh = crate::social_state::capture_admission(&current, GROUP).unwrap();
    assert!(fresh.reset_count > old.reset_count);
    let begin = |epoch: &str, count: u64| Recorder::begin_reserved2_with_admission(
        &current, GROUP, "harness", "atMention", epoch, &[], Some(count as usize)
    );
    assert_eq!(begin(&epoch, old.reset_count).err().as_deref(), Some(turn_ledger::ADMISSION_RESET_STALE_ERR));
    crate::harness::store::seed_session(&current, GROUP, "replacement", &token);
    let new_turn = begin(&crate::social_state::generation(&token), fresh.reset_count).unwrap();
    let final_read = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(crate::social_state::finish_pending_revocations(&final_read).unwrap(), (vec![], vec![]));
    assert_eq!(crate::social_state::live_sessions(&final_read).unwrap()[GROUP], "replacement");
    assert_eq!(turn_ledger::read_turn(&final_read, &new_turn.id).unwrap().unwrap().state, State::Begun);
}

#[test]
fn service_loss_blocks_a_stale_send_as_soon_as_the_policy_is_published() {
    let (root, context) = admitted("service withdrawal before rotation");
    let original = context.load_config().unwrap();
    let epoch = crate::social_state::generation(OLD_TOKEN);
    assert_eq!(send_guard(&context, &original, GROUP, &epoch), Ok(()));
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(reopened.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(send_guard(&reopened, &original, GROUP, &epoch).is_err(),
        "an unrotated token must not authorize submission after service withdrawal");
}

#[test]
fn service_loss_blocks_agent_reads_and_wake_snapshots_before_rotation() {
    let (root, context) = admitted("service withdrawal readonly");
    let status = |context: &RuntimeContext| {
        let body = json!({"key":GROUP, "token":OLD_TOKEN});
        let snapshot = json!({"key":GROUP, "token":OLD_TOKEN, "readOnly":true});
        (
            admin_request(context, "POST", "/api/authorize/read", Some(&body)).0,
            admin_request(context, "POST", "/api/socialV2/wake-snapshot", Some(&snapshot)).0,
        )
    };
    assert_eq!(status(&context), (200, 200));
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(reopened.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(status(&reopened), (403, 403));
}

#[test]
fn service_loss_projection_denies_agent_side_effects_after_a_stale_route_read() {
    let (_root, context, before) = service_projection_fixture();
    let key = "private:7001";
    let alias = "private:07001";
    let headers = HashMap::from([("x-agent-token".to_string(), OLD_TOKEN.to_string())]);
    let path = format!("/api/socialV2/unread?key={alias}");
    let (status, read) = agent_request(&context, "GET", &path, None, OLD_TOKEN);
    assert_eq!(status, 200);
    assert_eq!(read["readThroughSeq"], 1);
    assert!(collect_sticker_guard(&context, &before, key, Some(OLD_TOKEN)).is_ok());
    let state = context.read_social_state().unwrap();
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let current = context.load_config().unwrap();
    assert!(crate::social_state::inbound_admitted(&current, key));
    assert_eq!(current["rollout"]["rustGroups"], json!([]));
    assert_eq!(conversation_token(&context, key).unwrap().as_deref(), Some(OLD_TOKEN));

    // These handlers passed the original route check before the service change.
    let mark = agent::mark_read(&context, &before, &headers, &json!({"key":alias,"throughSeq":1}).to_string()).0;
    let wake = agent::wake_config(&context, &before, &headers,
        &json!({"key":alias,"config":{"mode":"diving","infinite":true}}).to_string()).0;
    let wait = handle_wait_post(&context, &before, &headers, &json!({"key":alias,"timeoutMs":1}).to_string())
        .map_or_else(|(status, _)| status, |_| 200);
    let collect = collect_sticker_guard(&context, &before, key, Some(OLD_TOKEN))
        .map_or_else(|(status, _)| status, |_| 200);
    assert_eq!((mark, wake, wait, collect), (403, 403, 403, 409));
    assert_eq!(context.read_social_state().unwrap(), state);
    assert_eq!(agent_request(&context, "GET", &path, None, OLD_TOKEN).0, 403);
    assert_eq!(admin_request(&context, "GET", &path, None).0, 200);
    assert!(collect_sticker_guard(&context, &before, key, None).is_ok());
    let operator = json!({"key":key,"clearAll":true});
    assert_eq!(admin_request(&context, "POST", "/api/socialV2/mark-read", Some(&operator)).0, 200);
    assert_eq!(context.read_social_state().unwrap()["conversations"][key]["unread"], json!([]));
}

fn service_projection_fixture() -> (FixtureRoot, RuntimeContext, Value) {
    let (root, _) = fixture_runtime("service projection", "fixture-service-projection");
    let mut cfg = file(&root);
    let key = "private:7001";
    cfg["rollout"] = json!({"rustGroups":[key]});
    cfg["socialV2"] = json!({
        "enabled":true, "wake":{"preSleepWaitEnabled":false},
        "wait":{"minMs":1,"maxMs":1}
    });
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"mimic"}"#).unwrap();
    let row = json!({"seq":1, "text":"fixture", "isSelf":false});
    let state = json!({"conversations":{(key):{
        "agentToken":OLD_TOKEN, "unread":[row], "recentMessages":[row],
        "lastUnreadSeq":1, "lastReadThroughSeq":0,
        "wakeConfig":{"mode":"diving","infinite":true,"triggers":{"atMention":true}}
    }}});
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let before = context.load_config().unwrap();
    (root, context, before)
}

#[test]
fn service_loss_feedback_refuses_the_agent_but_keeps_the_operator() {
    let (root, context, _) = service_projection_fixture();
    let path = "/api/socialV2/feedback";
    let body = json!({"key":"private:07001", "message":"fixture"});
    assert_eq!(agent_request(&context, "POST", path, Some(&body), OLD_TOKEN).0, 200);
    let file = root.0.join("data").join(crate::feedback::FILE);
    let baseline = std::fs::read(&file).unwrap();
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(conversation_token(&reopened, "private:7001").unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(agent_request(&reopened, "POST", path, Some(&body), OLD_TOKEN).0, 403);
    assert!(std::fs::read(&file).unwrap() == baseline);
    assert_eq!(admin_request(&reopened, "POST", path, Some(&body)).0, 200);
    assert!(std::fs::read(&file).unwrap() != baseline);
}

#[test]
fn service_loss_canonical_alias_follows_the_stored_key_on_both_sides_of_withdrawal() {
    let (_root, context, _) = service_projection_fixture();
    let statuses = || ["private:7001", "private:07001"].map(|key| {
        let request = json!({"key":key, "token":OLD_TOKEN});
        let grant = admin_request(&context, "POST", "/api/authorize/read", Some(&request)).0;
        let route = format!("/api/socialV2/state?key={key}");
        let view = agent_request(&context, "GET", &route, None, OLD_TOKEN).0;
        (grant, view)
    });
    let before = statuses();
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let after = statuses();
    assert_eq!(before, [(200, 200); 2]);
    assert_eq!(after, [(403, 403); 2]);
}

#[test]
fn service_loss_chatonly_alias_uses_explicit_permission_and_echoes_the_request_key() {
    let (root, context, _) = service_projection_fixture();
    let mode = root.0.join("data/mode.json");
    std::fs::write(&mode, br#"{"mode":"chatonly"}"#).unwrap();
    for key in ["private:7001", "private:07001"] {
        let request = json!({"key":key, "token":OLD_TOKEN});
        let (status, body) = admin_request(&context, "POST", "/api/authorize/read", Some(&request));
        assert_eq!(status, 200, "an allowed alias and its canonical key share one permission");
        assert_eq!(body["key"], key);
    }
    std::fs::write(mode, br#"{"mode":"closed-agent"}"#).unwrap();
    for (key, status) in [("private:7001", 200), ("private:07001", 403)] {
        let request = json!({"key":key, "token":OLD_TOKEN});
        assert_eq!(admin_request(&context, "POST", "/api/authorize/read", Some(&request)).0, status);
    }
}

#[test]
fn service_loss_chatonly_alias_cannot_escape_deny_under_implicit_access() {
    let (root, _, _) = service_projection_fixture();
    let mut cfg = file(&root);
    cfg.as_object_mut().unwrap().remove("rollout");
    cfg["allow"]["private"] = json!([]);
    cfg["allowAllWhenEmpty"] = json!(true);
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"chatonly"}"#).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let read = |ctx: &RuntimeContext| ["private:7001", "private:07001"].map(|key| {
        let request = json!({"key":key, "token":OLD_TOKEN});
        admin_request(ctx, "POST", "/api/authorize/read", Some(&request)).0
    });
    assert_eq!(read(&context), [200, 200]);
    crate::settings::apply(&context, "deny.private", &json!([7001]), "administrator", "console").unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let current = reopened.load_config().unwrap();
    assert_eq!(current["allowAllWhenEmpty"], true);
    assert_eq!(current["allow"]["private"], json!([]));
    assert!(crate::settings::conversation_admitted(&current, "private:7001"));
    assert!(crate::social_state::token_ok(&reopened, "private:07001", OLD_TOKEN).unwrap());
    assert_eq!(read(&reopened), [403, 403]);
}

#[test]
fn service_loss_feedback_rechecks_a_stale_route_before_writing_or_notifying() {
    let _limits = crate::admin_alert::LimiterResetGuard::new();
    let (root, mut context, _) = service_projection_fixture();
    let mut cfg = file(&root);
    cfg["socialV2"]["feedback"] = json!({"notifyOwnerOnError":true});
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    context.shadow = Some(std::sync::Arc::new(crate::eval::shadow::ShadowCapture::new_for_test(
        0, false, None, None, Default::default(),
    )));
    let before = context.load_config().unwrap();
    let headers = HashMap::from([("x-agent-token".to_string(), OLD_TOKEN.to_string())]);
    let body = json!({"key":"private:07001","level":"error","message":"fixture"}).to_string();
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    assert_eq!(context.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
    assert!(crate::social_state::token_ok(&context, "private:7001", OLD_TOKEN).unwrap());
    let status = feedback_routes::post(&context, &before, &headers, &body).0;
    let saved = crate::feedback::read(&context).unwrap().len();
    // Shadow admission consumes the same deduplication slot without contacting a gateway.
    let slot_unused = crate::admin_alert::notify_owner(&context, &before, "probe", "agent-feedback");
    assert_eq!((status, saved, slot_unused), (403, 0, true));
}

#[test]
fn service_loss_update_refusal_respects_the_current_service_list() {
    check_command_refusal("/update", crate::chat::handle_update_command);
}

#[test]
fn service_loss_persona_refusal_respects_the_current_service_list() {
    check_command_refusal("/persona", crate::persona_command::handle);
}

type CommandHandler = fn(&RuntimeContext, &str, &str, &str) -> Result<(), String>;

fn command_attempted(
    context: &RuntimeContext, key: &str, sender: &str, command: &str, handler: CommandHandler,
) -> bool {
    // Stop at the last durable step before transport, including on the positive controls.
    let boundary = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = boundary.clone();
    crate::runtime::APPEND_TEST_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |stage, bytes| {
            if stage == "locked" && serde_json::from_slice::<Value>(bytes).unwrap()["k"] == "attempt" {
                seen.set(true);
                return Err("fixture stopped before transport".into());
            }
            Ok(())
        }));
    });
    let result = handler(context, key, sender, command);
    crate::runtime::APPEND_TEST_HOOK.with(|hook| hook.borrow_mut().take());
    assert!(result.is_err());
    boundary.get()
}

fn check_command_refusal(
    command: &str,
    handler: CommandHandler,
) {
    let (root, _, _) = service_projection_fixture();
    let mut cfg = file(&root);
    cfg["allow"]["groups"] = json!([7131]);
    cfg["rollout"]["rustGroups"] = json!(["private:7001", "group:7131"]);
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let attempted = |key, sender| command_attempted(&context, key, sender, command, handler);
    assert!(attempted("group:7131", "7002"));
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    let after = context.load_config().unwrap();
    assert_eq!(after["rollout"]["rustGroups"], json!([]));
    assert!(crate::chat::allowed_key(&after, "group:7131"));
    assert!(attempted("private:7001", "7001"), "independent owner authorization was lost");
    assert!(!attempted("group:7131", "7002"), "a withdrawn group reached the send attempt");
}

#[test]
fn service_loss_replay_command_refusals_do_not_inherit_implicit_mimic_permission() {
    let (root, _, _) = service_projection_fixture();
    let mut cfg = file(&root);
    cfg.as_object_mut().unwrap().remove("rollout");
    cfg["allow"]["groups"] = json!([7132]);
    cfg["allowAllWhenEmpty"] = json!(true);
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    crate::settings::apply(&context, "allow.groups", &json!([]), "administrator", "console").unwrap();
    let replies = || {
        let key = "group:7132";
        (
            command_attempted(&context, key, "7002", "/update", crate::chat::handle_update_command),
            command_attempted(&context, key, "7002", "/persona", crate::persona_command::handle),
        )
    };
    let mimic = replies();
    std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"chatonly"}"#).unwrap();
    assert_eq!(replies(), (true, true), "ordinary chat retains its empty-list permission");
    assert_eq!(mimic, (false, false), "unlisted Mimic refusal reached submission");
}

#[test]
fn service_loss_replay_command_aliases_share_the_numeric_permission_and_deny() {
    let (root, _, _) = service_projection_fixture();
    let mut cfg = file(&root);
    cfg.as_object_mut().unwrap().remove("rollout");
    cfg["allow"]["groups"] = json!([7133]);
    cfg["allowAllWhenEmpty"] = json!(true);
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let replies = || ["group:7133", "group:07133"].map(|key| (
        command_attempted(&context, key, "7002", "/update", crate::chat::handle_update_command),
        command_attempted(&context, key, "7002", "/persona", crate::persona_command::handle),
    ));
    let allowed = replies();
    crate::settings::apply(&context, "deny.groups", &json!([7133]), "administrator", "console").unwrap();
    crate::settings::apply(&context, "allow.groups", &json!([]), "administrator", "console").unwrap();
    let denied = replies();
    assert_eq!((allowed, denied), ([(true, true); 2], [(false, false); 2]));
}

#[test]
fn service_loss_replay_command_refusals_only_reach_the_active_admin_in_closed_mode() {
    let (root, _, _) = service_projection_fixture();
    std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(root.0.join("data/closed-agent-owner.json"), br#"{"ownerQQ":7002}"#).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    let replies = |key, user| (
        command_attempted(&context, key, user, "/update", crate::chat::handle_update_command),
        command_attempted(&context, key, user, "/persona", crate::persona_command::handle),
    );
    assert_eq!(replies("private:7002", "7002"), (true, true), "active Admin keeps its own grant");
    assert_eq!(replies("private:7001", "7001"), (false, false), "service and configured owner cannot bypass Admin mode");
}

#[test]
fn service_loss_wake_snapshot_rechecks_withdrawal_before_read_or_grant() {
    check_stale_snapshot(|_, context| {
        assert!(crash_after_write(context, || withdraw_service(context)));
        assert_eq!(context.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
    });
}

#[test]
fn service_loss_wake_snapshot_rechecks_social_disable_before_read_or_grant() {
    check_stale_snapshot(|root, context| {
        let mut cfg = file(root);
        cfg["socialV2"]["enabled"] = json!(false);
        context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
        assert!(!crate::config::social_v2_enabled(&context.load_config().unwrap()));
    });
}

#[test]
fn service_loss_wake_snapshot_rechecks_deny_before_read_or_grant() {
    check_stale_snapshot(|_, context| {
        crate::settings::apply(context, "deny.private", &json!([7001]), "administrator", "console").unwrap();
        assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), "private:7001"));
    });
}

fn snapshot_turn(context: &RuntimeContext, key: &str) -> String {
    let epoch = crate::social_state::generation(OLD_TOKEN);
    let turn = crate::turn_ledger::Recorder::begin_reserved2(
        context, key, "harness", "private", &epoch, &[],
    ).unwrap();
    let at = crate::turn_ledger::now_ms();
    turn.set_budget(at, at + 120_000, 120_000, at + 180_000).unwrap();
    turn.id
}

fn check_stale_snapshot(withdraw: impl FnOnce(&FixtureRoot, &RuntimeContext)) {
    let (root, context, before) = service_projection_fixture();
    let key = "private:7001";
    let turn = snapshot_turn(&context, key);
    let request = |read_only| agent::wake_snapshot(&context, &before, &json!({
        "key":key, "token":OLD_TOKEN, "turnId":turn, "readOnly":read_only
    }).to_string());
    assert_eq!(request(false).unwrap()["readThroughSeq"], 1);
    let offered = json!({"seq":1, "isOwner":true});
    let original = context.read_social_state().unwrap();
    agent::note_urgent_delivery(&context, key, &original["conversations"][key], &[offered]);
    assert_eq!(request(true).unwrap()["urgentDeliveredSeqs"], json!([1]));
    mutate_social_state_for(&context, |state| {
        let conv = &mut state["conversations"][key];
        conv["unread"].as_array_mut().unwrap().push(json!({"seq":2,"text":"second"}));
        conv["lastUnreadSeq"] = json!(2);
        Ok(())
    }).unwrap();
    withdraw(&root, &context);
    assert!(crate::social_state::token_ok(&context, key, OLD_TOKEN).unwrap());
    let state = context.read_social_state().unwrap();
    let receipts = || agent::receipts_for(&context, key, &state["conversations"][key]);
    assert_eq!(receipts(), [1]);
    let status = |read_only| request(read_only).map_or_else(|(status, _)| status, |_| 200);
    let evidence = status(true);
    let publication = status(false);
    let retained = receipts();
    agent::clear_snapshot_grant(&context, key);
    assert_eq!((evidence, publication, retained), (403, 403, vec![1]),
        "a stale route snapshot must neither disclose evidence nor replace an earlier read grant");
    assert_eq!(context.read_social_state().unwrap(), state);
}

#[test]
fn service_loss_wake_snapshot_uses_current_message_limits_and_zero_wait_reads() {
    use crate::harness::store::INSPECT_BUSY_TIMEOUT_OBSERVER;
    let (root, context, before) = service_projection_fixture();
    let key = "private:7001";
    let turn = snapshot_turn(&context, key);
    mutate_social_state_for(&context, |state| {
        let conv = &mut state["conversations"][key];
        conv["unread"].as_array_mut().unwrap().push(json!({"seq":2,"text":"second"}));
        conv["lastUnreadSeq"] = json!(2);
        Ok(())
    }).unwrap();
    let mut current = file(&root);
    current["socialV2"]["context"]["wakeMessageLimit"] = json!(1);
    context.write_atomic(RuntimeArea::Config, "config.json", current.to_string().as_bytes()).unwrap();
    crate::settings::apply(&context, "deny.groups", &json!([51]), "administrator", "console").unwrap();
    let ledger = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = ledger.clone();
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |ms| seen.borrow_mut().push(ms)));
    });
    let body = json!({"key":key, "token":OLD_TOKEN, "turnId":turn});
    let (packet, settings) = wake_policy_reads(|| agent::wake_snapshot(&context, &before, &body.to_string()));
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|hook| *hook.borrow_mut() = None);
    let packet = packet.unwrap();
    let state = context.read_social_state().unwrap();
    let receipts = agent::receipts_for(&context, key, &state["conversations"][key]);
    agent::clear_snapshot_grant(&context, key);
    assert_eq!((packet["includedUnreadCount"].as_u64(), receipts), (Some(1), vec![1]));
    assert_eq!(settings, [0]);
    assert!(!ledger.borrow().is_empty() && ledger.borrow().iter().all(|ms| *ms == 0));
}

fn wake_policy_reads<T>(call: impl FnOnce() -> T) -> (T, Vec<i64>) {
    let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = waits.clone();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |conn| {
            let timeout: i64 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
            seen.borrow_mut().push(timeout);
            Ok(())
        }));
    });
    let result = call();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| *hook.borrow_mut() = None);
    let observations = waits.take();
    (result, observations)
}

#[test]
fn service_loss_marker_collision_rechecks_an_admitted_first_wake_once() {
    let (_root, context, cfg) = service_projection_fixture();
    let key = "private:7001";
    let adm = crate::social_state::capture_admission(&context, key).unwrap();
    let claim = || crate::social_state::claim_inbound_wake(
        &context, &cfg, key, Some(&adm.mode), Some(&adm), Some(OLD_TOKEN),
    );
    let (result, waits) = finish_other_reader(&context, |_| {}, claim);
    assert_eq!(result.unwrap(), Some(true));
    assert_eq!(waits, [0, 0]);
    assert_eq!(claim().unwrap(), Some(false), "bootstrap must only be spent once");
}

#[test]
fn service_loss_marker_collision_keeps_an_immediate_snapshot_single_attempt() {
    let (_root, context, cfg) = service_projection_fixture();
    let body = json!({"key":"private:7001", "token":OLD_TOKEN, "readOnly":true}).to_string();
    let read = || agent::wake_snapshot(&context, &cfg, &body);
    let (result, waits) = finish_other_reader(&context, |_| {}, read);
    assert_eq!(result.unwrap_err().0, 503);
    assert_eq!(waits, [0]);
    assert!(read().is_ok(), "a separate request may try again");
}

#[test]
fn service_loss_marker_collision_never_carries_the_old_grant_across_a_withdrawal() {
    let (_root, context, cfg) = service_projection_fixture();
    let key = "private:7001";
    let adm = crate::social_state::capture_admission(&context, key).unwrap();
    let before = context.read_social_state().unwrap();
    let (result, waits) = finish_other_reader(&context, |ctx| {
        crate::settings::reset(ctx, "rollout.rustGroups", "administrator").unwrap();
    }, || crate::social_state::claim_inbound_wake(
        &context, &cfg, key, Some(&adm.mode), Some(&adm), Some(OLD_TOKEN),
    ));
    let current = context.load_config().unwrap();
    assert_eq!(current["rollout"]["rustGroups"], json!([]));
    assert!(!crate::social_state::mimic_admitted(&current, key));
    assert_eq!(result.unwrap(), None);
    assert_eq!(waits, [0, 0]);
    assert_eq!(context.read_social_state().unwrap(), before);
}

fn finish_other_reader<T>(
    context: &RuntimeContext,
    after: impl FnOnce(&RuntimeContext) + 'static,
    call: impl FnOnce() -> T,
) -> (T, Vec<i64>) {
    use crate::conversation_state::{PolicyRead, SOCIAL_STATE_GATE_WAIT};
    // Give the two readers a real settings snapshot and a shared preflight marker.
    crate::settings::apply(context, "deny.groups", &json!([99]), "administrator", "console").unwrap();
    let deadline = std::time::Instant::now() + SOCIAL_STATE_GATE_WAIT;
    let (reader, _) = PolicyRead::begin(context, deadline, || {
        context.load_config_document_now(deadline, None).map_err(|_| (503, "fixture".into()))
    }).unwrap();
    let mut other = Some((reader, after));
    let probe = context.without_read_retries();
    let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = waits.clone();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |conn| {
            let timeout = conn.pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))?;
            seen.borrow_mut().push(timeout);
            if let Some((reader, after)) = other.take() {
                // The first reader finishes without modifying policy. No gate
                // remains held when a concurrent change or the second read runs.
                drop(reader.try_finish(&probe).unwrap().expect("shared policy marker"));
                after(&probe);
            }
            Ok(())
        }));
    });
    let result = call();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| *hook.borrow_mut() = None);
    (result, waits.take())
}

#[test]
fn service_loss_marker_errors_and_revoked_credentials_are_not_retried() {
    let (_root, mut context, _) = service_projection_fixture();
    crate::settings::apply(&context, "deny.groups", &json!([99]), "administrator", "console").unwrap();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = reads.clone();
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |_| {
            count.set(count.get() + 1);
            if count.get() == 1 { Err(rusqlite::Error::InvalidQuery) } else { Ok(()) }
        }));
    });
    let error = crate::social_state::acquire_wake_policy(&context, false);
    crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| *hook.borrow_mut() = None);
    assert_eq!((error.unwrap_err().http_status(), reads.get()), (503, 1));
    context.console_authority = Some(crate::console_auth::ConsoleAuthority::Machine { token_digest: [0; 32] });
    let (error, waits) = wake_policy_reads(|| crate::social_state::acquire_wake_policy(&context, false));
    assert_eq!(error.unwrap_err().http_status(), 401);
    assert_eq!(waits, [0]);
}

#[test]
fn service_loss_wake_first_claim_cannot_spend_bootstrap_after_withdrawal() {
    let (_root, context, before) = service_projection_fixture();
    let key = "private:7001";
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    assert!(crate::social_state::token_ok(&context, key, OLD_TOKEN).unwrap());
    let state = context.read_social_state().unwrap();
    let (claimed, waits) = wake_policy_reads(|| crate::social_state::claim_first_wake(&context, &before, key));
    assert!(!claimed.unwrap(), "withdrawn service still claimed bootstrap");
    assert_eq!(waits, [0]);
    assert_eq!(context.read_social_state().unwrap(), state);
}

#[test]
fn service_loss_wake_first_claim_cannot_spend_bootstrap_after_social_disable() {
    let (root, context, before) = service_projection_fixture();
    let key = "private:7001";
    let mut cfg = file(&root);
    cfg["socialV2"]["enabled"] = json!(false);
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
    let state = context.read_social_state().unwrap();
    assert!(!crate::social_state::claim_first_wake(&context, &before, key).unwrap());
    assert_eq!(context.read_social_state().unwrap(), state);
    cfg["socialV2"]["enabled"] = json!(true);
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
    assert!(crate::social_state::claim_first_wake(&context, &before, key).unwrap());
    assert!(!crate::social_state::claim_first_wake(&context, &before, key).unwrap());
}

#[test]
fn service_loss_wake_repair_refuses_withdrawn_service_and_uses_current_sleep_when_disabled() {
    let (root, context, before) = service_projection_fixture();
    let key = "private:7001";
    mutate_social_state_for(&context, |state| {
        let conv = &mut state["conversations"][key];
        conv["wakeConfig"] = json!({
            "mode":"diving","infinite":false,"sleepUntil":null,
            "lastWakeAt":10,"confirmedAt":2,"triggers":{"atMention":true}
        });
        Ok(())
    }).unwrap();
    let repair = || crate::social_state::rearm_interrupted_reserved2_wake_for_token(
        &context, &before, key, None, Some(2), Some(10), Some(OLD_TOKEN),
    );
    crate::settings::reset(&context, "rollout.rustGroups", "administrator").unwrap();
    repair().unwrap();
    let state = context.read_social_state().unwrap();
    assert!(state["conversations"][key]["wakeConfig"]["sleepUntil"].is_null());
    crate::settings::apply(&context, "rollout.rustGroups", &json!([key]), "administrator", "console").unwrap();
    let mut cfg = file(&root);
    cfg["socialV2"]["enabled"] = json!(false);
    cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs":42_000,"recommendedSleepMaxMs":42_000});
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
    let (result, waits) = wake_policy_reads(repair);
    result.unwrap();
    let state = context.read_social_state().unwrap();
    let wake = &state["conversations"][key]["wakeConfig"];
    assert!(wake["sleepUntil"].is_string(), "a consumed timer must still be repaired while disabled");
    assert_eq!(wake["sleepRangeMs"], json!([42_000,42_000]));
    assert_eq!(waits, [0]);
    assert!(state["conversations"][key]["adminWakes"].is_null());
    assert_ne!(state["conversations"][key]["bootstrapSent"], true);
}

#[test]
fn service_loss_wake_admitted_claim_and_offer_use_single_attempt_ledger_reads() {
    use crate::harness::store::{INSPECT_BUSY_TIMEOUT_OBSERVER, INSPECT_PATH_WAIT_OBSERVER};
    let (_root, context, cfg) = service_projection_fixture();
    let key = "private:7001";
    let turn = snapshot_turn(&context, key);
    let adm = crate::social_state::capture_admission(&context, key).unwrap();
    let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = waits.clone();
    let path = std::rc::Rc::new(std::cell::Cell::new(u128::MAX));
    let budget = path.clone();
    INSPECT_PATH_WAIT_OBSERVER.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |wait| budget.set(wait.as_millis())));
    });
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |busy| {
            seen.borrow_mut().push((busy, path.replace(u128::MAX)));
        }));
    });
    let claimed = crate::social_state::claim_inbound_wake(
        &context, &cfg, key, Some(&adm.mode), Some(&adm), Some(OLD_TOKEN),
    );
    let body = json!({"key":key, "token":OLD_TOKEN, "turnId":turn}).to_string();
    let offer = agent::wake_snapshot(&context, &cfg, &body);
    let short = crate::turn_ledger::try_reset_count(&context, key);
    let ordinary = crate::turn_ledger::reset_count(&context, key);
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|hook| *hook.borrow_mut() = None);
    INSPECT_PATH_WAIT_OBSERVER.with(|hook| *hook.borrow_mut() = None);
    agent::clear_snapshot_grant(&context, key);
    assert_eq!(claimed.unwrap(), Some(true));
    assert_eq!(offer.unwrap()["readThroughSeq"], 1);
    assert_eq!((short.unwrap(), ordinary.unwrap()), (0, 0));
    // Pairs of SQLite busy timeout and requested Windows path budget in milliseconds.
    assert_eq!(*waits.borrow(), [(0, 0), (0, 0), (250, 250), (5000, 5000)]);
}

#[cfg(windows)]
#[test]
fn service_loss_wake_sidecar_conflict_defers_the_claim_and_offer_without_retry() {
    use crate::runtime::BEFORE_CANONICALIZE;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

    let (_root, context, cfg) = service_projection_fixture();
    let key = "private:7001";
    let turn = snapshot_turn(&context, key);
    let adm = crate::social_state::capture_admission(&context, key).unwrap();
    let writer = crate::harness::store::open_write_connection(&context).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let fail_first_probe = || {
        let wal = context.data_dir().join("conversations.db-wal");
        assert!(wal.is_file());
        let probes = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = probes.clone();
        BEFORE_CANONICALIZE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |path| {
                if path == wal {
                    seen.set(seen.get() + 1);
                    if seen.get() == 1 {
                        return Err(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
                    }
                }
                Ok(())
            }));
        });
        probes
    };
    let claim = || crate::social_state::claim_inbound_wake(
        &context, &cfg, key, Some(&adm.mode), Some(&adm), Some(OLD_TOKEN),
    );
    let state = context.read_social_state().unwrap();
    let on_claim = fail_first_probe();
    let blocked = claim();
    BEFORE_CANONICALIZE.with(|hook| *hook.borrow_mut() = None);
    assert_eq!((blocked.is_err(), on_claim.get()), (true, 1));
    assert_eq!(context.read_social_state().unwrap(), state);
    assert_eq!(claim().unwrap(), Some(true));
    let body = json!({"key":key, "token":OLD_TOKEN, "turnId":turn}).to_string();
    let on_offer = fail_first_probe();
    let blocked = agent::wake_snapshot(&context, &cfg, &body);
    BEFORE_CANONICALIZE.with(|hook| *hook.borrow_mut() = None);
    assert_eq!((blocked.unwrap_err().0, on_offer.get()), (503, 1));
    let offered = agent::wake_snapshot(&context, &cfg, &body).unwrap();
    assert_eq!(offered["readThroughSeq"], 1);
    agent::clear_snapshot_grant(&context, key);
}

#[test]
fn service_loss_generation_skipped_repair_does_not_rewrite_the_social_document() {
    let (root, context, cfg) = service_projection_fixture();
    let path = root.0.join("data/social-v2.json");
    let before = std::fs::read(&path).unwrap();
    // Existing infinite plans are untouched, including the exact bytes on disk.
    crate::social_state::rearm_interrupted_reserved2_wake_for_token(
        &context, &cfg, "private:7001", None, None, None, Some(OLD_TOKEN),
    ).unwrap();
    assert!(std::fs::read(path).unwrap() == before);
}

#[test]
fn service_loss_generation_claim_defers_on_busy_authority_without_waiting_or_spending_bootstrap() {
    let (_root, context, cfg) = service_projection_fixture();
    let key = "private:7001";
    let before = context.read_social_state().unwrap();
    let lock = context.open_locked_file(RuntimeArea::Data, "locks/authority.lock").unwrap();
    // The first failed probe releases the lock. Any retry would wrongly succeed.
    crate::runtime::ON_AUTHORITY_CONTENTION.set(Some(Box::new(move || drop(lock))));
    let result = crate::social_state::claim_first_wake(&context, &cfg, key);
    crate::runtime::ON_AUTHORITY_CONTENTION.take();
    assert!(result.is_err(), "a second authority attempt spent bootstrap");
    assert_eq!(context.read_social_state().unwrap(), before);
    assert!(crate::social_state::claim_first_wake(&context, &cfg, key).unwrap());
}

#[test]
fn service_loss_wake_manual_request_cannot_be_taken_or_replayed_after_withdrawal() {
    let (_root, context, before) = service_projection_fixture();
    let key = "private:7001";
    let stamp = crate::social_state::mode_stamp(&context).unwrap();
    crate::social_state::queue_admin_wake(&context, &before, key, "manual", &|_| true).unwrap();
    assert!(crash_after_write(&context, || withdraw_service(&context)));
    assert!(crate::social_state::token_ok(&context, key, OLD_TOKEN).unwrap());
    let (taken, waits) = wake_policy_reads(|| crate::social_state::take_admin_wake(&context, key, &stamp));
    assert_eq!(taken.unwrap(), None, "the previous tick selected withdrawn manual work");
    assert_eq!(waits, [0]);
    assert!(context.read_social_state().unwrap()["conversations"][key]["adminWakes"].is_null());
    conversation_scope_change(&context, key, "admit").unwrap();
    assert_eq!(crate::social_state::take_admin_wake(&context, key, &stamp).unwrap(), None);
    let now = context.load_config().unwrap();
    let (queued, waits) = wake_policy_reads(|| crate::social_state::queue_admin_wake(&context, &now, key, "new", &|_| true));
    let queued = queued.unwrap();
    assert_eq!(waits, [0]);
    assert_eq!(crate::social_state::take_admin_wake(&context, key, &stamp).unwrap().as_deref(), queued["reason"].as_str());
    assert_eq!(crate::social_state::take_admin_wake(&context, key, &stamp).unwrap(), None);
}

#[test]
fn service_loss_wake_mimic_permission_never_inherits_the_chat_empty_list_exception() {
    use crate::config::Mode;
    let cfg = json!({"allow":{"private":[]}, "deny":{"private":[7001]}, "allowAllWhenEmpty":true});
    assert!(crate::chat::allowed_in_mode(&cfg, Mode::ChatOnly, "private:7002"));
    for key in ["private:7002", "private:7001", "private:07001"] {
        assert!(!crate::chat::allowed_in_mode(&cfg, Mode::Mimic, key));
    }
    let listed = json!({"allow":{"private":[7001]}, "rollout":{"rustGroups":["private:7001"]}});
    assert!(crate::chat::allowed_in_mode(&listed, Mode::Mimic, "private:07001"));
}

#[test]
fn t192_a_crash_between_the_write_and_the_revocation_is_finished_at_console_start() {
    let (root, context) = admitted("t192 crash scope");
    assert_eq!(
        crate::social_state::finish_pending_revocations(&context).unwrap(),
        (Vec::new(), Vec::new()),
        "a runtime without the record has nothing pending"
    );
    assert!(crash_after_write(&context, || conversation_scope_change(&context, GROUP, "remove")), "the change stopped after its write");
    assert_eq!(context.load_config().unwrap()["allow"]["groups"], json!([]), "the policy commit happened");
    assert_eq!(file(&root)["allow"]["groups"], json!([420042]), "the file stayed intact");
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN), "the crash came before the revocation");
    let recorded = pending(&root);
    assert_eq!(recorded.len(), 1, "the revocation was recorded before the write: {recorded:?}");
    assert_eq!(recorded[0]["why"], "access-revoked");
    assert_eq!(recorded[0]["mode"], "mimic");
    assert_eq!(recorded[0]["before"]["allow"]["groups"], json!(["420042"]));
    assert_eq!(recorded[0]["after"]["allow"]["groups"], json!([]));
    // Console start finishes it.
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec![GROUP.to_string()], Vec::<String>::new()));
    let rotated = conversation_token(&context, GROUP).unwrap();
    assert_ne!(rotated.as_deref(), Some(OLD_TOKEN), "the conversation token is rotated");
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "the active session is retired");
    assert!(pending(&root).is_empty(), "a finished revocation is no longer pending");
    // Running it again changes nothing.
    assert_eq!(
        crate::social_state::finish_pending_revocations(&context).unwrap(),
        (Vec::new(), Vec::new())
    );
    // A re-grant keeps the fresh epoch; the old one never comes back.
    let reply = conversation_scope_change(&context, GROUP, "admit").expect("the re-grant applies");
    assert_eq!(reply["revoked"], json!([]), "{reply}");
    assert_eq!(conversation_token(&context, GROUP).unwrap(), rotated, "the re-grant keeps the fresh token");
    assert!(pending(&root).is_empty(), "a finished change leaves nothing pending");
}

#[test]
fn t192_a_whitelist_write_and_an_audit_undo_cut_off_after_their_write_are_finished_the_same_way() {
    let (root, context) = admitted("t192 crash whitelist undo");
    // This whitelist-only removal needs the live target to exclude the group first.
    crate::settings::reset(&context, "rollout.rustGroups", "administrator").unwrap();
    let body = json!({"allow": {"groups": [], "private": []}, "confirm": true}).to_string();
    assert!(crash_after_write(&context, || access::whitelist_post(&context, &body)), "the whitelist write stopped after its write");
    assert_eq!(context.load_config().unwrap()["allow"]["groups"], json!([]));
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(pending(&root).len(), 1, "the whitelist write recorded its revocation first");
    // The next access change finishes it before its own write.
    let reply = conversation_scope_change(&context, "group:420043", "admit").expect("the next change applies");
    assert_eq!(reply["changed"], json!(["allow.groups", "rollout.rustGroups"]), "{reply}");
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN), "the earlier revocation ran first");
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None);
    assert!(pending(&root).is_empty());

    // An audited admit, then its undo cut off after the restored configuration was written.
    let (status, reply) =
        admin_request(&context, "POST", "/api/conversations/scope", Some(&json!({"conversation": "group:420044", "action": "admit", "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    mutate_social_state_for(&context, |state| {
        state["conversations"]["group:420044"] = json!({"agentToken": "old-undo-token-abcdefghij", "bootstrapSent": true});
        Ok(())
    })
    .unwrap();
    let (status, recent) = admin_request(&context, "GET", "/api/audit/recent?limit=10", None);
    assert_eq!(status, 200, "{recent}");
    let id = recent["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "/api/conversations/scope" && e["ok"] == true)
        .and_then(|e| e["id"].as_str())
        .expect("the admit is in the change history")
        .to_string();
    let undo = json!({"id": id, "confirm": true}).to_string();
    assert!(crash_after_write(&context, || audit_undo(&context, &undo)), "the undo stopped after its write");
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), "group:420044"), "the undo restored the policy");
    let recorded = pending(&root);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0]["why"], "audit-undo");
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec!["group:420044".to_string()], Vec::<String>::new()));
    assert_ne!(conversation_token(&context, "group:420044").unwrap().as_deref(), Some("old-undo-token-abcdefghij"));
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_a_crash_before_the_write_revokes_with_a_fresh_epoch_and_keeps_the_access() {
    let (root, context) = admitted("t192 crash before write");
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    // #154: the change's first write after recording its revocation is the settings store's commit of the allow list.
    crate::settings::PANIC_BEFORE_COMMIT.with(|panic| panic.set(true));
    let stopped =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| conversation_scope_change(&context, GROUP, "remove"))).is_err();
    crate::settings::PANIC_BEFORE_COMMIT.with(|panic| panic.set(false));
    assert!(stopped, "the change stopped at its configuration write");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "the configuration was not written");
    assert_eq!(pending(&root).len(), 1, "the revocation was recorded before the write");
    // Finished as recorded (fail closed): the conversation keeps its access with a fresh epoch.
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec![GROUP.to_string()], Vec::<String>::new()));
    assert!(
        crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP),
        "the configuration still admits it"
    );
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_a_change_is_refused_while_an_earlier_revocation_cannot_finish() {
    let (root, context) = admitted("t192 refused");
    assert!(crash_after_write(&context, || conversation_scope_change(&context, GROUP, "remove")));
    // A damaged session inventory prevents recovery from claiming success.
    let sessions = root.0.join("data/conversations.db");
    let original = std::fs::read(&sessions).unwrap();
    std::fs::write(&sessions, "{ damaged").unwrap();
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let (status, reply) =
        admin_request(&context, "POST", "/api/conversations/scope", Some(&json!({"conversation": GROUP, "action": "admit", "confirm": true})));
    assert_eq!(status, 503, "{reply}");
    assert!(reply.to_string().contains("did not finish"), "{reply}");
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 503, "{reply}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "a refused change writes nothing");
    assert_eq!(pending(&root).len(), 1, "the unfinished revocation stays recorded");
    let (_, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "console start reports the failure");
    assert_eq!(pending(&root).len(), 1);
    // Repaired, the next change finishes it first and then applies.
    std::fs::write(&sessions, &original).unwrap();
    let reply = conversation_scope_change(&context, GROUP, "admit").expect("the change applies once the revocation finished");
    assert_eq!(reply["changed"], json!(["allow.groups", "rollout.rustGroups"]), "{reply}");
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "the earlier revocation retired the session first");
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(pending(&root).is_empty());
    // A record file that is not a pending-revocation record refuses every access change.
    let pending_path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(pending_path, "not json").unwrap();
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let error = conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    assert_eq!(error.0, 503, "{error:?}");
    assert!(error.1.contains(crate::social_state::PENDING_REVOCATIONS), "{error:?}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before);
}

#[test]
fn t192_an_entry_without_mode_or_reason_is_finished_in_the_current_mode() {
    let (root, context) = admitted("t192 bare entry");
    std::fs::write(
        root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS),
        json!({"pending": [{"id": "revoke-t192-bare", "before": {"allow": {"groups": [420042]}}, "after": {"allow": {"groups": []}}}]})
            .to_string(),
    )
    .unwrap();
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec![GROUP.to_string()], Vec::<String>::new()));
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_console_start_keeps_the_record_while_the_interaction_gate_is_busy() {
    let (root, context) = admitted("t192 busy gate");
    assert!(crash_after_write(&context, || conversation_scope_change(&context, GROUP, "remove")));
    // Another holder keeps the closed-agent interaction gate past the five-second wait.
    let held = crate::closed_agent::lock(&context).unwrap();
    let error = crate::social_state::finish_pending_revocations(&context).unwrap_err();
    assert!(error.to_string().contains("closed-agent interaction lock unavailable"), "{error}");
    assert_eq!(pending(&root).len(), 1, "nothing is finished without the gate");
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    drop(held);
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec![GROUP.to_string()], Vec::<String>::new()));
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_a_refused_store_commit_clears_the_pending_revocation() {
    let (root, context) = admitted("t192 failed policy write");
    let before = file(&root);
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
    let refused = conversation_scope_change(&context, GROUP, "remove");
    crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));
    assert_eq!(refused.unwrap_err().0, 503);
    assert_eq!(file(&root), before);
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(pending(&root).is_empty(), "a write that never landed leaves nothing pending");
}

#[test]
fn t192_an_entry_without_usable_policies_refuses_access_changes() {
    let (root, context) = admitted("t192 unusable entry");
    let record = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let config = root.0.join("config/config.json");
    for entry in [
        json!({}),
        json!({"id": "revoke-t192-half", "before": {"allow": {"groups": [420042]}}}),
        json!({"id": "revoke-t192-list", "before": {"allow": [420042]}, "after": {}}),
    ] {
        let text = json!({"pending": [entry.clone()]}).to_string();
        std::fs::write(&record, &text).unwrap();
        let before = std::fs::read(&config).unwrap();
        let error = conversation_scope_change(&context, "group:420043", "admit").unwrap_err();
        assert_eq!(error.0, 503, "{entry}: {error:?}");
        assert!(error.1.contains("no usable before/after policy"), "{entry}: {error:?}");
        assert_eq!(std::fs::read(&config).unwrap(), before, "{entry}: nothing is written");
        assert!(
            crate::social_state::finish_pending_revocations(&context).is_err(),
            "{entry}: console start reports it"
        );
        assert_eq!(std::fs::read_to_string(&record).unwrap(), text, "{entry}: the record is kept for repair");
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN), "{entry}: nothing is revoked");
    }
}

/// Stop metadata still present on disk.
fn stops(root: &FixtureRoot) -> Vec<Value> {
    match std::fs::read(root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS)) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap()["stops"].as_array().cloned().unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn isolated_stop_cleanup_after_failed_fresh_callback() {
    const SESSION: &str = "old-session";
    struct LocalStopper(std::sync::atomic::AtomicUsize);
    impl crate::social_state::SessionStopper for LocalStopper {
        fn stop_and_archive(
            &self,
            _context: &RuntimeContext,
            _cfg: &Value,
            _key: &str,
            session_id: &str,
        ) -> Result<(), String> {
            assert_eq!(session_id, SESSION);
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("fixture: unavailable".to_string())
        }
    }
    let (root, context) = admitted("t192 recorded stop");
    let tracker = std::sync::Arc::new(crate::social_state::StopTracker::new());
    let stopper: std::sync::Arc<LocalStopper> =
        std::sync::Arc::new(LocalStopper(std::sync::atomic::AtomicUsize::new(0)));
    let stopper_dyn: std::sync::Arc<dyn crate::social_state::SessionStopper> = stopper.clone();
    // The CLI entry waits for its background stops, so the failed stop has ended when it returns.
    let reply = crate::config_tx::change_conversation_scope_waiting_with(
        &context,
        GROUP,
        "remove",
        std::time::Duration::from_secs(10),
        &tracker,
        &stopper_dyn,
    )
    .expect("the remove applies");
    assert_eq!(reply["revoked"], json!([GROUP]), "{reply}");
    assert!(pending(&root).is_empty(), "the revocation itself finished");
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "the session is retired");
    assert_eq!(stops(&root), [json!({"key": GROUP, "session": SESSION})], "the failed stop stays recorded");
    assert_eq!(stopper.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        crate::social_state::finish_pending_revocations_with(&context, &tracker, &stopper_dyn)
            .unwrap(),
        (Vec::new(), Vec::new())
    );
    assert!(tracker.wait(std::time::Duration::from_secs(15)), "the stop ended");
    assert_eq!(stopper.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(stops(&root).is_empty());
}

#[test]
fn isolated_stop_cleanup_preserves_replacement_and_missing_key() {
    use crate::harness::store::verbatim;
    let (root, context) = admitted("stop cleanup");
    conversation_scope_change(&context, GROUP, "remove").unwrap();
    conversation_scope_change(&context, GROUP, "admit").unwrap();
    let current = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(current, OLD_TOKEN);
    crate::harness::store::seed_session(&context, GROUP, "current", &current);
    let turn = crate::turn_ledger::Recorder::begin(
        &context, GROUP, "harness", "mention", &crate::social_state::generation(&current), &[], None,
    ).unwrap();
    turn.unknown("fixture", "pending").unwrap();
    let resets = crate::turn_ledger::reset_count(&context, GROUP).unwrap();
    let setting = "conversation.voiceTranscription";
    crate::settings::apply_conversation(&context, GROUP, setting, &json!(true), "administrator", "console").unwrap();
    verbatim::record(&context, GROUP, 0, &verbatim::Credentials::load(&context).unwrap(), verbatim::Entry {
        identity: "in:fixture", message_id: None, sender_id: None, sender: "fixture",
        text: "preserved", at_ms: 1, direction: "inbound",
    }).unwrap();
    let cfg = context.load_config().unwrap();
    let affinity = |ctx: &RuntimeContext| {
        crate::memory::open_store(ctx, &cfg).unwrap().current_admission_generation(GROUP).unwrap().unwrap()
    };
    let generation = affinity(&context);
    let state = root.0.join("data/social-v2.json");
    let before = std::fs::read(&state).unwrap();
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let expected = json!({"pending": [], "stops": [], "extra": {"kept": true}});
    let mut record = expected.clone();
    record["stops"] = json!([
        {"key": GROUP, "session":"old-session", "extra":true},
        {"key": GROUP, "session":"current"},
        {"key": "private:86", "session":"missing"},
        {"key": GROUP, "session":"current"}
    ]);
    std::fs::write(&path, record.to_string()).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert_eq!(crate::social_state::finish_pending_revocations(&reopened).unwrap(), (vec![], vec![]));
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(), expected);
        assert_eq!(std::fs::read(&state).unwrap(), before);
        assert_eq!(crate::social_state::live_sessions(&reopened).unwrap()[GROUP], "current");
        assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), resets);
        assert_eq!(crate::turn_ledger::read_turn(&reopened, &turn.id).unwrap().unwrap().state, crate::turn_ledger::State::Paused);
        assert_eq!(crate::settings::conversation_value_checked(&reopened, GROUP, setting).unwrap(), Some(json!(true)));
        assert_eq!(verbatim::read::Reader::open(&reopened, GROUP, &cfg).unwrap().inbound("fixture").unwrap().unwrap().text, "preserved");
        assert_eq!(affinity(&reopened), generation);
    }
}

#[test]
fn an_owner_change_fences_valid_credentials_even_if_another_token_is_malformed() {
    let (root, context) = admitted("owner partial inventory");
    let key = "group:420046";
    std::fs::write(
        root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS),
        json!({"pending":[{"id":"partial-inventory","why":"access-revoked","mode":"closed-agent",
            "before":{"ownerQQ":8808},"after":{"ownerQQ":8809}}]}).to_string(),
    ).unwrap();
    mutate_social_state_for(&context, |state| {
        state["conversations"][key] = json!({"agentToken":false});
        Ok(())
    }).unwrap();
    assert!(crate::social_state::live_sessions(&context).is_err());
    let (_, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty());
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert!(!pending(&root).is_empty());
    mutate_social_state_for(&context, |state| {
        state["conversations"][key]["agentToken"] = Value::Null;
        Ok(())
    }).unwrap();
    let (_, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_an_owner_change_retried_after_a_crash_still_revokes_a_recorded_stop() {
    let (root, context) = admitted("t192 owner retry");
    // The stop was recorded before a crash. The original token is still in the social document.
    std::fs::write(
        root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS),
        json!({
            "pending": [{"id": "revoke-t192-owner", "why": "access-revoked", "mode": "closed-agent",
                         "before": {"ownerQQ": 8808}, "after": {"ownerQQ": 8809}}],
            "stops": [{"key": "group:420046", "session": "dsh-t192-owner-stop"}]
        })
        .to_string(),
    )
    .unwrap();
    mutate_social_state_for(&context, |state| {
        state["conversations"]["group:420046"] = json!({"agentToken": "old-owner-token-abcdefghij", "bootstrapSent": true});
        Ok(())
    })
    .unwrap();
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(revoked.contains(&"group:420046".to_string()), "the recorded stop still selects it: {revoked:?}");
    assert_ne!(
        conversation_token(&context, "group:420046").unwrap().as_deref(),
        Some("old-owner-token-abcdefghij"),
        "its token is rotated before the entry clears"
    );
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_revocation_targets_are_recorded_before_the_steps_and_kept_until_all_succeed() {
    let (root, context) = admitted("t192 targets kept");
    assert!(crash_after_write(&context, || conversation_scope_change(&context, GROUP, "remove")));
    assert!(pending(&root)[0].get("targets").is_none(), "no revocation attempt ran yet");
    // A damaged session inventory makes the attempt fail after its selection.
    let sessions = root.0.join("data/conversations.db");
    let original = std::fs::read(&sessions).unwrap();
    std::fs::write(&sessions, "{ damaged").unwrap();
    let (_, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "the attempt failed");
    assert_eq!(pending(&root)[0]["targets"], json!([GROUP]), "its targets were recorded before its steps and stay after the failure");
    std::fs::write(&sessions, &original).unwrap();
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert_eq!((revoked, failures), (vec![GROUP.to_string()], Vec::<String>::new()));
    assert!(pending(&root).is_empty(), "every step succeeded: the entry and its targets are gone");
}

#[test]
fn t192_a_retried_owner_change_selects_its_recorded_targets_after_the_stop_cleared() {
    let (root, context) = admitted("t192 owner targets");
    // The target remains durable after its stop finished but before token rotation succeeded.
    std::fs::write(
        root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS),
        json!({"pending": [{"id": "revoke-t192-targets", "why": "access-revoked", "mode": "closed-agent",
                            "before": {"ownerQQ": 8808}, "after": {"ownerQQ": 8809}, "targets": ["group:420046"]}]})
        .to_string(),
    )
    .unwrap();
    mutate_social_state_for(&context, |state| {
        state["conversations"]["group:420046"] = json!({"agentToken": "old-target-token-abcdefghij", "bootstrapSent": true});
        Ok(())
    })
    .unwrap();
    let (revoked, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(revoked.contains(&"group:420046".to_string()), "the recorded target is selected again: {revoked:?}");
    assert_ne!(
        conversation_token(&context, "group:420046").unwrap().as_deref(),
        Some("old-target-token-abcdefghij"),
        "its token is rotated before the entry clears"
    );
    assert!(pending(&root).is_empty());
}

#[test]
fn t192_a_malformed_stop_record_refuses_access_changes() {
    let (root, context) = admitted("t192 malformed stops");
    let record = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let config = root.0.join("config/config.json");
    for stops in [
        json!([{"key": "group:420046"}]),
        json!({"key": "group:420046", "session": "dsh-t192-malformed"}),
        json!([{"key": 420046, "session": "dsh-t192-malformed"}]),
    ] {
        let text = json!({"pending": [], "stops": stops.clone()}).to_string();
        std::fs::write(&record, &text).unwrap();
        let before = std::fs::read(&config).unwrap();
        let error = conversation_scope_change(&context, "group:420043", "admit").unwrap_err();
        assert_eq!(error.0, 503, "{stops}: {error:?}");
        assert!(error.1.contains("malformed stop record"), "{stops}: {error:?}");
        assert_eq!(std::fs::read(&config).unwrap(), before, "{stops}: nothing is written");
        assert!(
            crate::social_state::finish_pending_revocations(&context).is_err(),
            "{stops}: console start reports it"
        );
        assert_eq!(std::fs::read_to_string(&record).unwrap(), text, "{stops}: the record is kept for repair");
    }
    // A record without the field (every record written before run 6) stays accepted.
    std::fs::write(&record, json!({"pending": []}).to_string()).unwrap();
    conversation_scope_change(&context, "group:420043", "admit").expect("a record without stops accepts changes");
}

#[test]
fn isolated_stop_cleanup_validates_whole_record_before_writing() {
    let (root, context) = admitted("stop validation");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let valid = json!({"key":GROUP, "session":"private-canary"});
    let mut invalid = vec![
        json!(null), json!([]), json!({"stops":[valid]}),
        json!({"pending":null,"stops":[valid]}), json!({"pending":{},"stops":[valid]}),
        json!({"pending":[],"stops":null}), json!({"pending":[],"stops":{}}),
    ];
    for bad in [
        json!(false), json!({}), json!({"session":"private-canary"}),
        json!({"key":null,"session":"private-canary"}), json!({"key":42,"session":"private-canary"}),
        json!({"key":"group:042","session":"private-canary"}),
        json!({"key":"private:86 ","session":"private-canary"}),
        json!({"key":GROUP}), json!({"key":GROUP,"session":null}),
        json!({"key":GROUP,"session":42}), json!({"key":GROUP,"session":""}),
        json!({"key":GROUP,"session":"   "}),
    ] {
        invalid.push(json!({"pending":[], "stops":[valid,bad]}));
    }
    for record in invalid {
        let raw = record.to_string();
        std::fs::write(&path, &raw).unwrap();
        let error = crate::social_state::finish_pending_revocations(&context).unwrap_err();
        assert_eq!(error.http_status(), 503);
        let (status, message) = conversation_scope_change(&context, "group:43", "admit").unwrap_err();
        assert_eq!(status, 503);
        for diagnostic in [error.message(), message.as_str()] {
            assert!(!diagnostic.contains("private-canary") && !diagnostic.contains(GROUP));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }
}

#[test]
fn isolated_stop_cleanup_distinguishes_failure_from_unknown_publication() {
    let (root, context) = admitted("stop publication");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let record = json!({"pending":[], "stops":[{"key":GROUP,"session":"old-session"}]}).to_string();
    for (phase, published) in [("leaf/replace", false), ("dir/sync", true)] {
        std::fs::write(&path, &record).unwrap();
        crate::guarded_file::STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |step| {
                if step == phase { Err(std::io::Error::other("io-canary")) } else { Ok(()) }
            }));
        });
        let result = crate::social_state::finish_pending_revocations(&context);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        let error = result.unwrap_err();
        assert!(!error.message().contains("io-canary"));
        assert_eq!(error.message().contains("uncertain"), published);
        if published {
            assert!(stops(&root).is_empty());
        } else {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), record);
        }
        assert!(!std::fs::read_dir(root.0.join("data")).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().contains(".her-tmp.")
        }));
        crate::social_state::finish_pending_revocations(&context).unwrap();
        assert!(stops(&root).is_empty());
    }
}

#[cfg(windows)]
#[test]
fn isolated_stop_cleanup_retries_after_native_read_and_replace_contention() {
    use std::os::windows::fs::OpenOptionsExt;
    let (root, context) = admitted("stop sharing");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let record = json!({"pending":[], "stops":[{"key":GROUP,"session":"old-session"}]}).to_string();
    for share in [0, windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ] {
        std::fs::write(&path, &record).unwrap();
        let guard = std::fs::OpenOptions::new().read(true).share_mode(share).open(&path).unwrap();
        let result = crate::social_state::finish_pending_revocations(&context);
        drop(guard);
        assert_eq!(result.unwrap_err().http_status(), 503);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), record);
        crate::social_state::finish_pending_revocations(&context).unwrap();
        assert!(stops(&root).is_empty());
    }
}

#[test]
fn historical_repair_rejects_present_invalid_identity_reason_and_mode() {
    let (root, context) = admitted("reject ambiguous policy evidence");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let change = json!({"before":{"allow":{"groups":[420042]}},"after":{}, "mode":"chat"});
    for (field, invalid) in [
        ("id", json!(null)), ("id", json!(false)), ("id", json!(" ")),
        ("why", json!(null)), ("why", json!(1)), ("why", json!(" ")),
        ("mode", json!(null)), ("mode", json!(1)), ("mode", json!(" ")),
        ("mode", json!("reserved")), ("mode", json!("unknown-canary")),
    ] {
        let mut second = change.clone();
        second[field] = invalid;
        let raw = json!({"pending":[change,second],"stops":[{"key":GROUP,"session":"old-session"}]}).to_string();
        std::fs::write(&file, &raw).unwrap();
        for _ in 0..2 {
            let error = crate::social_state::finish_pending_revocations(&context).unwrap_err();
            assert_eq!(error.http_status(), 503);
            assert!(!error.message().contains("unknown-canary"));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
            assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
            assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
        }
    }
}

#[test]
fn historical_repair_uses_the_only_prior_owner_association_without_replaying_stops() {
    const OLD: &str = "group:31";
    const CONTROL: &str = "group:32";
    let (root, context) = fixture_runtime("historical association", "fixture-policy-token");
    std::fs::write(root.0.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let paused = |key| {
        let turn = crate::turn_ledger::Recorder::begin(
            &context, key, "harness", "mention", "prior", &[], None,
        ).unwrap();
        turn.unknown("fixture", "pending").unwrap();
        turn.id
    };
    let target = paused(OLD);
    let control = paused(CONTROL);
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[{"id":"transfer","mode":"closed-agent","why":"owner-transfer",
            "before":{"ownerQQ":7001},"after":{"ownerQQ":7002}}],
        "stops":[{"key":OLD,"session":"prior-session"}],
        "extra":true
    }).to_string()).unwrap();
    struct NoCallback(std::sync::atomic::AtomicBool);
    impl crate::social_state::SessionStopper for NoCallback {
        fn stop_and_archive(&self, _: &RuntimeContext, _: &Value, _: &str, _: &str) -> Result<(), String> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Err("unexpected dispatch".into())
        }
    }
    let tracker = std::sync::Arc::new(crate::social_state::StopTracker::new());
    let calls = std::sync::Arc::new(NoCallback(std::sync::atomic::AtomicBool::new(false)));
    let callback: std::sync::Arc<dyn crate::social_state::SessionStopper> = calls.clone();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations_with(&reopened, &tracker, &callback).unwrap();
        assert!(tracker.wait(std::time::Duration::from_secs(5)));
        assert!(!calls.0.load(std::sync::atomic::Ordering::SeqCst));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
            json!({"pending":[],"stops":[],"extra":true}));
        assert_eq!(crate::turn_ledger::reset_count(&reopened, OLD).unwrap(), 1);
        assert_eq!(crate::turn_ledger::reset_count(&reopened, CONTROL).unwrap(), 0);
        assert_eq!(crate::turn_ledger::read_turn(&reopened, &target).unwrap().unwrap().state, crate::turn_ledger::State::Cancelled);
        assert_eq!(crate::turn_ledger::read_turn(&reopened, &control).unwrap().unwrap().state, crate::turn_ledger::State::Paused);
        assert!(conversation_token(&reopened, OLD).unwrap().is_none());
    }
}

#[test]
fn historical_repair_freezes_overlapping_targets_before_any_key_effect() {
    let (root, context) = admitted("overlapping revocations");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let original = json!({
        "pending":[
            {"mode":"simulation","why":"first","before":{"allow":{"groups":[420042]}},
             "after":{}, "targets":["private:31"], "extra":true},
            {"id":"second","mode":"closed-agent","before":{"ownerQQ":7001},"after":{"ownerQQ":7002}}
        ],
        "stops":[{"key":"group:42","session":"prior"}]
    });
    std::fs::write(&file, original.to_string()).unwrap();
    let store = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    store.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (_, errors) = crate::social_state::finish_pending_revocations(&context).unwrap();
    store.execute_batch("ROLLBACK").unwrap();
    drop(store);
    assert!(!errors.is_empty());
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    let frozen = pending(&root);
    assert_eq!(frozen.len(), 2);
    assert!(frozen[0]["id"].is_string());
    assert_eq!(frozen[0]["extra"], true);
    assert_eq!(frozen[0]["mode"], "mimic");
    assert_eq!(frozen[0]["targets"], json!([GROUP,"private:31"]));
    assert!(frozen[1]["targets"].as_array().unwrap().contains(&json!(GROUP)));
    assert!(frozen[1]["targets"].as_array().unwrap().contains(&json!("group:42")));
    assert_eq!(stops(&root), original["stops"].as_array().unwrap().clone());
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 2);
        assert!(pending(&root).is_empty() && stops(&root).is_empty());
    }
}

#[test]
fn historical_repair_does_not_cross_a_completed_boundary_after_failed_cleanup() {
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("interrupted final repair");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(&path, json!({"pending":[
        {"id":"first","mode":"chat","before":{"allow":{"groups":[420042]}},"after":{}},
        {"id":"second","mode":"chat","before":{"allow":{"groups":[420042]}},"after":{}}
    ]}).to_string()).unwrap();
    let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention", "prior", &[], None).unwrap();
    old.unknown("fixture", "pending").unwrap();
    ledger::record_held(&context, GROUP, &["prior-held".to_string()]).unwrap();
    let cfg = context.load_config().unwrap();
    let generation = || crate::memory::open_store(&context, &cfg).unwrap()
        .current_admission_generation(GROUP).unwrap().unwrap();
    let before = generation();
    let state = root.0.join("data/social-v2.json");
    crate::guarded_file::STEP_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "leaf/replace" && !std::fs::read_to_string(&state)?.contains(OLD_TOKEN) {
                return Err(std::io::Error::other("cleanup fixture"));
            }
            Ok(())
        }));
    });
    let result = crate::social_state::finish_pending_revocations(&context);
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert!(result.is_err());
    assert_eq!(pending(&root).len(), 2);
    let fenced = generation();
    assert!(fenced > before);
    let current = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(current, OLD_TOKEN);
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 2);
    assert_eq!(ledger::read_turn(&context, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
    let newer = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &crate::social_state::generation(&current), &[], None).unwrap();
    ledger::record_held(&context, GROUP, &["newer-held".to_string()]).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 2);
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(current.as_str()));
        assert_eq!(ledger::read_turn(&reopened, &newer.id).unwrap().unwrap().state, ledger::State::Begun);
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["newer-held"]);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "prior-held").unwrap());
        assert_eq!(generation(), fenced);
        assert!(pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_rolls_back_all_overlapping_fences_and_held_endings_on_failure() {
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("joint reset transaction");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(&path, json!({"pending":[
        {"id":"policy","mode":"chat","why":"rollout","before":{"allowAllWhenEmpty":true},"after":{}},
        {"id":"key","mode":"chat","why":"specific","before":{"allow":{"groups":[420042]}},"after":{}}
    ]}).to_string()).unwrap();
    ledger::record_held(&context, GROUP, &["shared".into()]).unwrap();
    let db = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_second BEFORE INSERT ON turn_ledger_resets
        WHEN (SELECT count(*) FROM turn_ledger_resets) > 0
        BEGIN SELECT RAISE(ABORT, 'fixture'); END").unwrap();
    let (_, failures) = crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty());
    assert_eq!(pending(&root).len(), 2);
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(ledger::held_events_of(&context, GROUP).unwrap(), ["shared"]);
    assert!(!ledger::has_ended_hold(&context, GROUP, "shared").unwrap());
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    db.execute_batch("DROP TRIGGER fail_second").unwrap();
    drop(db);
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 3);
        assert!(ledger::held_events_of(&reopened, GROUP).unwrap().is_empty());
        assert!(ledger::has_ended_hold(&reopened, GROUP, "shared").unwrap());
        assert!(pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_holds_only_conflicting_admissions_until_safe() {
    use crate::social_state::{capture_admission, validate_admission_now, AdmissionVerdict};
    let (root, context) = admitted("admission hold");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let admission = capture_admission(&context, GROUP).unwrap();
    let other = capture_admission(&context, "group:31").unwrap();
    let policy = json!({"before":{"allow":{"groups":[420042]}},"after":{},"mode":"simulation"});
    std::fs::write(&path, json!({"pending":[policy]}).to_string()).unwrap();
    assert!(matches!(validate_admission_now(&context, GROUP, Some(&admission), 0), AdmissionVerdict::Defer(_)));
    assert!(matches!(validate_admission_now(&context, "group:31", Some(&other), 0), AdmissionVerdict::Valid));
    for raw in [
        "{".to_string(),
        json!({"pending":[{"before":{},"after":{}}]}).to_string(),
        json!({"pending":[{"mode":"closed-agent","before":{"ownerQQ":1},"after":{"ownerQQ":2}}]}).to_string(),
    ] {
        std::fs::write(&path, raw).unwrap();
        assert!(matches!(validate_admission_now(&context, "group:31", Some(&other), 0), AdmissionVerdict::Defer(_)));
    }
    std::fs::write(&path, json!({"pending":[],"stops":[{"key":GROUP,"session":"prior"}]}).to_string()).unwrap();
    assert!(matches!(validate_admission_now(&context, GROUP, Some(&admission), 0), AdmissionVerdict::Valid));
    std::fs::write(&path, json!({"pending":[policy]}).to_string()).unwrap();
    crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(matches!(validate_admission_now(&context, GROUP, Some(&admission), 0), AdmissionVerdict::Mismatch(_)));
    let fresh = capture_admission(&context, GROUP).unwrap();
    assert!(matches!(validate_admission_now(&context, GROUP, Some(&fresh), 0), AdmissionVerdict::Valid));
}

#[test]
fn historical_repair_cannot_start_during_restore_health() {
    let (root, context) = admitted("restore verification");
    let path = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let raw = json!({"pending":[{"before":{"allow":{"groups":[420042]}},"after":{}}]}).to_string();
    std::fs::write(&path, &raw).unwrap();
    let restore = context.open_locked_file(crate::runtime::RuntimeArea::Data, "locks/restore.lock").unwrap();
    let _ = crate::social_state::finish_pending_revocations(&context);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert_eq!(conversation_scope_change(&context, "group:31", "admit").unwrap_err().0,503);
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    drop(restore);
    crate::social_state::finish_pending_revocations(&context).unwrap();
    assert!(pending(&root).is_empty());
}

fn obstruct_ledger(root: &FixtureRoot) -> (std::path::PathBuf, std::path::PathBuf) {
    let db = root.0.join("data/conversations.db");
    let saved = root.0.join("data/saved.db");
    std::fs::rename(&db, &saved).unwrap();
    std::fs::create_dir(&db).unwrap();
    (db, saved)
}

#[test]
fn historical_repair_ledger_outage_fences_only_the_fresh_grant() {
    use crate::social_state::{check_pending_access, finish_pending_revocations, live_sessions};
    use crate::turn_ledger as ledger;

    // A recovered policy and a matching historical stop cannot prove which
    // generation the current token belonged to while the ledger is unreadable.
    let (historical, prior) = admitted("historical outage");
    let file = historical.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[{"mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}}],
        "stops":[{"key":GROUP,"session":"old-session"}]
    }).to_string()).unwrap();
    obstruct_ledger(&historical);
    assert!(!finish_pending_revocations(&prior).unwrap().1.is_empty());
    assert_eq!(conversation_token(&prior, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(pending(&historical)[0]["targets"], json!([GROUP]));
    assert_eq!(stops(&historical).len(), 1);

    let (root, context) = admitted("fresh outage");
    let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &crate::social_state::generation(OLD_TOKEN), &[], None).unwrap();
    old.unknown("fixture", "pending").unwrap();
    ledger::record_held(&context, GROUP, &["old-held".into()]).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    let (status, message) = conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    assert_eq!(status, 500);
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    let rotated = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(rotated, OLD_TOKEN, "a saved removal must invalidate the issued token");
    assert!(message.contains(GROUP) && !message.contains(OLD_TOKEN));
    assert_eq!(context.read_social_state().unwrap()["conversations"][GROUP]["bootstrapSent"], false);
    let recorded = pending(&root);
    assert_eq!(recorded[0]["targets"], json!([GROUP]));
    assert!(!json!(recorded).to_string().contains(OLD_TOKEN));
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert!(check_pending_access(&reopened, GROUP).is_err());
        assert!(check_pending_access(&reopened, "group:31").is_ok());
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), rotated);
        assert_eq!(pending(&root), recorded);
    }
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert!(!live_sessions(&context).unwrap().contains_key(GROUP));
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), rotated);
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
        assert_eq!(ledger::read_turn(&reopened, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "old-held").unwrap());
        assert!(pending(&root).is_empty());
    }
    conversation_scope_change(&context, GROUP, "admit").unwrap();
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), rotated);
    assert!(check_pending_access(&context, GROUP).is_ok());
}

#[test]
fn historical_repair_ledger_outage_does_not_create_a_missing_ledger_on_retry() {
    let (root, context) = admitted("missing ledger after outage");
    let (db, saved) = obstruct_ledger(&root);
    conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    let recorded = pending(&root);
    assert_eq!(recorded[0]["targets"], json!([GROUP]));
    std::fs::remove_dir(&db).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert!(!db.exists(), "an empty replacement cannot establish the prior ledger");
        assert!(!errors.is_empty());
        assert_eq!(conversation_scope_change(&reopened, GROUP, "admit").unwrap_err().0, 503);
        assert!(!db.exists());
        assert_eq!(pending(&root), recorded);
    }
    std::fs::rename(saved, db).unwrap();
    conversation_scope_change(&context, GROUP, "admit").unwrap();
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_ledger_outage_keeps_conflicting_replacement_work_intact() {
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("replacement after outage");
    let (db, saved) = obstruct_ledger(&root);
    conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    // Simulate a replacement that predates the admission guard. Matching
    // the conversation alone cannot bind this work to the old grant.
    let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "replacement", &current);
    let newer = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &crate::social_state::generation(&current), &[], None).unwrap();
    ledger::record_held(&context, GROUP, &["replacement-held".into()]).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), current);
        assert_eq!(crate::social_state::live_sessions(&reopened).unwrap()[GROUP], "replacement");
        assert_eq!(ledger::read_turn(&reopened, &newer.id).unwrap().unwrap().state, ledger::State::Begun);
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["replacement-held"]);
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
        assert!(!errors.is_empty() && !pending(&root).is_empty());
        assert!(crate::social_state::check_pending_access(&reopened, GROUP).is_err());
    }
}

#[test]
fn historical_repair_ledger_outage_rotation_only_replacement_hold_conflicts() {
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("rotation-only replacement hold after outage");
    let (db, saved) = obstruct_ledger(&root);
    conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    ledger::record_held(&context, GROUP, &["replacement-held".into()]).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert!(!errors.is_empty(), "replacement hold after rotation must conflict");
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), replacement);
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["replacement-held"]);
        assert!(!ledger::has_ended_hold(&reopened, GROUP, "replacement-held").unwrap());
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
        assert!(!pending(&root).is_empty());
        assert!(crate::social_state::check_pending_access(&reopened, GROUP).is_err());
    }
}

#[test]
fn historical_repair_ledger_outage_cancellation_stamps_fence_while_replacement_conflicts() {
    use crate::social_state::{finish_pending_revocations, generation, revoke_if_current_for_repair, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    // Positive: pre-invalidation pendingLedgerV1 rotated by cancellation stamps revocationFence.
    let (root, context) = admitted("pendingLedger cancellation fence");
    let old = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
    let entry_id = ledger::mint_id("revoke-");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": entry_id,
                "mode": "mimic",
                "why": "access-revoked",
                "before": {"allow": {"groups": [420042]}},
                "after": {},
                "targets": [GROUP],
                "pendingLedgerV1": {"originalEpochs": {GROUP: generation(OLD_TOKEN)}}
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let rotated = revoke_if_current_for_repair(&context, GROUP, OLD_TOKEN, Some(&old.id))
        .unwrap()
        .unwrap();
    let social_before = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(
        social_before["conversations"][GROUP]["revocationFence"]["id"],
        json!(entry_id)
    );
    assert_eq!(
        social_before["conversations"][GROUP]["revocationFence"]["epoch"],
        json!(generation(&rotated))
    );
    let (_, errors) = finish_pending_revocations(&context).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        ledger::read_turn(&context, &old.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert!(ledger::has_ended_hold(&context, GROUP, "prior-held").unwrap());
    assert!(pending(&root).is_empty());
    let social_after = crate::conversation_state::read_document(&context).unwrap();
    assert!(
        social_after["conversations"][GROUP]
            .get("revocationFence")
            .is_none(),
        "revocationFence must clear after settlement: {social_after}"
    );

    // Negative: pre-invalidation pendingLedgerV1 rotated by replacement admission must conflict.
    let (root, context) = admitted("pendingLedger replacement without fence");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "mode": "mimic",
                "why": "access-revoked",
                "before": {"allow": {"groups": [420042]}},
                "after": {},
                "targets": [GROUP],
                "pendingLedgerV1": {"originalEpochs": {GROUP: generation(OLD_TOKEN)}}
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    ledger::record_held(&context, GROUP, &["replacement-held".into()]).unwrap();
    let (_, errors) = finish_pending_revocations(&context).unwrap();
    assert!(!errors.is_empty(), "replacement rotation without fence must conflict");
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), replacement);
    assert_eq!(ledger::held_events_of(&context, GROUP).unwrap(), ["replacement-held"]);
    assert!(!ledger::has_ended_hold(&context, GROUP, "replacement-held").unwrap());
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_prior_inventory_cancellation_survives_upgrade_to_pending_ledger() {
    use crate::social_state::{
        finish_pending_revocations, generation, revoke_if_current_for_repair, AFTER_ACCESS_WRITE,
    };
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("priorInventory cancellation before upgrade");
    let old = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    let config = context.config_file().to_owned();
    let hook_ctx = context.clone();
    let turn_id = old.id.clone();
    let prior_hook = AFTER_ACCESS_WRITE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .replace(std::sync::Arc::new(move |path| {
            if path == config {
                let rotated =
                    revoke_if_current_for_repair(&hook_ctx, GROUP, OLD_TOKEN, Some(&turn_id))
                        .unwrap()
                        .unwrap();
                assert_ne!(rotated, OLD_TOKEN);
            }
        }));
    let (status, _) = conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    *AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner()) = prior_hook;
    assert_eq!(status, 500);
    let upgraded = pending(&root);
    assert!(upgraded[0].get("pendingLedgerV1").is_some(), "{upgraded:?}");
    let entry_id = upgraded[0]["id"].as_str().unwrap().to_owned();
    let rotated = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let social_before = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(
        social_before["conversations"][GROUP]["revocationFence"]["id"],
        json!(entry_id)
    );
    assert_eq!(
        social_before["conversations"][GROUP]["revocationFence"]["epoch"],
        json!(generation(&rotated))
    );

    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    let (_, errors) = finish_pending_revocations(&context).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        ledger::read_turn(&context, &old.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert!(ledger::has_ended_hold(&context, GROUP, "prior-held").unwrap());
    assert!(pending(&root).is_empty());
    let social_after = crate::conversation_state::read_document(&context).unwrap();
    assert!(
        social_after["conversations"][GROUP]
            .get("revocationFence")
            .is_none(),
        "revocationFence must clear after settlement: {social_after}"
    );
}

#[test]
fn historical_repair_ledger_outage_requires_durable_evidence_before_rotation() {
    let (root, context) = admitted("uncertain outage marker");
    obstruct_ledger(&root);
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    crate::guarded_file::STEP_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "dir/sync" && std::fs::read(&file).ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|record| record["pending"][0]["targets"] == json!([GROUP]))
            {
                return Err(std::io::Error::other("outage marker fixture"));
            }
            Ok(())
        }));
    });
    let result = conversation_scope_change(&context, GROUP, "remove");
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert!(result.unwrap_err().1.contains("uncertain"));
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(pending(&root)[0]["targets"], json!([GROUP]));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert!(!crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_ledger_outage_rejects_an_empty_epoch_without_mutation() {
    let (root, context) = admitted("invalid outage marker");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let mut record = json!({"pending":[{
        "id":crate::turn_ledger::mint_id("revoke-"), "mode":"mimic", "why":"access-revoked",
        "before":{"allow":{"groups":[420042]}}, "after":{}, "targets":[GROUP],
        "pendingLedgerV1":{"originalEpochs":{GROUP:""}}
    }]});
    let raw = record.to_string();
    std::fs::write(&file, &raw).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&context).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);

    record["pending"][0]["pendingLedgerV1"]["originalEpochs"][GROUP] =
        json!(crate::social_state::generation(OLD_TOKEN));
    std::fs::write(&file, record.to_string()).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_ne!(conversation_token(&context, GROUP).unwrap().unwrap(), OLD_TOKEN);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_missing_ledger_distinguishes_first_use_from_an_outage() {
    use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    let prior = json!({
        "id":"old-policy", "mode":"simulation", "targets":[GROUP],
        "before":{"allow":{"groups":[420042]}}, "after":{}, "extra":true
    });
    // Older records can include selected targets before the first local
    // ledger exists. A saved key by itself cannot rule out first use.
    let (empty, legacy) = fixture_runtime("legacy first use", "fixture-legacy-first-use");
    std::fs::write(empty.0.join("data").join(PENDING_REVOCATIONS),
        json!({"pending":[prior]}).to_string()).unwrap();
    assert!(!empty.0.join("data/conversations.db").exists());
    assert!(finish_pending_revocations(&legacy).unwrap().1.is_empty());
    assert_eq!(ledger::reset_count(&legacy, GROUP).unwrap(), 1);
    assert!(pending(&empty).is_empty());

    let (root, context) = admitted("missing historical ledger");
    let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &crate::social_state::generation(OLD_TOKEN), &[], None).unwrap();
    old.unknown("fixture", "pending").unwrap();
    ledger::record_held(&context, GROUP, &["held-before-outage".into()]).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[prior, {"mode":"closed-agent","before":{"ownerQQ":7001},"after":{"ownerQQ":7002}}],
        "stops":[{"key":GROUP,"session":"old-session"}]
    }).to_string()).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    let recorded = std::fs::read(&file).unwrap();
    assert_eq!(pending(&root).len(), 2);
    assert_eq!(pending(&root)[0]["extra"], true);
    assert_eq!(stops(&root).len(), 1);
    std::fs::remove_dir(&db).unwrap();
    for missing in [true, false] {
        if !missing {
            std::fs::write(&db, b"").unwrap();
        }
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, failures) = finish_pending_revocations(&reopened).unwrap();
        if missing {
            assert!(!db.exists(), "a failed historical read cannot become first use");
        } else {
            assert_eq!(std::fs::metadata(&db).unwrap().len(), 0);
        }
        assert!(!failures.is_empty());
        assert_eq!(conversation_scope_change(&reopened, GROUP, "admit").unwrap_err().0, 503);
        assert_eq!(std::fs::read(&file).unwrap(), recorded);
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    }
    std::fs::remove_file(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 2);
        assert_eq!(ledger::read_turn(&reopened, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "held-before-outage").unwrap());
        assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
        assert!(pending(&root).is_empty() && stops(&root).is_empty());
    }
}

#[test]
fn historical_repair_missing_ledger_rejects_damaged_evidence_before_writing() {
    let (root, context) = admitted("invalid historical ledger requirement");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    for malformed in [json!(false), json!(null), json!("true"), json!(1)] {
        let raw = json!({"pending":[{
            "id":"legacy", "mode":"mimic", "why":"access-revoked", "targets":[GROUP],
            "before":{"allow":{"groups":[420042]}}, "after":{}, "requiresExistingLedger":malformed
        }]}).to_string();
        std::fs::write(&file, &raw).unwrap();
        assert!(crate::social_state::finish_pending_revocations(&context).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
    }
}

#[test]
fn historical_repair_missing_ledger_preserves_an_existing_binding() {
    use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
    let (root, context) = admitted("bound historical ledger");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({"pending":[
        {"mode":"chat","before":{"allow":{"groups":[420042]}},"after":{}}
    ]}).to_string()).unwrap();
    let connection = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER refuse_reset BEFORE INSERT ON turn_ledger_resets
        BEGIN SELECT RAISE(ABORT, 'fixture'); END").unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    connection.execute_batch("DROP TRIGGER refuse_reset").unwrap();
    drop(connection);
    assert!(pending(&root)[0]["repairV1"]["ledgerId"].is_string());
    let recorded = std::fs::read(&file).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    std::fs::remove_dir(&db).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert!(!db.exists());
    assert_eq!(std::fs::read(&file).unwrap(), recorded);
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    std::fs::rename(saved, db).unwrap();
    assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_outage_guard_store_open_cannot_replace_the_saved_ledger() {
    use crate::harness::store::Store;
    use crate::social_state::finish_pending_revocations;
    let (root, context) = admitted("ordinary opener during outage");
    let (db, saved) = obstruct_ledger(&root);
    conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    let rotated = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let recorded = pending(&root);
    std::fs::remove_dir(&db).unwrap();
    for missing in [true, false] {
        if !missing {
            std::fs::write(&db, b"").unwrap();
        }
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let opened = Store::open(&reopened).is_ok();
        let (_, errors) = finish_pending_revocations(&reopened).unwrap();
        assert!(!errors.is_empty(), "ordinary store initialization incorrectly satisfied the old repair");
        assert!(!opened);
        if missing {
            assert!(!db.exists());
        } else {
            assert_eq!(std::fs::metadata(&db).unwrap().len(), 0);
        }
        assert_eq!(pending(&root), recorded);
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), rotated);
    }
    std::fs::remove_file(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert!(Store::open(&context).is_ok());
    assert!(finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), rotated);
}

#[tokio::test]
async fn historical_repair_outage_guard_unrelated_admission_cannot_initialize_a_missing_store() {
    use crate::social_state::{capture_admission, finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_engine::{Script, TurnControl, TurnEngine, TurnPayload, TurnRequest};
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("unrelated admission during outage");
    let removed = "group:31";
    let old = ledger::Recorder::begin(&context, removed, "harness", "mention", "prior", &[], None).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({"pending":[{
        "mode":"mimic", "before":{"allow":{"groups":[31,420042]}}, "after":{"allow":{"groups":[420042]}}
    }]}).to_string()).unwrap();
    let cfg = context.load_config().unwrap();
    assert!(crate::social_state::inbound_admitted(&cfg, GROUP));
    let admission = capture_admission(&context, GROUP).unwrap();
    let request = || TurnRequest {
        key: GROUP.into(), reason: "atMention".into(), inbound: vec![], prompt_refs: vec![],
        cfg: cfg.clone(), control: TurnControl::default_harness(),
        payload: TurnPayload::Reserved2 {
            harness_prompt: "wake".into(), self_identity: None, dispatch_token: None,
            dispatch_deadline: None, dispatch_wake: None, retries_remaining: Some(false),
        },
    };
    let script = Script::answering("done");
    let engine = TurnEngine::new(&context, &cfg, false).unwrap().with_scripted(script.clone());
    let (db, saved) = obstruct_ledger(&root);
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    let recorded = std::fs::read(&file).unwrap();
    std::fs::remove_dir(&db).unwrap();
    let blocked = engine.run_admitted(request(), Some(admission.clone())).await;
    assert!(!db.exists(), "an unrelated admission created a new ledger over an unresolved outage");
    assert!(blocked.turn_id.is_none() && script.seen().is_empty());
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(std::fs::read(&file).unwrap(), recorded);
    std::fs::rename(saved, db).unwrap();
    let allowed = engine.run_admitted(request(), Some(admission)).await;
    assert!(allowed.is_completed() && allowed.turn_id.is_some());
    assert_eq!(script.seen().len(), 1);
    assert!(finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(ledger::read_turn(&context, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(ledger::reset_count(&context, removed).unwrap(), 1);
}

#[test]
fn historical_repair_outage_guard_does_not_adopt_a_replacement_epoch() {
    use crate::social_state::{finish_pending_revocations, live_sessions, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    for had_token in [true, false] {
        let (root, context) = admitted("historical replacement after outage");
        if !had_token {
            mutate_social_state_for(&context, |doc| {
                doc["conversations"][GROUP]["agentToken"] = Value::Null;
                Ok(())
            }).unwrap();
        }
        let file = root.0.join("data").join(PENDING_REVOCATIONS);
        std::fs::write(&file, json!({
            "pending":[{"mode":"simulation","before":{"allow":{"groups":[420042]}},"after":{}}],
            "stops":[{"key":GROUP,"session":"old-session"}]
        }).to_string()).unwrap();
        let (db, saved) = obstruct_ledger(&root);
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), had_token.then_some(OLD_TOKEN));
        let recorded = std::fs::read(&file).unwrap();
        std::fs::remove_dir(&db).unwrap();
        std::fs::rename(saved, db).unwrap();
        let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
        crate::harness::store::seed_session(&context, GROUP, "later", &current);
        let newer = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
            &crate::social_state::generation(&current), &[], None).unwrap();
        ledger::record_held(&context, GROUP, &["later-held".into()]).unwrap();
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let (_, errors) = finish_pending_revocations(&reopened).unwrap();
            assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), current,
                "a retry must not use a replacement credential as the earlier grant");
            assert_eq!(live_sessions(&reopened).unwrap()[GROUP], "later");
            assert_eq!(ledger::read_turn(&reopened, &newer.id).unwrap().unwrap().state, ledger::State::Begun);
            assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["later-held"]);
            assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
            assert!(!errors.is_empty());
            assert_eq!(std::fs::read(&file).unwrap(), recorded);
            assert!(crate::social_state::check_pending_access(&reopened, GROUP).is_err());
        }
    }
}

#[test]
fn historical_repair_legacy_outage_keeps_missing_jsonl_pending_until_evidence_returns() {
    use crate::harness::store::Store;
    use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    let (root, context) = fixture_runtime("unreadable legacy ledger", "fixture-legacy-outage");
    let data = root.0.join("data");
    let db = data.join("conversations.db");
    let legacy = data.join("turn-ledger.jsonl");
    let file = data.join(PENDING_REVOCATIONS);
    std::fs::write(data.join("social-v2.json"),
        json!({"conversations":{GROUP:{"agentToken":OLD_TOKEN}}}).to_string()).unwrap();
    std::fs::write(&file, json!({"pending":[{
        "mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}
    }]}).to_string()).unwrap();
    assert!(!db.exists());
    std::fs::create_dir(&legacy).unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    let recorded = std::fs::read(&file).unwrap();
    std::fs::remove_dir(&legacy).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let opened = Store::open(&reopened).is_ok();
    let (_, errors) = finish_pending_revocations(&reopened).unwrap();
    assert!(!errors.is_empty(), "losing the unreadable legacy ledger cannot prove there was no work");
    assert!(!opened && !db.exists());
    assert_eq!(std::fs::read(&file).unwrap(), recorded);
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));

    let rows = [
        json!({"k":"begun","turn":"earlier","key":GROUP,"backend":"harness","reason":"atMention",
            "epoch":crate::social_state::generation(OLD_TOKEN),"t":1,"inbound":[]}),
        json!({"k":"unknown","turn":"earlier","reason":"send-unresolved","t":2}),
        json!({"k":"held","key":GROUP,"inbound":["earlier-held"],"blockedBy":"earlier","t":3}),
    ];
    std::fs::write(&legacy, rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(ledger::read_turn(&reopened, "earlier").unwrap().unwrap().state, ledger::State::Cancelled);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "earlier-held").unwrap());
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
        assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
        assert!(db.is_file() && !legacy.exists() && pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_legacy_outage_migrates_the_original_pre_v3_store_after_contention() {
    use crate::social_state::{finish_pending_revocations, live_sessions, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    for (version, with_legacy) in [(1, false), (1, true), (2, false), (2, true)] {
        let (root, context) = fixture_runtime("pre-v3 repair", "fixture-pre-v3-outage");
        let data = root.0.join("data");
        let epoch = crate::social_state::generation(OLD_TOKEN);
        std::fs::write(data.join("social-v2.json"),
            json!({"conversations":{GROUP:{"agentToken":OLD_TOKEN}}}).to_string()).unwrap();
        let db = rusqlite::Connection::open(data.join("conversations.db")).unwrap();
        db.execute_batch(include_str!("../tests/fixtures/conversations-v1.sql")).unwrap();
        if version == 2 {
            db.execute_batch("CREATE TABLE tool_runs (
                id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id),
                attempt_id TEXT NOT NULL REFERENCES model_attempts(id), call_id TEXT NOT NULL,
                name TEXT NOT NULL, arguments TEXT NOT NULL, state TEXT NOT NULL,
                begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT,
                UNIQUE(attempt_id,call_id)); PRAGMA user_version=2;").unwrap();
        }
        db.execute("INSERT INTO sessions(id,conversation,generation) VALUES('prior-v1',?1,?2)",
            rusqlite::params![GROUP,epoch]).unwrap();
        if with_legacy {
            let row = json!({"k":"begun","turn":"prior-turn","key":GROUP,"backend":"harness",
                "reason":"atMention","epoch":epoch,"t":1,"inbound":[]});
            std::fs::write(data.join("turn-ledger.jsonl"), format!("{row}\n")).unwrap();
        }
        assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), version);
        assert_eq!(live_sessions(&context).unwrap()[GROUP], "prior-v1");
        std::fs::write(data.join(PENDING_REVOCATIONS), json!({"pending":[{
            "mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}
        }]}).to_string()).unwrap();
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let unavailable = finish_pending_revocations(&context);
        db.execute_batch("ROLLBACK").unwrap();
        drop(db);
        assert!(!unavailable.unwrap().1.is_empty());
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        assert_eq!(live_sessions(&context).unwrap()[GROUP], "prior-v1");
        assert!(!pending(&root).is_empty());
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let (_, errors) = finish_pending_revocations(&reopened).unwrap();
            assert!(errors.is_empty(), "the original legacy database must remain migratable");
            assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
            if with_legacy {
                assert_eq!(ledger::read_turn(&reopened, "prior-turn").unwrap().unwrap().state, ledger::State::Cancelled);
            }
            assert!(!live_sessions(&reopened).unwrap().contains_key(GROUP));
            assert!(pending(&root).is_empty());
        }
    }
}

#[test]
fn historical_repair_intent_interrupted_publication_keeps_the_original_store_required() {
    use crate::social_state::finish_pending_revocations;
    use crate::turn_ledger as ledger;
    for stage in ["dir/sync", "leaf/replace"] {
        let (root, context) = admitted("interrupted selection publication");
        let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
            &crate::social_state::generation(OLD_TOKEN), &[], None).unwrap();
        ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
        let (db, saved) = obstruct_ledger(&root);
        interrupt_selection(&context, stage);
        assert_eq!(pending(&root)[0].get("targets").is_some(), stage == "dir/sync");
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        std::fs::remove_dir(&db).unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let opened = crate::harness::store::Store::open(&reopened).is_ok();
        let (_, errors) = finish_pending_revocations(&reopened).unwrap();
        assert!(!opened && !db.exists(), "{stage} lost the prior ledger requirement");
        assert!(!errors.is_empty() && !pending(&root).is_empty());
        assert!(crate::social_state::check_pending_access(&reopened, GROUP).is_err());
        std::fs::rename(saved, db).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
        assert_eq!(ledger::read_turn(&reopened, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "prior-held").unwrap());
        assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
        assert!(pending(&root).is_empty());
    }
}

// Arm the file failure only after the policy has committed. The first
// pending-file publication must succeed before testing the second.
fn interrupt_selection(context: &RuntimeContext, stage: &'static str) {
    let config = context.config_file().to_owned();
    let prior = crate::social_state::AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner())
        .replace(std::sync::Arc::new(move |path| {
            if path == config {
                crate::guarded_file::STEP_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |step| {
                        if step == stage { Err(std::io::Error::other("selection fixture")) } else { Ok(()) }
                    }));
                });
            }
        }));
    let result = conversation_scope_change(context, GROUP, "remove");
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    *crate::social_state::AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner()) = prior;
    let (status, error) = result.unwrap_err();
    assert_eq!(status, 500);
    assert!(error.contains(crate::social_state::PENDING_REVOCATIONS));
    assert!(error.contains(if stage == "dir/sync" { "uncertain" } else { "not written" }));
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
}

#[test]
fn historical_repair_intent_cannot_adopt_a_replacement_after_failed_selection() {
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("replacement before selection retry");
    let (db, saved) = obstruct_ledger(&root);
    interrupt_selection(&context, "leaf/replace");
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "later", &current);
    let turn = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &crate::social_state::generation(&current), &[], None).unwrap();
    ledger::record_held(&context, GROUP, &["later-held".into()]).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let (_, errors) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), current,
            "an unacknowledged selection adopted the replacement generation");
        assert_eq!(crate::social_state::live_sessions(&reopened).unwrap()[GROUP], "later");
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
        assert_eq!(ledger::read_turn(&reopened, &turn.id).unwrap().unwrap().state, ledger::State::Begun);
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["later-held"]);
        assert!(!errors.is_empty() && !pending(&root).is_empty());
    }
}

fn first_use_intent(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, _) = fixture_runtime(label, "fixture-first-use-intent");
    let mut cfg = file(&root);
    cfg["allow"]["groups"] = json!([420042]);
    cfg["rollout"] = json!({"enabled":true,"rustGroups":[GROUP]});
    std::fs::write(root.0.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.0.join("data/social-v2.json"),
        json!({"conversations":{GROUP:{"agentToken":OLD_TOKEN}}}).to_string()).unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert!(!root.0.join("data/conversations.db").exists());
    (root, context)
}

#[test]
fn historical_repair_intent_distinguishes_first_use_from_a_lost_legacy_source() {
    use crate::social_state::finish_pending_revocations;
    for had_legacy in [false, true] {
        let (root, context) = first_use_intent("legacy intent");
        let legacy = root.0.join("data/turn-ledger.jsonl");
        if had_legacy {
            std::fs::create_dir(&legacy).unwrap();
        }
        interrupt_selection(&context, "leaf/replace");
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        if had_legacy {
            std::fs::remove_dir(&legacy).unwrap();
            assert!(crate::harness::store::Store::open(&reopened).is_err(),
                "losing unreadable legacy evidence after intent publication cannot permit first use");
            assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
            assert!(!root.0.join("data/conversations.db").exists());
            let prior = json!({"k":"begun","turn":"intent-turn","key":GROUP,"backend":"harness",
                "epoch":crate::social_state::generation(OLD_TOKEN),"t":1,"inbound":[]});
            std::fs::write(&legacy, format!("{prior}\n")).unwrap();
        }
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
        if had_legacy {
            assert_eq!(crate::turn_ledger::read_turn(&reopened, "intent-turn").unwrap().unwrap().state,
                crate::turn_ledger::State::Cancelled);
        }
        assert!(pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_intent_before_commit_cannot_authorize_early_rotation() {
    let (root, context) = admitted("uncommitted outage intent");
    let (db, saved) = obstruct_ledger(&root);
    crate::settings::PANIC_BEFORE_COMMIT.with(|flag| flag.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        conversation_scope_change(&context, GROUP, "remove")
    }));
    crate::settings::PANIC_BEFORE_COMMIT.with(|flag| flag.set(false));
    assert!(result.is_err());
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert!(pending(&root)[0].get("targets").is_none());
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        assert!(!pending(&root).is_empty());
    }
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&context).unwrap().1.is_empty());
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_ne!(conversation_token(&context, GROUP).unwrap().unwrap(), OLD_TOKEN);
}

#[test]
fn historical_repair_intent_keeps_a_verified_existing_database_required_after_a_crash() {
    let (root, context) = admitted("prior source lost after save");
    assert!(crash_after_write(&context, || conversation_scope_change(&context, GROUP, "remove")));
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert!(pending(&root)[0].get("targets").is_none());
    let db = root.0.join("data/conversations.db");
    let saved = root.0.join("data/saved.db");
    std::fs::rename(&db, &saved).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert!(crate::harness::store::Store::open(&reopened).is_err(),
        "a verified existing database vanished before repair");
    assert!(!crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert!(!db.exists());
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    std::fs::rename(saved, db).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_intent_rejects_a_header_only_probe_before_enabling_wal() {
    use crate::harness::store::Store;
    let (root, context) = admitted("refuse empty database before WAL");
    let (db, saved) = obstruct_ledger(&root);
    conversation_scope_change(&context, GROUP, "remove").unwrap_err();
    let recorded = pending(&root);
    assert_eq!(recorded[0]["targets"], json!([GROUP]));
    std::fs::remove_dir(&db).unwrap();
    let probe = rusqlite::Connection::open(&db).unwrap();
    probe.execute_batch("CREATE TABLE probe(value); DROP TABLE probe;").unwrap();
    assert_eq!(probe.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    assert_eq!(probe.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get::<_, String>(0)).unwrap(), "delete");
    drop(probe);
    let before = std::fs::read(&db).unwrap();
    assert!(!before.is_empty());
    assert!(Store::open(&context).is_err());
    assert!(!crate::social_state::finish_pending_revocations(&context).unwrap().1.is_empty());
    let probe = rusqlite::Connection::open(&db).unwrap();
    let mode: String = probe.query_row("PRAGMA journal_mode", [], |row| row.get(0)).unwrap();
    drop(probe);
    assert_eq!(mode, "delete", "refusing a replacement database must preserve its journal mode");
    assert!(std::fs::read(&db).unwrap() == before);
    assert_eq!(pending(&root), recorded);
    std::fs::remove_file(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&context).unwrap().1.is_empty());

    let (empty, first) = first_use_intent("ordinary empty database probe");
    let probe = rusqlite::Connection::open(empty.0.join("data/conversations.db")).unwrap();
    probe.execute_batch("CREATE TABLE probe(value); DROP TABLE probe;").unwrap();
    drop(probe);
    assert!(Store::open(&first).is_ok());
}

#[test]
fn historical_repair_unread_social_refuses_a_fresh_change_before_policy_publication() {
    for blocked in [false, true] {
        let (root, context) = admitted("unreadable prior inventory");
        let obstruction = blocked.then(|| obstruct_ledger(&root));
        let social = root.0.join("data/social-v2.json");
        let saved = root.0.join("data/prior-social.json");
        std::fs::rename(&social, &saved).unwrap();
        std::fs::create_dir(&social).unwrap();
        // If the writer ignores the failed read, make the original visible
        // just before the first intent is published. Later reads then succeed.
        let path = social.clone();
        let original = saved.clone();
        crate::guarded_file::STEP_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "leaf/replace" && path.is_dir() && std::fs::read_dir(path.parent().unwrap())?
                    .flatten().any(|entry| entry.file_name().to_string_lossy().starts_with(".access-revocations-pending.json.her-tmp."))
                {
                    std::fs::remove_dir(&path)?;
                    std::fs::rename(&original, &path)?;
                }
                Ok(())
            }));
        });
        let result = conversation_scope_change(&context, GROUP, "remove");
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        if social.is_dir() {
            std::fs::remove_dir(&social).unwrap();
            std::fs::rename(saved, social).unwrap();
        }
        assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP),
            "an unreadable prior inventory must not publish a policy with false empty evidence");
        assert_eq!(result.unwrap_err().0, 503);
        assert!(pending(&root).is_empty());
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        let retry = conversation_scope_change(&context, GROUP, "remove");
        if let Some((db, prior)) = obstruction {
            assert_eq!(retry.unwrap_err().0, 500);
            assert_ne!(conversation_token(&context, GROUP).unwrap().unwrap(), OLD_TOKEN);
            std::fs::remove_dir(&db).unwrap();
            std::fs::rename(prior, db).unwrap();
            assert!(crate::social_state::finish_pending_revocations(&context).unwrap().1.is_empty());
        } else {
            retry.unwrap();
        }
        assert_ne!(conversation_token(&context, GROUP).unwrap().unwrap(), OLD_TOKEN);
        assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 1);
        assert!(pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_unread_social_recovers_the_first_verified_historical_generation() {
    use crate::social_state::{check_pending_access, finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    for social_first in [false, true] {
        let (root, context) = admitted("unreadable historical inventory");
        let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
            &generation(OLD_TOKEN), &[], None).unwrap();
        old.unknown("fixture", "pending").unwrap();
        ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
        let entry = if social_first {
            json!({"mode":"closed-agent","before":{"ownerQQ":71},"after":{"ownerQQ":72}})
        } else {
            json!({"mode":"simulation","before":{"allow":{"groups":[420042]}},"after":{}})
        };
        let file = root.0.join("data").join(PENDING_REVOCATIONS);
        std::fs::write(&file, json!({"pending":[entry],"extra":true}).to_string()).unwrap();
        let (db, prior_db) = obstruct_ledger(&root);
        let social = root.0.join("data/social-v2.json");
        let prior = root.0.join("data/prior-social.json");
        std::fs::rename(&social, &prior).unwrap();
        std::fs::create_dir(&social).unwrap();
        let recover_social = || {
            std::fs::remove_dir(&social).unwrap();
            std::fs::rename(&prior, &social).unwrap();
        };
        let recover_ledger = || {
            std::fs::remove_dir(&db).unwrap();
            std::fs::rename(&prior_db, &db).unwrap();
        };
        for _ in 0..2 {
            assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
            assert!(check_pending_access(&context, GROUP).is_err());
            assert_eq!(pending(&root)[0]["requiresExistingLedger"], true);
        }
        if social_first { recover_social(); } else { recover_ledger(); }
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        if social_first {
            assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
            recover_ledger();
        } else {
            assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
            recover_social();
        }
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let (_, failures) = finish_pending_revocations(&reopened).unwrap();
            assert!(failures.is_empty(), "a failed social read cannot prove that the original token was absent");
            assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
            assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
            assert_eq!(ledger::read_turn(&reopened, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
            assert!(ledger::has_ended_hold(&reopened, GROUP, "prior-held").unwrap());
            assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap(),
                json!({"pending":[],"extra":true}));
        }
    }
}

#[test]
fn historical_repair_unread_social_does_not_bind_an_old_stop_to_a_replacement() {
    use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
    let (root, context) = admitted("unreadable prior owner");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[{"mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}}],
        "stops":[{"key":GROUP,"session":"old-session"}]
    }).to_string()).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    let social = root.0.join("data/social-v2.json");
    let old = root.0.join("data/prior-social.json");
    std::fs::rename(&social, &old).unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    std::fs::rename(old, social).unwrap();
    let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    // The replacement token can predate its first Harness row. An old
    // stop does not identify that token while the original ledger is back.
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty(),
        "an unbound replacement credential was attributed to an older session");
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), current);
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
    crate::harness::store::seed_session(&context, GROUP, "replacement", &current);
    for _ in 0..2 {
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), current);
        assert_eq!(crate::social_state::live_sessions(&context).unwrap()[GROUP], "replacement");
        assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
        assert!(!pending(&root).is_empty() && !stops(&root).is_empty());
    }
}

#[test]
fn historical_repair_unread_social_retries_a_saved_fence_even_after_the_ledger_disappears() {
    use crate::social_state::finish_pending_revocations;
    let (root, context) = admitted("unacknowledged outage with missing ledger");
    let (db, saved) = obstruct_ledger(&root);
    interrupt_selection(&context, "dir/sync");
    let recorded = pending(&root);
    assert_eq!(recorded[0]["targets"], json!([GROUP]));
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    std::fs::remove_dir(&db).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
    let rotated = conversation_token(&reopened, GROUP).unwrap().unwrap();
    assert_ne!(rotated, OLD_TOKEN, "a missing ledger cannot suppress a durable credential fence");
    assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), rotated);
    assert_eq!(pending(&root), recorded);
    assert!(!db.exists());
    std::fs::rename(saved, db).unwrap();
    assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), rotated);
    assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_unread_social_rejects_invalid_token_shapes_before_saving() {
    let (root, context) = admitted("invalid issued token");
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(false);
        Ok(())
    }).unwrap();
    let before = std::fs::read(root.0.join("data/social-v2.json")).unwrap();
    let result = conversation_scope_change(&context, GROUP, "remove");
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP),
        "a malformed current token must not be treated as known absence");
    assert_eq!(result.unwrap_err().0, 503);
    assert_eq!(std::fs::read(root.0.join("data/social-v2.json")).unwrap(), before);
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_unread_social_rejects_malformed_or_unanchored_deferral() {
    let (root, context) = admitted("invalid deferred evidence");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    for marker in [json!(false), json!(null), json!(1), json!("true"), json!(true)] {
        let mut policy = json!({
            "id":"prior","why":"access-revoked","mode":"mimic","targets":[GROUP],
            "before":{"allow":{"groups":[420042]}},"after":{},"deferredEpochsV1":marker
        });
        if marker != true {
            policy["requiresExistingLedger"] = json!(true);
        }
        let raw = json!({"pending":[policy]}).to_string();
        std::fs::write(&file, &raw).unwrap();
        assert!(crate::social_state::finish_pending_revocations(&context).is_err(),
            "unverified social evidence needs a valid deferral and a ledger requirement");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);
        assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
        assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
    }
}

#[test]
fn historical_repair_unread_social_retries_the_first_verifiable_epoch_publication() {
    use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
    let (root, context) = admitted("deferred epoch publication");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({"pending":[
        {"mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}}
    ]}).to_string()).unwrap();
    let (db, saved) = obstruct_ledger(&root);
    let social = root.0.join("data/social-v2.json");
    let old = root.0.join("data/prior-social.json");
    std::fs::rename(&social, &old).unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    let recorded = std::fs::read(&file).unwrap();
    assert!(pending(&root)[0].get("observedEpochsV1").is_none(),
        "unread social evidence cannot publish a null epoch");
    std::fs::rename(old, social).unwrap();
    crate::guarded_file::STEP_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|stage| {
            if stage == "leaf/replace" { Err(std::io::Error::other("epoch write fixture")) } else { Ok(()) }
        }));
    });
    let result = finish_pending_revocations(&context);
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert!(result.is_err());
    assert_eq!(std::fs::read(&file).unwrap(), recorded);
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(pending(&root)[0]["observedEpochsV1"][GROUP], generation(OLD_TOKEN));
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
    let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), current);
    assert_eq!(pending(&root)[0]["observedEpochsV1"][GROUP], generation(OLD_TOKEN));
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
}

#[test]
fn historical_repair_unread_social_after_publication_preserves_the_verified_fresh_fence() {
    let (root, context) = admitted("outage after policy publication");
    let (db, saved) = obstruct_ledger(&root);
    let config = context.config_file().to_owned();
    let social = root.0.join("data/social-v2.json");
    let old = root.0.join("data/prior-social.json");
    let path = social.clone();
    let destination = old.clone();
    let previous = crate::social_state::AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner())
        .replace(std::sync::Arc::new(move |current| {
            if current == config {
                std::fs::rename(&path, &destination).unwrap();
            }
        }));
    let result = conversation_scope_change(&context, GROUP, "remove");
    *crate::social_state::AFTER_ACCESS_WRITE.lock().unwrap_or_else(|p| p.into_inner()) = previous;
    assert_eq!(result.unwrap_err().0, 500);
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert_eq!(pending(&root)[0]["targets"], json!([GROUP]));
    std::fs::rename(old, social).unwrap();
    std::fs::remove_dir(&db).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert!(!crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
    let current = conversation_token(&reopened, GROUP).unwrap().unwrap();
    assert_ne!(current, OLD_TOKEN, "a post-commit read error discarded the verified fresh fence");
    assert!(!db.exists() && !pending(&root).is_empty());
    std::fs::rename(saved, db).unwrap();
    assert!(crate::social_state::finish_pending_revocations(&reopened).unwrap().1.is_empty());
    assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), current);
    assert_eq!(crate::turn_ledger::reset_count(&reopened, GROUP).unwrap(), 1);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_checked_target_retries_a_malformed_token_without_repeating_valid_siblings() {
    use crate::social_state::{check_pending_access, finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("malformed selected credential");
    let sibling = "group:31";
    let absent = "group:32";
    let sibling_token = ensure_or_rotate_agent_token(&context, sibling, false).unwrap();
    let old = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &generation(OLD_TOKEN), &[], None).unwrap();
    old.unknown("fixture", "pending").unwrap();
    ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({"pending":[{
        "mode":"mimic","before":{"allow":{"groups":[420042,31,32]}},"after":{}
    }]}).to_string()).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(false);
        doc["conversations"][absent] = json!({"agentToken":null});
        Ok(())
    }).unwrap();
    let mut rotated = None;
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert!(check_pending_access(&reopened, GROUP).is_err());
        assert_eq!(reopened.read_social_state().unwrap()["conversations"][GROUP]["agentToken"], false);
        let current = conversation_token(&reopened, sibling).unwrap().unwrap();
        assert_ne!(current, sibling_token);
        assert_eq!(rotated.get_or_insert_with(|| current.clone()), &current);
        assert_eq!(ledger::reset_count(&reopened, sibling).unwrap(), 1);
        assert_eq!(ledger::reset_count(&reopened, absent).unwrap(), 1);
        assert!(conversation_token(&reopened, absent).unwrap().is_none());
    }
    let premature = ledger::reset_count(&context, GROUP).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(OLD_TOKEN);
        Ok(())
    }).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN,
            "a malformed selected credential was frozen as absent and its repair was lost");
        assert_eq!(premature, 0);
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 1);
        assert_eq!(ledger::read_turn(&reopened, &old.id).unwrap().unwrap().state, ledger::State::Cancelled);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "prior-held").unwrap());
        assert_eq!(ledger::reset_count(&reopened, sibling).unwrap(), 1);
        assert_eq!(conversation_token(&reopened, sibling).unwrap(), rotated);
        assert_eq!(ledger::reset_count(&reopened, absent).unwrap(), 1);
        assert!(conversation_token(&reopened, absent).unwrap().is_none());
        assert!(pending(&root).is_empty());
    }
}

#[test]
fn historical_repair_checked_target_does_not_adopt_a_replacement_after_a_bad_token() {
    use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("malformed credential followed by replacement");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[{"mode":"mimic","before":{"allow":{"groups":[420042]}},"after":{}}],
        "stops":[{"key":GROUP, "session":"old-session"}]
    }).to_string()).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(false);
        Ok(())
    }).unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "replacement", &current);
    let newer = ledger::Recorder::begin(&context, GROUP, "harness", "mention",
        &generation(&current), &[], None).unwrap();
    ledger::record_held(&context, GROUP, &["replacement-held".into()]).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty(),
            "a conflicting replacement cannot complete the unresolved earlier repair");
        assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), current);
        assert_eq!(ledger::read_turn(&reopened, &newer.id).unwrap().unwrap().state, ledger::State::Begun);
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["replacement-held"]);
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
        assert!(!pending(&root).is_empty() && !stops(&root).is_empty());
    }
}

#[test]
fn historical_repair_checked_target_rejects_invalid_deferred_selections_without_rewriting() {
    use crate::social_state::{check_pending_access, finish_pending_revocations, PENDING_REVOCATIONS};
    let (root, context) = admitted("invalid deferred selection");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    let social = root.0.join("data/social-v2.json");
    let prior = root.0.join("data/prior-social.json");
    std::fs::rename(&social, &prior).unwrap();
    for malformed in [json!([GROUP, false]), json!([GROUP,"group:031"]), json!([GROUP,GROUP])] {
        let raw = json!({"pending":[{
            "id":"prior","mode":"mimic","why":"access-revoked",
            "before":{"allow":{"groups":[420042]}},"after":{},
            "targets":malformed,"requiresExistingLedger":true,"deferredEpochsV1":true
        }]}).to_string();
        std::fs::write(&file, &raw).unwrap();
        let admission = check_pending_access(&context, "group:32");
        let repair = finish_pending_revocations(&context);
        assert!(std::fs::read_to_string(&file).unwrap() == raw,
            "an invalid deferred selection must not be silently rewritten");
        assert!(admission.is_err() && repair.is_err());
        assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), 0);
    }
    std::fs::rename(prior, social).unwrap();
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
}

#[test]
fn historical_repair_broad_policy_waits_for_the_malformed_target_and_keeps_admissions_fenced() {
    use crate::social_state::{access_admission, finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    let (root, context) = admitted("broad removal with malformed target");
    let sibling = "group:31";
    let retained = "group:32";
    let unlisted = "group:33";
    let sibling_token = ensure_or_rotate_agent_token(&context, sibling, false).unwrap();
    for (key, event) in [(GROUP, "unverified"), (sibling, "verified"), (retained, "kept"), (unlisted, "held-only")] {
        ledger::record_held(&context, key, &[event.into()]).unwrap();
    }
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(false);
        Ok(())
    }).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(&file, json!({
        "pending":[{"id":"broad","mode":"mimic","before":{"allowAllWhenEmpty":true},
            "after":{"allow":{"groups":[32]}}}],
        "stops":[{"key":GROUP,"session":"old-session"}]
    }).to_string()).unwrap();
    let mut rotated = None;
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert_eq!(pending(&root).len(), 1);
        assert_eq!(stops(&root).len(), 1);
        for key in [GROUP, sibling, unlisted] {
            assert!(access_admission(&reopened, key).is_err());
        }
        assert!(access_admission(&reopened, retained).is_ok());
        let current = conversation_token(&reopened, sibling).unwrap().unwrap();
        assert_ne!(current, sibling_token);
        assert_eq!(rotated.get_or_insert_with(|| current.clone()), &current);
        assert!(ledger::has_ended_hold(&reopened, sibling, "verified").unwrap());
        assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["unverified"],
            "the policy-wide reset ended a hold before its selected credential was verified");
        assert!(!ledger::has_ended_hold(&reopened, GROUP, "unverified").unwrap());
        assert_eq!(ledger::held_events_of(&reopened, unlisted).unwrap(), ["held-only"]);
        assert_eq!(ledger::held_events_of(&reopened, retained).unwrap(), ["kept"]);
        assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
        assert_eq!(ledger::reset_count(&reopened, unlisted).unwrap(), 0);
        assert_eq!(ledger::reset_count(&reopened, sibling).unwrap(), 1);
    }
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["agentToken"] = json!(OLD_TOKEN);
        Ok(())
    }).unwrap();
    for _ in 0..2 {
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
        assert!(pending(&root).is_empty() && stops(&root).is_empty());
        assert_ne!(conversation_token(&reopened, GROUP).unwrap().unwrap(), OLD_TOKEN);
        assert_eq!(conversation_token(&reopened, sibling).unwrap(), rotated);
        assert!(ledger::has_ended_hold(&reopened, GROUP, "unverified").unwrap());
        assert!(ledger::has_ended_hold(&reopened, unlisted, "held-only").unwrap());
        assert_eq!(ledger::held_events_of(&reopened, retained).unwrap(), ["kept"]);
        for (key, expected) in [(GROUP, 2), (sibling, 2), (unlisted, 1), (retained, 0)] {
            assert_eq!(ledger::reset_count(&reopened, key).unwrap(), expected);
        }
    }
}

#[test]
fn historical_repair_broad_policy_never_adopts_a_later_hold_for_a_delayed_key() {
    use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;
    for replace in [false, true] {
        let (root, context) = admitted("late hold outside the broad cutoff");
        ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
        mutate_social_state_for(&context, |doc| {
            doc["conversations"][GROUP]["agentToken"] = json!(false);
            Ok(())
        }).unwrap();
        let file = root.0.join("data").join(PENDING_REVOCATIONS);
        std::fs::write(&file, json!({
            "pending":[{"mode":"mimic","before":{"allowAllWhenEmpty":true},"after":{}}],
            "stops":[{"key":GROUP,"session":"old-session"}]
        }).to_string()).unwrap();
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        let original = pending(&root)[0]["repairV1"]["policyHolds"].clone();
        assert_eq!(original[0][1], "prior-held");
        let token = if replace {
            let current = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
            crate::harness::store::seed_session(&context, GROUP, "replacement", &current);
            current
        } else {
            mutate_social_state_for(&context, |doc| {
                doc["conversations"][GROUP]["agentToken"] = json!(OLD_TOKEN);
                Ok(())
            }).unwrap();
            OLD_TOKEN.to_owned()
        };
        // Insert independent work directly, bypassing the ordinary admission guard.
        ledger::record_held(&context, GROUP, &["later-held".into()]).unwrap();
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert!(!finish_pending_revocations(&reopened).unwrap().1.is_empty(),
                "a delayed target adopted work outside the original policy selection");
            assert_eq!(pending(&root)[0]["repairV1"]["policyHolds"], original);
            assert!(!pending(&root)[0]["repairV1"].to_string().contains("later-held"));
            assert_eq!(ledger::held_events_of(&reopened, GROUP).unwrap(), ["prior-held","later-held"]);
            assert!(!ledger::has_ended_hold(&reopened, GROUP, "later-held").unwrap());
            assert_eq!(ledger::reset_count(&reopened, GROUP).unwrap(), 0);
            assert_eq!(conversation_token(&reopened, GROUP).unwrap().unwrap(), token);
        }
        if !replace {
            ledger::record_ended_hold(&context, GROUP, &["later-held".into()]).unwrap();
            assert!(finish_pending_revocations(&context).unwrap().1.is_empty());
            assert!(ledger::has_ended_hold(&context, GROUP, "prior-held").unwrap());
            assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 2);
            assert!(pending(&root).is_empty() && stops(&root).is_empty());
        }
    }
}

#[test]
fn historical_repair_a12_joint_first_chatonly_service_list_incomplete_selection() {
    use crate::social_state::{access_admission, finish_pending_revocations, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let sibling = "group:420043";
    let delayed = "group:420044";
    let excluded = "group:420045";
    let (root, context) = admitted("a12 joint first chatonly service list");
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let cfg_path = root.0.join("config/config.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    cfg["allow"] = json!({"groups": [], "private": []});
    cfg["allowAllWhenEmpty"] = json!(true);
    cfg["rollout"] = json!({"enabled": true, "rustGroups": [GROUP]});
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();

    mutate_social_state_for(&context, |doc| {
        doc["conversations"][sibling] = json!({"agentToken": "old-sibling-token-abcdefghij", "bootstrapSent": true});
        doc["conversations"][delayed] = json!({"agentToken": 12345});
        Ok(())
    })
    .unwrap();
    ledger::record_held(&context, sibling, &["sibling-held".into()]).unwrap();
    ledger::record_held(&context, excluded, &["excluded-held".into()]).unwrap();

    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "mode": "chatonly",
                "before": {"allowAllWhenEmpty": true, "allow": {"groups": [], "private": []}},
                "after": {"allowAllWhenEmpty": true, "allow": {"groups": [], "private": []}, "rollout": {"rustGroups": [GROUP]}},
                "targets": [sibling, delayed]
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    // First attempt: malformed delayed target keeps selection incomplete; verified sibling commits,
    // recordless excluded key stays blocked, and no *policy reset commits yet.
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    assert_eq!(pending(&root)[0]["repairV1"]["selectionComplete"], json!(false));
    assert_eq!(ledger::reset_count(&context, sibling).unwrap(), 1);
    assert!(ledger::has_ended_hold(&context, sibling, "sibling-held").unwrap());
    assert_eq!(ledger::reset_count(&context, excluded).unwrap(), 0);
    assert!(
        !ledger::read_resets(&context)
            .unwrap()
            .iter()
            .any(|r| r.key == "*policy"),
        "policy-wide reset must wait until selection completes"
    );
    assert!(access_admission(&context, excluded).is_err());

    // Inject a later hold for the delayed key before repairing its malformed credential.
    ledger::record_held(&context, delayed, &["later-delayed-held".into()]).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][delayed] = json!({"agentToken": "old-delayed-token-abcdefghij"});
        Ok(())
    })
    .unwrap();
    assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
    assert!(
        !pending(&root)[0]["repairV1"].to_string().contains("later-delayed-held"),
        "old pending policy must never absorb a later hold"
    );
    assert!(!ledger::has_ended_hold(&context, delayed, "later-delayed-held").unwrap());

    ledger::record_ended_hold(&context, delayed, &["later-delayed-held".into()]).unwrap();
    assert!(finish_pending_revocations(&context).unwrap().1.is_empty());
    assert!(pending(&root).is_empty());
    assert!(ledger::has_ended_hold(&context, excluded, "excluded-held").unwrap());
    let policy_resets_after_first = ledger::read_resets(&context)
        .unwrap()
        .into_iter()
        .filter(|r| r.key == "*policy")
        .count();
    assert_eq!(policy_resets_after_first, 1);

    // Subsequent individual service removal (grants unchanged) targets only GROUP with no broad reset.
    let (status, _) = withdraw_service(&context);
    assert_eq!(status, 200);
    let policy_resets_after_second = ledger::read_resets(&context)
        .unwrap()
        .into_iter()
        .filter(|r| r.key == "*policy")
        .count();
    assert_eq!(
        policy_resets_after_second, policy_resets_after_first,
        "later individual service removal must not create a broad policy reset"
    );
}

#[test]
fn t192_duplicate_pending_ids_refuse_access_changes() {
    let (root, context) = admitted("t192 duplicate ids");
    let record = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let config = root.0.join("config/config.json");
    // Two entries share the id "same": the first selects nothing, the second selects `GROUP` for its token rotation.
    let text = json!({"pending": [
        {"id": "same", "mode": "reserved2", "before": {}, "after": {}},
        {"id": "same", "mode": "reserved2", "before": {"allow": {"groups": [420042]}}, "after": {"allow": {"groups": []}},
         "targets": [GROUP]}
    ]})
    .to_string();
    std::fs::write(&record, &text).unwrap();
    let before = std::fs::read(&config).unwrap();
    let error = conversation_scope_change(&context, "group:420043", "admit").unwrap_err();
    assert_eq!(error.0, 503, "{error:?}");
    assert_eq!(std::fs::read(&config).unwrap(), before, "nothing is written");
    assert_eq!(std::fs::read_to_string(&record).unwrap(), text, "the record is kept for repair");
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN), "nothing is revoked");
    assert!(
        crate::social_state::finish_pending_revocations(&context).is_err(),
        "console start reports it"
    );
}

#[test]
fn t192_a_noncanonical_target_refuses_access_changes() {
    let (root, context) = admitted("t192 noncanonical target");
    let record = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let config = root.0.join("config/config.json");
    // A hand-edited target with a trailing space names no conversation the token lookup finds.
    let text = json!({"pending": [{
        "id": "one", "mode": "closed-agent", "before": {"ownerQQ": 8808}, "after": {"ownerQQ": 8809},
        "targets": ["group:420046 "]
    }]})
    .to_string();
    std::fs::write(&record, &text).unwrap();
    mutate_social_state_for(&context, |state| {
        state["conversations"]["group:420046"] = json!({"agentToken": "old-noncanon-token-abcdefghij", "bootstrapSent": true});
        Ok(())
    })
    .unwrap();
    let before = std::fs::read(&config).unwrap();
    let error = conversation_scope_change(&context, "group:420043", "admit").unwrap_err();
    assert_eq!(error.0, 503, "{error:?}");
    assert_eq!(std::fs::read(&config).unwrap(), before, "nothing is written");
    assert_eq!(std::fs::read_to_string(&record).unwrap(), text, "the record is kept for repair");
    assert_eq!(
        conversation_token(&context, "group:420046").unwrap().as_deref(),
        Some("old-noncanon-token-abcdefghij"),
        "nothing is revoked"
    );
}

#[test]
fn t198_console_background_maintenance_finishes_pending_revocation() {
    let (root, context) = admitted("t198 maintenance");
    let handle = spawn_pending_revocation_maintenance(
        context.clone(),
        std::time::Duration::from_millis(20),
    );
    // Simulate a crashed CLI access change while the console is already running.
    let mut cfg = file(&root);
    cfg["allow"]["groups"] = json!([]);
    std::fs::write(
        root.0.join("config/config.json"),
        serde_json::to_vec_pretty(&cfg).unwrap(),
    )
    .unwrap();
    let record = root
        .0
        .join("data")
        .join(crate::social_state::PENDING_REVOCATIONS);
    std::fs::write(
        &record,
        json!({
            "pending": [{
                "id": "revoke-t198-bg",
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !pending(&root).is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(handle);
    assert!(
        pending(&root).is_empty(),
        "background maintenance must clear pending revocations without restarting console"
    );
    assert_ne!(
        conversation_token(&context, GROUP).unwrap().as_deref(),
        Some(OLD_TOKEN),
        "background maintenance must rotate the revoked conversation token"
    );
}

#[test]
fn historical_repair_a12_joint_busy_ledger_cancel_rotation_clears_init_state() {
    use crate::social_state::{finish_pending_revocations, generation, revoke_if_current_for_repair};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("busy ledger cancel rotation");
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "test"});
        Ok(())
    })
    .unwrap();
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    assert!(pending(&root)[0].get("pendingLedgerV1").is_none());

    // Rotation while priorInventoryV1 is pending clears init state atomically and skips wake repair.
    let rotated = revoke_if_current_for_repair(&context, GROUP, OLD_TOKEN, Some(&old_turn.id))
        .unwrap()
        .unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let during = crate::conversation_state::read_document(&context).unwrap();
    let conv_during = &during["conversations"][GROUP];
    assert_eq!(conv_during["bootstrapSent"], json!(false), "{conv_during}");
    assert!(conv_during.get("engineHandover").is_none(), "{conv_during}");
    assert!(conv_during.get("pendingWakeRepair").is_none(), "{conv_during}");
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_eq!(
        ledger::read_turn(&context, &old_turn.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), rotated);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(false), "{conv}");
    assert!(conv.get("engineHandover").is_none(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_none(), "{conv}");
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_post_freeze_cancel_rotation_clears_init_state() {
    use crate::social_state::{
        finish_pending_revocations, generation, revoke_if_current_for_repair, PENDING_REVOCATIONS,
    };
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("post freeze cancel rotation");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "post-freeze"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    // Legacy pre-upgrade repairV1 format (no turnOrder field).
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": ledger::mint_id("access-"),
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(OLD_TOKEN),
                            "turns": inv.turns,
                            "holds": inv.holds,
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let rotated = revoke_if_current_for_repair(&context, GROUP, OLD_TOKEN, Some(&old_turn.id))
        .unwrap()
        .unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let during = crate::conversation_state::read_document(&context).unwrap();
    let conv_during = &during["conversations"][GROUP];
    assert_eq!(conv_during["bootstrapSent"], json!(false), "{conv_during}");
    assert!(conv_during.get("engineHandover").is_none(), "{conv_during}");
    assert!(conv_during.get("pendingWakeRepair").is_none(), "{conv_during}");

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), rotated);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(false), "{conv}");
    assert!(conv.get("engineHandover").is_none(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_none(), "{conv}");
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_post_freeze_double_rotation_preserves_replacement_init() {
    use crate::social_state::{
        finish_pending_revocations, generation, revoke_if_current_for_repair, PENDING_REVOCATIONS,
    };
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("post freeze double rotation");
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    let op = ledger::mint_id("access-");
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": op,
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(OLD_TOKEN),
                            "turns": inv.turns,
                            "holds": inv.holds,
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let t2 = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    t2.end("completed", "done").unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "replacement"});
        Ok(())
    })
    .unwrap();
    // Frozen repairV1 targets E1, so cancelling replacement E2 -> E3 must preserve init state and wake repair.
    let e3 = revoke_if_current_for_repair(&context, GROUP, &e2, Some(&t2.id))
        .unwrap()
        .unwrap();
    assert_ne!(e2, e3);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), e3);
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");

    // Restored duty with originalEpoch intersected to None also preserves replacement E2 -> E3.
    let (root, context) = admitted("restore duty none preserves replacement");
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    let op = ledger::mint_id("access-");
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let t2 = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "restored-replacement"});
        Ok(())
    })
    .unwrap();
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": &op,
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(&e2),
                            "turns": [],
                            "holds": [],
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "restoreAccessV1": {
                "binding": ledger::mint_id("restore-"),
                "destinationLedger": inv.ledger,
                "source": {"inventory": inv, "epochs": {}},
                "duties": {
                    (op.clone()): {
                        "operation": &op,
                        "ledgerId": inv.ledger,
                        "keys": {
                            (GROUP): {
                                "originalEpoch": null,
                                "turns": [],
                                "holds": [],
                                "affinity": {"incarnation": null, "row": null}
                            }
                        },
                        "policyHolds": null,
                        "selectionComplete": true
                    }
                }
            },
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let e3 = revoke_if_current_for_repair(&context, GROUP, &e2, Some(&t2.id))
        .unwrap()
        .unwrap();
    assert_ne!(e2, e3);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_recovery_rotate_if_epoch_clears_revoked_init_state() {
    use crate::social_state::{
        finish_pending_revocations, generation, rotate_if_epoch_for_repair, PENDING_REVOCATIONS,
    };
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("recovery rotate_if_epoch clears init");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "recovery"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": ledger::mint_id("access-"),
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(OLD_TOKEN),
                            "turns": inv.turns,
                            "holds": inv.holds,
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    rotate_if_epoch_for_repair(&context, GROUP, &[generation(OLD_TOKEN)], &old_turn.id).unwrap();
    let rotated = conversation_token(&context, GROUP).unwrap().unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let during = crate::conversation_state::read_document(&context).unwrap();
    let conv_during = &during["conversations"][GROUP];
    assert_eq!(conv_during["bootstrapSent"], json!(false), "{conv_during}");
    assert!(conv_during.get("engineHandover").is_none(), "{conv_during}");
    assert!(conv_during.get("pendingWakeRepair").is_none(), "{conv_during}");

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), rotated);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_post_freeze_incomplete_inventory_does_not_retire_replacement() {
    use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("post freeze incomplete inventory");
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": ledger::mint_id("access-"),
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(OLD_TOKEN),
                            "turns": inv.turns,
                            "holds": inv.holds,
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        Ok(())
    })
    .unwrap();
    crate::harness::store::seed_session(&context, GROUP, "replacement", &e2);
    mutate_social_state_for(&context, |doc| {
        doc["conversations"]["group:420043"] = json!({"agentToken": 12345});
        Ok(())
    })
    .unwrap();

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "incomplete session inventory must fail repair");
    let social = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(social["conversations"][GROUP]["bootstrapSent"], json!(true));

    // Repair the sibling credential and retry: live replacement session must still stay intact.
    mutate_social_state_for(&context, |doc| {
        doc["conversations"].as_object_mut().unwrap().remove("group:420043");
        Ok(())
    })
    .unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let social = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(social["conversations"][GROUP]["bootstrapSent"], json!(true));
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), e2);
}

#[test]
fn historical_repair_a12_joint_revoke_preserves_wake_repair_when_not_pending() {
    use crate::social_state::{generation, revoke_if_current_for_repair, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("revoke preserves wake repair");
    let other = "group:420043";
    let other_token = "other-pending-token-abcdefghij";
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][other] = json!({
            "agentToken": other_token,
            "bootstrapSent": true,
            "engineHandover": {"reason": "keep"}
        });
        Ok(())
    })
    .unwrap();
    let turn = ledger::Recorder::begin(
        &context,
        other,
        "harness",
        "mention",
        &generation(other_token),
        &[],
        None,
    )
    .unwrap();
    // Unrelated pending revocation on GROUP must not affect wake repair on other.
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP]
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    let rotated = revoke_if_current_for_repair(&context, other, other_token, Some(&turn.id))
        .unwrap()
        .unwrap();
    assert_ne!(rotated, other_token);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][other];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");

    // Legacy entry missing mode must not clear unrelated conversation init state.
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}}
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let rotated2 = revoke_if_current_for_repair(&context, other, &rotated, Some(&turn.id))
        .unwrap()
        .unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][other];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");

    // Corrupt pending file must fail closed without rotating or clearing unrelated conversation state.
    std::fs::write(&file, "{not-json").unwrap();
    assert!(revoke_if_current_for_repair(&context, other, &rotated2, Some(&turn.id)).is_err());
    assert_eq!(conversation_token(&context, other).unwrap().as_deref(), Some(rotated2.as_str()));
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][other];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_ensure_or_rotate_clears_revoked_init_state() {
    use crate::social_state::{generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("ensure_or_rotate clears revoked init");
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "cancel-with-reason"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "repairV1": {
                    "operation": ledger::mint_id("access-"),
                    "ledgerId": inv.ledger,
                    "keys": {
                        (GROUP): {
                            "originalEpoch": generation(OLD_TOKEN),
                            "turns": inv.turns,
                            "holds": inv.holds,
                            "affinity": {"incarnation": null, "row": null}
                        }
                    },
                    "policyHolds": null,
                    "selectionComplete": true
                }
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    let rotated = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    assert_ne!(rotated, OLD_TOKEN);
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(false), "{conv}");
    assert!(conv.get("engineHandover").is_none(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_observed_epochs_does_not_clear_init_state() {
    use crate::social_state::{generation, revoke_if_current_for_repair, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("observedEpochsV1 preserves init state");
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "replacement"});
        Ok(())
    })
    .unwrap();
    let t2 = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "requiresExistingLedger": true,
                "observedEpochsV1": {GROUP: generation(&e2)}
            }],
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    let _e3 = revoke_if_current_for_repair(&context, GROUP, &e2, Some(&t2.id))
        .unwrap()
        .unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_restore_source_epochs_clears_revoked_init_state() {
    use crate::social_state::{generation, rotate_if_epoch_for_repair, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("restore source epochs clears init");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "restored"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP]
            }],
            "restoreAccessV1": {
                "binding": ledger::mint_id("restore-"),
                "destinationLedger": inv.ledger,
                "source": {"inventory": inv, "epochs": {GROUP: generation(OLD_TOKEN)}},
                "duties": {}
            },
            "stops": []
        })
        .to_string(),
    )
    .unwrap();

    rotate_if_epoch_for_repair(&context, GROUP, &[generation(OLD_TOKEN)], &old_turn.id).unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(false), "{conv}");
    assert!(conv.get("engineHandover").is_none(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_none(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_restore_source_observed_epochs_checks_epoch_match() {
    use crate::social_state::{generation, revoke_if_current_for_repair, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    // Positive: matching restored observedEpochsV1 clears init state and skips wake repair.
    let (root, context) = admitted("restore observedEpochsV1 matches");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "restored"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "requiresExistingLedger": true,
                "observedEpochsV1": {GROUP: generation(OLD_TOKEN)}
            }],
            "restoreAccessV1": {
                "binding": ledger::mint_id("restore-"),
                "destinationLedger": inv.ledger,
                "source": {"inventory": inv, "epochs": {GROUP: generation(OLD_TOKEN)}},
                "duties": {}
            },
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let _ = revoke_if_current_for_repair(&context, GROUP, OLD_TOKEN, Some(&old_turn.id)).unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(false), "{conv}");
    assert!(conv.get("engineHandover").is_none(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_none(), "{conv}");

    // Negative: mismatched restored observedEpochsV1 preserves init state and sets pendingWakeRepair.
    let (root, context) = admitted("restore observedEpochsV1 mismatches");
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let t2 = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "replacement"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [420042]}},
                "after": {"allow": {"groups": []}},
                "targets": [GROUP],
                "requiresExistingLedger": true,
                "observedEpochsV1": {GROUP: generation(OLD_TOKEN)}
            }],
            "restoreAccessV1": {
                "binding": ledger::mint_id("restore-"),
                "destinationLedger": inv.ledger,
                "source": {"inventory": inv, "epochs": {GROUP: generation(&e2)}},
                "duties": {}
            },
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let _ = revoke_if_current_for_repair(&context, GROUP, &e2, Some(&t2.id)).unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");

    // Negative: key absent from restored observedEpochsV1 must preserve replacement init state.
    let (root, context) = admitted("restore observedEpochsV1 missing key");
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let t2 = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    mutate_social_state_for(&context, |doc| {
        doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
        doc["conversations"][GROUP]["engineHandover"] = json!({"reason": "replacement"});
        Ok(())
    })
    .unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let other_epoch = generation(OLD_TOKEN);
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    std::fs::write(
        &file,
        json!({
            "pending": [{
                "id": ledger::mint_id("revoke-"),
                "why": "access-revoked",
                "mode": "reserved2",
                "before": {"allow": {"groups": [111, 420042]}},
                "after": {"allow": {"groups": []}},
                "targets": ["group:111"],
                "requiresExistingLedger": true,
                "observedEpochsV1": {"group:111": other_epoch}
            }],
            "restoreAccessV1": {
                "binding": ledger::mint_id("restore-"),
                "destinationLedger": inv.ledger,
                "source": {
                    "inventory": inv,
                    "epochs": {"group:111": other_epoch, GROUP: generation(&e2)}
                },
                "duties": {}
            },
            "stops": []
        })
        .to_string(),
    )
    .unwrap();
    let _ = revoke_if_current_for_repair(&context, GROUP, &e2, Some(&t2.id)).unwrap();
    let social = crate::conversation_state::read_document(&context).unwrap();
    let conv = &social["conversations"][GROUP];
    assert_eq!(conv["bootstrapSent"], json!(true), "{conv}");
    assert!(conv.get("engineHandover").is_some(), "{conv}");
    assert!(conv.get("pendingWakeRepair").is_some(), "{conv}");
}

#[test]
fn historical_repair_a12_joint_busy_ledger_pause_unknown_epoch_update_allows_repair() {
    use crate::social_state::{finish_pending_revocations, generation};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("busy ledger pause_unknown epoch update");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);

    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    old_turn.epoch(&generation(&e2)).unwrap();
    old_turn.unknown("send-unresolved", "fixture").unwrap();

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        ledger::read_turn(&context, &old_turn.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    let social = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(social["conversations"][GROUP]["bootstrapSent"], json!(false));
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_allows_preexisting_hold_but_blocks_later_hold() {
    use crate::social_state::{finish_pending_revocations, generation, revoke};
    use crate::turn_ledger as ledger;

    // Positive: hold recorded before removal must not block cancel-rotation repair.
    let (root, context) = admitted("busy ledger preexisting hold");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    let rotated = revoke(&context, GROUP, OLD_TOKEN).unwrap().unwrap();
    assert!(!rotated.is_empty());
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(ledger::has_ended_hold(&context, GROUP, "prior-held").unwrap());
    assert_eq!(
        ledger::read_turn(&context, &old_turn.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert!(pending(&root).is_empty());

    // Negative: later hold recorded after removal must conflict and stay un-ended.
    let (root, context) = admitted("busy ledger preexisting plus later hold");
    ledger::record_held(&context, GROUP, &["prior-held".into()]).unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);
    let _rotated = revoke(&context, GROUP, OLD_TOKEN).unwrap().unwrap();
    ledger::record_held(&context, GROUP, &["later-held".into()]).unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "later hold after rotation must conflict");
    assert!(!ledger::has_ended_hold(&context, GROUP, "later-held").unwrap());
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_second_outage_preserves_prior_inventory() {
    use crate::social_state::{finish_pending_revocations, generation, revoke};
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("busy ledger second outage");
    let old_turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(OLD_TOKEN),
        &[],
        None,
    )
    .unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    let rotated = revoke(&context, GROUP, OLD_TOKEN).unwrap().unwrap();
    assert!(!rotated.is_empty());
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);

    let (db, saved) = obstruct_ledger(&root);
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "{failures:?}");
    assert!(
        pending(&root)[0].get("priorInventoryV1").is_some(),
        "second outage must keep priorInventoryV1: {}",
        pending(&root)[0]
    );
    assert!(pending(&root)[0].get("observedEpochsV1").is_none());

    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(
        ledger::read_turn(&context, &old_turn.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_double_rotated_terminal_turn_conflicts() {
    use crate::social_state::{finish_pending_revocations, generation};
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger double rotated terminal");
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let turn = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&e2),
        &[],
        None,
    )
    .unwrap();
    turn.end("completed", "done").unwrap();
    let e3 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    assert_ne!(e2, e3);
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "double-rotated terminal turn must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), e3);
    assert!(!pending(&root).is_empty());

    // Missing turn_order in priorInventoryV1 must fail closed on prior_rotated.
    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger missing turn_order");
    let file = root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["pending"][0]["priorInventoryV1"].as_object_mut().unwrap().remove("turn_order");
    std::fs::write(&file, record.to_string()).unwrap();
    let e2 = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "missing turn_order must fail closed on rotation");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), e2);
}

#[test]
fn historical_repair_a12_joint_retired_mode_migration_with_v7_memory_db() {
    use crate::social_state::set_mode;

    let (root, context) = admitted("retired mode migration v7 memory");
    let cfg = context.load_config().unwrap();
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    drop(store);
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved"}"#).unwrap();

    // With no pending revocations, migrating off retired reserved mode must succeed even with v7+ memory.db.
    let reply = set_mode(&context, "mimic", None, Some(&json!({"retired": true}))).unwrap();
    assert_eq!(reply["mode"], "mimic");
    assert!(std::fs::read_to_string(root.0.join("data/mode.json")).unwrap().contains("mimic"));

    // With a pending revocation present under retired mode, set_mode must still fail closed with 503.
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved"}"#).unwrap();
    std::fs::write(
        root.0.join("data").join(crate::social_state::PENDING_REVOCATIONS),
        json!({"pending": [{
            "id": crate::turn_ledger::mint_id("revoke-"),
            "why": "access-revoked",
            "mode": "mimic",
            "before": {"allow": {"groups": [420042]}},
            "after": {"allow": {"groups": []}}
        }]})
        .to_string(),
    )
    .unwrap();
    let err = set_mode(&context, "mimic", None, Some(&json!({"retired": true}))).unwrap_err();
    assert_eq!(err.http_status(), 503, "{err:?}");
    assert!(std::fs::read_to_string(root.0.join("data/mode.json")).unwrap().contains("reserved"));
}

fn begin_busy_ledger_prior_inventory(label: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = admitted(label);
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);
    (root, context)
}

#[test]
fn historical_repair_a12_joint_busy_ledger_session_only_conflicts() {
    use crate::social_state::finish_pending_revocations;
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger session only");
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "replacement", &replacement);
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "replacement session must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), replacement);
    assert_eq!(
        crate::social_state::live_sessions(&context).unwrap()[GROUP],
        "replacement"
    );
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_open_turn_only_conflicts() {
    use crate::social_state::{finish_pending_revocations, generation};
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger open turn only");
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let newer = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&replacement),
        &[],
        None,
    )
    .unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "open replacement turn must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), replacement);
    assert_eq!(
        ledger::read_turn(&context, &newer.id).unwrap().unwrap().state,
        ledger::State::Begun
    );
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_terminal_turn_only_conflicts() {
    use crate::social_state::{finish_pending_revocations, generation};
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger terminal turn only");
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    let newer = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        &generation(&replacement),
        &[],
        None,
    )
    .unwrap();
    newer.end("completed", "done").unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "terminal replacement turn must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), replacement);
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_held_only_conflicts() {
    use crate::social_state::finish_pending_revocations;
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger held only");
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    ledger::record_held(&context, GROUP, &["late-held".into()]).unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "held input after rotation must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert_eq!(conversation_token(&context, GROUP).unwrap().unwrap(), replacement);
    assert_eq!(ledger::held_events_of(&context, GROUP).unwrap(), ["late-held"]);
    assert!(!ledger::has_ended_hold(&context, GROUP, "late-held").unwrap());
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_null_current_conflicts() {
    use crate::social_state::finish_pending_revocations;
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger null current");
    mutate_social_state_for(&context, |doc| {
        doc["conversations"].as_object_mut().unwrap().remove(GROUP);
        Ok(())
    })
    .unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "deleted conversation after priorInventoryV1 must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_restore_rotated_prior_conflicts() {
    use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    let (root, context) = begin_busy_ledger_prior_inventory("busy ledger restore rotated");
    let file = root.0.join("data").join(PENDING_REVOCATIONS);
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let inv = ledger::access::inventory(&context, false).unwrap();
    let rotated_token = "rotated-restore-token-abcdefghij";
    let rotated_epoch = generation(rotated_token);
    record["restoreAccessV1"] = json!({
        "binding": ledger::mint_id("restore-"),
        "destinationLedger": inv.ledger,
        "source": {
            "inventory": inv,
            "epochs": {GROUP: rotated_epoch},
        },
        "duties": {}
    });
    std::fs::write(&file, record.to_string()).unwrap();
    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(!failures.is_empty(), "restore with rotated priorInventoryV1 epoch must conflict");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert!(!pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_busy_ledger_unchanged_token_allows_older_paused_turn() {
    use crate::social_state::finish_pending_revocations;
    use crate::turn_ledger as ledger;

    let (root, context) = admitted("busy ledger unchanged token paused turn");
    let paused = ledger::Recorder::begin(
        &context,
        GROUP,
        "harness",
        "mention",
        "older-synthetic-epoch",
        &[],
        None,
    )
    .unwrap();
    paused.unknown("send-unresolved", "fixture").unwrap();
    let writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(conversation_scope_change(&context, GROUP, "remove").unwrap_err().0, 500);
    assert!(pending(&root)[0].get("priorInventoryV1").is_some());
    writer.execute_batch("ROLLBACK").unwrap();
    drop(writer);

    let (_, failures) = finish_pending_revocations(&context).unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_eq!(
        ledger::read_turn(&context, &paused.id).unwrap().unwrap().state,
        ledger::State::Cancelled
    );
    assert_ne!(conversation_token(&context, GROUP).unwrap().unwrap(), OLD_TOKEN);
    assert!(pending(&root).is_empty());
}

#[test]
fn historical_repair_a12_joint_mimic_allow_all_when_empty_does_not_reactivate_unadmitted_scope() {
    let (root, context) = admitted("mimic affinity allow all when empty");
    let other = "group:420043";
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
    let cfg_path = root.0.join("config/config.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    cfg["allow"] = json!({"groups": [420042], "private": []});
    cfg["allowAllWhenEmpty"] = json!(true);
    cfg.as_object_mut().unwrap().remove("rollout");
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
    let cfg = context.load_config().unwrap();
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    store.mark_scopes_revoking(&[other]).unwrap();
    assert_eq!(store.current_admission_generation(other).unwrap(), None);
    drop(store);

    let (status, reply) = admin_request(
        &context,
        "POST",
        "/api/whitelist",
        Some(&json!({"allow": {"groups": []}, "confirm": true})),
    );
    assert_eq!(status, 200, "{reply}");
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    assert_eq!(
        store.current_admission_generation(other).unwrap(),
        None,
        "un-admitted Mimic scope must stay revoking when allow.groups empties under allowAllWhenEmpty"
    );
}

#[test]
fn historical_repair_a12_joint_set_mode_and_reset_respect_pending_revocations() {
    use crate::social_state::{
        clear_history, reset_all_v2, reset_conversation, reset_stopped_sessions, set_mode,
    };
    use crate::turn_ledger as ledger;

    // With SQLite completely unlocked and a conflicting pending revocation, every mutator must refuse.
    let (root, context) = begin_busy_ledger_prior_inventory("set mode and reset conflict pending");
    let replacement = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
    crate::harness::store::seed_session(&context, GROUP, "replacement", &replacement);
    assert!(!pending(&root).is_empty());

    let err = set_mode(&context, "chatonly", None, None).unwrap_err();
    assert_eq!(err.http_status(), 503, "{err:?}");
    let err = reset_conversation(&context, GROUP).unwrap_err();
    assert_eq!(err.http_status(), 503, "{err:?}");
    let err = clear_history(&context, GROUP).unwrap_err();
    assert_eq!(err.http_status(), 503, "{err:?}");
    let err = reset_all_v2(&context).unwrap_err();
    assert_eq!(err.http_status(), 503, "{err:?}");
    let err = reset_stopped_sessions(&context).unwrap_err();
    assert!(err.contains("pending access repair"), "{err}");

    let mode_text = std::fs::read_to_string(root.0.join("data/mode.json")).unwrap();
    assert!(mode_text.contains("reserved2"), "{mode_text}");
    assert_eq!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(replacement.as_str()));
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 0);
    assert!(!pending(&root).is_empty());

    // Completable pending revocation is drained cleanly by reset_all_v2.
    let (root, context) = begin_busy_ledger_prior_inventory("global reset drains pending");
    reset_all_v2(&context).unwrap();
    assert!(pending(&root).is_empty());
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 2);

    // Completable pending revocation is drained cleanly by set_mode.
    let (root, context) = begin_busy_ledger_prior_inventory("set mode drains pending");
    set_mode(&context, "chatonly", None, None).unwrap();
    assert!(pending(&root).is_empty());
    let mode_text = std::fs::read_to_string(root.0.join("data/mode.json")).unwrap();
    assert!(mode_text.contains("chatonly"), "{mode_text}");
    assert_eq!(ledger::reset_count(&context, GROUP).unwrap(), 1);
    assert_ne!(conversation_token(&context, GROUP).unwrap().as_deref(), Some(OLD_TOKEN));
}

#[test]
fn historical_repair_a12_joint_restored_conflict_rotation_keeps_init_state() {
    use crate::social_state::{
        finish_pending_revocations, generation, revoke_if_current_for_repair, PENDING_REVOCATIONS,
    };
    use crate::turn_ledger as ledger;

    for api in ["ensure", "revoke"] {
        for case in [
            "replacement",
            "conflicting-turn",
            "missing-proof",
            "missing-inventory",
            "matching",
        ] {
            let (root, context) = admitted(&format!("restored conflict {api} {case}"));
            mutate_social_state_for(&context, |doc| {
                doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
                doc["conversations"][GROUP]["engineHandover"] = json!({"at": 1});
                Ok(())
            })
            .unwrap();
            let inv = ledger::access::inventory(&context, false).unwrap();
            let mut source_inv = serde_json::to_value(&inv).unwrap();
            let source_inventory = match case {
                "missing-inventory" => Value::Null,
                "conflicting-turn" => {
                    source_inv["turns"].as_array_mut().unwrap().push(json!([
                        GROUP,
                        ledger::mint_id("turn-"),
                        generation("different-fixture-token")
                    ]));
                    source_inv
                }
                _ => source_inv,
            };
            let source_live = match case {
                "matching" | "conflicting-turn" => json!({
                    (GROUP): {
                        "epoch": generation(OLD_TOKEN),
                        "session": "old-session"
                    }
                }),
                _ => json!({}),
            };
            let stops = if case == "missing-inventory" {
                json!([])
            } else {
                json!([{"key": GROUP, "session": "old-session"}])
            };
            let file = root.0.join("data").join(PENDING_REVOCATIONS);
            std::fs::write(
                &file,
                json!({
                    "pending": [{
                        "id": ledger::mint_id("revoke-"),
                        "why": "access-revoked",
                        "mode": "reserved2",
                        "before": {"allow": {"groups": [420042]}},
                        "after": {"allow": {"groups": []}},
                        "targets": [GROUP],
                        "repairV1": {
                            "operation": ledger::mint_id("access-"),
                            "ledgerId": inv.ledger,
                            "keys": {},
                            "policyHolds": null,
                            "selectionComplete": false
                        }
                    }],
                    "stops": stops,
                    "restoreAccessV1": {
                        "binding": ledger::mint_id("restore-"),
                        "destinationLedger": inv.ledger,
                        "source": {
                            "inventory": source_inventory,
                            "epochs": {(GROUP): generation(OLD_TOKEN)},
                            "live": source_live
                        },
                        "duties": {}
                    }
                })
                .to_string(),
            )
            .unwrap();

            let rotated = match api {
                "ensure" => ensure_or_rotate_agent_token(&context, GROUP, true).unwrap(),
                _ => revoke_if_current_for_repair(&context, GROUP, OLD_TOKEN, Some("turn-a12"))
                    .unwrap()
                    .unwrap(),
            };
            assert_ne!(rotated, OLD_TOKEN);
            let doc = crate::conversation_state::read_document(&context).unwrap();
            let conv = &doc["conversations"][GROUP];
            let matched = case == "matching";
            assert_eq!(
                conv["bootstrapSent"],
                json!(!matched),
                "api={api} case={case} conv={conv}"
            );
            assert_eq!(
                conv.get("engineHandover").is_some(),
                !matched,
                "api={api} case={case} conv={conv}"
            );
            if matched {
                assert!(conv.get("pendingWakeRepair").is_none(), "{conv}");
            }

            let (_, failures) = finish_pending_revocations(&context).unwrap();
            assert_eq!(
                failures.is_empty(),
                matched,
                "api={api} case={case} failures={failures:?}"
            );
            assert_eq!(pending(&root).is_empty(), matched, "api={api} case={case}");
        }
    }
}

#[test]
fn historical_repair_a12_joint_restored_incomplete_unlisted_rotation_clears_init_state() {
    use crate::social_state::{
        finish_pending_revocations, generation, rotate_if_epoch_for_repair, PENDING_REVOCATIONS,
    };
    use crate::turn_ledger as ledger;

    for api in ["rotate_if_epoch", "ensure_or_rotate"] {
        let (root, context) = admitted(&format!("restored incomplete unlisted {api}"));
        let old_turn = ledger::Recorder::begin(
            &context,
            GROUP,
            "harness",
            "mention",
            &generation(OLD_TOKEN),
            &[],
            None,
        )
        .unwrap();
        mutate_social_state_for(&context, |doc| {
            doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
            doc["conversations"][GROUP]["engineHandover"] = json!({"at": 1});
            Ok(())
        })
        .unwrap();
        let inv = ledger::access::inventory(&context, false).unwrap();
        let file = root.0.join("data").join(PENDING_REVOCATIONS);
        std::fs::write(
            &file,
            json!({
                "pending": [{
                    "id": ledger::mint_id("revoke-"),
                    "why": "access-revoked",
                    "mode": "reserved2",
                    "before": {"allow": {"groups": [420042]}},
                    "after": {"allow": {"groups": []}},
                    "targets": [],
                    "repairV1": {
                        "operation": ledger::mint_id("access-"),
                        "ledgerId": inv.ledger,
                        "keys": {},
                        "policyHolds": null,
                        "selectionComplete": false
                    }
                }],
                "stops": [],
                "restoreAccessV1": {
                    "binding": ledger::mint_id("restore-"),
                    "destinationLedger": inv.ledger,
                    "source": {
                        "inventory": inv,
                        "epochs": {(GROUP): generation(OLD_TOKEN)},
                        "live": {}
                    },
                    "duties": {}
                }
            })
            .to_string(),
        )
        .unwrap();

        match api {
            "rotate_if_epoch" => {
                rotate_if_epoch_for_repair(&context, GROUP, &[generation(OLD_TOKEN)], &old_turn.id)
                    .unwrap();
            }
            _ => {
                ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
            }
        }
        let rotated = conversation_token(&context, GROUP).unwrap().unwrap();
        assert_ne!(rotated, OLD_TOKEN);
        let doc = crate::conversation_state::read_document(&context).unwrap();
        let conv = &doc["conversations"][GROUP];
        assert_eq!(conv["bootstrapSent"], json!(false), "api={api} conv={conv}");
        assert!(conv.get("engineHandover").is_none(), "api={api} conv={conv}");
        assert!(conv.get("pendingWakeRepair").is_none(), "api={api} conv={conv}");

        let (_, failures) = finish_pending_revocations(&context).unwrap();
        assert!(failures.is_empty(), "api={api} failures={failures:?}");
        assert!(pending(&root).is_empty(), "api={api}");
    }
}

#[test]
fn historical_repair_a12_joint_restored_legacy_missing_mode_rotation_clears_init_state() {
    use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
    use crate::turn_ledger as ledger;

    for has_inventory in [true, false] {
        let (root, context) = admitted(&format!(
            "restored legacy missing mode has_inventory={has_inventory}"
        ));
        let older_turn = ledger::Recorder::begin(
            &context,
            GROUP,
            "harness",
            "mention",
            &generation("older-epoch-fixture-token"),
            &[],
            None,
        )
        .unwrap();
        older_turn.unknown("send-unresolved", "fixture").unwrap();
        mutate_social_state_for(&context, |doc| {
            doc["conversations"][GROUP]["bootstrapSent"] = json!(true);
            doc["conversations"][GROUP]["engineHandover"] = json!({"at": 1});
            Ok(())
        })
        .unwrap();
        let inv = ledger::access::inventory(&context, false).unwrap();
        let source_inventory = if has_inventory {
            serde_json::to_value(&inv).unwrap()
        } else {
            Value::Null
        };
        let file = root.0.join("data").join(PENDING_REVOCATIONS);
        std::fs::write(
            &file,
            json!({
                "pending": [{
                    "before": {"allow": {"groups": [420042]}},
                    "after": {"allow": {"groups": []}},
                    "targets": []
                }],
                "stops": [],
                "restoreAccessV1": {
                    "binding": ledger::mint_id("restore-"),
                    "destinationLedger": inv.ledger,
                    "source": {
                        "inventory": source_inventory,
                        "epochs": {(GROUP): generation(OLD_TOKEN)},
                        "live": {}
                    },
                    "duties": {}
                }
            })
            .to_string(),
        )
        .unwrap();

        let rotated = ensure_or_rotate_agent_token(&context, GROUP, true).unwrap();
        assert_ne!(rotated, OLD_TOKEN);
        let doc = crate::conversation_state::read_document(&context).unwrap();
        let conv = &doc["conversations"][GROUP];
        assert_eq!(
            conv["bootstrapSent"],
            json!(!has_inventory),
            "has_inventory={has_inventory} conv={conv}"
        );
        assert_eq!(
            conv.get("engineHandover").is_some(),
            !has_inventory,
            "has_inventory={has_inventory} conv={conv}"
        );

        let (_, failures) = finish_pending_revocations(&context).unwrap();
        assert_eq!(
            failures.is_empty(),
            has_inventory,
            "has_inventory={has_inventory} failures={failures:?}"
        );
        assert_eq!(pending(&root).is_empty(), has_inventory);
    }
}
