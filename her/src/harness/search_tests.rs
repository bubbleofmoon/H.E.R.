//! Search authority, disclosure and receipts through disposable loopback providers.
use super::*;
use crate::config::Mode;

fn target(choice: Option<&str>) -> Value {
    let mut route = json!({"id":"1214","model":"deepseek-v4.1-flash-1214","protocol":"responses"});
    if let Some(choice) = choice {
        route["search"] = json!(choice);
    }
    json!({"routes":[route]})
}

fn assert_menu(request: &Value, expected: &str) {
    let tools = request["tools"].as_array().unwrap();
    let hosted = tools.iter().filter(|t| t["type"] == "web_search").count();
    let local = tools
        .iter()
        .filter(|t| {
            t["type"] == "function"
                && (t["name"] == "web_search" || t["function"]["name"] == "web_search")
        })
        .count();
    let counts = match expected {
        "native" => (1, 0),
        "managed" => (0, 1),
        "off" => (0, 0),
        _ => panic!("bad test mode"),
    };
    assert_eq!((hosted, local), counts, "expected {expected}");
}

fn request(rig: &Rig, id: &str, key: &str, mode: Mode) -> TurnRequest {
    let token = crate::social_state::ensure_or_rotate(&rig.context, key, false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    let cfg = rig.context.load_config().unwrap();
    TurnRequest {
        id: id.into(),
        conversation: key.into(),
        tools: Tools::capture(&rig.context, &cfg, mode, key, &generation).unwrap(),
        generation,
        prompt: "reply".into(),
        media: vec![],
        profile: mode.to_string(),
        route: ModelRoute::for_conversation(&rig.context, &cfg, key).unwrap(),
        deadline: Duration::from_secs(8),
        limits: rig.limits(),
    }
}

async fn menu(
    mode: Mode,
    key: &str,
    reason: Option<&str>,
    choice: Option<&str>,
    policy: Value,
) -> Value {
    let mut fixture = rig("search-menu", target(choice), None).await;
    fixture.cfg["allow"] = json!({"groups":[111],"private":[222,8808]});
    fixture.cfg["webSearch"] = policy;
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
        .write_atomic(
            RuntimeArea::Data,
            "mode.json",
            json!({"mode": mode}).to_string().as_bytes(),
        )
        .unwrap();
    let server = serve(fixture.model.clone(), vec![answer("accepted")]);
    let mut turn = Harness::open(&fixture.context)
        .unwrap()
        .admit_with_delivery(
            request(&fixture, "menu", key, mode),
            TurnDelivery {
                wake_reason: reason.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ended(&mut turn).await, Ok("accepted".into()));
    assert_eq!(fixture.attempts().len(), 1);
    fixture.no_more_requests().await;
    server.await.unwrap().remove(0)
}

#[tokio::test]
async fn search_menu_is_specific_to_protocol_conversation_origin_and_policy() {
    for (mode, key, reason) in [
        (Mode::ClosedAgent, "private:8808", None),
        (Mode::ChatOnly, "private:8808", None),
        (Mode::ChatOnly, "private:222", None),
        (Mode::ChatOnly, "group:111", None),
        (Mode::Mimic, "private:222", Some("private")),
        (Mode::Mimic, "group:111", Some("atMention")),
    ] {
        assert_menu(&menu(mode, key, reason, None, json!({})).await, "native");
    }
    for wake in [
        None,
        Some("timeout"),
        Some("reminder:test"),
        Some("wakeReminder"),
        Some("proactiveCheck"),
        Some("replyCheck"),
        Some("unknown"),
        Some("decision"),
    ] {
        assert_menu(
            &menu(Mode::Mimic, "group:111", wake, Some("native"), json!({})).await,
            "off",
        );
    }
    for (choice, policy, expected) in [
        (Some("off"), json!({}), "off"),
        (Some("managed"), json!({}), "managed"),
        (None, json!({"mode":"managed"}), "managed"),
        (Some("native"), json!({"mode":"off"}), "off"),
        (None, json!({"maxUses":1}), "managed"),
        (None, json!({"provider":"bing"}), "managed"),
    ] {
        assert_menu(
            &menu(Mode::ChatOnly, "group:111", None, choice, policy).await,
            expected,
        );
    }
    assert_menu(
        &menu(
            Mode::Mimic,
            "group:111",
            Some("timeout"),
            None,
            json!({"automation":"managed"}),
        )
        .await,
        "managed",
    );
}

fn inspector(fixture: &Rig, id: &str) -> Vec<Value> {
    let reopened = RuntimeContext::from_root(&fixture.root).unwrap();
    let (events, more) =
        store::inspect_events(&reopened, id, "private:8808", 0, &Default::default()).unwrap();
    assert!(!more);
    events
}

fn observed<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e["kind"] == kind)
        .map(|e| &e["payload"])
        .collect()
}

fn search_item(id: &str, sources: Value) -> Value {
    json!({"type":"web_search_call","id":id,"status":"completed",
        "action":{"type":"search","query":"private-query","sources":sources}})
}

fn annotated() -> Value {
    let mut item = output_text("Answer with prose https://invented.example/link");
    item["content"][0]["annotations"] = json!([
        {"type":"url_citation","url":"https://verified.example/article","start_index":0,"end_index":6},
        {"type":"url_citation","url":"file:///invalid"},
        {"type":"invented","url":"https://invented.example/other"}
    ]);
    item
}

#[tokio::test]
async fn search_observes_provider_items_once_and_only_uses_structured_sources() {
    let fixture = rig("hosted-receipts", target(None), None).await;
    let first = search_item(
        "first",
        json!([
            {"type":"url","url":"https://verified.example/article"},
            {"type":"url","url":"https://verified.example/article"},
            {"type":"url","url":"https://user:pass@private.example/data"},
            {"type":"url","url":"https://127.0.0.1/blocked"},
            {"type":"url","url":"https://private.example/search?q=private-query"}
        ]),
    );
    let second = search_item("second", json!([]));
    let terminal = completed(json!([first, second, annotated()]));
    let server = serve(
        fixture.model.clone(),
        vec![sse(&[
            json!({"type":"response.web_search_call.searching","item_id":"first","output_index":0}),
            json!({"type":"response.web_search_call.completed","item_id":"first","output_index":0}),
            json!({"type":"response.output_item.done","output_index":0,"item":first}),
            terminal.clone(),
            terminal,
        ])],
    );
    assert_eq!(
        ended(&mut fixture.admit("observed")).await,
        Ok("Answer with prose https://invented.example/link".into())
    );
    let body = server.await.unwrap().remove(0);
    assert_menu(&body, "native");
    let events = inspector(&fixture, "observed");
    assert_eq!(observed(&events, "tool_started").len(), 0);
    assert_eq!(observed(&events, "model_attempt_started").len(), 1);
    let receipts = observed(&events, "search");
    assert_eq!(receipts.len(), 1);
    let receipt = receipts[0];
    assert_eq!(receipt["mode"], "native");
    assert_eq!(receipt["status"], "completed");
    assert_eq!(receipt["possibleCharge"], true);
    assert_eq!(receipt["actions"].as_array().unwrap().len(), 2);
    assert_ne!(receipt["actions"][0]["id"], receipt["actions"][1]["id"]);
    assert_eq!(
        receipt["actions"][0]["sources"],
        json!(["https://verified.example/article"])
    );
    assert_eq!(receipt["actions"][1]["status"], "no_sources");
    assert_eq!(
        receipt["citations"],
        json!(["https://verified.example/article"])
    );
    for denied in ["private-query", "invented.example", "pass@", "127.0.0.1"] {
        assert!(!receipt.to_string().contains(denied));
    }
    assert!(!json!(events).to_string().contains("private-query"));
    let ledger = crate::ledger::Ledger::load_all_for_runtime(&fixture.context).unwrap();
    let report = ledger
        .request_summary(&fixture.context, &Default::default())
        .unwrap();
    assert_eq!(report["count"], 1);
    assert_eq!(
        report["hostedSearch"],
        json!({"observed":2,"possibleCharge":1})
    );
    assert_eq!(report["estimatedCost"], Value::Null);
    assert!(!report.to_string().contains("verified.example"));
    crate::ledger::LedgerStorage::reset(&fixture.context).unwrap();
    let reset = crate::ledger::Ledger::load_all_for_runtime(&fixture.context).unwrap();
    assert!(reset
        .request_summary(&fixture.context, &Default::default())
        .is_none());
    fixture.no_more_requests().await;
}

/// A second listener acceptance is direct evidence of a prohibited retry or fallback.
async fn interrupted(choice: &str, response: String, expected: &str) -> Value {
    let mut config = target(Some(choice));
    config["routes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"backup","model":"old"}));
    let fixture = rig("interrupted-search", config, None).await;
    let mut turn = fixture.admit("interrupted");
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
        .await
        .unwrap()
        .unwrap();
    assert_menu(&read_body(&mut socket).await, choice);
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
    let result = tokio::select! {
        result = ended(&mut turn) => result,
        next = fixture.model.accept() => {
            let (mut retry, _) = next.unwrap();
            let body = read_body(&mut retry).await;
            turn.cancel();
            let _ = ended(&mut turn).await;
            panic!("repeated a possible search on {}", body["model"]);
        }
    };
    assert!(
        result.is_err(),
        "a missing or invalid answer cannot complete"
    );
    assert!(!turn.sent_tool_reply());
    assert!(
        !turn.route_chain_exhausted(),
        "no extra persona send after an uncertain effect"
    );
    drop(turn);
    let events = inspector(&fixture, "interrupted");
    assert_eq!(observed(&events, "tool_started").len(), 0);
    assert_eq!(observed(&events, "model_attempt_started").len(), 1);
    let receipt = observed(&events, "search");
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0]["status"], expected);
    assert_eq!(
        receipt[0]["possibleCharge"],
        expected != "unused" && expected != "disabled"
    );
    assert!(!json!(events).to_string().contains("private-query"));
    if choice == "native" {
        let reopened = store::Store::open(&fixture.context).unwrap();
        if expected == "unknown" {
            assert!(reopened.has_unsettled_tools("interrupted").unwrap());
        } else if expected == "no_sources" {
            assert_eq!(receipt[0]["actions"].as_array().unwrap().len(), 1);
            assert!(reopened.has_tool_runs("interrupted").unwrap());
            assert!(!reopened.has_unsettled_tools("interrupted").unwrap());
        }
    }
    assert_eq!(usage_rows(&fixture).len(), 1);
    fixture.no_more_requests().await;
    receipt[0].clone()
}

#[tokio::test]
async fn search_terminal_facts_survive_disconnect_without_retry_or_mode_switch() {
    let item = search_item("first", json!([]));
    let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
    let progress =
        json!({"type":"response.web_search_call.searching","item_id":"first","output_index":0});
    for (response, expected) in [
        (sse(&[done.clone(), done]), "no_sources"),
        (sse(&[progress]), "unknown"),
        (
            sse(&[json!({"type":"response.output_text.delta","delta":"partial"})]),
            "unknown",
        ),
        (sse(&[completed(json!([]))]), "unused"),
        (
            sse(&[completed(
                json!([{"type":"refusal","refusal":"private-query"}]),
            )]),
            "refused",
        ),
        (
            sse(&[completed(
                json!([{"type":"web_search_call","id":"bad","status":"failed"}]),
            )]),
            "failed",
        ),
        (status(503, ""), "unknown"),
        (status(503, "X-RateLimit-Remaining: 0\r\n"), "unknown"),
        (
            sse(&[json!({"type":"response.failed","response":{
                "status":"failed", "error":{"code":"context_length_exceeded"}, "output":[]
            }})]),
            "failed",
        ),
    ] {
        interrupted("native", response, expected).await;
    }
}

#[tokio::test]
async fn search_unconfirmed_hosted_sources_stay_out_of_diagnostics() {
    for (provider_status, recorded_status) in [("in_progress", "unknown"), ("failed", "failed")] {
        let mut item = search_item(
            "unconfirmed",
            json!([{"type":"url","url":"https://unverified.example/query-in-path"}]),
        );
        item["status"] = json!(provider_status);
        let frame = if provider_status == "in_progress" {
            "response.output_item.added"
        } else {
            "response.output_item.done"
        };
        let receipt = interrupted(
            "native",
            sse(&[json!({"type":frame,"output_index":0,"item":item})]),
            recorded_status,
        )
        .await;
        let actions = receipt["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1, "the hosted attempt must remain visible");
        assert_eq!(actions[0]["status"], recorded_status);
        assert_eq!(
            actions[0]["sources"],
            json!([]),
            "unverified action leaked source URLs"
        );
    }
}

#[tokio::test]
async fn search_rejects_a_forged_call_or_crossed_hosted_identity_without_local_execution() {
    let fake = json!({"type":"function_call","id":"forged","call_id":"forged-call","name":"web_search",
        "status":"completed","arguments":json!({"query":"private-query"}).to_string()});
    for (mode, status) in [("native", "unused"), ("off", "disabled")] {
        interrupted(mode, sse(&[completed(json!([fake]))]), status).await;
    }
    let host = search_item("forged-host", json!([]));
    for mode in ["off", "managed"] {
        interrupted(
            mode,
            sse(&[completed(json!([host, output_text("discard")]))]),
            "unknown",
        )
        .await;
    }
    interrupted(
        "native",
        sse(&[
            json!({"type":"response.web_search_call.searching","item_id":"first","output_index":0}),
            completed(json!([host, output_text("discard")])),
        ]),
        "unknown",
    )
    .await;
}

#[tokio::test]
async fn search_cancellation_after_observation_keeps_the_receipt_and_no_answer() {
    let fixture = rig("cancel-search", target(None), None).await;
    let mut turn = fixture.admit("cancel");
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
        .await
        .unwrap()
        .unwrap();
    assert_menu(&read_body(&mut socket).await, "native");
    let event = json!({"type":"response.output_item.done","output_index":0,
        "item":search_item("confirmed", json!([{"type":"url","url":"https://verified.example/first"}]))});
    let held = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n");
    socket.write_all(held.as_bytes()).await.unwrap();
    let witnessed = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if observed(&inspector(&fixture, "cancel"), "search_observed").len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    turn.cancel();
    assert!(ended(&mut turn).await.is_err());
    assert!(
        witnessed.is_ok(),
        "search completion did not persist before cancellation"
    );
    drop(socket);
    drop(turn);
    assert!(matches!(
        Harness::open(&fixture.context)
            .unwrap()
            .status("cancel")
            .unwrap(),
        Some(Status::Cancelled)
    ));
    let events = inspector(&fixture, "cancel");
    let receipt = observed(&events, "search");
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0]["status"], "completed");
    assert_eq!(
        receipt[0]["actions"][0]["sources"],
        json!(["https://verified.example/first"])
    );
    assert_eq!(observed(&events, "assistant").len(), 0);
    assert_eq!(usage_rows(&fixture).len(), 1);
    let ledger = crate::ledger::Ledger::load_all_for_runtime(&fixture.context).unwrap();
    let report = ledger
        .request_summary(&fixture.context, &Default::default())
        .unwrap();
    assert_eq!(
        report["hostedSearch"],
        json!({"observed":1,"possibleCharge":1})
    );
    assert_eq!(report["output"], Value::Null);
    fixture.no_more_requests().await;
}

async fn managed_provider() -> Rig {
    let mut fixture = rig("managed-lookup", target(Some("managed")), None).await;
    let local = format!("https://{}", fixture.model.local_addr().unwrap());
    fixture.cfg["webSearch"] = json!({"provider":"responses","model":"lookup-model","maxTokens":512,
        "providerOrder":["deepseek"],"baseURL":local,"tavilyBaseURL":local,
        "apiKeyEnv":"HER_EMPTY_SEARCH_FIXTURE_KEY"});
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            fixture.cfg.to_string().as_bytes(),
        )
        .unwrap();
    fixture
}

async fn receive(fixture: &Rig) -> (tokio::net::TcpStream, Value) {
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
        .await
        .unwrap()
        .unwrap();
    let body = read_body(&mut socket).await;
    (socket, body)
}

fn proposal(id: &str, query: &str) -> String {
    let call = json!({"type":"function_call","id":"item-query","call_id":id,"name":"web_search",
        "arguments":json!({"query":query}).to_string(),"status":"completed"});
    sse(&[completed(json!([call]))])
}

async fn assert_query_refused(
    fixture: &Rig,
    turn: &mut Turn,
    mut first: tokio::net::TcpStream,
    id: &str,
    query: &str,
) {
    first
        .write_all(proposal("checked", query).as_bytes())
        .await
        .unwrap();
    tokio::select! {
        _ = ended(turn) => {},
        (mut next, body) = receive(fixture) => {
            assert_eq!(body["stream"], true, "forbidden query reached the isolated provider ({id})");
            let input = body["input"].as_array().unwrap();
            assert!(input.iter().any(|item| item["type"] == "function_call" && item["call_id"] == "checked"));
            assert!(input.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == "checked"));
            next.write_all(answer("safe").as_bytes()).await.unwrap();
            let _ = ended(turn).await;
        }
    }
    let events = inspector(fixture, id);
    let result = observed(&events, "tool_result");
    assert_eq!(result.len(), 1);
    let started = observed(&events, "tool_started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["id"], result[0]["id"]);
    assert_eq!(result[0]["state"], "refused");
    assert_eq!(
        result[0]["result"]["_meta"]["herSearch"]["possibleCharge"],
        false
    );
    assert!(usage_rows(fixture).iter().all(|row| row["job"] != "search"));
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_refuses_raw_blacklisted_query_before_normalizing_whitespace() {
    let fixture = managed_provider().await;
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "model-text-blacklist.json",
            br#"{"strip":["blocked  phrase"]}"#,
        )
        .unwrap();
    let mut turn = fixture.admit("raw-blacklist");
    let (first, _) = receive(&fixture).await;
    assert_query_refused(
        &fixture,
        &mut turn,
        first,
        "raw-blacklist",
        "find blocked  phrase",
    )
    .await;
}

#[tokio::test]
async fn search_refuses_full_normalized_query_before_truncating_a_blacklisted_phrase() {
    let fixture = managed_provider().await;
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "model-text-blacklist.json",
            br#"{"strip":["blocked phrase"]}"#,
        )
        .unwrap();
    let mut turn = fixture.admit("normalized-blacklist");
    let (first, _) = receive(&fixture).await;
    let query = format!("{} blocked  phrase", "x".repeat(114));
    assert_query_refused(&fixture, &mut turn, first, "normalized-blacklist", &query).await;
}

#[tokio::test]
async fn search_refuses_full_secrets_and_session_tokens_that_cross_the_query_limit() {
    for session in [false, true] {
        let fixture = managed_provider().await;
        let secret = if session {
            crate::social_state::token(&fixture.context, "private:8808")
                .unwrap()
                .unwrap()
        } else {
            "synthetic-model-key-7".into()
        };
        let id = if session {
            "limited-session-token"
        } else {
            "limited-credential"
        };
        let mut turn = fixture.admit(id);
        let (first, _) = receive(&fixture).await;
        let query = format!("{} {secret}", "x".repeat(114));
        assert_query_refused(&fixture, &mut turn, first, id, &query).await;
    }
}

#[tokio::test]
async fn search_managed_allows_literal_redaction_marker_without_a_credential() {
    let fixture = managed_provider().await;
    let mut turn = fixture.admit("literal-marker");
    let (mut first, _) = receive(&fixture).await;
    let query = "documentation for [REDACTED]";
    first
        .write_all(proposal("literal-call", query).as_bytes())
        .await
        .unwrap();
    let (mut provider, isolated) = receive(&fixture).await;
    assert_eq!(isolated["model"], "lookup-model");
    assert_eq!(isolated["input"], json!([{"role":"user","content":query}]));
    let item = search_item("literal-search", json!([]));
    provider
        .write_all(json_reply(completed(json!([item, annotated()]))["response"].clone()).as_bytes())
        .await
        .unwrap();
    let (mut next, body) = receive(&fixture).await;
    let input = body["input"].as_array().unwrap();
    assert!(input
        .iter()
        .any(|item| item["type"] == "function_call" && item["call_id"] == "literal-call"));
    assert!(input
        .iter()
        .any(|item| item["type"] == "function_call_output" && item["call_id"] == "literal-call"));
    next.write_all(answer("safe").as_bytes()).await.unwrap();
    assert_eq!(ended(&mut turn).await, Ok("safe".into()));
    let events = inspector(&fixture, "literal-marker");
    let started = observed(&events, "tool_started");
    let result = observed(&events, "tool_result");
    assert_eq!(started.len(), 1);
    assert_eq!(result.len(), 1);
    assert_eq!(started[0]["id"], result[0]["id"]);
    assert_eq!(result[0]["state"], "completed");
    assert_eq!(
        usage_rows(&fixture)
            .iter()
            .filter(|row| row["job"] == "search")
            .count(),
        1
    );
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_refuses_if_blacklist_becomes_unreadable_while_the_model_proposes_query() {
    let fixture = managed_provider().await;
    let mut turn = fixture.admit("unreadable-blacklist");
    let (first, _) = receive(&fixture).await;
    // A directory at the optional file path makes it unavailable on both hosts.
    std::fs::create_dir(fixture.root.join("config/model-text-blacklist.json")).unwrap();
    assert_query_refused(
        &fixture,
        &mut turn,
        first,
        "unreadable-blacklist",
        "query-marker",
    )
    .await;
}

#[tokio::test]
async fn harness_usage_h06_managed_lookup_is_recorded_before_the_provider_replies() {
    let fixture = managed_provider().await;
    let mut turn = fixture.admit("managed-metering");
    let (mut first, _) = receive(&fixture).await;
    let query = "documentation for metering";
    first.write_all(proposal("metering-call", query).as_bytes()).await.unwrap();
    let (mut provider, isolated) = receive(&fixture).await;
    assert_eq!(isolated["model"], "lookup-model");
    let raw = std::fs::read_to_string(fixture.root.join("data/token-usage-rust.jsonl")).unwrap();
    let marker = raw.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["k"] == "request" && row["job"] == "search")
        .expect("a held managed lookup has durable unknown usage");
    assert_eq!(marker["usage"]["state"], "unavailable");
    assert!(!marker.to_string().contains(query));

    let item = search_item("metered", json!([]));
    let response = completed(json!([item, annotated()]))["response"].clone();
    provider.write_all(json_reply(response).as_bytes()).await.unwrap();
    let (mut next, _) = receive(&fixture).await;
    next.write_all(answer("accepted").as_bytes()).await.unwrap();
    assert_eq!(ended(&mut turn).await, Ok("accepted".into()));
    let rows = usage_rows(&fixture);
    let settlement = rows.iter().find(|row| row["job"] == "search").unwrap();
    assert_eq!(settlement["attemptId"], marker["attemptId"]);
    assert!(settlement["b"].is_object());
    let ledger = crate::ledger::Ledger::load_all_for_runtime(&fixture.context).unwrap();
    let coverage = ledger.request_summary(&fixture.context, &Default::default()).unwrap();
    assert_eq!(coverage["count"], 3, "the lookup marker and settlement are one request");
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_managed_sends_only_the_checked_query_and_returns_a_paired_result() {
    let mut fixture = managed_provider().await;
    let mut pending = request(&fixture, "managed", "private:8808", Mode::ClosedAgent);
    pending.prompt = "reply, private-card-marker".into();
    let mut turn = Harness::open(&fixture.context)
        .unwrap()
        .admit(pending)
        .unwrap();
    let (mut first, body) = receive(&fixture).await;
    assert_menu(&body, "managed");
    let query = format!(
        "  [CQ:at,qq=111]query-marker\u{1} {}🙂extra",
        "x".repeat(105)
    );
    let approved = format!("query-marker {}🙂", "x".repeat(105));
    assert_eq!(approved.encode_utf16().count(), 120);
    first
        .write_all(proposal("original", &query).as_bytes())
        .await
        .unwrap();
    let (mut provider, isolated) = receive(&fixture).await;
    if isolated["stream"] == true {
        provider
            .write_all(answer("wrong destination").as_bytes())
            .await
            .unwrap();
        let _ = ended(&mut turn).await;
    }
    assert_eq!(
        isolated["model"], "lookup-model",
        "managed provider was bypassed"
    );
    assert_eq!(isolated["stream"], false);
    assert_eq!(isolated["store"], false);
    assert_eq!(isolated["max_output_tokens"], 512);
    assert_eq!(
        isolated["input"],
        json!([{"role":"user","content":approved}])
    );
    assert_eq!(isolated["tools"], json!([{"type":"web_search"}]));
    assert!(!isolated.to_string().contains("private-card-marker"));
    let item = search_item(
        "approved",
        json!([{"type":"url","url":"https://verified.example/article"}]),
    );
    let response = completed(json!([item, annotated()]))["response"].clone();
    provider
        .write_all(json_reply(response).as_bytes())
        .await
        .unwrap();
    let (mut second, next) = receive(&fixture).await;
    assert_menu(&next, "managed");
    let input = next["input"].as_array().unwrap();
    assert!(input.iter().any(|i| i["type"] == "function_call"
        && i["name"] == "web_search"
        && i["call_id"] == "original"));
    let outputs: Vec<_> = input
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0]["call_id"], "original");
    let result = outputs[0]["output"].as_str().unwrap();
    assert!(result.contains("https://verified.example/article"));
    assert!(!result.contains("invented.example"));
    assert!(!result.contains("private-query"));
    second
        .write_all(answer("accepted").as_bytes())
        .await
        .unwrap();
    assert_eq!(ended(&mut turn).await, Ok("accepted".into()));
    drop(turn);
    let events = inspector(&fixture, "managed");
    assert_eq!(observed(&events, "model_attempt_started").len(), 2);
    assert_eq!(observed(&events, "tool_started").len(), 1);
    let results = observed(&events, "tool_result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["state"], "completed");
    assert_eq!(
        results[0]["result"]["_meta"]["herSearch"]["status"],
        "completed"
    );
    assert!(
        !json!(events).to_string().contains("query-marker"),
        "a raw query reached diagnostics"
    );
    let usage = usage_rows(&fixture);
    assert_eq!(usage.len(), 3);
    assert_eq!(usage[1]["job"], "search");
    assert_eq!(usage[1]["model"], "lookup-model");
    fixture.cfg["webSearch"] = json!({});
    fixture.cfg["harness"] = target(None);
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            fixture.cfg.to_string().as_bytes(),
        )
        .unwrap();
    let server = serve(fixture.model.clone(), vec![answer("native")]);
    assert_eq!(
        ended(&mut fixture.admit("native-after-managed")).await,
        Ok("native".into())
    );
    let native = server.await.unwrap().remove(0);
    assert_menu(&native, "native");
    assert!(native["input"].to_string().contains("verified.example"));
    assert!(!native["input"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["type"] == "function_call"));

    fixture.cfg["harness"]["routes"][0]["protocol"] = json!("chat_completions");
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            fixture.cfg.to_string().as_bytes(),
        )
        .unwrap();
    let server = serve(fixture.model.clone(), vec![text("legacy")]);
    assert_eq!(
        ended(&mut fixture.admit("legacy-after-native")).await,
        Ok("legacy".into())
    );
    let chat = server.await.unwrap().remove(0);
    assert_menu(&chat, "managed");
    let history = chat["messages"].as_array().unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|m| m["tool_call_id"] == "original")
            .count(),
        1
    );
    assert!(history
        .iter()
        .any(|m| m["tool_calls"][0]["function"]["name"] == "web_search"
            && m["tool_calls"][0]["id"] == "original"));
    assert_eq!(usage_rows(&fixture).len(), 5);
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_managed_refuses_an_isolated_request_that_exceeds_its_destination_window() {
    let mut fixture = managed_provider().await;
    fixture.cfg["harness"]["contextTokens"] = json!({"lookup-model":1000});
    fixture.cfg["webSearch"]["maxTokens"] = json!(950);
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            fixture.cfg.to_string().as_bytes(),
        )
        .unwrap();
    let mut turn = fixture.admit("lookup-capacity");
    let (mut first, _) = receive(&fixture).await;
    // The query alone fits in the 50 remaining tokens. The exact body also
    // includes its JSON escaping, the hosted tool and the request envelope.
    let query = format!("quoted search {}", "\"x".repeat(50));
    first
        .write_all(proposal("oversized", &query).as_bytes())
        .await
        .unwrap();
    let (mut next, body) = receive(&fixture).await;
    assert_eq!(
        body["stream"], true,
        "oversized isolated search reached the provider"
    );
    let input = body["input"].as_array().unwrap();
    let result = input
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "oversized")
        .unwrap();
    assert!(result["output"]
        .as_str()
        .unwrap()
        .contains("INPUT_CAPACITY_EXCEEDED"));
    next.write_all(answer("finished").as_bytes()).await.unwrap();
    assert_eq!(ended(&mut turn).await, Ok("finished".into()));
    drop(turn);

    let events = inspector(&fixture, "lookup-capacity");
    let results = observed(&events, "tool_result");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["state"], "refused");
    let receipt = &results[0]["result"]["_meta"]["herSearch"];
    assert_eq!(receipt["status"], "refused");
    assert_eq!(receipt["possibleCharge"], false);
    let usage = usage_rows(&fixture);
    assert_eq!(usage.len(), 2);
    assert!(usage.iter().all(|row| row["job"] == "turn"));
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_managed_never_resubmits_the_same_call_or_a_lost_provider_reply() {
    for lost in [false, true] {
        let fixture = managed_provider().await;
        let mut turn = fixture.admit("effect");
        let query = proposal("same-call", "private-query");
        let (mut first, _) = receive(&fixture).await;
        first.write_all(query.as_bytes()).await.unwrap();
        let (mut provider, isolated) = receive(&fixture).await;
        assert_eq!(isolated["model"], "lookup-model");
        if lost {
            provider.shutdown().await.unwrap();
        } else {
            let item = search_item(
                "confirmed",
                json!([{"type":"url","url":"https://verified.example/one"}]),
            );
            provider
                .write_all(
                    json_reply(completed(json!([item, annotated()]))["response"].clone())
                        .as_bytes(),
                )
                .await
                .unwrap();
            let (mut next, _) = receive(&fixture).await;
            next.write_all(query.as_bytes()).await.unwrap();
        }
        let result = tokio::select! {
            result = ended(&mut turn) => result,
            next = fixture.model.accept() => {
                let (mut extra, _) = next.unwrap();
                let body = read_body(&mut extra).await;
                turn.cancel();
                let _ = ended(&mut turn).await;
                panic!("repeated a settled or uncertain effect on {}", body["model"]);
            }
        };
        assert!(result.is_err());
        drop(turn);
        let events = inspector(&fixture, "effect");
        let results = observed(&events, "tool_result");
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0]["state"],
            if lost { "uncertain" } else { "completed" }
        );
        assert_eq!(observed(&events, "tool_started").len(), 1);
        assert_eq!(
            usage_rows(&fixture)
                .iter()
                .filter(|row| row["job"] == "search")
                .count(),
            1
        );
        assert_eq!(
            store::Store::open(&fixture.context)
                .unwrap()
                .has_unsettled_tools("effect")
                .unwrap(),
            lost
        );
        assert!(!json!(events).to_string().contains("private-query"));
        fixture.no_more_requests().await;
    }
}

#[tokio::test]
async fn search_scoped_revocation_before_submission_does_not_move_to_a_new_provider() {
    let fixture = rig("scope-revoke", target(None), None).await;
    let set_scope = |permission: &str| {
        crate::settings::apply_conversation(
            &fixture.context,
            "private:8808",
            "conversation.search",
            &json!(permission),
            "administrator",
            "console",
        )
        .unwrap();
    };
    let pending = request(&fixture, "narrow", "private:8808", Mode::ClosedAgent);
    set_scope("off");
    let server = serve(
        fixture.model.clone(),
        vec![
            answer("narrowed"),
            answer("still disabled"),
            answer("fresh"),
        ],
    );
    let harness = Harness::open(&fixture.context).unwrap();
    assert_eq!(
        ended(&mut harness.admit(pending).unwrap()).await,
        Ok("narrowed".into())
    );
    let restricted = request(&fixture, "restricted", "private:8808", Mode::ClosedAgent);
    set_scope("managed");
    assert_eq!(
        ended(&mut harness.admit(restricted).unwrap()).await,
        Ok("still disabled".into())
    );
    assert_eq!(ended(&mut fixture.admit("fresh")).await, Ok("fresh".into()));
    let requests = server.await.unwrap();
    for (body, choice) in requests.iter().zip(["off", "off", "managed"]) {
        assert_menu(body, choice);
    }
    let mut turn = fixture.admit("revoke-in-flight");
    let (mut first, body) = receive(&fixture).await;
    assert_menu(&body, "managed");
    set_scope("off");
    first
        .write_all(proposal("revoked", "[CQ:at,qq=111]").as_bytes())
        .await
        .unwrap();
    let (mut next, body) = receive(&fixture).await;
    assert_menu(&body, "off");
    next.write_all(answer("no search").as_bytes())
        .await
        .unwrap();
    assert_eq!(ended(&mut turn).await, Ok("no search".into()));
    let events = inspector(&fixture, "revoke-in-flight");
    let permissions = observed(&events, "search");
    assert_eq!(permissions[0]["status"], "requested");
    assert_eq!(permissions[1]["status"], "disabled");
    assert_eq!(observed(&events, "tool_result")[0]["state"], "refused");
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_native_recovers_once_from_definitive_input_length_rejection() {
    let mut config = target(None);
    config["routes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"backup","model":"old"}));
    let fixture = rig("native-length", config, None).await;
    let seed = serve(
        fixture.model.clone(),
        vec![
            answer(&"older context ".repeat(500)),
            answer("latest correction"),
        ],
    );
    for id in ["old", "correction"] {
        assert!(ended(&mut fixture.admit(id)).await.is_ok());
    }
    seed.await.unwrap();

    let mut turn = fixture.admit("length-recovery");
    let (mut first, rejected) = receive(&fixture).await;
    assert_menu(&rejected, "native");
    assert!(rejected["input"].to_string().contains("older context"));
    let length_error = status_with_code(400, "", Some("context_length_exceeded"));
    first.write_all(length_error.as_bytes()).await.unwrap();
    let (mut retry, smaller) = tokio::select! {
        result = ended(&mut turn) => panic!("no smaller Native attempt after definitive length rejection: {result:?}"),
        next = receive(&fixture) => next,
    };
    assert_menu(&smaller, "native");
    assert_eq!(smaller["model"], rejected["model"]);
    assert_eq!(smaller["max_output_tokens"], rejected["max_output_tokens"]);
    assert!(smaller.to_string().len() < rejected.to_string().len());
    assert!(!smaller["input"].to_string().contains("older context"));
    assert!(smaller["input"].to_string().contains("latest correction"));
    retry.write_all(length_error.as_bytes()).await.unwrap();
    let result = tokio::select! {
        result = ended(&mut turn) => result,
        _ = fixture.model.accept() => panic!("a second length rejection authorized another request"),
    };
    assert_eq!(class(&result.unwrap_err()), "input-length");
    drop(turn);

    let events = inspector(&fixture, "length-recovery");
    assert_eq!(observed(&events, "model_attempt_started").len(), 2);
    assert!(observed(&events, "tool_started").is_empty());
    let receipts = observed(&events, "search");
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        assert_eq!(receipt["mode"], "native");
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["possibleCharge"], false);
    }
    let store = store::Store::open(&fixture.context).unwrap();
    assert!(!store.has_unsettled_tools("length-recovery").unwrap());
    assert_eq!(usage_rows(&fixture).len(), 4);
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_real_429_can_retry_but_an_early_cancellation_remains_unknown() {
    let fixture = rig("native-before-headers", target(None), None).await;
    let server = serve(
        fixture.model.clone(),
        vec![status(429, "Retry-After-Ms: 1\r\n"), answer("safe")],
    );
    assert_eq!(ended(&mut fixture.admit("rate")).await, Ok("safe".into()));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_menu(request, "native");
    }
    let rate = inspector(&fixture, "rate");
    let receipts = observed(&rate, "search");
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["status"], "failed");
    assert_eq!(receipts[0]["possibleCharge"], false);
    assert_eq!(receipts[1]["status"], "unused");
    assert_eq!(receipts[1]["possibleCharge"], false);

    let mut turn = fixture.admit("no-headers");
    let (socket, request) = receive(&fixture).await;
    assert_menu(&request, "native");
    let store = store::Store::open(&fixture.context).unwrap();
    assert!(
        store.has_unsettled_tools("no-headers").unwrap(),
        "a restart before the first frame must not resubmit"
    );
    turn.cancel();
    assert!(ended(&mut turn).await.is_err());
    drop(socket);
    drop(turn);
    let events = inspector(&fixture, "no-headers");
    let cancelled = observed(&events, "search");
    assert_eq!(
        cancelled.len(),
        1,
        "missing search outcome before first response header"
    );
    assert_eq!(cancelled[0]["status"], "unknown");
    assert_eq!(cancelled[0]["possibleCharge"], true);
    assert!(store.has_unsettled_tools("no-headers").unwrap());
    assert_eq!(usage_rows(&fixture).len(), 3);
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_permitted_routes_never_add_tools_to_one_shot_jobs_or_empty_menus() {
    for mode in ["native", "managed", "off"] {
        let fixture = rig("empty-search", target(Some(mode)), None).await;
        let response = json_reply(completed(json!([output_text("job")]))["response"].clone());
        let server = serve(fixture.model.clone(), vec![response, answer("safe")]);
        let context = fixture.context.clone();
        let cfg = fixture.cfg.clone();
        let job = tokio::task::spawn_blocking(move || {
            one_shot::digest_model(&context, &cfg)
                .unwrap()
                .complete("strict", "input")
        })
        .await
        .unwrap();
        assert_eq!(job, Ok("job".into()));
        let mut pending = request(&fixture, "none", "private:8808", Mode::ClosedAgent);
        pending.tools = Tools::empty();
        let mut turn = Harness::open(&fixture.context)
            .unwrap()
            .admit(pending)
            .unwrap();
        assert_eq!(ended(&mut turn).await, Ok("safe".into()));
        let bodies = server.await.unwrap();
        assert!(bodies[0].get("tools").is_none_or(|t| t == &json!([])));
        assert_eq!(bodies[1]["tools"], json!([]));
        let events = inspector(&fixture, "none");
        let receipts = observed(&events, "search");
        assert_eq!(receipts.len(), 1, "missing disabled-menu receipt");
        assert_eq!(receipts[0]["status"], "disabled");
        fixture.no_more_requests().await;
    }
}

#[tokio::test]
async fn search_managed_provider_failures_preserve_silence_and_separate_charges() {
    for (reply, expected) in [
        (Some(status(429, "")), "failed"),
        (Some(status(503, "")), "unknown"),
        (None, "unknown"),
        (
            Some(json_reply(completed(json!([]))["response"].clone())),
            "failed",
        ),
        (
            Some(json_reply(
                completed(
                    json!([{"type":"message","status":"completed","role":"assistant",
            "content":[{"type":"refusal","refusal":"hidden refusal"}]}]),
                )["response"]
                    .clone(),
            )),
            "refused",
        ),
    ] {
        let mut fixture = managed_provider().await;
        fixture.cfg["webSearch"]["timeoutMs"] = json!(5000);
        fixture
            .context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                fixture.cfg.to_string().as_bytes(),
            )
            .unwrap();
        let mut turn = fixture.admit("failure");
        let (mut first, _) = receive(&fixture).await;
        first
            .write_all(proposal("checked", "private-query").as_bytes())
            .await
            .unwrap();
        let (mut provider, isolated) = receive(&fixture).await;
        assert_eq!(isolated["model"], "lookup-model");
        if let Some(reply) = reply {
            provider.write_all(reply.as_bytes()).await.unwrap();
        }
        if expected == "unknown" {
            assert!(ended(&mut turn).await.is_err());
        } else {
            let (mut next, body) = receive(&fixture).await;
            assert_eq!(body["stream"], true);
            assert!(!body.to_string().contains("hidden refusal"));
            next.write_all(answer("safe").as_bytes()).await.unwrap();
            assert_eq!(ended(&mut turn).await, Ok("safe".into()));
        }
        assert!(!turn.sent_tool_reply());
        let events = inspector(&fixture, "failure");
        let results = observed(&events, "tool_result");
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0]["result"]["_meta"]["herSearch"]["status"],
            expected
        );
        assert_eq!(
            results[0]["state"],
            if expected == "unknown" {
                "uncertain"
            } else {
                "refused"
            }
        );
        assert_eq!(
            usage_rows(&fixture)
                .iter()
                .filter(|row| row["job"] == "search")
                .count(),
            1
        );
        fixture.no_more_requests().await;
    }
}

#[tokio::test]
async fn search_unsupported_explicit_provider_and_limits_fail_locally() {
    for (policy, reason) in [
        (json!({"provider":"responses"}), "webSearch.model"),
        (
            json!({"provider":"responses","model":"lookup-model","maxUses":1}),
            "webSearch.maxUses",
        ),
        (json!({"provider":"unsupported"}), "unsupported"),
        (json!({"mode":"unexpected"}), "permission"),
    ] {
        let mut fixture = rig("invalid-search", target(None), None).await;
        fixture.cfg["webSearch"] = policy;
        let refusal = Tools::capture(
            &fixture.context,
            &fixture.cfg,
            Mode::ClosedAgent,
            "private:8808",
            &fixture.generation,
        )
        .err()
        .expect("an incompatible search provider or limit was accepted");
        assert!(refusal.contains(reason), "{refusal}");
        fixture.no_more_requests().await;
    }
}

#[tokio::test]
async fn search_malformed_hosted_identity_cannot_authorize_an_answer_or_retry() {
    let reused = search_item("result", json!([]));
    interrupted(
        "native",
        sse(&[completed(json!([reused, output_text("discard")]))]),
        "unknown",
    )
    .await;
    interrupted(
        "off",
        sse(&[json!({"type":"response.output_item.done",
        "item":{"type":"web_search_call","status":"completed"}})]),
        "unknown",
    )
    .await;
}

#[tokio::test]
async fn search_ambiguous_poke_and_unknown_restrictions_are_not_grants() {
    assert_menu(
        &menu(
            Mode::Mimic,
            "group:111",
            Some("poke:other-target"),
            None,
            json!({}),
        )
        .await,
        "off",
    );
    let mut fixture = rig("bad-order", target(None), None).await;
    fixture.cfg["webSearch"] = json!({"providerOrder":["unsupported"]});
    let error = Tools::capture(
        &fixture.context,
        &fixture.cfg,
        Mode::ClosedAgent,
        "private:8808",
        &fixture.generation,
    )
    .err()
    .expect("invalid provider order would silently select a different destination");
    assert!(error.contains("providerOrder"));
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_a_local_send_can_follow_a_hosted_action_without_reopening_search() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let fixture = rig(
        "hosted-then-send",
        target(None),
        Some(console.local_addr().unwrap().port()),
    )
    .await;
    let confirmed = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let sent = serve(console.clone(), vec![confirmed.into()]);
    let send = json!({"type":"function_call","id":"item-send","call_id":"sent","name":"qq_send_private_message",
        "arguments":json!({"userId":8808,"message":"one"}).to_string(),"status":"completed"});
    let first = completed(json!([search_item("hosted", json!([])), send]));
    let server = serve(
        fixture.model.clone(),
        vec![sse(&[first]), answer("settled")],
    );
    let mut turn = fixture.admit("combined");
    assert_eq!(ended(&mut turn).await, Ok("settled".into()));
    assert!(turn.sent_tool_reply());
    assert_eq!(sent.await.unwrap().len(), 1);
    let wire = server.await.unwrap();
    assert_menu(&wire[0], "native");
    assert_menu(&wire[1], "off");
    assert_eq!(
        wire[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output" && item["call_id"] == "sent")
            .count(),
        1
    );
    let events = inspector(&fixture, "combined");
    assert_eq!(observed(&events, "search_observed").len(), 1);
    assert_eq!(observed(&events, "tool_result").len(), 1);
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_request_capture_omits_query_even_when_the_wire_replays_the_real_call() {
    let mut fixture = managed_provider().await;
    let mut turn = fixture.admit("capture");
    let (mut first, _) = receive(&fixture).await;
    first
        .write_all(proposal("lookup", "capture-canary").as_bytes())
        .await
        .unwrap();
    let (mut provider, _) = receive(&fixture).await;
    crate::upstream_capture::test_support::arm(&fixture.context, "harness");
    let response = completed(json!([
        search_item("provider", json!([])),
        output_text("ignored")
    ]))["response"]
        .clone();
    provider
        .write_all(json_reply(response).as_bytes())
        .await
        .unwrap();
    let (mut next, body) = receive(&fixture).await;
    assert!(body["input"].to_string().contains("capture-canary"));
    next.write_all(answer("accepted").as_bytes()).await.unwrap();
    assert_eq!(ended(&mut turn).await, Ok("accepted".into()));
    let capture = crate::upstream_capture::test_support::settled(&fixture.context)
        .unwrap()
        .to_string();
    assert!(capture.contains("lookup"));
    assert!(
        !capture.contains("capture-canary"),
        "a query escaped to the diagnostic capture"
    );
    fixture.cfg["harness"] = target(Some("off"));
    fixture
        .context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            fixture.cfg.to_string().as_bytes(),
        )
        .unwrap();
    let server = serve(fixture.model.clone(), vec![answer("safe")]);
    assert_eq!(ended(&mut fixture.admit("off")).await, Ok("safe".into()));
    assert!(!server.await.unwrap()[0]
        .to_string()
        .contains("capture-canary"));
}

#[tokio::test]
async fn search_unfinished_managed_action_cannot_become_a_definite_refusal() {
    let fixture = managed_provider().await;
    let mut turn = fixture.admit("unfinished");
    let (mut first, _) = receive(&fixture).await;
    first
        .write_all(proposal("lookup", "private-query").as_bytes())
        .await
        .unwrap();
    let (mut provider, _) = receive(&fixture).await;
    let item = json!({"type":"web_search_call","id":"pending","status":"in_progress"});
    provider
        .write_all(
            json_reply(completed(json!([item, output_text("ignored")]))["response"].clone())
                .as_bytes(),
        )
        .await
        .unwrap();
    tokio::select! {
        result = ended(&mut turn) => assert!(result.is_err()),
        _ = fixture.model.accept() => {
            turn.cancel();
            let _ = ended(&mut turn).await;
            panic!("an unverified Managed effect generated a new request");
        }
    }
    let events = inspector(&fixture, "unfinished");
    let result = observed(&events, "tool_result");
    assert_eq!(result[0]["state"], "uncertain");
    assert_eq!(
        result[0]["result"]["_meta"]["herSearch"]["status"],
        "unknown"
    );
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_recovery_uses_operational_facts_even_when_diagnostic_labels_are_masked() {
    let mut states = Vec::new();
    for label in ["native", "search", "status", "unknown"] {
        let fixture = rig("masked-search", target(None), None).await;
        std::fs::write(fixture.root.join("config/harness-api-key"), label).unwrap();
        let mut turn = fixture.admit("masked");
        let (socket, body) = receive(&fixture).await;
        assert_menu(&body, "native");
        let before = store::Store::open(&fixture.context)
            .unwrap()
            .has_unsettled_tools("masked")
            .unwrap();
        turn.cancel();
        assert!(ended(&mut turn).await.is_err());
        drop(socket);
        drop(turn);
        let after = store::Store::open(&fixture.context)
            .unwrap()
            .has_unsettled_tools("masked")
            .unwrap();
        states.push((before, after));
        fixture.no_more_requests().await;
    }
    assert_eq!(
        states,
        vec![(true, true); 4],
        "diagnostic masking must not reauthorize an interrupted search"
    );
}

#[tokio::test]
async fn search_masked_managed_uncertainty_still_blocks_recovery() {
    let fixture = managed_provider().await;
    std::fs::write(fixture.root.join("config/harness-api-key"), "unknown").unwrap();
    let mut turn = fixture.admit("masked-managed");
    let (mut first, _) = receive(&fixture).await;
    first
        .write_all(proposal("lookup", "query").as_bytes())
        .await
        .unwrap();
    let (mut provider, _) = receive(&fixture).await;
    provider.shutdown().await.unwrap();
    assert!(ended(&mut turn).await.is_err());
    assert!(
        store::Store::open(&fixture.context)
            .unwrap()
            .has_unsettled_tools("masked-managed")
            .unwrap(),
        "a masked unknown result was recovered as refused"
    );
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_malformed_function_arguments_are_private_even_on_a_local_refusal() {
    let fixture = managed_provider().await;
    let mut turn = fixture.admit("malformed");
    let (mut first, _) = receive(&fixture).await;
    crate::upstream_capture::test_support::arm(&fixture.context, "harness");
    let malformed = json!({"type":"function_call","id":"item-query","call_id":"bad","name":"web_search",
        "arguments":json!({"other":"private-marker"}).to_string(),"status":"completed"});
    first
        .write_all(sse(&[completed(json!([malformed]))]).as_bytes())
        .await
        .unwrap();
    let (mut next, body) = receive(&fixture).await;
    assert_eq!(body["stream"], true);
    next.write_all(answer("safe").as_bytes()).await.unwrap();
    assert_eq!(ended(&mut turn).await, Ok("safe".into()));
    let capture = crate::upstream_capture::test_support::settled(&fixture.context).unwrap();
    assert!(
        !capture.to_string().contains("private-marker"),
        "unknown query field escaped to diagnostics"
    );
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_a_failed_progress_write_cannot_erase_the_completed_effect_on_reopen() {
    let fixture = rig("search-write-failure", target(None), None).await;
    let mut turn = fixture.admit("lost-progress");
    let (mut socket, body) = receive(&fixture).await;
    assert_menu(&body, "native");
    let db = rusqlite::Connection::open(fixture.root.join("data/conversations.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_observation BEFORE INSERT ON events WHEN NEW.kind='search_observed'
                      BEGIN SELECT RAISE(ABORT,'fixture observation fault'); END;",
    )
    .unwrap();
    drop(db);
    let item = search_item(
        "confirmed",
        json!([{"type":"url","url":"https://verified.example/one"}]),
    );
    let response = sse(&[completed(json!([item, output_text("discard")]))]);
    socket.write_all(response.as_bytes()).await.unwrap();
    assert!(ended(&mut turn).await.is_err());
    drop(turn);
    let events = inspector(&fixture, "lost-progress");
    assert!(observed(&events, "search_observed").is_empty());
    let receipt = observed(&events, "search");
    assert_eq!(receipt[0]["actions"].as_array().unwrap().len(), 1);
    let reopened = store::Store::open(&fixture.context).unwrap();
    assert!(
        reopened.has_tool_runs("lost-progress").unwrap(),
        "an observed effect became an unexecuted wake"
    );
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn search_a_failed_final_receipt_preserves_reported_usage_and_pending_recovery() {
    let fixture = rig("search-final-fault", target(None), None).await;
    let mut turn = fixture.admit("no-receipt");
    let (mut socket, _) = receive(&fixture).await;
    let db = rusqlite::Connection::open(fixture.root.join("data/conversations.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_receipt BEFORE INSERT ON events WHEN NEW.kind='search'
        BEGIN SELECT RAISE(ABORT,'fixture receipt fault'); END;",
    )
    .unwrap();
    drop(db);
    let item = search_item("settled", json!([]));
    socket
        .write_all(sse(&[completed(json!([item, output_text("discard")]))]).as_bytes())
        .await
        .unwrap();
    assert!(ended(&mut turn).await.is_err());
    drop(turn);
    let events = inspector(&fixture, "no-receipt");
    assert_eq!(observed(&events, "search_observed").len(), 1);
    assert!(observed(&events, "search").is_empty());
    assert!(store::Store::open(&fixture.context)
        .unwrap()
        .has_unsettled_tools("no-receipt")
        .unwrap());
    let rows = usage_rows(&fixture);
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0]["b"].is_null(),
        "a failed search receipt discarded measured token usage"
    );
    fixture.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn search_known_refusal_after_reservation_cannot_charge_or_suspend_a_wake() {
    let fixture = rig("unsent", target(None), None).await;
    let context = fixture.context.clone();
    let mut cfg = fixture.cfg.clone();
    cfg["harness"]["apiBaseUrl"] = json!(format!(
        "http://{}/other/",
        fixture.model.local_addr().unwrap()
    ));
    AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
        context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                cfg.to_string().as_bytes(),
            )
            .unwrap();
    })));
    let mut turn = fixture.admit("unsent");
    tokio::select! {
        status = ended(&mut turn) => assert!(status.is_err()),
        _ = fixture.model.accept() => panic!("sent after withdrawal"),
    }
    let events = inspector(&fixture, "unsent");
    assert_eq!(observed(&events, "search_granted").len(), 1);
    let end = observed(&events, "turn_ended")[0];
    assert_eq!(end["requests"], 0);
    assert_eq!(end["unknownUsage"], 0);
    assert!(end["lastAttemptId"].is_null());
    assert_eq!(observed(&events, "model_not_submitted").len(), 1);
    let store = store::Store::open(&fixture.context).unwrap();
    assert!(!store.has_unsettled_tools("unsent").unwrap());
    assert!(!store.has_tool_runs("unsent").unwrap());
    assert!(usage_rows(&fixture).is_empty());
}

#[tokio::test]
async fn search_interrupted_stream_keeps_observed_usage_and_remains_uncertain() {
    let fixture = rig("interrupted-meter", target(None), None).await;
    let mut turn = fixture.admit("interrupted");
    let (mut stream, body) = receive(&fixture).await;
    assert_menu(&body, "native");
    let frame = json!({"type":"response.in_progress","response":{
        "id":"live","status":"in_progress","model":"fixture","usage":{
            "input_tokens":21,"output_tokens":4,"total_tokens":25}}});
    stream.write_all(sse(&[frame]).as_bytes()).await.unwrap();
    drop(stream);
    tokio::select! {
        status = ended(&mut turn) => assert!(status.is_err()),
        _ = fixture.model.accept() => panic!("replayed an uncertain hosted action"),
    }
    let events = inspector(&fixture, "interrupted");
    let rows = usage_rows(&fixture);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["usage"]["input"], 21);
    assert_eq!(rows[0]["usage"]["output"], 4);
    assert_eq!(observed(&events, "turn_ended")[0]["unknownUsage"], 0);
    assert!(store::Store::open(&fixture.context)
        .unwrap()
        .has_unsettled_tools("interrupted")
        .unwrap());
}
