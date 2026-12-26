use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

pub(super) fn clip(rig: &Rig, id: usize, bytes: &[u8]) -> Value {
    fs::write(rig.root.join(format!("fake-bin/clip-{id}")), bytes).unwrap();
    json!({"type":"video","data":{
        "url":format!("https://fixture.invalid/clip-{id}?key=private-fixture"),
        "file":"untrusted.gif","file_size":bytes.len()
    }})
}

#[test]
fn automatic_visual_input_keeps_current_video_originals_only_on_the_live_request() {
    let originals = [
        ("video/mp4", include_str!("visual/sample.mp4.b64")),
        ("video/quicktime", include_str!("visual/sample.mov.b64")),
        ("video/x-msvideo", include_str!("visual/sample.avi.b64")),
        ("video/x-matroska", include_str!("visual/sample.mkv.b64")),
        ("video/x-flv", include_str!("visual/sample.flv.b64")),
        ("video/x-ms-wmv", include_str!("visual/sample.wmv.b64")),
    ];
    for (mode, model, key) in [
        ("chat", "qwen3.8-flash", GROUP_KEY),
        ("closed-agent", "qwen4-max", OWNER_KEY),
    ] {
        let mut rig = Rig::new(
            model,
            Seed {
                mode,
                config: json!({"harness":{"model":model}}),
                ..Default::default()
            },
        );
        let fake = install_t249_fake_curl(&rig.root);
        start_t249_candidate(&mut rig, &fake);
        let event = |id, segments| {
            if key == GROUP_KEY {
                group_event(id, 1001, "tester", "", segments)
            } else {
                private_event(id, OWNER, "owner", segments)
            }
        };
        let mut segments = vec![text_seg("inspect the clips")];
        for (i, (_, data)) in originals.iter().enumerate() {
            segments.push(clip(&rig, i, &STANDARD.decode(data.trim()).unwrap()));
        }
        let message = event(19500, segments);
        rig.push(message.clone());
        rig.wait_texts(key, 1);
        rig.wait_prompts(1);
        {
            let requests = lock(&rig.model.requests);
            let request = &requests[0];
            assert_eq!(request["model"], model);
            let wire = request.to_string();
            assert!(
                wire.contains("inspect the clips")
                    && !wire.contains("private-fixture")
                    && !wire.contains("untrusted.gif")
            );
            let videos = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user")
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .filter(|part| part["type"] == "video_url")
                .collect::<Vec<_>>();
            assert_eq!(videos.len(), originals.len(), "{model} original videos");
            for (part, (mime, data)) in videos.into_iter().zip(originals) {
                assert_eq!(part["fps"], 2);
                assert!(
                    part["video_url"]["url"] == format!("data:{mime};base64,{}", data.trim()),
                    "{model} {mime}"
                );
            }
        }
        rig.push(message);
        rig.push(event(19501, vec![text_seg("next turn")]));
        rig.wait_prompts(2);
        let next = lock(&rig.model.requests)[1].to_string();
        assert!(
            next.contains("next turn")
                && !next.contains("video_url")
                && !next.contains("private-fixture")
        );
        for (_, data) in originals {
            assert!(!next.contains(data.trim()));
        }
    }
}

pub(super) fn movie(duration_ms: u32) -> Vec<u8> {
    let mut bytes = STANDARD
        .decode(include_str!("visual/sample.mp4.b64").trim())
        .unwrap();
    // Retire the audio track as a free box. Use a 12 kHz video clock for
    // the twelve samples so each sample delta equals the desired span in ms.
    assert_eq!(&bytes[5826..5830], b"trak");
    bytes[5826..5830].copy_from_slice(b"free");
    for (offset, ticks) in [
        (5054, duration_ms),
        (5174, duration_ms),
        (5262, duration_ms),
        (5302, 12_000),
        (5306, 12 * duration_ms),
        (5634, duration_ms),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&ticks.to_be_bytes());
    }
    bytes
}

pub(super) fn padded(mut file: Vec<u8>, len: usize, fill: u8) -> Vec<u8> {
    file.extend_from_slice(&((len - file.len()) as u32).to_be_bytes());
    file.extend_from_slice(b"free");
    file.resize(len, fill);
    file
}

#[test]
fn automatic_visual_input_validates_real_span_size_and_local_media_per_source() {
    let mut rig = Rig::new(
        "visual-video-span",
        Seed {
            config: json!({"harness":{"model":"qwen4-max"}}),
            ..Default::default()
        },
    );
    let fake = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake);
    let mut external = movie(3000);
    external[5422] = 0;
    let mut bad_size = clip(&rig, 7, &movie(3000));
    bad_size["data"]["file_size"] = json!(10);
    let mut oversized = clip(&rig, 8, &padded(movie(41_000), 7_499_998, 0));
    oversized["data"]
        .as_object_mut()
        .unwrap()
        .remove("file_size");
    let largest = padded(movie(41_000), 7_499_997, 0);
    let second = clip(&rig, 2, &movie(2000));
    rig.push(group_event(
        19502,
        1001,
        "tester",
        "",
        vec![
            text_seg("keep good clips"),
            clip(&rig, 1, &movie(1999)),
            second.clone(),
            clip(&rig, 3, &movie(7_200_000)),
            clip(&rig, 4, &movie(7_200_001)),
            clip(&rig, 5, &external),
            clip(&rig, 6, &largest),
            bad_size,
            oversized,
            json!({"type":"video","data":{"file":"file:///fake.mp4","url":"file:///fake.mp4"}}),
            second,
        ],
    ));
    let prompts = rig.wait_prompts(1);
    let requests = lock(&rig.model.requests);
    let parts = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "video_url")
        .collect::<Vec<_>>();
    assert_eq!(parts.len(), 3, "duration and file limits");
    for (part, bytes) in parts
        .into_iter()
        .zip([movie(7_200_000), largest, movie(2000)])
    {
        let b64 = part["video_url"]["url"]
            .as_str()
            .unwrap()
            .strip_prefix("data:video/mp4;base64,")
            .unwrap();
        assert!(STANDARD.decode(b64).unwrap() == bytes);
    }
    let text = &prompts[0].text;
    assert!(text.contains("keep good clips") && text.contains("不可用"));
    assert!(text.contains("[视频3]") && text.contains("[视频6]") && text.contains("[视频10]"));
    assert!(!text.contains("file:///") && !text.contains("private-fixture"));
}

#[test]
fn automatic_visual_input_never_reacquires_after_tool_withdrawal_or_restart() {
    let mut rig = Rig::new(
        "visual-video-restart",
        Seed {
            mode: "closed-agent",
            config: json!({"harness":{"model":"qwen4-max"}}),
            ..Default::default()
        },
    );
    let fake = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake);
    let video = clip(&rig, 1, &movie(3000));
    let event = |id, text| private_event(id, OWNER, "owner", vec![text_seg(text), video.clone()]);
    rig.push(event(19503, "#PRIV_TOOLOK#"));
    assert!(wait_for(LONG, || lock(&rig.model.requests).len() >= 2));
    let uri = format!("data:video/mp4;base64,{}", STANDARD.encode(movie(3000)));
    assert!(lock(&rig.model.requests)
        .iter()
        .all(|r| r.to_string().contains(&uri)));
    let (status, _) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({
            "conversation":OWNER_KEY,"setting":"conversation.automaticVisualInput","value":false
        })),
    );
    assert_eq!(status, 200);
    rig.push(event(19504, "disabled clip"));
    rig.wait_prompts(2);
    let db = rusqlite::Connection::open(rig.root.join("data/inbound.db")).unwrap();
    let receipt = format!("{OWNER_KEY}|message:19504");
    assert!(wait_for(LONG, || db
        .query_row(
            "SELECT stage FROM inbound_events WHERE event_key=?1",
            [&receipt],
            |row| row.get::<_, String>(0)
        )
        .is_ok_and(|stage| stage == "handled")));
    let (status, _) = rig.console(
        "POST",
        "/api/settings/conversation/reset",
        Some(&json!({
            "conversation":OWNER_KEY,"setting":"conversation.automaticVisualInput"
        })),
    );
    assert_eq!(status, 200);
    let mut child = rig.candidate.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        db.execute(
            "UPDATE inbound_events SET stage='received' WHERE event_key=?1",
            [receipt]
        )
        .unwrap(),
        1
    );
    start_t249_candidate(&mut rig, &fake);
    rig.wait_prompts(3);
    let requests = lock(&rig.model.requests);
    assert_eq!(
        fs::read_to_string(rig.root.join("fake-bin/clip-1.read"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    for request in &requests[2..] {
        let wire = request.to_string();
        assert!(
            wire.contains("disabled clip")
                && !wire.contains(&uri)
                && !wire.contains("video_url")
                && !wire.contains("private-fixture")
        );
    }
}

#[test]
fn automatic_visual_input_does_not_spend_a_slot_on_an_impossible_source() {
    let mut rig = Rig::new(
        "visual-video-limit",
        Seed {
            config: json!({
                "harness":{"routes":[{"id":"a","model":"qwen4-max","maxInputTokens":8000}]},
                "socialV2":{"media":{"maxCount":1}}
            }),
            ..Default::default()
        },
    );
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4096, 3072)
        .write_to(&mut buffer, image::ImageFormat::Png)
        .unwrap();
    let data = STANDARD.encode(buffer.into_inner());
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, _| {
        (action == "get_image").then(|| json!({"status":"ok","retcode":0,"data":{"base64":data}}))
    }));
    let fake = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake);
    let video = movie(3000);
    rig.push(group_event(
        19505,
        1001,
        "tester",
        "",
        vec![
            text_seg("keep what fits"),
            clip(&rig, 1, &video),
            json!({"type":"image","data":{"file":"large.png"}}),
        ],
    ));
    let prompts = rig.wait_prompts(1);
    assert!(prompts[0].text.contains("keep what fits") && prompts[0].text.contains("不可用"));
    assert_eq!(rig.gateway_calls("get_image"), 1);
    assert!(
        lock(&rig.model.requests)[0]
            .to_string()
            .contains(&STANDARD.encode(video)),
        "fitting earlier clip omitted"
    );
}

fn seed_mention_wake(rig: &Rig) {
    fs::write(
        rig.root.join("data/social-v2.json"),
        json!({"conversations":{(GROUP_KEY):{
            "agentToken":"wake-fixture-token","bootstrapSent":true,"lastUnreadSeq":0,
            "unread":[],"recentMessages":[],"wakeConfig":{"mode":"diving","infinite":true,
                "confirmedAt":1,"triggers":{"atMention":true,"question":false,"probability":0.0}}
        }}})
        .to_string(),
    )
    .unwrap();
}

#[test]
fn automatic_visual_wake_attaches_originals_to_exact_live_unread_rows() {
    let mut rig = Rig::new(
        "wake-originals",
        Seed {
            mode: "mimic",
            config: json!({"harness":{"model":"qwen4-max"},"socialV2":{
                "proactive":{"enabled":false},
                "wake":{"batchWindowMs":1200,"maxWakeConfigReminders":1}
            }}),
            ..Default::default()
        },
    );
    // Only the video mention may wake the group. A bootstrap on the photo races the video.
    seed_mention_wake(&rig);
    let fake = install_t249_fake_curl(&rig.root);
    let png = synthetic_still(image::ImageFormat::Png, 47);
    let bytes = png.clone();
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        (action == "get_image" && body["file"] == "screen.png")
            .then(|| json!({"status":"ok","retcode":0,"data":{"base64":bytes}}))
    }));
    start_t249_candidate(&mut rig, &fake);
    let first = group_event(
        19533,
        1001,
        "tester",
        "",
        vec![
            text_seg("inspect screen"),
            json!({"type":"image","data":{"file":"screen.png"}}),
        ],
    );
    rig.push(first.clone());
    rig.push(first);
    assert!(wait_for(LONG, || hf129_decisions(&rig)
        .first()
        .is_some_and(|row| row["shouldWake"] == false)));
    let video = movie(3000);
    let mut other = group_event(
        19534,
        1002,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("inspect motion"),
            clip(&rig, 1, &video),
        ],
    );
    other.as_object_mut().unwrap().remove("message_id");
    rig.push(other);
    let prompt = rig.wait_prompts(1).remove(0);
    assert!(
        prompt.text.contains("inspect screen") && prompt.text.contains("inspect motion"),
        "{}",
        prompt.text
    );
    assert_eq!(
        prompt.images.len(),
        1,
        "one original for the admitted image"
    );
    assert!(prompt.images[0] == format!("data:image/png;base64,{png}"));
    let requests = lock(&rig.model.requests);
    let wire = requests[0].to_string();
    assert!(!wire.contains("screen.png") && !wire.contains("private-fixture"));
    let parts = requests[0]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 5);
    assert_eq!(parts[1]["text"], "[seq=1 图片1]");
    assert_eq!(parts[2]["type"], "image_url");
    assert_eq!(parts[2]["image_url"]["url"], prompt.images[0]);
    assert_eq!(parts[3]["text"], "[seq=2 视频1]");
    assert_eq!(parts[4]["type"], "video_url");
    assert!(
        parts[4]["video_url"]["url"] == format!("data:video/mp4;base64,{}", STANDARD.encode(video))
    );
    assert_eq!(parts[4]["fps"], 2);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_wake_scopes_receipts_to_one_live_filtered_read() {
    let mut rig = Rig::new(
        "wake-filter",
        Seed {
            mode: "mimic",
            config: json!({
                "harness":{"model":"qwen3.8-flash"},
                "socialV2":{
                    "context":{"stripFromModelText":["maskme"],"wakeMessageLimit":10},
                    "wake":{"maxWakeConfigReminders":1},
                    "proactive":{"enabled":false}
                }
            }),
            ..Default::default()
        },
    );
    seed_mention_wake(&rig);
    let photo = |id, text: &str| {
        group_event(
            id,
            1001,
            "tester",
            "",
            vec![
                text_seg(text),
                json!({"type":"image","data":{"file":format!("{id}.png")}}),
            ],
        )
    };
    let image = synthetic_still(image::ImageFormat::Png, 61);
    let data = image.clone();
    let blacklist = rig.root.join("config/model-text-blacklist.json");
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        if action != "get_image" {
            return None;
        }
        match body["file"].as_str()? {
            "19609.png" => {
                // Change the final projection while this original is being prepared.
                fs::write(&blacklist, r#"{"strip":["hidebeforefit"]}"#).unwrap();
                Some(
                    json!({"status":"ok","retcode":0,"data":{"base64":synthetic_still(image::ImageFormat::Png,62)}}),
                )
            }
            "19606.png" => Some(json!({"status":"ok","retcode":0,"data":{"base64":data}})),
            _ => None,
        }
    }));
    arm_visual_capture(&rig);
    rig.start();
    let change = |value: Option<bool>| {
        let mut body =
            json!({"conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput"});
        let action = if let Some(value) = value {
            body["value"] = json!(value);
            "set"
        } else {
            "reset"
        };
        let (status, result) = rig.console(
            "POST",
            &format!("/api/settings/conversation/{action}"),
            Some(&body),
        );
        assert_eq!(status, 200, "{result}");
    };
    let seen = |count| assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= count));
    rig.push(photo(19601, "old policy"));
    seen(1);
    change(Some(false));
    rig.push(photo(19602, "denied policy"));
    seen(2);
    change(None);
    change(Some(true));
    rig.push(photo(19611, "read policy changed"));
    seen(3);
    set_wake_fixture_setting(&rig, "socialV2.tools.getUnread", json!(false));
    rig.push(photo(19612, "unread denied"));
    seen(4);
    set_wake_fixture_setting(&rig, "socialV2.tools.getUnread", json!(true));
    {
        // The same revision is valid again by dispatch, but the receipt was unreadable.
        let settings = rusqlite::Connection::open(rig.root.join("data/settings.db")).unwrap();
        let override_value = |value: &str| {
            let sql = "UPDATE conversation_settings SET value=?1 WHERE key='conversation.automaticVisualInput'";
            assert_eq!(settings.execute(sql, [value]).unwrap(), 1)
        };
        override_value("null");
        rig.push(photo(19610, "unreadable setting"));
        seen(5);
        override_value("true");
    }
    rig.push(photo(19603, "maskme"));
    rig.push(photo(19604, &"x".repeat(450)));
    let mut forward = photo(19605, "forward");
    forward["message"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"forward","data":{"id":"nested"}}));
    rig.push(forward);
    rig.push(photo(19606, "#TOOLERR# visible screen"));
    rig.push(photo(19609, "hidebeforefit"));
    seen(10);
    assert!(rig.model.prompts().is_empty());
    let mention = json!({"type":"at","data":{"qq":SELF_ID.to_string()}});
    let mut clipped = photo(19607, "past the packet limit");
    clipped["message"]
        .as_array_mut()
        .unwrap()
        .push(mention.clone());
    rig.push(clipped);
    let prompt = rig.wait_prompts(1).remove(0);
    assert!(prompt.text.contains("visible screen") && prompt.text.contains("old policy"));
    assert!(!prompt.text.contains("maskme") && !prompt.text.contains("past the packet limit"));
    assert_eq!(
        prompt.images.len(),
        1,
        "the live non-triggering unread row survives"
    );
    assert!(prompt.images[0] == format!("data:image/png;base64,{image}"));
    assert!(prompt.text.contains("seq=9") && !prompt.text.contains("不可用或超出请求限制"));
    assert!(!prompt.text.contains("hidebeforefit") && !prompt.text.contains("seq=10"));
    assert!(wait_for(LONG, || lock(&rig.model.requests).len() >= 2));
    {
        let requests = lock(&rig.model.requests);
        let next = &requests[1];
        assert_eq!(
            next["messages"].as_array().unwrap().last().unwrap()["role"],
            "tool"
        );
        assert!(next.to_string().contains(&image));
    }
    assert!(wait_for(LONG, || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("turn ended")));
    assert!(rig.root.join("data/upstream-capture/armed.json").exists());
    assert!(!rig
        .root
        .join("data/upstream-capture/captured.json")
        .exists());
    let mut child = rig.candidate.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    {
        let history = rusqlite::Connection::open_with_flags(
            rig.root.join("data/conversations.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let events: String = history
            .query_row("SELECT group_concat(payload) FROM events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            events.contains("visible screen")
                && !events.contains(&image)
                && !events.contains("[seq=9")
        );
        let inbound = rusqlite::Connection::open(rig.root.join("data/inbound.db")).unwrap();
        let restricted: i64 = inbound
            .query_row(
                "SELECT count(*) FROM inbound_events WHERE suppress_legacy_media=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restricted, 11);
        assert_eq!(
            inbound
                .execute(
                    "UPDATE inbound_events SET stage='received' WHERE event_key=?1",
                    [format!("{GROUP_KEY}|message:19606")]
                )
                .unwrap(),
            1
        );
    }
    rig.start();
    rig.push(group_event(
        19608,
        1001,
        "tester",
        "",
        vec![mention, text_seg("later wake")],
    ));
    rig.wait_prompts(2);
    assert!(!lock(&rig.model.requests)[2].to_string().contains(&image));
    assert_eq!(
        rig.gateway_calls("get_image"),
        2,
        "only the two rows eligible at acquisition may fetch"
    );
}

#[test]
fn automatic_visual_wake_requires_a_proven_non_self_sender() {
    let mut rig = Rig::new(
        "wake-sender",
        Seed {
            mode: "mimic",
            config: json!({"harness":{"model":"qwen4-max"},"socialV2":{"proactive":{"enabled":false}}}),
            ..Default::default()
        },
    );
    rig.start();
    let mut event = group_event(
        19613,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("ambiguous sender"),
            json!({"type":"image","data":{"file":"unverified.png"}}),
        ],
    );
    // Mimic accepts sender_id as a fallback for the stored row. It must
    // not authorize this message when that fallback identifies the bot.
    event.as_object_mut().unwrap().remove("user_id");
    event.as_object_mut().unwrap().remove("sender");
    event["sender_id"] = json!(SELF_ID);
    rig.push(event);
    let prompt = rig.wait_prompts(1).remove(0);
    assert!(prompt.text.contains("ambiguous sender"));
    assert_eq!(rig.gateway_calls("get_image"), 0);
    assert!(prompt.images.is_empty() && !prompt.text.contains("不可用或超出请求限制"));
}
