// Ticket 24 console tests: access changes act immediately, audit and safe undo.
use super::*;

const GROUP: &str = "group:420042";

fn seeded(label: &str, token: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = seeded_without_session(label, token);
    crate::harness::store::seed_session(&context, GROUP, "old-session", "old-group-token-abcdefghij");
    (root, context)
}

fn seeded_without_session(label: &str, token: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, _) = fixture_runtime(label, token);
    let mut config: Value = serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap()).unwrap();
    config["allow"]["groups"] = json!([420042]);
    std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({"conversations": {GROUP: {"agentToken": "old-group-token-abcdefghij", "bootstrapSent": true, "unread": [], "recentMessages": [],
            "wakeConfig": {"mode": "diving", "infinite": true, "confirmedAt": 1, "triggers": {"atMention": true}}}}})
        .to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root.0).unwrap();
    (root, context)
}

fn group_token(context: &RuntimeContext) -> Option<String> {
    conversation_token(context, GROUP).unwrap()
}

fn audit_entries(context: &RuntimeContext) -> Vec<Value> {
    let (status, recent) = admin_request(context, "GET", "/api/audit/recent?limit=50", None);
    assert_eq!(status, 200, "{recent}");
    recent["entries"].as_array().cloned().unwrap_or_default()
}

#[test]
fn ticket24_whitelist_revocation_is_immediate_and_undo_grants_only_a_new_epoch() {
    let (root, context) = seeded("票据24 revoke undo", "fixture-ticket24-revoke-token-abcdefghij");
    let open_turn = crate::turn_ledger::Recorder::begin(&context, GROUP, "dsh", "atMention", "epoch", &[], None).unwrap();
    let old = "old-group-token-abcdefghij";
    assert_eq!(admin_request(&context, "POST", "/api/authorize/read", Some(&json!({"key": GROUP, "token": old}))).0, 200);

    // Revoke: the response comes back only after the old epoch is gone.
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": []}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["allow"]["groups"], json!([]));
    let rotated = group_token(&context).expect("the record keeps a fresh token");
    assert_ne!(rotated, old, "revocation must rotate the conversation token");
    assert_eq!(context.read_social_state().unwrap()["conversations"][GROUP]["bootstrapSent"], false);
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "the active session must be retired");
    let resets = crate::turn_ledger::read_resets(&context).unwrap();
    assert!(resets.iter().any(|r| r.key == GROUP && r.why.as_deref() == Some("access-revoked")), "{resets:?}");
    let turns = crate::turn_ledger::read_turns(&context).unwrap();
    let turn = turns.iter().find(|t| t.id == open_turn.id).unwrap();
    assert_eq!(turn.state, crate::turn_ledger::State::Cancelled);
    assert_eq!(turn.outcome_reason, "access-revoked");
    let (status, reply) = admin_request(&context, "POST", "/api/authorize/read", Some(&json!({"key": GROUP, "token": old})));
    assert_eq!((status, reply["error"].as_str()), (403, Some("agent token 无效")));

    // Undo restores the configuration and grants access again, under the new epoch only.
    let entries = audit_entries(&context);
    let revoke = entries.iter().find(|e| e["path"] == "/api/whitelist").expect("whitelist audited");
    assert_eq!(revoke["ok"], true);
    assert_eq!(revoke["version"], 2);
    assert_eq!(revoke["files"], json!([]));
    assert_eq!(revoke["settingsChanges"][0]["key"], "allow.groups");
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": revoke["id"], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let config = context.load_config().unwrap();
    assert!(
        crate::social_state::inbound_admitted(&config, GROUP),
        "undo must restore the allow list"
    );
    assert_eq!(group_token(&context).as_deref(), Some(rotated.as_str()), "undo must not bring back the old token");
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "undo must not bring back the old session");
    let (status, _) = admin_request(&context, "POST", "/api/authorize/read", Some(&json!({"key": GROUP, "token": old})));
    assert_eq!(status, 403, "the revoked token stays revoked after undo");
    let (status, _) = admin_request(&context, "POST", "/api/authorize/read", Some(&json!({"key": GROUP, "token": rotated})));
    assert_eq!(status, 200);
    let turns = crate::turn_ledger::read_turns(&context).unwrap();
    assert_eq!(turns.iter().find(|t| t.id == open_turn.id).unwrap().state, crate::turn_ledger::State::Cancelled, "a cancelled turn is not revived");

    // The undo is itself audited, and the revocation can no longer be undone over it.
    let entries = audit_entries(&context);
    assert_eq!(entries[0]["path"], "/api/audit/undo");
    assert_eq!(entries[0]["files"], json!([]));
    assert_eq!(entries[0]["settingsChanges"][0]["key"], "allow.groups");
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": revoke["id"], "confirm": true})));
    assert_eq!(status, 409, "{reply}");
    // Undoing the undo is an ordinary access change: it revokes again, with a newer epoch.
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entries[0]["id"], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["revoked"], json!([GROUP]));
    let third = group_token(&context).unwrap();
    assert_ne!(third, rotated);
    drop(root);
}

#[test]
fn ticket24_closed_agent_owner_change_retires_every_session_and_rotates_tokens() {
    let (root, context) = seeded("票据24 owner change", "fixture-ticket24-owner-token-abcdefghij");
    let owner_key = "private:7001";
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    let mut state = context.read_social_state().unwrap();
    state["conversations"][owner_key] = json!({"agentToken": "old-owner-token-abcdefghij", "bootstrapSent": true});
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
    crate::harness::store::seed_session(&context, owner_key, "owner-session", "old-owner-token-abcdefghij");
    std::fs::write(root.0.join("data/sessions.json"), b"{damaged").unwrap();
    std::fs::create_dir_all(root.0.join("data/locks/sessions.lock")).unwrap();
    // Owner A -> B -> A between two ticks of the live process.
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"ownerQQ": "10001", "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["ownerQQ"], 10001);
    let (status, _) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"ownerQQ": 7001, "confirm": true})));
    assert_eq!(status, 200);
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().get(owner_key), None);
    assert_ne!(group_token(&context).as_deref(), Some("old-group-token-abcdefghij"));
    assert_eq!(std::fs::read(root.0.join("data/sessions.json")).unwrap(), b"{damaged");
    let token = conversation_token(&context, owner_key).unwrap().unwrap();
    assert_ne!(token, "old-owner-token-abcdefghij", "the owner session's epoch must end even when the owner comes back");
    assert!(crate::turn_ledger::reset_count(&context, owner_key).unwrap() >= 1);
    drop(root);
}

#[test]
fn ticket24_audit_records_admin_actions_and_refusals_without_request_secrets() {
    let (root, context) = seeded("票据24 audit trail", "fixture-ticket24-audit-token-abcdefghij");
    let replacement = "fixture-ticket24-replacement-token-0123";
    let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&json!({"token": replacement})));
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/wake", Some(&json!({"key": "group:abc"})));
    assert_eq!(status, 400, "{reply}");
    let (status, _) = admin_request(&context, "POST", "/api/socialV2/wake", Some(&json!({"key": GROUP})));
    assert_eq!(status, 200);
    let (status, _) = admin_request(&context, "POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 200);
    let entries = audit_entries(&context);
    let summary: Vec<(String, u64, bool)> = entries
        .iter()
        .map(|e| (e["path"].as_str().unwrap().to_string(), e["status"].as_u64().unwrap(), e["ok"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("/api/socialV2/reset".to_string(), 200, true),
            ("/api/socialV2/wake".to_string(), 200, true),
            ("/api/socialV2/wake".to_string(), 400, false),
            ("/api/console/token".to_string(), 200, true),
        ]
    );
    assert_eq!(entries[1]["key"], GROUP);
    assert_eq!(entries[2]["error"], crate::social_state::KEY_FORMAT_ERROR);
    let log = std::fs::read_to_string(root.0.join("data/audit/audit.jsonl")).unwrap();
    assert!(!log.contains(replacement), "the audit log must not carry the new console token");
    assert!(audit_blob_texts(&root).iter().all(|b| !b.contains(replacement)), "an audit blob carries the new console token");
    // The token change keeps a blob of the previous configuration: it must not carry the previous
    // (manual) console token either.
    let blobs = audit_blob_texts(&root);
    assert!(!blobs.is_empty(), "the token change keeps a blob of the previous config");
    assert!(!log.contains("fixture-ticket24-audit-token-abcdefghij"));
    assert!(blobs.iter().all(|b| !b.contains("fixture-ticket24-audit-token-abcdefghij")), "an audit blob carries the previous manual console token");
    drop(root);
}

#[test]
fn ticket24_audit_and_access_routes_refuse_agents_and_missing_credentials() {
    let token = "fixture-ticket24-agent-token-abcdefghij";
    let (_root, context) = seeded("票据24 agent refusal", token);
    let (port, server) = start_http_fixture(context, 6);
    for (method, path, body) in [
        ("GET", "/api/audit/recent", None),
        ("POST", "/api/audit/undo", Some("{\"id\":\"x\"}")),
        ("POST", "/api/whitelist", Some("{}")),
        ("POST", "/api/console/token", Some("{}")),
        ("POST", "/api/socialV2/reset", Some("{}")),
    ] {
        let (status, reply) = http_json_with_agent(port, method, path, token, Some("old-group-token-abcdefghij"), body);
        assert_eq!((status, reply["error"].as_str()), (403, Some("此操作仅开放给控制台访问")), "{method} {path}");
    }
    assert_eq!(http_status_without_token(port, "/api/audit/recent"), 401);
    server.join().unwrap();
}

// ── review fixes (ticket 24 fix round) ───────────────────────────────────────────────────────────

fn audit_blob_texts(root: &FixtureRoot) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() { walk(&path, out) } else { out.push(std::fs::read_to_string(&path).unwrap_or_default()) }
        }
    }
    let mut out = Vec::new();
    walk(&root.0.join("data/audit/blobs"), &mut out);
    out
}

fn raw_config(root: &FixtureRoot) -> Value {
    serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap()).unwrap()
}

/// One request with an explicit console token through `serve_request` (the TCP path).
fn request_with_token(context: &RuntimeContext, token: &str, method: &str, path: &str) -> (u16, Value) {
    let port = 3999;
    let headers = HashMap::from([
        ("x-console-token".to_string(), token.to_string()),
        ("host".to_string(), format!("127.0.0.1:{port}")),
        ("content-type".to_string(), "application/json".to_string()),
    ]);
    let req = Request {
        method: method.to_string(),
        path: path.to_string(),
        query: HashMap::new(),
        headers,
        body: if method == "GET" { String::new() } else { "{\"triggerProbability\":0.25}".to_string() },
        body_too_large: false,
    };
    let cfg = context.load_config().unwrap_or_else(|_| json!({}));
    let response = serve_request(&req, &cfg, context, port);
    (response.status, serde_json::from_str(&response.body).unwrap_or(Value::Null))
}

/// S1: the generated console token is the hex of 24 bytes from the entropy source, nothing else.
#[test]
fn ticket24_generated_console_token_is_the_hex_of_os_entropy() {
    let mut fill = |bytes: &mut [u8]| {
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(1);
        }
        Ok(())
    };
    let token = crate::console_auth::generate_console_token_from(&mut fill).unwrap();
    let expected: String =
        (0..24u8).map(|i| format!("{:02x}", i.wrapping_mul(7).wrapping_add(1))).collect();
    assert_eq!(token, expected, "the token must be exactly the entropy bytes (not time or pid)");
    assert!(
        crate::console_auth::generate_console_token_from(&mut |_: &mut [u8]| {
            Err("no entropy".to_string())
        })
        .is_err(),
        "no entropy, no token"
    );
    let (a, b) = (
        crate::console_auth::generate_console_token().unwrap(),
        crate::console_auth::generate_console_token().unwrap(),
    );
    assert_ne!(a, b);
    for token in [&a, &b] {
        assert_eq!(token.len(), 48);
        assert!(token.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)), "{token}");
    }
}

/// S4: a conversation with no records anywhere (allowed, first turn not bound yet) still loses
/// its epoch on revocation, and an undo does not bring the old epoch back.
#[test]
fn ticket24_revoking_a_conversation_without_records_ends_its_epoch() {
    let (root, context) = seeded("票据24 revoke no records", "fixture-ticket24-norecord-token-abcdefghij");
    let fresh = "group:420099";
    let mut config = raw_config(&root);
    config["allow"]["groups"] = json!([420042, 420099]);
    std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let before = crate::turn_ledger::reset_count(&context, fresh).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let after = crate::turn_ledger::reset_count(&context, fresh).unwrap();
    assert!(after > before, "a queued job of {fresh} would still run: no reset record");
    let revoke = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/whitelist").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": revoke["id"], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert!(crate::social_state::inbound_admitted(&context.load_config().unwrap(), fresh));
    assert_eq!(crate::turn_ledger::reset_count(&context, fresh).unwrap(), after, "the undo grants a new epoch only");
    // Allow-all: a conversation never listed and without records anywhere is still reached when
    // the policy narrows (Codex 6).
    let unknown = "group:420088";
    // #154: the allow list is a stored setting once the console changed it, so it is emptied through the settings route.
    let (status, reply) =
        admin_request(&context, "POST", "/api/settings/set", Some(&json!({"setting": "allow.groups", "value": [], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let mut config = raw_config(&root);
    config["allowAllWhenEmpty"] = json!(true);
    std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    assert!(crate::social_state::access_allowed(
        &context.load_config().unwrap(),
        crate::config::Mode::Mimic,
        unknown
    ));
    let before = crate::turn_ledger::reset_count(&context, unknown).unwrap();
    let kept_before = crate::turn_ledger::reset_count(&context, GROUP).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert!(!crate::social_state::access_allowed(
        &context.load_config().unwrap(),
        crate::config::Mode::Mimic,
        unknown
    ));
    assert!(crate::turn_ledger::reset_count(&context, unknown).unwrap() > before, "a queued job of {unknown} (allow-all, no records) would survive the narrowing");
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP).unwrap(), kept_before, "a conversation that stays allowed keeps its queued work");
    drop(root);
}

/// S4: a key known only from an open ledger turn (chat's first turn before its session binds) is
/// revoked when the allow-all policy narrows.
#[test]
fn ticket24_revocation_reaches_a_key_known_only_from_an_open_ledger_turn() {
    let (root, context) = seeded("票据24 revoke ledger only", "fixture-ticket24-ledgeronly-token-abcdefghij");
    let only_turn = "group:420077";
    let mut config = raw_config(&root);
    config["allow"]["groups"] = json!([]);
    config["allowAllWhenEmpty"] = json!(true);
    std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    let turn = crate::turn_ledger::Recorder::begin(&context, only_turn, "dsh", "chat", "epoch", &[], None).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let resets = crate::turn_ledger::read_resets(&context).unwrap();
    assert!(resets.iter().any(|r| r.key == only_turn), "no reset record for {only_turn}: {resets:?}");
    let turns = crate::turn_ledger::read_turns(&context).unwrap();
    assert_eq!(turns.iter().find(|t| t.id == turn.id).unwrap().state, crate::turn_ledger::State::Cancelled, "its open turn must be cancelled");
    drop(root);
}

/// A damaged inventory must be reported while the bridge still rotates the token.
#[test]
fn ticket24_a_failed_revocation_is_reported_and_still_rotates_what_it_can() {
    let (root, context) = seeded("票据24 revoke failure", "fixture-ticket24-failure-token-abcdefghij");
    let db = root.0.join("data/conversations.db");
    let saved = root.0.join("data/saved.db");
    std::fs::rename(&db, &saved).unwrap();
    std::fs::create_dir(&db).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": []}, "confirm": true})));
    assert_ne!(status, 200, "a revocation without its ledger record must not answer success: {reply}");
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap_or("").contains(GROUP), "{reply}");
    assert_ne!(group_token(&context).as_deref(), Some("old-group-token-abcdefghij"), "the token must still be rotated");
    assert!(crate::social_state::live_sessions(&context).is_err());
    std::fs::remove_dir(&db).unwrap();
    std::fs::rename(saved, db).unwrap();
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(GROUP), None, "the session must still be retired");
    drop(root);
}

/// S5: the interaction gate is taken before the configuration changes; if it cannot be taken
/// nothing is written.
#[test]
fn ticket24_whitelist_refuses_without_the_interaction_gate_and_writes_nothing() {
    let (root, context) = seeded("票据24 gate busy", "fixture-ticket24-gatebusy-token-abcdefghij");
    let before = std::fs::read(root.0.join("config/config.json")).unwrap();
    let held = crate::closed_agent::lock(&context).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": []}, "confirm": true})));
    drop(held);
    assert_eq!(status, 503, "{reply}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before, "nothing may be written");
    assert_eq!(group_token(&context).as_deref(), Some("old-group-token-abcdefghij"));
    drop(root);
}

/// S5: an undo whose restored configuration cannot be loaded is refused before anything is written
/// (its access reconciliation could not run).
#[test]
fn ticket24_undo_refuses_a_backup_the_runtime_cannot_load() {
    let (root, context) = seeded("票据24 undo invalid", "fixture-ticket24-undoinvalid-token-abcdefghij");
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"initialPromptMaxChars": 4500})));
    assert_eq!(status, 200, "{reply}");
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/socialV2/config").unwrap();
    let backup = entry["files"][0]["backup"].as_str().unwrap().to_string();
    std::fs::write(root.0.join("data").join(&backup), "[]").unwrap();
    let current = std::fs::read(root.0.join("config/config.json")).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    assert_ne!(status, 200, "{reply}");
    assert_eq!(reply["ok"], false);
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), current, "nothing may be written");
    drop(root);
}

/// S6: the console token write and the undo take the social-state gate: a held gate refuses them
/// and nothing is written.
#[test]
fn ticket24_token_and_undo_wait_for_the_config_gate() {
    let (root, context) = seeded("票据24 config gate", "fixture-ticket24-configgate-token-abcdefghij");
    let (status, _) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042, 420043]}, "confirm": true})));
    assert_eq!(status, 200);
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/whitelist").unwrap();
    let current = std::fs::read(root.0.join("config/config.json")).unwrap();
    let held = acquire_social_state_gate(&context).unwrap();
    let (token_status, token_reply) =
        admin_request(&context, "POST", "/api/console/token", Some(&json!({"token": "fixture-aaaaaaaaaaaaaaaaaaaaaaaa"})));
    let (undo_status, undo_reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    drop(held);
    assert_eq!(token_status, 503, "{token_reply}");
    assert_eq!(undo_status, 503, "{undo_reply}");
    assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), current, "nothing may be written while the gate is held");
    assert!(!root.0.join("data/console-token").exists());
    drop(root);
}

/// S6: if the token file cannot be written, the configuration keeps the token the operator has.
#[test]
fn ticket24_token_change_is_not_half_written_when_the_token_file_fails() {
    let old = "fixture-ticket24-halfwrite-token-abcdefghij";
    let (root, context) = seeded("票据24 token half write", old);
    std::fs::create_dir_all(root.0.join("data/console-token")).unwrap();
    for body in [json!({"token": "fixture-ticket24-halfwrite-replacement"}), json!({})] {
        let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&body));
        assert_eq!(status, 500, "{reply}");
        assert_eq!(raw_config(&root)["consoleToken"], old, "the operator would be locked out: {body}");
        assert_eq!(context.load_config().unwrap()["consoleToken"], old);
    }
    std::fs::remove_dir_all(root.0.join("data/console-token")).unwrap();
    // A configuration directory that cannot stage the new document refuses before either publication.
    #[cfg(target_os = "linux")]
    {
        let previous = "previous-file-console-token-abcdefghij";
        std::fs::write(root.0.join("data/console-token"), previous).unwrap();
        struct UnwritableDir {
            path: std::path::PathBuf,
            original_permissions: Option<std::fs::Permissions>,
        }
        impl Drop for UnwritableDir {
            fn drop(&mut self) {
                if let Some(permissions) = self.original_permissions.take() {
                    let _ = std::fs::set_permissions(&self.path, permissions);
                } else {
                    let _ = std::process::Command::new("chattr").arg("-i").arg(&self.path).status();
                }
            }
        }
        let config_dir = root.0.join("config");
        let is_root = std::process::Command::new("id").arg("-u").output().map(|out| out.stdout == b"0\n").unwrap_or(false);
        let original_permissions = if is_root {
            assert!(std::process::Command::new("chattr").arg("+i").arg(&config_dir).status().unwrap().success(), "chattr +i failed");
            None
        } else {
            let original = std::fs::metadata(&config_dir).unwrap().permissions();
            let mut readonly = original.clone();
            readonly.set_readonly(true);
            std::fs::set_permissions(&config_dir, readonly).unwrap();
            Some(original)
        };
        let guard = UnwritableDir { path: config_dir, original_permissions };
        let before = std::fs::read(root.0.join("config/config.json")).unwrap();
        let mut outcomes = Vec::new();
        for body in [json!({"token": "fixture-ticket24-halfwrite-replacement"}), json!({})] {
            let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&body));
            outcomes.push((status, reply, std::fs::read_to_string(root.0.join("data/console-token")).unwrap_or_default()));
        }
        drop(guard);
        assert_eq!(std::fs::read(root.0.join("config/config.json")).unwrap(), before);
        for (status, reply, file) in outcomes {
            assert_ne!(status, 200, "{reply}");
            assert_eq!(file, previous, "the token file kept a token the operator never received: {reply}");
        }
        assert_eq!(raw_config(&root)["consoleToken"], old);
    }
    drop(root);
}

/// S7: a console-token record is not undoable (it would bring back the previous token).
#[test]
fn ticket24_undo_of_a_console_token_change_is_refused() {
    let (root, context) = seeded("票据24 undo token", "fixture-ticket24-undotoken-token-abcdefghij");
    let replacement = "fixture-ticket24-undotoken-replacement";
    let (status, _) = admin_request(&context, "POST", "/api/console/token", Some(&json!({"token": replacement})));
    assert_eq!(status, 200);
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/console/token").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    assert_ne!(status, 200, "{reply}");
    assert_eq!(reply["ok"], false);
    assert_eq!(raw_config(&root)["consoleToken"], replacement, "the previous console token must not come back");
    drop(root);
}

/// AC6: an audit record with no changed files or policy settings cannot be undone.
#[test]
fn ticket24_undo_of_a_record_without_changes_is_not_a_success() {
    let (root, context) = seeded("票据24 undo nothing", "fixture-ticket24-undonothing-token-abcdefghij");
    let (status, _) = admin_request(&context, "POST", "/api/socialV2/wake", Some(&json!({"key": GROUP})));
    assert_eq!(status, 200);
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/socialV2/wake").unwrap();
    assert_eq!(entry["files"], json!([]));
    assert_eq!(entry["settingsChanges"], json!([]));
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    assert_ne!(status, 200, "{reply}");
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().is_some_and(|e| !e.is_empty()), "{reply}");
    drop(root);
}

/// Decision B: a generated console token is kept only in the hardened `data/console-token`;
/// `config.json` gets "" (JS), and neither the configuration nor the audit trail carries it.
#[test]
fn ticket24_generated_console_token_lives_only_in_the_hardened_token_file() {
    let (root, context) = seeded("票据24 generated token", "fixture-ticket24-generated-token-abcdefghij");
    let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    let token = reply["token"].as_str().unwrap().to_string();
    assert_eq!(reply["generated"], true);
    assert_eq!(raw_config(&root)["consoleToken"], "", "JS writes \"\" to config.json for a generated token");
    assert_eq!(std::fs::read_to_string(root.0.join("data/console-token")).unwrap(), token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.0.join("data/console-token")).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the token file must be private: {mode:o}");
    }
    assert_eq!(request_with_token(&context, &token, "GET", "/api/whitelist").0, 200, "the console authenticates with the file token");
    // An ordinary configuration change afterwards keeps "" in config.json.
    let (status, reply) = request_with_token(&context, &token, "POST", "/api/socialV2/config");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(raw_config(&root)["consoleToken"], "", "a later config write put the generated token into config.json");
    assert!(!std::fs::read_to_string(root.0.join("config/config.json")).unwrap().contains(&token));
    assert!(!std::fs::read_to_string(root.0.join("data/audit/audit.jsonl")).unwrap().contains(&token));
    let blobs = audit_blob_texts(&root);
    assert!(!blobs.is_empty(), "the token change keeps a blob of the previous config");
    assert!(blobs.iter().all(|b| !b.contains(&token)), "an audit blob carries the generated token");
    // A later rotation keeps the previous generated token out of the blobs too.
    let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    assert!(audit_blob_texts(&root).iter().all(|b| !b.contains(&token)));
    drop(root);
}

/// Decision C: the whole reset keeps only in-flight sticker liabilities; every other field of the
/// record and every other top-level field is gone (a kept record is a fresh one).
#[test]
fn ticket24_whole_reset_keeps_only_sticker_liabilities() {
    let (root, context) = seeded("票据24 reset liabilities", "fixture-ticket24-liability-token-abcdefghij");
    let mut state = context.read_social_state().unwrap();
    let liabilities = json!({
        "stickerSendPending": [{"id": "send-1", "time": 1}],
        "stickerCollectPending": [{"id": "collect-1", "time": 1}],
        "stickerSendProtected": [{"id": "protected-1", "time": 1}],
    });
    let record = state["conversations"][GROUP].as_object_mut().unwrap();
    for (field, value) in liabilities.as_object().unwrap() {
        record.insert(field.clone(), value.clone());
    }
    for (field, value) in [
        ("unread", json!([{"seq": 1}])), ("recentMessages", json!([{"seq": 1}])), ("sendTimes", json!([5])),
        ("stickerCollectTimes", json!([5])), ("wakeTimes", json!([5])), ("lastAiReplyAt", json!(5)), ("lastActionAt", json!(5)),
        ("lastWakeReason", json!("atMention")), ("wakeConfig", json!({"mode": "active", "operatorMarker": true})), ("adminWakes", json!([{"reason": "admin"}])), ("lastUnreadSeq", json!(9)), ("custom", json!(1)),
    ] {
        record.insert(field.to_string(), value);
    }
    state["conversations"]["group:420043"] = json!({"agentToken": "other-token-abcdefghij", "unread": [{"seq": 1}]});
    state["paused"] = json!(true);
    state["stray"] = json!({"x": 1});
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    let after = context.read_social_state().unwrap();
    let mut top: Vec<&String> = after.as_object().unwrap().keys().collect();
    top.sort();
    assert_eq!(top, vec!["conversations", "resetEpoch"]);
    let conversations = after["conversations"].as_object().unwrap();
    assert_eq!(conversations.keys().collect::<Vec<_>>(), vec![GROUP], "only the conversation with liabilities keeps a record");
    let kept = &conversations[GROUP];
    let fresh = new_conversation(&context);
    let mut expected_fields: Vec<String> = fresh.as_object().unwrap().keys().cloned().collect();
    expected_fields.extend(liabilities.as_object().unwrap().keys().cloned());
    expected_fields.sort();
    let mut fields: Vec<String> = kept.as_object().unwrap().keys().cloned().collect();
    fields.sort();
    assert_eq!(fields, expected_fields, "a field other than the liabilities survived the reset");
    for (field, value) in fresh.as_object().unwrap() {
        if matches!(field.as_str(), "agentToken" | "wakeConfig") {
            continue;
        }
        assert_eq!(&kept[field], value, "{field} kept a pre-reset value");
    }
    assert_ne!(kept["agentToken"], "old-group-token-abcdefghij");
    assert_eq!(kept["wakeConfig"].get("operatorMarker"), None, "the wake configuration is a fresh default");
    assert_eq!(kept["wakeConfig"]["mode"], fresh["wakeConfig"]["mode"]);
    for field in ["stickerSendPending", "stickerCollectPending"] {
        assert_eq!(kept[field][0]["id"], liabilities[field][0]["id"]);
        assert_eq!(kept[field][0]["revoked"], true, "a pending reservation cannot authorize a later submission");
    }
    assert_eq!(kept["stickerSendProtected"], liabilities["stickerSendProtected"]);
    drop(root);
}

// ── second fix round (ticket 24) ─────────────────────────────────────────────────────────────────

const OWNER_KEY: &str = "private:7001";
const OWNER_AGENT_TOKEN: &str = "owner-agent-token-abcdefghij";

fn with_owner_session(root: &FixtureRoot, context: &RuntimeContext) {
    let mut state = context.read_social_state().unwrap();
    state["conversations"][OWNER_KEY] = json!({"agentToken": OWNER_AGENT_TOKEN, "bootstrapSent": true});
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
}

fn write_raw_config(root: &FixtureRoot, config: &Value) {
    std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(config).unwrap()).unwrap();
}

/// F2 / Codex 1: a generated console token never reaches `config.json` through a later config
/// write, nor an audit blob, nor `settings-get`; the memory console check compares with the
/// configured token only (JS `cfg.consoleToken`, "" after generation).
#[test]
fn ticket24_fix2_a_generated_token_stays_out_of_config_settings_and_audit() {
    let (root, context) = seeded("票据24 fix2 generated", "fixture-ticket24-fix2-manual-token-abcdefghij");
    with_owner_session(&root, &context);
    let (status, reply) = admin_request(&context, "POST", "/api/console/token", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    let generated = reply["token"].as_str().unwrap().to_string();
    let writes = [
        ("/api/socialV2/config", json!({"initialPromptMaxChars": 4500, "send": {"maxSendPerMinute": 7}})),
        ("/api/role-mode", json!({"mode": "active"})),
        ("/api/slang/config", json!({"injectMax": 5})),
        ("/api/security", json!({"interceptNotify": false, "confirm": true})),
        ("/api/whitelist", json!({"allow": {"groups": [420042, 420043]}, "confirm": true})),
    ];
    for (path, body) in writes {
        let (status, reply) = admin_request(&context, "POST", path, Some(&body));
        assert_eq!(status, 200, "{path}: {reply}");
        let text = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
        assert_eq!(raw_config(&root)["consoleToken"], "", "{path} wrote a console token into config.json");
        assert!(!text.contains(&generated), "{path} wrote the generated token into config.json");
    }
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(raw_config(&root)["consoleToken"], "");
    let args = json!({"key": OWNER_KEY, "token": OWNER_AGENT_TOKEN});
    let all = memory_tool_action(&context, "settings-get", &args).unwrap();
    assert!(!all.to_string().contains(&generated), "settings-get returned the generated token: {all}");
    let mut named = args.clone();
    named["settingKey"] = json!("consoleToken");
    let one = memory_tool_action(&context, "settings-get", &named);
    assert_eq!(one, Err(SETTINGS_READ_REFUSED.to_string()), "settings-get must refuse the console token");
    let cfg = context.load_config().unwrap();
    let headers = HashMap::from([("x-console-token".to_string(), generated.clone())]);
    let acl = handle_memory_action("acl", &headers, &HashMap::new(), "{}", &cfg, &context);
    assert_eq!(acl.map(|_| 200).map_err(|e| e.0), Err(403), "JS compares the memory console check with cfg.consoleToken (\"\")");
    let log = std::fs::read_to_string(root.0.join("data/audit/audit.jsonl")).unwrap();
    assert!(!log.contains(&generated), "the audit log carries the generated token");
    let blobs = audit_blob_texts(&root);
    let entries = audit_entries(&context);
    for path in ["/api/console/token", "/api/socialV2/config", "/api/slang/config"] {
        let entry = entries.iter().find(|entry| entry["path"] == path).unwrap();
        assert!(entry["files"].as_array().is_some_and(|files| !files.is_empty()), "missing file audit for {path}");
    }
    assert!(blobs.len() >= 3, "the file edits keep backups: {}", blobs.len());
    assert!(blobs.iter().all(|b| !b.contains(&generated)), "an audit blob carries the generated token");
    assert_eq!(admin_request(&context, "GET", "/api/whitelist", None).0, 200, "the console still authenticates with the file token");
    drop(root);
}

/// Codex 3: every config read-modify-write waits for the social-state gate and reads the file
/// again inside it, so a revocation written meanwhile is never overwritten with the allow list the
/// writer would otherwise have read before the gate.
#[test]
fn ticket24_fix2_every_config_writer_waits_for_the_gate_and_rereads_inside_it() {
    let (root, context) = seeded("票据24 fix2 config gate", "fixture-ticket24-fix2-gate-token-abcdefghij");
    type Call = Box<dyn FnOnce(RuntimeContext) -> (u16, Value) + Send>;
    let post = |path: &'static str, body: Value| -> Call { Box::new(move |c: RuntimeContext| admin_request(&c, "POST", path, Some(&body))) };
    let writers: Vec<(&str, Call, fn(&Value) -> bool)> = vec![
        ("slang-config", post("/api/slang/config", json!({"injectMax": 7})), |c| c["slang"]["injectMax"] == 7),
        ("socialV2-config", post("/api/socialV2/config", json!({"initialPromptMaxChars": 4500})), |c| c["socialV2"]["initialPromptMaxChars"] == 4500),
    ];
    for (name, call, landed) in writers {
        let held = acquire_social_state_gate(&context).unwrap();
        let worker_context = context.clone();
        let worker = std::thread::spawn(move || call(worker_context));
        std::thread::sleep(std::time::Duration::from_millis(400));
        let while_held = raw_config(&root);
        // A legacy file-backed revocation lands under the gate.
        let mut revoked = while_held.clone();
        revoked["allow"]["groups"] = json!([]);
        write_raw_config(&root, &revoked);
        drop(held);
        let (status, reply) = worker.join().unwrap();
        assert_eq!(status, 200, "{name}: {reply}");
        assert!(!landed(&while_held), "{name} wrote config.json while the gate was held");
        let after = raw_config(&root);
        assert!(landed(&after), "{name}: its change was lost: {after}");
        assert_eq!(after["allow"]["groups"], json!([]), "{name} overwrote the revocation with the allow list it read before the gate");
        let mut restored = after.clone();
        restored["allow"]["groups"] = json!([420042]);
        write_raw_config(&root, &restored);
    }
    drop(root);
}

/// Codex 2: an audit record holds only the change its own request made. A console-token change
/// that lands while a security change waits for the gate is not attributed to the security change,
/// and undoing the security change never brings back the replaced token.
#[test]
fn ticket24_fix2_an_audit_record_holds_only_its_own_change() {
    let (root, context) = seeded("票据24 fix2 attribution", "fixture-ticket24-fix2-attr-token-abcdefghij");
    let rotated = "fixture-ticket24-fix2-attr-rotated-abcdefghij";
    let worker_context = context.clone();
    AFTER_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
        let _config = acquire_social_state_gate(&worker_context).unwrap();
        let mut cfg = crate::social_state::raw_config_object(&worker_context).unwrap();
        cfg["consoleToken"] = json!(rotated);
        worker_context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
    })));
    let edit = json!({"interceptNotify": false, "confirm": true});
    let (status, reply) = admin_request(&context, "POST", "/api/security", Some(&edit));
    assert_eq!(status, 401, "{reply}");
    let refused = audit_entries(&context).into_iter().next().unwrap();
    assert_eq!(refused["files"], json!([]), "revocation refuses the write and records no mutation");
    let (status, reply) = admin_request(&context, "POST", "/api/security", Some(&edit));
    assert_eq!(status, 200, "{reply}");
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/security").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let after = raw_config(&root);
    assert_eq!(after["consoleToken"], rotated, "undoing the security change brought back the replaced console token");
    assert_ne!(context.load_config().unwrap().pointer("/security/interceptNotify"), Some(&json!(false)), "the security change must be undone");
    drop(root);
}

/// Codex 13: an administrative change whose audit record or undo backup cannot be written keeps its
/// result but says so.
#[test]
fn ticket24_fix2_an_unwritable_audit_trail_is_reported_in_the_response() {
    let (root, context) = seeded("票据24 fix2 audit failure", "fixture-ticket24-fix2-auditfail-token-abcdefghij");
    std::fs::create_dir_all(root.0.join("data/audit/audit.jsonl")).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042, 420043]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["audit"]["ok"], false, "an unwritable audit log must be reported: {reply}");
    assert!(reply["audit"]["error"].as_str().is_some_and(|e| !e.is_empty()), "{reply}");
    std::fs::remove_dir_all(root.0.join("data/audit")).unwrap();
    std::fs::create_dir_all(root.0.join("data/audit")).unwrap();
    std::fs::write(root.0.join("data/audit/blobs"), "not a directory").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_ne!(reply["audit"]["ok"], false, "a policy receipt needs no backup blob");
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"initialPromptMaxChars": 4500})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["audit"]["ok"], false, "an unwritable undo backup must be reported: {reply}");
    drop(root);
}

/// Codex 13: audit blobs never carry a manual console token, and an undo keeps the current token.
#[test]
fn ticket24_fix2_audit_blobs_never_carry_a_manual_console_token() {
    let manual = "fixture-ticket24-fix2-blob-manual-abcdefghij";
    let (root, context) = seeded("票据24 fix2 blob redaction", manual);
    let mut config = raw_config(&root);
    config["snowluma"] = json!({"accessToken":"fixture-gateway-secret", "wsAccessToken":"fixture-ws-secret"});
    config["webSearch"] = json!({"apiKey":"fixture-search-secret"});
    write_raw_config(&root, &config);
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/config", Some(&json!({"initialPromptMaxChars": 4500})));
    assert_eq!(status, 200, "{reply}");
    let blobs = audit_blob_texts(&root);
    assert!(!blobs.is_empty());
    for credential in [manual, "fixture-gateway-secret", "fixture-ws-secret", "fixture-search-secret"] {
        assert!(blobs.iter().all(|b| !b.contains(credential)), "an audit blob carries a credential");
    }
    let entry = audit_entries(&context).into_iter().find(|e| e["path"] == "/api/socialV2/config").unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": entry["id"], "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    let after = raw_config(&root);
    assert_eq!(after["consoleToken"], manual, "undo must keep the current console token");
    assert_eq!(after["snowluma"], config["snowluma"]);
    assert_eq!(after["webSearch"], config["webSearch"]);
    assert_eq!(after["socialV2"], config["socialV2"], "undo restores the rest of the configuration");
    drop(root);
}

/// Codex 9: an owner change is reconciled against the owner the runtime authorizes with (the DSH
/// owner overlay in closed-agent mode); a list-only change keeps that effective owner (JS writes
/// its in-memory `cfg.ownerQQ`).
#[test]
fn ticket24_fix2_owner_changes_follow_the_effective_owner() {
    let (root, context) = seeded("票据24 fix2 owner overlay", "fixture-ticket24-fix2-owner-token-abcdefghij");
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(root.0.join("data/closed-agent-owner.json"), r#"{"ownerQQ":7001}"#).unwrap();
    let mut cfg = raw_config(&root);
    cfg["ownerQQ"] = json!(10001);
    write_raw_config(&root, &cfg);
    let mut state = context.read_social_state().unwrap();
    state["conversations"][OWNER_KEY] = json!({"agentToken": "owner-agent-token-abcdefghij", "bootstrapSent": true});
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
    crate::harness::store::seed_session(&context, OWNER_KEY, "owner-session", "owner-agent-token-abcdefghij");
    assert_eq!(context.load_config().unwrap()["ownerQQ"], 7001, "the overlay names the effective owner");
    // The raw owner changes (10001 -> 10002) but the runtime still authorizes 7001: the
    // owner's session keeps its epoch.
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"ownerQQ": 10002, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(context.load_config().unwrap()["ownerQQ"], 7001);
    assert_eq!(crate::social_state::live_sessions(&context).unwrap().remove(OWNER_KEY).as_deref(), Some("owner-session"), "an unchanged effective owner lost its session");
    assert_eq!(conversation_token(&context, OWNER_KEY).unwrap().as_deref(), Some("owner-agent-token-abcdefghij"));
    // #154: a list-only change keeps the stored owner; the admin agent mode's owner still wins while that mode is on.
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420042, 420043]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(context.load_config_document().unwrap()["ownerQQ"], 10002, "a list-only change never copies the admin agent mode's owner into the setting");
    assert_eq!(context.load_config().unwrap()["ownerQQ"], 7001);
    drop(root);
}

/// Codex 10 (JS identical for a request that names a list): a change that names `allow.groups`
/// rewrites `allow` from the canonical keys and drops the imported alias `allow.group`
/// (bridge.js 4170-4172), so a group the new list omits loses access; the revocation is reconciled
/// at once.
#[test]
fn ticket24_fix2_an_owner_only_change_revokes_an_aliased_group_immediately() {
    let (root, context) = seeded("票据24 fix2 alias", "fixture-ticket24-fix2-alias-token-abcdefghij");
    let mut cfg = raw_config(&root);
    cfg["allow"] = json!({"group": [420042], "private": ["7001"]});
    write_raw_config(&root, &cfg);
    assert!(
        crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP),
        "the alias grants access"
    );
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": [420043]}, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert!(!crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP));
    assert_ne!(group_token(&context).as_deref(), Some("old-group-token-abcdefghij"), "the lost access must be reconciled at once");
    drop(root);
}

/// Accepted deviation 20 (user decision 2026-10-30, defect fix): an owner-only change keeps the
/// existing allow lists as configured, alias spellings included; JS drops them (bridge.js 4170-4172).
#[test]
fn ticket24_fix2_an_owner_only_change_keeps_an_aliased_allow_list() {
    let (root, context) = seeded("票据24 fix2 alias keep", "fixture-ticket24-fix2-aliaskeep-token-abcdefghij");
    let mut cfg = raw_config(&root);
    cfg["allow"] = json!({"group": [420042], "private": ["7001"]});
    write_raw_config(&root, &cfg);
    let (status, reply) = admin_request(&context, "POST", "/api/whitelist", Some(&json!({"ownerQQ": 7001, "confirm": true})));
    assert_eq!(status, 200, "{reply}");
    assert!(
        crate::social_state::inbound_admitted(&context.load_config().unwrap(), GROUP),
        "an owner-only change revoked the aliased group"
    );
    assert_eq!(raw_config(&root)["allow"], json!({"group": [420042], "private": ["7001"]}), "the configured allow list must stay byte-for-byte as configured");
    drop(root);
}

/// Accepted deviation 19 (user decision 2026-10-30, security): settings-get never returns a
/// console token, manual or generated; JS returns `cfg.consoleToken` (bridge.js readSettingPath 10704).
#[test]
fn ticket24_fix2_settings_get_never_returns_a_manual_console_token() {
    let manual = "fixture-ticket24-fix2-settings-manual-abcdefghij";
    let (root, context) = seeded("票据24 fix2 settings manual", manual);
    with_owner_session(&root, &context);
    let named = json!({"key": OWNER_KEY, "token": OWNER_AGENT_TOKEN, "settingKey": "consoleToken"});
    let one = memory_tool_action(&context, "settings-get", &named);
    assert_eq!(one, Err(SETTINGS_READ_REFUSED.to_string()), "settings-get must refuse the console token");
    drop(root);
}

#[test]
fn ticket24_global_reset_reports_an_unreadable_inbound_cutoff_before_commit() {
    let (root, context) = seeded("票据24 fix2 reset journal", "fixture-ticket24-fix2-journal-token-abcdefghij");
    let before = context.read_social_state().unwrap();
    std::fs::create_dir_all(root.0.join("data/inbound.db")).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 503);
    assert_eq!(reply["ok"], false);
    assert_eq!(crate::conversation_state::pending_clear_document(&context).unwrap(), before);
    assert!(crate::turn_ledger::read_resets(&context).unwrap().is_empty());
    assert!(reply["error"].as_str().unwrap_or("").contains("入站"), "{reply}");
    assert!(reply["error"].as_str().unwrap_or("").contains("尚未重置"), "{reply}");
}

/// The cutoff remains readable under a WAL writer, but settlement cannot commit.
#[test]
fn ticket24_fix2_a_whole_reset_reports_an_unsettled_inbound_journal() {
    use crate::conversation_state::PENDING_GLOBAL_RESET;
    use crate::inbound::Journal;

    let (root, context) = seeded("票据24 reset settlement", "fixture-ticket24-settlement-token-abcdefghij");
    let journal = Journal::open(&context).unwrap();
    journal.record_received("pending", GROUP, "{}", 10).unwrap();
    let mut db = rusqlite::Connection::open(root.0.join("data/inbound.db")).unwrap();
    let writer = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    let (status, reply) = admin_request(&context, "POST", "/api/socialV2/reset", Some(&json!({})));
    drop(writer);
    drop(db);
    assert_ne!(status, 200, "a reset that could not settle the queued ingress answered success: {reply}");
    assert_eq!(reply["ok"], false);
    let installed = context.read_social_state().unwrap();
    assert_eq!(installed["conversations"], json!({}), "the reset itself still ran");
    assert_eq!(installed[PENDING_GLOBAL_RESET]["wiped"], true);
    assert_eq!(journal.stage_of("pending").unwrap().as_deref(), Some("received"));
    drop(journal);
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    crate::turn_recovery::recover_history_pass(&reopened).unwrap();
    let finished = reopened.read_social_state().unwrap();
    assert!(finished.get(PENDING_GLOBAL_RESET).is_none());
    assert_eq!(finished["resetEpoch"], installed["resetEpoch"]);
    assert_eq!(crate::turn_ledger::read_resets(&reopened).unwrap().len(), 1);
    assert_eq!(Journal::open(&reopened).unwrap().stage_of("pending").unwrap().as_deref(), Some("handled"));
    assert!(reply["error"].as_str().unwrap_or("").contains("入站"), "{reply}");
    assert!(reply["error"].as_str().unwrap_or("").contains("仿真状态已重置"), "{reply}");
    let message = reply["error"].as_str().unwrap();
    assert!(
        message.contains("请先刷新并核对会话") && !message.contains("重试"),
        "a committed reset must direct the owner to check the current state"
    );
}

#[test]
fn global_reset_http_retry_distinguishes_the_installed_root_from_an_unpublished_decision() {
    use crate::conversation_state::{pending_clear_document, write_console_document, PENDING_GLOBAL_RESET};

    let (_root, context) = seeded("reset publication reply", "fixture-reset-reply-token");
    let reset = || admin_request(&context, "POST", "/api/socialV2/reset", Some(&json!({})));
    crate::turn_ledger::LOSE_RESET_ACK.set(true);
    let (status, reply) = reset();
    assert_eq!(status, 503);
    assert_eq!(reply["ok"], false);
    let original = pending_clear_document(&context).unwrap();
    let marker = &original[PENDING_GLOBAL_RESET];
    assert_ne!(original["resetEpoch"], marker["resetEpoch"]);
    assert!(marker.get("wiped").is_none());
    assert_eq!(reset(), (200, json!({"ok":true})));

    // Recovery can find the correct root even when publication lost its phase bit.
    let fresh = crate::social_state::ensure_or_rotate(&context, GROUP, false).unwrap();
    let installed = context.read_social_state().unwrap();
    assert_eq!(installed["resetEpoch"], marker["resetEpoch"]);
    let mut pending = installed.clone();
    pending[PENDING_GLOBAL_RESET] = marker.clone();
    write_console_document(&context, &pending).unwrap();
    let (status, reply) = reset();
    assert_eq!(context.read_social_state().unwrap(), installed);
    assert_eq!(group_token(&context), Some(fresh));
    assert_eq!(crate::turn_ledger::read_resets(&context).unwrap().len(), 1);
    assert_eq!(status, 409, "the phase bit alone classified an already installed reset as new");
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap_or("").contains("未重置"));
}

/// Codex 14: a manual wake re-validates mode and access inside the state gate; a revocation that
/// lands while the wake waits for the gate refuses it.
#[test]
fn ticket24_fix2_a_manual_wake_revalidates_inside_the_gate() {
    let (root, context) = seeded("票据24 fix2 wake gate", "fixture-ticket24-fix2-wake-token-abcdefghij");
    let held = acquire_social_state_gate(&context).unwrap();
    let worker_context = context.clone();
    let worker = std::thread::spawn(move || admin_request(&worker_context, "POST", "/api/socialV2/wake", Some(&json!({"key": GROUP}))));
    std::thread::sleep(std::time::Duration::from_millis(400));
    // The revocation lands while the wake waits: list narrowed, token rotated (under the gate).
    let mut cfg = raw_config(&root);
    cfg["allow"]["groups"] = json!([]);
    write_raw_config(&root, &cfg);
    let mut state = context.read_social_state().unwrap();
    state["conversations"][GROUP]["agentToken"] = json!("rotated-group-token-abcdefghij");
    std::fs::write(root.0.join("data/social-v2.json"), state.to_string()).unwrap();
    drop(held);
    let (status, reply) = worker.join().unwrap();
    assert_eq!(status, 403, "a wake validated before the revocation was queued after it: {reply}");
    assert_eq!(context.read_social_state().unwrap()["conversations"][GROUP].get("adminWakes"), None);
    drop(root);
}

#[test]
fn gap_ledger_a_torn_ledger_tail_leaves_the_turns_view_answering() {
    let (root, context) = seeded("gap-ledger torn turns view", "fixture-gap-ledger-turns-token-abcdefghij");
    let turn = crate::turn_ledger::Recorder::begin(&context, GROUP, "dsh", "atMention", "epoch", &[], None).unwrap();
    crate::send_outbox::append_record(&context, &json!({"batch": "b1", "k": "intent", "key": GROUP, "epoch": "epoch", "messages": ["a"], "delays": [], "t": 1})).unwrap();
    let outbox_path = root.0.join("data/send-outbox.jsonl");
    let mut bytes = std::fs::read(&outbox_path).unwrap();
    bytes.extend_from_slice(br#"{"k":"att"#);
    std::fs::write(&outbox_path, bytes).unwrap();
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["turns"][0]["turnId"], json!(turn.id), "{reply}");
    // The next appends terminate the torn fragments; they stay skipped and the new records are read.
    crate::send_outbox::append_record(&context, &json!({"batch": "b1", "k": "attempt", "idx": 0, "t": 2})).unwrap();
    turn.verified("note", "after the torn tail").unwrap();
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["turns"][0]["turnId"], json!(turn.id), "{reply}");
}

#[test]
fn legacy_unmigrated_torn_turn_ledger_tail_leaves_the_turns_view_answering() {
    let (root, context) = seeded_without_session("legacy torn turn-ledger view", "fixture-legacy-torn-turns-token-abcdefghij");
    let line = json!({"k":"begun","turn":"t-legacy-torn","key":GROUP,"backend":"harness","reason":"atMention","epoch":"epoch","t":1,"inbound":[]});
    std::fs::write(
        root.0.join("data/turn-ledger.jsonl"),
        format!("{line}\n{{\"k\":\"att"),
    )
    .unwrap();
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["turns"][0]["turnId"], json!("t-legacy-torn"), "{reply}");
    assert!(!root.0.join("data/conversations.db").exists(), "read-only view must not create conversations.db");
}

/// An exclusive append lock on `data/<file>`, held from another handle as a candidate process holds it while it
/// appends. On Windows the lock is mandatory, so a full read of the file fails with ERROR_LOCK_VIOLATION (os
/// error 33) until it is released. The holder releases on `release()`, or, when it was given the conflict counter
/// of the read under test, as soon as that read has met the lock at least once; it never holds for more than 30 s.
#[cfg(windows)]
struct AppendLockHolder {
    release: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

#[cfg(windows)]
impl AppendLockHolder {
    fn release(self) {
        let _ = self.release.send(());
        self.thread.join().unwrap();
    }
}

#[cfg(windows)]
fn hold_append_lock(
    root: &FixtureRoot,
    file: &str,
    release_after_conflict: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
) -> AppendLockHolder {
    use std::sync::atomic::Ordering;
    let path = root.0.join("data").join(file);
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (locked, ready) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let handle = std::fs::OpenOptions::new().read(true).append(true).open(path).unwrap();
        handle.lock().unwrap();
        locked.send(()).unwrap();
        let bound = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < bound {
            let conflicted = release_after_conflict.as_ref().is_some_and(|seen| seen.load(Ordering::SeqCst) >= 1);
            if conflicted || !matches!(released.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(handle);
    });
    ready.recv().unwrap();
    AppendLockHolder { release, thread }
}

/// Counts, on this thread, every retry the waiting read makes after meeting a sharing/lock violation.
#[cfg(windows)]
struct ReadConflictCount(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[cfg(windows)]
impl Drop for ReadConflictCount {
    fn drop(&mut self) {
        crate::runtime::APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

#[cfg(windows)]
fn count_read_conflicts() -> ReadConflictCount {
    use std::sync::atomic::Ordering;
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = seen.clone();
    crate::runtime::APPEND_IO_TEST_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "sleep" {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }));
    });
    ReadConflictCount(seen)
}

fn seeded_ledgers(label: &str) -> (FixtureRoot, RuntimeContext, String) {
    let (root, context) = seeded(label, "fixture-turns-lock-token-abcdefghij");
    let turn = crate::turn_ledger::Recorder::begin(&context, GROUP, "dsh", "atMention", "epoch", &[], None).unwrap();
    crate::send_outbox::append_record(&context, &json!({"batch": "b1", "k": "intent", "key": GROUP, "epoch": "epoch", "messages": ["a"], "delays": [], "t": 1})).unwrap();
    (root, context, turn.id.clone())
}

#[test]
fn turns_view_reads_concurrently_under_sqlite_wal_writer() {
    let (root, context, turn_id) = seeded_ledgers("turns view wal snapshot");
    let db_path = root.0.join("data/conversations.db");
    let mut writer = rusqlite::Connection::open(&db_path).unwrap();
    writer.busy_timeout(std::time::Duration::from_millis(5000)).unwrap();
    let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "INSERT INTO turn_ledger_notes(turn_id, at, verdict, detail) VALUES(?1, 10, 'note', 'wal-uncommitted')",
        [&turn_id],
    )
    .unwrap();
    // Under SQLite WAL, read-only GET /api/turns serves a consistent snapshot without blocking on an active writer.
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["turns"][0]["turnId"], json!(turn_id), "{reply}");
    tx.commit().unwrap();
}

#[cfg(windows)]
#[test]
fn turns_view_waits_out_an_append_lock_on_the_send_outbox() {
    let (root, context, turn_id) = seeded_ledgers("turns view outbox lock");
    let conflicts = count_read_conflicts();
    let holder = hold_append_lock(&root, "send-outbox.jsonl", Some(conflicts.0.clone()));
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    holder.release();
    assert!(conflicts.0.load(std::sync::atomic::Ordering::SeqCst) >= 1, "the read never met the lock: {reply}");
    assert_eq!(status, 200, "a lock released after the read met it must not fail the view: {reply}");
    assert_eq!(reply["turns"][0]["turnId"], json!(turn_id), "{reply}");
}

#[cfg(windows)]
#[test]
fn the_send_outbox_view_waits_out_an_append_lock() {
    let (root, context, _) = seeded_ledgers("outbox view lock");
    let conflicts = count_read_conflicts();
    let holder = hold_append_lock(&root, "send-outbox.jsonl", Some(conflicts.0.clone()));
    let (status, reply) = admin_request(&context, "GET", &format!("/api/socialV2/send-outbox?key={GROUP}"), None);
    holder.release();
    assert!(conflicts.0.load(std::sync::atomic::Ordering::SeqCst) >= 1, "the read never met the lock: {reply}");
    assert_eq!(status, 200, "a lock released after the read met it must not fail the view: {reply}");
    assert_eq!(reply["batches"][0]["batchId"], json!("b1"), "{reply}");
}

#[test]
fn turns_view_and_reset_count_report_sqlite_errors_without_leaking_root() {
    let (root, context, _) = seeded_ledgers("turns view sqlite error");
    {
        let db = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
        db.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let (status, reply) = admin_request(&context, "GET", "/api/turns", None);
    assert_eq!(status, 503, "{reply}");
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(error.contains("version"), "the failing version check must be named: {reply}");
    assert!(!error.contains(&root.0.display().to_string()), "the error must not disclose the runtime root: {reply}");

    let resets = crate::turn_ledger::reset_count(&context, GROUP).unwrap_err();
    assert!(resets.contains("version"), "missing version check error: {resets}");
    assert!(!resets.contains(&root.0.display().to_string()), "runtime root leaked: {resets}");
}

#[test]
fn reset_count_reads_concurrently_under_sqlite_wal_writer() {
    let (root, context, _) = seeded_ledgers("reset count wal snapshot");
    crate::turn_ledger::record_reset(&context, GROUP, None).unwrap();
    let mut writer = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    writer.busy_timeout(std::time::Duration::from_millis(5000)).unwrap();
    let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "INSERT INTO turn_ledger_resets(seq, at, key, why, policy, mode) VALUES(99, 99, ?1, NULL, NULL, NULL)",
        [GROUP],
    )
    .unwrap();
    // Uncommitted reset is invisible to snapshot reader until commit.
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP), Ok(1));
    tx.commit().unwrap();
    assert_eq!(crate::turn_ledger::reset_count(&context, GROUP), Ok(2));
}

#[test]
fn ticket24_configuration_audit_masks_registry_and_bootstrap_credentials() {
    let config = json!({
        "untouched":"unchanged",
        "consoleToken":"fixture-credential-value",
        "console":{"administratorPassword":"fixture-credential-value"},
        "gateway":{"accessToken":"fixture-credential-value", "wsAccessToken":"fixture-credential-value"},
        "snowluma":{"accessToken":"fixture-credential-value", "wsAccessToken":"fixture-credential-value",
            "httpUrl":"fixture-credential-value", "wsUrl":"fixture-credential-value"},
        "harness":{"apiKey":"fixture-credential-value", "apiBaseUrl":"fixture-credential-value",
            "routes":[{"id":"default","model":"model-fixture-credential-value"}]},
        "prompts":{"behaviour":{"notAClerk":"fixture-credential-value"}},
        "webSearch":{"apiKey":"fixture-credential-value",
            "apiKeys":{"deepseek":["fixture-credential-value"],"tavily":["fixture-credential-value"]}}
    });
    let text = redact_audit_config(&config.to_string()).unwrap();
    assert!(!text.contains("fixture-credential-value"));
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["untouched"], "unchanged");
    for pointer in ["/consoleToken", "/snowluma/accessToken", "/gateway/accessToken", "/gateway/wsAccessToken", "/harness/apiKey", "/harness/apiBaseUrl"] {
        assert_eq!(parsed.pointer(pointer), Some(&json!("[redacted]")), "{pointer}");
    }
}
