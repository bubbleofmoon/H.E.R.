//! Active Mimic turns observed at the QQ gateway and the model's HTTP connection.
use super::*;
use std::sync::mpsc::{channel, Receiver};

type Requests = Receiver<(Value, TcpStream)>;

fn fixture(label: &str, quiet: i64) -> (Rig, Requests) {
    let rig = Rig::new(
        label,
        Seed {
            mode: "mimic",
            config: json!({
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
            }),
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

fn unread(id: &str, key: &str) -> Call {
    (
        id.into(),
        "qq_get_unread_messages".into(),
        json!({"key":key,"token":"","afterSeq":1}),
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

fn packet(request: &Value, id: &str) -> Value {
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .expect("matching tool result");
    let outcome: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_ne!(outcome["isError"], true, "{outcome}");
    serde_json::from_str(outcome["content"][0]["text"].as_str().unwrap()).unwrap()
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
    assert_eq!(block["role"], "user");
    block["content"].as_array().unwrap()
}

fn originals(request: &Value, after: &str, expected: &[(&str, u32)]) {
    let parts = visual_parts(request, after);
    assert_eq!(parts.len(), 2 * expected.len());
    let body = request.to_string();
    for (pair, (label, width)) in parts.as_chunks::<2>().0.iter().zip(expected) {
        assert_eq!(pair[0], json!({"type":"text","text":label}));
        assert_eq!(pair[1]["type"], "image_url");
        let png = synthetic_still(image::ImageFormat::Png, *width);
        assert!(
            pair[1]["image_url"]["url"] == format!("data:image/png;base64,{png}"),
            "original bytes for {label}"
        );
        assert_eq!(body.matches(&png).count(), 1);
    }
    assert!(!body.contains("first.png") && !body.contains("second.png"));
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
    let capture_skipped = rig.root.join("data/upstream-capture/armed.json").exists()
        && !rig
            .root
            .join("data/upstream-capture/captured.json")
            .exists();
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
    assert!(events.contains("ordinary update"));
    assert!(
        !events.contains("data:image/")
            && !events.contains("[seq=2")
            && !events.contains("first.png")
    );
    drop(history);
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
    assert!(
        capture_skipped,
        "automatic visual input must skip diagnostic capture"
    );
}

#[cfg(feature = "parity-clock")]
#[test]
fn automatic_visual_wait_forwards_original_video_only_after_the_live_read() {
    use base64::{engine::general_purpose::STANDARD, Engine};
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

    let sibling = (
        "state".into(),
        "qq_social_state".into(),
        json!({"key":GROUP_KEY,"token":""}),
    );
    calls(stream, vec![unread("read", GROUP_KEY), sibling]);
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
    calls(stream, vec![unread("read", GROUP_KEY)]);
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
    calls(stream, vec![unread("read", GROUP_KEY)]);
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
fn automatic_visual_unread_separates_conversations_with_matching_ids_and_sequences() {
    let (mut rig, rx) = fixture("visual-scope", 1);
    let first = begin(&mut rig, &rx);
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
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 4));
    calls(first, vec![unread("read", GROUP_KEY)]);
    let (a, mut first) = rx.recv_timeout(LONG).expect("first group read");
    calls(second, vec![unread("read", "group:420043")]);
    let (b, mut second) = rx.recv_timeout(LONG).expect("other group read");
    write_sse_text(&mut first, "done");
    write_sse_text(&mut second, "done");
    for (request, key) in [(&a, GROUP_KEY), (&b, "group:420043")] {
        let read = packet(request, "read");
        assert_eq!(read["key"], key);
        assert_eq!(read["messages"][0]["seq"], 2);
        assert_eq!(read["messages"][0]["messageId"], "83511");
    }
    originals(&a, "read", &[("[seq=2 图片1]", 46)]);
    originals(&b, "read", &[("[seq=2 图片1]", 52)]);
    assert_eq!(a.to_string().matches("data:image/").count(), 1);
    assert_eq!(b.to_string().matches("data:image/").count(), 1);
    assert_eq!(rig.gateway_calls("get_image"), 2);
}
