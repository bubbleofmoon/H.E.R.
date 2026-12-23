//! Exercise the actual route, request, tool and durable replay boundaries on loopback.
use super::*;

#[path = "search_tests.rs"]
mod search;

#[test]
fn protocol_image_transport_bytes_and_input_tokens_are_distinct() {
    use genai::chat::Binary;

    let estimate = |body: &Value, images: u64| {
        let serialized = body.to_string();
        let ascii = serialized.bytes().filter(u8::is_ascii).count() as u64;
        let other = serialized.chars().filter(|c| !c.is_ascii()).count() as u64;
        let tokens = ascii.div_ceil(4) + other + images * budget::IMAGE_TOKENS;
        tokens + tokens.div_ceil(20)
    };
    for (protocol, pointer, type_pointer, image_type) in [
        (
            routes::Protocol::Responses,
            "/input/0/content/1/image_url",
            "/input/0/content/1/type",
            "input_image",
        ),
        (
            routes::Protocol::ChatCompletions,
            "/messages/0/content/1/image_url/url",
            "/messages/0/content/1/type",
            "image_url",
        ),
    ] {
        let mut route = routes::RouteSpec::implicit("fixture-model".into());
        route.protocol = protocol;
        let payload = |repetitions| {
            let image = Binary::from_base64("image/png", "YQBi".repeat(repetitions), None);
            let request = ChatRequest::new(vec![ChatMessage::user(vec![
                ContentPart::Text(
                    r#"literal data:image/png;base64,YQBi and escaped \ and quote " 你"#.into(),
                ),
                ContentPart::Binary(image),
            ])]);
            wire::payload(&route, &request, 64, true).unwrap()
        };

        let small = payload(1);
        let large = payload(4_096);
        assert_eq!(large.pointer(type_pointer).unwrap(), image_type);
        assert!(large
            .pointer(pointer)
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        let first = budget::measure(&small);
        let second = budget::measure(&large);
        let mut framing = large.clone();
        *framing.pointer_mut(pointer).unwrap() = json!("");
        assert_eq!(first.bytes, small.to_string().len());
        assert_eq!(second.bytes, large.to_string().len());
        assert_eq!(second.bytes - first.bytes, (4_096 - 1) * 4);
        assert_eq!(
            first.input, second.input,
            "{protocol:?} image data does not add text tokens"
        );
        assert_eq!(
            second.input,
            estimate(&framing, 1),
            "{protocol:?} image allowance, text and framing"
        );
        assert_eq!(
            budget::measure(&large),
            second,
            "{protocol:?} measurement is repeatable"
        );

        // Neither a text item with an image-like field nor a wrongly shaped image is an image.
        let mut non_image = large.clone();
        *non_image.pointer_mut(type_pointer).unwrap() = json!("text");
        assert_eq!(budget::measure(&non_image).input, estimate(&non_image, 0));
        let mut invalid = large;
        *invalid.pointer_mut(pointer).unwrap() =
            json!({"url":"not a string at the output adapter path"});
        assert_eq!(budget::measure(&invalid).input, estimate(&invalid, 0));
    }
}

fn responses_route() -> Value {
    json!({"routes":[{"id":"primary","model":"fixture-1214","protocol":"responses",
          "reasoningEffort":"high","maxOutputTokens":512}]})
}

fn completed(output: Value) -> Value {
    json!({"type":"response.completed", "response":{
        "id":"synthetic-response","model":"fixture-1214","status":"completed","output":output,
        "usage":{"input_tokens":20,"input_tokens_details":{"cached_tokens":7},"output_tokens":5,
            "output_tokens_details":{"reasoning_tokens":2},"total_tokens":25}
    }})
}

fn answer(answer: &str) -> String {
    let item = json!({"type":"message","role":"assistant","status":"completed","id":"item-text",
        "content":[{"type":"output_text","text":answer}]});
    sse(&[
        json!({"type":"response.reasoning_text.delta","delta":"private-plan"}),
        json!({"type":"response.output_text.delta","delta":answer,"output_index":1,"item_id":"item-text"}),
        completed(json!([{"type":"reasoning","id":"reasoning"},item])),
    ])
}

fn calls() -> Vec<Value> {
    // Empty after local markup removal. This exercises the managed function without external I/O.
    let proposed = [
        (
            "send",
            "qq_send_private_message",
            json!({"userId":8808,"message":"sent once"}),
        ),
        ("lookup", "web_search", json!({"query":"[CQ:at,qq=123]"})),
    ];
    let mut events = Vec::new();
    let mut finished = Vec::new();
    for (index, (id, name, args)) in proposed.into_iter().enumerate() {
        let mut item = json!({"type":"function_call","id":format!("item-{id}"),"call_id":id,
            "name":name,"arguments":"","status":"in_progress"});
        events.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        item["arguments"] = json!(args.to_string());
        item["status"] = json!("completed");
        finished.push(item);
    }
    for first in [true, false] {
        for (index, item) in finished.iter().enumerate() {
            let args = item["arguments"].as_str().unwrap();
            let delta = if first { &args[..5] } else { &args[5..] };
            events.push(json!({"type":"response.function_call_arguments.delta",
                "item_id":item["id"],"output_index":index,"delta":delta}));
        }
    }
    for (index, item) in finished.iter().enumerate().rev() {
        events.push(
            json!({"type":"response.function_call_arguments.done","item_id":item["id"],
            "output_index":index,"arguments":item["arguments"]}),
        );
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    let complete = completed(json!(finished));
    events.extend([complete.clone(), complete]);
    events
}

#[tokio::test]
async fn protocol_responses_pairs_local_calls_and_chat_reopens_the_same_history() {
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let mut rig = rig(
        "protocol-replay",
        responses_route(),
        Some(console.local_addr().unwrap().port()),
    )
    .await;
    let origin = format!("http://{}", rig.model.local_addr().unwrap());
    std::fs::write(
        rig.root.join("dependencies.json"),
        json!({"model":format!("{origin}/compatible-mode/v1"),"dsh":origin,"onebot":origin})
            .to_string(),
    )
    .unwrap();
    rig.context = RuntimeContext::from_root(&rig.root)
        .unwrap()
        .with_console_port(console.local_addr().unwrap().port());
    let model = rig.model.clone();
    let confirmed = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let receiver = serve(console.clone(), vec![confirmed.into()]);
    let serve_turn = async {
        let mut requests = Vec::new();
        for response in [sse(&calls()), answer("accepted")] {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), model.accept())
                .await
                .unwrap()
                .unwrap();
            let (line, auth, body) = read_http_request(&mut socket).await;
            assert!(
                line.starts_with("POST /compatible-mode/v1/responses "),
                "{line}"
            );
            assert_eq!(auth, "Bearer synthetic-model-key-7");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert_eq!(body["model"], "fixture-1214");
            assert_eq!(body["reasoning"]["effort"], "high");
            assert_eq!(body["max_output_tokens"], 512);
            assert!(
                body.get("previous_response_id").is_none() && body.get("conversation").is_none()
            );
            assert!(body.get("messages").is_none());
            let tools = body["tools"].as_array().unwrap();
            assert!(tools.iter().all(|t| t["type"] == "function"));
            let search = tools.iter().find(|t| t["name"] == "web_search").unwrap();
            assert_eq!(
                search["parameters"]["properties"]["query"]["type"],
                "string"
            );
            assert_eq!(body["input"][0]["role"], "system");
            assert_eq!(body["input"][1]["role"], "user");
            assert_eq!(
                body["input"][1]["content"][0],
                json!({"type":"input_text","text":"reply"})
            );
            assert_eq!(
                body["input"][1]["content"][1],
                json!({"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="})
            );
            requests.push(body);
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    };
    let mut turn = rig.admit_with_media(
        "response-pair",
        vec![json!({"type":"image","mediaType":"image/png","data":"iVBORw0KGgo="})],
    );
    let (requests, result) = tokio::join!(serve_turn, ended(&mut turn));
    assert_eq!(result, Ok("accepted".into()));
    assert_eq!(receiver.await.unwrap()[0]["message"], "sent once");
    let input = requests[1]["input"].as_array().unwrap();
    assert_eq!(input.len(), 6);
    for (idx, id) in ["send", "lookup"].into_iter().enumerate() {
        assert_eq!(input[2 + idx]["type"], "function_call");
        assert_eq!(input[2 + idx]["call_id"], id);
        assert_eq!(input[4 + idx]["type"], "function_call_output");
        assert_eq!(input[4 + idx]["call_id"], id);
        let outcome: Value =
            serde_json::from_str(input[4 + idx]["output"].as_str().unwrap()).unwrap();
        assert!(outcome["content"][0]["text"].is_string());
        assert_eq!(outcome["isError"] == true, idx == 1);
    }
    assert_eq!(input[3]["name"], "web_search");
    assert_eq!(
        serde_json::from_str::<Value>(input[3]["arguments"].as_str().unwrap()).unwrap(),
        json!({"query":"[CQ:at,qq=123]"})
    );
    drop(turn);
    rig.cfg["harness"]["routes"][0]
        .as_object_mut()
        .unwrap()
        .remove("protocol");
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    rig.context = RuntimeContext::from_root(&rig.root)
        .unwrap()
        .with_console_port(console.local_addr().unwrap().port());
    assert!(
        matches!(Harness::open(&rig.context).unwrap().status("response-pair").unwrap(),Some(Status::Completed(s)) if s=="accepted")
    );
    let rollback = serve(model.clone(), vec![text("continued")]);
    assert_eq!(
        ended(&mut rig.admit("chat-reopen")).await,
        Ok("continued".into())
    );
    let legacy = rollback.await.unwrap().remove(0);
    assert_eq!(legacy["model"], "fixture-1214");
    assert!(!legacy.to_string().contains("private-plan"));
    let messages = legacy["messages"].as_array().unwrap();
    for (idx, id) in ["send", "lookup"].into_iter().enumerate() {
        let replies: Vec<_> = messages
            .iter()
            .filter(|m| m["tool_call_id"] == id)
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["content"], input[4 + idx]["output"]);
    }
    assert!(messages
        .iter()
        .any(|m| m["role"] == "assistant" && m["content"] == "accepted"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), console.accept())
            .await
            .is_err()
    );
    let chat = serve(model, vec![text("reused the session")]);
    assert_eq!(
        ended(&mut rig.admit("chat-next")).await,
        Ok("reused the session".into()),
    );
    assert_eq!(chat.await.unwrap().len(), 1);
    assert_eq!(rig.attempts().len(), 4);
    let ledger = crate::ledger::Ledger::load_all_for_runtime(&rig.context).unwrap();
    let report = ledger
        .request_summary(&rig.context, &Default::default())
        .unwrap();
    assert_eq!(report["count"], 4);
    assert_eq!(report["protocolChanges"], 1);
    // The protocol switch is its own counter. Both same-protocol
    // continuations retain the prior bytes and only append new items.
    assert_eq!(report["modifiedPrefixes"], 0);
    assert_eq!(report["estimatedCost"], Value::Null);
    rig.no_more_requests().await;
}

fn chat_calls() -> Vec<Value> {
    let args = [
        json!({"userId":8808,"message":"sent once"}).to_string(),
        json!({"query":"[CQ:at,qq=123]"}).to_string(),
    ];
    let mut frames = Vec::new();
    for first in [true, false] {
        for idx in [0, 1] {
            let item = if first {
                json!({"index":idx,"id":(["send","lookup"][idx]),"type":"function",
                    "function":{"name":(["qq_send_private_message","web_search"][idx]),
                        "arguments":&args[idx][..5]}})
            } else {
                json!({"index":idx,"function":{"arguments":&args[idx][5..]}})
            };
            frames.push(json!({"id":"fake-7","model":"fixture-1214","object":CHUNK,
                "choices":[{"index":0,"delta":{"tool_calls":[item]},"finish_reason":null}]}));
        }
    }
    frames.extend([stop("tool_calls"), stop("tool_calls")]);
    frames
}

#[tokio::test(flavor = "current_thread")]
async fn protocol_last_policy_read_rejects_withdrawn_or_narrowed_routes_even_without_search() {
    for change in ["route", "model", "protocol", "window", "cap"] {
        let rig = rig("last-read", two_routes(), None).await;
        let context = rig.context.clone();
        let mut cfg = rig.cfg.clone();
        match change {
            "route" => cfg["harness"]["routes"] = json!([{"id":"b","model":"model-b"}]),
            "model" => cfg["harness"]["routes"][0]["model"] = json!("other"),
            "protocol" => cfg["harness"]["routes"][0]["protocol"] = json!("responses"),
            "window" => cfg["harness"]["contextTokens"] = json!({"a":1000}),
            _ => cfg["harness"]["routes"][0]["maxOutputTokens"] = json!(128),
        }
        BEFORE_MODEL_SUBMISSION.set(Some(Box::new(move || {
            context
                .write_atomic(
                    RuntimeArea::Config,
                    "config.json",
                    cfg.to_string().as_bytes(),
                )
                .unwrap();
        })));
        let mut turn = rig.admit("last-read");
        tokio::select! {
            result = ended(&mut turn) => assert!(result.is_err(), "{change}"),
            _ = rig.model.accept() => panic!("stale {change} sent to the provider"),
        }
        assert!(BEFORE_MODEL_SUBMISSION.take().is_none());
        assert!(rig.attempts().is_empty(), "{change}");
    }
}

#[test]
fn protocol_chat_preserves_only_the_matching_unparseable_call_for_local_refusal() {
    use genai::chat::{StopReason, ToolCall};

    let protocol = routes::Protocol::ChatCompletions;
    for (raw, captured, paired) in [
        ("{}", json!({}), true),
        ("{", json!({}), false),
        ("{", json!("{changed"), false),
        ("", json!(""), false),
        ("[]", json!([]), false),
        ("{", json!("{"), true),
    ] {
        let mut frames = frames::Frames::new(routes::Search::Off);
        let item = json!({"index":0, "id":"call", "type":"function",
            "function":{"name":"qq_status", "arguments":raw}});
        frames.observe(protocol, &json!({"choices":[{"delta":{"tool_calls":[item]}}]}));
        frames.observe(protocol, &stop("tool_calls"));
        let call = ToolCall {
            call_id: "call".into(),
            fn_name: "qq_status".into(),
            fn_arguments: captured,
            thought_signatures: None,
        };
        let mut end = StreamEnd {
            captured_stop_reason: Some(StopReason::ToolCall("tool_calls".into())),
            captured_content: Some(vec![ContentPart::ToolCall(call)].into()),
            ..Default::default()
        };
        assert_eq!(frames.finish(protocol, &mut end).is_ok(), paired, "{raw:?}");
    }
}

#[tokio::test]
async fn protocol_only_matching_complete_streams_authorize_calls() {
    let mut crossed = calls();
    crossed[2]["item_id"] = json!("item-lookup");
    let mut changed = calls();
    changed[9]["item"]["call_id"] = json!("changed");
    let mut refusal = calls();
    refusal.insert(
        2,
        json!({"type":"response.refusal.delta","delta":"hidden refusal"}),
    );
    let mut truncated = calls();
    truncated.truncate(6);
    truncated.push(
        json!({"type":"response.incomplete","response":{"status":"incomplete",
        "id":"cut","model":"fixture-1214","incomplete_details":{"reason":"max_output_tokens"}}}),
    );
    let mut chat = chat_calls();
    chat[2]["choices"][0]["delta"]["tool_calls"][0]["id"] = json!("lookup");
    let mut malformed = chat_calls();
    let mut extra = malformed[2].clone();
    extra["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"] = json!({"unexpected":true});
    malformed.insert(4, extra);
    let mut anonymous = chat_calls();
    anonymous[0]["choices"][0]["delta"]["tool_calls"][0]
        .as_object_mut()
        .unwrap()
        .remove("id");
    for (tag, protocol, events, expected, submissions) in [
        ("crossed", "responses", crossed, "backend", 1),
        ("changed", "responses", changed, "backend", 1),
        ("refused", "responses", refusal, "refusal", 1),
        ("length", "responses", truncated, "output-truncated", 1),
        ("dropped", "responses", calls()[..6].to_vec(), "network", 2),
        ("chat-malformed-arguments", "chat_completions", malformed, "backend", 1),
        ("chat-crossed", "chat_completions", chat, "backend", 1),
        (
            "chat-anonymous",
            "chat_completions",
            anonymous,
            "backend",
            1,
        ),
        (
            "chat-unfinished",
            "chat_completions",
            chat_calls()[..4].to_vec(),
            "backend",
            1,
        ),
    ] {
        let console = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = responses_route();
        cfg["routes"][0]["protocol"] = json!(protocol);
        let rig = rig(tag, cfg, Some(console.local_addr().unwrap().port())).await;
        let mut turn = rig.admit(tag);
        for _ in 0..submissions {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), rig.model.accept())
                .await
                .unwrap()
                .unwrap();
            let (_, _, body) = read_http_request(&mut socket).await;
            assert_eq!(body.get("input").is_some(), protocol == "responses");
            socket.write_all(sse(&events).as_bytes()).await.unwrap();
        }
        let error = tokio::select! {
            outcome=ended(&mut turn) => outcome.expect_err("invalid stream must be refused"),
            _=console.accept() => panic!("{tag} triggered a send"),
            _=rig.model.accept() => panic!("{tag} submitted a continuation"),
        };
        assert_eq!(class(&error), expected, "{tag}: {error}");
        assert!(!error.contains("hidden refusal"));
        assert!(!turn.sent_tool_reply());
        assert_eq!(rig.attempts().len(), submissions);
        assert!(matches!(
            Harness::open(&rig.context).unwrap().status(tag).unwrap(),
            Some(Status::Failed(_))
        ));
        assert!(turn
            .route_failures()
            .iter()
            .all(|f| !f.failure.summary().contains("hidden refusal")));
        rig.no_more_requests().await;
    }
    let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let rig = rig(
        "chat-pair",
        json!({"model":"fixture-1214"}),
        Some(console.local_addr().unwrap().port()),
    )
    .await;
    let confirmed="HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
    let receiver = serve(console.clone(), vec![confirmed.into()]);
    let server = serve(rig.model.clone(), vec![sse(&chat_calls()), text("ok")]);
    assert_eq!(ended(&mut rig.admit("chat-pair")).await, Ok("ok".into()));
    assert_eq!(receiver.await.unwrap()[0]["message"], "sent once");
    let requests = server.await.unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    let outputs: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(outputs.len(), 2);
    assert_eq!(outputs[0]["tool_call_id"], "send");
    assert_eq!(outputs[1]["tool_call_id"], "lookup");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), console.accept())
            .await
            .is_err()
    );
}

fn json_reply(body: Value) -> String {
    let data = body.to_string();
    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len())
}

fn output_text(text: &str) -> Value {
    json!({"type":"message","status":"completed","role":"assistant","id":"result",
        "content":[{"type":"output_text","text":text}]})
}

#[tokio::test]
async fn protocol_one_shot_uses_only_its_route_and_rejects_tool_or_refusal_content() {
    let rig = rig("jobs", responses_route(), None).await;
    let mut refused = output_text("discard");
    refused["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"refusal","refusal":"do not expose"}));
    let fabricated = json!({"type":"function_call","id":"item-search","call_id":"call-search",
        "name":"web_search","arguments":"{}","status":"completed"});
    let mut filtered = completed(json!([output_text("partial")]))["response"].clone();
    filtered["status"] = json!("incomplete");
    filtered["incomplete_details"] = json!({"reason":"content_filter"});
    let mut unsupported = filtered.clone();
    unsupported["incomplete_details"] = json!({"reason":"max_output_tokens"});
    let cases = [
        (
            completed(json!([refused]))["response"].clone(),
            Err("refusal"),
        ),
        (
            completed(json!([output_text("discard"), fabricated]))["response"].clone(),
            Err("backend"),
        ),
        (filtered, Err("refusal")),
        (unsupported, Err("output-truncated")),
        (
            completed(json!([{"type":"reasoning","id":"internal","summary":[]},output_text("[]")]))
                ["response"]
                .clone(),
            Ok("[]"),
        ),
    ];
    for (body, expected) in cases {
        let context = rig.context.clone();
        let cfg = rig.cfg.clone();
        let job = tokio::task::spawn_blocking(move || {
            one_shot::digest_model(&context, &cfg)
                .unwrap()
                .complete_failure("system text", "job input")
        });
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), rig.model.accept())
            .await
            .unwrap()
            .unwrap();
        let (line, _, request) = read_http_request(&mut socket).await;
        socket.write_all(json_reply(body).as_bytes()).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.as_deref().map_err(|failure| failure.class), expected);
        assert!(line.starts_with("POST /v1/responses "), "{line}");
        assert_eq!(
            request["input"],
            json!([{"role":"system","content":"system text"},{"role":"user","content":"job input"}])
        );
        assert_eq!(request["stream"], false);
        assert_eq!(request["store"], false);
        assert_eq!(request["reasoning"]["effort"], "high");
        assert_eq!(request["max_output_tokens"], 512);
        assert!(request.get("previous_response_id").is_none() && request["tools"] == json!([]));
    }
    // A model-only override is a separate implicit Chat route even when its model matches.
    let context = rig.context.clone();
    let mut cfg = rig.cfg.clone();
    cfg["memory"] = json!({"digest":{"model":"fixture-1214"}});
    std::fs::write(context.config_file(), cfg.to_string()).unwrap();
    let server = serve(rig.model.clone(), vec![non_streaming_json("override")]);
    let job = tokio::task::spawn_blocking(move || {
        one_shot::digest_model(&context, &cfg)
            .unwrap()
            .complete("", "job input")
    });
    assert_eq!(job.await.unwrap(), Ok("override".into()));
    let request = server.await.unwrap().remove(0);
    assert!(request["messages"].is_array());
    assert!(request["tools"] == json!([]) && request.get("reasoning_effort").is_none());
    assert_eq!(request["max_tokens"], 4096);
    rig.no_more_requests().await;
}

#[tokio::test]
async fn protocol_only_submitted_requests_get_attempts_even_on_retry_cancellation_or_endpoint_change(
) {
    for protocol in ["responses", "chat_completions"] {
        let responses = protocol == "responses";
        let mut config = responses_route();
        config["routes"][0]["protocol"] = json!(protocol);
        let fixture = rig("submitted", config.clone(), None).await;
        let retry = || status(429, "Retry-After-Ms: 1\r\n");
        let success = if responses {
            answer("accepted")
        } else {
            text("accepted")
        };
        let server = serve(fixture.model.clone(), vec![retry(), success]);
        assert_eq!(
            ended(&mut fixture.admit("retried")).await,
            Ok("accepted".into())
        );
        let sent = server.await.unwrap();
        assert_eq!(sent[0], sent[1]);
        let job_response = if responses {
            json_reply(completed(json!([output_text("ok")]))["response"].clone())
        } else {
            non_streaming_json("ok")
        };
        let jobs = serve(fixture.model.clone(), vec![retry(), job_response]);
        let ctx = fixture.context.clone();
        let cfg = fixture.cfg.clone();
        let result = tokio::task::spawn_blocking(move || {
            one_shot::digest_model(&ctx, &cfg)
                .unwrap()
                .complete("strict", "input")
        })
        .await
        .unwrap();
        assert_eq!(result, Ok("ok".into()));
        let submitted = jobs.await.unwrap();
        assert_eq!(submitted[0], submitted[1]);
        let mut cancelled = fixture.admit("cancelled");
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
            .await
            .unwrap()
            .unwrap();
        let body = read_body(&mut socket).await;
        assert_eq!(body["stream"], true);
        cancelled.cancel();
        assert!(ended(&mut cancelled).await.is_err());
        drop(socket);
        assert!(matches!(
            Harness::open(&fixture.context)
                .unwrap()
                .status("cancelled")
                .unwrap(),
            Some(Status::Cancelled)
        ));
        assert_eq!(usage::reconcile_startup(&fixture.context).unwrap(), 0);
        let rows = usage_rows(&fixture);
        assert_eq!(
            rows.len(),
            5,
            "two interactive submissions, two jobs and the cancelled submission"
        );
        let mut ids = std::collections::HashSet::new();
        for (idx, row) in rows.iter().enumerate() {
            assert!(ids.insert(row["attemptId"].as_str().unwrap()));
            assert_eq!(row["protocol"], protocol);
            assert_eq!(
                row["job"],
                if (2..=3).contains(&idx) {
                    "digest"
                } else {
                    "turn"
                }
            );
            assert_eq!(row["b"].is_null(), matches!(idx, 0 | 2 | 4));
        }
        assert!(rows[0]["prefix"].is_string());
        assert_eq!(rows[0]["prefix"], rows[1]["prefix"]);
        assert_eq!(rows[2]["prefix"], rows[3]["prefix"]);
        assert_ne!(rows[0]["prefix"], rows[2]["prefix"]);
        assert_ne!(rows[0]["prefix"], rows[4]["prefix"]);
        assert_eq!(fixture.attempts().len(), 3);
        assert_ne!(rows[0]["attemptId"], rows[1]["attemptId"]);
        fixture.no_more_requests().await;
        let stale = rig("stale-endpoint", config, None).await;
        let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut pending = stale.admit("pending");
        crate::settings::apply(
            &stale.context,
            "harness.apiBaseUrl",
            &json!(format!("http://{}/v1", replacement.local_addr().unwrap())),
            "administrator",
            "console",
        )
        .unwrap();
        tokio::select! {
            outcome=ended(&mut pending) => assert!(outcome.is_err()),
            _=stale.model.accept() => panic!("revoked model endpoint received a request"),
            _=replacement.accept() => panic!("new endpoint inherited an old binding"),
        }
        assert!(
            stale.attempts().is_empty(),
            "a local rejection never reached the model"
        );
        assert!(usage_rows(&stale).is_empty());
    }
}

#[tokio::test]
async fn protocol_usage_keeps_reported_zero_and_missing_details_distinct_after_reconciliation() {
    for protocol in ["chat_completions", "responses"] {
        let mut cfg = responses_route();
        cfg["routes"][0]["protocol"] = json!(protocol);
        let rig = rig("usage-details", cfg, None).await;
        for (tag, cached, reasoning) in [
            ("warm", Some(7), Some(2)),
            ("cold", Some(0), Some(0)),
            ("unknown", None, None),
        ] {
            let data = if protocol == "responses" {
                let mut terminal = completed(json!([
                    {"type":"reasoning","id":"internal","summary":[],"encrypted_content":"opaque-plan"},
                    output_text(tag)
                ]));
                terminal["response"]["usage"]["input_tokens_details"]["cached_tokens"] =
                    json!(cached);
                terminal["response"]["usage"]["output_tokens_details"]["reasoning_tokens"] =
                    json!(reasoning);
                sse(&[
                    json!({"type":"response.output_text.delta","delta":tag}),
                    terminal.clone(),
                    terminal,
                ])
            } else {
                let mut done = stop("stop");
                done.as_object_mut().unwrap().remove("usage");
                let tail = json!({"model":"fixture-1214","choices":[],"usage":{"prompt_tokens":20,"completion_tokens":5,
                    "prompt_tokens_details":{"cached_tokens":cached},"completion_tokens_details":{"reasoning_tokens":reasoning}}});
                sse(&[
                    json!({"choices":[{"index":0,"delta":{"content":tag}}]}),
                    done,
                    tail.clone(),
                    tail,
                ])
            };
            let server = serve(rig.model.clone(), vec![data]);
            assert_eq!(ended(&mut rig.admit(tag)).await, Ok(tag.to_owned()));
            assert!(!server
                .await
                .unwrap()
                .remove(0)
                .to_string()
                .contains("opaque-plan"));
        }
        let measured = usage_rows(&rig);
        assert_eq!(measured.len(), 3);
        assert_eq!(
            measured[0]["b"],
            json!({"cacheMiss":13,"cacheHit":7,"cacheWrite":0,"output":5,"reasoning":2})
        );
        assert_eq!(measured[0]["usage"]["input"], 20);
        assert_eq!(measured[0]["usage"]["output"], 5);
        assert_eq!(measured[0]["usage"]["cachedInput"], 7);
        assert_eq!(measured[0]["usage"]["reasoning"], 2);
        assert_eq!(measured[1]["usage"]["cachedInput"], 0);
        assert_eq!(measured[1]["usage"]["reasoning"], 0);
        assert!(measured[2]["usage"]["cachedInput"].is_null());
        assert!(measured[2]["usage"]["reasoning"].is_null());
        let meter = rig.root.join("data/token-usage-rust.jsonl");
        std::fs::rename(&meter, meter.with_extension("saved")).unwrap();
        let reopened = RuntimeContext::from_root(&rig.root).unwrap();
        assert_eq!(usage::reconcile_startup(&reopened).unwrap(), 3);
        assert_eq!(usage::reconcile_startup(&reopened).unwrap(), 0);
        let recovered = usage_rows(&rig);
        assert_eq!(recovered.len(), 3);
        for (before, after) in measured.iter().zip(&recovered) {
            for field in ["attemptId", "usage", "b", "protocol", "prefix"] {
                assert_eq!(before[field], after[field], "reconcile {field}");
            }
        }
        rig.no_more_requests().await;
    }
}

#[tokio::test]
async fn protocol_responses_accepts_only_the_completed_snapshot_and_preserves_failed_usage() {
    let fixture = rig("terminal-only", responses_route(), None).await;
    let terminal = completed(json!([
        {"type":"reasoning","id":"internal","summary":[{"type":"summary_text","text":"private-plan"}],
            "encrypted_content":"opaque-plan"},
        output_text("terminal only")
    ]));
    let mut turn = fixture.admit("snapshot");
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
        .await
        .unwrap()
        .unwrap();
    let _request = read_body(&mut socket).await;
    socket
        .write_all(sse(&[terminal.clone(), terminal]).as_bytes())
        .await
        .unwrap();
    tokio::select! {
        result=ended(&mut turn)=>assert_eq!(result,Ok("terminal only".into())),
        _=fixture.model.accept()=>panic!("complete snapshot incorrectly retried"),
    }
    let stored = std::fs::read(fixture.root.join("data/token-usage-rust.jsonl")).unwrap();
    assert!(!String::from_utf8(stored).unwrap().contains("private-plan"));
    let fallback = serve(
        fixture.model.clone(),
        vec![sse(&[completed(json!([]))]), answer("after empty")],
    );
    assert_eq!(
        ended(&mut fixture.admit("recover-empty")).await,
        Ok("after empty".into())
    );
    let replayed = fallback.await.unwrap();
    assert_eq!(replayed[0], replayed[1]);
    let replay = replayed[0].to_string();
    assert!(replay.contains("terminal only"));
    assert!(
        !replay.contains("private-plan")
            && !replay.contains("opaque-plan")
            && !replay.contains("synthetic-response")
    );
    let mut failed = completed(json!([output_text("partial")]));
    failed["type"] = json!("response.failed");
    failed["response"]["status"] = json!("failed");
    failed["response"]["error"] = json!({"code":"server_error","message":"private error"});
    let server = serve(fixture.model.clone(), vec![sse(&[failed])]);
    let failure = ended(&mut fixture.admit("response-failed"))
        .await
        .unwrap_err();
    assert_eq!(class(&failure), "backend");
    assert!(!failure.contains("private error"));
    server.await.unwrap();
    let rows = usage_rows(&fixture);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3]["usage"]["input"], 20);
    assert_eq!(rows[3]["usage"]["reasoning"], 2);
    assert_eq!(fixture.attempts()[3].2, "failed");
    fixture.no_more_requests().await;
}

#[tokio::test]
async fn protocol_a_reenabled_grant_does_not_authorize_a_call_missing_from_the_submitted_menu() {
    for protocol in ["responses", "chat_completions"] {
        let responses = protocol == "responses";
        let console = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = responses_route();
        config["routes"][0]["protocol"] = json!(protocol);
        let fixture = rig(
            "grant-change",
            config,
            Some(console.local_addr().unwrap().port()),
        )
        .await;
        let set_grant = |enabled| {
            crate::settings::apply(
                &fixture.context,
                "socialV2.tools.sendPrivate",
                &json!(enabled),
                "administrator",
                "console",
            )
            .unwrap();
        };
        let offers_send = |request: &Value| {
            request["tools"].as_array().unwrap().iter().any(|tool| {
                tool["name"] == "qq_send_private_message"
                    || tool["function"]["name"] == "qq_send_private_message"
            })
        };
        let mut turn = fixture.admit("grant-change");
        let (mut first, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(offers_send(&read_body(&mut first).await));
        set_grant(false);
        first
            .write_all(status(429, "Retry-After-Ms: 1\r\n").as_bytes())
            .await
            .unwrap();
        let (mut retry, _) = tokio::time::timeout(Duration::from_secs(5), fixture.model.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(!offers_send(&read_body(&mut retry).await));
        set_grant(true);
        let proposal = if responses {
            sse(&[completed(
                json!([{"type":"function_call","id":"item-disabled","call_id":"missing",
                "name":"qq_send_private_message","arguments":json!({"userId":8808,"message":"missing"}).to_string(),
                "status":"completed"}]),
            )])
        } else {
            send_call("missing")
        };
        retry.write_all(proposal.as_bytes()).await.unwrap();
        let (mut next, _) = tokio::select! {
            result=tokio::time::timeout(Duration::from_secs(5),fixture.model.accept()) => result.unwrap().unwrap(),
            _=console.accept()=>panic!("a grant restored after submission authorized a fabricated tool"),
        };
        let request = read_body(&mut next).await;
        assert!(
            offers_send(&request),
            "a newly submitted request gets the restored menu"
        );
        let result = if responses {
            &request["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == "missing")
                .unwrap()["output"]
        } else {
            &request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["tool_call_id"] == "missing")
                .unwrap()["content"]
        };
        let result: Value = serde_json::from_str(result.as_str().unwrap()).unwrap();
        assert_eq!(result["isError"], true);
        let final_response = if responses {
            answer("safe")
        } else {
            text("safe")
        };
        next.write_all(final_response.as_bytes()).await.unwrap();
        assert_eq!(ended(&mut turn).await, Ok("safe".into()));
        assert!(!turn.sent_tool_reply());
        let ledger = usage_rows(&fixture);
        assert_ne!(ledger[0]["prefix"], ledger[1]["prefix"]);
        fixture.no_more_requests().await;
    }
}

#[tokio::test]
async fn protocol_empty_menu_and_image_policy_stay_in_force_on_a_mixed_refusal() {
    for protocol in ["chat_completions", "responses"] {
        let mut cfg = responses_route();
        cfg["routes"][0]["protocol"] = json!(protocol);
        cfg["imageInput"] = json!(false);
        let fixture = rig("explicit-empty", cfg, None).await;
        let response = if protocol == "responses" {
            let mut refused = output_text("discard");
            refused["content"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"refusal","refusal":"provider-only"}));
            sse(&[completed(json!([refused]))])
        } else {
            sse(&[
                json!({"choices":[
                    {"index":0,"delta":{"content":"discard"},"finish_reason":null},
                    {"index":1,"delta":{"refusal":"provider-only"},"finish_reason":null}
                ]}),
                stop("stop"),
            ])
        };
        let server = serve(fixture.model.clone(), vec![response]);
        let mut turn = Harness::open(&fixture.context)
            .unwrap()
            .admit(TurnRequest {
                id: "empty-menu".into(),
                conversation: "private:8808".into(),
                generation: fixture.generation.clone(),
                prompt: "text only".into(),
                media: vec![json!({"type":"image","mediaType":"image/png","data":"iVBORw0KGgo="})],
                profile: "chat".into(),
                route: ModelRoute::from_runtime(&fixture.context, &fixture.cfg).unwrap(),
                deadline: Duration::from_secs(10),
                tools: Tools::empty(),
                limits: fixture.limits(),
            })
            .unwrap();
        let result = ended(&mut turn).await;
        let request = server.await.unwrap().remove(0);
        assert_eq!(request["tools"], json!([]));
        assert!(request.to_string().contains(NO_IMAGE_INPUT));
        assert!(!request.to_string().contains("iVBORw0KGgo="));
        let error = result.expect_err("mixed refusal accepted");
        assert_eq!(class(&error), "refusal");
        assert!(!error.contains("provider-only"));
        assert_eq!(fixture.attempts().len(), 1);
        fixture.no_more_requests().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn deadline_reconciles_ready_answers_before_timeout_and_preserves_explicit_stop() {
    for stopped in [false, true] {
        let (sender, receiver) = watch::channel(false);
        if stopped {
            sender.send(true).unwrap();
        }
        let deadline = tokio::time::Instant::now() - Duration::from_secs(1);
        let progress = Arc::new(std::sync::Mutex::new(Progress {
            terminal_answer: true,
            ..Default::default()
        }));
        let (answer, interrupted) = settle_turn(
            std::future::ready(Ok("settled")),
            Some(deadline),
            &sender,
            receiver,
            &Tools::empty(),
            &std::sync::OnceLock::new(),
            Some(&progress),
        )
        .await;
        assert!(matches!(answer, Ok("settled")));
        if stopped {
            assert!(matches!(interrupted, Some(Status::Cancelled)));
        } else {
            assert!(interrupted.is_none(), "a settled answer was timed out");
            assert!(!*sender.borrow());
        }
    }
    let (sender, receiver) = watch::channel(false);
    let mut worker = receiver.clone();
    let (outcome, interrupted) = settle_turn(
        async move {
            worker.changed().await.unwrap();
            Err::<(), _>(Failure::Cancelled)
        },
        Some(tokio::time::Instant::now() - Duration::from_secs(1)),
        &sender,
        receiver,
        &Tools::empty(),
        &std::sync::OnceLock::new(),
        None,
    )
    .await;
    assert!(matches!(outcome, Err(Failure::Cancelled)));
    assert!(matches!(interrupted, Some(Status::Failed(reason)) if reason == DEADLINE_EXCEEDED));
}

#[tokio::test(flavor = "current_thread")]
async fn protocol_responses_refuses_unfit_mandatory_input_without_a_submission() {
    let mut config = responses_route();
    config["contextTokens"] = json!({"primary": 1_000});
    let fixture = rig("responses-capacity-fixed", config, None).await;
    let mut turn = fixture.admit("required");
    let reason = tokio::select! {
        result = ended(&mut turn) => result.unwrap_err(),
        _ = fixture.model.accept() => panic!("unfit Responses request was submitted"),
    };
    assert_eq!(class(&reason), "capacity");
    assert!(matches!(
        Harness::open(&fixture.context).unwrap().status("required").unwrap(),
        Some(Status::Failed(stored)) if stored == reason
    ));
    assert!(turn.route_failures().is_empty());
    assert!(fixture.attempts().is_empty());
    assert!(!fixture.root.join("data/token-usage-rust.jsonl").exists());
    fixture.no_more_requests().await;
}

#[tokio::test(flavor = "current_thread")]
async fn protocol_responses_shortens_large_replayed_tool_result_once_after_length_rejection() {
    for recovered in [true, false] {
        let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let fixture = rig(
            "responses-capacity-replay",
            responses_route(),
            Some(console.local_addr().unwrap().port()),
        )
        .await;
        let result = json!({
            "ok":true,
            "result":format!("report {} original-tail", "sample ".repeat(700))
        });
        let receiver = serve(console.clone(), vec![json_reply(result)]);
        let send = sse(&[completed(json!([{
            "type":"function_call","id":"item-once","call_id":"once",
            "name":"qq_send_private_message","status":"completed",
            "arguments":json!({"userId":8808,"message":"once"}).to_string()
        }]))]);
        let rejected = status_with_code(400, "", Some("context_length_exceeded"));
        let final_response = if recovered {
            answer("done")
        } else {
            rejected.clone()
        };
        let provider = serve(
            fixture.model.clone(),
            vec![send, answer("delivered"), rejected, final_response],
        );
        assert_eq!(
            ended(&mut fixture.admit("confirmed")).await,
            Ok("delivered".into())
        );
        let mut review = fixture.admit("review");
        let result = ended(&mut review).await;
        if recovered {
            assert_eq!(result, Ok("done".into()));
        } else {
            assert_eq!(class(&result.unwrap_err()), "input-length");
        }
        let requests = provider.await.unwrap();
        assert_eq!(receiver.await.unwrap()[0]["message"], "once");
        for body in &requests[1..=2] {
            assert!(body.to_string().contains("original-tail"));
        }
        let original = &requests[2];
        let smaller = &requests[3];
        let before = budget::measure(original);
        let after = budget::measure(smaller);
        assert!(after.bytes < before.bytes && after.input < before.input);
        assert_eq!(smaller["store"], false);
        assert_eq!(smaller["tools"], original["tools"]);
        assert_eq!(smaller["max_output_tokens"], 512);
        let items = smaller["input"].as_array().unwrap();
        let response = items
            .iter()
            .position(|item| item["type"] == "function_call_output" && item["call_id"] == "once")
            .expect("the old call/result pair must be shortened before dropping its round");
        assert_eq!(items[response - 1]["type"], "function_call");
        assert_eq!(items[response - 1]["call_id"], "once");
        assert_eq!(items[response - 1]["name"], "qq_send_private_message");
        assert!(items[response]["output"]
            .as_str()
            .unwrap()
            .contains("report"));
        assert!(!smaller.to_string().contains("original-tail"));
        assert!(smaller.to_string().contains("delivered"));
        let (events, _) = store::inspect_events(
            &fixture.context,
            "confirmed",
            "private:8808",
            0,
            &crate::pricing::resolve(None),
        )
        .unwrap();
        let result = events
            .iter()
            .find(|event| event["kind"] == "tool_result")
            .unwrap();
        assert!(result["payload"]["result"]
            .to_string()
            .contains("original-tail"));
        assert_eq!(fixture.attempts().len(), 4);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), console.accept())
                .await
                .is_err()
        );
        fixture.no_more_requests().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn protocol_capacity_refits_the_actual_payload_for_a_smaller_fallback_on_both_adapters() {
    for protocol in ["chat_completions", "responses"] {
        let reply = |body: &str| {
            if protocol == "responses" {
                answer(body)
            } else {
                text(body)
            }
        };
        let mut fixture = rig(
            "smaller-fallback",
            json!({
                "routes": [
                    {"id":"a","model":"model-a","protocol":protocol,"maxOutputTokens":4096},
                    {"id":"b","model":"model-b","protocol":protocol,"maxOutputTokens":512}
                ],
                "historyShare":0.95
            }),
            None,
        )
        .await;
        let old = format!("older-history-marker {}", "sample ".repeat(1600));
        let previous = serve(
            fixture.model.clone(),
            vec![reply(&old), reply("latest correction")],
        );
        assert_eq!(ended(&mut fixture.admit("older")).await, Ok(old));
        assert_eq!(
            ended(&mut fixture.admit("recent")).await,
            Ok("latest correction".into())
        );
        let earlier = previous.await.unwrap();

        // Give the smaller route room for its required menu, current input
        // and recent correction, but not the large old round. Derive this
        // capacity from the fixture's actual initial request on each adapter.
        let mandatory = budget::measure(&earlier[0]).input;
        let window = mandatory + 512 + 800;
        fixture.cfg["harness"]["contextTokens"] = json!({"a":64000,"b":window});
        fixture
            .context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                fixture.cfg.to_string().as_bytes(),
            )
            .unwrap();
        let provider = serve(fixture.model.clone(), vec![status(500, ""), reply("done")]);
        let mut turn = fixture.admit("fallback");
        assert_eq!(ended(&mut turn).await, Ok("done".into()));
        let requests = provider.await.unwrap();
        assert_eq!(models(&requests), ["model-a", "model-b"]);
        let (primary, fallback) = (&requests[0], &requests[1]);
        assert!(primary.to_string().contains("older-history-marker"));
        assert!(budget::measure(primary).input > window - 512);
        assert!(budget::measure(fallback).input <= window - 512);
        assert!(budget::measure(fallback).bytes < budget::measure(primary).bytes);
        assert!(!fallback.to_string().contains("older-history-marker"));
        assert!(fallback.to_string().contains("latest correction"));
        assert_eq!(primary["tools"], fallback["tools"]);
        let cap = if protocol == "responses" {
            "max_output_tokens"
        } else {
            "max_tokens"
        };
        assert_eq!(primary[cap], 4096);
        assert_eq!(fallback[cap], 512);
        assert_eq!(fixture.attempts().len(), 4);
        assert_eq!(fixture.attempts()[2], attempt("a", "model-a", "failed"));
        assert_eq!(fixture.attempts()[3], attempt("b", "model-b", "completed"));
        assert!(matches!(
            Harness::open(&fixture.context).unwrap().status("fallback").unwrap(),
            Some(Status::Completed(answer)) if answer == "done"
        ));
        fixture.no_more_requests().await;
    }
}
