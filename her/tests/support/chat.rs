// Shared fake OpenAI-compatible model, QQ gateway and selected-runtime process fixture.
#[path = "../../src/install_root.rs"]
mod install_root;
#[path = "console.rs"]
mod console_fixture;

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::{accept, Message};

const GROUP_ID: i64 = 420042;
const GROUP_KEY: &str = "group:420042";
const SELF_ID: i64 = 9001;
const OWNER: i64 = 8808;
const OWNER_KEY: &str = "private:8808";
const STRANGER: i64 = 7707;
const ONEBOT_TOKEN: &str = "ticket12-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket12-console-token-0001";
/// The conversations the candidate is told to serve (an isolated live runtime needs the explicit list).
const LIVE_GROUPS: &str = "group:420042,group:420043,group:999,private:8808,private:7707,private:5150";
const ACK: &str = "🤔 收到，正在思考…";
const LONG: Duration = Duration::from_secs(40);

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_millis() as i64
}

fn wait_for(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ───────────────────────── small HTTP helpers ─────────────────────────

struct HttpReq {
    request_line: String,
    #[allow(dead_code)] // Shared test support; not every integration test reads headers.
    headers: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Option<HttpReq> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(8))).ok()?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..count]);
        let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&bytes[..split]).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok()).flatten()
            })
            .unwrap_or(0);
        if bytes.len() >= split + 4 + length {
            return Some(HttpReq {
                request_line: head.lines().next()?.to_string(),
                headers: head,
                body: bytes[split + 4..split + 4 + length].to_vec(),
            });
        }
    }
}

fn respond(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = value.to_string();
    let text = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(text.as_bytes());
}

fn write_sse_text(stream: &mut TcpStream, text: &str) {
    let mut sse = String::new();
    if !text.is_empty() {
        let chunk = json!({
            "id": "fake-chat-1",
            "object": "chat.completion.chunk",
            "model": "ticket12-model",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
        });
        sse.push_str(&format!("data: {chunk}\n\n"));
    }
    let done = json!({
        "id": "fake-chat-1",
        "object": "chat.completion.chunk",
        "model": "ticket12-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    sse.push_str(&format!("data: {done}\n\ndata: [DONE]\n\n"));
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn write_sse_tool_calls(stream: &mut TcpStream, calls: Vec<(String, String, Value)>) {
    let mut sse = String::new();
    let encoded: Vec<Value> = calls
        .into_iter()
        .enumerate()
        .map(|(index, (id, name, args))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            })
        })
        .collect();
    let first = json!({
        "id": "fake-chat-1",
        "object": "chat.completion.chunk",
        "model": "ticket12-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": encoded}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-chat-1",
        "object": "chat.completion.chunk",
        "model": "ticket12-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    sse.push_str(&format!("data: {first}\n\ndata: {done}\n\ndata: [DONE]\n\n"));
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn http_call(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&Value>) -> Option<(u16, Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    let payload = body.map(Value::to_string).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(payload.as_bytes()).ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    Some((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

// ───────────────────────── fake marker-driven model ─────────────────────────

#[derive(Clone, Debug)]
struct PromptRec {
    text: String,
    #[allow(dead_code)] // Used by media tests in chat_mode_e2e.rs.
    images: Vec<String>,
}

struct ChatModel {
    /// A test may answer each captured request directly, including a tool continuation.
    peer: Mutex<Option<std::sync::mpsc::Sender<(Value, TcpStream)>>>,
    largest_peer_body: AtomicUsize,
    loop_fixture: Mutex<Option<(PathBuf, u16, Arc<Mutex<Gateway>>)>>,
    loop_results: Mutex<Vec<Value>>,
    requests: Mutex<Vec<Value>>,
    prompts: Mutex<Vec<PromptRec>>,
    preview_fault: Mutex<Option<String>>,
    release_slow: AtomicBool,
    stop: Arc<AtomicBool>,
    turn_no: AtomicUsize,
    loop123_pushed: AtomicBool,
}

impl ChatModel {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            peer: Mutex::new(None),
            largest_peer_body: AtomicUsize::new(0),
            loop_fixture: Mutex::new(None),
            loop_results: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            prompts: Mutex::new(Vec::new()),
            preview_fault: Mutex::new(None),
            release_slow: AtomicBool::new(false),
            stop,
            turn_no: AtomicUsize::new(0),
            loop123_pushed: AtomicBool::new(false),
        })
    }

    #[allow(dead_code)] // Used by chat_mode_e2e.rs tests.
    fn prompts(&self) -> Vec<PromptRec> {
        lock(&self.prompts).clone()
    }
}

fn extract_user_prompt(body: &Value) -> PromptRec {
    let last_user = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|m| m["role"] == "user");
    let Some(msg) = last_user else {
        return PromptRec { text: String::new(), images: Vec::new() };
    };
    if let Some(s) = msg["content"].as_str() {
        return PromptRec { text: s.to_string(), images: Vec::new() };
    }
    let mut text = String::new();
    let mut images = Vec::new();
    for block in msg["content"].as_array().into_iter().flatten() {
        if let Some(t) = block["text"].as_str() {
            text.push_str(t);
        }
        if let Some(url) = block.pointer("/image_url/url").and_then(Value::as_str) {
            images.push(url.to_string());
        }
    }
    PromptRec { text, images }
}

fn serve_chat_model_conn(model: Arc<ChatModel>, mut stream: TcpStream) {
    let Some(req) = read_request(&mut stream) else { return };
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    lock(&model.requests).push(body.clone());
    if let Some(peer) = lock(&model.peer).as_ref() {
        model.largest_peer_body.fetch_max(req.body.len(), Ordering::Relaxed);
        peer.send((body, stream)).expect("model peer");
        return;
    }

    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let last_role = messages.last().and_then(|m| m["role"].as_str()).unwrap_or("");
    let prompt_rec = extract_user_prompt(&body);
    let prompt = prompt_rec.text.clone();

    if last_role == "tool" {
        let last_msg = messages.last().unwrap();
        let call_id = last_msg["tool_call_id"].as_str().unwrap_or("");
        let content_str = last_msg["content"].as_str().unwrap_or("");
        let content_json: Value = serde_json::from_str::<Value>(content_str)
            .ok()
            .and_then(|v| {
                v.pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str(s).ok())
                    .or(Some(v))
            })
            .unwrap_or(Value::Null);

        if call_id.starts_with("loop123-") {
            lock(&model.loop_results).push(json!({"callId": call_id, "result": content_json}));
            if call_id == "loop123-wait0" {
                if !model.loop123_pushed.swap(true, Ordering::SeqCst) {
                    if let Some((root, _, gateway)) = lock(&model.loop_fixture).clone() {
                        let before = fs::read(root.join("data/social-v2.json"))
                            .ok()
                            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                            .and_then(|v| v["conversations"][GROUP_KEY]["lastUnreadSeq"].as_i64())
                            .unwrap_or(0);
                        lock(&gateway).queue.push_back(group_event(
                            123002,
                            1001,
                            "tester",
                            "",
                            vec![text_seg("still talking after observation")],
                        ));
                        let _ = wait_for(LONG, || {
                            fs::read(root.join("data/social-v2.json"))
                                .ok()
                                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                                .and_then(|v| v["conversations"][GROUP_KEY]["lastUnreadSeq"].as_i64())
                                .unwrap_or(0)
                                > before
                        });
                    }
                }
                let idx = lock(&model.loop_results).len();
                write_sse_tool_calls(
                    &mut stream,
                    vec![(
                        format!("loop123-send-{idx}"),
                        "qq_send_message".into(),
                        json!({"key": GROUP_KEY, "token": "", "messages": ["[表情28]"]}),
                    )],
                );
                return;
            }
            if call_id.starts_with("loop123-send-") {
                let idx = lock(&model.loop_results).len();
                write_sse_tool_calls(
                    &mut stream,
                    vec![(
                        format!("loop123-wait-{idx}"),
                        "qq_wait_for_messages".into(),
                        json!({"key": GROUP_KEY, "token": "", "purpose": "reply", "quietMs": 0, "timeoutMs": 100}),
                    )],
                );
                return;
            }
            if call_id.starts_with("loop123-wait-") {
                let idx = lock(&model.loop_results).len();
                write_sse_tool_calls(
                    &mut stream,
                    vec![(
                        format!("loop123-mark-{idx}"),
                        "qq_mark_read".into(),
                        json!({"key": GROUP_KEY, "token": "", "throughSeq": 0}),
                    )],
                );
                return;
            }
            if call_id.starts_with("loop123-mark-") {
                if content_json["nextAction"] == "end_turn" {
                    write_sse_text(&mut stream, "synthetic reply");
                } else {
                    let idx = lock(&model.loop_results).len();
                    write_sse_tool_calls(
                        &mut stream,
                        vec![(
                            format!("loop123-send-{idx}"),
                            "qq_send_message".into(),
                            json!({"key": GROUP_KEY, "token": "", "messages": ["[表情28]"]}),
                        )],
                    );
                }
                return;
            }
        }
        if call_id == "toolok" {
            write_sse_text(&mut stream, "closing text that must be suppressed");
            return;
        }
        if call_id == "toolerr" {
            write_sse_text(&mut stream, "tool failed reply");
            return;
        }
        if call_id == "hf129-reminder-wait" {
            if let Some((root, _, _)) = lock(&model.loop_fixture).clone() {
                fs::write(
                    root.join("hf129-reminder-read"),
                    serde_json::to_vec(&content_json).unwrap(),
                )
                .unwrap();
                let _ = wait_for(LONG, || root.join("hf129-reminder-release").exists() || model.stop.load(Ordering::SeqCst));
            }
            write_sse_text(&mut stream, "synthetic reply");
            return;
        }
        if call_id == "hf129-followup-unread" {
            if let Some((root, _, _)) = lock(&model.loop_fixture).clone() {
                fs::write(root.join("hf129-followup-read"), content_str).unwrap();
            }
            write_sse_text(&mut stream, "synthetic reply");
            return;
        }
        write_sse_text(&mut stream, "synthetic reply");
        return;
    }

    lock(&model.prompts).push(prompt_rec);
    let turn = model.turn_no.fetch_add(1, Ordering::SeqCst) + 1;

    if let Some(fault) = lock(&model.preview_fault).clone() {
        respond(&mut stream, 500, &json!({"error": {"message": fault}}));
        return;
    }
    let req_model = body["model"].as_str().unwrap_or("");
    if prompt.contains("#FAIL#") || req_model == "bad-model" {
        respond(&mut stream, 500, &json!({"error": {"code": "boom", "message": "model exploded at C:\\internal\\secret"}}));
        return;
    }
    if prompt.contains("#SLOW#") {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !model.stop.load(Ordering::SeqCst) {
            if model.release_slow.load(Ordering::SeqCst) {
                let slow_reply = if prompt.contains("#GUARD88#") {
                    concat!("文件在 C:\\", "Users\\tester\\secret.txt，密码：qwerty123")
                } else {
                    "late slow reply"
                };
                let done = json!({
                    "id": "fake-chat-slow",
                    "object": "chat.completion.chunk",
                    "model": "ticket12-model",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": slow_reply}, "finish_reason": "stop"}]
                });
                let _ = stream.write_all(format!("data: {done}\n\ndata: [DONE]\n\n").as_bytes());
                return;
            }
            if stream.write_all(b": keepalive\n\n").is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(80));
        }
        return;
    }
    if prompt.contains("#LOOP123#") {
        write_sse_tool_calls(
            &mut stream,
            vec![(
                "loop123-wait0".into(),
                "qq_wait_for_messages".into(),
                json!({"key": GROUP_KEY, "token": "", "purpose": "reply", "quietMs": 0, "timeoutMs": 100}),
            )],
        );
        return;
    }
    if prompt.contains("【提醒】") {
        if let Some((root, _, _)) = lock(&model.loop_fixture)
            .clone()
            .filter(|(r, _, _)| r.file_name().unwrap().to_string_lossy().contains("hf129-reminder"))
        {
            let _ = root;
            write_sse_tool_calls(
                &mut stream,
                vec![(
                    "hf129-reminder-wait".into(),
                    "qq_wait_for_messages".into(),
                    json!({"key": GROUP_KEY, "token": "", "purpose": "messages", "timeoutMs": 1}),
                )],
            );
            return;
        }
    }
    if prompt.contains("#HOLD129#") {
        if let Some((root, _, _)) = lock(&model.loop_fixture).clone() {
            let name = root.file_name().unwrap().to_string_lossy().to_string();
            let _ = wait_for(LONG, || root.join("hf129-release").exists() || model.stop.load(Ordering::SeqCst));
            if turn == 1 && name.contains("hf129-fix1-stream") {
                respond(&mut stream, 500, &json!({"error": {"code": "boom", "message": "synthetic stream break"}}));
                return;
            }
            if turn == 1 && name.contains("hf129-fix1-replacement") {
                respond(&mut stream, 500, &json!({"error": {"code": "boom", "message": "synthetic model failure"}}));
                return;
            }
            if turn > 1 {
                write_sse_tool_calls(
                    &mut stream,
                    vec![(
                        "hf129-followup-unread".into(),
                        "qq_get_unread_messages".into(),
                        json!({"key": GROUP_KEY, "token": ""}),
                    )],
                );
                return;
            }
        }
        write_sse_text(&mut stream, "synthetic reply");
        return;
    }
    if prompt.contains("#PRIV_TOOLOK#") || prompt.contains("#PRIV_TOOLERR#") {
        let bad = prompt.contains("#PRIV_TOOLERR#");
        let args = if bad {
            json!({"userId": "", "message": "bad", "token": ""})
        } else {
            json!({"userId": OWNER.to_string(), "message": "已发送", "token": ""})
        };
        write_sse_tool_calls(
            &mut stream,
            vec![(
                if bad { "toolerr" } else { "toolok" }.into(),
                "qq_send_private_message".into(),
                args,
            )],
        );
        return;
    }
    if prompt.contains("#TOOLOK#") || prompt.contains("#TOOLERR#") {
        let bad = prompt.contains("#TOOLERR#");
        let args = if bad {
            json!({"key": GROUP_KEY, "token": "", "messages": ["bad"]})
        } else {
            json!({"key": GROUP_KEY, "token": "", "messages": ["已发送"]})
        };
        write_sse_tool_calls(
            &mut stream,
            vec![(
                if bad { "toolerr" } else { "toolok" }.into(),
                "qq_send_message".into(),
                args,
            )],
        );
        return;
    }

    let mut reply = String::from("synthetic reply");
    if prompt.contains("#WRAPPEDLF128#") {
        reply = "prefix known-session- \n token-128 suffix".into();
    } else if prompt.contains("#WRAPPEDCRLF128#") {
        reply = "prefix known-session- \r\n token-128 suffix".into();
    } else if prompt.contains("#REPEAT128#") {
        reply = "known-session-token-128 plus known-session-token-128".into();
    } else if prompt.contains("#TOKEN128#") {
        reply = format!("{}known-session-token-128 trailing", "x".repeat(70));
    } else if prompt.contains("#SHAPE128#") {
        reply = format!(
            "{}{} trailing",
            "x".repeat(70),
            ["012345", "6789abcdef012345", "6789abcdef012345", "6789abcdef"].concat()
        );
    } else if prompt.contains("#THOUGHT128#") {
        reply = "thought\nprivate plan that should not be in the summary\n\npublic final128".into();
    } else if prompt.contains("#MD#") {
        reply = "**加粗** 和 [链接](http://example.invalid/x)\n# 标题\n- 条目".into();
    } else if prompt.contains("#URLSPLIT15#") {
        reply = "甲，乙，https://example.invalid/long-path，尾".into();
    } else if prompt.contains("#SPLIT15#") {
        reply = "第一句 hello world 第二句".into();
    } else if prompt.contains("#SUMMARY124#") {
        reply = "前[表情:给你 糖]后".into();
    } else if prompt.contains("#FACEBOUNDARY124#") {
        reply = format!("{}[表情028]后", "a".repeat(3998));
    } else if prompt.contains("#FACERESERVED124#") {
        reply = "abcdef[表情028]后".into();
    } else if prompt.contains("#FACESMALL124#") {
        reply = "前[表情028]后".into();
    } else if prompt.contains("#FACENEWLINE124#") {
        reply = format!("{}\n[表情028]后", "a".repeat(3998));
    } else if prompt.contains("#LONG#") {
        reply = "a".repeat(4500);
    } else if prompt.contains("#SILENT#") {
        reply = "[SILENT]".into();
    } else if prompt.contains("#PATH#") {
        reply = concat!("文件在 C:\\", "Users\\tester\\secret.txt 里").into();
    } else if prompt.contains("#GUARD88#") {
        reply = concat!("文件在 C:\\", "Users\\tester\\secret.txt，密码：qwerty123").into();
    } else if prompt.contains("#EMPTY#") {
        reply = "**  **".into();
    }
    write_sse_text(&mut stream, &reply);
}

fn serve_chat_model(listener: TcpListener, model: Arc<ChatModel>) {
    let _ = listener.set_nonblocking(true);
    while !model.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let m = model.clone();
                thread::spawn(move || serve_chat_model_conn(m, stream));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
}

// ───────────────────────── fake OneBot ─────────────────────────

#[derive(Default)]
struct Gateway {
    /// Every HTTP action the bridge called: (action, body).
    calls: Vec<(String, Value)>,
    next_message_id: i64,
    /// Events the WebSocket side still has to deliver.
    queue: VecDeque<Value>,
    /// Opt-in definite rejection of one burst item's text.
    reject_text: Option<String>,
    /// Optional witness at the fake QQ effect boundary (before accepting a send).
    before_send: Option<Arc<dyn Fn(&Value) + Send + Sync>>,
    /// Optional response at the synthetic gateway boundary, outside its state mutex.
    intercept: Option<Arc<dyn Fn(&str, &Value) -> Option<Value> + Send + Sync>>,
    /// Accept this text at the gateway, then lose the HTTP response. History stays unverified.
    lose_text: Option<String>,
    /// While set, `get_image` of `ticket24-hold.gif` waits (an image download that stalls).
    hold_images: bool,
}

fn text_seg(text: &str) -> Value {
    json!({"type": "text", "data": {"text": text}})
}

fn group_event(message_id: i64, user_id: i64, nickname: &str, card: &str, segments: Vec<Value>) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": message_id, "group_id": GROUP_ID, "user_id": user_id,
        "sender": {"user_id": user_id, "nickname": nickname, "card": card},
        "message": segments, "raw_message": "x", "font": 0
    })
}

fn private_event(message_id: i64, user_id: i64, nickname: &str, segments: Vec<Value>) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "private",
        "sub_type": "friend", "message_id": message_id, "user_id": user_id,
        "sender": {"user_id": user_id, "nickname": nickname},
        "message": segments, "raw_message": "x", "font": 0
    })
}

fn serve_gateway_ws(listener: TcpListener, gateway: Arc<Mutex<Gateway>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::SeqCst) {
        let Ok((stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(15));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let Ok(mut socket) = accept(stream) else { continue };
        let _ = socket.get_ref().set_read_timeout(Some(Duration::from_millis(50)));
        let end = Instant::now() + Duration::from_secs(600);
        while Instant::now() < end && !stop.load(Ordering::SeqCst) {
            let next = lock(&gateway).queue.pop_front();
            if let Some(ev) = next {
                if socket.send(Message::Text(ev.to_string())).is_err() {
                    break;
                }
            }
            match socket.read() {
                Ok(Message::Close(_)) => break,
                Err(tokio_tungstenite::tungstenite::Error::Io(e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn serve_onebot(listener: TcpListener, gateway: Arc<Mutex<Gateway>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::SeqCst) {
        let Ok((mut stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(15));
            continue;
        };
        let gateway = gateway.clone();
        thread::spawn(move || {
            let Some(request) = read_request(&mut stream) else { return };
            let action = request.request_line.split_whitespace().nth(1).unwrap_or("").trim_start_matches('/').to_string();
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let intercept = {
                let mut g = lock(&gateway);
                g.calls.push((action.clone(), body.clone()));
                g.intercept.clone()
            };
            if let Some(reply) = intercept.and_then(|f| f(&action, &body)) {
                respond(&mut stream, 200, &reply);
                return;
            }
            if action == "get_image" && body["file"] == "ticket24-hold.gif" {
                wait_for(Duration::from_secs(20), || !lock(&gateway).hold_images);
                use base64::Engine;
                let reply = json!({"status":"ok","retcode":0,"data":{"base64":base64::engine::general_purpose::STANDARD.encode(media_fixtures::gif(2,40,30))}});
                respond(&mut stream, 200, &reply);
                return;
            }
            let reply = {
                let mut g = lock(&gateway);
                match action.as_str() {
                    "send_group_msg" | "send_private_msg" | "send_msg" => {
                        if let Some(witness) = &g.before_send { witness(&body); }
                        let text: String = body["message"].as_array().into_iter().flatten()
                            .filter_map(|s| s["data"]["text"].as_str()).collect();
                        if g.lose_text.as_deref() == Some(text.as_str()) {
                            return; // Close after receipt without a response or history proof.
                        }
                        if g.reject_text.as_deref() == Some(text.as_str()) {
                            json!({"status":"failed","retcode":1400,"wording":"synthetic definite refusal"})
                        } else {
                            g.next_message_id += 1;
                            json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}})
                        }
                    }
                    "get_image" if body["file"] == "ticket19.gif" => {
                        use base64::Engine;
                        json!({"status":"ok","retcode":0,"data":{"base64":base64::engine::general_purpose::STANDARD.encode(media_fixtures::gif(37,40,30))}})
                    }
                    "get_group_msg_history" => json!({"status": "ok", "retcode": 0, "data": {"messages": []}}),
                    "get_group_list" => json!({"status": "ok", "retcode": 0, "data": [{"group_id": GROUP_ID, "group_name": "测试群"}]}),
                    "get_group_member_info" => match body.get("user_id").and_then(Value::as_i64) {
                        Some(1002) => json!({"status": "ok", "retcode": 0, "data": {"user_id": 1002, "card": "Alice", "nickname": "a"}}),
                        Some(1001) => json!({"status": "ok", "retcode": 0, "data": {"user_id": 1001, "card": "", "nickname": "tester"}}),
                        _ => json!({"status": "failed", "retcode": 1404, "data": null}),
                    },
                    "get_group_member_list" => json!({"status": "ok", "retcode": 0, "data": [{"user_id": 1003, "card": "Bob", "nickname": "b"}]}),
                    "get_msg" => match body.get("message_id").and_then(Value::as_i64) {
                        Some(5555) => json!({"status": "ok", "retcode": 0, "data": {"message_id": 5555, "group_id": GROUP_ID, "user_id": SELF_ID,
                            "sender": {"user_id": SELF_ID, "nickname": "bot", "card": ""}, "message": [text_seg("之前机器人说的话")]}}),
                        Some(5556) => json!({"status": "ok", "retcode": 0, "data": {"message_id": 5556, "group_id": 999, "user_id": 1003,
                            "sender": {"user_id": 1003, "nickname": "b"}, "message": [text_seg("别的群的话")]}}),
                        _ => json!({"status": "failed", "retcode": 1404, "data": null}),
                    },
                    _ => json!({"status": "ok", "retcode": 0, "data": {"card": "", "nickname": "bot", "user_id": SELF_ID}}),
                }
            };
            respond(&mut stream, 200, &reply);
        });
    }
}

// ───────────────────────── rig ─────────────────────────

fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

// The visual submission fixtures only accept complete, fixed-code records.
fn visual_read_code(line: &[u8]) -> Option<&str> {
    let code = std::str::from_utf8(line).ok()?.strip_prefix("visual_read ")?;
    let mut fields = code.split(' ');
    match (fields.next()?, fields.next()?, fields.next()?, fields.next()) {
        (
            "direct" | "admission_retry" | "sql_retry",
            "config" | "admission" | "admission_transient" | "sql" | "sql_transient" | "deadline" | "interrupted" | "overlay" | "ready",
            "allowed" | "revoked" | "unavailable",
            None,
        ) => Some(code),
        _ => None,
    }
}

struct Rig {
    root: PathBuf,
    console_port: u16,
    #[allow(dead_code)] // Used by chat_mode_e2e.rs tests.
    model: Arc<ChatModel>,
    gateway: Arc<Mutex<Gateway>>,
    console: Child,
    candidate: Option<Child>,
    visual_trace: Option<std::sync::mpsc::Sender<String>>,
    visual_drain: Option<thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if thread::panicking() && self.visual_trace.is_none() {
            for name in ["candidate-out.log", "candidate-err.log", "console-out.log", "console-err.log"] {
                let text = fs::read_to_string(self.root.join(name)).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(60).collect();
                eprintln!("---- {name} (tail) ----\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"));
            }
        }
        if let Some(mut c) = self.candidate.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let drained = self.visual_drain.take().is_none_or(|drain| drain.join().is_ok());
        let _ = self.console.kill();
        let _ = self.console.wait();
        let _ = fs::remove_dir_all(&self.root);
        assert!(drained || thread::panicking(), "visual trace reader failed");
    }
}

struct Seed {
    mode: &'static str,
    /// Merged into the `config.json` top level (objects are merged one level deep).
    config: Value,
    /// `(name, content)` role cards under `resources/roles`.
    roles: Vec<(&'static str, &'static str)>,
    current_role: Option<Value>,
    visual_trace: Option<std::sync::mpsc::Sender<String>>,
}

impl Default for Seed {
    fn default() -> Self {
        Seed {
            mode: "chat",
            config: json!({}),
            roles: Vec::new(),
            current_role: None,
            visual_trace: None,
        }
    }
}

impl Rig {
    fn new(name: &str, seed: Seed) -> Self {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-ticket12-{name}-{}-{}", std::process::id(), now_ms())),
        );
        for dir in ["config", "data/logs", "resources/roles", "ambient"] {
            fs::create_dir_all(root.join(dir)).expect("create runtime dir");
        }
        let reservation = console_fixture::reserve_port();
        let console_port = reservation.local_addr().expect("console addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let model = ChatModel::new(stop.clone());
        let gateway = Arc::new(Mutex::new(Gateway::default()));
        let model_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind model");
        let model_url = format!("http://127.0.0.1:{}", model_listener.local_addr().unwrap().port());
        let ob_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind onebot");
        let ob_url = format!("http://127.0.0.1:{}", ob_listener.local_addr().unwrap().port());
        let ws_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ws");
        let ws_url = format!("ws://127.0.0.1:{}", ws_listener.local_addr().unwrap().port());
        {
            let m = model.clone();
            thread::spawn(move || serve_chat_model(model_listener, m));
            let g = gateway.clone();
            let s = stop.clone();
            thread::spawn(move || serve_onebot(ob_listener, g, s));
            let g = gateway.clone();
            let s = stop.clone();
            thread::spawn(move || serve_gateway_ws(ws_listener, g, s));
        }
        let mut config = json!({
            "consoleToken": CONSOLE_TOKEN, "ownerQQ": OWNER,
            "allow": {"groups": [GROUP_ID], "private": [OWNER, STRANGER]},
            "sendDelayMs": 0,
            "harness": {"model": "ticket12-model", "summaries": false, "fallbacks": []},
            "snowluma": {"accessToken": ONEBOT_TOKEN, "httpUrl": ob_url, "wsUrl": ws_url},
            "socialV2": {
                "turnTimeoutSecs": 60,
                "wake": {"batchWindowMs": 1000, "maxWakePerMinute": 30, "maxWakePerHour": 100, "directedMaxWakePerMinute": 30, "directedMaxWakePerHour": 100},
                "social": {"skipProbability": 0.0},
                "tools": {"sendMessage": true, "getPrompt": true},
                "sticker": {"enabled": false},
                "send": {"mergeMultiIntoOne": true, "maxMessageChars": 800, "maxSendPerMinute": 0, "maxSendPerHour": 0, "burstIntervalMinMs": 0, "maxGapMs": 0, "gapBaseMs": 0, "gapPerCharMs": 0}
            },
            "slang": {"enabled": false},
            "rollout": {"enabled": false, "rustGroups": []}
        });
        for (key, value) in seed.config.as_object().cloned().unwrap_or_default() {
            match (config.get_mut(&key), value) {
                (Some(Value::Object(existing)), Value::Object(extra)) => existing.extend(extra),
                (_, value) => config[&key] = value,
            }
        }
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        fs::write(root.join("config/harness-api-key"), "synthetic-model-key-12").unwrap();
        fs::write(root.join("data/social-v2.json"), json!({"conversations": {}}).to_string()).unwrap();
        fs::write(root.join("data/mode.json"), json!({"mode": seed.mode}).to_string()).unwrap();
        fs::write(
            root.join("dependencies.json"),
            json!({"model": model_url, "onebot": ob_url, "onebot_ws": ws_url}).to_string(),
        )
        .unwrap();
        for (name, content) in &seed.roles {
            fs::write(root.join(format!("resources/roles/{name}.md")), content).unwrap();
        }
        if let Some(current) = &seed.current_role {
            fs::write(root.join("data/current-role.json"), current.to_string()).unwrap();
        }
        drop(reservation);
        let console = spawn_console(&root, console_port);
        let visual_trace = seed.visual_trace;
        let mut rig = Self { root, console_port, model, gateway, console, candidate: None, visual_trace, visual_drain: None, stop };
        if rig.visual_trace.is_some() {
            console_fixture::wait_for_console_redacted(
                &mut rig.console,
                &mut rig.console_port,
                &rig.root,
                CONSOLE_TOKEN,
                Duration::from_secs(20),
                |port| spawn_console(&rig.root, port),
            );
        } else {
            console_fixture::wait_for_console(
                &mut rig.console,
                &mut rig.console_port,
                &rig.root,
                CONSOLE_TOKEN,
                Duration::from_secs(20),
                |port| spawn_console(&rig.root, port),
            );
        }
        rig
    }

    fn start(&mut self) {
        self.start_with_clock(None);
    }

    fn start_with_clock(&mut self, advance_file: Option<&Path>) {
        self.start_candidate(advance_file, None);
    }

    fn start_candidate(&mut self, advance_file: Option<&Path>, media_window: Option<usize>) {
        let log = |name: &str| fs::OpenOptions::new().create(true).append(true).open(self.root.join(name)).unwrap();
        let ambient = self.root.join("ambient");
        let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
        command
            .arg("--runtime-root").arg(&self.root)
            .arg("--live").arg("--live-groups").arg(LIVE_GROUPS)
            .arg("--console-port").arg(self.console_port.to_string())
            .env_remove("HER_RUNTIME_ROOT")
            .env("TZ", "UTC")
            .env("HOME", &ambient).env("USERPROFILE", &ambient)
            .env("APPDATA", ambient.join("Roaming")).env("LOCALAPPDATA", ambient.join("Local"))
            .stdout(Stdio::from(log("candidate-out.log")))
            .env_remove("HER_TEST_VISUAL_READ_TRACE");
        if self.visual_trace.is_some() {
            command.stderr(Stdio::piped());
            if cfg!(all(debug_assertions, feature = "parity-clock")) {
                command.env("HER_TEST_VISUAL_READ_TRACE", "1");
            }
        } else {
            command.stderr(Stdio::from(log("candidate-err.log")));
        }
        command.env_remove("HER_TEST_MEDIA_WINDOW");
        if let Some(width) = media_window {
            command.env("HER_TEST_MEDIA_WINDOW", width.to_string());
        }
        seed_reserved_fixture(&mut command, &self.root);
        if let Some(path) = advance_file {
            command.env("HER_PARITY_EPOCH_MS", now_ms().to_string()).env("HER_PARITY_ADVANCE_FILE", path);
        }
        hide_window(&mut command);
        self.candidate = Some(command.spawn().expect("spawn candidate"));
        if let Some(tx) = self.visual_trace.clone() {
            use std::io::BufRead;
            let stderr = self.candidate.as_mut().unwrap().stderr.take().unwrap();
            self.visual_drain = Some(thread::spawn(move || {
                let mut reader = std::io::BufReader::new(stderr);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) => break,
                        Err(_) => panic!("visual trace pipe failed"),
                        Ok(_) => {
                            if let Some(code) = line.strip_suffix(b"\n").and_then(visual_read_code) {
                                let _ = tx.send(code.to_owned());
                            }
                        }
                    }
                }
            }));
        }
        // Wait for the gateway connection to exist before events are pushed.
        assert!(wait_for(LONG, || fs::read_to_string(self.root.join("candidate-out.log")).unwrap_or_default().contains("connected")), "bridge never connected");
    }

    fn push(&self, ev: Value) {
        lock(&self.gateway).queue.push_back(ev);
    }

    fn console(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        http_call(self.console_port, method, path, &[("x-console-token", CONSOLE_TOKEN)], body).unwrap_or((0, Value::Null))
    }

    fn request_group_revocation(&self) -> (u16, Value) {
        self.console(
            "POST",
            "/api/whitelist",
            Some(&json!({"allow": {"groups": []}, "confirm": true})),
        )
    }

    fn assert_group_revoked(&self) {
        assert_eq!(self.console("GET", "/api/whitelist", None).1["allow"]["groups"], json!([]));
    }

    #[allow(dead_code)] // Used by harness_e2e.rs for idle synchronous revocation.
    fn revoke_group(&self) {
        let (status, reply) = self.request_group_revocation();
        assert_eq!(status, 200, "{reply}");
        self.assert_group_revoked();
    }

    fn revoke_group_while_turn_active(&self) -> (u16, Value) {
        let (status, reply) = self.request_group_revocation();
        if status != 200 {
            assert_eq!(status, 500, "{reply}");
            let error = reply["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("立即撤销未完成")
                    || error.contains("immediate revocation did not finish"),
                "expected a policy-saved partial success, got {reply}"
            );
        }
        self.assert_group_revoked();
        (status, reply)
    }

    fn data_json(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("data").join(name)).unwrap_or_default()).unwrap_or(Value::Null)
    }

    fn data_lines(&self, name: &str) -> Vec<Value> {
        let path = self.root.join("data").join(name);
        let mut text = String::new();
        for attempt in 0..200 {
            match fs::read_to_string(&path) {
                Ok(content) => {
                    text = content;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err)
                    if cfg!(windows)
                        && matches!(err.raw_os_error(), Some(32) | Some(33))
                        && attempt < 199 =>
                {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => panic!("read {}: {err}", path.display()),
            }
        }
        text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// Texts of every message the bridge sent to QQ, as (target key, text).
    fn sends(&self) -> Vec<(String, String)> {
        lock(&self.gateway)
            .calls
            .iter()
            .filter(|(a, _)| a == "send_group_msg" || a == "send_private_msg")
            .map(|(a, b)| {
                let key = if a == "send_group_msg" {
                    format!("group:{}", b["group_id"])
                } else {
                    format!("private:{}", b["user_id"])
                };
                let text: String = b["message"]
                    .as_array()
                    .map(|segs| segs.iter().filter_map(|s| s["data"]["text"].as_str()).collect())
                    .unwrap_or_default();
                (key, text)
            })
            .collect()
    }

    fn texts_to(&self, key: &str) -> Vec<String> {
        self.sends().into_iter().filter(|(k, _)| k == key).map(|(_, t)| t).collect()
    }

    fn gateway_calls(&self, action: &str) -> usize {
        lock(&self.gateway).calls.iter().filter(|(a, _)| a == action).count()
    }

    #[allow(dead_code)] // Used by chat_mode_e2e.rs tests.
    fn wait_prompts(&self, count: usize) -> Vec<PromptRec> {
        assert!(
            wait_for(LONG, || self.model.prompts().len() >= count),
            "prompt {count} never reached model: {:?}",
            self.model.prompts()
        );
        self.model.prompts()
    }

    fn wait_texts(&self, key: &str, count: usize) -> Vec<String> {
        assert!(wait_for(LONG, || self.texts_to(key).len() >= count), "expected {count} sends to {key}, got {:?}", self.sends());
        self.texts_to(key)
    }

    /// Send one more ordinary message and wait for its reply: everything pushed before it has been
    /// handled by the bridge's event loop by then (frames are consumed in order).
    fn sentinel(&self, key_for_reply: &str, already: usize) -> Vec<String> {
        static NEXT_SENTINEL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(900_000);
        let id = NEXT_SENTINEL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(rest) = key_for_reply.strip_prefix("private:") {
            let uid: i64 = rest.parse().unwrap();
            self.push(private_event(id, uid, if uid == OWNER { "owner" } else { "stranger" }, vec![text_seg("sentinel")]));
        } else {
            self.push(group_event(id, 1001, "tester", "", vec![text_seg("sentinel")]));
        }
        self.wait_texts(key_for_reply, already + 2)
    }

    fn ledger(&self) -> Vec<Value> {
        let db_path = self.root.join("data/conversations.db");
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return self.data_lines("turn-ledger.jsonl");
        };
        let _ = conn.busy_timeout(Duration::from_millis(5000));
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap_or(0);
        if !matches!(version, 3 | 4) {
            return self.data_lines("turn-ledger.jsonl");
        }
        let mut records = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                    session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                    outcome_reason, pause_reason, pause_detail, paused_at, last_pause_reason,
                    pause_notified, resolution_notified, notification_intent, resolution,
                    resolution_by, resolution_applied, ended_at, reattaching
             FROM turn_ledger_turns ORDER BY begun_order ASC",
        ) else {
            return records;
        };
        let rows: Vec<_> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, Option<i64>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, String>(14)?,
                    r.get::<_, String>(15)?,
                    r.get::<_, String>(16)?,
                    r.get::<_, String>(17)?,
                    r.get::<_, String>(18)?,
                    r.get::<_, Option<i64>>(19)?,
                    r.get::<_, String>(20)?,
                    r.get::<_, i64>(21)? != 0,
                    r.get::<_, i64>(22)? != 0,
                    r.get::<_, i64>(23)? != 0,
                    r.get::<_, Option<String>>(24)?,
                    r.get::<_, String>(25)?,
                    r.get::<_, i64>(26)? != 0,
                    r.get::<_, Option<i64>>(27)?,
                    r.get::<_, i64>(28)? != 0,
                ))
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for (
            id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs_raw,
            session_id, inbound_raw, begun_at, started_at, resumed_from, tools_raw, state,
            outcome_reason, _pause_reason, pause_detail, paused_at, last_pause_reason,
            pause_notified, resolution_notified, notification_intent, resolution,
            resolution_by, resolution_applied, ended_at, reattaching,
        ) in rows
        {
            let epochs: Vec<String> = serde_json::from_str(&epochs_raw).unwrap_or_default();
            let inbound: Vec<String> = serde_json::from_str(&inbound_raw).unwrap_or_default();
            let tools: Vec<Value> = serde_json::from_str(&tools_raw).unwrap_or_default();
            let mut begun = json!({
                "k": "begun", "turn": id, "t": begun_at, "key": key,
                "backend": backend, "reason": reason,
                "epoch": epochs.first().cloned().unwrap_or(epoch),
                "sessionId": session_id, "inbound": inbound,
                "resumedFrom": resumed_from,
            });
            if reserved2 {
                begun["mode"] = json!("reserved2");
            }
            records.push(begun);
            for ep in epochs.iter().skip(1) {
                records.push(json!({"k":"epoch","turn":id,"t":begun_at,"epoch":ep}));
            }
            if let Some(claim) = wake_claim.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                records.push(json!({"k":"wake_claim","turn":id,"t":begun_at,"claim":claim}));
            }
            if let Some(b) = budget.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                records.push(b);
            }
            if let Some(s_at) = started_at {
                records.push(json!({"k":"started","turn":id,"t":s_at}));
            }
            if let Ok(mut astmt) = conn.prepare(
                "SELECT rpc_id, session_id, at, accepted, dsh_turn, layers
                 FROM turn_ledger_attempts WHERE turn_id=?1 ORDER BY id ASC",
            ) {
                let attempts: Vec<_> = astmt
                    .query_map([&id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect();
                for (rpc_id, sess, at, accepted, dsh_turn, layers) in attempts {
                    let mut rec = json!({"k":"attempt","turn":id,"t":at,"rpcId":rpc_id,"sessionId":sess});
                    if let Some(l) = layers.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                        rec["layers"] = l;
                    }
                    records.push(rec);
                    if accepted {
                        records.push(json!({"k":"accepted","turn":id,"t":at,"rpcId":rpc_id}));
                    }
                    if let Some(dt) = dsh_turn {
                        records.push(json!({"k":"dsh_turn","turn":id,"t":at,"rpcId":rpc_id,"dshTurn":dt}));
                    }
                }
            }
            if !tools.is_empty() {
                records.push(json!({"k":"tools","turn":id,"t":begun_at,"tools":tools}));
            }
            if reattaching {
                records.push(json!({"k":"reattach","turn":id,"t":begun_at}));
            }
            if paused_at.is_some() {
                records.push(json!({
                    "k":"unknown","turn":id,"t":paused_at.unwrap_or(begun_at),
                    "reason":last_pause_reason,"detail":pause_detail,"notify":notification_intent
                }));
            }
            if pause_notified {
                records.push(json!({"k":"pause_notified","turn":id,"t":begun_at}));
            }
            if let Ok(mut nstmt) = conn.prepare(
                "SELECT at, verdict, detail, rpc_id, outcome FROM turn_ledger_notes WHERE turn_id=?1 ORDER BY id ASC",
            ) {
                let notes: Vec<_> = nstmt
                    .query_map([&id], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    })
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .collect();
                for (at, verdict, detail, rpc_id, outcome) in notes {
                    let mut rec = json!({"k":"verified","turn":id,"t":at,"verdict":verdict,"detail":detail});
                    if let Some(r) = rpc_id {
                        rec["rpcId"] = json!(r);
                    }
                    if let Some(o) = outcome {
                        rec["outcome"] = json!(o);
                    }
                    records.push(rec);
                }
            }
            if state == "resolved" {
                records.push(json!({"k":"resolved","turn":id,"t":ended_at.unwrap_or(begun_at),"action":resolution,"by":resolution_by}));
            } else if matches!(state.as_str(), "completed" | "failed" | "cancelled" | "abandoned" | "resumed") {
                records.push(json!({"k":"ended","turn":id,"t":ended_at.unwrap_or(begun_at),"outcome":state,"reason":outcome_reason}));
            }
            if resolution_applied {
                records.push(json!({"k":"applied","turn":id,"t":ended_at.unwrap_or(begun_at)}));
            }
            if resolution_notified {
                records.push(json!({"k":"resolution_notified","turn":id,"t":ended_at.unwrap_or(begun_at)}));
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT key, old_session, new_session, reason, at FROM turn_ledger_replacements ORDER BY id ASC") {
            let rows: Vec<_> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?)))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .collect();
            for (k, old_s, new_s, reason, at) in rows {
                records.push(json!({"k":"replaced","t":at,"key":k,"oldSession":old_s,"newSession":new_s,"reason":reason}));
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT at, key, why, policy, mode FROM turn_ledger_resets ORDER BY seq ASC") {
            let rows: Vec<_> = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?)))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .collect();
            for (at, k, why, policy, mode) in rows {
                let mut rec = json!({"k":"reset","t":at,"key":k});
                if let Some(w) = why { rec["why"] = json!(w); }
                if let Some(p) = policy.and_then(|s| serde_json::from_str::<Value>(&s).ok()) { rec["policy"] = p; }
                if let Some(m) = mode { rec["mode"] = json!(m); }
                records.push(rec);
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT conversation, event_key, at FROM turn_ledger_held ORDER BY id ASC") {
            let rows: Vec<_> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .collect();
            for (conv, evt, at) in rows {
                records.push(json!({"k":"held","t":at,"key":conv,"inbound":[evt]}));
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT conversation, event_key, at FROM turn_ledger_ended_holds") {
            let rows: Vec<_> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .collect();
            for (conv, evt, at) in rows {
                records.push(json!({"k":"ended","held":true,"t":at,"key":conv,"inbound":[evt]}));
            }
        }
        records
    }
}

fn seed_reserved_fixture(command: &mut Command, root: &Path) {
    if ["hf129", "hf130"].iter().any(|tag| root.file_name().unwrap().to_string_lossy().contains(tag)) {
        command.env("HER_PARITY_EPOCH_MS", "1760000000000").env("HER_PARITY_RANDOM_SEED", "1");
    }
}

fn spawn_console(root: &Path, port: u16) -> Child {
    let ambient = root.join("ambient");
    let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
    command
        .arg("--console-serve").arg("--console-port").arg(port.to_string())
        .arg("--runtime-root").arg(root)
        .env_remove("HER_RUNTIME_ROOT")
        .env_remove("HER_TEST_VISUAL_READ_TRACE")
        .env("HOME", &ambient).env("USERPROFILE", &ambient)
        .env("APPDATA", ambient.join("Roaming")).env("LOCALAPPDATA", ambient.join("Local"))
        .stdout(Stdio::from(fs::OpenOptions::new().create(true).append(true).open(root.join("console-out.log")).unwrap()))
        .stderr(Stdio::from(fs::OpenOptions::new().create(true).append(true).open(root.join("console-err.log")).unwrap()));
    seed_reserved_fixture(&mut command, root);
    hide_window(&mut command);
    command.spawn().expect("spawn console")
}

/// The prompt text after the clock line (`【当前时间】…\n\n`).
#[allow(dead_code)] // Used by chat_mode_e2e.rs tests.
fn body_of(prompt: &str) -> &str {
    assert!(prompt.starts_with("【当前时间】"), "delivered prompt starts with the clock line:\n{prompt}");
    prompt.split_once("\n\n").map(|(_, rest)| rest).unwrap_or("")
}

fn says(rig: &Rig, key: &str, user: i64, nick: &str, text: &str) {
    static NEXT_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(100_000);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if key.starts_with("private:") {
        rig.push(private_event(id, user, nick, vec![text_seg(text)]));
    } else {
        rig.push(group_event(id, user, nick, "", vec![text_seg(text)]));
    }
}
