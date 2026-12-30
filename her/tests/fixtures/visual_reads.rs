//! Active Mimic turns observed at the QQ gateway and the model's HTTP connection.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::mpsc::{channel, Receiver};

type Requests = Receiver<(Value, TcpStream)>;

fn fixture(label: &str, quiet: i64) -> (Rig, Requests) {
    configured(label, quiet, |_| {})
}

fn configured(label: &str, quiet: i64, configure: impl FnOnce(&mut Value)) -> (Rig, Requests) {
    configured_with_trace(label, quiet, None, configure)
}

fn configured_with_trace(
    label: &str,
    quiet: i64,
    visual_trace: Option<std::sync::mpsc::Sender<String>>,
    configure: impl FnOnce(&mut Value),
) -> (Rig, Requests) {
    let mut config = json!({
        "allow":{"groups":[GROUP_ID,420043],"private":[OWNER,STRANGER]},
        "harness":{"model":"qwen4-max"},
        "socialV2":{
            "proactive":{"enabled":false},
            "wake":{"batchWindowMs":1000,"maxWakeConfigReminders":1,"preSleepWaitEnabled":false},
            "wait":{"batchWindowMs":1,"batchMaxMs":20000},
            "reply":{"wakeQuietMs":1,"quietMinMs":quiet,"quietMedianMs":quiet,"quietMaxMs":quiet,
                "urgentQuietMinMs":1,"urgentQuietMedianMs":1,"urgentQuietMaxMs":1},
            "send":{"firstGapEnabled":false}
        }
    });
    configure(&mut config);
    let rig = Rig::new(
        label,
        Seed {
            mode: "mimic",
            config,
            visual_trace,
            ..Seed::default()
        },
    );
    let (tx, rx) = channel();
    *lock(&rig.model.peer) = Some(tx);
    lock(&rig.gateway).intercept = Some(Arc::new(|action, body| {
        if action != "get_image" {
            return None;
        }
        let data = match body["file"].as_str()? {
            "first.png" => synthetic_still(image::ImageFormat::Png, 46),
            "second.png" => synthetic_still(image::ImageFormat::Png, 52),
            _ => return None,
        };
        Some(json!({"status":"ok","retcode":0,"data":{"base64":data}}))
    }));
    (rig, rx)
}

fn directed() -> Value {
    json!({"type":"at","data":{"qq":SELF_ID.to_string()}})
}

fn photo(file: &str) -> Value {
    json!({"type":"image","data":{"file":file}})
}

fn begin(rig: &mut Rig, rx: &Requests) -> TcpStream {
    rig.start();
    opening(rig, rx)
}

fn opening(rig: &Rig, rx: &Requests) -> TcpStream {
    rig.push(group_event(
        83501,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("text only opening")],
    ));
    let (request, stream) = rx.recv_timeout(LONG).expect("text-only opening");
    assert!(extract_user_prompt(&request)
        .text
        .contains("text only opening"));
    assert!(!request.to_string().contains("data:image/"));
    stream
}

type Call = (String, String, Value);

fn calls(mut stream: TcpStream, calls: Vec<Call>) {
    write_sse_tool_calls(&mut stream, calls);
}

fn send(id: &str, key: &str, text: &str) -> Call {
    (
        id.into(),
        "qq_send_message".into(),
        json!({"key":key,"token":"","messages":[text]}),
    )
}

fn recent() -> Call {
    (
        "history".into(),
        "qq_get_recent_messages".into(),
        json!({"key":GROUP_KEY,"token":"","limit":1}),
    )
}

fn unread(id: &str, key: &str, after: i64) -> Call {
    (
        id.into(),
        "qq_get_unread_messages".into(),
        json!({"key":key,"token":"","afterSeq":after}),
    )
}

fn waiting(rig: &Rig) -> bool {
    rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["activeWait"]["purpose"]
        == "messages"
}

fn pending_wait(rig: &Rig, stream: TcpStream) {
    calls(
        stream,
        vec![(
            "observe".into(),
            "qq_wait_for_messages".into(),
            json!({"key":GROUP_KEY,"token":"","purpose":"messages","timeoutMs":20000,"minNewMessages":2}),
        )],
    );
    assert!(wait_for(LONG, || waiting(rig)), "no pending model wait");
}

fn stage(rig: &Rig, id: i64) -> String {
    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/inbound.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT stage FROM inbound_events WHERE event_key=?1",
        [format!("{GROUP_KEY}|message:{id}")],
        |row| row.get(0),
    )
    .unwrap()
}

fn finish(rig: &Rig, mut stream: TcpStream) {
    write_sse_text(&mut stream, "done");
    drop(stream);
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "completed")),
        "{:?}",
        rig.ledger()
    );
}

fn outcome(request: &Value, id: &str) -> Value {
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .expect("matching tool result");
    let outcome: Value = serde_json::from_str(result["content"].as_str().unwrap())
        .unwrap_or_else(|_| panic!("malformed tool result"));
    assert!(outcome["isError"] != true, "unsuccessful tool result");
    outcome
}

fn packet(request: &Value, id: &str) -> Value {
    let outcome = outcome(request, id);
    serde_json::from_str(outcome["content"][0]["text"].as_str().unwrap())
        .unwrap_or_else(|_| panic!("malformed tool packet"))
}

fn visual_parts<'a>(request: &'a Value, after: &str) -> &'a [Value] {
    let messages = request["messages"].as_array().unwrap();
    let last = messages
        .iter()
        .rposition(|m| m["role"] == "tool" && m["tool_call_id"] == after)
        .unwrap();
    let block = messages
        .get(last + 1)
        .expect("missing automatic visual input after the tool group");
    assert!(block["role"] == "user");
    block["content"].as_array().unwrap()
}

fn originals(request: &Value, after: &str, expected: &[(&str, u32)]) {
    let parts = visual_parts(request, after);
    assert_eq!(parts.len(), 2 * expected.len());
    let body = request.to_string();
    for (pair, (label, width)) in parts.as_chunks::<2>().0.iter().zip(expected) {
        assert!(pair[0] == json!({"type":"text","text":label}));
        assert!(pair[1]["type"] == "image_url");
        let png = synthetic_still(image::ImageFormat::Png, *width);
        assert!(
            pair[1]["image_url"]["url"] == format!("data:image/png;base64,{png}"),
            "original bytes mismatch"
        );
        assert_eq!(body.matches(&png).count(), 1);
    }
    assert!(!body.contains("first.png") && !body.contains("second.png"));
}

fn stop_and_read_history(rig: &mut Rig) -> String {
    let mut bridge = rig.candidate.take().unwrap();
    bridge.kill().unwrap();
    bridge.wait().unwrap();
    fs::rename(
        rig.root.join("candidate-out.log"),
        rig.root.join("before-restart.log"),
    )
    .unwrap();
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
    assert!(rig.root.join("data/upstream-capture/armed.json").exists());
    assert!(!rig
        .root
        .join("data/upstream-capture/captured.json")
        .exists());
    assert!(
        !events.contains("data:image/")
            && !events.contains("data:video/")
            && !events.contains("[seq=")
    );
    events
}

#[test]
fn automatic_visual_wait_reads_an_already_settled_ordinary_arrival() {
    let (mut rig, rx) = fixture("visual-ordinary", 1);
    let stream = begin(&mut rig, &rx);
    pending_wait(&rig, stream);
    arm_visual_capture(&rig);
    let arrival = group_event(
        83502,
        1001,
        "tester",
        "",
        vec![
            text_seg("ordinary update"),
            photo("first.png"),
            photo("second.png"),
        ],
    );
    rig.push(arrival.clone());
    // A two-message wait keeps the first row pending for the model even after journal settlement.
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2
        && stage(&rig, 83502) == "handled"));
    assert!(waiting(&rig));
    assert_eq!(rig.gateway_calls("get_image"), 0);
    rig.push(group_event(
        83513,
        1001,
        "tester",
        "",
        vec![text_seg("end of update")],
    ));
    let (request, stream) = rx.recv_timeout(LONG).expect("wait continuation");
    let wait = packet(&request, "observe");
    assert_eq!(wait["arrived"], true, "{wait}");
    assert_eq!(wait["newMessages"][0]["seq"], 2, "{wait}");
    assert_eq!(wait["newMessages"][1]["seq"], 3, "{wait}");
    finish(&rig, stream);
    assert!(wait_for(LONG, || stage(&rig, 83501) == "handled"));
    let events = stop_and_read_history(&mut rig);
    assert!(events.contains("ordinary update"));
    assert!(!events.contains("first.png"));
    rig.start();
    rig.push(arrival);
    rig.push(group_event(
        83508,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("later wake")],
    ));
    let (reopened, mut stream) = rx.recv_timeout(LONG).expect("new wake after restart");
    let payload = reopened.to_string();
    assert!(payload.contains("later wake") && payload.contains("ordinary update"));
    assert!(!payload.contains("data:image/") && !payload.contains("[seq=2"));
    write_sse_text(&mut stream, "done");
    drop(stream);
    assert!(wait_for(LONG, || stage(&rig, 83508) == "handled"));
    originals(
        &request,
        "observe",
        &[("[seq=2 图片1]", 46), ("[seq=2 图片2]", 52)],
    );
    assert_eq!(rig.gateway_calls("get_image"), 2);
}

#[test]
fn automatic_visual_wait_keeps_both_animations_until_the_primary_changes() {
    let (mut rig, rx) = configured("visual-motion", 1, |cfg| {
        cfg["harness"] = json!({"routes":[
            {"id":"flash","model":"qwen3.8-flash"},
            {"id":"max","model":"qwen4-max"}
        ]});
    });
    let mut opening = motion::pictures(&mut rig, vec![motion::gif(false), motion::webp()]);
    let update = opening.pop().unwrap();
    opening.insert(0, directed());
    arm_visual_capture(&rig);
    rig.start();
    rig.push(group_event(83601, 1001, "tester", "", opening));
    let (first, stream) = rx.recv_timeout(LONG).expect("opening animation");
    let messages = first["messages"].as_array().unwrap();
    let wake = messages.last().unwrap();
    assert_eq!(wake["role"], "user");
    assert!(wake["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("study movement"));
    assert_eq!(wake["content"][1]["text"], "[seq=1 视频1]");
    assert_eq!(wake["content"][2]["type"], "video_url");
    let clips = motion::videos(&first);
    assert_eq!(clips.len(), 1);
    assert_eq!(rig.gateway_calls("get_image"), 1);
    pending_wait(&rig, stream);
    rig.push(group_event(
        83602,
        1002,
        "other",
        "",
        vec![directed(), text_seg("second movement"), update],
    ));
    let (wait, stream) = rx.recv_timeout(LONG).expect("animation after wait");
    assert_eq!(packet(&wait, "observe")["newMessages"][0]["seq"], 2);
    let both = motion::videos(&wait);
    assert_eq!(both.len(), 2);
    assert!(both[0] == clips[0]);
    motion::check_gif_and_webp(&both[0], &both[1]);
    media_fixtures::evidence("wake-gif.avi", &clips[0]);
    media_fixtures::evidence("wait-webp.avi", &both[1]);
    calls(stream, vec![send("sent", GROUP_KEY, "watched")]);
    let (sent, stream) = rx.recv_timeout(LONG).expect("confirmed send");
    assert_eq!(packet(&sent, "sent")["sent"], 1);
    assert!(motion::videos(&sent) == both);
    for request in [&first, &wait, &sent] {
        assert_eq!(request["model"], "qwen3.8-flash");
        assert!(request["messages"][messages.len() - 1] == *wake);
        let wire = request.to_string();
        assert!(
            !wire.contains("data:image/")
                && !wire.contains("不可用或超出请求限制")
                && !wire.contains("部分图片或视频不可用")
        );
    }
    for request in [&wait, &sent] {
        let parts = visual_parts(request, "observe");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "[seq=2 视频1]");
        assert_eq!(parts[1]["type"], "video_url");
    }
    let (status, response) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation":GROUP_KEY,"setting":"conversation.route","value":"max"})),
    );
    assert_eq!(status, 200, "{response}");
    calls(stream, vec![recent()]);
    let (changed, stream) = rx
        .recv_timeout(LONG)
        .expect("continuation after primary change");
    assert_eq!(packet(&changed, "history")["messages"][0]["seq"], 3);
    let wire = changed.to_string();
    finish(&rig, stream);
    assert_eq!(rig.texts_to(GROUP_KEY), ["watched"]);
    assert_eq!(rig.gateway_calls("get_image"), 2);
    assert!(wait_for(LONG, || stage(&rig, 83601) == "handled"
        && stage(&rig, 83602) == "handled"));
    let events = stop_and_read_history(&mut rig);
    rig.start();
    rig.push(group_event(
        83603,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("after restart")],
    ));
    let (next, mut stream) = rx.recv_timeout(LONG).expect("new primary after restart");
    assert_eq!(next["model"], "qwen4-max");
    let replay = next.to_string();
    assert!(replay.contains("after restart") && !replay.contains("[seq="));
    for text in [&wire, &events, &replay] {
        assert!(text.contains("study movement") && text.contains("second movement"));
        assert!(!text.contains("data:video/") && !text.contains("data:image/"));
        for clip in &both {
            assert!(!text.contains(&STANDARD.encode(&clip[..48])));
        }
    }
    write_sse_text(&mut stream, "done");
    drop(stream);
    assert!(wait_for(LONG, || stage(&rig, 83603) == "handled"));
    assert_eq!(rig.texts_to(GROUP_KEY), ["watched"]);
    assert_eq!(rig.gateway_calls("get_image"), 2);
}

#[cfg(feature = "parity-clock")]
#[test]
fn automatic_visual_wait_forwards_original_video_only_after_the_live_read() {
    let (mut rig, rx) = fixture("visual-clip", 1);
    let fake = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake);
    let stream = opening(&rig, &rx);
    pending_wait(&rig, stream);
    let encoded = include_str!("visual/sample.mp4.b64").trim();
    let clip = video_fixtures::clip(&rig, 1, &STANDARD.decode(encoded).unwrap());
    rig.push(group_event(
        83512,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("watch this"), clip],
    ));
    let (request, stream) = rx.recv_timeout(LONG).expect("video wait continuation");
    assert_eq!(packet(&request, "observe")["newMessages"][0]["seq"], 2);
    finish(&rig, stream);
    let parts = visual_parts(&request, "observe");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0], json!({"type":"text","text":"[seq=2 视频1]"}));
    assert_eq!(parts[1]["type"], "video_url");
    assert_eq!(parts[1]["fps"], 2);
    assert!(parts[1]["video_url"]["url"] == format!("data:video/mp4;base64,{encoded}"));
    let wire = request.to_string();
    assert_eq!(wire.matches(encoded).count(), 1);
    assert!(!wire.contains("private-fixture") && !wire.contains("untrusted.gif"));
}

#[cfg(feature = "parity-clock")]
#[test]
fn automatic_visual_unread_displaces_only_the_large_submitted_clip() {
    use video_fixtures::{clip, movie, padded};
    let (mut rig, rx) = fixture("visual-displace", 1);
    let fake = install_t249_fake_curl(&rig.root);
    arm_visual_capture(&rig);
    start_t249_candidate(&mut rig, &fake);
    let original = STANDARD
        .decode(include_str!("visual/sample.mp4.b64").trim())
        .unwrap();
    let earlier = padded(original, 6_500_000, 0);
    let later = padded(movie(41_000), 6_500_000, 1);
    rig.push(group_event(
        83611,
        1001,
        "tester",
        "",
        vec![
            directed(),
            text_seg("original proposal"),
            clip(&rig, 1, &earlier),
            photo("first.png"),
        ],
    ));
    let (first, stream) = rx.recv_timeout(LONG).expect("original proposal");
    let messages = first["messages"].as_array().unwrap();
    let wake = messages.last().unwrap();
    assert_eq!(wake["role"], "user");
    let parts = wake["content"].as_array().unwrap();
    assert_eq!(parts.len(), 5);
    assert!(parts[0]["text"]
        .as_str()
        .unwrap()
        .contains("original proposal"));
    assert_eq!(parts[1]["text"], "[seq=1 视频1]");
    assert_eq!(parts[3]["text"], "[seq=1 图片2]");
    assert_eq!(parts[4]["type"], "image_url");
    let uri = format!(
        "data:image/png;base64,{}",
        synthetic_still(image::ImageFormat::Png, 46)
    );
    assert_eq!(parts[4]["image_url"]["url"], uri);

    // The correction is read only after the peer received the first complete movie.
    // A third, too-short movie must leave both the correction and the small still intact.
    arrive(
        &rig,
        83612,
        2,
        vec![
            text_seg("corrected proposal"),
            clip(&rig, 2, &later),
            clip(&rig, 3, &movie(1999)),
        ],
    );
    calls(stream, vec![unread("read", GROUP_KEY, 1), read_state()]);
    let (next, stream) = rx.recv_timeout(LONG).expect("updated proposal");
    let row = &packet(&next, "read")["messages"][0];
    assert_eq!(row["seq"], 2);
    assert!(row["text"].as_str().unwrap().contains("corrected proposal"));
    assert_eq!(packet(&next, "state")["unreadCount"], 2);
    let group = &next["messages"].as_array().unwrap()[messages.len()..];
    assert_eq!(group.len(), 4);
    assert_eq!(group[0]["tool_calls"][0]["id"], "read");
    assert_eq!(group[0]["tool_calls"][1]["id"], "state");
    assert_eq!(group[1]["tool_call_id"], "read");
    assert_eq!(group[2]["tool_call_id"], "state");
    let kept = next["messages"][messages.len() - 1]["content"]
        .as_array()
        .unwrap();
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[0], parts[0]);
    assert_eq!(kept[1..3], parts[3..5]);
    assert!(kept[3]["text"].as_str().unwrap().contains("seq=1 附件1"));
    let update = visual_parts(&next, "state");
    assert_eq!(update.len(), 3);
    assert_eq!(update[0]["text"], "[seq=2 视频1]");
    assert!(update[2]["text"].as_str().unwrap().contains("seq=2 附件2"));
    finish(&rig, stream);
    assert!(wait_for(LONG, || stage(&rig, 83611) == "handled"
        && stage(&rig, 83612) == "handled"));
    let events = stop_and_read_history(&mut rig);
    assert!(events.contains("original proposal") && events.contains("corrected proposal"));
    assert!(!events.contains("private-fixture") && !events.contains("untrusted.gif"));
    let mut total = 0;
    for (request, part, source, file) in [
        (&first, &parts[2], earlier, "earlier.mp4"),
        (&next, &update[1], later, "later.mp4"),
    ] {
        assert_eq!(request["model"], "qwen4-max");
        let wire = request.to_string();
        assert_eq!(wire.matches("data:video/").count(), 1);
        assert_eq!(wire.matches("data:image/").count(), 1);
        assert!(!wire.contains("private-fixture") && !wire.contains("untrusted.gif"));
        assert_eq!(part["type"], "video_url");
        assert_eq!(part["fps"], 2);
        let data = part["video_url"]["url"]
            .as_str()
            .unwrap()
            .strip_prefix("data:video/mp4;base64,")
            .unwrap();
        assert_eq!(data.len(), 8_666_668);
        assert!(!events.contains(&data[..64]));
        total += data.len();
        let captured = STANDARD.decode(data).unwrap();
        assert!(captured == source, "changed original {file}");
        media_fixtures::evidence(file, &captured);
    }
    let limit = 16 * 1024 * 1024;
    assert!(total > limit);
    assert_eq!(lock(&rig.model.requests).len(), 2);
    let largest = rig.model.largest_peer_body.load(Ordering::Relaxed);
    assert!((8_666_668..=limit).contains(&largest), "{largest}");
    assert_eq!(rig.gateway_calls("get_image"), 1);
    for id in 1..=3 {
        let reads = fs::read_to_string(rig.root.join(format!("fake-bin/clip-{id}.read"))).unwrap();
        assert_eq!(reads, "read\n");
    }
}

#[test]
fn automatic_visual_wait_covers_an_urgent_arrival_once_after_a_successful_send() {
    let (mut rig, rx) = fixture("visual-urgent", 1);
    let stream = begin(&mut rig, &rx);
    calls(stream, vec![send("sent", GROUP_KEY, "ready")]);
    let (sent, stream) = rx.recv_timeout(LONG).expect("send result");
    assert_eq!(packet(&sent, "sent")["sent"], 1);
    pending_wait(&rig, stream);
    let arrival = group_event(
        83503,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("urgent update"), photo("second.png")],
    );
    rig.push(arrival.clone());
    rig.push(arrival);
    let (request, stream) = rx.recv_timeout(LONG).expect("urgent wait continuation");
    let wait = packet(&request, "observe");
    assert_eq!(wait["newMessages"][0]["messageId"], "83503", "{wait}");
    // The confirmed send occupies sequence 2.
    assert_eq!(wait["newMessages"][0]["seq"], 3);
    assert_eq!(wait["readThroughSeq"], 3);
    assert_eq!(stage(&rig, 83503), "received");
    finish(&rig, stream);
    assert!(wait_for(LONG, || hf129_decisions(&rig)
        .iter()
        .any(|r| r["reason"] == "covered" && r["seq"] == 3)));
    assert_eq!(stage(&rig, 83503), "handled");
    assert_eq!(rig.texts_to(GROUP_KEY), ["ready"]);
    assert_eq!(lock(&rig.model.requests).len(), 3);
    originals(&request, "observe", &[("[seq=3 图片1]", 52)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

fn read_state() -> Call {
    (
        "state".into(),
        "qq_social_state".into(),
        json!({"key":GROUP_KEY,"token":""}),
    )
}

#[test]
fn automatic_visual_unread_binds_idless_rows_to_their_complete_tool_group() {
    let (mut rig, rx) = fixture("visual-unread", 1);
    let stream = begin(&mut rig, &rx);
    let mut arrival = group_event(
        83504,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("same caption"), photo("first.png")],
    );
    arrival.as_object_mut().unwrap().remove("message_id");
    rig.push(arrival);
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    calls(stream, vec![recent()]);
    let (history, stream) = rx.recv_timeout(LONG).expect("recent history");
    assert_eq!(packet(&history, "history")["messages"][0]["seq"], 2);
    // The console has covered the urgent sequence, but a history query cannot supply a visual.
    let state = rig.data_json("social-v2.json");
    let turn = rig
        .ledger()
        .into_iter()
        .find(|r| r["k"] == "begun")
        .unwrap();
    let (status, evidence) = rig.console(
        "POST",
        "/api/socialV2/wake-snapshot",
        Some(&json!({
            "key":GROUP_KEY,"token":state["conversations"][GROUP_KEY]["agentToken"],
            "turnId":turn["turn"],"readOnly":true
        })),
    );
    assert_eq!(status, 200);
    assert!(evidence["urgentDeliveredSeqs"]
        .as_array()
        .unwrap()
        .contains(&json!(2)));
    assert!(!history.to_string().contains("data:image/"));
    assert_eq!(rig.gateway_calls("get_image"), 0);

    calls(stream, vec![unread("read", GROUP_KEY, 1), read_state()]);
    let (first, stream) = rx.recv_timeout(LONG).expect("first unread result");
    assert_eq!(packet(&first, "read")["messages"][0]["seq"], 2);
    assert_eq!(packet(&first, "state")["unreadCount"], 2);
    let messages = first["messages"].as_array().unwrap();
    let read = messages
        .iter()
        .position(|m| m["tool_call_id"] == "read")
        .unwrap();
    assert_eq!(messages[read - 1]["tool_calls"][0]["id"], "read");
    assert_eq!(messages[read - 1]["tool_calls"][1]["id"], "state");
    assert_eq!(messages[read + 1]["tool_call_id"], "state");
    assert_eq!(messages[read + 1]["role"], "tool");

    rig.push(group_event(
        83505,
        1001,
        "tester",
        "",
        vec![text_seg("same caption"), photo("second.png")],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 3));
    // A read-only ID may be reused in another assistant group.
    calls(stream, vec![unread("read", GROUP_KEY, 1)]);
    let (again, stream) = rx.recv_timeout(LONG).expect("second unread result");
    let rows = packet(&again, "read");
    assert_eq!(rows["messages"][0]["seq"], 2);
    assert_eq!(rows["messages"][1]["seq"], 3);
    let messages = again["messages"].as_array().unwrap();
    let second = messages
        .iter()
        .rposition(|m| m["tool_call_id"] == "read")
        .unwrap();
    assert_eq!(messages[second - 1]["tool_calls"][0]["id"], "read");
    assert_eq!(
        messages[second - 1]["tool_calls"].as_array().unwrap().len(),
        1
    );
    assert_eq!(messages[read + 1]["tool_call_id"], "state");
    finish(&rig, stream);
    originals(&first, "state", &[("[seq=2 图片1]", 46)]);
    originals(&again, "state", &[("[seq=2 图片1]", 46)]);
    originals(&again, "read", &[("[seq=3 图片1]", 52)]);
    assert_eq!(rig.gateway_calls("get_image"), 2);
}

#[test]
fn automatic_visual_revision_supersedes_the_held_reply_before_sending_once() {
    let key = "private:7707";
    let (mut rig, rx) = fixture("visual-revision", 8000);
    rig.start();
    rig.push(private_event(
        83506,
        STRANGER,
        "tester",
        vec![text_seg("text only opening")],
    ));
    let (opening, stream) = rx.recv_timeout(LONG).expect("private opening");
    assert!(!opening.to_string().contains("data:image/"));
    calls(stream, vec![send("draft", key, "stale draft")]);
    assert!(
        wait_for(LONG, || rig.gateway_calls("set_input_status") > 0),
        "no typing hold"
    );
    rig.push(private_event(
        83507,
        STRANGER,
        "tester",
        vec![text_seg("private update"), photo("first.png")],
    ));
    let (revision, stream) = rx.recv_timeout(LONG).expect("held reply revision");
    let held = packet(&revision, "draft");
    assert_eq!(held["reviseRequired"], true, "{held}");
    assert_eq!(held["sent"], 0);
    assert_eq!(held["newMessages"][0]["seq"], 2);
    assert!(rig.texts_to(key).is_empty());
    calls(stream, vec![send("revised", key, "updated reply")]);
    let (sent, stream) = rx.recv_timeout(LONG).expect("revised send");
    assert_eq!(packet(&sent, "revised")["sent"], 1);
    finish(&rig, stream);
    assert_eq!(rig.texts_to(key), ["updated reply"]);
    originals(&revision, "draft", &[("[seq=2 图片1]", 46)]);
    originals(&sent, "draft", &[("[seq=2 图片1]", 46)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_cancel_discards_an_inflight_unread_download() {
    let (mut rig, rx) = fixture("visual-cancel", 1);
    lock(&rig.gateway).hold_images = true;
    let stream = begin(&mut rig, &rx);
    rig.push(group_event(
        83509,
        1001,
        "tester",
        "",
        vec![text_seg("withdrawn update"), photo("ticket24-hold.gif")],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    calls(stream, vec![unread("read", GROUP_KEY, 1)]);
    assert!(wait_for(LONG, || rig.gateway_calls("get_image") > 0
        || lock(&rig.model.requests).len() > 1));
    let started = rig.gateway_calls("get_image");
    let (status, reset) = rig.console("POST", "/api/socialV2/reset", Some(&json!({})));
    lock(&rig.gateway).hold_images = false;
    assert_eq!(status, 200, "{reset}");
    assert_eq!(started, 1, "unread result skipped the live acquisition");
    assert!(wait_for(LONG, || rig
        .ledger()
        .iter()
        .any(|r| r["k"] == "ended" && r["outcome"] == "cancelled")));
    rig.push(group_event(
        83510,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("fresh generation")],
    ));
    let (next, stream) = rx.recv_timeout(LONG).expect("wake after cancellation");
    let wire = next.to_string();
    assert!(
        wire.contains("fresh generation")
            && !wire.contains("withdrawn update")
            && !wire.contains("data:image/")
    );
    finish(&rig, stream);
    assert_eq!(rig.gateway_calls("get_image"), 1);
    assert!(rig.texts_to(GROUP_KEY).is_empty());
}

#[test]
fn visual_submission_trace_rejects_untrusted_fields() {
    assert!(visual_read_code(b"visual_read sql_retry ready revoked").is_some());
    for line in [
        "visual_read direct config unavailable secret",
        "visual_read direct https://private.invalid unavailable",
        "visual_read direct sql unavailable\\fixture",
        "message visual_read direct ready allowed",
        "visual_read token ready allowed",
    ] {
        assert!(visual_read_code(line.as_bytes()).is_none());
    }
}

#[test]
fn visual_console_startup_redaction_omits_raw_stderr() {
    let message = console_fixture::startup_exhausted_message(
        true,
        3,
        &["attempt 1: child 99 port 12345".into()],
        "private-sentinel-stderr",
    );
    assert!(!message.contains("private-sentinel-stderr"));
    assert!(!message.contains("12345"));
    assert!(!message.contains("child 99"));
}

fn traced_opening(label: &str) -> (Rig, Requests, Receiver<String>, TcpStream) {
    let (tx, trace) = channel();
    let (mut rig, rx) = configured_with_trace(label, 1, Some(tx), |_| {});
    let stream = begin(&mut rig, &rx);
    require_allowed_read(&trace);
    (rig, rx, trace, stream)
}

fn require_allowed_read(trace: &Receiver<String>) {
    if cfg!(all(debug_assertions, feature = "parity-clock")) {
        let code = trace
            .recv_timeout(Duration::from_secs(3))
            .expect("missing final read evidence");
        assert!(
            code.ends_with(" ready allowed") && trace.try_recv().is_err(),
            "ambiguous final read"
        );
    }
}

fn received(rx: &Requests, trace: &Receiver<String>) -> (Value, TcpStream) {
    let request = rx.recv_timeout(LONG).unwrap_or_else(|_| {
        let mut codes = trace.try_iter();
        let stage = match (codes.next(), codes.next()) {
            (Some(code), None) => code,
            _ => "unknown".into(),
        };
        panic!("continuation missing, final read {stage}");
    });
    require_allowed_read(trace);
    request
}

fn require_unread(request: &Value, key: &str) {
    let read = packet(request, "read");
    assert!(
        read["key"] == key
            && read["messages"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1)
    );
    let row = &read["messages"][0];
    assert!(row["seq"] == 2 && row["messageId"] == "83511");
}

#[test]
fn visual_submission_unavailable_refuses_continuation() {
    denied_continuation(false);
}

#[test]
fn visual_submission_withdrawn_allows_text_only() {
    denied_continuation(true);
}

fn denied_continuation(withdraw: bool) {
    let (mut rig, rx, trace, stream) = traced_opening("visual-denied");
    arrive(
        &rig,
        83511,
        2,
        vec![text_seg("same caption"), photo("first.png")],
    );
    let before = rig.ledger();
    let turn = &before
        .iter()
        .find(|r| r["k"] == "begun" && r["key"] == GROUP_KEY)
        .expect("no opening turn")["turn"];
    let ended = |r: &Value| r["k"] == "ended" && r["turn"] == *turn;
    assert!(turn.is_string() && !before.iter().any(ended));
    assert!(lock(&rig.model.requests).len() == 1);
    if withdraw {
        let setting = "conversation.automaticVisualInput";
        let (status, reply) = rig.console(
            "POST",
            "/api/settings/conversation/set",
            Some(&json!({"conversation":GROUP_KEY,"setting":setting,"value":false})),
        );
        assert!(
            status == 200
                && reply["ok"] == true
                && reply["conversation"] == GROUP_KEY
                && reply["setting"] == setting
                && reply["value"] == false
                && reply["changed"] == true
        );
    } else {
        assert!(fs::write(rig.root.join("config/config.json"), b"bad").is_ok());
    }
    calls(stream, vec![unread("read", GROUP_KEY, 1)]);
    let mut submitted = false;
    assert!(
        wait_for(LONG, || {
            assert!(
                matches!(rig.candidate.as_mut().unwrap().try_wait(), Ok(None)),
                "candidate stopped"
            );
            if let Ok((request, mut response)) = rx.try_recv() {
                assert!(withdraw && !submitted, "unexpected continuation");
                require_unread(&request, GROUP_KEY);
                without_visual(&request);
                assert!(!request
                    .to_string()
                    .contains(&synthetic_still(image::ImageFormat::Png, 46)));
                write_sse_text(&mut response, "done");
                submitted = true;
            }
            rig.ledger().iter().any(ended)
        }),
        "missing terminal event"
    );
    assert!(
        matches!(rig.candidate.as_mut().unwrap().try_wait(), Ok(None)),
        "candidate stopped"
    );
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) && submitted == withdraw
    );
    let terminal = rig.ledger();
    let outcome = &terminal
        .iter()
        .find(|r| ended(r))
        .expect("lost terminal event")["outcome"];
    if withdraw {
        assert!(*outcome == "completed");
    } else {
        assert!(*outcome == "failed" || *outcome == "cancelled");
    }
    assert!(lock(&rig.model.requests).len() == 1 + usize::from(withdraw));
    if withdraw {
        require_allowed_read(&trace);
    }
}

#[test]
fn automatic_visual_unread_separates_conversations_with_matching_ids_and_sequences() {
    let (rig, rx, trace, first) = traced_opening("visual-scope");
    let other = |mut event: Value| {
        event["group_id"] = json!(420043);
        event
    };
    rig.push(other(group_event(
        83501,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("second opening")],
    )));
    let (opening, second) = rx.recv_timeout(LONG).expect("other group wake");
    assert!(extract_user_prompt(&opening)
        .text
        .contains("second opening"));
    assert!(!opening.to_string().contains("data:image/"));
    require_allowed_read(&trace);
    let event = |file: &str| {
        group_event(
            83511,
            1001,
            "tester",
            "",
            vec![text_seg("same caption"), photo(file)],
        )
    };
    rig.push(event("first.png"));
    rig.push(other(event("second.png")));
    let other_key = "group:420043";
    assert!(wait_for(LONG, || {
        let state = rig.data_json("social-v2.json");
        [GROUP_KEY, other_key]
            .iter()
            .all(|key| state["conversations"][*key]["lastUnreadSeq"] == 2)
    }));
    calls(first, vec![unread("read", GROUP_KEY, 1)]);
    let (a, mut first) = received(&rx, &trace);
    require_unread(&a, GROUP_KEY);
    calls(second, vec![unread("read", other_key, 1)]);
    let (b, mut second) = received(&rx, &trace);
    require_unread(&b, other_key);
    write_sse_text(&mut first, "done");
    write_sse_text(&mut second, "done");
    for (request, foreign) in [(&a, 52), (&b, 46)] {
        assert!(!request
            .to_string()
            .contains(&synthetic_still(image::ImageFormat::Png, foreign)));
    }
    originals(&a, "read", &[("[seq=2 图片1]", 46)]);
    originals(&b, "read", &[("[seq=2 图片1]", 52)]);
    assert_eq!(a.to_string().matches("data:image/").count(), 1);
    assert_eq!(b.to_string().matches("data:image/").count(), 1);
    assert_eq!(rig.gateway_calls("get_image"), 2);
}

// Wait for admission before changing live settings or issuing a read.
fn arrive(rig: &Rig, id: i64, seq: i64, segments: Vec<Value>) {
    rig.push(group_event(id, 1001, "tester", "", segments));
    assert!(wait_for(LONG, || rig.data_json("social-v2.json")
        ["conversations"][GROUP_KEY]["lastUnreadSeq"]
        == seq));
}

fn read_after(rx: &Requests, stream: TcpStream, id: &str, after: i64) -> (Value, TcpStream) {
    calls(stream, vec![unread(id, GROUP_KEY, after)]);
    rx.recv_timeout(LONG).expect("unread continuation")
}

fn without_visual(request: &Value) {
    let wire = request.to_string();
    assert!(
        !wire.contains("data:image/")
            && !wire.contains("[seq=")
            && !wire.contains("部分图片或视频不可用")
            && !wire.contains("不可用或超出请求限制")
    );
    assert!(request["messages"].as_array().unwrap().last().unwrap()["role"] == "tool");
}

#[test]
fn automatic_visual_unread_reset_cannot_restore_earlier_receipts() {
    let (mut rig, rx) = fixture("visual-read-reset", 1);
    let stream = begin(&mut rig, &rx);
    arrive(
        &rig,
        83521,
        2,
        vec![text_seg("earlier"), photo("first.png")],
    );
    let (first, stream) = read_after(&rx, stream, "before", 1);
    assert_eq!(packet(&first, "before")["messages"][0]["seq"], 2);
    let before = rig.gateway_calls("get_image");

    arrive(
        &rig,
        83522,
        3,
        vec![text_seg("pending"), photo("second.png")],
    );
    for action in ["set", "reset"] {
        let mut body =
            json!({"conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput"});
        if action == "set" {
            body["value"] = json!(false);
        }
        let (status, reply) = rig.console(
            "POST",
            &format!("/api/settings/conversation/{action}"),
            Some(&body),
        );
        assert_eq!(status, 200, "{reply}");
    }
    let (after, stream) = read_after(&rx, stream, "after", 1);
    let rows = packet(&after, "after");
    assert_eq!(rows["messages"][0]["seq"], 2);
    assert_eq!(rows["messages"][1]["seq"], 3);
    assert_eq!(rig.gateway_calls("get_image"), before);
    without_visual(&after);
    finish(&rig, stream);
    originals(&first, "before", &[("[seq=2 图片1]", 46)]);
    assert_eq!(before, 1);
}

#[test]
fn automatic_visual_unread_without_inline_wake_excludes_filtered_rows() {
    let (mut rig, rx) = configured("visual-unread-inline-off", 1, |cfg| {
        cfg["socialV2"]["context"] =
            json!({"inlineWakeMessages":false,"stripFromModelText":["hidden-caption"]});
    });
    rig.start();
    rig.push(group_event(
        83523,
        1001,
        "tester",
        "",
        vec![directed(), text_seg("not inlined")],
    ));
    let (opening, stream) = rx.recv_timeout(LONG).expect("opening without rows");
    assert!(!extract_user_prompt(&opening).text.contains("not inlined"));
    arrive(
        &rig,
        83524,
        2,
        vec![text_seg("hidden-caption"), photo("first.png")],
    );
    arrive(
        &rig,
        83525,
        3,
        vec![text_seg("read this one"), photo("second.png")],
    );
    let (request, stream) = read_after(&rx, stream, "visible", 1);
    let rows = packet(&request, "visible");
    assert_eq!(rows["messages"][0]["seq"], 2);
    assert_eq!(rows["messages"][1]["seq"], 3);
    let wire = request.to_string();
    assert!(wire.contains("read this one") && !wire.contains("hidden-caption"));
    assert!(!wire.contains("seq=2") && !wire.contains("不可用或超出请求限制"));
    finish(&rig, stream);
    originals(&request, "visible", &[("[seq=3 图片1]", 52)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_unread_distinguishes_tool_clipping_from_a_complete_list_preview() {
    let (mut rig, rx) = configured("visual-read-clipping", 1, |cfg| {
        cfg["harness"]["toolResultChars"] = json!(1000)
    });
    let stream = begin(&mut rig, &rx);
    arrive(&rig, 83526, 2, vec![text_seg(&"x".repeat(190))]);
    let caption = format!("picture start {} picture end", "y".repeat(500));
    arrive(&rig, 83527, 3, vec![photo("first.png"), text_seg(&caption)]);
    let (clipped, stream) = read_after(&rx, stream, "clipped", 1);
    let result = outcome(&clipped, "clipped");
    let shown = result["content"][0]["text"].as_str().unwrap();
    assert!(
        shown.contains("picture start") && !shown.contains("picture end"),
        "{shown}"
    );
    assert!(result["content"][1]["text"]
        .as_str()
        .unwrap()
        .contains("Tool result too long"));
    without_visual(&clipped);
    assert_eq!(rig.gateway_calls("get_image"), 0);
    let (whole, stream) = read_after(&rx, stream, "whole", 2);
    let rows = packet(&whole, "whole");
    let row = &rows["messages"][0];
    assert_eq!(row["seq"], 3);
    assert_eq!(row["textTruncated"], true);
    assert!(row["text"]
        .as_str()
        .unwrap()
        .contains("[图片]picture start"));
    assert!(row["tail"].as_str().unwrap().ends_with("picture end"));
    assert_eq!(row["media"][0]["kind"], "image");
    finish(&rig, stream);
    originals(&whole, "whole", &[("[seq=3 图片1]", 46)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[cfg(feature = "parity-clock")]
#[test]
fn automatic_visual_unread_long_previews_require_an_explicit_attachment() {
    let (mut rig, rx) = fixture("visual-preview", 1);
    let fake = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake);
    let stream = opening(&rig, &rx);
    let video = STANDARD
        .decode(include_str!("visual/sample.mp4.b64").trim())
        .unwrap();
    let caption = text_seg(&format!("{} end", "x".repeat(250)));
    arrive(
        &rig,
        83533,
        2,
        vec![
            text_seg(&"a".repeat(250)),
            video_fixtures::clip(&rig, 1, &video),
            caption.clone(),
        ],
    );
    arrive(
        &rig,
        83534,
        3,
        vec![
            text_seg(&format!("literal [视频] {}", "b".repeat(250))),
            video_fixtures::clip(&rig, 2, &video),
            photo("second.png"),
            caption,
        ],
    );
    let (request, stream) = read_after(&rx, stream, "preview", 1);
    let rows = packet(&request, "preview");
    let rows = rows["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["textTruncated"], true);
        assert!(row["tail"].as_str().unwrap().ends_with(" end"));
    }
    assert!(!rows[0].to_string().contains("[视频]"));
    assert!(rows[0].get("media").is_none());
    assert!(rows[1]["text"].as_str().unwrap().contains("literal [视频]"));
    assert_eq!(rows[1]["media"], json!([{"kind":"image","index":1}]));
    finish(&rig, stream);
    for id in [1, 2] {
        assert!(
            !rig.root.join(format!("fake-bin/clip-{id}.read")).exists(),
            "fetched hidden video {id}"
        );
    }
    let wire = request.to_string();
    assert!(!wire.contains("data:video/") && !wire.contains("private-fixture"));
    assert!(!wire.contains("[seq=2") && !wire.contains("部分图片或视频不可用"));
    originals(&request, "preview", &[("[seq=3 图片1]", 52)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_unread_revocation_preserves_an_independent_wait() {
    let (mut rig, rx) = fixture("visual-read-revoked", 1);
    let stream = begin(&mut rig, &rx);
    arrive(
        &rig,
        83528,
        2,
        vec![text_seg("unread permission changed"), photo("first.png")],
    );
    for value in [false, true] {
        set_wake_fixture_setting(&rig, "socialV2.tools.getUnread", json!(value));
    }
    let (unread, stream) = read_after(&rx, stream, "read", 1);
    assert_eq!(packet(&unread, "read")["readThroughSeq"], 2);
    without_visual(&unread);
    assert_eq!(rig.gateway_calls("get_image"), 0);
    pending_wait(&rig, stream);
    arrive(
        &rig,
        83529,
        3,
        vec![
            directed(),
            text_seg("new wait arrival"),
            photo("second.png"),
        ],
    );
    let (wait, stream) = rx.recv_timeout(LONG).expect("independent wait");
    let result = packet(&wait, "observe");
    assert_eq!(result["newMessages"].as_array().unwrap().len(), 1);
    assert_eq!(result["newMessages"][0]["seq"], 3);
    finish(&rig, stream);
    originals(&wait, "observe", &[("[seq=3 图片1]", 52)]);
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_unread_refits_newest_with_one_slot_and_a_shared_byte_limit() {
    let (mut rig, rx) = configured("visual-read-limits", 1, |cfg| {
        cfg["socialV2"]["media"] = json!({"maxCount":1,"maxBytes":262_144})
    });
    let bmp = synthetic_still(image::ImageFormat::Bmp, 1500);
    let later = synthetic_still(image::ImageFormat::Bmp, 1800);
    let bytes = STANDARD.decode(&later).unwrap().len();
    assert!(bytes < 262_144 && bytes + STANDARD.decode(&bmp).unwrap().len() > 262_144);
    let old = bmp.clone();
    let replacement = synthetic_still(image::ImageFormat::Png, 52);
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        if action != "get_image" {
            return None;
        }
        let data = match body["file"].as_str()? {
            "first.bmp" => &old,
            "second.png" => &replacement,
            "last.bmp" => &later,
            _ => return None,
        };
        Some(json!({"status":"ok","retcode":0,"data":{"base64":data}}))
    }));
    let stream = begin(&mut rig, &rx);
    arrive(
        &rig,
        83530,
        2,
        vec![text_seg("initial"), photo("first.bmp")],
    );
    let (first, stream) = read_after(&rx, stream, "initial", 1);
    assert_eq!(packet(&first, "initial")["messages"][0]["seq"], 2);
    arrive(
        &rig,
        83531,
        3,
        vec![text_seg("replacement"), photo("second.png")],
    );
    let (second, stream) = read_after(&rx, stream, "newer", 2);
    assert_eq!(packet(&second, "newer")["messages"][0]["seq"], 3);
    let mut last = photo("last.bmp");
    last["data"]["file_size"] = json!(bytes);
    arrive(&rig, 83532, 4, vec![text_seg("over remaining limit"), last]);
    let (third, stream) = read_after(&rx, stream, "oversized", 3);
    assert_eq!(packet(&third, "oversized")["messages"][0]["seq"], 4);
    finish(&rig, stream);
    let parts = visual_parts(&first, "initial");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "[seq=2 图片1]");
    assert!(parts[1]["image_url"]["url"] == format!("data:image/bmp;base64,{bmp}"));
    for request in [&second, &third] {
        let wire = request.to_string();
        assert_eq!(wire.matches("data:image/").count(), 1);
        assert!(!wire.contains(&bmp) && !wire.contains("first.bmp") && !wire.contains("last.bmp"));
        originals(request, "newer", &[("[seq=3 图片1]", 52)]);
    }
    let omitted = visual_parts(&third, "oversized");
    assert_eq!(omitted.len(), 1);
    let notice = omitted[0]["text"].as_str().unwrap();
    assert!(notice.contains("seq=4 附件1") || notice.contains("部分图片或视频不可用"));
    assert_eq!(rig.gateway_calls("get_image"), 2);
}
