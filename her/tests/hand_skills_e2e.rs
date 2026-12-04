//! Track 11 Ticket #536 E2E tests: Async worker `Hand` `Skill` library (`EXPERIENCE.md`,
//! `SKILL.md`, helper scripts, and bounded `Harness^2` probing) against live
//! `her-cli --console-serve` and a loopback fake probe server.

use serde_json::{json, Value};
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

const CONSOLE_TOKEN: &str = "ticket536-console-token-0001";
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

fn start_rig(label: &str) -> (RuntimeRoot, OwnedChild, u16) {
    let root = RuntimeRoot::new(label);
    write_dependencies(root.path(), CLOSED, CLOSED, None);
    fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    fs::write(
        root.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:420042": {
                    "agentToken": "group-agent-token-536",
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
        "allow": {"groups": [GROUP_ID], "private": [OWNER_QQ]}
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

#[test]
fn hand_skills_lifecycle_gate_leakage_approve_and_rollback_e2e() {
    let probe_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let reqs_ref = probe_requests.clone();
    let fake_probe = ConcurrentMockServer::start(move |req, _stop: &AtomicBool| {
        let parsed: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let idx = {
            let mut guard = reqs_ref.lock().unwrap();
            guard.push(parsed);
            guard.len()
        };
        MockAction::Reply(MockResponse::json(
            200,
            &json!({
                "baselinePassed": false,
                "candidatePassed": true,
                "observation": format!("e2e contrastive probe #{idx} succeeded")
            }),
        ))
    });

    let (root, _console, port) = start_rig("e2e-536");

    // 1. Agent-token and unauthenticated callers are refused on `/api/skills*`.
    let (st_unauth, _) = http_json_call(port, "GET", "/api/skills", &[], None).unwrap();
    assert_eq!(st_unauth, 401);
    let (st_agent, _) = http_json_call(
        port,
        "GET",
        "/api/skills",
        &[("x-agent-token", "group-agent-token-536")],
        None,
    )
    .unwrap();
    assert!(matches!(st_agent, 401 | 403), "status={st_agent}");

    // 2. LiveQqTurn is unconditionally refused without probing or writing files.
    let (st_live, live_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": { "kind": "live_qq_turn" },
            "skillId": "live-blocked",
            "candidateKind": "invariant",
            "maxProbes": 2,
            "summary": "Never probe on live QQ turn",
            "probeEndpoint": format!("{}/probe", fake_probe.url())
        })),
    );
    assert_eq!(st_live, 403, "{live_body}");
    assert_eq!(probe_requests.lock().unwrap().len(), 0);
    assert!(!root.path().join("data/skills").exists());

    // 3. Non-loopback probe endpoint is blocked before egress.
    let (st_cloud, cloud_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-cloud",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "cloud-blocked",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "Should block external probe endpoint",
            "probeEndpoint": "https://api.example.com/probe"
        })),
    );
    assert_eq!(st_cloud, 403, "{cloud_body}");

    // 4. Bounded AsyncWorkerHand probing against loopback fake probe server (`maxProbes: 2`).
    let (st_v1, v1_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-01",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "vm-git-clean",
            "candidateKind": "invariant",
            "maxProbes": 2,
            "summary": "Check git status before worker patch",
            "rationale": "Avoid dirty worktree collisions",
            "problemTag": "worker-git-clean",
            "skillMd": "# VM Git Clean v1\nRun `scripts/check_git.sh` first.",
            "experienceMd": "## Findings\nBaseline missed untracked files.",
            "scripts": [{ "name": "check_git.sh", "content": "#!/bin/sh\ngit status --short\n" }],
            "probeCases": [
                { "caseId": "c1", "prompt": "untracked", "expectedSignal": "clean" },
                { "caseId": "c2", "prompt": "detached", "expectedSignal": "ok" },
                { "caseId": "c3", "prompt": "extra", "expectedSignal": "ok" },
                { "caseId": "c4", "prompt": "extra2", "expectedSignal": "ok" }
            ],
            "probeEndpoint": format!("{}/probe", fake_probe.url()),
            "modelRoute": "local-rig",
            "modelId": "qwen-worker"
        })),
    );
    assert_eq!(st_v1, 200, "{v1_body}");
    assert_eq!(v1_body["skill"]["status"], "pending");
    assert_eq!(v1_body["skill"]["probesExecuted"], 2);
    assert_eq!(
        probe_requests.lock().unwrap().len(),
        2,
        "must execute strictly <= maxProbes (2) requests"
    );
    // Pending draft MUST stay in catalog.json and NEVER write files before approve.
    assert!(!root.path().join("data/skills/vm-git-clean").exists());

    // Missing both probeCases and probeEndpoint must fail closed with 400.
    let (st_no_probe, no_probe_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-no-probe",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "no-probes-draft",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "Missing probes must fail closed",
            "skillMd": "# Missing Probes\nNone.",
            "experienceMd": "None."
        })),
    );
    assert_eq!(
        st_no_probe, 400,
        "missing probes must return 400: {no_probe_body}"
    );

    // Pending skill MUST be excluded from active index until owner approve.
    let (st_l0, l0_body) = admin_call(port, "GET", "/api/skills", None);
    assert_eq!(st_l0, 200, "{l0_body}");
    assert_eq!(l0_body["activeCount"], 0);
    assert_eq!(l0_body["activeSkillIndex"], "");

    // 5. Leakage & complexity refusals return 409 and write nothing.
    let (st_leak, leak_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-phone-leak",
                "sandboxKind": "phone_workflow"
            },
            "skillId": "leaky-skill",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "Leaky draft",
            "skillMd": format!("Only for group:420042 and user {}{}", 9876, 5432),
            "experienceMd": "ok",
            "probeCases": [{ "caseId": "c1", "prompt": "leak", "expectedSignal": "ok", "baselinePassed": false, "candidatePassed": true }]
        })),
    );
    assert_eq!(st_leak, 409, "{leak_body}");
    assert!(!root.path().join("data/skills/leaky-skill").exists());

    let oversized_md = (0..700)
        .map(|i| format!("步骤{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (st_big, big_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-phone-big",
                "sandboxKind": "phone_workflow"
            },
            "skillId": "oversized-skill",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "Oversized draft",
            "skillMd": oversized_md,
            "experienceMd": "ok",
            "probeCases": [{ "caseId": "c1", "prompt": "big", "expectedSignal": "ok", "baselinePassed": false, "candidatePassed": true }]
        })),
    );
    assert_eq!(st_big, 409, "{big_body}");

    // 6. Owner approve makes v1 visible in active index and writes bundle files on disk.
    let (st_app1, app1_body) = admin_call(
        port,
        "POST",
        "/api/skills/approve",
        Some(&json!({ "skillId": "vm-git-clean" })),
    );
    assert_eq!(st_app1, 200, "{app1_body}");
    assert_eq!(app1_body["skill"]["status"], "approved");
    assert!(root
        .path()
        .join("data/skills/vm-git-clean/SKILL.md")
        .exists());
    assert!(root
        .path()
        .join("data/skills/vm-git-clean/EXPERIENCE.md")
        .exists());
    assert!(root
        .path()
        .join("data/skills/vm-git-clean/scripts/check_git.sh")
        .exists());

    let (st_l1, l1_body) = admin_call(port, "GET", "/api/skills", None);
    assert_eq!(st_l1, 200, "{l1_body}");
    assert_eq!(l1_body["activeCount"], 1);
    assert!(l1_body["activeSkillIndex"]
        .as_str()
        .unwrap_or("")
        .contains("vm-git-clean"));

    // 7. Update v2 -> approve -> rollback restores v1 & deletes v2-only script -> second rollback deactivates.
    let (st_v2, v2_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-02",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "vm-git-clean",
            "candidateKind": "invariant",
            "maxProbes": 1,
            "summary": "v2 updated git clean check",
            "skillMd": "# VM Git Clean v2\nUpdated workflow.",
            "experienceMd": "## Findings v2\nLearned branch check.",
            "scripts": [
                { "name": "check_git.sh", "content": "#!/bin/sh\ngit status --short --branch\n" },
                { "name": "v2_only.sh", "content": "#!/bin/sh\necho v2\n" }
            ],
            "probeCases": [{ "caseId": "c-v2", "prompt": "branch", "expectedSignal": "ok", "baselinePassed": false, "candidatePassed": true }]
        })),
    );
    assert_eq!(st_v2, 200, "{v2_body}");

    // v1 remains active until v2 is approved.
    let (_, l_pending_v2) = admin_call(port, "GET", "/api/skills", None);
    assert!(l_pending_v2["activeSkillIndex"]
        .as_str()
        .unwrap_or("")
        .contains("Check git status before worker patch"));
    assert!(!l_pending_v2["activeSkillIndex"]
        .as_str()
        .unwrap_or("")
        .contains("v2 updated git clean check"));

    let (st_app2, _) = admin_call(
        port,
        "POST",
        "/api/skills/approve",
        Some(&json!({ "skillId": "vm-git-clean" })),
    );
    assert_eq!(st_app2, 200);
    assert!(root
        .path()
        .join("data/skills/vm-git-clean/scripts/v2_only.sh")
        .exists());

    let (st_rb1, rb1_body) = admin_call(
        port,
        "POST",
        "/api/skills/rollback",
        Some(&json!({ "skillId": "vm-git-clean" })),
    );
    assert_eq!(st_rb1, 200, "{rb1_body}");
    assert_eq!(rb1_body["skill"]["status"], "approved");
    assert!(!root
        .path()
        .join("data/skills/vm-git-clean/scripts/v2_only.sh")
        .exists());
    let restored_md =
        fs::read_to_string(root.path().join("data/skills/vm-git-clean/SKILL.md")).unwrap();
    assert!(restored_md.contains("VM Git Clean v1"));

    let (st_rb2, rb2_body) = admin_call(
        port,
        "POST",
        "/api/skills/rollback",
        Some(&json!({ "skillId": "vm-git-clean" })),
    );
    assert_eq!(st_rb2, 200, "{rb2_body}");
    assert_eq!(rb2_body["skill"]["status"], "rolled_back");
    let (_, l_after_rb2) = admin_call(port, "GET", "/api/skills", None);
    assert_eq!(l_after_rb2["activeCount"], 0);
    assert_eq!(l_after_rb2["activeSkillIndex"], "");

    // 8. Reject workflow & evolution_ledger tier2_skill provenance.
    let (st_rej_probe, _) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-phone-rej",
                "sandboxKind": "phone_workflow"
            },
            "skillId": "phone-tap-reject",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "Tap retry on phone",
            "skillMd": "# Phone Tap\nRetry once.",
            "experienceMd": "## Experience\nSingle retry suffices.",
            "probeCases": [{ "caseId": "c-tap", "prompt": "tap", "expectedSignal": "ok", "baselinePassed": false, "candidatePassed": true }]
        })),
    );
    assert_eq!(st_rej_probe, 200);
    let (st_rej, rej_body) = admin_call(
        port,
        "POST",
        "/api/skills/reject",
        Some(&json!({ "skillId": "phone-tap-reject", "reason": "redundant" })),
    );
    assert_eq!(st_rej, 200, "{rej_body}");
    assert_eq!(rej_body["skill"]["status"], "rejected");

    let (st_led, led_body) =
        admin_call(port, "GET", "/api/evolution/ledger?tier=tier2_skill", None);
    assert_eq!(st_led, 200, "{led_body}");
    assert!(
        led_body["total"].as_u64().unwrap_or(0) >= 6,
        "expected tier2_skill entries in evolution_ledger: {led_body}"
    );

    // 9. Contrastive probe with baseline already passing must NOT forge deltaGain=1:
    //    `domain` rejects (409) while `invariant` accepts with deltaGain=0.
    let (st_dom_zero, dom_zero_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-zero-gain",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "domain-zero-gain",
            "candidateKind": "domain",
            "maxProbes": 1,
            "summary": "No real gain over baseline",
            "skillMd": "# Domain Zero\nKeep baseline.",
            "experienceMd": "## Findings\nBaseline already passed.",
            "probeCases": [{
                "caseId": "c-pass",
                "prompt": "check",
                "expectedSignal": "ok",
                "baselinePassed": true,
                "candidatePassed": true,
                "observation": "baseline already passed"
            }]
        })),
    );
    assert_eq!(st_dom_zero, 409, "{dom_zero_body}");

    let (st_inv_zero, inv_zero_body) = admin_call(
        port,
        "POST",
        "/api/skills/probe",
        Some(&json!({
            "executionContext": {
                "kind": "async_worker_hand",
                "taskId": "task-vm-inv-hold",
                "sandboxKind": "linux_worker_vm"
            },
            "skillId": "invariant-hold",
            "candidateKind": "invariant",
            "maxProbes": 1,
            "summary": "Hold passing invariant without regression",
            "skillMd": "# Invariant Hold\nCheck cleanly.",
            "experienceMd": "## Findings\nPreserves passing invariant.",
            "probeCases": [{
                "caseId": "c-pass",
                "prompt": "check",
                "expectedSignal": "ok",
                "baselinePassed": true,
                "candidatePassed": true,
                "observation": "invariant maintained"
            }]
        })),
    );
    assert_eq!(st_inv_zero, 200, "{inv_zero_body}");
    assert_eq!(inv_zero_body["skill"]["gateSummary"]["deltaGain"], 0);
    assert_eq!(inv_zero_body["skill"]["gateSummary"]["deltaHurt"], 0);
}
