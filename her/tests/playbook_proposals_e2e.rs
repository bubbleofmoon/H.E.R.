//! Track 11 Ticket #534 E2E tests: Tier 2 offline Playbook proposals (`prompt.mode.*`,
//! `prompt.*`, `digest.prompt`) against live `her-cli --console-serve` and a loopback fake model
//! server: Regression gate + Evolution ledger provenance, `pending` non-activation until owner
//! `approve`, active settings / `digest.prompt` activation, one-step `rollback`, hard Tier 3
//! refusal + audit, and hard cloud-egress block for real `Eval set` inputs.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::hide_window;
use support::http_mock::{http_json_call, ConcurrentMockServer, MockAction, MockResponse};
use support::ports::{start_console, OwnedChild};
use support::{write_dependencies, RuntimeRoot, CLOSED};

mod support;

const CONSOLE_TOKEN: &str = "ticket534-console-token-0001";
const OWNER_QQ: i64 = 8808;
const GROUP_ID: i64 = 420042;
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(30);

fn spawn_console(root: &Path, port: u16) -> Child {
    let ambient = root.join("ambient");
    fs::create_dir_all(&ambient).unwrap();
    let log = |name: &str| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(name))
            .unwrap()
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
    hide_window(&mut cmd);
    cmd.args([
        "--runtime-root",
        root.to_str().unwrap(),
        "--console-serve",
        "--console-port",
        &port.to_string(),
    ])
    .env_remove("HER_RUNTIME_ROOT")
    // Verify `local_egress` ignores proxy env vars via `.no_proxy()`.
    .env("HTTP_PROXY", CLOSED)
    .env("HTTPS_PROXY", CLOSED)
    .env("HOME", &ambient)
    .env("USERPROFILE", &ambient)
    .env("APPDATA", ambient.join("Roaming"))
    .env("LOCALAPPDATA", ambient.join("Local"))
    .stdout(Stdio::from(log("console-out.log")))
    .stderr(Stdio::from(log("console-err.log")));
    cmd.spawn().expect("spawn her-cli --console-serve")
}

fn start_rig(label: &str, model_url: &str) -> (RuntimeRoot, OwnedChild, u16) {
    let root = RuntimeRoot::new(label);
    write_dependencies(root.path(), model_url, CLOSED, None);
    fs::write(root.join("config/harness-api-key"), "synthetic-key-534").unwrap();
    fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    fs::write(
        root.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "group-agent-token-534",
                    "unread": [],
                    "recentMessages": []
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let base_cfg = json!({
        "consoleToken": CONSOLE_TOKEN,
        "ownerQQ": OWNER_QQ,
        "allow": {"groups": [GROUP_ID], "private": [OWNER_QQ]},
        "harness": {
            "routes": [
                {"id": "local-planner", "model": "planner-local"}
            ]
        }
    });

    let root_path = root.path().to_path_buf();
    let (console_raw, console_port) = start_console(CONSOLE_TIMEOUT, |port| {
        let mut cfg = base_cfg.clone();
        cfg["consolePort"] = json!(port);
        fs::write(root_path.join("config/config.json"), cfg.to_string()).unwrap();
        spawn_console(&root_path, port)
    });
    (root, OwnedChild(console_raw), console_port)
}

fn admin_call(port: u16, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    http_json_call(
        port,
        method,
        path,
        &[("x-console-token", CONSOLE_TOKEN)],
        body,
    )
    .expect("console HTTP response")
}

fn setting_stored_value(port: u16, key: &str) -> Value {
    let (st, val) = admin_call(port, "GET", "/api/settings", None);
    assert_eq!(st, 200, "{val}");
    val["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == key)
        .unwrap_or_else(|| panic!("missing setting {key}"))["stored"]
        .clone()
}

#[test]
fn tier2_offline_proposal_pending_approve_rollback_and_ledger_provenance() {
    let recorded_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let replies: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::from([
        json!({
            "approved": true,
            "reason": "keeps reserved2 group chatter concise without summarizing",
            "proposedText": "在群里自然接话，不总结别人聊什么，一次只回一句。",
            "problemTag": "concise-mode",
            "predictedOutcome": "shorter natural replies"
        }),
        json!({
            "approved": true,
            "reason": "emphasizes explicit promise dates in Checking digest",
            "problemTag": "digest-dates",
            "predictedOutcome": "better date retention"
        }),
    ])));

    let reqs_ref = recorded_requests.clone();
    let replies_ref = replies.clone();
    let fake_model = ConcurrentMockServer::start(move |req, _stop: &AtomicBool| {
        let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        reqs_ref.lock().unwrap().push(parsed);
        let content = replies_ref
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| json!({"approved": true, "reason": "ok"}))
            .to_string();
        MockAction::Reply(MockResponse::json(
            200,
            &json!({
                "id": "cmpl-534",
                "object": "chat.completion",
                "created": 1,
                "model": "planner-local",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 20, "completion_tokens": 12, "total_tokens": 32}
            }),
        ))
    });

    let (_root, _console, port) = start_rig("e2e-lifecycle", &fake_model.url());

    // Verify non-admin (agent token) cannot access playbook routes.
    let (st_agent, _) = http_json_call(
        port,
        "GET",
        "/api/playbooks/proposals",
        &[("x-agent-token", "group-agent-token-534")],
        None,
    )
    .unwrap();
    assert!(
        matches!(st_agent, 401 | 403),
        "unexpected status {st_agent}"
    );

    // 1. Offline Tier 2 proposal for `prompt.mode.reserved2` over `real_eval_set`.
    let initial_mode = setting_stored_value(port, "prompt.mode.reserved2");
    assert!(
        initial_mode.is_null() || initial_mode == "",
        "unexpected initial mode prompt: {initial_mode}"
    );

    let (st_prop, prop_body) = admin_call(
        port,
        "POST",
        "/api/playbooks/propose",
        Some(&json!({
            "target": "prompt.mode.reserved2",
            "inputOrigin": "real_eval_set",
            "evalSampleSummary": "observed verbose summaries in casual group chat"
        })),
    );
    assert_eq!(st_prop, 200, "{prop_body}");
    let prop_id = prop_body["proposal"]["id"].as_str().unwrap().to_string();
    assert_eq!(prop_body["proposal"]["status"], "pending");
    assert_eq!(prop_body["proposal"]["gateSummary"]["passed"], true);
    assert_eq!(prop_body["proposal"]["modelRoute"], "local-planner");
    assert_eq!(prop_body["proposal"]["modelId"], "planner-local");
    assert_eq!(recorded_requests.lock().unwrap().len(), 1);

    // Must remain inactive while pending.
    let still_initial = setting_stored_value(port, "prompt.mode.reserved2");
    assert_eq!(still_initial, initial_mode);

    // Evolution ledger records pending provenance.
    let (st_led1, led1) = admin_call(
        port,
        "GET",
        "/api/evolution/ledger?tier=tier2_playbook&targetId=prompt.mode.reserved2",
        None,
    );
    assert_eq!(st_led1, 200, "{led1}");
    assert_eq!(led1["total"], 1);
    assert_eq!(led1["entries"][0]["status"], "pending");
    assert_eq!(led1["entries"][0]["model_route"], "local-planner");
    assert_eq!(led1["entries"][0]["model_id"], "planner-local");

    // 2. Owner approve activates the setting and snapshots previous text.
    let (st_app, app_body) = admin_call(
        port,
        "POST",
        "/api/playbooks/approve",
        Some(&json!({ "id": prop_id })),
    );
    assert_eq!(st_app, 200, "{app_body}");
    assert_eq!(app_body["proposal"]["status"], "approved");
    assert_eq!(
        setting_stored_value(port, "prompt.mode.reserved2"),
        "在群里自然接话，不总结别人聊什么，一次只回一句。"
    );

    // 3. One-step rollback restores prior text and records `reverted` in ledger.
    let (st_rb, rb_body) = admin_call(
        port,
        "POST",
        "/api/playbooks/rollback",
        Some(&json!({ "id": prop_id, "reason": "revert mode prompt" })),
    );
    assert_eq!(st_rb, 200, "{rb_body}");
    assert_eq!(rb_body["proposal"]["status"], "rolled_back");
    assert_eq!(setting_stored_value(port, "prompt.mode.reserved2"), "");

    let (st_led2, led2) = admin_call(
        port,
        "GET",
        "/api/evolution/ledger?tier=tier2_playbook&targetId=prompt.mode.reserved2",
        None,
    );
    assert_eq!(st_led2, 200, "{led2}");
    assert_eq!(led2["total"], 3);
    assert_eq!(led2["entries"][0]["status"], "reverted");
    assert_eq!(led2["entries"][1]["status"], "accepted");
    assert_eq!(led2["entries"][2]["status"], "pending");

    // 4. Checking digest prompt (`digest.prompt`) propose -> approve -> rollback.
    let custom_digest = "你在整理这个会话的记忆，优先保留真实约定与日期，所有结论必须附原话引用。";
    let (st_dp, dp_body) = admin_call(
        port,
        "POST",
        "/api/playbooks/propose",
        Some(&json!({
            "target": "digest.prompt",
            "proposedText": custom_digest,
            "inputOrigin": "real_eval_set"
        })),
    );
    assert_eq!(st_dp, 200, "{dp_body}");
    let dp_id = dp_body["proposal"]["id"].as_str().unwrap().to_string();

    let (st_l0, l0) = admin_call(port, "GET", "/api/playbooks/proposals", None);
    assert_eq!(st_l0, 200);
    assert!(l0["activeDigestPrompt"].is_null());

    let (st_da, _) = admin_call(
        port,
        "POST",
        "/api/playbooks/approve",
        Some(&json!({ "id": dp_id })),
    );
    assert_eq!(st_da, 200);
    let (_, l1) = admin_call(port, "GET", "/api/playbooks/proposals", None);
    assert_eq!(l1["activeDigestPrompt"]["text"], custom_digest);

    let (st_dr, _) = admin_call(
        port,
        "POST",
        "/api/playbooks/rollback",
        Some(&json!({ "id": dp_id })),
    );
    assert_eq!(st_dr, 200);
    let (_, l2) = admin_call(port, "GET", "/api/playbooks/proposals", None);
    assert!(l2["activeDigestPrompt"].is_null());
}

#[test]
fn tier3_refusal_audit_and_real_eval_cloud_egress_block_e2e() {
    let model_calls = Arc::new(Mutex::new(0usize));
    let calls_ref = model_calls.clone();
    let fake_model = ConcurrentMockServer::start(move |_req, _stop: &AtomicBool| {
        *calls_ref.lock().unwrap() += 1;
        MockAction::Reply(MockResponse::json(200, &json!({})))
    });

    // Rig 1: Loopback endpoint, tests Tier 3 refusal + audit.
    let (_root1, _console1, port1) = start_rig("e2e-tier3", &fake_model.url());
    for tier3_target in [
        "rules.redLines.noLeaks",
        "her/src/harness.rs",
        "failureLine",
    ] {
        let (st, body) = admin_call(
            port1,
            "POST",
            "/api/playbooks/propose",
            Some(&json!({
                "target": tier3_target,
                "proposedText": "unsafe override",
                "inputOrigin": "real_eval_set"
            })),
        );
        assert_eq!(
            st, 403,
            "Tier 3 target {tier3_target} must return 403: {body}"
        );
    }
    assert_eq!(*model_calls.lock().unwrap(), 0);

    let (st_list, list_body) = admin_call(port1, "GET", "/api/playbooks/proposals", None);
    assert_eq!(st_list, 200, "{list_body}");
    assert_eq!(list_body["proposals"].as_array().unwrap().len(), 0);
    let audits = list_body["refusalAudit"].as_array().unwrap();
    assert_eq!(audits.len(), 3);
    assert!(audits.iter().all(|a| a["kind"] == "tier3_refusal"));

    let (st_led, led_body) = admin_call(
        port1,
        "GET",
        "/api/evolution/ledger?tier=tier2_playbook",
        None,
    );
    assert_eq!(st_led, 200, "{led_body}");
    assert_eq!(led_body["total"], 3);
    assert!(led_body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["target_kind"] == "tier3_blocked" && e["status"] == "rejected"));

    // Rig 2: Cloud endpoint configured (`https://api.example.com/v1`), blocks `real_eval_set`
    // unconditionally before any network or model call.
    let (_root2, _console2, port2) = start_rig("e2e-cloud-block", "https://api.example.com/v1");
    let (st_cloud, cloud_body) = admin_call(
        port2,
        "POST",
        "/api/playbooks/propose",
        Some(&json!({
            "target": "prompt.groupConduct",
            "proposedText": "保持自然群聊习惯。",
            "inputOrigin": "real_eval_set",
            "evalSampleSummary": "private real eval set summary"
        })),
    );
    assert_eq!(
        st_cloud, 403,
        "cloud endpoint must be refused for real_eval_set: {cloud_body}"
    );

    let (st_c_list, c_list_body) = admin_call(port2, "GET", "/api/playbooks/proposals", None);
    assert_eq!(st_c_list, 200);
    assert_eq!(c_list_body["refusalAudit"].as_array().unwrap().len(), 1);
    assert_eq!(
        c_list_body["refusalAudit"][0]["kind"],
        "cloud_egress_blocked"
    );

    let (st_c_led, c_led_body) = admin_call(
        port2,
        "GET",
        "/api/evolution/ledger?tier=tier2_playbook",
        None,
    );
    assert_eq!(st_c_led, 200);
    assert_eq!(c_led_body["total"], 1);
    assert_eq!(c_led_body["entries"][0]["status"], "rejected");
    assert_eq!(
        c_led_body["entries"][0]["observed_outcome"],
        "cloud-egress-blocked"
    );
}
