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
    let replay = |owner: bool, group_texts: [&str; 3], sample: bool| {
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
        let before = inventory(&root);
        let spot = root.join("single-spot-checks.json");
        let mut cmd = shadow_command(&root);
        if sample {
            cmd.arg("--spot-check-out").arg(&spot);
        }
        let out = cmd
            .arg("--history")
            .arg(&history)
            .env("HER_DENSE_MODEL", "Xenova/multilingual-e5-small")
            .output()
            .unwrap();
        let mut after = inventory(&root);
        if sample {
            assert!(after
                .remove(Path::new("single-spot-checks.json"))
                .is_some_and(|entry| !entry.0));
        }
        assert_eq!(
            after, before,
            "shadow changed inputs or created unexpected artifacts"
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "three turns must miss the unchanged minimum"
        );
        assert_public_streams(&out);
        let report: Value =
            serde_json::from_slice(&out.stdout).expect("shadow stdout is one JSON object");
        assert_fields(&report, "ok thresholdsVersion approvalStatus recallMode turnsSelected
            turnsReplayed privateTurns groupTurns skippedHistoryLines migrationStatus migratedCards
            privateLeakPatterns qqSends scopeLeaks identityDrops unexpectedDeferrals duplicateRecallsPerGen
            maxRecalledItemsSeen baseline inProcessModelRequests slice1HitTurns slice1TotalHits
            candidateHitTurns candidateTotalHits slice1Mismatches spotCheckCount failures");
        if sample {
            let doc: Value = serde_json::from_slice(&fs::read(&spot).unwrap()).unwrap();
            assert_fields(
                &doc,
                "artifactClass audience publishable recallMode sampleCount samples",
            );
            assert_eq!(doc["artifactClass"], "private-spot-check");
            assert_eq!(doc["audience"], "private-local-only");
            assert_eq!(doc["publishable"], false);
            assert_eq!(doc["recallMode"], "sparse-only");
            let samples = assert_spot_samples(&doc, "sampleCount", "samples");
            assert_eq!(report["spotCheckCount"], samples.len());
            assert_eq!(samples.len(), 1);
            let row = &samples[0];
            assert!(row["conversationKind"] == "group" && row["query"] == coffee);
            assert!(row["candidateIds"] == json!([1]));
            let hits = row["slice1Hits"].as_array().unwrap();
            assert_eq!(hits.len(), 1);
            assert!(
                hits[0]["id"] == 1
                    && hits[0]["kind"] == "fact"
                    && hits[0]["scope"] == "group"
                    && hits[0]["content"] == "咖啡烘焙温度记录在九十二度最香"
            );
            fs::remove_file(&spot).unwrap();
        } else {
            assert_eq!(report["spotCheckCount"], 0);
            assert!(!spot.exists());
        }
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
    assert_eq!(replay(false, [coffee; 3], true), 0);
    // No later turn can hide a missed final query by recalling it one message late.
    assert_eq!(replay(false, ["orchard", "library", coffee], false), 0);
    assert_eq!(
        replay(true, [coffee; 3], false),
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

fn label_digest(turns: &[Value]) -> String {
    let mut hash = Sha256::new();
    for turn in turns {
        for key in ["turnKey", "conv", "cohort"] {
            hash.update(turn[key].as_str().unwrap().as_bytes());
            hash.update(b"|");
        }
        for (index, id) in turn["goldIds"].as_array().unwrap().iter().enumerate() {
            if index != 0 {
                hash.update(b",");
            }
            hash.update(id.as_i64().unwrap().to_string().as_bytes());
        }
        hash.update(b"\n");
    }
    format!("{:x}", hash.finalize())
}

fn shadow_command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
    hide_window(&mut cmd);
    cmd.args(["eval", "shadow", "--json", "--runtime-root"])
        .arg(root.join("snapshot"))
        .current_dir(root)
        .env("TMP", root)
        .env("TEMP", root)
        .env("TMPDIR", root)
        .env_remove("HER_TEST_PAIRED_TRACE")
        .env("HER_INSTALL_ROOT", root.join("unused-install"))
        .env("HER_TEST_BLOCK_PUBLIC_HOSTS", "1")
        .env_remove("HER_RUNTIME_ROOT")
        .env_remove("HER_DENSE_MODEL")
        .stdin(Stdio::null());
    cmd
}

fn paired_cli(root: &Path, embeddings: &Path, extra: &[&str]) -> Output {
    run_pair(root, embeddings, extra, false)
}

fn run_pair(root: &Path, embeddings: &Path, extra: &[&str], trace: bool) -> Output {
    let mut command = shadow_command(root);
    if trace {
        command.env("HER_TEST_PAIRED_TRACE", "1");
    }
    let out = command
        .args(["--paired", "--history"])
        .arg(root.join("paired-history.jsonl"))
        .arg("--gold-labels")
        .arg(root.join("paired-gold.json"))
        .arg("--synthetic-fixture-embeddings")
        .arg(embeddings)
        .args(extra)
        .output()
        .unwrap_or_else(|_| panic!("paired CLI launch failed"));
    assert_public_streams(&out);
    out
}

fn assert_public_streams(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(stream).expect("CLI output must be UTF-8");
        for marker in [
            CONSOLE_TOKEN,
            "private:8808",
            "group:420042",
            "\"8808\"",
            "\"1001\"",
            "\"420042\"",
            "label-turn-",
            "sensitive-cohort",
            "sensitive-query",
            "私聊日常",
            "群聊日常",
            "管理员",
            "阿青",
            "白桃乌龙",
            "左侧茶柜",
            "复古设备",
            "胶片机体",
            "深夜工作",
            "咖啡烘焙",
            "paired-spot-checks.json",
            "single-spot-checks.json",
            "private-spot-check",
            "independent owner check",
            "orchard",
            "library",
        ] {
            assert!(
                !text.contains(marker),
                "ordinary CLI output exposed fixture data"
            );
        }
        for (prefix, count) in [("p", 80), ("g", 120)] {
            for index in 0..count {
                assert!(
                    !text.contains(&format!("{prefix}-{index}")),
                    "ordinary CLI output exposed a turn key"
                );
            }
        }
    }
}

fn assert_fields(value: &Value, names: &str) {
    let fields = value.as_object().expect("expected an output object");
    assert_eq!(
        fields.len(),
        names.split_whitespace().count(),
        "unexpected output field count"
    );
    for name in names.split_whitespace() {
        assert!(
            fields.contains_key(name),
            "missing required output field {name}"
        );
    }
}

fn assert_spot_samples<'a>(doc: &'a Value, count: &str, samples: &str) -> &'a [Value] {
    let rows = doc[samples]
        .as_array()
        .expect("expected a private sample list");
    assert!(!rows.is_empty() && rows.len() <= 20);
    assert!(doc[count] == rows.len());
    for row in rows {
        assert_fields(row, "conversationKind query candidateIds slice1Hits");
        assert!(matches!(
            row["conversationKind"].as_str(),
            Some("group" | "private")
        ));
        assert!(row["query"].as_str().is_some_and(|text| !text.is_empty()));
        let ids = row["candidateIds"].as_array().unwrap();
        assert!(ids.len() <= 5 && ids.iter().all(|id| id.as_i64().is_some_and(|n| n > 0)));
        for hit in row["slice1Hits"].as_array().unwrap() {
            assert_fields(hit, "id kind scope content score");
            assert!(hit["id"].as_i64().is_some_and(|n| n > 0));
            assert!(hit["content"].as_str().is_some_and(|text| !text.is_empty()));
            assert!(hit["score"].as_f64().is_some_and(f64::is_finite));
        }
    }
    rows
}

// Only fixed labels, typed counts and complete allowlisted trace lines reach a panic.
fn arm_detail(report: &Value, arm: &str, stderr: &[u8]) -> String {
    let data = &report[arm];
    let latency = &data["latencyNs"];
    let paths = &data["recallPathCounts"];
    let mut alerts = 0u64;
    let mut denied = 0u64;
    let mut stages = std::collections::BTreeSet::new();
    let mut inferred = std::collections::BTreeSet::new();
    let prefix = format!("[paired-test] {arm} ");
    for line in stderr.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        match line.trim_end_matches('\r').strip_prefix(&prefix) {
            Some("admitted-alert") => alerts += 1,
            Some("denied-send") => denied += 1,
            Some(
                code @ ("history-reader" | "history-cues" | "history-directory" | "briefing-plan"
                | "memory-open" | "memory-identity" | "relationship" | "sparse-snapshot"
                | "unknown"),
            ) => {
                stages.insert(code);
            }
            Some(code @ ("handoff" | "selection")) => {
                inferred.insert(code);
            }
            _ => {}
        }
    }
    if stages.is_empty() {
        stages = inferred;
    }
    let stage = if stages.is_empty() {
        "?".to_owned()
    } else {
        stages.into_iter().collect::<Vec<_>>().join(",")
    };
    let sources = if data["qqSends"].as_u64() == Some(alerts + denied) {
        format!("alerts={alerts} denied={denied}")
    } else {
        "alerts=? denied=?".to_owned()
    };
    let count = |value: &Value| value.as_u64().map_or_else(|| "?".into(), |n| n.to_string());
    let gaps = latency["gaps"]
        .as_array()
        .map_or_else(|| "?".into(), |g| g.len().to_string());
    format!(
        "{arm} sends={} {sources} stage={stage} timeout={} unavailable={} dense-deadline={} \
         gaps={gaps} overruns={} identity={} scope={} deferred={} duplicate={} parity={} verified={:?}",
        count(&data["qqSends"]),
        count(&paths["SparseTimeout"]),
        count(&paths["SparseUnavailable"]),
        count(&paths["DenseFallback(DeadlineExceeded)"]),
        count(&latency["wakeDeadlineOverruns"]),
        count(&data["identityDrops"]),
        count(&data["scopeLeaks"]),
        count(&data["unexpectedDeferrals"]),
        count(&data["duplicateRecallsPerGen"]),
        count(&data["slice1Mismatches"]),
        data["candidateDenseVerified"].as_bool(),
    )
}

fn paired_verdict(out: &Output, delayed: bool, labels: &str) -> Result<Value, String> {
    let case = if delayed { "delayed" } else { "ordinary" };
    let exit = out.status.code();
    let failure = |report: &Value, category: &str| {
        format!(
            "paired {case} exit={exit:?} {category}\n{}\n{}",
            arm_detail(report, "baseline", &out.stderr),
            arm_detail(report, "candidate", &out.stderr)
        )
    };
    let Ok(report) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Err(failure(&Value::Null, "invalid-report"));
    };
    let failures = report["failures"].as_array();
    let missed_gain = failures.is_some_and(|list| {
        list.iter().any(|f| {
            f.as_str().is_some_and(|s| {
                s.starts_with("nonempty-gold mean recall@5 did not strictly improve (")
            })
        })
    });
    let candidate = &report["candidate"];
    let mean = |arm: &str| report[arm]["cohorts"]["nonemptyGoldRecallAt5Mean"].as_f64();
    let expected_score = if delayed {
        missed_gain
            && failures.is_some_and(|list| list.len() == 1)
            && candidate["latencyNs"]["p95Ns"]
                .as_u64()
                .is_some_and(|n| n <= 250_000_000)
            && candidate["recallPathCounts"]["DenseFallback(DeadlineExceeded)"]
                .as_u64()
                .is_some_and(|n| n >= 1)
    } else {
        failures.is_some_and(Vec::is_empty)
            && mean("candidate")
                .zip(mean("baseline"))
                .is_some_and(|(c, b)| c > b)
    };
    if exit == Some(i32::from(delayed))
        && report["ok"] == !delayed
        && candidate["candidateDenseVerified"] == true
        && expected_score
        && valid_paired_report(&report, labels).is_some()
    {
        return Ok(report);
    }
    let category = if failures.is_none() || !report["ok"].is_boolean() {
        "invalid-report"
    } else if failures.is_some_and(|list| list.len() > usize::from(missed_gain)) {
        "gate-failure"
    } else if !delayed && missed_gain {
        "no-recall-gain"
    } else if exit != Some(i32::from(delayed)) {
        "unexpected-exit"
    } else {
        "unexpected-report"
    };
    Err(failure(&report, category))
}

// Validate the child without formatting any rejected key or value.
fn valid_paired_report(report: &Value, labels: &str) -> Option<()> {
    fn fields(value: &Value, names: &str) -> Option<()> {
        let map = value.as_object()?;
        (map.len() == names.split_whitespace().count()
            && names.split_whitespace().all(|name| map.contains_key(name)))
        .then_some(())
    }
    fields(report, "ok thresholdsVersion approvalStatus provenance satisfiesPrivateGate
        productionDefaultRecallMode replayId snapshotSha256 syntheticEmbeddingsSha256 labelSha256 frozenCandidateParams
        maxWakeP95Ns turnsSelected baseline candidate deltas failures")?;
    fields(
        &report["frozenCandidateParams"],
        "denseOnlyMaxDistance denseOnlyMinGap",
    )?;
    fields(
        &report["deltas"],
        "nonemptyGoldRecallAt5Gain emptyGoldFalsePositiveRateDelta
        wakeP95DeltaNs estimatedMaterialTokensDelta estimatedPromptTokensDelta",
    )?;
    let digest = report["snapshotSha256"].as_str()?;
    if digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        || report["labelSha256"] != labels
        || report["turnsSelected"] != 200
        || report["provenance"] != "synthetic"
        || report["satisfiesPrivateGate"] != false
        || report["productionDefaultRecallMode"] != "sparse-only"
    {
        return None;
    }
    for arm in ["baseline", "candidate"] {
        let data = &report[arm];
        fields(
            data,
            "arm recallMode migrationStatus turnsReplayed qqSends scopeLeaks
            identityDrops unexpectedDeferrals duplicateRecallsPerGen maxRecalledItemsSeen
            maxMaterialTokensSeen slice1Mismatches candidateDenseVerified recallPathCounts
            latencyNs contextCosts cohorts",
        )?;
        if data["arm"] != arm
            || data["turnsReplayed"] != 200
            || [
                "qqSends",
                "scopeLeaks",
                "identityDrops",
                "unexpectedDeferrals",
                "duplicateRecallsPerGen",
            ]
            .iter()
            .any(|&name| data[name] != 0)
            || (arm == "baseline" && data["slice1Mismatches"] != 0)
            || data["maxRecalledItemsSeen"].as_u64()? > 5
            || data["maxMaterialTokensSeen"].as_u64()? > 1000
        {
            return None;
        }
        let latency = &data["latencyNs"];
        fields(
            latency,
            "measuredWakes p50Ns p95Ns maxNs wakeDeadlineOverruns samples gaps",
        )?;
        let measured = latency["measuredWakes"].as_u64()?;
        let samples = latency["samples"].as_array()?;
        if samples.len() as u64 != measured
            || measured < 200
            || !latency["gaps"].as_array()?.is_empty()
            || latency["wakeDeadlineOverruns"] != 0
            || latency["maxNs"].as_u64()? > 250_000_000
        {
            return None;
        }
        let mut last = 0;
        for sample in samples {
            fields(sample, "turn elapsedNs path overrun")?;
            let turn = sample["turn"].as_u64()?;
            if turn < last
                || !(1..=200).contains(&turn)
                || sample["elapsedNs"].as_u64()? > 250_000_000
                || sample["overrun"] != false
                || !sample["path"].is_string()
            {
                return None;
            }
            last = turn;
        }
        let paths = data["recallPathCounts"].as_object()?;
        if !paths.keys().all(|key| {
            matches!(
                key.as_str(),
                "VerifiedEmpty"
                    | "SparseSuccess"
                    | "HybridSuccess"
                    | "DenseFallback(Disabled)"
                    | "DenseFallback(NotConfigured)"
                    | "DenseFallback(Busy)"
                    | "DenseFallback(DeadlineExceeded)"
                    | "DenseFallback(Unavailable)"
                    | "DenseFallback(SnapshotChanged)"
            )
        }) || paths
            .values()
            .try_fold(0u64, |sum, n| sum.checked_add(n.as_u64()?))?
            != measured
        {
            return None;
        }
        let costs = &data["contextCosts"];
        fields(costs, "estimatedMaterialTokensTotal maxMaterialTokensSeen
            estimatedPromptTokensTotal estimatedToolSchemaTokensTotal estimatedRepeatedPrefixTokens estimatedUniquePromptTokens
            observedInputTokens observedCachedInputTokens observedOutputTokens")?;
        let cohorts = &data["cohorts"];
        fields(
            cohorts,
            "nonemptyGoldTurns nonemptyGoldHitTurns
            nonemptyGoldRecallAt5Mean nonemptyGoldIrrelevantItems emptyGoldTurns
            emptyGoldFalsePositiveTurns emptyGoldFalsePositiveRate",
        )?;
        if cohorts["nonemptyGoldTurns"] != 2
            || cohorts["emptyGoldTurns"] != 198
            || costs["estimatedPromptTokensTotal"].as_u64()?
                != costs["estimatedRepeatedPrefixTokens"]
                    .as_u64()?
                    .checked_add(costs["estimatedUniquePromptTokens"].as_u64()?)?
            || [
                "observedInputTokens",
                "observedCachedInputTokens",
                "observedOutputTokens",
            ]
            .iter()
            .any(|&field| !costs[field].is_null())
        {
            return None;
        }
    }
    Some(())
}

enum BadGold {
    SensitiveCohort,
    Reordered,
    MissingChecksum,
}

fn seed_paired_inputs(root: &Path) -> (PathBuf, Vec<Value>) {
    seed_pair(root, false)
}

fn seed_pair(root: &Path, include_owner: bool) -> (PathBuf, Vec<Value>) {
    seed_snapshot_runtime(&root.join("snapshot"));
    let mut turns = Vec::new();
    let mut history = String::new();
    for index in 0..2 {
        let key = format!("label-turn-{index}");
        let (conv, sender) = if include_owner && index == 1 {
            (format!("private:{OWNER_QQ}"), OWNER_QQ.to_string())
        } else {
            (format!("group:{GROUP_ID}"), "1001".to_owned())
        };
        let text = if index == 0 {
            "咖啡烘焙温度记录"
        } else {
            "sensitive-query"
        };
        let event = json!({
            "v": 1, "dir": "in", "conv": conv, "sender": {"id": sender},
            "t": 1000 + index, "mid": key, "segs": [{"k":"text","text":text}]
        });
        history.push_str(&event.to_string());
        history.push('\n');
        turns.push(json!({
            "turnKey": key, "conv": conv,
            "goldIds": if index == 0 { vec![1] } else { vec![] },
            "cohort": if index == 0 { "nonempty" } else { "empty" }
        }));
    }
    fs::write(root.join("paired-history.jsonl"), history).unwrap();
    let embeddings = root.join("embeddings.json");
    fs::write(
        &embeddings,
        json!({
            "dimensions": her_memory::MULTILINGUAL_E5_SMALL.dimensions, "rules": []
        })
        .to_string(),
    )
    .unwrap();
    (embeddings, turns)
}

fn seed_two_turn_replay(root: &Path) -> PathBuf {
    let (embeddings, turns) = seed_paired_inputs(root);
    let document = json!({"version": 1, "turns": turns, "labelSha256": label_digest(&turns)});
    fs::write(root.join("paired-gold.json"), document.to_string()).unwrap();
    embeddings
}

#[test]
fn r6_replay_synthetic_passages_do_not_reuse_real_model_cache_entries() {
    let root = RuntimeRoot::new("paired-cache-identity");
    let embeddings = seed_two_turn_replay(&root);
    let model = her_memory::MULTILINGUAL_E5_SMALL;
    let fixture =
        json!({"dimensions":model.dimensions, "rules":[{"contains":"sensitive-query", "axis":0}]})
            .to_string();
    fs::write(&embeddings, &fixture).unwrap();
    let source = root.join("snapshot/data/memory.db");
    let run = || {
        let before = inventory(&root);
        let out = paired_cli(&root, &embeddings, &[]);
        assert_eq!(inventory(&root), before, "replay mutated the source");
        assert_eq!(
            out.status.code(),
            Some(1),
            "two turns must reach the scorer"
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let id = {
        let conn = Connection::open(&source).unwrap();
        her_memory::write_memory(
            &conn,
            &her_memory::MemoryInput {
                owner_type: "session",
                owner_id: "group:420042",
                scope: "group",
                kind: "fact",
                subject: None,
                content: "山谷深处有一棵柏树",
                tags: None,
                source: "fixture",
                importance: 0.9,
            },
        )
        .unwrap()
    };
    let clean = run();
    {
        let conn = Connection::open(&source).unwrap();
        let mut vector = vec![0f32; model.dimensions];
        vector[0] = 1.0;
        let bytes = vector
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect::<Vec<_>>();
        conn.execute(
            "INSERT OR REPLACE INTO memory_embedding_cache VALUES(?1,?2,?3)",
            rusqlite::params![id, model.fingerprint(), bytes],
        )
        .unwrap();
    }
    let cached = run();
    assert_eq!(
        clean["candidate"]["cohorts"]["emptyGoldFalsePositiveTurns"],
        0
    );
    assert_eq!(
        cached["candidate"]["cohorts"], clean["candidate"]["cohorts"],
        "a real-model cache entry changed a synthetic decision"
    );
    let digest = format!("{:x}", Sha256::digest(fixture.as_bytes()));
    assert_eq!(cached["syntheticEmbeddingsSha256"], digest);
    fs::write(&embeddings, format!("{fixture}\n")).unwrap();
    let changed = run();
    assert_ne!(changed["syntheticEmbeddingsSha256"], digest);
    assert_ne!(changed["replayId"], cached["replayId"]);
    assert_eq!(changed["snapshotSha256"], cached["snapshotSha256"]);
}

#[test]
fn r6_replay_context_includes_the_submitted_tool_menu_once() {
    let root = RuntimeRoot::new("paired-menu-cost");
    let embeddings = seed_two_turn_replay(&root);
    let out = paired_cli(&root, &embeddings, &[]);
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    for arm in ["baseline", "candidate"] {
        let cost = &report[arm]["contextCosts"];
        let schema = cost["estimatedToolSchemaTokensTotal"]
            .as_u64()
            .expect("missing schema cost");
        let repeated = cost["estimatedRepeatedPrefixTokens"].as_u64().unwrap();
        let total = cost["estimatedPromptTokensTotal"].as_u64().unwrap();
        assert!(schema > 0 && total >= schema);
        assert!(
            repeated >= schema / 2,
            "the repeated menu is part of the prefix"
        );
        assert_eq!(
            total,
            repeated + cost["estimatedUniquePromptTokens"].as_u64().unwrap()
        );
        assert!(
            cost["observedInputTokens"].is_null() && cost["observedCachedInputTokens"].is_null()
        );
    }
}

#[test]
fn r6_replay_rejects_duplicate_gold_fields_without_creating_a_sample() {
    let root = RuntimeRoot::new("paired-duplicate-field");
    let embeddings = seed_two_turn_replay(&root);
    let labels = root.join("paired-gold.json");
    let original = fs::read_to_string(&labels).unwrap();
    let sample = root.join("unpublished.json");
    for key in ["goldIds", "turns", "labelSha256"] {
        let tag = format!("\"{key}\":");
        let raw = original.replacen(&tag, &format!("{tag}null,{tag}"), 1);
        assert_ne!(original, raw);
        fs::write(&labels, raw).unwrap();
        let before = inventory(&root);
        let out = paired_cli(
            &root,
            &embeddings,
            &["--spot-check-out", sample.to_str().unwrap()],
        );
        assert_eq!(out.status.code(), Some(2));
        assert!(!sample.exists());
        assert_eq!(inventory(&root), before);
    }
}

#[test]
fn r6_replay_file_only_blacklist_changes_both_arms_without_mutating_the_source() {
    let root = RuntimeRoot::new("paired-blacklist");
    let embeddings = seed_two_turn_replay(&root);
    let replay = || {
        let before = inventory(&root);
        let out = paired_cli(&root, &embeddings, &["--replay-id", "fixed-policy-test"]);
        assert_eq!(inventory(&root), before);
        assert_eq!(
            out.status.code(),
            Some(1),
            "small fixture must reach scoring"
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["turnsSelected"], 2);
        assert_eq!(report["replayId"], "fixed-policy-test");
        report
    };
    let visible = replay();
    fs::write(
        root.join("snapshot/config/model-text-blacklist.json"),
        json!({"strip":["咖啡烘焙温度记录"]}).to_string(),
    )
    .unwrap();
    let hidden = replay();
    for arm in ["baseline", "candidate"] {
        assert_eq!(visible[arm]["cohorts"]["nonemptyGoldHitTurns"], 1);
        assert_eq!(
            hidden[arm]["cohorts"]["nonemptyGoldHitTurns"], 0,
            "{arm} recalled a cue hidden only by the source blacklist"
        );
        assert_eq!(hidden[arm]["maxRecalledItemsSeen"], 0);
    }
    assert_ne!(visible["snapshotSha256"], hidden["snapshotSha256"]);
    assert_eq!(hidden["snapshotSha256"], replay()["snapshotSha256"]);
}

#[test]
fn r6_replay_identity_binds_effective_configuration_and_persona() {
    let root = RuntimeRoot::new("paired-policy-identity");
    let embeddings = seed_two_turn_replay(&root);
    let persona = root.join("persona.json");
    let mut doc: Value =
        serde_json::from_str(include_str!("fixtures/persona/xiaojingyu-v1.json")).unwrap();
    fs::write(&persona, doc.to_string()).unwrap();
    let digest = || {
        let before = inventory(&root);
        let out = paired_cli(
            &root,
            &embeddings,
            &[
                "--replay-id",
                "fixed-identity-test",
                "--persona",
                persona.to_str().unwrap(),
            ],
        );
        assert_eq!(inventory(&root), before);
        assert_eq!(out.status.code(), Some(1));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["replayId"], "fixed-identity-test");
        report["snapshotSha256"].as_str().unwrap().to_owned()
    };
    let initial = digest();
    let config = root.join("snapshot/config/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    cfg["socialV2"]["context"] = json!({"stripFromModelText": ["sensitive-query"]});
    fs::write(&config, cfg.to_string()).unwrap();
    let filtered = digest();
    assert_ne!(
        initial, filtered,
        "changed policy was not bound to the replay"
    );
    doc["name"] = json!("测试角色");
    fs::write(&persona, doc.to_string()).unwrap();
    assert_ne!(
        filtered,
        digest(),
        "changed persona was not bound to the replay"
    );
}

#[test]
fn r6_replay_refuses_unverifiable_blacklists_without_a_report_or_sample() {
    let root = RuntimeRoot::new("paired-refused-blacklist");
    let embeddings = seed_two_turn_replay(&root);
    let policy = root.join("snapshot/config/model-text-blacklist.json");
    let sample = root.join("samples/paired-spot-checks.json");
    let reject = || {
        let before = inventory(&root);
        let out = paired_cli(
            &root,
            &embeddings,
            &["--spot-check-out", sample.to_str().unwrap()],
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "unverified blacklist reached scoring"
        );
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8(out.stderr).unwrap().contains("blacklist"));
        assert_eq!(inventory(&root), before);
    };
    for bytes in [
        b"not-json".to_vec(),
        json!({"strip": ["sensitive-query", false]})
            .to_string()
            .into_bytes(),
        vec![b' '; 64 * 1024 + 1],
    ] {
        fs::write(&policy, bytes).unwrap();
        reject();
    }
    fs::remove_file(&policy).unwrap();
    fs::create_dir(&policy).unwrap();
    reject();
}

#[test]
fn r6_replay_checks_submitted_short_private_and_clipped_foreign_ids_against_reader_grants() {
    let root = RuntimeRoot::new("paired-scope-evidence");
    let embeddings = seed_two_turn_replay(&root);
    let (granted, private, foreign) = {
        let conn = her_memory::prepare_connection(
            Connection::open(root.join("snapshot/data/memory.db")).unwrap(),
        )
        .unwrap();
        conn.execute("UPDATE memory SET archived=1", []).unwrap();
        let store = her_memory::MemoryStore::from_prepared_connection(conn, None);
        let write = |owner_id: &str, scope: &str, content: &str| {
            her_memory::write_memory(
                store.conn(),
                &her_memory::MemoryInput {
                    owner_type: "session",
                    owner_id,
                    scope,
                    kind: "fact",
                    subject: Some("咖啡烘焙温度记录"),
                    content,
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                },
            )
            .unwrap()
        };
        let allowed = write("group:73", "group", "共享记录");
        let short = write("group:420042", "private", "短记录");
        let clipped = write("group:74", "group", &"隔离记录".repeat(45));
        store
            .admin()
            .grant(
                "session",
                "group:420042",
                "session",
                "group:73",
                "read",
                "fixture",
            )
            .unwrap();
        // A group has no personal reader. An empty person key grants it nothing.
        store
            .admin()
            .grant("person", "", "session", "group:74", "read", "fixture")
            .unwrap();
        store
            .conn()
            .execute_batch("PRAGMA journal_mode=DELETE;")
            .unwrap();
        (allowed, short, clipped)
    };
    let sample = root.join("paired-spot-checks.json");
    let source = root.join("snapshot");
    let before = inventory(&source);
    let out = paired_cli(
        &root,
        &embeddings,
        &["--spot-check-out", sample.to_str().unwrap()],
    );
    assert_eq!(inventory(&source), before);
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let doc: Value = serde_json::from_slice(&fs::read(&sample).unwrap()).unwrap();
    for arm in ["baseline", "candidate"] {
        let rows =
            assert_spot_samples(&doc, &format!("{arm}SampleCount"), &format!("{arm}Samples"));
        let ids: Vec<_> = rows
            .iter()
            .flat_map(|row| row["candidateIds"].as_array().unwrap())
            .collect();
        assert!(ids.iter().any(|id| id.as_i64() == Some(granted)));
        let disallowed = ids
            .iter()
            .filter(|id| {
                matches!(
                    id.as_i64(), Some(value) if value == private || value == foreign
                )
            })
            .count();
        assert_eq!(disallowed, 0, "{arm} submitted out-of-scope Material");
        assert_eq!(
            report[arm]["scopeLeaks"], disallowed,
            "{arm} must count every submitted item outside the group grant"
        );
    }
}

#[test]
fn r6_replay_refuses_a_card_whose_evidence_cannot_be_verified() {
    let root = RuntimeRoot::new("paired-card-evidence");
    let embeddings = seed_two_turn_replay(&root);
    {
        let conn = Connection::open(root.join("snapshot/data/memory.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO impression_cards(id,person_id,scope,active_version,updated_at)
               VALUES(1,'44','private:44',1,1);
             INSERT INTO impression_card_versions(id,card_id,version,summary,provenance,status,created_at)
               VALUES(1,1,1,'sensitive-query','inference','active',1);
             INSERT INTO impression_card_evidence(card_version_id,conversation,scope,quote,created_at)
               VALUES(1,'private:44','private',x'ff',1);",
        ).unwrap();
    }
    let before = inventory(&root);
    let out = paired_cli(&root, &embeddings, &[]);
    assert_eq!(inventory(&root), before);
    assert_eq!(
        out.status.code(),
        Some(2),
        "unreadable card evidence reached scoring"
    );
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr).unwrap().contains("card"));
}

fn assert_rejected_gold(case: BadGold) {
    let root = RuntimeRoot::new("paired-invalid-labels");
    let (embeddings, mut turns) = seed_paired_inputs(&root);
    match case {
        BadGold::SensitiveCohort => turns[0]["cohort"] = json!("sensitive-cohort"),
        BadGold::Reordered => turns.reverse(),
        BadGold::MissingChecksum => {}
    }
    let mut document = json!({"version": 1, "turns": turns});
    if !matches!(case, BadGold::MissingChecksum) {
        document["labelSha256"] = json!(label_digest(&turns));
    }
    fs::write(root.join("paired-gold.json"), document.to_string()).unwrap();
    let spot = root.join("samples/paired-spot-checks.json");
    let before = inventory(&root);
    let out = paired_cli(
        &root,
        &embeddings,
        &["--spot-check-out", spot.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(2), "invalid labels reached scoring");
    assert!(
        out.stdout.is_empty(),
        "rejected input must not produce a report"
    );
    let diagnostic = std::str::from_utf8(&out.stderr)
        .unwrap()
        .to_ascii_lowercase();
    let reason = match case {
        BadGold::SensitiveCohort => diagnostic.contains("invalid gold cohort"),
        BadGold::Reordered => diagnostic.contains("order"),
        BadGold::MissingChecksum => {
            diagnostic.contains("checksum") || diagnostic.contains("sha-256")
        }
    };
    assert!(reason, "the CLI must identify the rejected gold-label rule");
    assert!(diagnostic.len() <= 512 && diagnostic.lines().count() == 1);
    assert_eq!(
        inventory(&root),
        before,
        "rejected labels changed the fixture or created an artifact"
    );
}

#[test]
fn paired_cli_rejects_sensitive_cohort_without_disclosing_labels() {
    assert_rejected_gold(BadGold::SensitiveCohort);
}

#[test]
fn paired_cli_rejects_reordered_labels_with_a_valid_checksum() {
    assert_rejected_gold(BadGold::Reordered);
}

#[test]
fn paired_cli_rejects_labels_without_a_checksum() {
    assert_rejected_gold(BadGold::MissingChecksum);
}

#[test]
fn r6_replay_cli_runs_independent_synthetic_score_checks_without_runtime_inputs() {
    let root = RuntimeRoot::new("synthetic-score-checks");
    let before = inventory(&root);
    let run = |extra: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_her-cli"));
        hide_window(&mut command);
        command
            .current_dir(root.path())
            .args(["eval", "shadow", "--synthetic-score-checks", "--json"])
            .args(extra)
            .env("HER_INSTALL_ROOT", root.join("unused-install"))
            .env("HER_TEST_BLOCK_PUBLIC_HOSTS", "1")
            .env_remove("HER_RUNTIME_ROOT")
            .env_remove("HER_DENSE_MODEL")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let output = run(&[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "missing standalone synthetic scorer proof"
    );
    assert_public_streams(&output);
    assert_eq!(
        run(&[]).stdout,
        output.stdout,
        "scorer checks must be deterministic"
    );
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_fields(&doc, "artifactClass provenance satisfiesPrivateGate cases");
    assert_eq!(doc["artifactClass"], "synthetic-score-checks");
    assert_eq!(doc["provenance"], "synthetic");
    assert_eq!(doc["satisfiesPrivateGate"], false);
    let cases = &doc["cases"];
    let pass = &cases["pass"];
    assert_eq!(pass["ok"], true);
    assert_eq!(pass["failures"], json!([]));
    assert!(valid_paired_report(pass, pass["labelSha256"].as_str().unwrap()).is_some());
    assert_eq!(pass["maxWakeP95Ns"], 250_000_000);
    assert_eq!(pass["frozenCandidateParams"]["denseOnlyMaxDistance"], 0.153);
    assert_eq!(pass["frozenCandidateParams"]["denseOnlyMinGap"], 0.010);
    assert_eq!(
        pass["baseline"]["cohorts"]["nonemptyGoldRecallAt5Mean"],
        0.25
    );
    let cohort = &pass["candidate"]["cohorts"];
    assert_eq!(cohort["nonemptyGoldRecallAt5Mean"], 0.3);
    assert_eq!(cohort["nonemptyGoldIrrelevantItems"], 1);
    assert_eq!(cohort["emptyGoldTurns"], 198);
    assert_eq!(cohort["emptyGoldFalsePositiveTurns"], 0);
    assert_eq!(cohort["emptyGoldFalsePositiveRate"], 0.0);
    for (case, reason, count) in [
        ("shortReplay", "below minTurns", 2),
        ("noPositiveGold", "missing positive", 1),
        ("noEmptyGold", "missing positive", 1),
        ("noRecallGain", "did not strictly improve", 1),
        ("emptyGoldRise", "false-positive rate increased", 1),
        ("singleOverrun", "wake_deadline_overruns", 1),
        ("slowP95", "wake p95", 2),
        ("telemetry", "incomplete paired measurements", 1),
        ("missingReceipt", "incomplete paired measurements", 2),
        ("sparseUnavailable", "SparseUnavailable", 1),
        ("sparseTimeout", "SparseTimeout", 1),
        ("repeatedId", "duplicate_recalls_per_gen", 1),
        ("send", "qq_sends", 1),
        ("scope", "scope_leaks", 1),
        ("identity", "identity_drops", 1),
        ("items", "max_recalled_items_seen", 1),
        ("tokens", "max_material_tokens_seen", 1),
        ("deferred", "unexpected_deferrals", 1),
        ("noHybrid", "unverified candidate", 1),
        ("parity", "independent sparse", 1),
    ] {
        let value = &cases[case];
        assert_eq!(value["ok"], false, "{case} was accepted");
        assert_eq!(value["provenance"], "synthetic");
        assert_eq!(value["satisfiesPrivateGate"], false);
        assert_eq!(value["productionDefaultRecallMode"], "sparse-only");
        let failures = value["failures"].as_array().unwrap();
        assert_eq!(failures.len(), count, "{case} had unrelated failures");
        assert!(
            failures
                .iter()
                .any(|f| f.as_str().unwrap().contains(reason)),
            "{case} did not identify {reason}"
        );
    }
    for (case, reason) in [
        ("pairOrder", "pairing mismatch"),
        ("pairDuplicate", "pairing mismatch"),
        ("pairCount", "turn count mismatch"),
        ("pairConversation", "pairing mismatch"),
    ] {
        assert_fields(&cases[case], "error");
        assert!(
            cases[case]["error"].as_str().unwrap().contains(reason),
            "{case} reached scoring"
        );
    }
    assert_eq!(cases["shortReplay"]["turnsSelected"], 199);
    assert_eq!(
        cases["noPositiveGold"]["candidate"]["cohorts"]["nonemptyGoldTurns"],
        0
    );
    assert_eq!(
        cases["noEmptyGold"]["candidate"]["cohorts"]["emptyGoldTurns"],
        0
    );
    let latency = &cases["singleOverrun"]["candidate"]["latencyNs"];
    assert_eq!(latency["measuredWakes"], 200);
    assert_eq!(latency["wakeDeadlineOverruns"], 1);
    assert_eq!(latency["maxNs"], 250_000_001);
    assert!(latency["p95Ns"].as_u64().unwrap() <= 250_000_000);
    let slow = &cases["slowP95"]["candidate"]["latencyNs"];
    assert_eq!(slow["p95Ns"], 250_000_001);
    assert_eq!(slow["wakeDeadlineOverruns"], 11);
    let timed = &cases["telemetry"]["candidate"]["latencyNs"];
    assert_eq!(timed["samples"].as_array().unwrap().len(), 199);
    assert_eq!(
        timed["gaps"],
        json!([{"turn":3, "reason":"missing timing"}])
    );
    let missing = &cases["missingReceipt"]["candidate"]["latencyNs"];
    assert_eq!(missing["samples"].as_array().unwrap().len(), 200);
    assert_eq!(missing["samples"][2]["path"], "SparseUnavailable");
    assert_eq!(
        missing["gaps"],
        json!([{"turn":3,"reason":"missing confirmation"}])
    );
    let unavailable = &cases["sparseUnavailable"]["candidate"]["latencyNs"]["samples"];
    assert_eq!(unavailable[199]["turn"], 200);
    assert_eq!(unavailable[199]["path"], "SparseUnavailable");
    let timeout = &cases["sparseTimeout"]["candidate"];
    assert_eq!(timeout["latencyNs"]["measuredWakes"], 200);
    assert_eq!(timeout["recallPathCounts"]["SparseTimeout"], 1);
    assert_eq!(timeout["latencyNs"]["wakeDeadlineOverruns"], 0);
    let increased = &cases["emptyGoldRise"]["candidate"]["cohorts"];
    assert_eq!(increased["emptyGoldFalsePositiveTurns"], 1);
    assert_eq!(increased["emptyGoldFalsePositiveRate"], 1.0 / 198.0);
    for extra in [
        ["--runtime-root", "unused"],
        ["--provenance", "private"],
        ["--history", "unused"],
        ["--spot-check-out", "unused"],
        ["--thresholds", "unused"],
        ["--gold-labels", "unused"],
        ["--replay-id", "unused"],
        ["--synthetic-fixture-embeddings", "unused"],
        ["--paired", "--json"],
    ] {
        let invalid = run(&extra);
        assert_eq!(invalid.status.code(), Some(2));
        assert!(invalid.stdout.is_empty());
    }
    assert_eq!(inventory(&root), before);
}

#[test]
fn paired_diagnostics_report_alerts_from_the_real_child() {
    let root = RuntimeRoot::new("paired-alert");
    let (embeddings, turns) = seed_pair(&root, true);
    fs::write(
        root.join("paired-gold.json"),
        json!({
            "version":1, "turns":turns, "labelSha256": label_digest(&turns)
        })
        .to_string(),
    )
    .unwrap();

    for trace in [false, true] {
        let out = run_pair(&root, &embeddings, &[], trace);
        assert_eq!(out.status.code(), Some(1));
        let report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("invalid fixture report"));
        let Err(detail) = paired_verdict(&out, false, "control") else {
            panic!("accepted failed pair");
        };
        for arm in ["baseline", "candidate"] {
            assert!(report[arm]["qqSends"] == 1, "missing captured owner alert");
            let counts = if trace && cfg!(all(debug_assertions, feature = "parity-clock")) {
                "alerts=1 denied=0"
            } else {
                "alerts=? denied=?"
            };
            assert!(
                detail.contains(&format!("{arm} sends=1 {counts}")),
                "lost paired alert attribution"
            );
        }
        let Err(delayed) = paired_verdict(&out, true, "control") else {
            panic!("accepted unrelated delayed failure");
        };
        assert!(
            delayed.contains("gate-failure"),
            "expected recall miss hid another failure"
        );
    }
}

#[test]
fn paired_diagnostics_exclude_single_and_unmodeled_runs() {
    let root = RuntimeRoot::new("no-paired-trace");
    let (_, turns) = seed_pair(&root, true);
    fs::write(
        root.join("paired-gold.json"),
        json!({
            "version":1, "turns":turns, "labelSha256": label_digest(&turns)
        })
        .to_string(),
    )
    .unwrap();
    // All inputs are synthetic. There is no dense model selector or resource directory.
    let mut traced = Vec::new();
    for provenance in [None, Some("private"), Some("synthetic")] {
        let mut command = shadow_command(&root);
        command
            .env("HER_TEST_PAIRED_TRACE", "1")
            .arg("--history")
            .arg(root.join("paired-history.jsonl"));
        if let Some(label) = provenance {
            command
                .args(["--paired", "--provenance", label, "--gold-labels"])
                .arg(root.join("paired-gold.json"));
        }
        let out = command
            .output()
            .unwrap_or_else(|_| panic!("fixture launch failed"));
        assert_public_streams(&out);
        assert_eq!(out.status.code(), Some(1));
        let report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("invalid fixture report"));
        if provenance.is_some() {
            assert!(report["baseline"]["qqSends"] == 1 && report["candidate"]["qqSends"] == 1);
        } else {
            assert!(report["qqSends"] == 1);
        }
        if String::from_utf8_lossy(&out.stderr).contains("[paired-test]") {
            traced.push(provenance.unwrap_or("single"));
        }
    }
    assert!(
        traced.is_empty(),
        "trace escaped the opted-in synthetic pair on {traced:?}"
    );
}

#[test]
fn paired_diagnostics_classify_extra_failures_before_expected_recall_loss() {
    let root = RuntimeRoot::new("paired-verdict-controls");
    let mut out = run_eval_cli(&root, &["shadow", "--synthetic-score-checks", "--json"]);
    assert!(out.status.success());
    let doc: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("missing score cases"));
    let cases = &doc["cases"];
    let missed = &cases["noRecallGain"];
    let label = missed["labelSha256"].as_str().unwrap();
    let mut extra = missed.clone();
    extra["failures"]
        .as_array_mut()
        .unwrap()
        .push(json!("another failure"));
    let mut partial = missed.clone();
    partial["ok"] = Value::Null;
    for (report, delayed, expected) in [
        (missed, true, "unexpected-exit"),
        (&extra, true, "gate-failure"),
        (&extra, false, "gate-failure"),
        (&partial, false, "invalid-report"),
    ] {
        out.stdout = report.to_string().into_bytes();
        let Err(detail) = paired_verdict(&out, delayed, label) else {
            panic!("accepted unexpected replay verdict");
        };
        assert!(
            detail.contains(expected),
            "misclassified expected recall miss"
        );
    }
    out = run_eval_cli(
        &root,
        &["shadow", "--synthetic-score-checks", "--json", "--paired"],
    );
    assert_eq!(out.status.code(), Some(2));
    let pass = &cases["pass"];
    out.stdout = pass.to_string().into_bytes();
    let Err(detail) = paired_verdict(&out, false, pass["labelSha256"].as_str().unwrap()) else {
        panic!("accepted wrong exit with passing report");
    };
    assert!(detail.contains("unexpected-exit"));
}

#[test]
fn paired_diagnostics_exclude_untrusted_outputs_and_ambiguous_sources() {
    let root = RuntimeRoot::new("paired-diagnostic-controls");
    let mut out = run_eval_cli(&root, &["shadow", "--synthetic-score-checks", "--json"]);
    assert!(out.status.success());
    let cases: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("missing score cases"));
    let secret = format!(
        "private text {CONSOLE_TOKEN} {} {}",
        "9".repeat(8),
        root.path().display()
    );
    for (case, expected) in [
        ("sparseTimeout", "timeout=1"),
        ("sparseUnavailable", "unavailable=1"),
        ("singleOverrun", "overruns=1"),
        ("noRecallGain", "no-recall-gain"),
        ("telemetry", "gaps=1"),
    ] {
        let mut report = cases["cases"][case].clone();
        report["replayId"] = json!(secret);
        report["candidate"]["arm"] = json!(secret);
        if case != "noRecallGain" {
            report["failures"]
                .as_array_mut()
                .unwrap()
                .push(json!(secret));
        }
        out.stdout = report.to_string().into_bytes();
        out.stderr = format!("{secret}\n[paired-test] candidate {secret}\n[paired-test] candidate selection\n[paired-test] candidate memory-open\n").into_bytes();
        let Err(detail) = paired_verdict(&out, false, "control") else {
            panic!("accepted failed report with exit zero");
        };
        assert!(
            detail.contains(expected) && detail.contains("stage=memory-open"),
            "lost read or score category"
        );
        assert!(
            !detail.contains(&secret) && !detail.contains("stage=selection"),
            "unsafe or contradictory stage"
        );
    }
    out.stdout = cases["cases"]["sparseTimeout"].to_string().into_bytes();
    out.stderr = b"[paired-test] candidate handoff\n[paired-test] candidate selection\n".to_vec();
    let Err(detail) = paired_verdict(&out, false, "control") else {
        panic!("accepted failed read");
    };
    assert!(
        detail.contains("stage=handoff,selection"),
        "lost inferred deadline stage"
    );
    let mut report = cases["cases"]["send"].clone();
    let denied = "[paired-test] candidate denied-send\n";
    for (stderr, counts) in [
        (denied.to_owned(), "alerts=0 denied=1"),
        (denied.repeat(2), "alerts=? denied=?"),
        (format!("{secret}{denied}"), "alerts=? denied=?"),
    ] {
        out.stdout = report.to_string().into_bytes();
        out.stderr = stderr.into_bytes();
        let Err(detail) = paired_verdict(&out, false, "control") else {
            panic!("accepted send");
        };
        assert!(
            detail.contains(&format!("candidate sends=1 {counts}")),
            "invalid send reconciliation"
        );
    }
    report["candidate"]["qqSends"] = json!(secret);
    out.stdout = report.to_string().into_bytes();
    let Err(detail) = paired_verdict(&out, false, "control") else {
        panic!("accepted malformed count");
    };
    assert!(detail.contains("candidate sends=? alerts=? denied=?") && !detail.contains(&secret));
}

#[test]
fn paired_diagnostics_keep_exit_and_safe_stages_without_report() {
    let root = RuntimeRoot::new("paired-missing-report");
    let mut out = run_eval_cli(
        &root,
        &["shadow", "--synthetic-score-checks", "--json", "--paired"],
    );
    assert_eq!(out.status.code(), Some(2));
    out.stderr =
        b"private-text\n[paired-test] baseline memory-open\n[paired-test] candidate private-text\n"
            .to_vec();
    for bytes in [Vec::new(), b"private-text".to_vec()] {
        out.stdout = bytes;
        let Err(detail) = paired_verdict(&out, false, "control") else {
            panic!("accepted invalid report");
        };
        assert!(
            detail.starts_with("paired ordinary exit=Some(2) invalid-report")
                && detail.contains("baseline sends=? alerts=? denied=? stage=memory-open")
                && !detail.contains("private-text"),
            "lost safe evidence on invalid report"
        );
    }
}

#[test]
fn paired_gate3_cli_synthetic_200_turn_and_overrun_floor_controls() {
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

    let gold_sha = label_digest(&gold_turns);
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

    let before = inventory(&root);
    let spot_out_path = root.join("paired-spot-checks.json");
    let pass_out = run_pair(
        &root,
        &emb_ok_path,
        &[
            "--spot-check-out",
            spot_out_path.to_str().unwrap(),
            "--provenance",
            "synthetic",
        ],
        true,
    );
    let rep =
        paired_verdict(&pass_out, false, &gold_sha).unwrap_or_else(|detail| panic!("{detail}"));
    let mut after = inventory(&root);
    assert!(after
        .remove(Path::new("paired-spot-checks.json"))
        .is_some_and(|item| !item.0));
    assert!(
        after == before,
        "sampled replay changed another file or left temporary artifacts"
    );
    let spot = fs::read(&spot_out_path).unwrap_or_else(|_| panic!("missing private sample"));
    let spot_doc: Value =
        serde_json::from_slice(&spot).unwrap_or_else(|_| panic!("invalid private sample"));
    assert_fields(
        &spot_doc,
        "artifactClass audience publishable recallMode provenance replayId
        snapshotSha256 syntheticEmbeddingsSha256 baselineSampleCount baselineSamples candidateSampleCount candidateSamples",
    );
    assert!(spot_doc["artifactClass"] == "private-spot-check");
    assert!(spot_doc["audience"] == "private-local-only");
    assert!(spot_doc["publishable"] == false);
    assert!(spot_doc["recallMode"] == "paired-gate3");
    for name in [
        "provenance",
        "replayId",
        "snapshotSha256",
        "syntheticEmbeddingsSha256",
    ] {
        assert!(
            spot_doc[name] == rep[name],
            "private sample must belong to this replay"
        );
    }
    for arm in ["baseline", "candidate"] {
        let samples = assert_spot_samples(
            &spot_doc,
            &format!("{arm}SampleCount"),
            &format!("{arm}Samples"),
        );
        let owner = samples
            .iter()
            .find(|row| {
                row["conversationKind"] == "private"
                    && row["query"].as_str().unwrap().contains("白桃乌龙茶")
            })
            .expect("owner sample");
        assert!(owner["candidateIds"]
            .as_array()
            .unwrap()
            .contains(&json!(priv_id)));
        assert!(
            owner["slice1Hits"].as_array().unwrap().iter().any(|hit| {
                hit["id"] == priv_id
                    && hit["scope"] == "private"
                    && hit["kind"] == "fact"
                    && hit["content"] == "白桃乌龙茶放在客厅左侧茶柜"
            }),
            "{arm} sample did not contain the expected private evidence"
        );
        for group in samples
            .iter()
            .filter(|row| row["conversationKind"] == "group")
        {
            assert!(!group["candidateIds"]
                .as_array()
                .unwrap()
                .contains(&json!(priv_id)));
            assert!(group["slice1Hits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["scope"] != "private"));
        }
        if arm == "candidate" {
            assert!(
                samples.iter().any(|row| row["conversationKind"] == "group"
                    && row["query"].as_str().unwrap().contains("复古设备")
                    && row["candidateIds"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(grp_paraphrase_id))
                    && row["slice1Hits"].as_array().unwrap().is_empty()),
                "the private sample must distinguish dense-only delivery from the sparse reference"
            );
        }
    }
    fs::remove_file(&spot_out_path).unwrap();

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
    let unsampled = inventory(&root);
    let overrun_out = run_pair(
        &root,
        &emb_overrun_path,
        &["--replay-id", "delayed-synthetic"],
        true,
    );
    let overrun_rep =
        paired_verdict(&overrun_out, true, &gold_sha).unwrap_or_else(|detail| panic!("{detail}"));
    assert!(
        inventory(&root) == unsampled,
        "sampling-off replay changed inputs or left output"
    );
    assert!(overrun_rep["replayId"] == "delayed-synthetic");
    assert!(overrun_rep["snapshotSha256"] == rep["snapshotSha256"]);
    assert!(overrun_rep["syntheticEmbeddingsSha256"] != rep["syntheticEmbeddingsSha256"]);

    // Failing control 2: relaxed floor and synthetic provenance mislabeling fail closed (exit 2).
    let bad_thr_path = root.join("relaxed-thresholds.json");
    let mut relaxed: Value =
        serde_json::from_str(include_str!("fixtures/eval/slice1a-thresholds.json")).unwrap();
    relaxed["shadowRun"]["maxWakeP95Ms"] = json!(251.0);
    fs::write(&bad_thr_path, relaxed.to_string()).unwrap();
    let floor_out = paired_cli(
        &root,
        &emb_ok_path,
        &["--thresholds", bad_thr_path.to_str().unwrap()],
    );
    assert_eq!(floor_out.status.code(), Some(2));

    let raw_epsilon_path = root.join("raw-epsilon-thresholds.json");
    let raw_thr = include_str!("fixtures/eval/slice1a-thresholds.json").replacen(
        "\"maxWakeP95Ms\": 250.0",
        &format!("\"maxWakeP95Ms\": 250.{}1", "0".repeat(15)),
        1,
    );
    fs::write(&raw_epsilon_path, raw_thr).unwrap();
    let eps_out = paired_cli(
        &root,
        &emb_ok_path,
        &["--thresholds", raw_epsilon_path.to_str().unwrap()],
    );
    assert_eq!(
        eps_out.status.code(),
        Some(2),
        "raw decimal maxWakeP95Ms > 250 ms before f64 rounding must fail closed"
    );

    let prov_out = paired_cli(&root, &emb_ok_path, &["--provenance", "private"]);
    assert_eq!(prov_out.status.code(), Some(2));
}
