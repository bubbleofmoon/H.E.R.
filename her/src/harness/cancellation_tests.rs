use super::*;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn respond_once(
    listener: Arc<TcpListener>,
    response: String,
    before_response: impl FnOnce(),
) -> Value {
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("fixture received no request")
        .unwrap();
    let mut bytes = Vec::new();
    let (split, length) = loop {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0, "truncated fixture request");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let length = String::from_utf8_lossy(&bytes[..split])
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .unwrap()
                .1
                .trim()
                .parse::<usize>()
                .unwrap();
            if bytes.len() >= split + 4 + length {
                break (split + 4, length);
            }
        }
    };
    let request = serde_json::from_slice(&bytes[split..split + length]).unwrap();
    before_response();
    socket.write_all(response.as_bytes()).await.unwrap();
    request
}

#[tokio::test(flavor = "current_thread")]
async fn config_read_error_during_an_admitted_turn_preserves_the_failure_reason() {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-93-config-{}", crate::turn_ledger::mint_id(""))),
    );
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({
        "ownerQQ":8808, "consoleToken":"synthetic-console-token-93",
        "harness":{"model":"fake-chat"}
    });
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(
        root.join("config/harness-api-key"),
        "synthetic-model-key-93",
    )
    .unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh":endpoint,"model":endpoint,"onebot":endpoint}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let token =
        crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    let chunk = json!({"id":"fake-93-config","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{"role":"assistant","content":"must not be delivered"},"finish_reason":null}]});
    let end = json!({"id":"fake-93-config","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let config_path = root.join("config/config.json");
    // Only remove the config once the admitted turn has reached the model boundary.
    let model_task = tokio::spawn(respond_once(model, response, move || {
        std::fs::remove_file(config_path).unwrap();
    }));
    let harness = Harness::open(&context).unwrap();
    let mut turn = harness
        .admit(TurnRequest {
            id: "config-read-error".into(),
            conversation: "private:8808".into(),
            generation: generation.clone(),
            prompt: "reply".into(),
            media: Vec::new(),
            profile: "closed-agent".into(),
            route: ModelRoute::from_runtime(&context, &cfg).unwrap(),
            deadline: Duration::from_secs(10),
            tools: Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation).unwrap(),
            limits: Limits::from_config(&cfg),
        })
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("config read failure did not end the turn");
    assert_eq!(model_task.await.unwrap()["stream"], true);
    assert_eq!(result, Err("runtime path is unavailable".into()));
    assert!(
        matches!(turn.status(), Status::Failed(reason) if reason == "runtime path is unavailable")
    );
    assert!(matches!(
        Harness::open(&context).unwrap().status("config-read-error").unwrap(),
        Some(Status::Failed(reason)) if reason == "runtime path is unavailable"
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_authority_settles_a_submitted_send_without_starting_the_next_call() {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-93-cancel-{}", crate::turn_ledger::mint_id(""))),
    );
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({
        "ownerQQ":8808, "consoleToken":"synthetic-console-token-93",
        "harness":{"model":"fake-chat"}
    });
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(
        root.join("config/harness-api-key"),
        "synthetic-model-key-93",
    )
    .unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh":endpoint,"model":endpoint,"onebot":endpoint}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root)
        .unwrap()
        .with_console_port(console.local_addr().unwrap().port());
    let token =
        crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    let calls = ["submitted-send", "after-revocation"].map(|id| json!({
        "index":if id == "submitted-send" { 0 } else { 1 },
        "id":id,"type":"function",
        "function":{"name":"qq_send_private_message","arguments":json!({"userId":8808,"message":id}).to_string()}
    }));
    let chunk = json!({"id":"fake-93","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{"role":"assistant","tool_calls":calls},"finish_reason":null}]});
    let end = json!({"id":"fake-93","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let model_task = tokio::spawn(respond_once(model.clone(), response, || {}));
    let revoke_context = context.clone();
    // The real handler has submitted its HTTP send. Revoke before acknowledging it,
    // with no pipeline cancellation poll or Turn::cancel notification to win the race.
    let console_task = tokio::spawn(respond_once(
        console.clone(),
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".into(),
        move || {
            let _ = crate::social_state::revoke(&revoke_context, "private:8808", &token).unwrap();
        },
    ));
    let harness = Harness::open(&context).unwrap();
    let mut turn = harness
        .admit(TurnRequest {
            id: "revoked-in-send".into(),
            conversation: "private:8808".into(),
            generation: generation.clone(),
            prompt: "submit two sends".into(),
            media: Vec::new(),
            profile: "closed-agent".into(),
            route: ModelRoute::from_runtime(&context, &cfg).unwrap(),
            deadline: Duration::from_secs(10),
            tools: Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation).unwrap(),
            limits: Limits::from_config(&cfg),
        })
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("revoked turn did not settle");
    assert!(result.is_err());
    assert!(turn.sent_tool_reply(), "submitted send result was lost");
    assert_eq!(console_task.await.unwrap()["message"], "submitted-send");
    assert_eq!(model_task.await.unwrap()["stream"], true);
    let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
    let runs: Vec<(String, String)> = db
        .prepare("SELECT call_id,state FROM tool_runs ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        runs,
        vec![("submitted-send".into(), "completed".into())],
        "another tool started after authority revocation"
    );
    assert!(matches!(turn.status(), Status::Cancelled));
    assert!(matches!(
        harness.status("revoked-in-send").unwrap(),
        Some(Status::Cancelled)
    ));
    let kinds: Vec<String> = db
        .prepare("SELECT kind FROM events ORDER BY seq")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(&kinds[kinds.len() - 2..], &["tool_result", "turn_ended"]);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), console.accept())
            .await
            .is_err(),
        "another send reached the handler"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), model.accept())
            .await
            .is_err(),
        "model continued after revocation"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn global_reset_repeat_must_report_only_prior_cleanup_during_and_after_a_live_send() {
    use crate::conversation_state::PENDING_GLOBAL_RESET;
    use crate::social_state::{capture_admission, ensure_or_rotate, generation, set_paused, token};
    use crate::turn_ledger::{self, Recorder};
    use crate::turn_recovery::recover_history_pass;

    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({
        "ownerQQ":8808, "consoleToken":"synthetic-reset-console",
        "harness":{"model":"fake-chat"}
    });
    let root = crate::runtime::tests::runtime_fixture(
        std::env::temp_dir().join(turn_ledger::mint_id("global-reset-send-")),
        &cfg,
        &json!({"model":endpoint, "onebot":endpoint}),
    );
    std::fs::write(root.0.join("config/harness-api-key"), "synthetic-reset-key").unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    let ctx = RuntimeContext::from_root(&root.0).unwrap()
        .with_console_port(console.local_addr().unwrap().port());
    let key = "private:8808";
    let original = ensure_or_rotate(&ctx, key, false).unwrap();
    let epoch = generation(&original);
    let journal = crate::inbound::Journal::open(&ctx).unwrap();
    let recorder = Recorder::begin(&ctx, key, "harness", "mention", &epoch, &[], None).unwrap();
    recorder.attempt("live-send", "").unwrap();
    let harness = Harness::open(&ctx).unwrap();
    let mut turn = harness.admit(TurnRequest {
        id: recorder.id.clone(),
        conversation: key.into(),
        generation: epoch.clone(),
        prompt: "send once".into(),
        media: Vec::new(),
        profile: "closed-agent".into(),
        route: ModelRoute::from_runtime(&ctx, &cfg).unwrap(),
        deadline: Duration::from_secs(20),
        tools: Tools::capture(&ctx, &cfg, crate::config::Mode::ClosedAgent, key, &epoch).unwrap(),
        limits: Limits::from_config(&cfg),
    }).unwrap();
    recorder.accepted("live-send").unwrap();
    let call = json!({
        "index":0, "id":"live-send", "type":"function",
        "function":{"name":"qq_send_private_message","arguments":json!({"userId":8808,"message":"submitted"}).to_string()}
    });
    let chunk = json!({"id":"reset","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]},"finish_reason":null}]});
    let end = json!({"id":"reset","object":"chat.completion.chunk","model":"fake-chat",
        "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    assert_eq!(respond_once(model, response, || {}).await["stream"], true);

    let reset = || crate::console::admin_request(&ctx, "POST", "/api/socialV2/reset", Some(&json!({})));
    let mut observed = None;
    // Hold the real tool response until both requests have completed. The
    // Harness owns the turn throughout, independently of ledger cancellation.
    let send = respond_once(
        console,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".into(),
        || {
            assert!(turn_is_live(&ctx, &recorder.id).unwrap());
            let first = reset();
            assert_eq!(first.0, 200);
            assert_eq!(first.1["ok"], true);
            let installed = ctx.read_social_state().unwrap();
            assert_eq!(installed[PENDING_GLOBAL_RESET]["wiped"], true);
            let fresh = ensure_or_rotate(&ctx, key, false).unwrap();
            assert_ne!(fresh, original);
            let admission = capture_admission(&ctx, key).unwrap();
            journal.record_received_with_admission_sync("later", key, "{}", 1, Some(&admission)).unwrap();
            let next = Recorder::begin(&ctx, key, "harness", "mention", &generation(&fresh), &["later".into()], None).unwrap();
            set_paused(&ctx, true, Some(false)).unwrap();
            let before = ctx.read_social_state().unwrap();
            let live = reset();
            recover_history_pass(&ctx).unwrap();
            assert_eq!(ctx.read_social_state().unwrap(), before);
            assert!(matches!(harness.status(&recorder.id).unwrap(), Some(Status::Running)));
            observed = Some((first, live, fresh, next.id, installed["resetEpoch"].clone()));
        },
    ).await;
    assert_eq!(send["message"], "submitted");
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait()).await.unwrap();
    assert!(result.is_err() && turn.sent_tool_reply());
    assert!(matches!(turn.status(), Status::Cancelled));
    assert!(!turn_is_live(&ctx, &recorder.id).unwrap());

    let (first, live, fresh, next, installed) = observed.unwrap();
    let finished = reset();
    let current = ctx.read_social_state().unwrap();
    assert!(current.get(PENDING_GLOBAL_RESET).is_none());
    assert_eq!(current["resetEpoch"], installed);
    assert_eq!(current["paused"], true);
    assert_eq!(token(&ctx, key).unwrap(), Some(fresh));
    assert_eq!(journal.stage_of("later").unwrap().as_deref(), Some("received"));
    assert!(turn_ledger::read_turn(&ctx, &next).unwrap().unwrap().state.is_open());
    assert_eq!(turn_ledger::read_resets(&ctx).unwrap().len(), 1);
    recover_history_pass(&ctx).unwrap();
    recover_history_pass(&ctx).unwrap();
    assert_eq!(ctx.read_social_state().unwrap(), current);
    assert_eq!(
        [live.0, finished.0], [409, 409],
        "an explicit repeat claimed a new reset while only servicing the earlier marker"
    );
    for response in [&live.1, &finished.1] {
        assert_eq!(response["ok"], false);
        assert!(response["error"].as_str().unwrap().contains("未重置"));
    }
    assert_ne!(live.1["error"], finished.1["error"]);
    assert_eq!(first.1["cleanupPending"], true);

    // A separate request after cleanup may now act on the newer state.
    assert_eq!(reset(), (200, json!({"ok":true})));
    assert_eq!(turn_ledger::read_resets(&ctx).unwrap().len(), 2);
    assert_eq!(journal.stage_of("later").unwrap().as_deref(), Some("handled"));
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_stream_after_response_end_still_records_usage_and_revokes_generation() {
    let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
        "her-259-cancel-usage-{}",
        crate::turn_ledger::mint_id("")
    )));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({
        "ownerQQ": 8808,
        "consoleToken": "synthetic-console-token-259",
        "harness": {"model": "fake-chat"}
    });
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-259").unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh": endpoint, "model": endpoint, "onebot": endpoint}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let token = crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    let chunk = json!({
        "id": "fake-259",
        "object": "chat.completion.chunk",
        "model": "fake-chat",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": "partial"},
            "finish_reason": null
        }]
    });
    let end = json!({
        "id": "fake-259",
        "object": "chat.completion.chunk",
        "model": "fake-chat",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 30, "completion_tokens": 7, "total_tokens": 37}
    });
    let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let revoke_context = context.clone();
    let revoke_token = token.clone();
    let model_task = tokio::spawn(respond_once(model, response, move || {
        crate::social_state::revoke(&revoke_context, "private:8808", &revoke_token).unwrap();
    }));
    let harness = Harness::open(&context).unwrap();
    let mut turn = harness
        .admit(TurnRequest {
            id: "cancel-after-end".into(),
            conversation: "private:8808".into(),
            generation: generation.clone(),
            prompt: "reply".into(),
            media: Vec::new(),
            profile: "closed-agent".into(),
            route: ModelRoute::from_runtime(&context, &cfg).unwrap(),
            deadline: Duration::from_secs(10),
            tools: Tools::capture(&context, &cfg, crate::config::Mode::ClosedAgent, "private:8808", &generation)
                .unwrap(),
            limits: Limits::from_config(&cfg),
        })
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("cancelled turn did not settle");
    assert_eq!(model_task.await.unwrap()["stream"], true);
    assert!(result.is_err());
    assert!(matches!(turn.status(), Status::Cancelled));
    let ledger = std::fs::read_to_string(root.join("data/token-usage-rust.jsonl")).unwrap();
    let rows: Vec<Value> = ledger
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1, "response end before cancel must bill once: {rows:?}");
    assert_eq!(rows[0]["b"]["cacheMiss"], 30);
    assert_eq!(rows[0]["b"]["output"], 7);
    assert!(rows[0]["attemptId"].as_str().is_some_and(|s| s.starts_with("model-attempt-")));
}

#[tokio::test(flavor = "current_thread")]
async fn global_reset_a12_joint_live_handler_during_later_access_and_clear() {
    use crate::conversation_state::PENDING_GLOBAL_RESET;
    use crate::social_state::{
        capture_admission, clear_history, ensure_or_rotate, generation,
        recover_global_reset_under_restore, recover_history_clear,
        recover_reminders_under_restore, token,
    };
    use crate::turn_ledger::{self, Recorder};

    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({
        "ownerQQ": 8808,
        "consoleToken": "synthetic-a12-reset-console",
        "allow": { "groups": [9009], "private": [8808] },
        "rollout": { "enabled": true, "rustGroups": ["group:9009"] },
        "harness": { "model": "fake-chat" }
    });
    let root = crate::runtime::tests::runtime_fixture(
        std::env::temp_dir().join(turn_ledger::mint_id("a12-joint-global-")),
        &cfg,
        &json!({"model": endpoint, "onebot": endpoint}),
    );
    std::fs::write(root.0.join("config/harness-api-key"), "synthetic-reset-key").unwrap();
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    let ctx = RuntimeContext::from_root(&root.0)
        .unwrap()
        .with_console_port(console.local_addr().unwrap().port());
    let key = "private:8808";
    let other_key = "group:9009";
    let original = ensure_or_rotate(&ctx, key, false).unwrap();
    let epoch = generation(&original);
    let _other_tok = ensure_or_rotate(&ctx, other_key, false).unwrap();
    let journal = crate::inbound::Journal::open(&ctx).unwrap();
    let recorder = Recorder::begin(&ctx, key, "harness", "mention", &epoch, &[], None).unwrap();
    recorder.attempt("live-send-a12", "").unwrap();
    let harness = Harness::open(&ctx).unwrap();
    let mut turn = harness
        .admit(TurnRequest {
            id: recorder.id.clone(),
            conversation: key.into(),
            generation: epoch.clone(),
            prompt: "send once".into(),
            media: Vec::new(),
            profile: "closed-agent".into(),
            route: ModelRoute::from_runtime(&ctx, &cfg).unwrap(),
            deadline: Duration::from_secs(20),
            tools: Tools::capture(&ctx, &cfg, crate::config::Mode::ClosedAgent, key, &epoch)
                .unwrap(),
            limits: Limits::from_config(&cfg),
        })
        .unwrap();
    recorder.accepted("live-send-a12").unwrap();
    let call = json!({
        "index": 0, "id": "live-send-a12", "type": "function",
        "function": {"name": "qq_send_private_message", "arguments": json!({"userId": 8808, "message": "submitted"}).to_string()}
    });
    let chunk = json!({"id": "reset", "object": "chat.completion.chunk", "model": "fake-chat",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [call]}, "finish_reason": null}]});
    let end = json!({"id": "reset", "object": "chat.completion.chunk", "model": "fake-chat",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
    let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    assert_eq!(respond_once(model, response, || {}).await["stream"], true);

    let reset = || crate::console::admin_request(&ctx, "POST", "/api/socialV2/reset", Some(&json!({})));
    let mut observed = None;
    let send = respond_once(
        console,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".into(),
        || {
            assert!(turn_is_live(&ctx, &recorder.id).unwrap());
            let first = reset();
            assert_eq!(first.0, 200);
            assert_eq!(first.1["cleanupPending"], json!(true));
            let installed = ctx.read_social_state().unwrap();
            assert_eq!(installed[PENDING_GLOBAL_RESET]["wiped"], true);

            // Repeat while live handler owns its turn -> 409 without replacing state.
            let repeat = reset();
            assert_eq!(repeat.0, 409);
            assert_eq!(repeat.1["ok"], false);
            assert_eq!(ctx.read_social_state().unwrap()["resetEpoch"], installed["resetEpoch"]);

            // Interleave Clear on a separate key + fresh admission/turn on the primary key.
            let _other_after_reset = ensure_or_rotate(&ctx, other_key, false).unwrap();
            let clear_res = clear_history(&ctx, other_key);
            assert!(clear_res.is_ok(), "clear on separate key failed: {clear_res:?}");
            let fresh = ensure_or_rotate(&ctx, key, false).unwrap();
            assert_ne!(fresh, original);
            let admission = capture_admission(&ctx, key).unwrap();
            journal
                .record_received_with_admission_sync("later-a12", key, "{}", 1, Some(&admission))
                .unwrap();
            let next = Recorder::begin(
                &ctx,
                key,
                "harness",
                "mention",
                &generation(&fresh),
                &["later-a12".into()],
                None,
            )
            .unwrap();
            assert!(matches!(harness.status(&recorder.id).unwrap(), Some(Status::Running)));
            observed = Some((fresh, next.id, installed["resetEpoch"].clone()));
        },
    )
    .await;
    assert_eq!(send["message"], "submitted");
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait()).await.unwrap();
    assert!(result.is_err() && turn.sent_tool_reply());
    assert!(matches!(turn.status(), Status::Cancelled));

    let (fresh, next_id, installed_epoch) = observed.unwrap();
    recover_global_reset_under_restore(&ctx).unwrap();
    recover_history_clear(&ctx).unwrap();
    recover_reminders_under_restore(&ctx);

    let current = ctx.read_social_state().unwrap();
    assert!(current.get(PENDING_GLOBAL_RESET).is_none());
    assert_eq!(current["resetEpoch"], installed_epoch);
    assert_eq!(token(&ctx, key).unwrap(), Some(fresh));
    assert_eq!(journal.stage_of("later-a12").unwrap().as_deref(), Some("received"));
    assert!(turn_ledger::read_turn(&ctx, &next_id).unwrap().unwrap().state.is_open());

    // After marker removal, a subsequent POST can start a brand-new reset.
    let second = reset();
    assert_eq!(second.0, 200);
    assert_ne!(ctx.read_social_state().unwrap()["resetEpoch"], installed_epoch);
}
