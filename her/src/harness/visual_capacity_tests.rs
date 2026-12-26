#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_keeps_completed_original_when_a_sibling_times_out() {
    let rig = rig("visual-deadline", json!({"model":"qwen4-max"}), None).await;
    let end = std::time::Instant::now() + Duration::from_secs(2);
    let crate::settings::VisualPolicy::Enabled(permission) =
        crate::settings::visual_input(&rig.context, "private:8808", end).unwrap()
    else {
        panic!("eligible primary")
    };
    let (_owner, cancel) = tokio::sync::watch::channel(false);
    let media = ["blocked.png", "ready.png"].map(|file| json!({"kind":"image","file":file}));
    let preparation = crate::media::visual::prepare(
        rig.context.clone(),
        &rig.cfg,
        media.into(),
        permission.into(),
        end,
        cancel,
        std::future::pending(),
    );
    tokio::pin!(preparation);
    let uri = visual_png();
    let gateway = async {
        let (mut fast, _) = rig.model.accept().await.unwrap();
        assert_eq!(read_body(&mut fast).await["file"], "ready.png");
        let body = json!({"status":"ok","data":{"base64":uri}}).to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        fast.write_all(reply.as_bytes()).await.unwrap();
        fast.shutdown().await.unwrap();
        let (mut slow, _) = rig.model.accept().await.unwrap();
        assert_eq!(read_body(&mut slow).await["file"], "blocked.png");
        slow
    };
    let mut blocked = tokio::select! {
        slow = gateway => slow,
        _ = &mut preparation => panic!("second gateway request never arrived"),
    };
    // Resume preparation only after the gateway sees the download time out.
    // Its permission poll and deadline are both ready on the same turn.
    let closed = tokio::time::timeout_at(end.into(), blocked.read(&mut [0]))
        .await
        .unwrap();
    assert_eq!(closed.unwrap(), 0);
    let batch = preparation.await.unwrap();
    let server = serve(rig.model.clone(), vec![text("ok")]);
    let mut turn = admit_visual_delivery(
        &rig,
        TurnDelivery {
            visuals: Some(batch),
            ..Default::default()
        },
    );
    assert_eq!(ended(&mut turn).await.unwrap(), "ok");
    let request = server.await.unwrap().pop().unwrap();
    let wire = request.to_string();
    assert!(wire.contains("describe this") && wire.contains("不可用"));
    assert!(wire.contains(&uri), "completed original lost on timeout");
}

// Only the body class uses the fixture URL. The actual POST is always loopback.
#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_applies_the_complete_inline_envelope() {
    const MIB: usize = 1024 * 1024;
    const WORKSPACE: &str = "https://llm-fixture.cn-beijing.maas.aliyuncs.com/v1/";
    for (endpoint, count, length, expected) in [
        (WORKSPACE, 1, 50 * MIB + 1, 0),
        (WORKSPACE, 1, 50 * MIB, 1),
        ("https://dashscope.aliyuncs.com/v1/", 1, 16 * MIB, 0),
        (
            "https://llm-fixture.cn-beijing.maas.aliyuncs.com.other.test",
            1,
            16 * MIB,
            0,
        ),
        ("https://trial.cn-beijing.maas.aliyuncs.com", 1, 16 * MIB, 0),
        (WORKSPACE, 251, 128, 250),
    ] {
        let rig = rig("visual-capacity", json!({"model":"qwen4-max"}), None).await;
        let crate::settings::VisualPolicy::Enabled(permission) = crate::settings::visual_input(
            &rig.context,
            "private:8808",
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap() else {
            panic!("eligible primary")
        };
        let mut data = String::from("data:image/png;base64,");
        data.extend(std::iter::repeat_n('A', length - data.len()));
        let batch =
            crate::media::visual::fixture_batch(permission, vec![data; count], Some(endpoint));
        let server = serve(rig.model.clone(), vec![text("ok")]);
        let mut turn = admit_visual_delivery(
            &rig,
            TurnDelivery {
                visuals: Some(batch),
                ..Default::default()
            },
        );
        let request = server.await.unwrap().pop().unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(90), turn.wait())
                .await
                .unwrap()
                .unwrap(),
            "ok"
        );
        let user = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "user")
            .unwrap();
        let parts = user["content"].as_array().unwrap();
        assert_eq!(
            parts.iter().filter(|p| p["type"] == "image_url").count(),
            expected,
            "{endpoint} {count} {length}"
        );
        if count == 251 {
            assert!(parts.iter().any(|p| p["text"] == "[图片2]"));
            assert!(parts.iter().all(|p| p["text"] != "[图片1]"));
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_fallback_and_sticky_backup_only_get_text() {
    let config = json!({"routes":[
        {"id":"a","model":"qwen4-max","reasoningEffort":"high"},
        {"id":"b","model":"qwen3.8-flash"}
    ]});
    for sticky in [false, true] {
        let rig = rig("visual-route", config.clone(), None).await;
        if sticky {
            let first = serve(rig.model.clone(), vec![status(503, ""), text("degraded")]);
            ended(&mut rig.admit("earlier")).await.unwrap();
            assert_eq!(
                models(&first.await.unwrap()),
                ["qwen4-max", "qwen3.8-flash"]
            );
        }
        let uri = visual_png();
        let mut responses = vec![text("fallback text")];
        if !sticky {
            responses.insert(0, status(503, ""))
        }
        let server = serve(rig.model.clone(), responses);
        assert_eq!(
            ended(&mut admit_visual(&rig, &uri)).await.unwrap(),
            "fallback text"
        );
        let requests = server.await.unwrap();
        if !sticky {
            assert_eq!(requests[0]["model"], "qwen4-max");
            assert_eq!(requests[0]["reasoning_effort"], "high");
            assert!(requests[0].to_string().contains(&uri));
        }
        let backup = requests.last().unwrap();
        assert_eq!(backup["model"], "qwen3.8-flash");
        assert!(!backup.to_string().contains(&uri));
        assert!(backup.to_string().contains("不可用"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_rechecks_scoped_aba_after_recording_the_attempt() {
    for setting in [
        "conversation.automaticVisualInput",
        "conversation.route",
        "harness.imageInput",
    ] {
        let cfg =
            json!({"routes":[{"id":"a","model":"qwen4-max"},{"id":"b","model":"qwen3.8-flash"}]});
        let rig = rig("visual-aba", cfg, None).await;
        let ctx = rig.context.clone();
        let mut cfg = rig.cfg.clone();
        AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
            if setting == "harness.imageInput" {
                cfg["harness"]["imageInput"] = json!(false);
                ctx.write_atomic(
                    RuntimeArea::Config,
                    "config.json",
                    cfg.to_string().as_bytes(),
                )
                .unwrap();
                return;
            }
            let value = if setting == "conversation.route" {
                json!("b")
            } else {
                json!(false)
            };
            crate::settings::apply_conversation(
                &ctx,
                "private:8808",
                setting,
                &value,
                "operator",
                "console",
            )
            .unwrap();
            crate::settings::reset_conversation(&ctx, "private:8808", setting, "operator").unwrap();
        })));
        let server = serve(rig.model.clone(), vec![text("text only")]);
        let uri = visual_png();
        assert_eq!(
            ended(&mut admit_visual(&rig, &uri)).await.unwrap(),
            "text only"
        );
        let request = server.await.unwrap().pop().unwrap();
        assert!(request.to_string().contains("describe this"));
        assert!(request.to_string().contains("不可用"));
        assert!(!request.to_string().contains(&uri));
        assert!(AFTER_ATTEMPT_RESERVED.take().is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_preserves_the_last_text_token_and_reserves_the_model_minimum() {
    for (model, slack) in [
        ("qwen4-max", 0u64),
        ("qwen4-max", 60),
        ("qwen3.8-flash", 60),
    ] {
        let config = json!({"routes":[{"id":"a","model":model}]});
        let control = rig("visual-baseline", config.clone(), None).await;
        let server = serve(control.model.clone(), vec![text("baseline")]);
        ended(&mut admit_visual_delivery(
            &control,
            TurnDelivery::default(),
        ))
        .await
        .unwrap();
        let baseline = server.await.unwrap().pop().unwrap();
        let attempts = visual_events(&control);
        let tokens = attempts
            .iter()
            .find(|e| e["kind"] == "model_attempt_started")
            .unwrap()["payload"]["estimatedInputTokens"]
            .as_u64()
            .unwrap();
        let mut capped = config;
        capped["routes"][0]["maxInputTokens"] = json!(tokens + slack);
        let test = rig("visual-exact", capped, None).await;
        let server = serve(test.model.clone(), vec![text("ok")]);
        let uri = visual_png();
        assert_eq!(ended(&mut admit_visual(&test, &uri)).await.unwrap(), "ok");
        let actual = server.await.unwrap().pop().unwrap();
        if slack == 0 {
            assert_eq!(actual["messages"], baseline["messages"]);
        }
        assert_eq!(actual.to_string().contains(&uri), model == "qwen3.8-flash");
    }
}
