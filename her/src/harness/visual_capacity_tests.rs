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

#[tokio::test(flavor = "current_thread")]
async fn visual_preparation_withdrawal_survives_restored_configuration() {
    let rig = rig("visual-withdraw", json!({"model":"qwen4-max"}), None).await;
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let crate::settings::VisualPolicy::Enabled(permission) =
        crate::settings::visual_input(&rig.context, "private:8808", end).unwrap()
    else {
        panic!("eligible primary")
    };
    let write = |cfg: &Value| {
        rig.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                cfg.to_string().as_bytes(),
            )
            .unwrap()
    };
    let mut denied = rig.cfg.clone();
    denied["harness"]["imageInput"] = json!(false);
    write(&denied);
    let (_owner, cancel) = tokio::sync::watch::channel(false);
    let batch = crate::media::visual::prepare(
        rig.context.clone(),
        &rig.cfg,
        vec![json!({"kind":"image","file":"blocked.png"})],
        permission.into(),
        end,
        cancel,
        std::future::pending(),
    )
    .await
    .unwrap();
    write(&rig.cfg);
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
    assert!(request.to_string().contains("部分图片或视频不可用"));
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_withdrawn_wait_leaves_the_same_file_available_to_unread() {
    use crate::media::visual::{wake, Batch};
    let rig = rig("visual-read-dedup", json!({"model":"qwen4-max"}), None).await;
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let (crate::settings::VisualPolicy::Enabled(permission), access) =
        crate::settings::visual_input_for(&rig.context, "private:8808", end, true, crate::settings::VisualRead::Preflight).unwrap()
    else {
        panic!("eligible primary")
    };
    let mut batch = Batch::new(permission.into(), Some(Arc::new(wake::Guard::new(access))));
    let file = json!({"kind":"image","file":"shared.png"});
    let unread = (file.clone(), wake::UNREAD);
    let wait = (file, wake::WAIT | wake::RECENT);
    // Both reads were admitted. Only the newer wait loses access before acquisition.
    let mut cfg = rig.cfg.clone();
    cfg["socialV2"]["tools"]["waitMessages"] = json!(false);
    rig.context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            cfg.to_string().as_bytes(),
        )
        .unwrap();
    let (_owner, cancel) = tokio::sync::watch::channel(false);
    let mut files = Vec::new();
    for media in [vec![unread.clone(), wait], vec![unread]] {
        tokio::select! {
            result = batch.append(
                rig.context.clone(), &rig.cfg, media, end, cancel.clone(), std::future::pending(),
            ) => result.unwrap(),
            _ = wake_model_request(&rig, &mut files) => panic!("unexpected model request"),
        }
    }
    assert_eq!(files, ["shared.png"]);
    assert_eq!(batch.items.len(), 1);
    assert_eq!(batch.items[0].index, 1);
    assert_eq!(batch.items[0].uri, visual_png());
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
        assert!(
            !actual.to_string().contains(&uri),
            "{model} minimum image cost"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_excludes_the_entire_escaped_history_url() {
    let mut estimates = Vec::new();
    for data in ["YQ==", &"历史\"\\\n".repeat(128)] {
        let rig = rig("visual-history", json!({"model":"qwen4-max"}), None).await;
        let server = serve(rig.model.clone(), vec![text("ok"), text("ok")]);
        let media = vec![json!({"type":"image","mediaType":"image/png","data":data})];
        ended(&mut rig.admit_with_media("previous", media))
            .await
            .unwrap();
        let uri = visual_png();
        ended(&mut admit_visual(&rig, &uri)).await.unwrap();
        let request = server.await.unwrap().pop().unwrap();
        let wire = request.to_string();
        assert!(wire.contains(&uri));
        assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|p| p["image_url"]["url"] == format!("data:image/png;base64,{data}"))));
        let events = visual_events(&rig);
        let start = &events
            .iter()
            .find(|e| e["kind"] == "model_attempt_started")
            .unwrap()["payload"];
        assert_eq!(start["requestBytes"], wire.len());
        estimates.push(start["estimatedInputTokens"].as_u64().unwrap());
    }
    assert_eq!(estimates[0], estimates[1]);
}

fn visual_video() -> String {
    format!(
        "data:video/mp4;base64,{}",
        include_str!("../../tests/fixtures/visual/sample.mp4.b64").trim()
    )
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_mixes_independent_video_slots_and_original_order() {
    let rig = rig("visual-video-count", json!({"model":"qwen4-max"}), None).await;
    let crate::settings::VisualPolicy::Enabled(permission) = crate::settings::visual_input(
        &rig.context,
        "private:8808",
        std::time::Instant::now() + Duration::from_secs(1),
    )
    .unwrap() else {
        panic!("eligible primary")
    };
    let video = visual_video();
    let mut originals = vec![video.clone(); 65];
    originals.insert(2, visual_png());
    let batch = crate::media::visual::fixture_batch(permission, originals, None);
    let server = serve(rig.model.clone(), vec![text("ok")]);
    ended(&mut admit_visual_delivery(
        &rig,
        TurnDelivery {
            visuals: Some(batch),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let request = server.await.unwrap().pop().unwrap();
    let parts = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(
        parts.iter().filter(|p| p["type"] == "video_url").count(),
        64
    );
    assert!(parts[1]["text"] == "[视频2]" && parts[2]["video_url"]["url"] == video);
    assert!(parts[3]["text"] == "[图片3]" && parts[4]["type"] == "image_url");
    assert!(parts[5]["text"] == "[视频4]" && parts[6]["video_url"]["url"] == video);
    assert!(parts.last().unwrap()["text"]
        .as_str()
        .unwrap()
        .contains("1"));
    let events = visual_events(&rig);
    let start = &events
        .iter()
        .find(|e| e["kind"] == "model_attempt_started")
        .unwrap()["payload"];
    assert_eq!(start["requestBytes"], request.to_string().len());
}

async fn video_peer(cfg: Value, endpoint: &'static str, sources: Vec<String>) -> (Value, u64) {
    let rig = rig("visual-video-edge", cfg, None).await;
    let crate::settings::VisualPolicy::Enabled(permission) = crate::settings::visual_input(
        &rig.context,
        "private:8808",
        std::time::Instant::now() + Duration::from_secs(1),
    )
    .unwrap() else {
        panic!("eligible primary")
    };
    let batch = crate::media::visual::fixture_batch(permission, sources, Some(endpoint));
    let server = serve(rig.model.clone(), vec![text("ok")]);
    let mut turn = admit_visual_delivery(
        &rig,
        TurnDelivery {
            visuals: Some(batch),
            ..Default::default()
        },
    );
    let request = server.await.unwrap().pop().unwrap();
    assert_eq!(turn.wait().await.unwrap(), "ok");
    let events = visual_events(&rig);
    let start = &events
        .iter()
        .find(|e| e["kind"] == "model_attempt_started")
        .unwrap()["payload"];
    assert_eq!(start["requestBytes"], request.to_string().len());
    (request, start["estimatedInputTokens"].as_u64().unwrap())
}

fn video_parts(body: &Value) -> Vec<&Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|p| p["type"] == "video_url")
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_preserves_exact_body_and_context_for_both_video_routes() {
    const MIB: usize = 1024 * 1024;
    for (model, endpoint, bytes, count) in [
        (
            "qwen3.8-flash",
            "https://dashscope.aliyuncs.com/v1/",
            16 * MIB,
            2,
        ),
        (
            "qwen4-max",
            "https://llm-test.cn-beijing.maas.aliyuncs.com/v1/",
            128 * MIB,
            14,
        ),
    ] {
        let cfg = json!({"routes":[{"id":"a","model":model}]});
        let (probe, tokens) = video_peer(cfg.clone(), endpoint, vec![visual_video(); count]).await;
        assert_eq!(video_parts(&probe).len(), count);
        let mut framing = probe.clone();
        for msg in framing["messages"].as_array_mut().unwrap() {
            for part in msg["content"].as_array_mut().into_iter().flatten() {
                if part["type"] == "video_url" {
                    part["video_url"]["url"] = json!("");
                }
            }
        }
        // A 64 × 48 three-second fixture gives three groups of 10 x 7 tiles.
        let serialized = framing.to_string();
        let ascii = serialized.bytes().filter(u8::is_ascii).count();
        let estimate = (ascii.div_ceil(4)
            + serialized.chars().filter(|c| !c.is_ascii()).count()
            + count * 212) as u64;
        assert_eq!(tokens, estimate + estimate.div_ceil(20));
        for reserve in [0, 1] {
            let mut capped = cfg.clone();
            capped["routes"][0]["maxInputTokens"] = json!(tokens - reserve);
            let (request, _) = video_peer(capped, endpoint, vec![visual_video(); count]).await;
            assert_eq!(video_parts(&request).len(), count - reserve as usize);
        }
        for excess in [0, 1] {
            let target = bytes + excess;
            let prefix = "data:video/mp4;base64,";
            let available = target - serialized.len() - count * prefix.len();
            // The canonical ASF prefix is five characters longer than MP4.
            // FLV adds two. Mix prefixes for exact one-byte body boundaries.
            let extra = available % 4;
            let mut uris = vec![prefix.to_owned(); count];
            if !extra.is_multiple_of(2) {
                uris[0] = "data:video/x-ms-wmv;base64,".into();
            }
            if extra >= 2 {
                uris[1] = "data:video/x-flv;base64,".into();
            }
            let blocks =
                (target - serialized.len() - uris.iter().map(String::len).sum::<usize>()) / 4;
            for (i, uri) in uris.iter_mut().enumerate() {
                let chars = 4 * (blocks / count + usize::from(i < blocks % count));
                assert!(chars < 10_000_000);
                uri.extend(std::iter::repeat_n('A', chars));
            }
            let (request, _) = video_peer(cfg.clone(), endpoint, uris).await;
            assert_eq!(video_parts(&request).len(), count - excess);
            if excess == 0 {
                assert_eq!(request.to_string().len(), bytes);
            } else {
                let parts = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "user")
                    .unwrap()["content"]
                    .as_array()
                    .unwrap();
                assert!(parts[1]["text"] == "[视频2]");
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_bounds_provider_resizing_of_long_videos() {
    // The 2000 sampled frames form 1000 temporal groups. In square video
    // Flash's 640 Ki-pixel per-frame default gives 26 x 26 input tiles.
    // Max's total of 256 Mi-pixels gives 17 x 17 per group.
    for (model, tiles) in [("qwen3.8-flash", 26u64), ("qwen4-max", 17)] {
        let rig = rig(
            "visual-video-long",
            json!({"routes":[{"id":"a","model":model}],"contextTokens":{"a":1_000_000}}),
            None,
        )
        .await;
        let crate::settings::VisualPolicy::Enabled(permission) = crate::settings::visual_input(
            &rig.context,
            "private:8808",
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap() else {
            panic!("eligible primary")
        };
        let mut batch = crate::media::visual::fixture(permission, visual_video());
        let item = &mut Arc::get_mut(&mut batch).unwrap().items[0];
        item.width = 1024;
        item.height = 1024;
        item.kind = crate::media::visual::Kind::Video {
            duration_ms: 7_200_000,
            frames: 14_400,
        };
        let server = serve(rig.model.clone(), vec![text("ok")]);
        ended(&mut admit_visual_delivery(
            &rig,
            TurnDelivery {
                visuals: Some(batch),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
        let mut body = server.await.unwrap().pop().unwrap();
        assert_eq!(video_parts(&body).len(), 1);
        for msg in body["messages"].as_array_mut().unwrap() {
            for part in msg["content"].as_array_mut().into_iter().flatten() {
                if part["type"] == "video_url" {
                    part["video_url"]["url"] = json!("");
                }
            }
        }
        let framing = body.to_string();
        let input = framing.bytes().filter(u8::is_ascii).count().div_ceil(4) as u64
            + framing.chars().filter(|c| !c.is_ascii()).count() as u64
            + 1000 * tiles * tiles
            + 2;
        let events = visual_events(&rig);
        let tokens = &events
            .iter()
            .find(|e| e["kind"] == "model_attempt_started")
            .unwrap()["payload"]["estimatedInputTokens"];
        assert_eq!(*tokens, input + input.div_ceil(20), "{model}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_video_rechecks_cancellation_and_endpoint_before_length_retry() {
    for cancel in [false, true] {
        let mut rig = rig("visual-video-withdraw", json!({"model":"qwen4-max"}), None).await;
        let uri = visual_video();
        let mut turn = admit_visual(&rig, &uri);
        let (mut socket, _) = rig.model.accept().await.unwrap();
        let request = read_body(&mut socket).await;
        assert!(video_parts(&request)
            .iter()
            .any(|p| p["video_url"]["url"] == uri));
        if cancel {
            turn.cancel.send_replace(true);
        } else {
            rig.cfg["harness"]["apiBaseUrl"] = json!(format!(
                "http://{}/different/v1/",
                rig.model.local_addr().unwrap()
            ));
            rig.context
                .write_atomic(
                    RuntimeArea::Config,
                    "config.json",
                    rig.cfg.to_string().as_bytes(),
                )
                .unwrap();
            socket
                .write_all(status_with_code(413, "", Some("context_length_exceeded")).as_bytes())
                .await
                .unwrap();
        }
        drop(socket);
        tokio::select! {
            result=ended(&mut turn)=> assert!(result.is_err()),
            _ = rig.model.accept()=>panic!("withdrawn video request retried"),
        }
        let events = visual_events(&rig);
        assert!(!json!(events).to_string().contains(&uri[32..112]));
    }
}

fn visual_wake(rig: &Rig, receipt: &str) -> crate::turn_engine::TurnRequest {
    use crate::media::visual::{wake, Intake};
    use crate::turn_engine::{TurnControl, TurnPayload};
    let key = "private:8808";
    let ctx = &rig.context;
    let mut cfg = rig.cfg.clone();
    cfg["allow"] = json!({"private":[8808]});
    ctx.write_atomic(
        RuntimeArea::Config,
        "config.json",
        cfg.to_string().as_bytes(),
    )
    .unwrap();
    ctx.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"mimic"}"#)
        .unwrap();
    let token = crate::social_state::ensure_or_rotate(ctx, key, false).unwrap();
    let (admission, epoch) =
        crate::social_state::capture_admission_with_epoch(ctx, key, true).unwrap();
    let intake = Intake::capture(ctx, &cfg, key, receipt.into(), &admission.mode, true);
    let event = crate::Event {
        admission_key: Some(receipt.into()),
        message: json!([{"type":"image","data":{"file":"screen.png"}}, {"type":"image","data":{"file":format!("{receipt}.png")}}]),
        ..Default::default()
    };
    let grant = wake::Grant::bind(&intake, &event, key, &admission, epoch).unwrap();
    let row = json!({"userId":"8808","sender":"Elm","text":format!("inspect {receipt}"),"time":1,"isSelf":false,
            "hasMedia":true,"media":[{"kind":"image","file":"screen.png"},{"kind":"image","file":format!("{receipt}.png")}]});
    let seq = crate::social_state::record_reserved2_incoming(ctx, &cfg, key, receipt, row).unwrap();
    let state = ctx.read_social_state().unwrap();
    let mut inbox = wake::Inbox::default();
    inbox.admit(grant, &state["conversations"][key], receipt, seq, 1, &token);
    let control = TurnControl::default_harness();
    control.receive_wake_visuals(inbox);
    crate::turn_engine::TurnRequest {
        key: key.into(),
        reason: "private".into(),
        inbound: vec![],
        prompt_refs: vec![],
        cfg,
        control,
        payload: TurnPayload::Reserved2 {
            harness_prompt: "fixture".into(),
            self_identity: None,
            dispatch_token: Some(token),
            dispatch_deadline: Some(crate::turn_ledger::now_ms() + 60_000),
            dispatch_wake: None,
            retries_remaining: Some(false),
        },
    }
}

async fn run_visual_wake(rig: &Rig, request: crate::turn_engine::TurnRequest) {
    let result = crate::turn_engine::TurnEngine::new(&rig.context, &request.cfg, true)
        .unwrap()
        .with_preview_wake_snapshot()
        .run(request)
        .await;
    assert!(result.is_completed(), "{result:?}");
}

// This fixture shares its listener with OneBot. Answer independent owner alerts
// while recording precisely which media a Wake requests.
async fn wake_model_request(rig: &Rig, files: &mut Vec<Value>) -> (tokio::net::TcpStream, Value) {
    wake_model_with(rig, files, |_| visual_png()).await
}

async fn wake_model_with(
    rig: &Rig,
    files: &mut Vec<Value>,
    source: impl Fn(&str) -> String,
) -> (tokio::net::TcpStream, Value) {
    loop {
        let (mut socket, _) = rig.model.accept().await.unwrap();
        let request = read_body(&mut socket).await;
        if request["model"].is_string() {
            return (socket, request);
        }
        let data = if request["file"].is_string() {
            files.push(request["file"].clone());
            json!({"base64":source(request["file"].as_str().unwrap())})
        } else {
            json!({"message_id":1})
        };
        let body = json!({"status":"ok","retcode":0,"data":data}).to_string();
        let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        socket.write_all(reply.as_bytes()).await.unwrap();
    }
}

fn wake_lookup(id: &str) -> String {
    let args = json!({"key":"private:8808","token":"","query":"weather"});
    wake_tool(id, "memory_search", args)
}

fn wake_tool(id: &str, name: &str, args: Value) -> String {
    let call = json!({"index":0,"id":id,"type":"function",
        "function":{"name":name,"arguments":args.to_string()}});
    sse(&[
        json!({"id":"test","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[call]},"finish_reason":null}]}),
        stop("tool_calls"),
    ])
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_on_reminder_keeps_the_only_briefing_and_the_fitting_image() {
    reminder_read(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_on_reminder_trims_the_oversized_image_under_shared_pressure() {
    reminder_read(true).await;
}

async fn reminder_read(shared_pressure: bool) {
    use crate::media::visual::{available_encoded, reserve_encoded, wake, Intake};
    let mut rig = rig(
        "reminder-read",
        json!({"model":"qwen4-max","contextTokens":{"qwen4-max":36_000}}),
        None,
    )
    .await;
    let poster = large_screen(0, 4096, 4096);
    let history = "山".repeat(14_000);
    let mut seed = visual_wake(&rig, "screen");
    if let crate::turn_engine::TurnPayload::Reserved2 { harness_prompt, .. } = &mut seed.payload {
        *harness_prompt = "【你的身份】Oriole".into();
    }
    let (port, server) = crate::console::tests::start_bounded_http_fixture(rig.context.clone());
    rig.context = rig.context.clone().with_console_port(port);
    let mut reminder = visual_wake(&rig, "pending");
    reminder.reason = "wakeReminder".into();
    let channel = reminder.control.wake_visuals.clone();
    let cfg = reminder.cfg.clone();
    let key = reminder.key.clone();
    let turns = async {
        run_visual_wake(&rig, seed).await;
        run_visual_wake(&rig, reminder).await;
    };
    let peer = async {
        let mut files = Vec::new();
        let (mut first, _) = wake_model_request(&rig, &mut files).await;
        first.write_all(text(&history).as_bytes()).await.unwrap();
        let (mut next, opening) = wake_model_request(&rig, &mut files).await;
        files.clear();
        // Both originals can be retained. Sending the poster would require
        // evicting the smaller original before fitting the final request.
        let _busy = shared_pressure
            .then(|| reserve_encoded(available_encoded() - 2 * poster.len()).unwrap());
        let ctx = &rig.context;
        let (admission, epoch) =
            crate::social_state::capture_admission_with_epoch(ctx, &key, true).unwrap();
        let intake = Intake::capture(ctx, &cfg, &key, "new".into(), &admission.mode, true);
        let event = crate::Event {
            admission_key: Some("new".into()),
            message: json!([{"type":"image","data":{"file":"small.png"}},{"type":"image","data":{"file":"poster.png"}}]),
            ..Default::default()
        };
        let grant = wake::Grant::bind(&intake, &event, &key, &admission, epoch).unwrap();
        let row = json!({"userId":"8808","sender":"Elm","text":"new pictures","time":3,"isSelf":false,
            "hasMedia":true,"media":[{"kind":"image","file":"small.png"},{"kind":"image","file":"poster.png"}]});
        let seq = crate::social_state::record_mimic_incoming_admitted(
            ctx,
            &cfg,
            &admission.mode,
            Some(&admission),
            &key,
            "new",
            row,
            None,
            |row, generation| channel.publish(grant, row, generation),
        )
        .unwrap()
        .unwrap();
        let read = wake_tool(
            "read",
            "qq_get_unread_messages",
            json!({"key":key,"token":"","afterSeq":seq-1}),
        );
        next.write_all(read.as_bytes()).await.unwrap();
        let (mut last, body) = wake_model_with(&rig, &mut files, |name| {
            if name == "poster.png" {
                poster.clone()
            } else {
                visual_png()
            }
        })
        .await;
        last.write_all(text("[SILENT]").as_bytes()).await.unwrap();
        files.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        assert_eq!(files, ["poster.png", "small.png"]);
        (opening, body)
    };
    let (_, (opening, body)) =
        tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(turns, peer) })
            .await
            .unwrap();
    server.join().unwrap().unwrap();
    let baseline = opening["messages"].as_array().unwrap();
    assert!(opening.to_string().contains("【简报 revision="));
    assert!(opening.to_string().contains("【你的身份】Oriole"));
    assert!(opening.to_string().contains(&history));
    let messages = body["messages"].as_array().unwrap();
    assert!(
        messages.starts_with(baseline),
        "reminder lost its Replay base after the read"
    );
    assert_eq!(messages[baseline.len() + 1]["tool_call_id"], "read");
    assert_eq!(
        messages[baseline.len() + 2]["content"][0]["text"],
        "[seq=3 图片1]"
    );
    let wire = body.to_string();
    assert!(wire.contains(&visual_png()));
    assert!(!wire.contains(&poster));
    assert!(wire.contains("seq=3 附件2"));
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_keeps_the_delta_base_then_refits_the_same_row_on_full_reconstruction() {
    let rig = rig(
        "wake-refit",
        json!({"model":"qwen4-max","contextTokens":{"qwen4-max":36_000}}),
        None,
    )
    .await;
    let screen = visual_png();
    // A uniform canvas compresses well but still costs over 16k visual tokens.
    let poster = large_screen(0, 4096, 4096);
    let history = "山".repeat(14_000);
    let turns = async {
        for receipt in ["screen", "poster"] {
            run_visual_wake(&rig, visual_wake(&rig, receipt)).await;
        }
    };
    let peer = async {
        let mut files = Vec::new();
        let (mut seed, first) = wake_model_request(&rig, &mut files).await;
        assert!(first.to_string().contains("【简报 revision="));
        seed.write_all(text(&history).as_bytes()).await.unwrap();
        files.clear();

        let (mut next, delta) = wake_model_with(&rig, &mut files, |name| {
            if name == "poster.png" {
                poster.clone()
            } else {
                screen.clone()
            }
        })
        .await;
        let mut cfg = rig.context.load_config_document().unwrap();
        cfg["harness"]["historyShare"] = json!(0.1);
        rig.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                cfg.to_string().as_bytes(),
            )
            .unwrap();
        next.write_all(wake_lookup("refit").as_bytes())
            .await
            .unwrap();
        let (mut last, full) = wake_model_request(&rig, &mut files).await;
        last.write_all(text("[SILENT]").as_bytes()).await.unwrap();
        files.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        assert_eq!(files, ["poster.png", "screen.png"]);
        (delta, full)
    };
    let (_, (delta, full)) =
        tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(turns, peer) })
            .await
            .unwrap();
    let messages = delta["messages"].as_array().unwrap();
    let user = messages.len() - 1;
    assert!(messages[..user].iter().any(|m| m["role"] == "user"
        && m["content"]
            .as_str()
            .is_some_and(|s| s.contains("【简报 revision="))));
    assert!(messages[user - 1]["content"] == history);
    let rebuilt = full["messages"].as_array().unwrap();
    let current = rebuilt.len() - 3;
    assert!(!full.to_string().contains(&history));
    assert_eq!(rebuilt[current + 1]["tool_calls"][0]["id"], "refit");
    assert_eq!(rebuilt[current + 2]["tool_call_id"], "refit");
    for (message, heading) in [
        (&messages[user], "【唤醒增量】"),
        (&rebuilt[current], "【简报 revision="),
    ] {
        assert_eq!(message["role"], "user");
        let parts = message["content"].as_array().unwrap();
        let body = parts[0]["text"].as_str().unwrap();
        assert!(body.contains(heading));
        let (_, packet, _) = crate::model_view::snapshot_packet(body).unwrap();
        let row = packet["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(row["seq"], 2);
        assert_eq!(row["text"], "inspect poster");
        assert_eq!(parts[1]["text"], "[seq=2 图片1]");
        assert!(parts[2]["image_url"]["url"] == screen);
    }
    assert_eq!(delta.to_string().matches(&screen).count(), 1);
    assert_eq!(full.to_string().matches(&screen).count(), 1);
    assert!(!delta.to_string().contains(&poster));
    assert!(delta.to_string().contains("seq=2 附件2"));
    let parts = &rebuilt[current]["content"];
    assert_eq!(parts[3]["text"], "[seq=2 图片2]");
    assert!(parts[4]["image_url"]["url"] == poster);
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_withdrawal_survives_restored_configuration() {
    use crate::upstream_capture::test_support::{arm, settled};
    let mut revived = vec![];
    for wake_only in [true, false] {
        let rig = rig("wake-restore", json!({"model":"qwen4-max"}), None).await;
        arm(&rig.context, "harness");
        let peer = async {
            let path = rig.root.join("config/config.json");
            let mut files = Vec::new();
            let (mut initial, first) = wake_model_request(&rig, &mut files).await;
            let original = std::fs::read(&path).unwrap();
            let mut denied: Value = serde_json::from_slice(&original).unwrap();
            if wake_only {
                denied["socialV2"]["context"]["inlineWakeMessages"] = json!(false);
                let path = path.clone();
                AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
                    std::fs::write(path, denied.to_string()).unwrap()
                })));
            } else {
                denied["harness"]["imageInput"] = json!(false);
                std::fs::write(&path, denied.to_string()).unwrap();
            }
            initial
                .write_all(wake_lookup("lookup-1").as_bytes())
                .await
                .unwrap();
            let (mut next, second) = wake_model_request(&rig, &mut files).await;
            std::fs::write(&path, &original).unwrap();
            next.write_all(wake_lookup("lookup-2").as_bytes())
                .await
                .unwrap();
            let (mut final_request, third) = wake_model_request(&rig, &mut files).await;
            final_request
                .write_all(text("[SILENT]").as_bytes())
                .await
                .unwrap();
            assert_eq!(files, ["screen.png"]);
            [first, second, third]
        };
        let (_, requests) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(run_visual_wake(&rig, visual_wake(&rig, "screen")), peer)
        })
        .await
        .unwrap();
        let uri = visual_png();
        assert!(requests[0].to_string().contains(&uri));
        assert!(!requests[1].to_string().contains(&uri));
        assert!(requests[2].to_string().contains("lookup-2"));
        if requests[2].to_string().contains(&uri) {
            revived.push(if wake_only {
                "inlineWakeMessages"
            } else {
                "imageInput"
            });
        }
        assert!(settled(&rig.context).is_none());
    }
    assert!(
        revived.is_empty(),
        "revived withdrawn visual grants: {revived:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_without_snapshot_releases_only_the_opening_receipts() {
    unused_opening_receipts(UnusedOpening::Reminder).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_disabled_before_binding_releases_the_opening_receipts() {
    unused_opening_receipts(UnusedOpening::DisabledBeforeBinding).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_disabled_after_binding_releases_the_opening_receipts() {
    unused_opening_receipts(UnusedOpening::DisabledAfterBinding).await;
}

enum UnusedOpening {
    Reminder,
    DisabledBeforeBinding,
    DisabledAfterBinding,
}

async fn unused_opening_receipts(case: UnusedOpening) {
    use crate::media::visual::{available_encoded, wake, Intake};
    let rig = rig("wake-reminder", json!({"model":"qwen4-max"}), None).await;
    let free = available_encoded();
    let mut request = visual_wake(&rig, "screen");
    let opening = available_encoded();
    assert!(opening < free);

    // A new arrival during admission belongs to a later read, even on a reminder.
    let key = &request.key;
    let ctx = &rig.context;
    let (admission, epoch) =
        crate::social_state::capture_admission_with_epoch(ctx, key, true).unwrap();
    let intake = Intake::capture(ctx, &request.cfg, key, "new".into(), &admission.mode, true);
    let event = crate::Event {
        admission_key: Some("new".into()),
        message: json!([{"type":"image","data":{"file":"later.png"}}]),
        ..Default::default()
    };
    let channel = request.control.wake_visuals.clone();
    let grant = wake::Grant::bind(&intake, &event, key, &admission, epoch).unwrap();
    let seq = crate::social_state::record_mimic_incoming_admitted(
        ctx,
        &request.cfg,
        &admission.mode,
        Some(&admission),
        key,
        "new",
        json!({"userId":"8808","sender":"Elm","text":"later","time":2,"isSelf":false}),
        None,
        |row, generation| channel.publish(grant, row, generation),
    )
    .unwrap()
    .unwrap();
    assert!(available_encoded() < opening);
    let mut disabled = request.cfg.clone();
    disabled["harness"]["imageInput"] = json!(false);
    let config = disabled.to_string();
    let context = ctx.clone();
    let disable = move || {
        context
            .write_atomic(RuntimeArea::Config, "config.json", config.as_bytes())
            .unwrap();
    };
    match case {
        UnusedOpening::Reminder => request.reason = "wakeReminder".into(),
        UnusedOpening::DisabledBeforeBinding => {
            request.cfg = disabled;
            disable();
        }
        UnusedOpening::DisabledAfterBinding => AFTER_STORE_ADMIT.set(Some(Box::new(disable))),
    }
    let peer = async {
        let mut files = Vec::new();
        let (mut socket, body) = wake_model_request(&rig, &mut files).await;
        assert!(files.is_empty() && !body.to_string().contains("image_url"));
        assert!(channel.take(seq).is_some(), "lost the new arrival");
        assert_eq!(
            available_encoded(),
            free,
            "retained unused opening descriptors"
        );
        socket.write_all(text("[SILENT]").as_bytes()).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run_visual_wake(&rig, request), peer)
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_sticky_backup_skips_media_acquisition() {
    use crate::media::visual::available_encoded;
    use crate::upstream_capture::test_support::{arm, settled};
    let rig = rig(
        "wake-sticky",
        json!({"routes":[
            {"id":"a","model":"qwen4-max"}, {"id":"b","model":"qwen3.8-flash"}
        ]}),
        None,
    )
    .await;
    let first = serve(rig.model.clone(), vec![status(503, ""), text("degraded")]);
    ended(&mut rig.admit("earlier")).await.unwrap();
    assert_eq!(
        models(&first.await.unwrap()),
        ["qwen4-max", "qwen3.8-flash"]
    );
    arm(&rig.context, "harness");
    let free = available_encoded();
    let turn = visual_wake(&rig, "screen");
    assert!(available_encoded() < free);
    let peer = async {
        let mut files = Vec::new();
        let (mut socket, request) = wake_model_request(&rig, &mut files).await;
        assert_eq!(
            available_encoded(),
            free,
            "backup retained opening descriptors"
        );
        socket.write_all(text("[SILENT]").as_bytes()).await.unwrap();
        assert_eq!(request["model"], "qwen3.8-flash");
        assert!(request.to_string().contains("inspect screen"));
        assert!(!request.to_string().contains("image_url"));
        files
    };
    let (_, files) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run_visual_wake(&rig, turn), peer)
    })
    .await
    .unwrap();
    assert!(files.is_empty(), "sticky backup fetched {files:?}");
    assert!(settled(&rig.context).is_some());
}

#[tokio::test(flavor = "current_thread")]
async fn visual_wake_allows_for_duplicate_sources_in_omission_labels() {
    let rig = rig("wake-duplicate", json!({"model":"qwen4-max"}), None).await;
    let peer = async {
        let mut files = Vec::new();
        let (mut socket, request) = wake_model_request(&rig, &mut files).await;
        socket.write_all(text("[SILENT]").as_bytes()).await.unwrap();
        assert_eq!(files, ["screen.png"]);
        request.to_string()
    };
    let (_, wake) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run_visual_wake(&rig, visual_wake(&rig, "screen")), peer)
    })
    .await
    .unwrap();
    assert!(wake.contains("[seq=1 图片2]") && wake.contains(&visual_png()));
    assert!(
        wake.contains("seq=1 附件1重复、不可用或超出请求限制"),
        "omission reason excludes duplicates"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn visual_capacity_counts_animated_pictures_as_videos_and_charges_raw_source_bytes() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let gif = crate::media_normalize::fixtures::gif(2, 16, 16);
    let still = crate::media_normalize::fixtures::still(image::ImageFormat::Png, 768, 512, false);
    let exact = gif.len() + still.len();
    assert!(exact > 262_144); // above the operator setting's minimum
    for short in [1, 0] {
        let mut rig = rig("visual-motion-count", json!({"model":"qwen4-max"}), None).await;
        rig.cfg["socialV2"]["media"]["maxBytes"] = json!(exact - short);
        rig.context
            .write_atomic(
                RuntimeArea::Config,
                "config.json",
                rig.cfg.to_string().as_bytes(),
            )
            .unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(30);
        let crate::settings::VisualPolicy::Enabled(permission) =
            crate::settings::visual_input(&rig.context, "private:8808", end).unwrap()
        else {
            panic!("eligible primary")
        };
        // Acquire the GIF first. Only its original length should reduce the
        // available download bytes for the older PNG.
        let media = vec![
            json!({"kind":"image","file":"still","file_size":still.len()}),
            json!({"kind":"image","file":"motion","file_size":gif.len()}),
        ];
        let (_owner, cancel) = tokio::sync::watch::channel(false);
        let prepare = crate::media::visual::prepare(
            rig.context.clone(),
            &rig.cfg,
            media,
            permission.into(),
            end,
            cancel,
            std::future::pending(),
        );
        let mut fetched = Vec::new();
        let gateway = async {
            loop {
                let (mut socket, _) = rig.model.accept().await.unwrap();
                let req = read_body(&mut socket).await;
                let file = req["file"].as_str().unwrap();
                fetched.push(file.to_owned());
                let data = match file {
                    "motion" => STANDARD.encode(&gif),
                    "still" => STANDARD.encode(&still),
                    _ => panic!("unexpected image request"),
                };
                let body = json!({"status":"ok","data":{"base64":data}}).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        };
        let batch = tokio::select! {batch=prepare=>batch.unwrap(), _=gateway=>unreachable!()};
        assert_eq!(fetched, &["motion", "still"][..2 - short]);
        let server = serve(rig.model.clone(), vec![text("ok")]);
        ended(&mut admit_visual_delivery(
            &rig,
            TurnDelivery {
                visuals: Some(batch),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
        let request = server.await.unwrap().pop().unwrap();
        let videos = video_parts(&request);
        assert_eq!(videos.len(), 1, "motion has independent slots");
        let avi = videos[0]["video_url"]["url"].as_str().unwrap();
        assert!(avi.starts_with("data:video/x-msvideo;base64,"));
        let wire = request.to_string();
        assert_eq!(wire.matches("data:image/png;base64,").count(), 1 - short);
        assert_eq!(wire.contains("不可用"), short == 1);
        if short == 1 {
            continue;
        }
        // Replay the captured conversion at the request boundary without
        // racing hundreds of serial gateway calls against the turn deadline.
        let cfg = json!({"model":"qwen4-max"});
        let mut pictures = vec![visual_png(); 250];
        pictures.insert(0, avi.to_owned());
        let (request, _) = video_peer(cfg.clone(), "http://127.0.0.1/", pictures).await;
        assert_eq!(video_parts(&request).len(), 1);
        let wire = request.to_string();
        assert_eq!(wire.matches("data:image/png;base64,").count(), 250);
        assert!(wire.contains("[视频1]"));

        let mut motions = vec![avi.to_owned(); 65];
        motions.insert(0, visual_png());
        let (request, _) = video_peer(cfg, "http://127.0.0.1/", motions).await;
        assert_eq!(video_parts(&request).len(), 64);
        let wire = request.to_string();
        assert_eq!(wire.matches("data:image/png;base64,").count(), 1);
        assert!(wire.contains("[图片1]") && !wire.contains("[视频2]") && wire.contains("[视频3]"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_keeps_group_ranking_and_follows_the_complete_tool_group() {
    group_read(GroupRead::Arrive).await;
    group_read(GroupRead::Correct).await;
}

#[derive(Clone, Copy, PartialEq)]
enum GroupRead {
    Arrive,
    CancelUrgent,
    Correct,
    Pressure,
    Reclaim,
    TooLarge,
    DisableInline,
    LaterMask,
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_cancels_before_submission_while_urgent_proof_is_stalled() {
    group_read(GroupRead::CancelUrgent).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_remains_independent_of_late_inline_wake_changes() {
    group_read(GroupRead::DisableInline).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_rechecks_newly_masked_source_after_reservation() {
    group_read(GroupRead::LaterMask).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_displaces_an_earlier_original_but_rejects_its_wrapped_echo() {
    group_read(GroupRead::Pressure).await;
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_reclaims_only_the_space_left_after_protecting_prior_echoes() {
    group_read(GroupRead::TooLarge).await;
    group_read(GroupRead::Reclaim).await;
}

fn large_screen(mut seed: u32, width: u32, height: u32) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use image::{
        codecs::png::{CompressionType, FilterType, PngEncoder},
        ImageEncoder,
    };
    let mut pixels = vec![0u8; (width * height * 3) as usize];
    for bytes in pixels.as_chunks_mut::<4>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        bytes.copy_from_slice(&seed.to_le_bytes());
    }
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter)
        .write_image(&pixels, width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

async fn group_read(case: GroupRead) {
    let during_admission = case == GroupRead::Correct;
    const MIB: usize = 1024 * 1024;
    let (load, old, new) = match case {
        GroupRead::Pressure => {
            let old = large_screen(42, 1600, 1400);
            let new = large_screen(41, 1600, 1400);
            assert!([&old, &new]
                .iter()
                .all(|s| (8 * MIB..9 * MIB).contains(&s.len())));
            (226, Some(old), new)
        }
        GroupRead::Reclaim | GroupRead::TooLarge => {
            let old = large_screen(42, 1024, 1024);
            let new = large_screen(41, 1536, 2200);
            // Both originals fit in memory but exceed the body limit. Two
            // large copies fit in 26 MiB only without the old block hashes.
            assert!(old.len() + new.len() > 16 * MIB);
            assert!(old.len() + 2 * new.len() > 29 * MIB);
            assert!(2 * new.len() < 26 * MIB);
            let hashes = old.split_once(',').unwrap().1.len() / 64 * 8;
            assert!(2 * new.len() + hashes > 26 * MIB);
            (
                if case == GroupRead::Reclaim { 227 } else { 230 },
                Some(old),
                new,
            )
        }
        _ => (0, None, visual_png()),
    };
    let pressure = old.is_some();
    let _concurrent = pressure.then(|| crate::media::visual::fixture_load(load));
    let original = |name: &str| {
        if name == "first.png" {
            old.clone().unwrap()
        } else {
            new.clone()
        }
    };

    use crate::media::visual::{wake, Intake};
    use crate::turn_engine::{TurnControl, TurnEngine, TurnPayload};
    let mut rig = rig("visual-read", json!({"model":"qwen4-max"}), None).await;
    let key = "group:401";
    rig.cfg["allow"] = json!({"groups":[401]});
    rig.cfg["rollout"] = json!({"rustGroups":[key]});
    rig.context
        .write_atomic(
            RuntimeArea::Config,
            "config.json",
            rig.cfg.to_string().as_bytes(),
        )
        .unwrap();
    rig.context
        .write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"mimic"}"#)
        .unwrap();
    let (port, server, proof_peer) = if case == GroupRead::CancelUrgent {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        (listener.local_addr().unwrap().port(), None, Some(listener))
    } else {
        let (port, server) = crate::console::tests::start_bounded_http_fixture(rig.context.clone());
        (port, Some(server), None)
    };
    rig.context = rig.context.clone().with_console_port(port);
    let ctx = &rig.context;
    let token = crate::social_state::ensure_or_rotate(ctx, key, false).unwrap();
    let store = crate::memory::open_store(ctx, &rig.cfg).unwrap();
    let control = TurnControl::default_harness();
    for id in [41, 42] {
        store
            .correct_card_line(
                &id.to_string(),
                key,
                None,
                &format!("orchard {id}"),
                Some("owner:console"),
            )
            .unwrap();
        let mut row =
            json!({"userId":id.to_string(),"sender":"Elm","text":"tea","time":id,"isSelf":false});
        let receipt = format!("item-{id}");
        let grant = if pressure && id == 42 {
            let (admission, epoch) =
                crate::social_state::capture_admission_with_epoch(ctx, key, true).unwrap();
            let intake =
                Intake::capture(ctx, &rig.cfg, key, receipt.clone(), &admission.mode, true);
            let event = crate::Event {
                admission_key: Some(receipt.clone()),
                message: json!([{"type":"image","data":{"file":"first.png"}}]),
                ..Default::default()
            };
            row["media"] = json!([{"kind":"image","file":"first.png"}]);
            row["hasMedia"] = json!(true);
            wake::Grant::bind(&intake, &event, key, &admission, epoch)
        } else {
            None
        };
        let seq = crate::social_state::record_reserved2_incoming(ctx, &rig.cfg, key, &receipt, row)
            .unwrap();
        if let Some(grant) = grant {
            let mut inbox = wake::Inbox::default();
            inbox.admit(
                grant,
                &ctx.read_social_state().unwrap()["conversations"][key],
                &receipt,
                seq,
                id,
                &token,
            );
            control.receive_wake_visuals(inbox);
        }
    }
    let engine = TurnEngine::new(ctx, &rig.cfg, true)
        .unwrap()
        .with_preview_wake_snapshot();
    let turn = engine.run(crate::turn_engine::TurnRequest {
        key: key.into(),
        reason: "at".into(),
        inbound: vec![],
        prompt_refs: vec![],
        cfg: rig.cfg.clone(),
        control: control.clone(),
        payload: TurnPayload::Reserved2 {
            harness_prompt: "fixture".into(),
            self_identity: None,
            dispatch_token: Some(token.clone()),
            dispatch_deadline: Some(crate::turn_ledger::now_ms() + 60_000),
            dispatch_wake: None,
            retries_remaining: Some(false),
        },
    });
    let incoming = ctx.clone();
    let cfg = rig.cfg.clone();
    let cancel = control.clone();
    let arrival = move || {
        let (admission, epoch) =
            crate::social_state::capture_admission_with_epoch(&incoming, key, true).unwrap();
        let intake = Intake::capture(&incoming, &cfg, key, "screen".into(), &admission.mode, true);
        let event = crate::Event {
            admission_key: Some("screen".into()),
            message: json!([{"type":"image","data":{"file":"view.png"}},{"type":"image","data":{"file":"view.png"}}]),
            ..Default::default()
        };
        let grant = wake::Grant::bind(&intake, &event, key, &admission, epoch).unwrap();
        let mut row = json!({"userId":"41","sender":"Elm","text":"new picture","time":43,"isSelf":false,
            "hasMedia":true,"media":[{"kind":"image","file":"view.png"},{"kind":"image","file":"view.png"}]});
        if case == GroupRead::CancelUrgent {
            row["atSelf"] = json!(true);
        }
        let seq = crate::social_state::record_mimic_incoming_admitted(
            &incoming,
            &cfg,
            &admission.mode,
            Some(&admission),
            key,
            "screen",
            row.clone(),
            None,
            |row, generation| control.wake_visuals.publish(grant, row, generation),
        )
        .unwrap();
        assert_eq!(seq, Some(3));
        crate::social_state::record_mimic_incoming_admitted(
            &incoming,
            &cfg,
            &admission.mode,
            Some(&admission),
            key,
            "screen",
            row,
            None,
            |_, _| panic!("duplicate live receipt"),
        )
        .unwrap();
        let (admission, epoch) =
            crate::social_state::capture_admission_with_epoch(&incoming, key, true).unwrap();
        let intake = Intake::capture(
            &incoming,
            &cfg,
            key,
            "private".into(),
            &admission.mode,
            true,
        );
        let event = crate::Event {
            admission_key: Some("private".into()),
            message: json!([{"type":"image","data":{"file":"hidden.png"}}]),
            ..Default::default()
        };
        let grant = wake::Grant::bind(&intake, &event, key, &admission, epoch).unwrap();
        let hidden = crate::social_state::token(&incoming, "private:8808")
            .unwrap()
            .unwrap();
        let row = json!({"userId":"41","sender":"Elm","text":hidden,"time":44,"isSelf":false,
            "hasMedia":true,"media":[{"kind":"image","file":"hidden.png"}]});
        crate::social_state::record_mimic_incoming_admitted(
            &incoming,
            &cfg,
            &admission.mode,
            Some(&admission),
            key,
            "private",
            row,
            None,
            |row, generation| control.wake_visuals.publish(grant, row, generation),
        )
        .unwrap();
    };
    let arrival = if during_admission {
        AFTER_STORE_ADMIT.set(Some(Box::new(arrival)));
        None
    } else {
        Some(arrival)
    };
    let (finish, done) = tokio::sync::watch::channel(false);
    let peer = async {
        let mut files = vec![];
        let (mut first, opening) = wake_model_with(&rig, &mut files, original).await;
        let body = opening.to_string();
        assert!(body.find("orchard 42").unwrap() < body.find("orchard 41").unwrap());
        if let Some(old) = &old {
            assert!(body.contains(old));
        } else {
            assert!(!body.contains("image_url"));
        }
        drop(body);
        drop(opening);
        if let Some(arrival) = arrival {
            arrival();
        }
        if case == GroupRead::DisableInline {
            let ctx = ctx.clone();
            let mut cfg = rig.cfg.clone();
            AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
                cfg["socialV2"]["context"]["inlineWakeMessages"] = json!(false);
                ctx.write_atomic(
                    RuntimeArea::Config,
                    "config.json",
                    cfg.to_string().as_bytes(),
                )
                .unwrap();
            })));
        }
        if case == GroupRead::LaterMask {
            let ctx = ctx.clone();
            AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
                let mut state = ctx.read_social_state().unwrap();
                state["conversations"]["private:8808"]["agentToken"] = json!("new picture");
                ctx.write_atomic(
                    RuntimeArea::Data,
                    "social-v2.json",
                    state.to_string().as_bytes(),
                )
                .unwrap();
                assert!(crate::activity::known_session_tokens(&ctx)
                    .iter()
                    .any(|s| s == "new picture"));
            })));
        }
        if during_admission {
            let path = rig.root.clone();
            BEFORE_MODEL_SUBMISSION.set(Some(Box::new(move || {
                let context = RuntimeContext::from_root(&path).unwrap();
                let cfg = context.load_config().unwrap();
                crate::memory::open_store(&context, &cfg)
                    .unwrap()
                    .correct_card_line(
                        "41",
                        key,
                        Some("orchard 41"),
                        "updated orchard",
                        Some("owner:console"),
                    )
                    .unwrap();
            })));
        }
        let read = json!({"key":key,"token":"","afterSeq":2});
        let lookup = json!({"key":key,"token":"","query":"weather"});
        let calls = json!([
            {"index":0,"id":"read","type":"function","function":{"name":"qq_get_unread_messages","arguments":read.to_string()}},
            {"index":1,"id":"lookup","type":"function","function":{"name":"memory_search","arguments":lookup.to_string()}}
        ]);
        let response = sse(&[
            json!({"id":"test","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":calls},"finish_reason":null}]}),
            stop("tool_calls"),
        ]);
        first.write_all(response.as_bytes()).await.unwrap();
        let mut done = done;
        if let Some(listener) = proof_peer {
            // Let the actual console serve the unread row. Hold its separate
            // read-only confirmation open until the cancelled turn settles.
            let (mut unread, _) = listener.accept().await.unwrap();
            let (line, _, _) = read_http_request(&mut unread).await;
            assert!(line.starts_with("GET /api/socialV2/unread?"));
            let path = format!("/api/socialV2/unread?key={key}&afterSeq=2");
            let active = crate::social_state::token(ctx, key).unwrap().unwrap();
            let (status, packet) = crate::console::agent_request(ctx, "GET", &path, None, &active);
            assert_eq!(status, 200, "{packet}");
            assert_eq!(packet["messages"][0]["atSelf"], true);
            let body = packet.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            unread.write_all(reply.as_bytes()).await.unwrap();
            drop(unread);
            let (mut blocked, _) = tokio::select! {
                conn = listener.accept() => conn.unwrap(),
                _ = rig.model.accept() => panic!("urgent row did not require confirmation"),
                _ = done.changed() => panic!("turn ended before urgent confirmation"),
            };
            let (path, _, body) = read_http_request(&mut blocked).await;
            assert!(path.starts_with("POST /api/socialV2/wake-snapshot "));
            assert_eq!(body["readOnly"], true);
            assert_eq!(body["key"], key);
            BEFORE_MODEL_SUBMISSION.set(Some(Box::new(|| {})));
            cancel.cancel("stop");
            tokio::select! {
                biased;
                _ = rig.model.accept() => panic!("cancelled proof started a fetch or model request"),
                _ = blocked.read_u8() => panic!("waited for the urgent proof to time out"),
                _ = done.changed() => {}
            }
            assert!(
                BEFORE_MODEL_SUBMISSION.take().is_some(),
                "cancelled proof entered submission"
            );
            return (None, files);
        }
        let request = tokio::select! {
            (mut next,request)=wake_model_with(&rig,&mut files,original)=>{
                let reply=if let Some(old)=&old {
                    let block=&old.split_once(',').unwrap().1[128..192];
                    assert!(!new.contains(block));
                    text(&format!("{} \n{}", &block[..28], &block[28..]))
                } else {text("[SILENT]")};
                next.write_all(reply.as_bytes()).await.unwrap();
                Some(request)
            }
            _=done.changed()=>None
        };
        (request, files)
    };
    let (out, (request, files)) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            async {
                let outcome = turn.await;
                finish.send_replace(true);
                outcome
            },
            peer
        )
    })
    .await
    .unwrap();
    if let Some(server) = server {
        server.join().unwrap().unwrap();
    }
    if case == GroupRead::CancelUrgent {
        assert!(
            matches!(
                out.disposition,
                crate::turn_engine::TurnDisposition::Cancelled { .. }
            ),
            "{out:?}"
        );
        assert!(files.is_empty());
        assert_eq!(rig.attempts().len(), 1);
        return;
    }
    if pressure {
        assert_eq!(files, ["first.png", "view.png"]);
    } else {
        assert_eq!(
            files,
            ["view.png"],
            "missing same-turn source after a complete unread response"
        );
    }
    let (events, more) = store::inspect_events(
        ctx,
        out.turn_id.as_deref().unwrap(),
        key,
        0,
        &crate::pricing::resolve(None),
    )
    .unwrap();
    assert!(!more);
    assert!(!events.is_empty());
    assert!(!json!(events).to_string().contains(&visual_png()));
    if during_admission {
        assert!(request.is_none(), "corrected card reached the provider");
        assert!(
            matches!(out.disposition,crate::turn_engine::TurnDisposition::Failed{
            attribution:crate::turn_engine::FailureAttribution::BridgeFailure{message},..
        } if message.contains(crate::briefing::WAKE_BRIEFING_CHANGED))
        );
        return;
    }
    if let Some(old) = &old {
        let wire = request.as_ref().unwrap().to_string();
        if case == GroupRead::TooLarge {
            assert!(
                wire.contains(old) && !wire.contains(&new),
                "lost fitting older original"
            );
        } else {
            assert!(
                wire.contains(&new),
                "lost newer original under retention pressure"
            );
        }
        assert!(!out.is_completed(), "echo of earlier original was accepted");
        assert!(!json!(events)
            .to_string()
            .contains(&old.split_once(',').unwrap().1[128..156]));
    } else {
        assert!(out.is_completed(), "{out:?}");
    }
    let request = request.unwrap();
    let start = events
        .iter()
        .rev()
        .find(|e| e["kind"] == "model_attempt_started")
        .unwrap();
    assert_eq!(start["payload"]["requestBytes"], request.to_string().len());
    let body = request.to_string();
    assert!(body.find("orchard 42").unwrap() < body.find("orchard 41").unwrap());
    let messages = request["messages"].as_array().unwrap();
    let read = messages
        .iter()
        .position(|m| m["tool_call_id"] == "read")
        .unwrap();
    if case == GroupRead::LaterMask {
        assert!(
            !body.contains("new picture") && !body.contains("seq=3 ") && !body.contains(&new),
            "late session masking failed to withdraw the source"
        );
        assert_eq!(messages.last().unwrap()["tool_call_id"], "lookup");
        return;
    }
    assert!(
        messages[read]["content"]
            .to_string()
            .contains("new picture"),
        "{}",
        messages[read]
    );
    assert_eq!(messages[read + 1]["tool_call_id"], "lookup");
    assert!(
        messages.get(read + 2).is_some_and(|m| m["role"] == "user"),
        "independent read lost its visual block"
    );
    let media = &messages[read + 2]["content"];
    if case == GroupRead::TooLarge {
        assert!(media[0]["text"].as_str().unwrap().contains("seq=3 附件2"));
        return;
    }
    assert_eq!(media[0]["text"], "[seq=3 图片2]");
    assert!(
        media[1]["image_url"]["url"] == new,
        "later fitting source must take precedence"
    );
    if let Some(old) = &old {
        assert!(!body.contains(old));
    }
    assert!(!body.contains("view.png"));
    assert!(!body.contains("seq=4 "));
    assert!(media[2]["text"]
        .as_str()
        .unwrap()
        .contains("seq=3 附件1重复"));
}

#[tokio::test(flavor = "current_thread")]
async fn visual_read_preserves_the_newest_fitting_wire_copy_under_shared_pressure() {
    let rig = rig("visual-copy", json!({"model":"qwen4-max"}), None).await;
    let crate::settings::VisualPolicy::Enabled(permission) = crate::settings::visual_input(
        &rig.context,
        "private:8808",
        std::time::Instant::now() + Duration::from_secs(1),
    )
    .unwrap() else {
        panic!("eligible primary")
    };
    let uri = |ch: &str| format!("data:image/png;base64,{}", ch.repeat(600_000));
    // Two retained originals leave space for one copy in the outgoing body.
    let _busy = crate::media::visual::fixture_load(254);
    let batch = crate::media::visual::fixture_batch(permission, vec![uri("A"), uri("B")], None);
    let server = serve(rig.model.clone(), vec![text("ok")]);
    ended(&mut admit_visual_delivery(
        &rig,
        TurnDelivery {
            visuals: Some(batch),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let request = server.await.unwrap().pop().unwrap();
    let body = request.to_string();
    assert!(
        body.contains(&uri("B")) && !body.contains(&uri("A")),
        "a fitting image was lost under shared pressure"
    );
    assert!(body.contains("附件1重复"));
}
