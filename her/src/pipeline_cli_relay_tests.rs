fn pinned_cli_request(
    cfg: &serde_json::Value,
    prompt: &str,
    provider: impl FnMut(&str) -> Result<(String, String), crate::backend::BackendError> + Send + 'static,
) -> crate::turn_engine::TurnRequest {
    crate::turn_engine::TurnRequest {
        key: "group:42".into(),
        reason: "atMention".into(),
        inbound: vec![],
        prompt_refs: vec![],
        cfg: cfg.clone(),
        control: crate::turn_engine::TurnControl::new(crate::turn_engine::TurnRoute::Cli),
        payload: crate::turn_engine::TurnPayload::Reserved2 {
            harness_prompt: String::new(),
            cli_prompt: prompt.into(),
            cli_prompt_refs: vec![],
            dispatch_token: None,
            dispatch_deadline: None,
            dispatch_wake: None,
            retries_remaining: None,
        },
        cli_provider: Some(std::sync::Arc::new(std::sync::Mutex::new(Box::new(provider)))),
    }
}

#[tokio::test]
async fn hf123_cli_protocol_uses_console_and_stops_on_refusal() {
    hf123_cli_protocol(0).await;
}

#[tokio::test]
async fn hf123_cli_protocol_revises_held_draft_without_backend_replay_on_refusal() {
    hf123_cli_protocol(1).await;
}

#[tokio::test]
async fn hf123_cli_protocol_retains_all_inputs_across_multiple_revisions() {
    hf123_cli_protocol(3).await;
}

#[tokio::test]
async fn hf123_fix2_cli_connected_console_preserves_hold_response_budget() {
    let started = std::time::Instant::now();
    hf123_cli_protocol_with_hold(1, std::time::Duration::from_millis(1500)).await;
    assert!(started.elapsed() >= std::time::Duration::from_secs(3));
}

#[tokio::test]
async fn hf123_fix2_cli_unavailable_console_fails_closed_within_bound() {
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    // A refused loopback connection and (on Unix) an exhausted listen backlog exercise both
    // immediate failure and a real connect timeout without any non-loopback traffic.
    for saturated in [true, false] {
        if saturated && !cfg!(unix) {
            continue;
        }
        let console = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = console.local_addr().unwrap();
        let mut pending = Vec::new();
        if saturated {
            for _ in 0..1024 {
                match TcpStream::connect_timeout(&address, Duration::from_millis(40)) {
                    Ok(stream) => pending.push(stream),
                    Err(_) => break,
                }
            }
            assert!(
                !pending.is_empty(),
                "loopback backlog must contain pending connections"
            );
        }
        let console = saturated.then_some(console);
        let onebot = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        onebot.set_nonblocking(true).unwrap();
        let (root, _) = isolated_fixture("hf123-fix2-console-down");
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            serde_json::json!({
                "dsh":"http://127.0.0.1:1", "model":"http://127.0.0.1:2",
                "onebot":format!("http://127.0.0.1:{}", onebot.local_addr().unwrap().port())
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root)
            .unwrap()
            .with_console_port(address.port());
        let mut cfg = context.load_config().unwrap();
        cfg["backends"] = serde_json::json!({"sessions":{"group:42":"fixture"}});
        context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stopping, requests) = (stop.clone(), seen.clone());
        let worker = std::thread::spawn(move || {
            use std::io::Write;
            while !stopping.load(Ordering::SeqCst) {
                if let Some((mut stream, request)) =
                    fake_dsh_accept(&onebot, Duration::from_millis(50))
                {
                    requests.lock().unwrap().push(request);
                    let body = r#"{"status":"ok","retcode":0,"data":{"message_id":123}}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_seen = calls.clone();
        let started = Instant::now();
        let outcome = engine
            .run(pinned_cli_request(&cfg, "fixture", move |_| {
                calls_seen.fetch_add(1, Ordering::SeqCst);
                Ok((
                    "fixture".into(),
                    "private draft must never be logged or sent".into(),
                ))
            }))
            .await;
        let elapsed = started.elapsed();
        let calls = calls.load(Ordering::SeqCst);
        let ledger = crate::turn_ledger::read_records(&context).unwrap();
        stop.store(true, Ordering::SeqCst);
        worker.join().unwrap();
        drop((pending, console));
        std::fs::remove_dir_all(root).unwrap();
        eprintln!("CLI unavailable-console fixture: saturated={saturated} elapsedMs={} providerCalls={calls} onebotRequests={}",
            elapsed.as_millis(), seen.lock().unwrap().len());
        assert!(
            seen.lock().unwrap().is_empty(),
            "unreachable console must never bypass the send guard via OneBot"
        );
        assert_eq!(
            calls, 1,
            "console failure ends this turn without another provider call"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "console connect failure took {elapsed:?}"
        );
        assert_eq!(
            outcome.error_message(),
            Some("CLI reply send failed: companion console unavailable")
        );
        assert!(
            ledger.iter().any(|r| r["k"] == "ended"
                && r["outcome"] == "failed"
                && r["reason"] == "CLI reply send failed: companion console unavailable"),
            "{ledger:?}"
        );
    }
}

#[tokio::test]
async fn hf123_fix1_cli_sentinel_checks_canonical_paths_and_known_secrets() {
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (root, _) = isolated_fixture("hf123-fix1-cli-sentinel");
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({
            "dsh":"http://127.0.0.1:1", "model":"http://127.0.0.1:2",
            "onebot":format!("http://127.0.0.1:{port}")
        })
        .to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root)
        .unwrap()
        .with_console_port(port);
    let mut cfg = context.load_config().unwrap();
    cfg["backends"] = json!({"sessions":{"group:42":"fixture"}});
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();
    let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true)
        .unwrap()
        .with_secrets(vec!["opaque-fixture-value-Q7N4".into()]);
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (stopping, requests) = (stop.clone(), seen.clone());
    let worker = std::thread::spawn(move || {
        while !stopping.load(Ordering::SeqCst) {
            if let Some((mut stream, request)) =
                fake_dsh_accept(&listener, std::time::Duration::from_millis(50))
            {
                requests.lock().unwrap().push(request);
                let body =
                    json!({"ok":true,"sent":1,"status":"ok","retcode":0,"data":{"message_id":123}})
                        .to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        }
    });
    let mut results = Vec::new();
    for text in [
        "/ro[表情]ot/fixture.txt",
        "/ro[表情:摘要]ot/fixture.txt",
        "/ro[表情[表情]]ot/fixture.txt",
        "opaque-fixture-[表情]value-Q7N4",
        "opaque-fixture-[表情:摘要]value-Q7N4",
        "opaque-fixture-[表情[表情]]value-Q7N4",
    ] {
        let draft = text.to_string();
        results.push(
            engine
                .run(pinned_cli_request(&cfg, "fixture", move |_| {
                    Ok(("fixture".into(), draft.clone()))
                }))
                .await,
        );
    }
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.error_message().is_some_and(|e| e.contains("出站哨兵"))),
        "canonical paths and known secrets must be refused: {results:?}"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "refused CLI text must reach neither console send nor OneBot"
    );
}

#[tokio::test]
async fn hf123_cli_protocol_empty_initial_draft_keeps_fallback_but_silent_ends() {
    for text in ["", "[SILENT]"] {
        let (root, context) = isolated_fixture("hf123-cli-empty");
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let mut cfg = context.load_config().unwrap();
        cfg["backends"] = serde_json::json!({"sessions":{"group:42":"fixture"}});
        context
            .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
            .unwrap();
        let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_seen = calls.clone();
        let draft = text.to_owned();
        let outcome = engine
            .run(pinned_cli_request(&cfg, "fixture", move |_| {
                calls_seen.fetch_add(1, Ordering::SeqCst);
                Ok(("fixture".to_owned(), draft.clone()))
            }))
            .await;
        std::fs::remove_dir_all(root).expect("remove the completed empty CLI fixture");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(
                outcome.disposition,
                crate::turn_engine::TurnDisposition::Completed {
                    observation_sleep: false,
                    chars: 0
                }
            ),
            "empty or silent pinned CLI draft ends cleanly without Harness fallback: {outcome:?}"
        );
    }
}

async fn hf123_cli_protocol(revisions: usize) {
    hf123_cli_protocol_with_hold(revisions, std::time::Duration::ZERO).await;
}

async fn hf123_cli_protocol_with_hold(revisions: usize, response_delay: std::time::Duration) {
    hf123_cli_protocol_with_outcome(revisions, response_delay, None).await;
}

#[tokio::test]
async fn hf123_cli_protocol_console_failure_is_terminal_and_content_free() {
    for status in [500, 503, 200] {
        hf123_cli_protocol_with_outcome(0, std::time::Duration::ZERO, Some(status)).await;
    }
}

#[tokio::test]
async fn hf46_cli_protocol_mute_403_is_a_clean_sleep() {
    hf123_cli_protocol_with_mute(0, std::time::Duration::ZERO, Some(403), true).await;
}

async fn hf123_cli_protocol_with_outcome(
    revisions: usize,
    response_delay: std::time::Duration,
    failure_status: Option<u16>,
) {
    hf123_cli_protocol_with_mute(revisions, response_delay, failure_status, false).await;
}

async fn hf123_cli_protocol_with_mute(
    revisions: usize,
    response_delay: std::time::Duration,
    failure_status: Option<u16>,
    muted: bool,
) {
    use serde_json::{json, Value};
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = fake_runtime_root("hf123-cli-protocol");
    let cfg = json!({"consoleToken":"fixture-token","allow":{"groups":[42]},
        "backends":{"sessions":{"group:42":"fixture"}},
        "socialV2":{"sticker":{"enabled":false}}});
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({
        "dsh":format!("http://127.0.0.1:{port}"),"model":"http://127.0.0.1:1",
        "onebot":format!("http://127.0.0.1:{port}")})
        .to_string(),
    )
    .unwrap();
    if muted {
        let mut groups = serde_json::Map::new();
        groups.insert("group:42".to_string(), json!({"personalUntil": crate::parity_clock::now_ms() + 600_000,
            "wholeGroup": false, "rev": 1, "noticedRev": 1, "seq": 1}));
        std::fs::write(root.join("data/group-mutes.json"), json!({"v": 1, "groups": groups}).to_string()).unwrap();
    }
    let context = RuntimeContext::from_root(&root)
        .unwrap()
        .with_console_port(port);
    let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (stopping, requests) = (stop.clone(), seen.clone());
    let worker = std::thread::spawn(move || {
        let mut calls = 0;
        while !stopping.load(Ordering::SeqCst) {
            if let Some((mut stream, request)) =
                fake_dsh_accept(&listener, std::time::Duration::from_millis(50))
            {
                let (status, body) = if request.path == "/api/socialV2/send-message" {
                    calls += 1;
                    if let Some(status) = failure_status {
                        (
                            status,
                            json!({"ok":false,"error":"PRIVATE_RELAY_FAILURE_MUST_NOT_ESCAPE"}),
                        )
                    } else if calls <= revisions {
                        (
                            200,
                            json!({"ok":true,"held":true,"reviseRequired":true,
                        "newMessages":[{"messageId":format!("new-123-{calls}"),"seq":calls+1,"text":format!("new-question-{calls}")}],
                        "readThroughSeq":2,"partial":false,"replyRevisionsUsed":1}),
                        )
                    } else if revisions > 0 {
                        (200, json!({"ok":true,"sent":1}))
                    } else {
                        (429, json!({"ok":false,"error":"send guard refused"}))
                    }
                } else {
                    // The old CLI bypass talks directly to OneBot. Let it complete so the
                    // assertions identify the wrong route rather than a fixture failure.
                    (
                        200,
                        json!({"status":"ok","retcode":0,"data":{"message_id":123}}),
                    )
                };
                requests.lock().unwrap().push(request);
                std::thread::sleep(response_delay);
                let body = body.to_string();
                write!(stream,"HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        }
    });
    let revised_draft = "  Error: quoted\n<html>example</html> [表情28]  ";
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let prompts_seen = prompts.clone();
    let outcome = engine
        .run(pinned_cli_request(&cfg, "original prompt", move |prompt| {
            let mut list = prompts_seen.lock().unwrap();
            list.push(prompt.to_string());
            Ok((
                "fixture".to_owned(),
                if list.len() == 1 {
                    "obsolete[表情14]"
                } else {
                    revised_draft
                }
                .to_owned(),
            ))
        }))
        .await;
    stop.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    let requests = seen.lock().unwrap();
    let paths: Vec<_> = requests.iter().map(|r| r.path.as_str()).collect();
    let payloads: Vec<Value> = requests
        .iter()
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect();
    let prompts = prompts.lock().unwrap().clone();
    std::fs::remove_dir_all(&root).expect("remove the completed CLI protocol fixture");
    if failure_status.is_none() {
        assert!(outcome.is_completed(), "{outcome:?}");
    }
    assert!(
        paths.iter().all(|p| *p == "/api/socialV2/send-message"),
        "CLI must share the authenticated tool route: {paths:?}"
    );
    if muted {
        assert!(
            matches!(outcome.disposition, crate::turn_engine::TurnDisposition::Completed { chars: 0, .. }),
            "a mute refusal is a clean sleep, not a failed send: {outcome:?}"
        );
        assert_eq!(prompts.len(), 1, "the provider is not replayed");
        assert_eq!(paths.len(), 1, "no fallback to OneBot");
    } else if let Some(status) = failure_status {
        assert_eq!(
            outcome.error_message(),
            Some(format!("CLI reply send failed: HTTP {status}").as_str())
        );
        assert_eq!(
            prompts.len(),
            1,
            "console failures must not replay the provider"
        );
        assert_eq!(
            paths.len(),
            1,
            "console failures must not fall back to OneBot"
        );
    } else if revisions > 0 {
        assert_eq!(
            prompts.len(),
            revisions + 1,
            "each discarded draft needs exactly one new model response"
        );
        for prior in 1..=revisions {
            assert!(
                prompts[revisions].contains(&format!("new-question-{prior}")),
                "the final draft must retain every held input: missing revision {prior}"
            );
        }
        assert_eq!(payloads[1]["messages"], json!([revised_draft]));
    } else {
        assert!(
            matches!(outcome.disposition, crate::turn_engine::TurnDisposition::Completed { chars: 0, .. }),
            "a refusal ends the turn without another send or model fallback: {outcome:?}"
        );
        assert_eq!(prompts.len(), 1);
    }
}

#[tokio::test]
async fn t48_pinned_cli_failure_sends_only_while_the_turn_owns_delivery() {
    use serde_json::json;
    use std::io::Write as _;
    use std::time::Duration;

    for (case, expected) in [
        ("exhausted", true),
        ("policy-refused", false),
        ("revoked", false),
        ("cancelled", false),
        ("send-unresolved", false),
    ] {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let root = fake_runtime_root(case);
        let key = "group:42";
        let line = "A moment, please.";
        let cfg = json!({
            "consoleToken": "fixture-token",
            "allow": {"groups": [42]},
            "backends": {"sessions": {key: "fixture"}}
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), json!({
            "onebot": endpoint, "dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:2"
        }).to_string()).unwrap();
        std::fs::write(root.join("data/personas.json"), json!({
            "format": 1, "nextId": 2, "default": "p1", "overrides": {},
            "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                {"version": 1, "approved": true, "name": "Fixture", "core": "Speak plainly.", "failureLine": line}
            ]}}
        }).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true).unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, request) = fake_dsh_accept(&listener, Duration::from_secs(2))?;
            let body = r#"{"status":"ok","retcode":0,"data":{"message_id":123}}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            Some(request)
        });
        let provider_context = context.clone();
        let provider_root = root.clone();
        let outcome = engine.run(pinned_cli_request(&cfg, "fixture", move |_| {
            match case {
                "policy-refused" => return Err(crate::backend::BackendError::Failed("model/backend refusal (SAFETY)".into())),
                "revoked" => std::fs::write(provider_root.join("config/config.json"),
                    json!({"allow": {"groups": []}}).to_string()).unwrap(),
                "cancelled" => {
                    let records = crate::turn_ledger::read_records(&provider_context).unwrap();
                    let (turns, _) = crate::turn_ledger::fold(&records);
                    let turn = turns.iter().rev().find(|t| t.key == key && t.state.is_open()).unwrap();
                    crate::turn_ledger::Recorder::attach(&provider_context, &turn.id, key)
                        .verified("cancel-requested", "superseded").unwrap();
                }
                "send-unresolved" => {
                    let record = crate::recorded_send::Recorded::begin(
                        &provider_context, crate::turn_ledger::now_ms, crate::turn_ledger::now_ms(),
                        json!({"key": key, "purpose": "ack", "epoch": "earlier", "messages": ["ack fixture"]}),
                    ).unwrap();
                    record.attempt(0, None).unwrap();
                }
                _ => {}
            }
            Err(crate::backend::BackendError::Failed("model/backend backend (FIXTURE_EXIT)".into()))
        })).await;
        let request = worker.join().unwrap();
        let outbox = crate::send_outbox::read_records(&context).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(!outcome.is_completed(), "{case}: a failure line cannot turn failure into success: {outcome:?}");
        assert_eq!(request.is_some(), expected, "{case}: gateway delivery");
        assert_eq!(outbox.iter().filter(|r| r["k"] == "intent" && r["purpose"] == "persona-failure").count(),
            usize::from(expected), "{case}: durable failure-line intent");
        if let Some(request) = request {
            assert_eq!(request.path, "/send_group_msg");
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(body["message"], json!([{"type":"text", "data":{"text": line}}]));
        }
    }
}
