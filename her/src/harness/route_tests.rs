//! #7: a turn's candidate chain on scripted loopback model fixtures; no real model service is contacted.
use super::routes::{Cancellation, ChainConfig, ChainExecutor, Miss, OneShotStep, RouteStep, StepContext, StepResult};
use super::*;
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "protocol_tests.rs"]
mod protocol;

const CHUNK: &str = "chat.completion.chunk";

/// An HTTP 200 server-sent event stream of `chunks`.
fn sse(chunks: &[Value]) -> String {
    sse_with_headers(chunks, "")
}

/// An HTTP 200 server-sent event stream of `chunks` with extra response header lines (each ending in CRLF).
fn sse_with_headers(chunks: &[Value], headers: &str) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The stop frame of every scripted answer: it reports 15 tokens.
fn stop(finish: &str) -> Value {
    json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{},"finish_reason":finish}],
        "usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}})
}

fn text(answer: &str) -> String {
    sse(&[
        json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":answer},"finish_reason":null}]}),
        stop("stop"),
    ])
}

/// An answer with no text and no tool call.
fn empty() -> String {
    sse(&[stop("stop")])
}

/// A provider content-filter stop: a refusal.
fn refusal() -> String {
    sse(&[json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]})])
}

/// A failed response with `headers` (each ending in CRLF).
fn status(code: u16, headers: &str) -> String {
    status_with_code(code, headers, None)
}

fn status_with_code(code: u16, headers: &str, error_code: Option<&str>) -> String {
    let mut err = json!({"message":"fixture failure","type":"fixture"});
    if let Some(error_code) = error_code {
        err["code"] = json!(error_code);
    }
    let body = json!({"error":err}).to_string();
    format!(
        "HTTP/1.1 {code} Fixture\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// One `qq_send_private_message` call to the owner.
fn send_call(id: &str) -> String {
    let call = json!({"index":0,"id":id,"type":"function",
        "function":{"name":"qq_send_private_message","arguments":json!({"userId":8808,"message":id}).to_string()}});
    sse(&[
        json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]},"finish_reason":null}]}),
        stop("tool_calls"),
    ])
}

async fn read_body(socket: &mut tokio::net::TcpStream) -> Value {
    read_http_request(socket).await.2
}

/// Answers one request per connection with `responses`, in order, and returns each request body.
fn serve(listener: Arc<TcpListener>, responses: Vec<String>) -> tokio::task::JoinHandle<Vec<Value>> {
    tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .expect("the fixture received no request")
                .unwrap();
            requests.push(read_body(&mut socket).await);
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
        requests
    })
}

struct Rig {
    root: std::path::PathBuf,
    context: RuntimeContext,
    generation: String,
    cfg: Value,
    model: Arc<TcpListener>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Expire the effective cap after the first request reaches the model, with no pipeline poll.
async fn reserved2_response_after_cap(
    response: String,
    recall: bool,
) -> (Rig, Result<String, String>) {
    reserved2_cap_fixture(response, recall, false).await
}

async fn reserved2_cap_fixture(
    response: String,
    recall: bool,
    expire_during_receipt: bool,
) -> (Rig, Result<String, String>) {
    let mut rig = rig(
        "reserved2-response-after-cap",
        json!({"model":"fake","summaries":false}),
        None,
    )
    .await;
    let key = "private:8808";
    rig.cfg["allow"] = json!({"private":[8808]});
    rig.context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            rig.cfg.to_string().as_bytes(),
        )
        .unwrap();
    rig.context
        .write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#)
        .unwrap();
    let began = crate::turn_ledger::now_ms();
    let budget = crate::pipeline::Reserved2Budget {
        deadline: began - 1,
        cap_ms: 60_000,
        ceiling: began + 120_000,
        began,
    };
    crate::conversation_state::update_raw(&rig.context, |state| {
        state["conversations"][key]["engagedAt"] = json!(began);
        Ok(())
    })
    .unwrap();
    let recalled = if recall {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        vec![
            store
                .for_reader(key)
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: None,
                    content: "recalled fixture memory",
                    tags: None,
                    source: "fixture",
                    importance: 0.5,
                })
                .unwrap()
                .id,
        ]
    } else {
        Vec::new()
    };
    let model = rig.model.clone();
    let context = rig.context.clone();
    let server = async move {
        let (mut socket, _) = model.accept().await.unwrap();
        assert_eq!(read_body(&mut socket).await["stream"], true);
        if !expire_during_receipt {
            // Returning to observation removes the extension before arrival.
            crate::conversation_state::update_raw(&context, |state| {
                state["conversations"][key]["engagedAt"] = json!(0);
                Ok(())
            })
            .unwrap();
        }
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    };
    let harness = Harness::open(&rig.context).unwrap();
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(began));
    if expire_during_receipt {
        let clock = clock.clone();
        BEFORE_MODEL_RECEIPT.set(Some(Box::new(move || {
            clock.store(began + 121_000, std::sync::atomic::Ordering::Release);
        })));
    }
    let mut turn = harness
        .admit_with_delivery(
            TurnRequest {
                id: "reserved2-cap-boundary".into(),
                conversation: key.into(),
                generation: rig.generation.clone(),
                prompt: if recall {
                    "fixture wake with recalled fixture memory"
                } else {
                    "fixture wake"
                }
                .into(),
                media: Vec::new(),
                profile: "reserved2".into(),
                route: ModelRoute::for_conversation(&rig.context, &rig.cfg, key).unwrap(),
                deadline: Duration::from_secs(10),
                tools: Tools::capture(
                    &rig.context,
                    &rig.cfg,
                    crate::config::Mode::Mimic,
                    key,
                    &rig.generation,
                )
                .unwrap(),
                limits: rig.limits(),
            },
            TurnDelivery {
                reserved2_budget: Some(budget),
                cap_clock: Some(clock),
                recalled,
                ..Default::default()
            },
        )
        .unwrap();
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, turn.wait())
    })
    .await
    .unwrap();
    (rig, result)
}

#[tokio::test(flavor = "current_thread")]
async fn deadline_mimic_preserves_a_terminal_answer_received_before_the_cap() {
    let (fixture, result) = reserved2_cap_fixture(text("timely"), false, true).await;
    assert!(BEFORE_MODEL_RECEIPT.take().is_none());
    assert_eq!(result, Ok("timely".into()));
    assert!(
        matches!(Harness::open(&fixture.context).unwrap().status("reserved2-cap-boundary").unwrap(),
        Some(Status::Completed(text)) if text == "timely")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn submission_view_elapsed_bounds_and_cancellation_are_distinct() {
    use std::sync::mpsc;
    use std::time::Instant;

    #[derive(Clone, Copy)]
    enum Boundary {
        ViewOnly,
        HardTurn,
        CancelledHardTurn,
        LiveCap,
        CancelledCapacity,
    }

    let mut outcomes = Vec::new();
    for boundary in [
        Boundary::ViewOnly,
        Boundary::HardTurn,
        Boundary::CancelledHardTurn,
        Boundary::LiveCap,
        Boundary::CancelledCapacity,
    ] {
        let mut fixture = rig(
            "submission-view-deadline",
            json!({"model":"fake","summaries":false}),
            None,
        )
        .await;
        let key = "private:8808";
        let id = "expired-submission-view";
        fixture.cfg["allow"] = json!({"private":[8808]});
        fixture
            .context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                fixture.cfg.to_string().as_bytes(),
            )
            .unwrap();
        fixture
            .context
            .write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"mimic"}"#)
            .unwrap();
        let began = crate::turn_ledger::now_ms();
        let limit = Duration::from_secs(6);
        let cap_ms = if matches!(boundary, Boundary::LiveCap) {
            1_000
        } else {
            6_000
        };
        let budget = crate::pipeline::Reserved2Budget {
            began,
            deadline: began + cap_ms,
            cap_ms,
            ceiling: began + 6_000,
        };
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(began));
        let harness = Harness::open(&fixture.context).unwrap();
        let earliest_turn_end = Instant::now() + limit;
        let mut turn = harness
            .admit_with_delivery(
                TurnRequest {
                    id: id.into(),
                    conversation: key.into(),
                    generation: fixture.generation.clone(),
                    prompt: "current wake".into(),
                    media: Vec::new(),
                    profile: MIMIC_PROFILE.into(),
                    route: ModelRoute::for_conversation(&fixture.context, &fixture.cfg, key)
                        .unwrap(),
                    deadline: limit,
                    tools: Tools::capture(
                        &fixture.context,
                        &fixture.cfg,
                        crate::config::Mode::Mimic,
                        key,
                        &fixture.generation,
                    )
                    .unwrap(),
                    limits: fixture.limits(),
                },
                TurnDelivery {
                    reserved2_budget: Some(budget),
                    // Keep the dynamic cap independent of the captured wall deadline.
                    cap_clock: Some(clock.clone()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Admission has already captured its clock. The upper bound guarantees
        // the original turn deadline has passed even if local setup took time.
        let turn_bound = Instant::now() + limit;
        let cancel = turn.cancel.clone();
        let (_release, hold) = mpsc::channel::<()>();
        let (entered, observed) = mpsc::channel();
        if matches!(boundary, Boundary::CancelledCapacity) {
            // The successful submission view has already returned here. Let
            // the same deadline expire before the endpoint binding is read.
            BEFORE_FINAL_CAPACITY.set(Some(Box::new(move |view_deadline| {
                entered.send(()).unwrap();
                assert_eq!(
                    hold.recv_timeout(view_deadline.saturating_duration_since(Instant::now())),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert!(Instant::now() < earliest_turn_end);
                cancel.send_replace(true);
            })));
        } else {
            AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
                let mut hold = Some(hold);
                crate::runtime::MODE_READ_TEST_HOOK.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |wait| {
                        if let Some(hold) = hold.take() {
                            assert_eq!(wait, Duration::ZERO);
                            entered.send(()).unwrap();
                            let end = match boundary {
                                Boundary::HardTurn | Boundary::CancelledHardTurn => turn_bound,
                                _ => Instant::now() + crate::briefing::WAKE_RECALL_BUDGET,
                            };
                            assert_eq!(
                                hold.recv_timeout(end.saturating_duration_since(Instant::now())),
                                Err(mpsc::RecvTimeoutError::Timeout)
                            );
                            if matches!(boundary, Boundary::LiveCap) {
                                assert!(Instant::now() < earliest_turn_end);
                                clock.store(began + cap_ms, std::sync::atomic::Ordering::Release);
                            }
                            if matches!(boundary, Boundary::CancelledHardTurn) {
                                cancel.send_replace(true);
                            }
                        }
                    }));
                });
            })));
        }

        let result = tokio::select! {
            result = ended(&mut turn) => result,
            _ = fixture.model.accept() => panic!("expired authority snapshot reached the model"),
        };
        crate::runtime::MODE_READ_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(AFTER_ATTEMPT_RESERVED.take().is_none());
        assert!(BEFORE_FINAL_CAPACITY.take().is_none());
        observed.try_recv().unwrap();
        fixture.no_more_requests().await;

        let reopened = RuntimeContext::from_root(&fixture.root).unwrap();
        let (events, more) =
            store::inspect_events(&reopened, id, key, 0, &Default::default()).unwrap();
        assert!(!more);
        let of_kind = |kind: &str| {
            events
                .iter()
                .filter(|event| event["kind"] == kind)
                .collect::<Vec<_>>()
        };
        let started = of_kind("model_attempt_started");
        let withdrawn = of_kind("model_not_submitted");
        assert_eq!(started.len(), 1);
        assert_eq!(withdrawn.len(), 1);
        assert_eq!(withdrawn[0]["attemptId"], started[0]["attemptId"]);
        assert!(of_kind("model_receipt").is_empty());
        let ended = of_kind("turn_ended");
        assert_eq!(ended.len(), 1);
        let terminal = &ended[0]["payload"];
        assert_eq!(terminal["requests"], 0);
        assert_eq!(terminal["unknownUsage"], 0);
        assert!(terminal["lastAttemptId"].is_null());
        outcomes.push((result, terminal["cause"].clone()));
    }

    assert_eq!(
        outcomes,
        [
            (
                Err("model view unavailable at submission (deadline)".into()),
                json!("execution"),
            ),
            (Err(DEADLINE_EXCEEDED.into()), json!("deadline")),
            (Err("回合已取消（harness）".into()), json!("cancelled")),
            (Err(DEADLINE_EXCEEDED.into()), json!("deadline")),
            (Err("回合已取消（harness）".into()), json!("cancelled")),
        ]
    );
}

#[tokio::test]
async fn ticket159_reserved2_harness_does_not_complete_a_response_after_the_cap() {
    let (rig, result) = reserved2_response_after_cap(text("late internal output"), false).await;
    assert_eq!(result, Err(DEADLINE_EXCEEDED.into()), "a model response after the effective cap must time out");
    assert!(matches!(Harness::open(&rig.context).unwrap().status("reserved2-cap-boundary").unwrap(),
        Some(Status::Failed(reason)) if reason == DEADLINE_EXCEEDED));
}

#[tokio::test]
async fn ticket159_reserved2_harness_does_not_start_a_tool_after_the_cap() {
    let (rig, result) = reserved2_response_after_cap(send_call("late-tool"), false).await;
    let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    let intents: i64 = db.query_row("SELECT count(*) FROM tool_runs WHERE turn_id = ?1",
        ["reserved2-cap-boundary"], |row| row.get(0)).unwrap();
    assert_eq!(intents, 0, "a tool offered after the effective cap must create no dispatch intent");
    assert_eq!(result, Err(DEADLINE_EXCEEDED.into()));
}

#[tokio::test]
async fn ticket159_reserved2_harness_late_first_response_does_not_count_recall() {
    let (rig, result) = reserved2_response_after_cap(text("late recalled answer"), true).await;
    assert_eq!(result, Err(DEADLINE_EXCEEDED.into()));
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let hits: i64 = crate::memory::recall(
        &store.for_reader("private:8808"),
        "recalled fixture memory",
        None,
        5,
        &[],
    )
    .unwrap()
    .iter()
    .map(|h| h.hits)
    .sum();
    assert_eq!(hits, 0, "a response rejected at the effective cap must not count recall");
}

/// Test fixture whose owner conversation uses closed-agent mode with `harness` settings.
async fn rig(tag: &str, harness: Value, console: Option<u16>) -> Rig {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-7-{tag}-{}", crate::turn_ledger::mint_id(""))),
    );
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({"ownerQQ":8808, "consoleToken":"synthetic-console-token-7", "harness":harness});
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-7").unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh":endpoint,"model":endpoint,"onebot":endpoint}).to_string(),
    )
    .unwrap();
    let mut context = RuntimeContext::from_root(&root).unwrap();
    if let Some(port) = console {
        context = context.with_console_port(port);
    }
    let token = crate::social_state::ensure_or_rotate(&context, "private:8808", false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    Rig {
        root,
        context,
        generation,
        cfg,
        model,
    }
}

impl Rig {
    /// The configured limits, with retries waiting a millisecond instead of a second.
    fn limits(&self) -> Limits {
        Limits::from_config(&self.cfg).with_retry_unit(Duration::from_millis(1))
    }

    fn admit(&self, id: &str) -> Turn {
        self.admit_with_media(id, Vec::new())
    }

    fn admit_with_media(&self, id: &str, media: Vec<Value>) -> Turn {
        Harness::open(&self.context)
            .unwrap()
            .admit(TurnRequest {
                id: id.into(),
                conversation: "private:8808".into(),
                generation: self.generation.clone(),
                prompt: "reply".into(),
                media,
                profile: "closed-agent".into(),
                // As the pipeline builds it (#162): every route test walks the conversation's order.
                route: ModelRoute::for_conversation(&self.context, &self.cfg, "private:8808").unwrap(),
                deadline: Duration::from_secs(20),
                tools: Tools::capture(&self.context, &self.cfg, crate::config::Mode::ClosedAgent, "private:8808", &self.generation)
                    .unwrap(),
                limits: self.limits(),
            })
            .unwrap()
    }

    /// Each model attempt in order: (route id its start event recorded, model, state).
    fn attempts(&self) -> Vec<(String, String, String)> {
        let db = rusqlite::Connection::open(self.root.join("data/conversations.db")).unwrap();
        let mut statement = db
            .prepare(
                "SELECT e.payload, a.model, a.state FROM events e JOIN model_attempts a ON e.attempt_id = a.id
                 WHERE e.kind = 'model_attempt_started' ORDER BY e.seq",
            )
            .unwrap();
        let rows = statement
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows.into_iter()
            .map(|(payload, model, state)| {
                let payload: Value = serde_json::from_str(&payload).unwrap();
                (payload["route"].as_str().unwrap_or("").to_string(), model, state)
            })
            .collect()
    }

    /// The reasons of the run-record entries named `event`, newest first.
    fn records(&self, event: &str) -> Vec<String> {
        crate::recovery_log::page(&self.context, &crate::run_record::Query::default())
            .unwrap()
            .records
            .into_iter()
            .filter(|record| record.event == event)
            .map(|record| record.reason)
            .collect()
    }

    async fn no_more_requests(&self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(50), self.model.accept())
                .await
                .is_err(),
            "the harness made another model request"
        );
    }
}

async fn ended(turn: &mut Turn) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(15), turn.wait())
        .await
        .expect("the turn did not end")
}

fn models(requests: &[Value]) -> Vec<String> {
    requests
        .iter()
        .map(|request| request["model"].as_str().unwrap_or("").to_string())
        .collect()
}

fn attempt(route: &str, model: &str, state: &str) -> (String, String, String) {
    (route.into(), model.into(), state.into())
}

fn class(summary: &str) -> &'static str {
    crate::model_failure::Failure::classify("", summary).class
}

fn two_routes() -> Value {
    json!({"routes":[{"id":"a","model":"model-a"},{"id":"b","model":"model-b"}]})
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_rejects_an_oversized_required_request_before_submission() {
    // The current input is only "reply". Its required instructions and menu need
    // more than the 100 tokens left after the per-request output reserve.
    let rig = rig("capacity-fixed", json!({"model":"fake","contextTokens":{"fake":4_196}}), None).await;
    let mut turn = rig.admit("capacity-fixed");
    let result = tokio::select! {
        result = ended(&mut turn) => result,
        _ = rig.model.accept() => panic!("submitted an oversized request"),
    };
    let reason = result.unwrap_err();
    assert_eq!(class(&reason), "capacity");
    assert!(matches!(
        Harness::open(&rig.context).unwrap().status("capacity-fixed").unwrap(),
        Some(Status::Failed(stored)) if stored == reason
    ));
    assert!(turn.route_failures().is_empty());
    assert_eq!(health(&rig), (states(&["fake=unknown"]), false));
    assert!(rig.attempts().is_empty(), "a local refusal is not a submitted attempt");
    assert!(!rig.root.join("data/token-usage-rust.jsonl").exists());
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_rechecks_destination_limits_and_endpoint_before_retry() {
    for (update, expected) in [("narrow", Some(128)), ("expand", Some(4096)), ("shrink", None), ("endpoint", None)] {
        let mut rig = rig("capacity-change", two_routes(), None).await;
        let mut turn = rig.admit(update);
        let (mut socket, _) = rig.model.accept().await.unwrap();
        let original = read_body(&mut socket).await;
        assert_eq!(original["max_tokens"], 4096);
        match update {
            "narrow" => rig.cfg["harness"]["routes"][0]["maxOutputTokens"] = json!(128),
            "expand" => rig.cfg["harness"]["routes"][0]["maxOutputTokens"] = json!(8192),
            "shrink" => rig.cfg["harness"]["contextTokens"] = json!({"a":1000}),
            _ => rig.cfg["harness"]["apiBaseUrl"] = json!(format!("http://{}/changed/", rig.model.local_addr().unwrap())),
        }
        rig.context.write_atomic(RuntimeArea::Config, "config.json", rig.cfg.to_string().as_bytes()).unwrap();
        socket.write_all(status(429, "retry-after-ms: 1\r\n").as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
        if let Some(max) = expected {
            let retried = serve(rig.model.clone(), vec![text("done")]);
            assert_eq!(ended(&mut turn).await, Ok("done".into()));
            assert_eq!(retried.await.unwrap()[0]["max_tokens"], max, "{update}");
        } else {
            let reason = tokio::select! {
                result = ended(&mut turn) => result.unwrap_err(),
                _ = rig.model.accept() => panic!("a retry outlived its destination or input limit"),
            };
            if update == "shrink" {
                assert_eq!(class(&reason), "capacity");
            }
            assert_eq!(rig.attempts().len(), 1);
            assert!(turn.route_failures().is_empty());
        }
        rig.no_more_requests().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_receipts_count_a_retry_and_two_actions_but_no_unchanged_recovery() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let rig = rig("capacity-counts", json!({"model":"fake"}), Some(console.local_addr().unwrap().port())).await;
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let receiver = serve(console.clone(), vec![ok.into()]);
    let tools = sse(&[
        json!({"id":"two","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{
            "role":"assistant","tool_calls":[
                {"index":0,"id":"lookup","type":"function","function":{"name":"memory_search",
                    "arguments":json!({"directory":true,"key":"private:8808","token":""}).to_string()}},
                {"index":1,"id":"sent","type":"function","function":{"name":"qq_send_private_message",
                    "arguments":json!({"userId":8808,"message":"one receipt"}).to_string()}}
            ]},"finish_reason":null}]}),
        stop("tool_calls"),
    ]);
    let rejected = status_with_code(400, "", Some("context_length_exceeded"));
    let server = serve(rig.model.clone(), vec![status(429, "retry-after-ms: 1\r\n"), tools, rejected]);
    let mut turn = rig.admit("measured");
    assert_eq!(class(&ended(&mut turn).await.unwrap_err()), "input-length");
    assert!(turn.sent_tool_reply());
    assert_eq!(receiver.await.unwrap()[0]["message"], "one receipt");
    let bodies = server.await.unwrap();
    assert_eq!(rig.attempts().len(), 3, "reassembly alone must not create a fourth attempt");
    let (events, _) = store::inspect_events(&rig.context, "measured", "private:8808", 0, &crate::pricing::resolve(None)).unwrap();
    let starts: Vec<_> = events.iter().filter(|event| event["kind"] == "model_attempt_started").collect();
    assert_eq!(starts.len(), bodies.len());
    for (event, body) in starts.iter().zip(&bodies) {
        assert_eq!(event["payload"]["requestBytes"], body.to_string().len());
        assert!(event["payload"]["estimatedInputTokens"].as_u64().unwrap() > 0);
    }
    let results: Vec<_> = events.iter().filter(|event| event["kind"] == "tool_result").collect();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|event| event["payload"]["state"] == "completed"));
    assert_eq!(events.last().unwrap()["kind"], "turn_ended");
    let end = &events.last().unwrap()["payload"];
    assert_eq!(end["cause"], "input-length");
    assert_eq!(end["requests"], 3);
    assert_eq!(end["toolCalls"], 2);
    assert_eq!(end["lastAttemptId"], starts[2]["attemptId"]);
    assert_eq!(end["lastFact"], results[1]["seq"]);
    assert!(end["deadlineMs"].is_number());
    assert!(end["elapsedMs"].is_number());
    assert!(tokio::time::timeout(Duration::from_millis(50), console.accept()).await.is_err());
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_recovers_from_a_definitive_length_rejection_only_once_across_failover() {
    let rig = rig("capacity-recovery", two_routes(), None).await;
    let previous = serve(rig.model.clone(), vec![text(&"earlier ".repeat(500)), text("latest correction")]);
    for id in ["old", "correction"] {
        assert!(ended(&mut rig.admit(id)).await.is_ok());
    }
    previous.await.unwrap();
    let rejected = status_with_code(400, "", Some("context_length_exceeded"));
    let server = serve(rig.model.clone(), vec![rejected.clone(), status(500, ""), rejected]);
    let error = ended(&mut rig.admit("length")).await.unwrap_err();
    assert_eq!(class(&error), "input-length");
    let bodies = server.await.unwrap();
    assert_eq!(models(&bodies), ["model-a", "model-a", "model-b"]);
    assert!(bodies[0].to_string().contains("earlier "));
    for next in &bodies[1..] {
        assert!(next.to_string().len() < bodies[0].to_string().len());
        assert!(!next.to_string().contains("earlier "));
        assert!(next.to_string().contains("latest correction"));
        assert_eq!(next["tools"], bodies[0]["tools"]);
        assert_eq!(next["max_tokens"], bodies[0]["max_tokens"]);
    }
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_does_not_authorize_a_smaller_retry_from_error_prose() {
    let rig = rig("capacity-prose", json!({"model":"fake"}), None).await;
    let seed = serve(rig.model.clone(), vec![text("disposable history")]);
    assert!(ended(&mut rig.admit("earlier")).await.is_ok());
    seed.await.unwrap();
    // A free-form message that looks exactly like a local diagnostic still
    // supplies no machine-readable provider code.
    let body = json!({"error":{"message":"model/backend input-length (CONTEXT_LENGTH_EXCEEDED)"}}).to_string();
    let response = format!(
        "HTTP/1.1 400 Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let server = serve(rig.model.clone(), vec![response]);
    let mut turn = rig.admit("untrusted");
    server.await.unwrap();
    let reason = tokio::select! {
        result = ended(&mut turn) => result.unwrap_err(),
        _ = rig.model.accept() => panic!("untrusted provider prose authorized a retry"),
    };
    assert_eq!(class(&reason), "backend");
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_shortens_only_the_replayed_tool_display_without_repeating_the_send() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let rig = rig("capacity-tool", json!({"model":"fake"}), Some(console.local_addr().unwrap().port())).await;
    let body = json!({"ok":true,"result":format!("report {} original-tail", "sample ".repeat(700))}).to_string();
    let receipt = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let receiver = serve(console.clone(), vec![receipt]);
    let rejected = status_with_code(400, "", Some("context_length_exceeded"));
    let provider = serve(rig.model.clone(), vec![send_call("once"), text("delivered"), rejected, text("done")]);
    assert_eq!(ended(&mut rig.admit("confirmed")).await, Ok("delivered".into()));
    assert_eq!(ended(&mut rig.admit("review")).await, Ok("done".into()));
    let requests = provider.await.unwrap();
    assert_eq!(receiver.await.unwrap()[0]["message"], "once");
    for body in &requests[1..=2] {
        assert!(body.to_string().contains("original-tail"), "the full tool result must arrive");
    }
    let smaller = &requests[3];
    assert!(smaller.to_string().len() < requests[2].to_string().len());
    let messages = smaller["messages"].as_array().unwrap();
    let response = messages.iter().position(|message| message["tool_call_id"] == "once")
        .expect("a reusable call and result were discarded instead of shortening the display");
    assert_eq!(messages[response - 1]["tool_calls"][0]["id"], "once");
    assert!(messages[response]["content"].as_str().unwrap().contains("report"));
    assert!(!smaller.to_string().contains("original-tail"));
    let (events, _) = store::inspect_events(&rig.context, "confirmed", "private:8808", 0, &crate::pricing::resolve(None)).unwrap();
    let result = events.iter().find(|e| e["kind"] == "tool_result").unwrap();
    assert!(result["payload"]["result"].to_string().contains("original-tail"));
    assert!(tokio::time::timeout(Duration::from_millis(50), console.accept()).await.is_err());
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_an_explicit_error_fails_over_to_the_next_route() {
    let rig = rig("failover", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(500, ""), text("from b")]);
    let mut turn = rig.admit("failover-1");
    assert_eq!(ended(&mut turn).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
    assert_eq!(
        rig.attempts(),
        [attempt("a", "model-a", "failed"), attempt("b", "model-b", "completed")],
        "each attempt records its route"
    );
    let failures = turn.route_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!((failures[0].route.as_str(), failures[0].model.as_str()), ("a", "model-a"));
    assert_eq!(failures[0].failure.class, "backend");
    assert_eq!(turn.model(), "model-b", "the turn reports the route that answered");
    let steps = rig.records("failover-step");
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert!(
        steps[0].contains("route a") && steps[0].contains(" bytes;") && steps[0].contains("next route b"),
        "the record names the route and the request size: {steps:?}"
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_diagnostic_like_answer_without_fallback() {
    let rig = rig("diagnostic-answer", two_routes(), None).await;
    let answer = "Error: quota timeout is a sample diagnostic";
    let server = serve(rig.model.clone(), vec![text(answer)]);
    let mut turn = rig.admit("diagnostic-answer-1");
    assert_eq!(
        ended(&mut turn).await,
        Ok(answer.to_string()),
        "successful text must be kept exactly"
    );
    assert_eq!(models(&server.await.unwrap()), ["model-a"]);
    assert_eq!(rig.attempts(), [attempt("a", "model-a", "completed")]);
    assert!(turn.route_failures().is_empty());
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_refusal_fails_over_to_the_next_route() {
    let rig = rig("refusal", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![refusal(), text("from b")]);
    let mut turn = rig.admit("refusal-1");
    assert_eq!(ended(&mut turn).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
    let failures = turn.route_failures();
    assert!(
        failures.len() == 1 && failures[0].model == "model-a" && failures[0].failure.class == "refusal",
        "the refused route is reported with its model: {failures:?}"
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_the_degraded_route_starts_the_next_turn_until_the_chain_changes() {
    let mut rig = rig("sticky", two_routes(), None).await;
    let first = serve(rig.model.clone(), vec![status(500, ""), text("from b")]);
    assert_eq!(ended(&mut rig.admit("sticky-1")).await, Ok("from b".to_string()));
    assert_eq!(models(&first.await.unwrap()), ["model-a", "model-b"]);
    let second = serve(rig.model.clone(), vec![text("still b")]);
    assert_eq!(ended(&mut rig.admit("sticky-2")).await, Ok("still b".to_string()));
    assert_eq!(models(&second.await.unwrap()), ["model-b"], "the next turn starts on the degraded route");
    rig.cfg["harness"]["routes"][1]["maxOutputTokens"] = json!(1000);
    let third = serve(rig.model.clone(), vec![text("from a")]);
    assert_eq!(ended(&mut rig.admit("sticky-3")).await, Ok("from a".to_string()));
    assert_eq!(models(&third.await.unwrap()), ["model-a"], "a changed chain starts on its first route");
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_restart_starts_on_the_first_route() {
    let rig = rig("restart", two_routes(), None).await;
    let first = serve(rig.model.clone(), vec![status(500, ""), text("from b")]);
    assert_eq!(ended(&mut rig.admit("restart-1")).await, Ok("from b".to_string()));
    assert_eq!(models(&first.await.unwrap()), ["model-a", "model-b"]);
    // A new process has an empty route memory.
    routes::with_memory(&rig.context, |memory| {
        *memory = routes::RouteMemory::default()
    });
    let second = serve(rig.model.clone(), vec![text("from a")]);
    assert_eq!(ended(&mut rig.admit("restart-2")).await, Ok("from a".to_string()));
    assert_eq!(models(&second.await.unwrap()), ["model-a"]);
    assert_eq!(
        rig.attempts(),
        [
            attempt("a", "model-a", "failed"),
            attempt("b", "model-b", "completed"),
            attempt("a", "model-a", "completed"),
        ],
        "the durable attempts keep each route"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_two_failovers_spend_the_conversation_budget_across_turns() {
    let chain = json!({"routes":[{"id":"a","model":"model-a"},{"id":"b","model":"model-b"},
        {"id":"c","model":"model-c"},{"id":"d","model":"model-d"}]});
    let rig = rig("cap", chain, None).await;
    let first = serve(rig.model.clone(), vec![status(500, ""), status(500, ""), status(500, "")]);
    let mut turn = rig.admit("cap-1");
    assert!(ended(&mut turn).await.is_err());
    assert_eq!(models(&first.await.unwrap()), ["model-a", "model-b", "model-c"], "route d is past the cap of two");
    assert_eq!(turn.route_failures().len(), 3, "each failed route is reported");
    assert_eq!(rig.records("route-failed").len(), 1);
    let second = serve(rig.model.clone(), vec![status(500, "")]);
    assert!(ended(&mut rig.admit("cap-2")).await.is_err());
    assert_eq!(
        models(&second.await.unwrap()),
        ["model-c"],
        "the next turn starts on the degraded route and the spent budget holds until a turn completes"
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_plain_429_retries_the_same_route_after_its_wait_hint() {
    let rig = rig("rate-limit", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, "retry-after-ms: 40\r\n"), text("after the wait")]);
    let begun = std::time::Instant::now();
    let mut turn = rig.admit("rate-limit-1");
    assert_eq!(ended(&mut turn).await, Ok("after the wait".to_string()));
    assert!(begun.elapsed() >= Duration::from_millis(40), "the wait hint was honoured");
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a"]);
    assert!(turn.route_failures().is_empty(), "a retried rate limit is not a route failure");
    let retries = rig.records("route-retry");
    assert!(
        retries.len() == 1 && retries[0].contains("route a") && retries[0].contains("after 40 ms"),
        "{retries:?}"
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_repeat_429_on_the_unchanged_request_moves_to_the_next_route() {
    let rig = rig("repeat-429", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, ""), status(429, ""), text("from b")]);
    let mut turn = rig.admit("repeat-429-1");
    assert_eq!(ended(&mut turn).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a", "model-b"]);
    let failures = turn.route_failures();
    assert!(failures.len() == 1 && failures[0].route == "a" && failures[0].failure.class == "quota", "{failures:?}");
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_quota_on_every_route_ends_the_turn_after_two_requests_each() {
    let rig = rig("all-quota", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, ""), status(429, ""), status(429, ""), status(429, "")]);
    let mut turn = rig.admit("all-quota-1");
    let result = ended(&mut turn).await;
    assert!(result.as_ref().is_err_and(|reason| class(reason) == "quota"), "{result:?}");
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a", "model-b", "model-b"]);
    let routes: Vec<String> = turn.route_failures().into_iter().map(|failure| failure.route).collect();
    let reopened = RuntimeContext::from_root(&rig.root).unwrap();
    let (events, _) = store::inspect_events(&reopened, "all-quota-1", "private:8808", 0, &Default::default()).unwrap();
    let terminal = &events.last().unwrap()["payload"];
    assert_eq!(terminal["cause"], "route-exhausted");
    assert_eq!(terminal["providerCause"], "quota");
    assert_eq!(routes, ["a", "b"]);
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_retry429_off_or_a_long_wait_hint_moves_on_at_the_first_429() {
    let off = json!({"routes":[{"id":"a","model":"model-a","retry429":false},{"id":"b","model":"model-b"}]});
    let rig_off = rig("retry429-off", off, None).await;
    let server = serve(rig_off.model.clone(), vec![status(429, ""), text("from b")]);
    assert_eq!(ended(&mut rig_off.admit("retry429-off-1")).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
    let rig_long = rig("long-hint", two_routes(), None).await;
    let server = serve(rig_long.model.clone(), vec![status(429, "retry-after: 31\r\n"), text("from b")]);
    let begun = std::time::Instant::now();
    assert_eq!(ended(&mut rig_long.admit("long-hint-1")).await, Ok("from b".to_string()));
    assert!(begun.elapsed() < Duration::from_secs(10), "a hint over 30 s is not waited for");
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_empty_answers_retry_three_times_then_fail_over() {
    let rig = rig("empty", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![empty(), empty(), empty(), empty(), text("from b")]);
    let mut turn = rig.admit("empty-1");
    assert_eq!(ended(&mut turn).await, Ok("from b".to_string()));
    assert_eq!(
        models(&server.await.unwrap()),
        ["model-a", "model-a", "model-a", "model-a", "model-b"],
        "three retries on the same route, then the next route"
    );
    let failures = turn.route_failures();
    assert!(failures.len() == 1 && failures[0].failure.class == "empty-response", "{failures:?}");
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_one_empty_answer_retried_completes_on_the_same_route() {
    let rig = rig("empty-once", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![empty(), text("second try")]);
    let mut turn = rig.admit("empty-once-1");
    assert_eq!(ended(&mut turn).await, Ok("second try".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a"]);
    assert!(turn.route_failures().is_empty());
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_successful_send_stops_failover() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let rig = rig("sent", two_routes(), Some(console.local_addr().unwrap().port())).await;
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let console_task = serve(console.clone(), vec![ok.to_string()]);
    let server = serve(rig.model.clone(), vec![send_call("send-7"), status(500, "")]);
    let mut turn = rig.admit("sent-1");
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a"]);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), rig.model.accept())
            .await
            .is_err(),
        "no other route after a send"
    );
    assert!(ended(&mut turn).await.is_err());
    assert!(turn.sent_tool_reply(), "the send went out");
    assert_eq!(console_task.await.unwrap()[0]["message"], "send-7");
    assert_eq!(turn.route_failures().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_retired_limits_allow_retry_and_failover_at_each_routes_output_cap() {
    let mut chain = two_routes();
    chain["maxSteps"] = json!(2);
    chain["maxTokens"] = json!(30);
    chain["routes"][0]["maxOutputTokens"] = json!(512);
    chain["routes"][1]["maxOutputTokens"] = json!(128);
    let rig = rig("retired-step-limit", chain, None).await;
    let server = serve(
        rig.model.clone(),
        vec![empty(), status(500, ""), text("done")],
    );
    assert_eq!(
        ended(&mut rig.admit("retired-step-limit")).await,
        Ok("done".into())
    );
    let requests = server.await.unwrap();
    assert_eq!(models(&requests), ["model-a", "model-a", "model-b"]);
    assert_eq!(requests[0]["max_tokens"], 512);
    assert_eq!(requests[1]["max_tokens"], 512);
    assert_eq!(requests[2]["max_tokens"], 128);
    assert_eq!(
        usage_places(&usage_rows(&rig)),
        [
            usage_place("a", "model-a", 0, 0),
            ("a".into(), "model-a".into(), 1, 1, Value::Null),
            usage_place("b", "model-b", 2, 2)
        ]
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_retired_limits_allow_the_tool_and_its_final_reply() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let chain = json!({"maxTokens":30, "routes":[
        {"id":"a","model":"model-a","maxOutputTokens":256}
    ]});
    let rig = rig(
        "retired-token-limit",
        chain,
        Some(console.local_addr().unwrap().port()),
    )
    .await;
    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let receiver = serve(console.clone(), vec![ok.into()]);
    let server = serve(
        rig.model.clone(),
        vec![empty(), send_call("send-once"), text("done")],
    );
    let mut turn = rig.admit("retired-token-limit");
    assert_eq!(ended(&mut turn).await, Ok("done".into()));
    assert!(turn.sent_tool_reply());
    assert_eq!(receiver.await.unwrap()[0]["message"], "send-once");
    let requests = server.await.unwrap();
    assert_eq!(models(&requests), ["model-a", "model-a", "model-a"]);
    assert!(requests.iter().all(|r| r["max_tokens"] == 256));
    assert!(requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "tool" && message["tool_call_id"] == "send-once"));
    assert_eq!(
        usage_places(&usage_rows(&rig)),
        [
            usage_place("a", "model-a", 0, 0),
            usage_place("a", "model-a", 1, 1),
            usage_place("a", "model-a", 2, 0)
        ]
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_retired_limits_keep_the_same_retry_allowance() {
    for old_limit in [15, 16] {
        let mut chain = two_routes();
        chain["maxTokens"] = json!(old_limit);
        let rig = rig("retired-retry", chain, None).await;
        let server = serve(rig.model.clone(), vec![empty(), text("done")]);
        assert_eq!(
            ended(&mut rig.admit("retired-retry")).await,
            Ok("done".into())
        );
        let requests = server.await.unwrap();
        assert_eq!(models(&requests), ["model-a", "model-a"]);
        assert_eq!(requests[1]["max_tokens"], 4096);
        rig.no_more_requests().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_send_each_routes_effort_and_output_cap() {
    let chain = json!({"routes":[{"id":"a","model":"model-a","reasoningEffort":"high","maxOutputTokens":1000}]});
    let rig = rig("wire", chain, None).await;
    let server = serve(rig.model.clone(), vec![text("ok")]);
    assert_eq!(ended(&mut rig.admit("wire-1")).await, Ok("ok".to_string()));
    let requests = server.await.unwrap();
    let request = &requests[0];
    assert_eq!(request["reasoning_effort"], "high");
    assert_eq!(request["max_tokens"], 1000);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_a_config_without_routes_keeps_its_one_route() {
    let rig = rig("legacy", json!({"model":"legacy-model"}), None).await;
    let server = serve(rig.model.clone(), vec![text("ok")]);
    assert_eq!(ended(&mut rig.admit("legacy-1")).await, Ok("ok".to_string()));
    let requests = server.await.unwrap();
    let request = &requests[0];
    assert_eq!(request["model"], "legacy-model");
    assert_eq!(request["max_tokens"], 4096);
    assert!(request.get("reasoning_effort").is_none(), "no effort is sent: {request}");
    assert_eq!(rig.attempts(), [attempt("legacy-model", "legacy-model", "completed")]);
}

/// A stop on `length`: the answer ran out of output. It reports 15 tokens of usage, as the other answers do.
fn length() -> String {
    sse(&[stop("length")])
}

#[tokio::test(flavor = "current_thread")]
async fn harness_routes_retired_limits_keep_unsafe_stops_and_refusals_visible_on_both_routes() {
    for (response, expected) in [
        (length(), "output-truncated"),
        (content_filter(), "refusal"),
        (refusal_delta(), "refusal"),
    ] {
        for old_limit in [20, 15] {
            let mut chain = two_routes();
            chain["maxTokens"] = json!(old_limit);
            chain["routes"][1]["maxOutputTokens"] = json!(256);
            let rig = rig("retired-stop", chain, None).await;
            let server = serve(rig.model.clone(), vec![response.clone(), response.clone()]);
            let mut turn = rig.admit("retired-stop");
            let result = ended(&mut turn).await;
            assert!(result
                .as_ref()
                .is_err_and(|reason| class(reason) == expected));
            assert_eq!(turn.route_failures().len(), 2);
            let requests = server.await.unwrap();
            assert_eq!(models(&requests), ["model-a", "model-b"]);
            assert_eq!(requests[1]["max_tokens"], 256);
            assert_eq!(
                usage_places(&usage_rows(&rig)),
                [
                    usage_place("a", "model-a", 0, 0),
                    usage_place("b", "model-b", 1, 1)
                ]
            );
            rig.no_more_requests().await;
        }
    }
}

/// A provider content-filter stop: the refused flag is set on its frame, and the stream reports 15 tokens of usage.
fn content_filter() -> String {
    sse(&[stop("content_filter")])
}

/// A refusal in `delta.refusal`, then a normal stop with 15 tokens of usage.
fn refusal_delta() -> String {
    sse(&[
        json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"refusal":"declined"},"finish_reason":null}]}),
        stop("stop"),
    ])
}

/// #173: the token-ledger rows the turns' usage facts wrote, in order.
fn usage_rows(rig: &Rig) -> Vec<Value> {
    std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["k"] == "turn")
        .collect()
}

/// Each row's (route, model, step, retry, buckets).
fn usage_places(rows: &[Value]) -> Vec<(String, String, i64, i64, Value)> {
    rows.iter()
        .map(|row| {
            (
                row["route"].as_str().unwrap_or("").to_string(),
                row["model"].as_str().unwrap_or("").to_string(),
                row["step"].as_i64().unwrap_or(-1),
                row["retry"].as_i64().unwrap_or(-1),
                row["b"].clone(),
            )
        })
        .collect()
}

/// A place with the buckets of the 15 tokens every scripted answer reports (`stop`).
fn usage_place(route: &str, model: &str, step: i64, retry: i64) -> (String, String, i64, i64, Value) {
    (
        route.into(),
        model.into(),
        step,
        retry,
        json!({"cacheMiss": 12, "cacheHit": 0, "cacheWrite": 0, "output": 3, "reasoning": 0}),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn harness_usage_each_submission_is_recorded_and_only_measured_totals_are_billed() {
    let rig = rig("usage-attempts", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(500, ""), empty(), text("from b")]);
    let mut turn = rig.admit("usage-attempts-1");
    assert_eq!(ended(&mut turn).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b", "model-b"]);
    let rows = usage_rows(&rig);
    assert_eq!(
        usage_places(&rows),
        [
            ("a".into(), "model-a".into(), 0, 0, Value::Null),
            usage_place("b", "model-b", 1, 1),
            usage_place("b", "model-b", 2, 2)
        ],
        "the 500 remains unmetered, and the empty answer and retry each report their usage"
    );
    for row in &rows {
        assert_eq!(row["sid"], json!(usage::session("private:8808")), "{row}");
        assert_eq!(
            (row["k"].as_str(), row["key"].as_str(), row["job"].as_str(), row["engine"].as_str()),
            (Some("turn"), Some("private:8808"), Some("turn"), Some("harness"))
        );
    }
    assert_eq!(rows[0]["turn"], rows[1]["turn"], "one turn number for the whole turn");
    let ledger = crate::ledger::Ledger::load_all_for_runtime(&rig.context).unwrap();
    let summary = ledger.summary(&crate::pricing::resolve(None), 50);
    assert_eq!(summary["conversations"][0]["key"], "private:8808");
    assert_eq!(
        (summary["totals"]["turns"].as_i64(), summary["totals"]["steps"].as_i64(), summary["totals"]["totalTokens"].as_f64()),
        (Some(1), Some(2), Some(30.0)),
        "the console totals count the turn, both answered attempts and their tokens"
    );
    assert_eq!(ledger.dsh_comparable_samples().count(), 0, "harness usage is never compared with DSH's own total");
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn harness_usage_a_refused_answer_is_recorded_before_its_failover() {
    let rig = rig("usage-refused", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![content_filter(), text("from b")]);
    assert_eq!(ended(&mut rig.admit("usage-refused-1")).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
    assert_eq!(
        usage_places(&usage_rows(&rig)),
        [usage_place("a", "model-a", 0, 0), usage_place("b", "model-b", 1, 1)],
        "the refused answer was paid for: it is a sample of route a"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn harness_usage_each_turn_has_its_own_later_number() {
    let rig = rig("usage-turns", two_routes(), None).await;
    let first = serve(rig.model.clone(), vec![text("one")]);
    assert_eq!(ended(&mut rig.admit("usage-turns-1")).await, Ok("one".to_string()));
    first.await.unwrap();
    let second = serve(rig.model.clone(), vec![text("two")]);
    assert_eq!(ended(&mut rig.admit("usage-turns-2")).await, Ok("two".to_string()));
    second.await.unwrap();
    let rows = usage_rows(&rig);
    assert_eq!(usage_places(&rows), [usage_place("a", "model-a", 0, 0), usage_place("a", "model-a", 0, 0)]);
    assert!(rows[0]["turn"].as_i64() < rows[1]["turn"].as_i64(), "{rows:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn harness_usage_retired_limits_keep_final_replies_and_record_only_reported_tokens() {
    let mut chain = two_routes();
    chain["maxTokens"] = json!(10);
    let rig = rig("retired-usage", chain, None).await;
    let mut no_usage = stop("stop");
    no_usage.as_object_mut().unwrap().remove("usage");
    let reply = sse(&[
        json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"unmetered"},"finish_reason":null}]}),
        no_usage,
    ]);
    let server = serve(rig.model.clone(), vec![text("metered"), reply]);
    assert_eq!(ended(&mut rig.admit("metered")).await, Ok("metered".into()));
    assert_eq!(
        ended(&mut rig.admit("unmetered")).await,
        Ok("unmetered".into())
    );
    assert!(server
        .await
        .unwrap()
        .iter()
        .all(|r| r["max_tokens"] == 4096));
    let rows = usage_rows(&rig);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        usage_places(&rows[..1]),
        [usage_place("a", "model-a", 0, 0)]
    );
    assert_eq!(rows[1].get("b"), Some(&Value::Null));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_usage_rate_limits_each_record_an_unknown_measurement() {
    let rig = rig("usage-quota", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, ""), status(429, ""), status(429, ""), status(429, "")]);
    assert!(ended(&mut rig.admit("usage-quota-1")).await.is_err());
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a", "model-b", "model-b"]);
    let records = usage_rows(&rig);
    assert_eq!(records.len(), 4);
    assert!(records.iter().all(|row| row["b"].is_null()));
    assert_eq!(records.iter().map(|row| row["step"].as_i64().unwrap()).collect::<Vec<_>>(), [0, 1, 2, 3]);
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_usage_preserves_cache_zero_missing_contradictory_and_late_counts_after_reopen() {
    let rig = rig("measurement", json!({"model":"fake"}), None).await;
    let prices = crate::pricing::resolve(Some(&json!({
        "unit":1, "peakMultiplier":1,
        "models":{"fake":{"off":{"cacheHit":1,"cacheMiss":3,"cacheWrite":7,"output":5}}}
    })));
    let mut full = json!({"prompt_tokens":100, "completion_tokens":2, "total_tokens":102,
        "completion_tokens_details":{"reasoning_tokens":1}});
    let missing_details = full.clone();
    full["prompt_tokens_details"] = json!({"cached_tokens":99,"cache_creation_tokens":1});
    let mut cold = full.clone();
    cold["prompt_tokens_details"] = json!({"cached_tokens":0,"cache_creation_tokens":0});
    let mut inconsistent = full.clone();
    inconsistent["total_tokens"] = json!(200);
    let zero = json!({"prompt_tokens":0, "completion_tokens":0, "total_tokens":0});
    for (id, usage, state, cached, cost) in [
        ("hit", full.clone(), "reported", Some(99), Some(116.0)),
        ("cold", cold, "reported", Some(0), Some(310.0)),
        ("no-detail", missing_details, "reported", None, None),
        ("zero", zero, "reported", None, Some(0.0)),
        ("missing", Value::Null, "unavailable", None, None),
        ("conflict", inconsistent, "contradictory", Some(99), None),
        ("tail", full, "reported", Some(99), Some(116.0)),
    ] {
        let mut stop = stop("stop");
        stop.as_object_mut().unwrap().remove("usage");
        let mut frames = vec![
            json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[{"index":0,
                "delta":{"role":"assistant","content":"ok"},"finish_reason":null}]}),
            stop,
        ];
        if id == "tail" {
            frames.push(json!({"id":"fake-7","object":CHUNK,"model":"fake","choices":[], "usage":usage}));
        } else if !usage.is_null() {
            frames[1]["usage"] = usage;
        }
        let server = serve(rig.model.clone(), vec![sse(&frames)]);
        assert_eq!(ended(&mut rig.admit(id)).await, Ok("ok".into()));
        assert_eq!(server.await.unwrap().len(), 1);
        let inspect = |prices: &crate::pricing::PriceTable| {
            let (events, _) = store::inspect_events(&rig.context, id, "private:8808", 0, prices).unwrap();
            events.into_iter().find(|event| event["kind"] == "assistant").unwrap()["payload"]["usage"].clone()
        };
        let measured = inspect(&prices);
        assert_eq!(measured["state"], state, "{id}");
        assert_eq!(measured["cachedInput"], json!(cached), "{id}");
        assert_eq!(measured["cost"].as_f64(), cost, "{id}");
        assert_eq!(measured["late"], id == "tail", "{id}");
        assert!(inspect(&crate::pricing::resolve(None))["cost"].is_null(), "unknown model price");
    }
    let rows = usage_rows(&rig);
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0]["b"], json!({"cacheHit":99,"cacheMiss":0,"cacheWrite":1,"output":2,"reasoning":1}));
    assert_eq!(rows[1]["usage"]["cachedInput"], 0);
    assert!(rows[2]["usage"]["cachedInput"].is_null());
    assert_eq!(rows[3]["b"]["output"], 0);
    assert!(rows[4]["b"].is_null() && rows[5]["b"].is_null());
    assert_eq!(usage::reconcile_startup(&rig.context).unwrap(), 0, "no duplicate charges");
}

/// #174: the health check's view of the rig's chain (`route_health::report`): each route as `id=state`, and whether
/// every route has failed.
fn health(rig: &Rig) -> (Vec<String>, bool) {
    let report = route_health::report(&rig.context, &rig.cfg).unwrap();
    let states = report["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|route| format!("{}={}", route["id"].as_str().unwrap(), route["state"].as_str().unwrap()))
        .collect();
    (states, report["allFailed"] == true)
}

fn states(list: &[&str]) -> Vec<String> {
    list.iter().map(|state| state.to_string()).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn route_health_a_failover_marks_the_failed_route_and_the_answering_route() {
    let rig = rig("health-failover", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(500, ""), text("from b")]);
    assert_eq!(ended(&mut rig.admit("health-failover-1")).await, Ok("from b".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-b"]);
    assert_eq!(health(&rig), (states(&["a=failed", "b=ok"]), false));
    assert_eq!(route_health::report(&rig.context, &rig.cfg).unwrap()["routes"][0]["class"], "backend");
}

#[tokio::test(flavor = "current_thread")]
async fn route_health_a_retried_rate_limit_is_no_route_failure() {
    let rig = rig("health-retry", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, "retry-after-ms: 1\r\n"), text("after the wait")]);
    assert_eq!(ended(&mut rig.admit("health-retry-1")).await, Ok("after the wait".to_string()));
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a"]);
    assert_eq!(health(&rig), (states(&["a=ok", "b=unknown"]), false));
}

#[tokio::test(flavor = "current_thread")]
async fn route_health_quota_on_every_route_starts_an_episode_that_the_next_answer_ends() {
    let rig = rig("health-all-failed", two_routes(), None).await;
    let server = serve(rig.model.clone(), vec![status(429, ""), status(429, ""), status(429, ""), status(429, "")]);
    assert!(ended(&mut rig.admit("health-all-failed-1")).await.is_err());
    assert_eq!(models(&server.await.unwrap()), ["model-a", "model-a", "model-b", "model-b"]);
    assert_eq!(health(&rig), (states(&["a=failed", "b=failed"]), true));
    let next = serve(rig.model.clone(), vec![text("back")]);
    assert_eq!(ended(&mut rig.admit("health-all-failed-2")).await, Ok("back".to_string()));
    assert_eq!(models(&next.await.unwrap()), ["model-b"], "the next turn starts on the degraded route");
    assert_eq!(health(&rig), (states(&["a=failed", "b=ok"]), false), "an answer ends the episode");
}

#[tokio::test(flavor = "current_thread")]
async fn route_health_a_retry_that_never_answers_is_no_route_failure() {
    let rig = rig("health-stalled-retry", two_routes(), None).await;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let listener = rig.model.clone();
    let server = tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        read_body(&mut first).await;
        first.write_all(status(429, "retry-after-ms: 1\r\n").as_bytes()).await.unwrap();
        let _ = first.shutdown().await;
        let (mut second, _) = listener.accept().await.unwrap();
        read_body(&mut second).await;
        let _ = reached_tx.send(());
        // The retried request is never answered: the connection stays open until the test drops the server.
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(second);
    });
    let mut turn = rig.admit("health-stalled-retry-1");
    tokio::time::timeout(Duration::from_secs(10), reached_rx)
        .await
        .expect("the retry reached the model")
        .unwrap();
    assert_eq!(health(&rig), (states(&["a=unknown", "b=unknown"]), false), "a retried miss is no route failure");
    assert!(turn.route_failures().is_empty());
    turn.cancel();
    assert!(ended(&mut turn).await.is_err(), "the cancelled turn ends");
    server.abort();
    assert_eq!(health(&rig), (states(&["a=unknown", "b=unknown"]), false), "a cancelled turn is no route failure");
}

/// #162: routes a, b and c, with `harness.firstRoute` set to `first` in the configuration.
fn three_routes_first(first: &str) -> Value {
    json!({"firstRoute": first, "routes":[{"id":"a","model":"model-a"},{"id":"b","model":"model-b"},{"id":"c","model":"model-c"}]})
}

#[tokio::test(flavor = "current_thread")]
async fn model_route_health_keys_on_the_configured_chain_whatever_order_a_turn_walks() {
    let rig = rig("route-health-walk", three_routes_first("b"), None).await;
    let server = serve(rig.model.clone(), vec![status(500, ""), text("from a")]);
    assert_eq!(ended(&mut rig.admit("route-health-walk-1")).await, Ok("from a".to_string()));
    let requests = server.await.unwrap();
    assert_eq!(
        health(&rig),
        (states(&["a=ok", "b=failed", "c=unknown"]), false),
        "b is walked first; route health names each route of the configured chain"
    );
    assert_eq!(
        models(&requests),
        ["model-b", "model-a"],
        "harness.firstRoute first, then the other routes in configured order"
    );
    // The next turn starts on the degraded route a and fails on a and c: with b failed before, every route of the
    // configured chain has failed, and the outage episode is the configured chain's.
    let second = serve(rig.model.clone(), vec![status(500, ""), status(500, "")]);
    assert!(ended(&mut rig.admit("route-health-walk-2")).await.is_err());
    assert_eq!(models(&second.await.unwrap()), ["model-a", "model-c"]);
    assert_eq!(
        health(&rig),
        (states(&["a=failed", "b=failed", "c=failed"]), true),
        "every route failed: one episode of the configured chain"
    );
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn model_route_a_conversations_own_route_starts_its_next_turn_and_a_reset_restores_the_configured_order() {
    let rig = rig("own-route", three_routes_first("b"), None).await;
    let chosen = crate::settings::apply_conversation(
        &rig.context, "private:8808", "conversation.route", &json!("c"), "administrator", "console",
    );
    assert_eq!(chosen.map(|applied| applied.changed), Ok(true), "the route is stored for the conversation");
    assert_eq!(
        routes::selected(&rig.context, &rig.cfg, "private:8808").as_deref(),
        Some("c"),
        "the conversation's own route wins over harness.firstRoute"
    );
    let first = serve(rig.model.clone(), vec![status(500, ""), status(500, ""), text("from b")]);
    assert_eq!(ended(&mut rig.admit("own-route-1")).await, Ok("from b".to_string()));
    assert_eq!(
        models(&first.await.unwrap()),
        ["model-c", "model-a", "model-b"],
        "its own route first, then the other routes in configured order"
    );
    // A reset stores none for this conversation: its next turn walks the configured order whatever harness.firstRoute
    // says, and starts on that order's first route, not on route b, where the other order's failover memory stands.
    let reset = crate::settings::reset_conversation(&rig.context, "private:8808", "conversation.route", "administrator");
    assert_eq!(reset.map(|applied| applied.changed), Ok(true), "the reset is stored");
    assert_eq!(routes::selected(&rig.context, &rig.cfg, "private:8808"), None, "a reset stores none");
    let second = serve(rig.model.clone(), vec![text("from a")]);
    assert_eq!(ended(&mut rig.admit("own-route-2")).await, Ok("from a".to_string()));
    assert_eq!(models(&second.await.unwrap()), ["model-a"], "the configured order from the next turn");
    rig.no_more_requests().await;
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, Value) {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0, "truncated fixture request");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..split]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if bytes.len() >= split + 4 + length {
                let request_line = head.lines().next().unwrap_or("").to_string();
                let auth = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                let body = serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap_or(Value::Null);
                return (request_line, auth, body);
            }
        }
    }
}

fn non_streaming_json(answer: &str) -> String {
    let body = json!({
        "id": "fake-oneshot",
        "object": "chat.completion",
        "model": "fake",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": answer},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
    })
    .to_string();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[tokio::test(flavor = "current_thread")]
async fn model_endpoint_preserves_explicit_path_prefix_for_turns_and_one_shot() {
    let mut rig = rig("explicit-path-prefix", json!({"model": "model-a"}), None).await;
    let port = rig.model.local_addr().unwrap().port();
    let prefixed = format!("http://127.0.0.1:{port}/compatible-mode/v1");
    std::fs::write(
        rig.root.join("dependencies.json"),
        json!({
            "dsh": format!("http://127.0.0.1:{port}"),
            "model": prefixed,
            "onebot": format!("http://127.0.0.1:{port}"),
        })
        .to_string(),
    )
    .unwrap();
    rig.context = RuntimeContext::from_root(&rig.root).unwrap();

    let redirect_target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_url = format!("http://{}/v1/chat/completions", redirect_target.local_addr().unwrap());
    let redirect_response = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirect_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );

    let listener = rig.model.clone();
    let responses = vec![
        text("streamed ok"),
        non_streaming_json("digest ok"),
        status_with_code(500, "", Some("secret_synthetic-model-key-7")),
        status_with_code(500, "", Some("secret_synthetic-model-key-7")),
        redirect_response,
    ];
    let server = tokio::spawn(async move {
        let mut captured = Vec::new();
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .expect("the fixture received no request")
                .unwrap();
            captured.push(read_http_request(&mut socket).await);
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
        captured
    });

    assert_eq!(ended(&mut rig.admit("prefixed-stream")).await, Ok("streamed ok".to_string()));
    let ctx_ok = rig.context.clone();
    let cfg_ok = rig.cfg.clone();
    let one_shot_ok = tokio::task::spawn_blocking(move || {
        crate::harness::one_shot::digest_model(&ctx_ok, &cfg_ok)
            .unwrap()
            .complete("", "ping")
    })
    .await
    .unwrap();
    assert_eq!(one_shot_ok, Ok("digest ok".to_string()));
    let ctx_err = rig.context.clone();
    let cfg_err = rig.cfg.clone();
    let one_shot_err = tokio::task::spawn_blocking(move || {
        crate::harness::one_shot::digest_model(&ctx_err, &cfg_err)
            .unwrap()
            .complete_failure("", "ping-fail")
    })
    .await
    .unwrap();
    let err = one_shot_err.expect_err("500 must fail");
    assert_eq!(err.class, "backend");
    assert!(!format!("{err:?}").contains("synthetic-model-key-7"));

    let mut stream_err_turn = rig.admit("prefixed-stream-err");
    let stream_err = ended(&mut stream_err_turn).await.expect_err("500 stream must fail");
    assert!(!stream_err.contains("synthetic-model-key-7"));
    for failure in stream_err_turn.route_failures() {
        assert!(!failure.failure.summary().contains("synthetic-model-key-7"));
    }
    for reason in rig.records("route-failed") {
        assert!(!reason.contains("synthetic-model-key-7"));
    }

    let mut redirect_turn = rig.admit("prefixed-redirect");
    assert!(ended(&mut redirect_turn).await.is_err(), "307 redirect must fail without following");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), redirect_target.accept())
            .await
            .is_err(),
        "model client must never follow HTTP redirects"
    );

    let captured = server.await.unwrap();
    assert_eq!(captured.len(), 5);
    for (request_line, auth, _body) in &captured {
        assert!(
            request_line.starts_with("POST /compatible-mode/v1/chat/completions "),
            "unexpected request path: {request_line}"
        );
        assert_eq!(auth, "Bearer synthetic-model-key-7");
    }
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn ticket443_live_endpoint_switch_and_db_key_without_disk_file() {
    let rig = rig("live-endpoint-switch", json!({"model": "fake-live"}), None).await;
    // Remove disk key file; DB harness.apiKey must suffice on its own.
    std::fs::remove_file(rig.root.join("config/harness-api-key")).unwrap();
    let ep_d = rig.context.dependency_url("model").unwrap().to_string();
    crate::settings::apply(&rig.context, "harness.apiKey", &json!("fixture-db-key-d"), "administrator", "console")
        .unwrap();

    let server1 = tokio::spawn({
        let listener = rig.model.clone();
        async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let req = read_http_request(&mut socket).await;
            socket.write_all(text("answer from ep_d").as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req
        }
    });
    let mut turn1 = rig.admit("live-switch-1");
    assert_eq!(ended(&mut turn1).await, Ok("answer from ep_d".to_string()));
    assert_eq!(server1.await.unwrap().1, "Bearer fixture-db-key-d");

    // Start a second endpoint and switch harness.apiBaseUrl + harness.apiKey WITHOUT creating a new RuntimeContext.
    let listener2 = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let ep2 = format!("http://{}/compatible-mode/v1", listener2.local_addr().unwrap());
    crate::settings::apply(&rig.context, "harness.apiBaseUrl", &json!(ep2), "administrator", "console").unwrap();
    // Before setting key for ep2, even if disk key is restored, fail closed and never leak disk key to ep2!
    std::fs::write(rig.root.join("config/harness-api-key"), "fixture-disk-must-not-leak").unwrap();
    let err = ModelRoute::for_conversation(&rig.context, &rig.cfg, "private:8808").err().unwrap_or_default();
    assert_eq!(err, "Set harness.apiKey in Settings for the current model endpoint.");

    crate::settings::apply(&rig.context, "harness.apiKey", &json!("fixture-db-key-ep2"), "administrator", "console")
        .unwrap();
    let server2 = tokio::spawn({
        let listener = listener2.clone();
        async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let req = read_http_request(&mut socket).await;
            socket.write_all(text("answer from ep2").as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            req
        }
    });
    let mut turn2 = rig.admit("live-switch-2");
    assert_eq!(ended(&mut turn2).await, Ok("answer from ep2".to_string()));
    let (req_line2, auth2, _) = server2.await.unwrap();
    assert!(req_line2.starts_with("POST /compatible-mode/v1/chat/completions "), "{req_line2}");
    assert_eq!(auth2, "Bearer fixture-db-key-ep2");
    rig.no_more_requests().await;
    assert_ne!(ep_d, ep2);
}

#[tokio::test(flavor = "current_thread")]
async fn ticket443_r5_for_specs_refuses_credential_in_route_model() {
    let rig = rig("r5-model-cred-guard", json!({"model": "fake-live"}), None).await;
    let disk_key = std::fs::read_to_string(rig.root.join("config/harness-api-key")).unwrap();
    let disk_err = ModelRoute::for_model(&rig.context, &format!("m-{disk_key}"))
        .err()
        .unwrap_or_default();
    assert_eq!(disk_err, "harness route model contains a credential");

    let db_key = "fixture-r5-db-model-guard";
    crate::settings::apply(&rig.context, "harness.apiKey", &json!(db_key), "administrator", "console")
        .unwrap();
    let db_err = ModelRoute::for_model(&rig.context, &format!("m-{db_key}"))
        .err()
        .unwrap_or_default();
    assert_eq!(db_err, "harness route model contains a credential");
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_one_shot_respects_shared_window_and_job_output_cap() {
    let rig = rig("capacity-job", json!({"model":"fake","contextTokens":{"fake":1_000}}), None).await;
    let call = |input: String| {
        let context = rig.context.clone();
        let cfg = rig.cfg.clone();
        tokio::task::spawn_blocking(move || {
            let model = one_shot::walk_for(
                &context, one_shot::Job::Digest, usage::DIGEST_KEY,
                one_shot::digest_walk_of(&cfg), Duration::from_secs(5), 128,
            ).unwrap();
            model.complete("instructions", &input)
        })
    };
    let provider = serve(rig.model.clone(), vec![non_streaming_json("ok")]);
    assert_eq!(call("s".repeat(2_000)).await.unwrap().unwrap(), "ok");
    let submitted = provider.await.unwrap().remove(0);
    assert_eq!(submitted["max_tokens"], 128);
    assert!(submitted["tools"] == json!([]));
    let error = tokio::select! {
        result = call("s".repeat(4_000)) => result.unwrap().unwrap_err(),
        _ = rig.model.accept() => panic!("submitted a one-shot body larger than its input allowance"),
    };
    assert_eq!(error.0, "capacity");
    assert_eq!(usage_rows(&rig).len(), 1);
    assert_eq!(health(&rig), (states(&["fake=ok"]), false));
}

#[tokio::test(flavor = "current_thread")]
async fn oneshot_step_preserves_structured_error_summary_and_rejects_stop_reason_length() {
    let rig = rig("oneshot-474", json!({"model": "model-a"}), None).await;
    let listener = rig.model.clone();
    let length_body = json!({
        "id": "fake-len",
        "object": "chat.completion",
        "model": "fake",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "truncated output"},
            "finish_reason": "length"
        }],
        "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}
    })
    .to_string();
    let length_reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{length_body}",
        length_body.len()
    );
    let server = tokio::spawn(async move {
        for reply in [status_with_code(429, "", None), length_reply] {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let _ = read_http_request(&mut socket).await;
            socket.write_all(reply.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
    });

    let route = ModelRoute::for_conversation(&rig.context, &rig.cfg, "group:42").unwrap();
    let mut step = OneShotStep {
        context: rig.context.clone(),
        system: String::new(),
        input: "hello".into(),
        shortened_by_bound: false,
        loopback_only: false,
        last_model: None,
        answered_route: None,
    };

    let ctx1 = StepContext {
        submission: &mut None,
        route_idx: 0,
        route: &route.routes[0],
        credentials: &route.credentials,
        attempt_index: 0,
        repeats: 0,
        remaining: Duration::from_secs(5),
        max_tokens: 128,
        rejected: None,
        extraction: None,
        usage_job: None,
        cancellation: super::routes::Cancellation::none(),
    };
    match step.step(ctx1).await {
        StepResult::Missed { failure, .. } => {
            assert_eq!(failure.class, "quota");
            assert_eq!(failure.code, "429", "structured 429 code must be preserved");
        }
        other => panic!("expected Missed on 429, got {}", match other {
            StepResult::Answered { .. } => "Answered",
            StepResult::Missed { .. } => "Missed",
            StepResult::Abort { .. } => "Abort",
        }),
    }

    let ctx2 = StepContext {
        submission: &mut None,
        route_idx: 0,
        route: &route.routes[0],
        credentials: &route.credentials,
        attempt_index: 1,
        repeats: 0,
        remaining: Duration::from_secs(5),
        max_tokens: 128,
        rejected: None,
        extraction: None,
        usage_job: None,
        cancellation: super::routes::Cancellation::none(),
    };
    match step.step(ctx2).await {
        StepResult::Missed { miss, failure, .. } => {
            assert!(matches!(miss, Miss::Failed { class: "output-truncated" }));
            assert_eq!(failure.code, "MAX_OUTPUT_TOKENS");
        }
        _ => panic!("StopReason::Length must be rejected as Missed"),
    }
    server.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn chain_executor_offloads_route_health_observe_on_current_thread_runtime() {
    let rig = rig("observe-offload", json!({"model": "model-a"}), None).await;
    let route = ModelRoute::for_conversation(&rig.context, &rig.cfg, "group:42").unwrap();
    let lock_gate = rig.context.open_locked_file(crate::runtime::RuntimeArea::Data, "locks/route-health.lock").unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(lock_gate);
    });

    struct ImmediateOk;
    impl RouteStep for ImmediateOk {
        type Output = String;
        fn step<'a>(&'a mut self, _ctx: StepContext<'a>) -> Pin<Box<dyn Future<Output = StepResult<String>> + Send + 'a>> {
            Box::pin(async move {
                StepResult::Answered {
                    value: "ok".into(),
                    response_usage: None,
                    quota_signal: None,
                }
            })
        }
    }

    let cfg = ChainConfig {
        context: rig.context.clone(),
        route,
        key: "group:42".into(),
        generation: String::new(),
        usage_job: crate::harness::usage::DIGEST,
        track_steps: false,
        observe_health: true,
        use_failover_memory: false,
        record_events: false,
        record_usage: false,
        allow_retries: false,
        retry_empty: false,
        allow_stream_retry: false,
        complete_on_answer: true,
        fail_action: "the request ends",
        deadline_error: "timeout",
        retry_unit: Duration::from_millis(10),
        job_max_tokens: Some(128),
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
    };
    let mut exec = ChainExecutor::new(cfg);
    let mut step = ImmediateOk;
    let mut cancel = Cancellation::none();

    let ticker_ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ticks_ref = ticker_ticks.clone();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let ticker = tokio::spawn(async move {
        while done_rx.try_recv().is_err() {
            ticks_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let res = exec.next_answer(&mut step, &mut cancel).await;
    let _ = done_tx.send(());
    ticker.await.unwrap();
    releaser.join().unwrap();
    assert!(res.is_ok());
    assert!(
        ticker_ticks.load(std::sync::atomic::Ordering::SeqCst) >= 3,
        "route_health::observe blocked current_thread tokio reactor instead of offloading to spawn_blocking (ticks={})",
        ticker_ticks.load(std::sync::atomic::Ordering::SeqCst)
    );
}

#[tokio::test]
async fn quota_backoff_triggers_on_429_burst_retry_after_and_resets_only_answering_pool() {
    let rig = rig(
        "qb-burst-failover",
        json!({
            "routes": [
                { "id": "r1", "model": "openai/gpt-4o", "retry429": true },
                { "id": "r2", "model": "anthropic/claude-3-5-sonnet", "retry429": true }
            ]
        }),
        None,
    )
    .await;
    let route = ModelRoute::for_conversation(&rig.context, &rig.cfg, "private:8808").unwrap();
    let pool_a = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
    let pool_b = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);
    assert_ne!(pool_a, pool_b);

    let server = serve(
        rig.model.clone(),
        vec![
            status(429, ""),
            status(429, "Retry-After: 90\r\n"),
            text("ok-from-b"),
            text("ok-from-a"),
        ],
    );

    let answer = rig.admit("qb-burst-1").wait().await.unwrap();
    assert_eq!(answer, "ok-from-b");
    let now_ms = crate::parity_clock::now_ms() as i64;
    let backed_a = crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms)
        .expect("429 burst on r1 must back off pool_a");
    assert_eq!(backed_a.hits, 1);
    assert!(
        backed_a.remaining_ms >= 500_000,
        "baseMs (600s) floors 90s Retry-After: {:?}",
        backed_a
    );
    assert!(
        crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_b, now_ms).is_none(),
        "r2 healthy answer must keep pool_b clear"
    );

    // Next turn where pool_a answers directly clears pool_a's backoff.
    let mut turn2_route = ModelRoute::for_specs(
        &rig.context,
        vec![route.routes[0].spec.clone()],
        route.configured.clone(),
    )
    .unwrap();
    let _ = &mut turn2_route;
    let answer2 = Harness::open(&rig.context)
        .unwrap()
        .admit(TurnRequest {
            id: "qb-burst-2".into(),
            conversation: "private:8808".into(),
            generation: rig.generation.clone(),
            prompt: "reply".into(),
            media: Vec::new(),
            profile: "closed-agent".into(),
            route: turn2_route,
            deadline: Duration::from_secs(10),
            tools: Tools::capture(
                &rig.context,
                &rig.cfg,
                crate::config::Mode::ClosedAgent,
                "private:8808",
                &rig.generation,
            )
            .unwrap(),
            limits: rig.limits(),
        })
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(answer2, "ok-from-a");
    assert!(
        crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms).is_none(),
        "healthy completion on pool_a must clear pool_a's backoff"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn quota_backoff_triggers_on_ratelimit_zero_and_quota_class_failures() {
    let rig = rig(
        "qb-headers-and-quota",
        json!({
            "routes": [
                { "id": "r1", "model": "openai/gpt-4o", "retry429": false },
                { "id": "r2", "model": "anthropic/claude-3-5-sonnet", "retry429": true }
            ]
        }),
        None,
    )
    .await;
    let route = ModelRoute::for_conversation(&rig.context, &rig.cfg, "private:8808").unwrap();
    let pool_a = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
    let pool_b = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);

    let server = serve(
        rig.model.clone(),
        vec![
            status(503, "x-ratelimit-remaining: 0\r\nRetry-After: 75\r\n"),
            status_with_code(402, "", Some("insufficient_quota")),
        ],
    );

    let res = rig.admit("qb-headers-1").wait().await;
    assert!(res.is_err());
    let now_ms = crate::parity_clock::now_ms() as i64;
    assert!(
        crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms).is_some(),
        "x-ratelimit-remaining: 0 must back off pool_a"
    );
    assert!(
        crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_b, now_ms).is_some(),
        "route_health quota class failure must back off pool_b"
    );
    server.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn quota_backoff_stream_success_headers_preserve_extend_and_reset_only_own_pool_without_leaking_headers() {
    let rig = rig(
        "qb-stream-success-headers",
        json!({
            "routes": [
                { "id": "r1", "model": "openai/gpt-4o", "retry429": true },
                { "id": "r2", "model": "anthropic/claude-3-5-sonnet", "retry429": true }
            ]
        }),
        None,
    )
    .await;
    let route = ModelRoute::for_conversation(&rig.context, &rig.cfg, "private:8808").unwrap();
    let pool_a = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
    let pool_b = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);
    assert_ne!(pool_a, pool_b);

    // Pre-seed backoff on separate pool_b so we verify pool_a operations never clear or disturb it.
    let seed_ms = crate::parity_clock::now_ms() as i64;
    crate::quota_backoff::record_quota_signal(
        &rig.context,
        &rig.cfg,
        &pool_b,
        crate::quota_backoff::QuotaSignal {
            reason: "429",
            retry_after_ms: None,
        },
        seed_ms,
    )
    .unwrap();

    let stream_exhausted = sse_with_headers(
        &[
            json!({"id":"resp-stream-15","object":CHUNK,"model":"openai/gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"stream-plan"},"finish_reason":null}]}),
            json!({"id":"resp-stream-15","object":CHUNK,"model":"openai/gpt-4o","choices":[{"index":0,"delta":{"content":"exhausted-stream-ok"},"finish_reason":null}]}),
            stop("stop"),
        ],
        "x-ratelimit-remaining: 0\r\nRetry-After: 900\r\nX-Raw-Header-Check: secret-stream-header-15\r\n",
    );
    let stream_retry_after = sse_with_headers(
        &[
            json!({"id":"resp-stream-16","object":CHUNK,"model":"openai/gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"extend-stream-ok"},"finish_reason":null}]}),
            stop("stop"),
        ],
        "Retry-After: 1800\r\n",
    );
    let stream_healthy = sse_with_headers(
        &[
            json!({"id":"resp-stream-17","object":CHUNK,"model":"openai/gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"healthy-stream-ok"},"finish_reason":null}]}),
            stop("stop"),
        ],
        "x-ratelimit-remaining: 5\r\n",
    );
    let server = serve(
        rig.model.clone(),
        vec![stream_exhausted, stream_retry_after, stream_healthy],
    );

    // 1. Exhausted success returns its answer and records quota backoff on pool_a only.
    let ans1 = rig.admit("qb-stream-ok-1").wait().await.unwrap();
    assert_eq!(ans1, "exhausted-stream-ok");
    let now_ms = crate::parity_clock::now_ms() as i64;
    let backed_a1 = crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms)
        .expect("x-ratelimit-remaining: 0 on HTTP 200 stream must back off pool_a");
    assert_eq!(backed_a1.hits, 1);
    assert_eq!(backed_a1.reason, "x-ratelimit-remaining:0");
    assert!(
        backed_a1.remaining_ms >= 800_000,
        "Retry-After 900s must be honored on pool_a: {backed_a1:?}"
    );
    let backed_b1 = crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_b, now_ms)
        .expect("separate pool_b must remain backed off");
    assert_eq!(backed_b1.hits, 1);

    // 2. Subsequent successful stream with Retry-After preserves and extends pool_a backoff.
    let ans2 = rig.admit("qb-stream-ok-2").wait().await.unwrap();
    assert_eq!(ans2, "extend-stream-ok");
    let now_ms2 = crate::parity_clock::now_ms() as i64;
    let backed_a2 = crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms2)
        .expect("Retry-After on HTTP 200 stream must extend pool_a backoff");
    assert_eq!(backed_a2.hits, 2);
    assert_eq!(backed_a2.reason, "retry-after");
    assert!(
        backed_a2.until_ms > backed_a1.until_ms && backed_a2.remaining_ms >= 1_700_000,
        "until_ms must extend from {} to >=1700s: {backed_a2:?}",
        backed_a1.until_ms
    );

    // 3. Healthy stream completion clears only pool_a, leaving pool_b intact.
    let ans3 = rig.admit("qb-stream-ok-3").wait().await.unwrap();
    assert_eq!(ans3, "healthy-stream-ok");
    let now_ms3 = crate::parity_clock::now_ms() as i64;
    assert!(
        crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_a, now_ms3).is_none(),
        "healthy completion on pool_a must clear pool_a backoff"
    );
    let backed_b3 = crate::quota_backoff::is_backed_off(&rig.context, &rig.cfg, &pool_b, now_ms3)
        .expect("healthy completion on pool_a must leave separate pool_b backed off");
    assert_eq!(backed_b3.hits, 1);

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["stream"], true);
    assert_eq!(requests[0]["stream_options"], json!({"include_usage": true}));

    // Raw headers must never be persisted to conversations.db, quota-backoff.json, or run-record.jsonl.
    let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    let mut stmt = db
        .prepare("SELECT response FROM model_attempts WHERE response IS NOT NULL")
        .unwrap();
    let responses: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(responses.len(), 3);
    assert!(responses[0].contains("stream-plan"), "reasoning content preserved");
    for raw in &responses {
        assert!(!raw.contains("captured_response_headers"), "raw headers must not serialize: {raw}");
        assert!(!raw.contains("X-Raw-Header-Check"), "raw header name leaked: {raw}");
        assert!(!raw.contains("secret-stream-header-15"), "raw header value leaked: {raw}");
    }
    let qb_json = std::fs::read_to_string(rig.root.join("data/quota-backoff.json")).unwrap_or_default();
    assert!(!qb_json.contains("secret-stream-header-15"));
    let run_records = std::fs::read_to_string(rig.root.join("data/run-record.jsonl")).unwrap_or_default();
    assert!(!run_records.contains("secret-stream-header-15"));
    rig.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_non_sse_200_json_errors_classify_quota_and_refusal_and_fail_over() {
    let rig_quota = rig(
        "stream-non-sse-200-quota",
        json!({
            "routes": [
                { "id": "r1", "model": "openai/gpt-4o", "retry429": false },
                { "id": "r2", "model": "anthropic/claude-3-5-sonnet", "retry429": false }
            ]
        }),
        None,
    )
    .await;
    let route = ModelRoute::for_conversation(&rig_quota.context, &rig_quota.cfg, "private:8808").unwrap();
    let pool_a = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
    let pool_b = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);

    let non_sse_429_body = json!({"error":{"code":"429","message":"rate limited"}}).to_string();
    let non_sse_429 = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{non_sse_429_body}",
        non_sse_429_body.len()
    );
    let ok_r2 = text("recovered-from-r2");
    let server_quota = serve(rig_quota.model.clone(), vec![non_sse_429, ok_r2.clone()]);

    let ans1 = rig_quota.admit("non-sse-429").wait().await.unwrap();
    assert_eq!(ans1, "recovered-from-r2");
    let now_ms = crate::parity_clock::now_ms() as i64;
    let backed_a = crate::quota_backoff::is_backed_off(&rig_quota.context, &rig_quota.cfg, &pool_a, now_ms)
        .expect("HTTP 200 non-SSE JSON 429 must back off pool_a");
    assert_eq!(backed_a.reason, "429");
    assert!(crate::quota_backoff::is_backed_off(&rig_quota.context, &rig_quota.cfg, &pool_b, now_ms).is_none());
    assert_eq!(server_quota.await.unwrap().len(), 2);
    let quota_records =
        std::fs::read_to_string(rig_quota.root.join("data/run-record.jsonl")).unwrap_or_default();
    assert!(
        quota_records.contains("model/backend quota (429)"),
        "expected quota 429 summary in run-record.jsonl: {quota_records}"
    );
    rig_quota.no_more_requests().await;

    let rig_refusal = rig(
        "stream-non-sse-200-refusal",
        json!({
            "routes": [
                { "id": "r1", "model": "openai/gpt-4o", "retry429": false },
                { "id": "r2", "model": "anthropic/claude-3-5-sonnet", "retry429": false }
            ]
        }),
        None,
    )
    .await;
    let non_sse_refusal_body =
        json!({"choices":[{"finish_reason":"content_filter"}]}).to_string();
    let non_sse_refusal = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{non_sse_refusal_body}",
        non_sse_refusal_body.len()
    );
    let server_refusal = serve(rig_refusal.model.clone(), vec![non_sse_refusal, ok_r2]);
    let ans2 = rig_refusal.admit("non-sse-refusal").wait().await.unwrap();
    assert_eq!(ans2, "recovered-from-r2");
    assert_eq!(server_refusal.await.unwrap().len(), 2);
    let refusal_records =
        std::fs::read_to_string(rig_refusal.root.join("data/run-record.jsonl")).unwrap_or_default();
    assert!(
        refusal_records.contains("model/backend refusal (MODEL_REFUSAL)"),
        "expected refusal summary in run-record.jsonl: {refusal_records}"
    );
    rig_refusal.no_more_requests().await;
}
