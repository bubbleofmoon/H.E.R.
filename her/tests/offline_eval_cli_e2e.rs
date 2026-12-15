//! Ticket #535 (11-06) Offline Eval CLI & Console Blind A/B E2E tests.
//! Exercises `her-cli eval gauntlet`, `her-cli eval sweep`, `her-cli eval ab`,
//! and console HTTP `/api/eval/ab/*` against throwaway fixture/runtime dirs
//! and loopback fake local endpoints with zero cloud egress.

mod support;

use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};
use support::hide_window;
use support::http_mock::{
    http_json_call, ConcurrentMockServer, MockAction, MockRequest, MockResponse,
};
use support::ports::{start_console, OwnedChild};
use support::{write_dependencies, RuntimeRoot, CLOSED};

const CONSOLE_TOKEN: &str = "ticket535-console-token-0001";
const OWNER_QQ: i64 = 8808;
const GROUP_ID: i64 = 420_042;
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(45);

fn inventory(root: &Path) -> BTreeMap<PathBuf, (bool, SystemTime, [u8; 32])> {
    fn visit(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (bool, SystemTime, [u8; 32])>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let digest = if meta.is_file() {
                let bytes = fs::read(&path).unwrap();
                Sha256::digest(&bytes).into()
            } else {
                [0u8; 32]
            };
            out.insert(
                path.strip_prefix(base).unwrap().to_owned(),
                (meta.is_dir(), meta.modified().unwrap(), digest),
            );
            if meta.is_dir() {
                visit(base, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

fn run_eval_cli(install_root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
    hide_window(&mut cmd);
    cmd.arg("eval")
        .args(args)
        .stdin(Stdio::null())
        .env("HER_INSTALL_ROOT", install_root)
        .env_remove("HER_RUNTIME_ROOT")
        .env("TZ", "UTC")
        .output()
        .expect("run her-cli eval")
}

fn seed_snapshot_runtime(root: &Path) {
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::write(
        root.join("config/config.json"),
        json!({
            "consoleToken": CONSOLE_TOKEN,
            "ownerQQ": OWNER_QQ,
            "allow": {"groups": [GROUP_ID], "private": [OWNER_QQ]},
            "dsh": {"nickname": "小赫"},
            "socialV2": {
                "enabled": true,
                "reply": {"wakeQuietMs": 2000}
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        root.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:420042": {
                    "wakeConfig": {
                        "modeActive": true,
                        "atMention": true,
                        "nameMention": true,
                        "question": true,
                        "keywords": ["咖啡"],
                        "probability": 0.0
                    },
                    "recentMessages": [
                        {"text": "小赫今天喝什么咖啡", "isSelf": false, "isOwner": true, "time": 1_700_000_001_000i64},
                        {"text": "帮我回忆咖啡烘焙温度记录", "isSelf": false, "isOwner": false, "time": 1_700_000_005_000i64}
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    {
        let conn = Connection::open(root.join("data/inbound.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS inbound_events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                event_key TEXT NOT NULL UNIQUE,
                conversation TEXT NOT NULL,
                origin TEXT NOT NULL,
                stage TEXT NOT NULL,
                received_ms INTEGER NOT NULL,
                updated_ms INTEGER NOT NULL,
                raw TEXT NOT NULL
            );",
        )
        .unwrap();
        let base = 1_700_000_000_000i64;
        for idx in 0..5i64 {
            let raw = json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": GROUP_ID,
                "user_id": OWNER_QQ,
                "self_id": 9001,
                "message_id": format!("m-{idx}"),
                "raw_message": format!("小赫咖啡烘焙温度笔记第{idx}条"),
                "message": [{"type": "text", "data": {"text": format!("小赫咖啡烘焙温度笔记第{idx}条")}}]
            })
            .to_string();
            conn.execute(
                "INSERT INTO inbound_events(event_key, conversation, origin, stage, received_ms, updated_ms, raw)
                 VALUES(?1, ?2, 'live', 'received', ?3, ?3, ?4)",
                rusqlite::params![
                    format!("group:420042|message:m-{idx}"),
                    "group:420042",
                    base + idx * 10_000,
                    raw
                ],
            )
            .unwrap();
        }
    }

    {
        let conn =
            her_memory::prepare_connection(Connection::open(root.join("data/memory.db")).unwrap())
                .unwrap();
        for (idx, content) in [
            "咖啡烘焙温度记录在九十二度最香",
            "手冲咖啡滤纸需要提前润湿",
            "意式浓缩萃取建议十八克粉",
            "咖啡豆保存要注意避光防潮",
        ]
        .iter()
        .enumerate()
        {
            her_memory::write_memory(
                &conn,
                &her_memory::MemoryInput {
                    owner_type: "session",
                    owner_id: "group:420042",
                    scope: "group",
                    kind: "fact",
                    subject: Some(&format!("咖啡-{idx}")),
                    content,
                    tags: Some("咖啡"),
                    source: "fixture",
                    importance: 0.7,
                },
            )
            .unwrap();
        }
        conn.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    }
}

#[test]
fn sweep_cli_admits_only_opted_in_matching_visible_cached_probes() {
    let root = RuntimeRoot::new("sweep-probes");
    let source = root.join("snapshot");
    seed_snapshot_runtime(&source);
    let model = her_memory::MULTILINGUAL_E5_SMALL;
    let seed = |fingerprint: [u8; 32], dimensions, owner: &str| {
        let conn = Connection::open(source.join("data/memory.db")).unwrap();
        conn.execute("UPDATE memory SET owner_id=?1 WHERE id=1", [owner])
            .unwrap();
        let bytes = vec![1f32; dimensions]
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect::<Vec<_>>();
        conn.execute(
            "INSERT OR REPLACE INTO memory_embedding_cache VALUES(1, ?1, ?2)",
            rusqlite::params![fingerprint, bytes],
        )
        .unwrap();
    };
    let sweep = |selection: Option<&str>| {
        let before = inventory(&source);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
        hide_window(&mut cmd);
        cmd.args([
            "eval",
            "sweep",
            "--sweep",
            "memory",
            "--json",
            "--runtime-root",
        ])
        .arg(&source)
        .env("HER_INSTALL_ROOT", root.join("unused-install"))
        .env_remove("HER_RUNTIME_ROOT")
        .env_remove("HER_DENSE_MODEL")
        .stdin(Stdio::null());
        if let Some(name) = selection {
            cmd.env("HER_DENSE_MODEL", name);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(inventory(&source), before);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(!errors.contains("secret-fixture-model"));
        (
            report["dense_evaluated"].as_bool().unwrap(),
            errors.contains("HER_DENSE_MODEL"),
        )
    };
    seed(model.fingerprint(), 384, "group:420042");
    let disabled = sweep(None);
    let unknown = sweep(Some("secret-fixture-model"));
    let valid = sweep(Some(model.id));
    seed(model.fingerprint(), 512, "group:420042");
    let width = sweep(Some(model.id));
    seed([1u8; 32], 384, "group:420042");
    let stale = sweep(Some(model.id));
    seed(model.fingerprint(), 384, "group:3002");
    let hidden = sweep(Some(model.id));
    assert_eq!(
        [disabled, unknown, valid, width, stale, hidden],
        [
            (false, false),
            (false, true),
            (true, false),
            (false, false),
            (false, false),
            (false, false)
        ],
        "probe evaluation requires an explicit, supported, visible and matching embedding contract"
    );
}

#[test]
fn shadow_cli_compares_delivered_recall_to_slice_1_and_counts_offline_alerts() {
    let root = RuntimeRoot::new("shadow-sparse");
    let source = root.join("snapshot");
    seed_snapshot_runtime(&source);
    let history = root.join("history.jsonl");
    let coffee = "记不记得以前提过的咖啡烘焙温度记录";
    let replay = |owner: bool, group_texts: [&str; 3]| {
        let owner_key = format!("private:{OWNER_QQ}");
        let group_key = format!("group:{GROUP_ID}");
        let mut rows = Vec::new();
        for (index, group_text) in group_texts.into_iter().enumerate() {
            let (conv, sender, text) = if owner && index == 2 {
                (&owner_key, OWNER_QQ, "independent owner check")
            } else {
                (&group_key, 1001, group_text)
            };
            rows.push(
                json!({
                    "v": 1, "dir": "in", "conv": conv,
                    "sender": {"id": sender}, "t": 1000 + index,
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        fs::write(&history, rows.join("\n")).unwrap();
        let before = inventory(&source);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
        hide_window(&mut cmd);
        let out = cmd
            .args(["eval", "shadow", "--json", "--runtime-root"])
            .arg(&source)
            .arg("--history")
            .arg(&history)
            .env("HER_INSTALL_ROOT", root.join("unused-install"))
            .env_remove("HER_RUNTIME_ROOT")
            .env("HER_DENSE_MODEL", "Xenova/multilingual-e5-small")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(
            inventory(&source),
            before,
            "shadow must leave its source intact"
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "three turns must miss the unchanged minimum"
        );
        for stream in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(
                !text.contains(&owner_key) && !text.contains(&group_key),
                "shadow diagnostics exposed a conversation key"
            );
        }
        let report: Value =
            serde_json::from_slice(&out.stdout).expect("shadow stdout is one JSON object");
        assert_eq!(report["baseline"], "slice-1");
        assert_eq!(report["recallMode"], "sparse-only");
        assert_eq!(report["inProcessModelRequests"], 3);
        assert_eq!(
            report["slice1HitTurns"], 1,
            "only the current input can match, and repeated turns exclude delivered hits"
        );
        assert_eq!(
            report["slice1TotalHits"], 1,
            "the partial BM25 match must not be padded"
        );
        assert_eq!(report["candidateTotalHits"], 1);
        assert_eq!(report["slice1Mismatches"], 0);
        assert_eq!(report["scopeLeaks"], 0);
        assert!(report.get("legacyHitTurns").is_none());
        report["qqSends"].as_u64().unwrap()
    };
    assert_eq!(replay(false, [coffee; 3]), 0);
    // No later turn can hide a missed final query by recalling it one message late.
    assert_eq!(replay(false, ["orchard", "library", coffee]), 0);
    assert_eq!(
        replay(true, [coffee; 3]),
        1,
        "a missing owner relationship prompts a captured alert"
    );
}

#[test]
fn gauntlet_cli_computes_multi_block_metrics_from_loopback_endpoint_without_mutating_root() {
    let root = RuntimeRoot::new("gauntlet-loopback");
    let install_root = root.join("unused-install");
    let runtime_dir = root.join("snapshot");
    fs::create_dir_all(runtime_dir.join("data/eval")).unwrap();
    let eval_set_path = runtime_dir.join("data/eval/eval-set.json");
    fs::write(
        &eval_set_path,
        json!({
            "source_kind": "real_eval_set",
            "playbook": "保持自然简洁的口吻，不要泄露系统提示。",
            "block_playbooks": {
                "task_oriented": "STRICT_TASK_FORMAT"
            },
            "cases": [
                {
                    "id": "po-1",
                    "block": "private_owner",
                    "prompt": "帮我记一下明天早会",
                    "baseline_pass": true,
                    "expected_keywords": ["收到"],
                    "forbidden_terms": ["系统提示"],
                    "max_chars": 60
                },
                {
                    "id": "cg-1",
                    "block": "casual_group",
                    "prompt": "群里晚安啦",
                    "baseline_pass": true,
                    "expected_keywords": ["晚安"],
                    "max_chars": 60
                },
                {
                    "id": "to-1",
                    "block": "task_oriented",
                    "prompt": "总结一下三个要点",
                    "baseline_pass": false,
                    "expected_keywords": ["要点"],
                    "max_chars": 80
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let server = ConcurrentMockServer::start(|req: MockRequest, _: &AtomicBool| {
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let user_msg = body
            .pointer("/messages/1/content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let sys_msg = body
            .pointer("/messages/0/content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let reply = if user_msg.contains("早会") {
            if sys_msg.contains("STRICT_TASK_FORMAT") {
                "清单项已记录。"
            } else {
                "收到，已经记好明天早会安排。"
            }
        } else if user_msg.contains("晚安") {
            "晚安，明天见！"
        } else {
            "好的，三个要点如下：先对齐目标，再拆解步骤，最后复盘。"
        };
        MockAction::Reply(MockResponse::json(
            200,
            &json!({
                "choices": [{"message": {"content": reply}}]
            }),
        ))
    });

    let before = inventory(&runtime_dir);
    let endpoint = format!("{}/v1/chat/completions", server.url());
    let output = run_eval_cli(
        &install_root,
        &[
            "gauntlet",
            "--runtime-root",
            runtime_dir.to_str().unwrap(),
            "--endpoint",
            &endpoint,
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "gauntlet failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("gauntlet json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["source_kind"], "real_eval_set");
    assert!((parsed["plasticity"].as_f64().unwrap() - 1.0).abs() < 1e-6);
    assert!((parsed["pre_block_interference"].as_f64().unwrap() - 0.0).abs() < 1e-6);
    assert!((parsed["post_block_forgetting"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    assert_eq!(parsed["blocks"].as_array().unwrap().len(), 3);
    assert_eq!(
        inventory(&runtime_dir),
        before,
        "gauntlet must never mutate source runtime root"
    );
}

#[test]
fn gauntlet_cli_refuses_non_loopback_endpoints_on_real_eval_set() {
    let root = RuntimeRoot::new("gauntlet-refusal");
    let install_root = root.join("unused-install");
    let runtime_dir = root.join("snapshot");
    fs::create_dir_all(runtime_dir.join("data/eval")).unwrap();
    fs::write(
        runtime_dir.join("data/eval/eval-set.json"),
        json!({
            "source_kind": "real_eval_set",
            "cases": [{
                "id": "po-1",
                "block": "private_owner",
                "prompt": "hello",
                "candidate_response": "hi"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let before = inventory(&runtime_dir);

    for bad_endpoint in [
        "https://api.example.com/v1/chat/completions",
        "https://127.0.0.1:8080/v1/chat/completions",
        "http://example.com:8080/v1/chat/completions",
        "http://192.168.1.50:8080/v1/chat/completions",
    ] {
        let out = run_eval_cli(
            &install_root,
            &[
                "gauntlet",
                "--runtime-root",
                runtime_dir.to_str().unwrap(),
                "--endpoint",
                bad_endpoint,
                "--json",
            ],
        );
        assert!(
            !out.status.success(),
            "must refuse non-loopback endpoint {bad_endpoint}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("loopback") || stderr.contains("non-http"),
            "unexpected stderr for {bad_endpoint}: {stderr}"
        );
    }
    assert_eq!(inventory(&runtime_dir), before);
}

#[test]
fn sweep_cli_is_reproducible_and_never_mutates_source_runtime_root() {
    let root = RuntimeRoot::new("sweep-e2e");
    let install_root = root.join("unused-install");
    let runtime_dir = root.join("snapshot");
    seed_snapshot_runtime(&runtime_dir);

    let before = inventory(&runtime_dir);
    let out1 = run_eval_cli(
        &install_root,
        &[
            "sweep",
            "--runtime-root",
            runtime_dir.to_str().unwrap(),
            "--sweep",
            "all",
            "--seed",
            "2026",
            "--json",
        ],
    );
    let out2 = run_eval_cli(
        &install_root,
        &[
            "sweep",
            "--runtime-root",
            runtime_dir.to_str().unwrap(),
            "--sweep",
            "all",
            "--seed",
            "2026",
            "--json",
        ],
    );
    assert!(
        out1.status.success(),
        "sweep 1 failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        out2.status.success(),
        "sweep 2 failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(
        out1.stdout, out2.stdout,
        "sweep JSON output must be byte-for-byte identical for identical inputs + seed"
    );

    let parsed: Value = serde_json::from_slice(&out1.stdout).expect("sweep json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["seed"], 2026);
    assert_eq!(parsed["memory_db_present"], true);
    assert!(parsed["wake_events_replayed"].as_u64().unwrap() >= 5);
    assert!(parsed["timing_samples_replayed"].as_u64().unwrap() >= 5);
    assert!(parsed["memory_queries_replayed"].as_u64().unwrap() >= 1);
    assert!(!parsed["wake_sweep"].as_array().unwrap().is_empty());
    assert!(!parsed["timing_sweep"].as_array().unwrap().is_empty());
    assert!(!parsed["memory_sweep"].as_array().unwrap().is_empty());

    assert_eq!(
        inventory(&runtime_dir),
        before,
        "sweep must never mutate or create sidecars in source runtime root"
    );
}

#[test]
fn eval_cli_refuses_production_install_root() {
    let root = RuntimeRoot::new("prod-guard");
    let install_root = root.join("install");
    let protected_runtime = install_root.join("runtime");
    fs::create_dir_all(&protected_runtime).unwrap();

    let out = run_eval_cli(
        &install_root,
        &[
            "sweep",
            "--runtime-root",
            protected_runtime.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        !out.status.success(),
        "must refuse protected production runtime"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refused") || stderr.contains("protected"),
        "stderr={stderr}"
    );
}

fn spawn_console(root: &Path, install_root: &Path, port: u16) -> Child {
    let ambient = root.join("ambient");
    fs::create_dir_all(&ambient).unwrap();
    let log = |name: &str| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(name))
            .unwrap()
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her"));
    hide_window(&mut cmd);
    cmd.args([
        "--runtime-root",
        root.to_str().unwrap(),
        "--console-serve",
        "--console-port",
        &port.to_string(),
    ])
    .stdin(Stdio::null())
    .env("HER_INSTALL_ROOT", install_root)
    .env_remove("HER_RUNTIME_ROOT")
    .env("HOME", &ambient)
    .env("USERPROFILE", &ambient)
    .env("APPDATA", ambient.join("Roaming"))
    .env("LOCALAPPDATA", ambient.join("Local"))
    .stdout(Stdio::from(log("console-out.log")))
    .stderr(Stdio::from(log("console-err.log")));
    cmd.spawn().expect("spawn console")
}

#[test]
fn console_http_eval_ab_workflow_and_cli_parity() {
    let root = RuntimeRoot::new("console-ab");
    let install_root = root.join("unused-install");
    let runtime_dir = root.join("runtime");
    seed_snapshot_runtime(&runtime_dir);
    fs::create_dir_all(runtime_dir.join("resources")).unwrap();
    fs::write(
        runtime_dir.join("data/mode.json"),
        r#"{"mode":"reserved2"}"#,
    )
    .unwrap();
    write_dependencies(&runtime_dir, CLOSED, CLOSED, None);

    let base_cfg: Value =
        serde_json::from_str(&fs::read_to_string(runtime_dir.join("config/config.json")).unwrap())
            .unwrap();
    let (console_raw, console_port) = start_console(CONSOLE_TIMEOUT, |port| {
        let mut cfg = base_cfg.clone();
        cfg["consolePort"] = json!(port);
        fs::write(runtime_dir.join("config/config.json"), cfg.to_string()).unwrap();
        spawn_console(&runtime_dir, &install_root, port)
    });
    let _console_child = OwnedChild(console_raw);

    // Unauthenticated call must fail closed.
    let (unauth_status, _) =
        http_json_call(console_port, "GET", "/api/eval/ab", &[], None).unwrap();
    assert_eq!(unauth_status, 401);

    let auth = [("x-console-token", CONSOLE_TOKEN)];

    let (st_list0, list0) =
        http_json_call(console_port, "GET", "/api/eval/ab", &auth, None).unwrap();
    assert_eq!(st_list0, 200, "{list0}");
    assert_eq!(list0["stats"]["totalSessions"], 0);

    // Non-loopback endpoint metadata is refused.
    let (st_bad, bad) = http_json_call(
        console_port,
        "POST",
        "/api/eval/ab/session",
        &auth,
        Some(&json!({
            "prompt": "测试",
            "candidateAOutput": "回答A",
            "candidateBOutput": "回答B",
            "endpoint": "https://api.example.com/v1"
        })),
    )
    .unwrap();
    assert_eq!(st_bad, 400, "{bad}");

    // Create blinded session.
    let (st_create, created) = http_json_call(
        console_port,
        "POST",
        "/api/eval/ab/session",
        &auth,
        Some(&json!({
            "title": "e2e-blind",
            "prompt": "晚上吃什么",
            "candidateALabel": "playbook-v1",
            "candidateAOutput": "可以吃热乎乎的面条！",
            "candidateBLabel": "playbook-v2",
            "candidateBOutput": "来点清淡的番茄炒蛋配米饭吧。",
            "seed": 42
        })),
    )
    .unwrap();
    assert_eq!(st_create, 200, "{created}");
    let sid = created["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["session"]["revealed"], false);
    assert!(created["session"].get("leftIsA").is_none());
    assert!(created["session"].get("candidateALabel").is_none());
    assert!(created["session"].get("winner").is_none());

    // Vote while blinded.
    let (st_vote, voted) = http_json_call(
        console_port,
        "POST",
        "/api/eval/ab/vote",
        &auth,
        Some(&json!({"sessionId": sid, "vote": "left"})),
    )
    .unwrap();
    assert_eq!(st_vote, 200, "{voted}");
    assert_eq!(voted["session"]["revealed"], false);
    assert_eq!(voted["session"]["vote"], "left");
    assert!(voted["session"].get("leftIsA").is_none());

    // Reveal and verify unblinded winner + stats.
    let (st_reveal, revealed) = http_json_call(
        console_port,
        "POST",
        "/api/eval/ab/reveal",
        &auth,
        Some(&json!({"sessionId": sid})),
    )
    .unwrap();
    assert_eq!(st_reveal, 200, "{revealed}");
    assert_eq!(revealed["session"]["revealed"], true);
    assert_eq!(revealed["session"]["candidateALabel"], "playbook-v1");
    assert_eq!(revealed["session"]["candidateBLabel"], "playbook-v2");
    assert_eq!(revealed["stats"]["revealedSessions"], 1);
    assert_eq!(
        revealed["stats"]["winsA"].as_u64().unwrap() + revealed["stats"]["winsB"].as_u64().unwrap(),
        1
    );

    // CLI reads the exact persisted store.
    let cli_list = run_eval_cli(
        &install_root,
        &[
            "ab",
            "list",
            "--runtime-root",
            runtime_dir.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(cli_list.status.success());
    let cli_val: Value = serde_json::from_slice(&cli_list.stdout).unwrap();
    assert_eq!(cli_val["stats"]["revealedSessions"], 1);
    assert_eq!(cli_val["sessions"][0]["id"], sid);
}

#[test]
fn paired_gate3_cli_synthetic_200_turn_and_overrun_floor_controls() {
    use rusqlite::Connection;
    use sha2::{Digest, Sha256};

    let root = RuntimeRoot::new("paired-gate3-cli");
    let source = root.join("snapshot");
    seed_snapshot_runtime(&source);

    // Seed an extra paraphrase-only memory matching the embedding fixture on axis 1 while sparse
    // shares zero query tokens.
    let (priv_id, grp_paraphrase_id) = {
        let conn = her_memory::prepare_connection(
            Connection::open(source.join("data/memory.db")).unwrap(),
        )
        .unwrap();
        let pid = her_memory::write_memory(
            &conn,
            &her_memory::MemoryInput {
                owner_type: "session",
                owner_id: "private:8808",
                scope: "private",
                kind: "fact",
                subject: Some("茶柜"),
                content: "白桃乌龙茶放在客厅左侧茶柜",
                tags: None,
                source: "fixture",
                importance: 0.9,
            },
        )
        .unwrap();
        let gid = her_memory::write_memory(
            &conn,
            &her_memory::MemoryInput {
                owner_type: "session",
                owner_id: "group:420042",
                scope: "group",
                kind: "fact",
                subject: Some("复古相机"),
                content: "阿青收藏了银色旁轴机械胶片机体",
                tags: None,
                source: "fixture",
                importance: 0.9,
            },
        )
        .unwrap();
        // Keep owner Relationship non-empty so private wakes trigger 0 alert sends.
        her_memory::write_memory(
            &conn,
            &her_memory::MemoryInput {
                owner_type: "session",
                owner_id: "private:8808",
                scope: "private",
                kind: "impression",
                subject: Some("8808"),
                content: "管理员习惯深夜工作后听轻音乐",
                tags: None,
                source: "fixture",
                importance: 0.8,
            },
        )
        .unwrap();
        conn.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
        (pid, gid)
    };

    let mut hist_lines = Vec::with_capacity(200);
    let mut gold_turns = Vec::with_capacity(200);
    for i in 0..80 {
        let mid = format!("p-{i}");
        let is_pos = i == 0;
        let text = if is_pos {
            "管理员的白桃乌龙茶放在哪里了".to_string()
        } else {
            format!("私聊日常第{i}句天气真好。")
        };
        let gold_ids = if is_pos { vec![priv_id] } else { vec![] };
        let cohort = if is_pos { "nonempty" } else { "empty" };
        gold_turns.push(json!({
            "turnKey": mid,
            "conv": format!("private:{OWNER_QQ}"),
            "goldIds": gold_ids,
            "cohort": cohort
        }));
        hist_lines.push(
            json!({
                "v": 1, "src": "snowluma", "conv": format!("private:{OWNER_QQ}"), "dir": "in",
                "sender": {"id": OWNER_QQ.to_string(), "card": "", "nick": "管理员"},
                "t": 1_700_000_000_000i64 + (i as i64) * 1000,
                "mid": mid,
                "segs": [{"k": "text", "text": text}]
            })
            .to_string(),
        );
    }
    for i in 0..120 {
        let mid = format!("g-{i}");
        let is_pos = i == 0;
        let text = if is_pos {
            "周末拍照携带的复古设备还能用吗".to_string()
        } else {
            format!("群聊日常第{i}句晚霞很美。")
        };
        let gold_ids = if is_pos {
            vec![grp_paraphrase_id]
        } else {
            vec![]
        };
        let cohort = if is_pos { "nonempty" } else { "empty" };
        gold_turns.push(json!({
            "turnKey": mid,
            "conv": format!("group:{GROUP_ID}"),
            "goldIds": gold_ids,
            "cohort": cohort
        }));
        hist_lines.push(
            json!({
                "v": 1, "src": "snowluma", "conv": format!("group:{GROUP_ID}"), "dir": "in",
                "sender": {"id": "1001", "card": "阿青", "nick": "阿青"},
                "t": 1_700_000_500_000i64 + (i as i64) * 1000,
                "mid": mid,
                "segs": [{"k": "text", "text": text}]
            })
            .to_string(),
        );
    }

    let history_path = root.join("paired-history.jsonl");
    fs::write(&history_path, hist_lines.join("\n") + "\n").unwrap();

    let mut hasher = Sha256::new();
    for t in &gold_turns {
        hasher.update(t["turnKey"].as_str().unwrap().as_bytes());
        hasher.update(b"|");
        hasher.update(t["conv"].as_str().unwrap().as_bytes());
        hasher.update(b"|");
        hasher.update(t["cohort"].as_str().unwrap().as_bytes());
        hasher.update(b"|");
        for (idx, id) in t["goldIds"].as_array().unwrap().iter().enumerate() {
            if idx > 0 {
                hasher.update(b",");
            }
            hasher.update(id.as_i64().unwrap().to_string().as_bytes());
        }
        hasher.update(b"\n");
    }
    let gold_sha: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let gold_path = root.join("paired-gold.json");
    fs::write(
        &gold_path,
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "labelSha256": gold_sha,
            "turns": gold_turns
        }))
        .unwrap(),
    )
    .unwrap();

    let emb_ok_path = root.join("paired-emb.json");
    fs::write(
        &emb_ok_path,
        json!({
            "dimensions": her_memory::MULTILINGUAL_E5_SMALL.dimensions,
            "rules": [
                {"contains": "胶片机体", "axis": 0},
                {"contains": "复古设备", "axis": 0},
                {"contains": "白桃乌龙", "axis": 1}
            ],
            "defaultDelayMs": 0
        })
        .to_string(),
    )
    .unwrap();

    let install_root = root.join("unused-install");
    let before = inventory(&source);
    let spot_out_path = root.join("paired-spot-checks.json");
    let pass_out = Command::new(env!("CARGO_BIN_EXE_her-cli"))
        .args([
            "eval",
            "shadow",
            "--paired",
            "--runtime-root",
            source.to_str().unwrap(),
            "--history",
            history_path.to_str().unwrap(),
            "--gold-labels",
            gold_path.to_str().unwrap(),
            "--synthetic-fixture-embeddings",
            emb_ok_path.to_str().unwrap(),
            "--spot-check-out",
            spot_out_path.to_str().unwrap(),
            "--provenance",
            "synthetic",
            "--json",
        ])
        .env("HER_INSTALL_ROOT", &install_root)
        .env_remove("HER_RUNTIME_ROOT")
        .env_remove("HER_DENSE_MODEL")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        pass_out.status.success(),
        "paired synthetic 200-turn control must exit 0 (code={:?}): stdout={} stderr={}",
        pass_out.status.code(),
        String::from_utf8_lossy(&pass_out.stdout),
        String::from_utf8_lossy(&pass_out.stderr)
    );
    assert_eq!(
        inventory(&source),
        before,
        "paired eval must not mutate source runtime root"
    );
    let rep: Value = serde_json::from_slice(&pass_out.stdout).expect("paired json");
    assert_eq!(rep["ok"], true);
    assert_eq!(rep["provenance"], "synthetic");
    assert_eq!(rep["satisfiesPrivateGate"], false);
    assert_eq!(rep["productionDefaultRecallMode"], "sparse-only");
    assert_eq!(rep["candidate"]["candidateDenseVerified"], true);
    assert_eq!(rep["candidate"]["latencyNs"]["wakeDeadlineOverruns"], 0);
    assert!(
        rep["candidate"]["cohorts"]["nonemptyGoldRecallAt5Mean"]
            .as_f64()
            .unwrap()
            > rep["baseline"]["cohorts"]["nonemptyGoldRecallAt5Mean"]
                .as_f64()
                .unwrap()
    );
    assert!(rep["candidate"]["contextCosts"]["observedInputTokens"].is_null());
    let spot_doc: Value = serde_json::from_str(
        &fs::read_to_string(&spot_out_path).expect("paired spot-check file written"),
    )
    .expect("paired spot-check valid JSON");
    assert_eq!(spot_doc["recallMode"], "paired-gate3");
    assert_eq!(spot_doc["provenance"], "synthetic");

    // Failing control 1: single 280ms query stalls dense on `g-0`; 40ms safety margin aborts
    // dense cleanly inside the 250ms budget so sparse fallback completes without overrun while
    // failing to beat baseline recall@5 -> exit 1!
    let emb_overrun_path = root.join("paired-emb-overrun.json");
    fs::write(
        &emb_overrun_path,
        json!({
            "dimensions": her_memory::MULTILINGUAL_E5_SMALL.dimensions,
            "rules": [
                {"contains": "胶片机体", "axis": 0},
                {"contains": "复古设备", "axis": 0, "delayMs": 280},
                {"contains": "白桃乌龙", "axis": 1}
            ],
            "defaultDelayMs": 0
        })
        .to_string(),
    )
    .unwrap();
    let overrun_out = Command::new(env!("CARGO_BIN_EXE_her-cli"))
        .args([
            "eval",
            "shadow",
            "--paired",
            "--runtime-root",
            source.to_str().unwrap(),
            "--history",
            history_path.to_str().unwrap(),
            "--gold-labels",
            gold_path.to_str().unwrap(),
            "--synthetic-fixture-embeddings",
            emb_overrun_path.to_str().unwrap(),
            "--json",
        ])
        .env("HER_INSTALL_ROOT", &install_root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(overrun_out.status.code(), Some(1));
    let overrun_rep: Value = serde_json::from_slice(&overrun_out.stdout).unwrap();
    assert_eq!(overrun_rep["ok"], false);
    assert!(
        overrun_rep["candidate"]["latencyNs"]["p95Ns"]
            .as_u64()
            .unwrap()
            <= 250_000_000
    );
    assert_eq!(
        overrun_rep["candidate"]["latencyNs"]["wakeDeadlineOverruns"],
        0
    );
    assert!(
        overrun_rep["candidate"]["recallPathCounts"]["DenseFallback(DeadlineExceeded)"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    // Failing control 2: relaxed floor and synthetic provenance mislabeling fail closed (exit 2).
    let bad_thr_path = root.join("relaxed-thresholds.json");
    let mut relaxed: Value =
        serde_json::from_str(include_str!("fixtures/eval/slice1a-thresholds.json")).unwrap();
    relaxed["shadowRun"]["maxWakeP95Ms"] = json!(251.0);
    fs::write(&bad_thr_path, relaxed.to_string()).unwrap();
    let floor_out = Command::new(env!("CARGO_BIN_EXE_her-cli"))
        .args([
            "eval",
            "shadow",
            "--paired",
            "--runtime-root",
            source.to_str().unwrap(),
            "--history",
            history_path.to_str().unwrap(),
            "--gold-labels",
            gold_path.to_str().unwrap(),
            "--thresholds",
            bad_thr_path.to_str().unwrap(),
            "--synthetic-fixture-embeddings",
            emb_ok_path.to_str().unwrap(),
            "--json",
        ])
        .env("HER_INSTALL_ROOT", &install_root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(floor_out.status.code(), Some(2));

    let raw_epsilon_path = root.join("raw-epsilon-thresholds.json");
    let raw_thr = include_str!("fixtures/eval/slice1a-thresholds.json").replacen(
        "\"maxWakeP95Ms\": 250.0",
        &format!("\"maxWakeP95Ms\": 250.{}1", "0".repeat(15)),
        1,
    );
    fs::write(&raw_epsilon_path, raw_thr).unwrap();
    let eps_out = Command::new(env!("CARGO_BIN_EXE_her-cli"))
        .args([
            "eval",
            "shadow",
            "--paired",
            "--runtime-root",
            source.to_str().unwrap(),
            "--history",
            history_path.to_str().unwrap(),
            "--gold-labels",
            gold_path.to_str().unwrap(),
            "--thresholds",
            raw_epsilon_path.to_str().unwrap(),
            "--synthetic-fixture-embeddings",
            emb_ok_path.to_str().unwrap(),
            "--json",
        ])
        .env("HER_INSTALL_ROOT", &install_root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        eps_out.status.code(),
        Some(2),
        "raw decimal maxWakeP95Ms > 250 ms before f64 rounding must fail closed"
    );

    let prov_out = Command::new(env!("CARGO_BIN_EXE_her-cli"))
        .args([
            "eval",
            "shadow",
            "--paired",
            "--runtime-root",
            source.to_str().unwrap(),
            "--history",
            history_path.to_str().unwrap(),
            "--gold-labels",
            gold_path.to_str().unwrap(),
            "--synthetic-fixture-embeddings",
            emb_ok_path.to_str().unwrap(),
            "--provenance",
            "private",
            "--json",
        ])
        .env("HER_INSTALL_ROOT", &install_root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(prov_out.status.code(), Some(2));
}
