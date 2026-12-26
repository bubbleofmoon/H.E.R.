fn visual_png() -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let image =
        image::RgbImage::from_fn(64, 64, |x, y| image::Rgb([x as u8, y as u8, (x * y) as u8]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    format!(
        "data:image/png;base64,{}",
        STANDARD.encode(bytes.into_inner())
    )
}

fn admit_visual(rig: &Rig, uri: &str) -> Turn {
    let key = "private:8808";
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    let crate::settings::VisualPolicy::Enabled(permission) =
        crate::settings::visual_input(&rig.context, key, deadline).unwrap()
    else {
        panic!("expected an eligible visual route");
    };
    let delivery = TurnDelivery {
        visuals: Some(crate::media::visual::fixture(permission, uri.to_owned())),
        ..Default::default()
    };
    admit_visual_delivery(rig, delivery)
}

fn admit_visual_delivery(rig: &Rig, delivery: TurnDelivery) -> Turn {
    let key = "private:8808";
    Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(
            TurnRequest {
                id: "visual".into(),
                conversation: key.into(),
                generation: rig.generation.clone(),
                prompt: "describe this".into(),
                media: Vec::new(),
                profile: "closed-agent".into(),
                route: ModelRoute::for_conversation(&rig.context, &rig.cfg, key).unwrap(),
                deadline: Duration::from_secs(90),
                tools: Tools::capture(
                    &rig.context,
                    &rig.cfg,
                    crate::config::Mode::ClosedAgent,
                    key,
                    &rig.generation,
                )
                .unwrap(),
                limits: rig.limits(),
            },
            delivery,
        )
        .unwrap()
}

fn visual_events(rig: &Rig) -> Vec<Value> {
    let (events, more) = store::inspect_events(
        &rig.context,
        "visual",
        "private:8808",
        0,
        &crate::pricing::resolve(None),
    )
    .unwrap();
    assert!(!more);
    events
}

#[tokio::test(flavor = "current_thread")]
async fn visual_echo_refuses_the_whole_response_before_storage_send_or_failover() {
    use crate::upstream_capture::test_support::{arm, settled};
    let uri = visual_png();
    let data = uri.split_once(',').unwrap().1;
    let block = &data[128..192];
    let wrapped = format!("{} \t\r\n{}", &block[..27], &block[27..]);
    let chunk = |delta: Value| {
        json!({
            "id":"visual","object":CHUNK,"model":"fake",
            "choices":[{"index":0,"delta":delta,"finish_reason":null}]
        })
    };
    let sibling = |args: Value| {
        sse(&[
            chunk(json!({"role":"assistant","tool_calls":[
                {"index":0,"id":"send","type":"function","function":{
                    "name":"qq_send_private_message",
                    "arguments":json!({"userId":8808,"message":"would send"}).to_string()}},
                {"index":1,"id":"lookup","type":"function","function":{
                    "name":"memory_search","arguments":args.to_string()}}
            ]})),
            stop("tool_calls"),
        ])
    };
    let reasoning = sse(&[
        chunk(json!({"role":"assistant","reasoning_content":wrapped})),
        chunk(json!({"content":"innocent answer"})),
        stop("stop"),
    ]);
    let split = sse(&[
        chunk(json!({"role":"assistant","content":format!("copy {}", &block[..32])})),
        chunk(json!({"content":&block[32..]})),
        stop("stop"),
    ]);
    for (case, response) in [
        ("inline", text(&uri)),
        ("bare", text(data)),
        ("excerpt", text(&data[33..321])),
        ("streamed block", split),
        ("wrapped reasoning", reasoning),
        ("argument", sibling(json!({"query":uri}))),
        ("wrapped argument", sibling(json!({"query":wrapped}))),
        (
            "wrapped key",
            sibling(json!({"extra":[{(wrapped.clone()):true}]})),
        ),
    ] {
        let console = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = json!({"routes":[{"id":"a","model":"qwen3.8-flash"},{"id":"b","model":"other"}]});
        let rig = rig(
            "visual-echo",
            cfg,
            Some(console.local_addr().unwrap().port()),
        )
        .await;
        arm(&rig.context, "harness");
        let server = serve(rig.model.clone(), vec![response]);
        let mut turn = admit_visual(&rig, &uri);
        let request = server.await.unwrap().pop().unwrap();
        assert!(
            request.to_string().contains(&uri),
            "{case}: missing submitted image"
        );
        let result = tokio::select! {
            result = ended(&mut turn) => result,
            _ = rig.model.accept() => panic!("{case}: retried a refused response"),
            _ = console.accept() => panic!("{case}: dispatched a sibling tool"),
        };
        assert!(result.is_err(), "{case}: accepted a visual echo");
        let reason = result.unwrap_err();
        assert_eq!(class(&reason), "refusal", "{case}");
        assert!(!reason.contains(&block[..27]));
        assert!(!turn.sent_tool_reply());
        assert!(settled(&rig.context).is_none());
        let events = visual_events(&rig);
        assert!(!events.iter().any(|e| matches!(
            e["kind"].as_str(),
            Some("assistant" | "tool_started" | "tool_result")
        )));
        assert_eq!(events.last().unwrap()["payload"]["toolCalls"], 0);
        let stored = json!(events).to_string();
        assert!(!stored.contains(&data[..64]) && !stored.contains(&block[..27]));
    }

    let rig = rig("visual-other", json!({"model":"qwen3.8-flash"}), None).await;
    let answer = format!("Example data:text/plain;base64,{}", "SGVsbG8x".repeat(10));
    let server = serve(rig.model.clone(), vec![text(&answer), text("next")]);
    assert_eq!(ended(&mut admit_visual(&rig, &uri)).await.unwrap(), answer);
    assert_eq!(ended(&mut rig.admit("reopened")).await.unwrap(), "next");
    let requests = server.await.unwrap();
    assert!(requests[0].to_string().contains(&uri));
    let replay = requests[1].to_string();
    assert!(replay.contains(&answer));
    assert!(!replay.contains(&data[..64]));
}

#[tokio::test(flavor = "current_thread")]
async fn visual_echo_on_a_smaller_retry_stays_refused_without_replaying_the_send() {
    for uri in [visual_png(), visual_video()] {
        let length = |code, param: &str| {
            let body =
                json!({"error":{"code":"input_too_long","param":param,"message":"too long"}})
                    .to_string();
            format!("HTTP/1.1 {code} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        };
        let rejected = status_with_code(400, "", Some("context_length_exceeded"));
        for (case, failure, retry, expected) in [
            (
                "bare",
                "HTTP/1.1 413 Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                None,
                "backend",
            ),
            ("output", length(413, "max_tokens"), None, "backend"),
            (
                "success",
                length(413, "messages"),
                Some(text("smaller")),
                "success",
            ),
            ("repeat", rejected.clone(), Some(rejected), "input-length"),
            ("echo", length(422, "input"), Some(text(&uri)), "refusal"),
        ] {
            let console = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
            let rig = rig(
                "visual-retry",
                json!({"model":"qwen4-max"}),
                Some(console.local_addr().unwrap().port()),
            )
            .await;
            let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            let receiver = serve(console.clone(), vec![ok.into()]);
            let server = serve(rig.model.clone(), vec![send_call("once"), failure]);
            let mut turn = admit_visual(&rig, &uri);
            let bodies = server.await.unwrap();
            assert_eq!(receiver.await.unwrap()[0]["message"], "once");
            assert!(turn.sent_tool_reply());
            let field = if uri.starts_with("data:video/") {
                "video_url"
            } else {
                "image_url"
            };
            assert!(bodies
                .iter()
                .all(|b| b.to_string().contains(&uri) && b.to_string().contains(field)));
            let previous = &bodies[1];
            let mut sizes = vec![bodies[0].to_string().len(), previous.to_string().len()];
            if let Some(answer) = retry {
                let mut socket = tokio::select! {
                    connection = rig.model.accept() => connection.unwrap().0,
                    _ = ended(&mut turn) => panic!("{case}: no smaller retry"),
                    _ = console.accept() => panic!("{case}: repeated the send"),
                };
                let next = read_body(&mut socket).await;
                let encoded = next.to_string();
                sizes.push(encoded.len());
                assert!(sizes[2] < sizes[1]);
                assert!(!encoded.contains("data:image/") && !encoded.contains("data:video/"));
                assert!(encoded.contains("describe this"));
                assert_eq!(next["model"], "qwen4-max");
                assert_eq!(next["tools"], previous["tools"]);
                assert_eq!(next["max_tokens"], previous["max_tokens"]);
                let messages = next["messages"].as_array().unwrap();
                assert_eq!(messages.last().unwrap()["tool_call_id"], "once");
                assert_eq!(messages[messages.len() - 2]["tool_calls"][0]["id"], "once");
                socket.write_all(answer.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
            let result = tokio::select! {
                result = ended(&mut turn) => result,
                _ = rig.model.accept() => panic!("{case}: unexpected resubmission"),
                _ = console.accept() => panic!("{case}: repeated the send"),
            };
            let events = visual_events(&rig);
            let starts: Vec<_> = events
                .iter()
                .filter(|e| e["kind"] == "model_attempt_started")
                .map(|e| &e["payload"])
                .collect();
            assert_eq!(starts.len(), sizes.len());
            for (start, bytes) in starts.iter().zip(&sizes) {
                assert_eq!(start["requestBytes"], *bytes);
            }
            if starts.len() == 3 {
                assert!(
                    starts[2]["estimatedInputTokens"].as_u64().unwrap()
                        < starts[1]["estimatedInputTokens"].as_u64().unwrap()
                );
            }
            assert_eq!(events.last().unwrap()["payload"]["toolCalls"], 1);
            if expected == "success" {
                assert_eq!(result.unwrap(), "smaller");
            } else {
                assert!(
                    result.is_err(),
                    "{case}: untrusted visual response accepted"
                );
                assert_eq!(class(&result.unwrap_err()), expected, "{case}");
            }
        }
    }
}
