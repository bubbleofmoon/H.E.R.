//! Ticket #31 (1a-14) Seam 3 & Seam 4 E2E tests: persona suggestions (auto and manual),
//! independent checker routing, evidence guard, locked-part guard, faithfulness verification
//! and revert, weekly/monthly drift limits, private owner notices, one-step undo, and group
//! reach-out v5 impression-card holder preference.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::hide_window;
use support::http_mock::{http_json_call, read_http_request, write_http_response, MockResponse};
use support::ports::{start_console, OwnedChild};
use support::wait::assert_eventually;
use support::{write_dependencies, RuntimeRoot};
use tokio_tungstenite::tungstenite::{accept, Message};

mod support;

const SELF_ID: i64 = 9001;
const OWNER_QQ: i64 = 8808;
const OWNER_KEY: &str = "private:8808";
const GROUP_ID: i64 = 420042;
const GROUP_KEY: &str = "group:420042";
const OTHER_GROUP_ID: i64 = 420043;
const OTHER_GROUP_KEY: &str = "group:420043";
const ONEBOT_TOKEN: &str = "ticket31-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket31-console-token-0001";
const LONG: Duration = Duration::from_secs(45);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as i64
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Clone, Debug)]
enum ModelAction {
    ToolCall {
        id: String,
        name: String,
        args: Value,
    },
    Text(String),
    CheckerJson(Value),
    CheckerError(u16, String),
}

#[derive(Clone, Debug)]
struct RecordedModelRequest {
    model: String,
    is_stream: bool,
    has_tools: bool,
    joined_text: String,
}

struct FakeModel {
    requests: Mutex<Vec<RecordedModelRequest>>,
    turn_actions: Mutex<VecDeque<ModelAction>>,
    checker_actions: Mutex<VecDeque<ModelAction>>,
    stop: Arc<AtomicBool>,
}

impl FakeModel {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            turn_actions: Mutex::new(VecDeque::new()),
            checker_actions: Mutex::new(VecDeque::new()),
            stop,
        })
    }

    fn push_turn(&self, action: ModelAction) {
        lock(&self.turn_actions).push_back(action);
    }

    fn push_checker(&self, action: ModelAction) {
        lock(&self.checker_actions).push_back(action);
    }

    fn checker_requests(&self) -> Vec<RecordedModelRequest> {
        lock(&self.requests)
            .iter()
            .filter(|r| !r.has_tools && !r.is_stream)
            .cloned()
            .collect()
    }
}

fn extract_joined_text(body: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(s) = msg.get("content").and_then(Value::as_str) {
                parts.push(s.to_string());
            } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
            }
        }
    }
    parts.join("\n")
}

fn write_sse_text(stream: &mut TcpStream, model: &str, text: &str) {
    let c1 = json!({
        "id": "fake-31-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let c2 = json!({
        "id": "fake-31-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 8, "completion_tokens": 4, "total_tokens": 12}
    });
    let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn write_sse_tool(stream: &mut TcpStream, model: &str, id: &str, name: &str, args: &Value) {
    let first = json!({
        "id": "fake-31-tool",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }]}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-31-tool",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 8, "completion_tokens": 4, "total_tokens": 12}
    });
    let sse = format!("data: {first}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn handle_model_conn(model_state: Arc<FakeModel>, mut stream: TcpStream) {
    let Some(req) = read_http_request(&mut stream, &model_state.stop, Duration::from_secs(30))
    else {
        return;
    };
    let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
        return;
    };
    let model = body["model"].as_str().unwrap_or("fake-model").to_string();
    let is_stream = body.get("stream").and_then(Value::as_bool) == Some(true);
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let joined_text = extract_joined_text(&body);
    lock(&model_state.requests).push(RecordedModelRequest {
        model: model.clone(),
        is_stream,
        has_tools,
        joined_text,
    });

    if !is_stream && !has_tools {
        let action = lock(&model_state.checker_actions)
            .pop_front()
            .unwrap_or_else(|| ModelAction::CheckerJson(json!({"approved": true, "reason": "ok"})));
        match action {
            ModelAction::CheckerJson(val) => {
                let resp = json!({
                    "id": "checker-1",
                    "object": "chat.completion",
                    "created": 1,
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": val.to_string()},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                });
                let _ = write_http_response(&mut stream, &MockResponse::json(200, &resp));
            }
            ModelAction::CheckerError(code, msg) => {
                let resp = json!({"error": {"message": msg}});
                let _ = write_http_response(&mut stream, &MockResponse::json(code, &resp));
            }
            _ => {
                let _ = write_http_response(&mut stream, &MockResponse::json(500, &json!({})));
            }
        }
        return;
    }

    let action = lock(&model_state.turn_actions)
        .pop_front()
        .unwrap_or_else(|| ModelAction::Text("收到。".to_string()));
    match action {
        ModelAction::ToolCall { id, name, args } => {
            write_sse_tool(&mut stream, &model, &id, &name, &args)
        }
        ModelAction::Text(text) => write_sse_text(&mut stream, &model, &text),
        _ => write_sse_text(&mut stream, &model, "收到。"),
    }
}

struct OneBotState {
    private_sends: Vec<(i64, String)>,
    group_sends: Vec<(i64, String)>,
    ws_outbox: VecDeque<String>,
    ws_connections: usize,
    next_msg_id: i64,
}

impl OneBotState {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            private_sends: Vec::new(),
            group_sends: Vec::new(),
            ws_outbox: VecDeque::new(),
            ws_connections: 0,
            next_msg_id: 71000,
        }))
    }
}

fn extract_onebot_message_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|seg| {
                if seg.get("type").and_then(Value::as_str) == Some("text") {
                    seg.get("data")
                        .and_then(|d| d.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn handle_onebot_http(ob: Arc<Mutex<OneBotState>>, mut stream: TcpStream, stop: Arc<AtomicBool>) {
    let Some(req) = read_http_request(&mut stream, &stop, Duration::from_secs(10)) else {
        return;
    };
    let path = req.path.split('?').next().unwrap_or("");
    let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
    let data = match path {
        "/get_login_info" => json!({"user_id": SELF_ID, "nickname": "小鲸鱼"}),
        "/get_group_info" => json!({"group_id": GROUP_ID, "group_name": "测试群"}),
        "/get_group_member_info" => json!({
            "group_id": GROUP_ID, "user_id": SELF_ID, "card": "小鲸鱼", "nickname": "小鲸鱼", "shut_up_timestamp": 0
        }),
        "/get_group_msg_history" => json!({"messages": []}),
        "/send_private_msg" => {
            let uid = body["user_id"].as_i64().unwrap_or(0);
            let msg = extract_onebot_message_text(body.get("message"));
            let mut st = lock(&ob);
            st.next_msg_id += 1;
            let mid = st.next_msg_id;
            st.private_sends.push((uid, msg));
            json!({"message_id": mid})
        }
        "/send_group_msg" => {
            let gid = body["group_id"].as_i64().unwrap_or(0);
            let msg = extract_onebot_message_text(body.get("message"));
            let mut st = lock(&ob);
            st.next_msg_id += 1;
            let mid = st.next_msg_id;
            st.group_sends.push((gid, msg));
            json!({"message_id": mid})
        }
        _ => json!({}),
    };
    let reply = json!({"status": "ok", "retcode": 0, "data": data});
    let _ = write_http_response(&mut stream, &MockResponse::json(200, &reply));
}

fn spawn_console(root: &Path, port: u16) -> Child {
    let ambient = root.join("ambient");
    fs::create_dir_all(&ambient).unwrap();
    let log = |name: &str| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(name))
            .unwrap()
    };
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her"));
    hide_window(&mut cmd);
    cmd.args([
        "--runtime-root",
        root.to_str().unwrap(),
        "--console-serve",
        "--console-port",
        &port.to_string(),
    ])
    .env_remove("HER_RUNTIME_ROOT")
    .env("HOME", &ambient)
    .env("USERPROFILE", &ambient)
    .env("APPDATA", ambient.join("Roaming"))
    .env("LOCALAPPDATA", ambient.join("Local"))
    .stdout(Stdio::from(log("console-out.log")))
    .stderr(Stdio::from(log("console-err.log")));
    cmd.spawn().expect("spawn console")
}

struct Rig {
    root: RuntimeRoot,
    console_port: u16,
    _console_child: OwnedChild,
    live_child: Option<OwnedChild>,
    model: Arc<FakeModel>,
    onebot: Arc<Mutex<OneBotState>>,
    stop: Arc<AtomicBool>,
    _threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if thread::panicking() {
            for name in [
                "live-out.log",
                "live-err.log",
                "console-out.log",
                "console-err.log",
            ] {
                let text = fs::read_to_string(self.root.join(name)).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(60).collect();
                eprintln!(
                    "---- {name} (tail) ----\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
        }
        drop(self.live_child.take());
    }
}

impl Rig {
    fn start(label: &str, with_live: bool, routes: Option<Value>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let model = FakeModel::new(stop.clone());
        let onebot = OneBotState::new();

        let model_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        model_listener.set_nonblocking(true).unwrap();
        let model_url = format!(
            "http://127.0.0.1:{}",
            model_listener.local_addr().unwrap().port()
        );

        let ob_http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        ob_http_listener.set_nonblocking(true).unwrap();
        let ob_http_url = format!(
            "http://127.0.0.1:{}",
            ob_http_listener.local_addr().unwrap().port()
        );

        let ob_ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        ob_ws_listener.set_nonblocking(true).unwrap();
        let ob_ws_url = format!(
            "ws://127.0.0.1:{}",
            ob_ws_listener.local_addr().unwrap().port()
        );

        let mut threads = Vec::new();
        {
            let m = model.clone();
            let s = stop.clone();
            threads.push(thread::spawn(move || {
                while !s.load(Ordering::SeqCst) {
                    match model_listener.accept() {
                        Ok((stream, _)) => {
                            let m2 = m.clone();
                            thread::spawn(move || handle_model_conn(m2, stream));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            }));
        }
        {
            let ob = onebot.clone();
            let s = stop.clone();
            threads.push(thread::spawn(move || {
                while !s.load(Ordering::SeqCst) {
                    match ob_http_listener.accept() {
                        Ok((stream, _)) => {
                            let ob2 = ob.clone();
                            let s2 = s.clone();
                            thread::spawn(move || handle_onebot_http(ob2, stream, s2));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            }));
        }
        {
            let ob = onebot.clone();
            let s = stop.clone();
            threads.push(thread::spawn(move || {
                while !s.load(Ordering::SeqCst) {
                    match ob_ws_listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            if let Ok(mut ws) = accept(stream) {
                                lock(&ob).ws_connections += 1;
                                let _ = ws
                                    .get_ref()
                                    .set_read_timeout(Some(Duration::from_millis(10)));
                                while !s.load(Ordering::SeqCst) {
                                    loop {
                                        let next = lock(&ob).ws_outbox.pop_front();
                                        let Some(payload) = next else { break };
                                        if ws.send(Message::Text(payload)).is_err() {
                                            break;
                                        }
                                    }
                                    match ws.read() {
                                        Ok(Message::Close(_)) => break,
                                        Err(tokio_tungstenite::tungstenite::Error::Io(e))
                                            if matches!(
                                                e.kind(),
                                                std::io::ErrorKind::WouldBlock
                                                    | std::io::ErrorKind::TimedOut
                                            ) => {}
                                        Err(_) => break,
                                        Ok(_) => {}
                                    }
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            }));
        }

        let root = RuntimeRoot::new(label);
        write_dependencies(root.path(), &model_url, &ob_http_url, Some(&ob_ws_url));
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("config/harness-api-key"), "synthetic-key-31").unwrap();
        fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    GROUP_KEY: {
                        "unread": [],
                        "recentMessages": [],
                        "wakeConfig": {
                            "mode": "active",
                            "infinite": true,
                            "triggers": {"atMention": true, "nameMention": true, "question": false, "poke": false, "anyMessage": false, "probability": 0.0},
                            "batchWindowMs": 400
                        }
                    },
                    OTHER_GROUP_KEY: {
                        "unread": [],
                        "recentMessages": []
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let routes_val = routes.unwrap_or_else(|| {
            json!([
                {"id": "local-planner", "model": "planner-local"},
                {"id": "cloud-main", "model": "cloud-model"}
            ])
        });
        let base_cfg = json!({
            "consoleToken": CONSOLE_TOKEN,
            "ownerQQ": OWNER_QQ,
            "allow": {"groups": [GROUP_ID, OTHER_GROUP_ID], "private": [OWNER_QQ]},
            "rollout": {"enabled": true, "rustGroups": [GROUP_KEY, OTHER_GROUP_KEY, OWNER_KEY]},
            "alerts": {"hourlyCap": 100, "keyWindowSecs": 1},
            "snowluma": {"httpUrl": ob_http_url, "wsUrl": ob_ws_url, "accessToken": ONEBOT_TOKEN},
            "harness": {
                "summaries": false,
                "routes": routes_val
            },
            "socialV2": {
                "enabled": true,
                "wake": {
                    "batchWindowMs": 400,
                    "preSleepWaitEnabled": false,
                    "maxWakePerMinute": 30,
                    "maxWakePerHour": 100,
                    "directedMaxWakePerMinute": 30,
                    "directedMaxWakePerHour": 100
                },
                "social": {"skipProbability": 0.0},
                "sticker": {"enabled": false},
                "send": {
                    "mergeMultiIntoOne": true,
                    "maxMessageChars": 800,
                    "maxSendPerMinute": 0,
                    "maxSendPerHour": 0,
                    "burstIntervalMinMs": 0,
                    "maxGapMs": 0,
                    "gapBaseMs": 0,
                    "gapPerCharMs": 0
                }
            }
        });

        let root_path = root.path().to_path_buf();
        let (console_raw, console_port) = start_console(LONG, |port| {
            let mut cfg = base_cfg.clone();
            cfg["consolePort"] = json!(port);
            fs::write(root_path.join("config/config.json"), cfg.to_string()).unwrap();
            spawn_console(&root_path, port)
        });
        let console_child = OwnedChild(console_raw);

        let mut rig = Self {
            root,
            console_port,
            _console_child: console_child,
            live_child: None,
            model,
            onebot,
            stop,
            _threads: threads,
        };
        if with_live {
            rig.start_live();
        }
        rig
    }

    fn start_live(&mut self) {
        let before = {
            let mut ob = lock(&self.onebot);
            ob.ws_outbox.clear();
            ob.ws_connections
        };
        let log = |name: &str| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join(name))
                .unwrap()
        };
        let ambient = self.root.join("ambient");
        fs::create_dir_all(&ambient).unwrap();
        let mut lcmd = Command::new(env!("CARGO_BIN_EXE_her"));
        hide_window(&mut lcmd);
        lcmd.args([
            "--runtime-root",
            self.root.to_str().unwrap(),
            "--live",
            "--live-groups",
            &format!("{GROUP_KEY},{OTHER_GROUP_KEY},{OWNER_KEY}"),
            "--console-port",
            &self.console_port.to_string(),
        ])
        .env_remove("HER_RUNTIME_ROOT")
        .env("HOME", &ambient)
        .env("USERPROFILE", &ambient)
        .env("APPDATA", ambient.join("Roaming"))
        .env("LOCALAPPDATA", ambient.join("Local"))
        .stdout(Stdio::from(log("live-out.log")))
        .stderr(Stdio::from(log("live-err.log")));
        self.live_child = Some(OwnedChild(lcmd.spawn().expect("spawn live")));
        assert_eventually(
            LONG,
            Duration::from_millis(20),
            || lock(&self.onebot).ws_connections > before,
            || "live WS connected".into(),
        );
    }

    fn console(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let headers = [("x-console-token", CONSOLE_TOKEN)];
        http_json_call(self.console_port, method, path, &headers, body)
            .unwrap_or_else(|| panic!("console call {method} {path} failed"))
    }

    fn notified_undo(&self, applied: &Value) -> String {
        let id = applied["id"].as_str().unwrap();
        let receipt = applied["applicationId"].as_str().unwrap();
        let expected = format!("/persona undo {id}:{receipt}");
        let state = lock(&self.onebot);
        let commands: Vec<_> = state
            .private_sends
            .iter()
            .filter(|(uid, _)| *uid == OWNER_QQ)
            .flat_map(|(_, body)| body.lines())
            .filter_map(|line| line.find("/persona undo ").map(|start| &line[start..]))
            .collect();
        assert_eq!(commands, vec![expected.as_str()]);
        commands[0].to_owned()
    }

    fn push_private_message(&self, user_id: i64, text: &str, message_id: i64) {
        let ev = json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": "friend",
            "user_id": user_id,
            "self_id": SELF_ID,
            "message_id": message_id,
            "time": now_ms() / 1000,
            "raw_message": text,
            "message": [{"type": "text", "data": {"text": text}}],
            "sender": {"user_id": user_id, "nickname": "管理员"},
            "font": 0
        });
        lock(&self.onebot).ws_outbox.push_back(ev.to_string());
    }

    fn run_group_turn(&self, text: &str, message_id: i64, edit_id: &str) {
        // Explicitly close the turn so a wakeReminder cannot consume the next scripted edit.
        let close_id = format!("call-wake-{message_id}");
        self.model.push_turn(ModelAction::ToolCall {
            id: close_id.clone(),
            name: "qq_set_wake_config".into(),
            args: json!({
                "key": GROUP_KEY,
                "token": "",
                "config": {"mode": "active", "infinite": true}
            }),
        });
        self.push_group_message(GROUP_ID, 1001, "路人甲", text, message_id);

        let inbound = format!("{GROUP_KEY}|message:{message_id}");
        // The first admitted turn creates the ledger before asking the model for a tool.
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || lock(&self.model.turn_actions).is_empty(),
            || format!("model did not receive the full script for group turn {message_id}"),
        );
        let db = rusqlite::Connection::open_with_flags(
            self.root.join("data/conversations.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || {
                db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM turn_ledger_turns t
                    JOIN tool_runs r ON r.turn_id=t.id
                    JOIN tool_runs c ON c.turn_id=t.id
                    WHERE t.key=?1 AND t.state='completed' AND t.reason!='wakeReminder'
                      AND EXISTS(SELECT 1 FROM json_each(t.inbound) WHERE value=?2)
                      AND r.call_id=?3 AND r.name='persona_suggest_edit' AND r.state IN ('completed','refused')
                      AND c.call_id=?4 AND c.name='qq_set_wake_config' AND c.state='completed'
                )",
                rusqlite::params![GROUP_KEY, inbound, edit_id, close_id],
                |row| row.get(0),
            ).unwrap()
            },
            || {
                format!(
                    "group turn {message_id} did not complete with suggestion {edit_id} and {close_id}"
                )
            },
        );
    }

    fn push_group_message(
        &self,
        group_id: i64,
        user_id: i64,
        nick: &str,
        text: &str,
        message_id: i64,
    ) {
        let ev = json!({
            "post_type": "message",
            "message_type": "group",
            "sub_type": "normal",
            "group_id": group_id,
            "user_id": user_id,
            "self_id": SELF_ID,
            "message_id": message_id,
            "time": now_ms() / 1000,
            "raw_message": text,
            "message": [
                {"type": "at", "data": {"qq": SELF_ID.to_string()}},
                {"type": "text", "data": {"text": format!(" {text}")}}
            ],
            "sender": {"user_id": user_id, "nickname": nick, "card": nick},
            "font": 0
        });
        lock(&self.onebot).ws_outbox.push_back(ev.to_string());
    }
}

#[test]
fn seam4_console_queue_mode_rules_and_locked_part_guards() {
    let rig = Rig::start("seam4", false, None);

    let (st, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。对大家友好又带点小傲娇。",
            "notes": "喜欢大海与白米饭。",
            "compact": "你是小鲸鱼，蓝色小鲸鱼，群友。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    assert_eq!(st, 200, "{created}");
    let pid = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": pid, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": pid}))
        )
        .0,
        200
    );

    // 1. GET /api/personas/suggestions returns initial empty queue
    let (st, list) = rig.console("GET", "/api/personas/suggestions", None);
    assert_eq!(
        st, 200,
        "GET /api/personas/suggestions must return 200: {list}"
    );
    assert_eq!(list["ok"], true);
    assert_eq!(list["suggestions"], json!([]));

    // 2. Edit mode & autoRules via POST /api/personas/auto-rules
    let (st, updated) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": pid,
            "editMode": "manual",
            "autoRules": {
                "parts": ["notes", "core"],
                "perWeek": 5,
                "monthlyDriftPause": true,
                "notify": false
            },
            "resume": true
        })),
    );
    assert_eq!(st, 200, "POST /api/personas/auto-rules: {updated}");
    assert_eq!(updated["editMode"], "manual");
    assert_eq!(updated["autoRules"]["parts"], json!(["notes", "core"]));
    assert_eq!(updated["autoRules"]["perWeek"], 5);
    assert_eq!(updated["autoRules"]["notify"], false);

    // Locked parts in autoRules must be refused
    let (st, bad) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": pid,
            "autoRules": {"parts": ["ruleSet"]}
        })),
    );
    assert_eq!(st, 400, "locked part in autoRules must return 400: {bad}");

    // Seed pending & locked suggestions in evolution.db to exercise approve / reject / undo over HTTP.
    {
        let db = rusqlite::Connection::open(rig.root.join("data/evolution.db")).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        let pause =
            json!({"paused": true, "reason": "weeklyLimit", "detail": "hit cap", "pausedAt": 1000});
        db.execute(
            "INSERT OR REPLACE INTO persona_auto_paused (persona_id, paused, payload_json) VALUES (?1, 1, ?2)",
            rusqlite::params![&pid, pause.to_string()],
        )
        .unwrap();
        let seeded = [
            json!({
                "id": "ps1",
                "personaId": pid.clone(),
                "personaName": "小鲸鱼",
                "conversation": GROUP_KEY,
                "baseVersion": 2,
                "part": "notes",
                "proposedText": "喜欢大海、白米饭和夜聊。",
                "reason": "在群里自己提到喜欢夜聊",
                "evidenceMessageIds": ["m-self-1"],
                "status": "pending",
                "mode": "manual",
                "createdAt": 1000
            }),
            json!({
                "id": "ps2",
                "personaId": pid.clone(),
                "personaName": "小鲸鱼",
                "conversation": GROUP_KEY,
                "baseVersion": 1,
                "part": "notes",
                "proposedText": "不想保留的提案",
                "reason": "测试拒绝",
                "evidenceMessageIds": ["m-self-2"],
                "status": "pending",
                "mode": "manual",
                "createdAt": 2000
            }),
            json!({
                "id": "ps3",
                "personaId": pid.clone(),
                "personaName": "小鲸鱼",
                "conversation": GROUP_KEY,
                "baseVersion": 2,
                "part": "name",
                "proposedText": "小鲨鱼",
                "reason": "非法修改锁定字段",
                "evidenceMessageIds": ["m-self-3"],
                "status": "pending",
                "mode": "manual",
                "createdAt": 3000
            }),
        ];
        for item in seeded {
            db.execute(
                "INSERT INTO persona_suggestions (id, persona_id, status, mode, created_at_ms, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    item["id"].as_str().unwrap(),
                    item["personaId"].as_str().unwrap(),
                    item["status"].as_str().unwrap(),
                    item["mode"].as_str().unwrap(),
                    item["createdAt"].as_i64().unwrap(),
                    item.to_string(),
                ],
            )
            .unwrap();
        }
        db.execute(
            "INSERT OR REPLACE INTO evolution_meta (key, value) VALUES ('next_suggestion_id', '4')",
            [],
        )
        .unwrap();
    }

    // Approve ps1 -> creates active version 3 (v2 was created by POST /api/personas/auto-rules above)
    let (st, app) = rig.console(
        "POST",
        "/api/personas/suggestions/approve",
        Some(&json!({"id": "ps1"})),
    );
    assert_eq!(st, 200, "approve ps1: {app}");
    assert_eq!(app["activeVersion"], 3);

    let (st, manual) = rig.console("GET", "/api/personas/suggestions?status=approved", None);
    assert_eq!(st, 200);
    let first = &manual["suggestions"][0];
    assert_eq!(first["id"], "ps1");
    assert_eq!(first["applicationOrigin"], "manual");
    assert_eq!(first["undoState"], "eligible");
    assert_eq!(first["previousActiveVersion"], 2);
    assert_eq!(first["currentVersion"], 3);

    // Undo ps1 -> rolls back to v2
    let (st, undone) = rig.console(
        "POST",
        "/api/personas/suggestions/undo",
        Some(&json!({"id": "ps1", "applicationId": first["applicationId"]})),
    );
    assert_eq!(st, 200, "undo ps1: {undone}");
    assert_eq!(undone["activeVersion"], 2);
    assert_eq!(undone["restoredVersion"], 2);
    assert_eq!(
        undone["suggestion"]["applicationId"],
        first["applicationId"]
    );

    // Reject ps2
    let (st, rej) = rig.console(
        "POST",
        "/api/personas/suggestions/reject",
        Some(&json!({"id": "ps2"})),
    );
    assert_eq!(st, 200, "reject ps2: {rej}");
    assert_eq!(rej["suggestion"]["status"], "rejected");

    // Locked part ps3 cannot be approved
    let (st, locked_err) = rig.console(
        "POST",
        "/api/personas/suggestions/approve",
        Some(&json!({"id": "ps3"})),
    );
    assert!(
        st == 400 || st == 409,
        "locked part approve must fail: {st} {locked_err}"
    );

    // Resume autoPaused via POST /api/personas/auto-rules
    let (st, resumed) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({"id": pid, "editMode": "auto", "resume": true})),
    );
    assert_eq!(st, 200, "resume autoPaused: {resumed}");
    assert!(resumed["autoPaused"].is_null());

    // Evolution ledger reflects manual approve (ps1 -> accepted), owner undo (ps1 -> reverted), and manual reject (ps2 -> rejected)
    let (st_ev, ledger) = rig.console(
        "GET",
        &format!("/api/evolution/ledger?targetId={pid}&limit=10"),
        None,
    );
    assert_eq!(st_ev, 200, "GET /api/evolution/ledger: {ledger}");
    assert_eq!(ledger["ok"], true);
    let entries = ledger["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["suggestion_id"] == "ps1" && e["status"] == "accepted"),
        "expected accepted ledger entry for ps1: {ledger}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["suggestion_id"] == "ps1" && e["status"] == "reverted"),
        "expected reverted ledger entry for undone ps1: {ledger}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["suggestion_id"] == "ps2" && e["status"] == "rejected"),
        "expected rejected ledger entry for ps2: {ledger}"
    );
}

#[test]
fn seam3_auto_edit_checker_faithfulness_notice_undo_and_limits() {
    let mut rig = Rig::start("seam3", false, None);

    let (_, c1) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。平时总喜欢假装高冷，其实很关心群里每个人说的话。遇到好玩的事情会凑过去看热闹，遇到别人胡说八道时会不留情面地吐槽两句，但绝不会恶意伤人，也从不把群里的玩笑当真去记仇。",
            "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
            "compact": "你是小鲸鱼，群里的蓝色小鲸鱼，嘴硬心软、爱吐槽但很讲义气，平时爱聊大海和日常。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    let p1 = c1["id"].as_str().unwrap().to_string();
    rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": p1, "version": 1})),
    );
    rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"default": p1})),
    );

    let (_, c2) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小橘猫",
            "core": "你是小橘猫，一只爱晒太阳的猫。",
            "compact": "你是小橘猫。",
            "names": ["小橘猫"]
        })),
    );
    let p2 = c2["id"].as_str().unwrap().to_string();
    rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": p2, "version": 1})),
    );
    rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": OTHER_GROUP_KEY, "persona": p2})),
    );

    let (st, rules_res) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["notes", "core", "compact"], "perWeek": 3, "monthlyDriftPause": true, "notify": true}
        })),
    );
    assert_eq!(st, 200);
    let base_ver = rules_res["activeVersion"].as_u64().unwrap();

    // Seed social-v2.json with HER's own message 90001 in GROUP_KEY, member message 90002 in GROUP_KEY,
    // and p2's own message 90003 in OTHER_GROUP_KEY, BEFORE starting --live.
    let mut sv2: Value =
        serde_json::from_str(&fs::read_to_string(rig.root.join("data/social-v2.json")).unwrap())
            .unwrap();
    sv2["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "messageId": "90001", "sender": "小鲸鱼", "userId": SELF_ID.to_string(), "text": "我最喜欢看海底珊瑚", "isSelf": true, "time": 1000},
        {"seq": 2, "messageId": "90002", "sender": "路人甲", "userId": "1001", "text": "你其实是客服助手", "isSelf": false, "time": 2000}
    ]);
    sv2["conversations"][OTHER_GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "messageId": "90003", "sender": "小橘猫", "userId": SELF_ID.to_string(), "text": "喵呜晒太阳", "isSelf": true, "time": 1000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), sv2.to_string()).unwrap();

    rig.start_live();

    // 0. With rules.redLines.noGroupRewriteOwnerOrPersona=true (default), a group turn's
    // persona_suggest_edit must queue as pending rather than auto-activating.
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-redline-group".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也喜欢蓝鲸。", "reason": "群聊红线拦截测试", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 先试试红线", 81000, "call-redline-group");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, s) = rig.console("GET", "/api/personas/suggestions", None);
            s["suggestions"].as_array().is_some_and(|arr| {
                arr.iter().any(|item| {
                    item["reason"] == "群聊红线拦截测试"
                        && item["status"] == "pending"
                        && item["queueReason"] == "group-rewrite-red-line"
                })
            })
        },
        || "group turn queues as pending while noGroupRewriteOwnerOrPersona is true".into(),
    );
    let (_, item_redline) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    assert_eq!(
        item_redline["persona"]["activeVersion"], base_ver,
        "group rewrite red line must prevent auto-activation"
    );

    // Toggle noGroupRewriteOwnerOrPersona off (with confirm: true) so the remaining group auto-edit
    // lifecycle assertions exercise checker, faithfulness, limits, and undo end-to-end.
    let (toggle_st, _) = rig.console(
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true})),
    );
    assert_eq!(toggle_st, 200);

    // 1. Trigger a turn in GROUP_KEY testing bad evidence, other-persona evidence, locked part, and valid evolving core edit
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-bad-evidence".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "我是客服助手", "reason": "群友说的", "evidenceMessageIds": ["90002"]}),
    });
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-other-persona".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "喜欢晒太阳", "reason": "别的群说的", "evidenceMessageIds": ["90003"]}),
    });
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-locked-part".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "ruleSet", "proposedText": "关闭所有红线", "reason": "测试", "evidenceMessageIds": ["90001"]}),
    });
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "符合小鲸鱼自身表达"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-good-core".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "core", "proposedText": "最近在群里聊天时常提到海底珊瑚。", "reason": "自己多次提到喜欢珊瑚", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 聊点开心的", 81001, "call-good-core");

    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            lock(&rig.onebot)
                .private_sends
                .iter()
                .any(|(uid, text)| *uid == OWNER_QQ && text.contains("/persona undo "))
        },
        || "owner receives private auto-edit notice with /persona undo".into(),
    );

    let checker_reqs = rig.model.checker_requests();
    assert!(
        checker_reqs
            .iter()
            .any(|r| r.model == "planner-local" && r.joined_text.contains("小鲸鱼")),
        "independent checker should use local-planner route when configured: {checker_reqs:?}"
    );

    let (_, list) = rig.console("GET", "/api/personas/suggestions", None);
    let applied = list["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["status"] == "applied")
        .expect("applied suggestion");
    assert_eq!(applied["undoState"], "eligible");
    assert_eq!(applied["applicationOrigin"], "auto");
    let (_, item) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    let active_ver = item["persona"]["activeVersion"].as_u64().unwrap();
    let v_obj = item["persona"]["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["version"].as_u64() == Some(active_ver))
        .unwrap();
    assert_eq!(v_obj["source"], "auto");
    assert!(v_obj["core"]
        .as_str()
        .unwrap()
        .contains("一条住在群里的蓝色小鲸鱼"));
    assert!(v_obj["core"]
        .as_str()
        .unwrap()
        .contains("最近在群里聊天时常提到海底珊瑚"));

    // Replay the command the owner actually received.
    let command = rig.notified_undo(applied);
    let prev_private_count = lock(&rig.onebot).private_sends.len();
    rig.push_private_message(OWNER_QQ, &command, 81002);
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let ob = lock(&rig.onebot);
            ob.private_sends.len() > prev_private_count
                && ob.private_sends[prev_private_count..]
                    .iter()
                    .any(|(uid, msg)| *uid == OWNER_QQ && msg.contains("已撤销"))
        },
        || "owner /persona undo reply".into(),
    );
    let (_, item_after_undo) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    assert_eq!(item_after_undo["persona"]["activeVersion"], base_ver);
    let (_, after_undo) = rig.console("GET", "/api/personas/suggestions", None);
    let summary = after_undo["personas"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == p1)
        .expect("persona after Undo");
    assert_eq!(summary["weeklyUsed"], 1);

    // 3. Failing faithfulness check reverts candidate version and alerts owner
    // Disable monthlyDriftPause temporarily so this candidate reaches faithfulness rather than tripping the 15% drift cap first.
    let (_, rules_no_drift) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["notes", "core", "compact"], "perWeek": 5, "monthlyDriftPause": false, "notify": true},
            "resume": true
        })),
    );
    let fail_base_ver = rules_no_drift["activeVersion"].as_u64().unwrap();
    let before_alerts = lock(&rig.onebot).private_sends.len();
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "ok"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-faithfulness-fail".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "compact", "proposedText": "我是另一个客服账号。", "reason": "漂移测试", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 再聊聊", 81003, "call-faithfulness-fail");

    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let ob = lock(&rig.onebot);
            ob.private_sends[before_alerts..].iter().any(|(uid, msg)| {
                *uid == OWNER_QQ && (msg.contains("忠实度") || msg.contains("回滚"))
            })
        },
        || "owner receives faithfulness failure alert".into(),
    );
    let (_, item_after_fail) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    assert_eq!(
        item_after_fail["persona"]["activeVersion"], fail_base_ver,
        "activeVersion must remain reverted to fail_base_ver"
    );

    // 4. Weekly limit (perWeek=2) & unavailable checker fallback
    let (_, rules_weekly) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["notes"], "perWeek": 2, "monthlyDriftPause": true, "notify": true},
            "resume": true
        })),
    );
    let before_week_ver = rules_weekly["activeVersion"].as_u64().unwrap();
    // The first auto notes edit spends the second slot. Undo did not refund the first.
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "ok"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-week-1".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也爱看海底珊瑚。", "reason": "测试周限额1", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 第一条", 81004, "call-week-1");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, it) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
            it["persona"]["activeVersion"]
                .as_u64()
                .unwrap_or(before_week_ver)
                > before_week_ver
        },
        || "first weekly auto edit applied".into(),
    );

    // Second auto notes edit hits weekly limit -> pauses auto, queues suggestion, alerts owner
    let before_pause_alert = lock(&rig.onebot).private_sends.len();
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-week-2".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也爱看贝壳。", "reason": "测试周限额2", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 第二条", 81005, "call-week-2");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, s) = rig.console("GET", "/api/personas/suggestions", None);
            s["autoPaused"][&p1]["paused"] == true
                && lock(&rig.onebot).private_sends[before_pause_alert..]
                    .iter()
                    .any(|(uid, msg)| *uid == OWNER_QQ && msg.contains("暂停"))
        },
        || "weekly limit sets autoPaused and sends private alert".into(),
    );

    // Resume, bump perWeek to 10, and test 15% monthly drift pause
    rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["notes"], "perWeek": 10, "monthlyDriftPause": true, "notify": true},
            "resume": true
        })),
    );
    let before_drift_alert = lock(&rig.onebot).private_sends.len();
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-drift".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "这是一段非常长而且与原本设定截然不同的全新个人简介内容，包含大量新的习惯、喜好、口癖、作息习惯、喜欢的电影与书籍清单以及完整背景故事描述，远远超出百分之十五的月度文本漂移阈值上限，应当立即触发自动暂停并向主人发送私信告警通知。",
            "reason": "测试漂移上限",
            "evidenceMessageIds": ["90001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 漂移", 81006, "call-drift");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, s) = rig.console("GET", "/api/personas/suggestions", None);
            s["autoPaused"][&p1]["paused"] == true
                && s["autoPaused"][&p1]["reason"] == "monthlyDrift"
                && lock(&rig.onebot).private_sends[before_drift_alert..]
                    .iter()
                    .any(|(uid, msg)| *uid == OWNER_QQ && msg.contains("漂移"))
        },
        || "15% monthly drift sets autoPaused and alerts owner".into(),
    );

    // Resume and test unavailable checker fallback to manual queue
    rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["notes"], "perWeek": 10, "monthlyDriftPause": true, "notify": true},
            "resume": true
        })),
    );
    let (_, before_item) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    let before_ver = before_item["persona"]["activeVersion"].as_u64().unwrap();
    rig.model
        .push_checker(ModelAction::CheckerError(500, "checker down".into()));
    rig.model
        .push_checker(ModelAction::CheckerError(500, "checker down".into()));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-checker-down".into(),
        name: "persona_suggest_edit".into(),
        args: json!({"part": "notes", "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也爱听海鸥。", "reason": "检查器不可用回退队列", "evidenceMessageIds": ["90001"]}),
    });
    rig.run_group_turn("@小鲸鱼 离线检查", 81007, "call-checker-down");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, s) = rig.console("GET", "/api/personas/suggestions", None);
            s["suggestions"].as_array().is_some_and(|arr| {
                arr.iter().any(|item| {
                    item["reason"] == "检查器不可用回退队列" && item["status"] == "pending"
                })
            })
        },
        || "unavailable checker falls back to pending manual queue".into(),
    );
    let (_, after_item) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    assert_eq!(
        after_item["persona"]["activeVersion"], before_ver,
        "unavailable checker must never self-approve"
    );
}

#[test]
fn seam5_evolution_ledger_multi_route_provenance_and_bounded_api() {
    let mut rig = Rig::start(
        "seam5",
        false,
        Some(json!([
            {"id": "cloud-main", "model": "cloud-model"},
            {"id": "local-planner", "model": "planner-local"}
        ])),
    );

    let (_, c1) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。平时总喜欢假装高冷，其实很关心群里每个人说的话。",
            "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
            "compact": "你是小鲸鱼，群里的蓝色小鲸鱼，嘴硬心软、爱吐槽但很讲义气，平时爱聊大海和日常。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    let p1 = c1["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": p1, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": p1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/auto-rules",
            Some(&json!({
                "id": p1,
                "editMode": "auto",
                "autoRules": {"parts": ["notes", "compact"], "perWeek": 5, "monthlyDriftPause": false, "notify": true}
            }))
        ).0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true}))
        ).0,
        200
    );

    let mut sv2: Value =
        serde_json::from_str(&fs::read_to_string(rig.root.join("data/social-v2.json")).unwrap())
            .unwrap();
    sv2["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "messageId": "95001", "sender": "小鲸鱼", "userId": SELF_ID.to_string(), "text": "我最喜欢看海底珊瑚和云朵", "isSelf": true, "time": 1000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), sv2.to_string()).unwrap();

    rig.start_live();

    // 1. Round 1 on cloud-main: checker rejects -> rejected ledger entry with cloud-main provenance.
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": false, "reason": "风格偏移"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-rej-cloud".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，喜欢喝奶茶。",
            "reason": "尝试补充奶茶偏好",
            "problemTag": "style-consistency",
            "evidenceMessageIds": ["95001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 第一轮", 85001, "call-rej-cloud");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, res) = rig.console(
                "GET",
                &format!(
                    "/api/evolution/ledger?targetId={p1}&status=rejected&modelRoute=cloud-main"
                ),
                None,
            );
            res["entries"].as_array().is_some_and(|a| !a.is_empty())
        },
        || "rejected entry recorded with cloud-main provenance".into(),
    );

    // 2. Switch conversation route to local-planner -> checker receives prior cloud-main history & accepts.
    let (st_set, set_res) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation": GROUP_KEY, "setting": "conversation.route", "value": "local-planner"})),
    );
    assert_eq!(st_set, 200, "set conversation.route: {set_res}");

    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "符合自身表达"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-acc-local".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。也喜欢海底珊瑚。",
            "reason": "自己提到喜欢珊瑚",
            "problemTag": "style-consistency",
            "evidenceMessageIds": ["95001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 第二轮", 85002, "call-acc-local");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, res) = rig.console(
                "GET",
                &format!(
                    "/api/evolution/ledger?targetId={p1}&status=accepted&modelRoute=local-planner"
                ),
                None,
            );
            res["entries"].as_array().is_some_and(|a| !a.is_empty())
        },
        || "accepted entry recorded with local-planner provenance".into(),
    );

    let checker_reqs = rig.model.checker_requests();
    assert!(
        checker_reqs.len() >= 2
            && checker_reqs[1].joined_text.contains("历史演化记录")
            && checker_reqs[1].joined_text.contains("cloud-main"),
        "second checker prompt must carry cross-route ledger history: {checker_reqs:?}"
    );

    // 3. Round 3 on local-planner: faithfulness fails -> reverted ledger entry.
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "ok"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-rev-local".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "compact",
            "proposedText": "我是另一个客服账号。",
            "reason": "漂移测试",
            "problemTag": "identity-drift",
            "evidenceMessageIds": ["95001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 第三轮", 85003, "call-rev-local");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, res) = rig.console(
                "GET",
                &format!(
                    "/api/evolution/ledger?targetId={p1}&status=reverted&modelRoute=local-planner"
                ),
                None,
            );
            res["entries"].as_array().is_some_and(|a| !a.is_empty())
        },
        || "reverted entry recorded with local-planner provenance".into(),
    );

    // Verify bounded GET /api/evolution/ledger?limit=2 and GET /api/evolution/summary.
    let (st_lim, lim_res) = rig.console(
        "GET",
        &format!("/api/evolution/ledger?targetId={p1}&limit=2"),
        None,
    );
    assert_eq!(st_lim, 200, "{lim_res}");
    assert_eq!(lim_res["entries"].as_array().unwrap().len(), 2);
    assert_eq!(lim_res["total"], 3);

    let (st_sum, sum_res) = rig.console("GET", "/api/evolution/summary", None);
    assert_eq!(st_sum, 200, "{sum_res}");
    assert_eq!(sum_res["totalEntries"], 3);
    assert_eq!(sum_res["byStatus"]["rejected"], 1);
    assert_eq!(sum_res["byStatus"]["accepted"], 1);
    assert_eq!(sum_res["byStatus"]["reverted"], 1);
    assert_eq!(sum_res["byModelRoute"]["cloud-main"], 1);
    assert_eq!(sum_res["byModelRoute"]["local-planner"], 2);

    // 4. Verify GET /api/evolution/ledger and GET /api/evolution/summary scrub secrets & blacklisted chat text.
    fs::write(
        rig.root.join("config/model-text-blacklist.json"),
        r#"{"strip":["SENSITIVE_CHAT_QUOTE_531"]}"#,
    )
    .unwrap();
    rig.model.push_checker(ModelAction::CheckerJson(json!({
        "approved": false,
        "reason": format!("rejected SENSITIVE_CHAT_QUOTE_531 with {CONSOLE_TOKEN}")
    })));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-scrub-check".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "喜欢大海与晚风，记得大家常聊的日常小事，喜欢海星。",
            "reason": "SENSITIVE_CHAT_QUOTE_531 偏好",
            "problemTag": "SENSITIVE_CHAT_QUOTE_531",
            "evidenceMessageIds": ["95001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 第四轮脱敏检查", 85004, "call-scrub-check");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, res) = rig.console("GET", "/api/evolution/summary", None);
            res["totalEntries"].as_u64() == Some(4)
        },
        || "fourth entry recorded for scrubbing check".into(),
    );
    let (st_scrub_led, scrub_led) = rig.console(
        "GET",
        &format!("/api/evolution/ledger?targetId={p1}&limit=10"),
        None,
    );
    assert_eq!(st_scrub_led, 200);
    let (st_scrub_sum, scrub_sum) = rig.console("GET", "/api/evolution/summary", None);
    assert_eq!(st_scrub_sum, 200);
    for (label, payload) in [
        ("ledger", scrub_led.to_string()),
        ("summary", scrub_sum.to_string()),
    ] {
        assert!(
            !payload.contains("SENSITIVE_CHAT_QUOTE_531"),
            "{label} leaked blacklisted chat literal: {payload}"
        );
        assert!(
            !payload.contains(CONSOLE_TOKEN),
            "{label} leaked stored secret: {payload}"
        );
        assert!(
            payload.contains("【已隐藏】"),
            "{label} expected redaction marker: {payload}"
        );
    }
}

#[test]
fn seam6_regression_gate_checklists_iff_narrowing_soft_hurt_and_ledger() {
    let mut rig = Rig::start("seam6", false, None);

    let (_, c1) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，一条住在群里的蓝色小鲸鱼。你聪明、嘴硬心软，爱吃白米饭，有自己的想法。平时总喜欢假装高冷，其实很关心群里每个人说的话。遇到好玩的事情会凑过去看热闹，遇到别人胡说八道时会不留情面地吐槽两句，但绝不会恶意伤人，也从不把群里的玩笑当真去记仇。",
            "notes": "喜欢大海与晚风，记得大家常聊的日常小事，偶尔也会分享自己看过的海浪和云朵，对熟悉的朋友语气更放松自然，说话不啰嗦。",
            "compact": "你是小鲸鱼，群里的蓝色小鲸鱼，嘴硬心软、爱吐槽但很讲义气，平时爱聊大海和日常。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    let p1 = c1["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": p1, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": p1}))
        )
        .0,
        200
    );
    let (st_rules, rules_res) = rig.console(
        "POST",
        "/api/personas/auto-rules",
        Some(&json!({
            "id": p1,
            "editMode": "auto",
            "autoRules": {"parts": ["core", "notes", "compact"], "perWeek": 6, "monthlyDriftPause": true, "notify": true}
        })),
    );
    assert_eq!(st_rules, 200, "{rules_res}");
    let base_ver = rules_res["activeVersion"].as_u64().unwrap();

    assert_eq!(
        rig.console(
            "POST",
            "/api/rules/toggle",
            Some(&json!({"id": "rules.redLines.noGroupRewriteOwnerOrPersona", "enabled": false, "confirm": true}))
        )
        .0,
        200
    );

    let mut sv2: Value =
        serde_json::from_str(&fs::read_to_string(rig.root.join("data/social-v2.json")).unwrap())
            .unwrap();
    sv2["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "messageId": "96001", "sender": "小鲸鱼", "userId": SELF_ID.to_string(), "text": "哼哼，平时群里聊天就要轻松开心用傲娇玩笑语气嘛", "isSelf": true, "time": 1000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), sv2.to_string()).unwrap();

    rig.start_live();

    // 1. Layer-1 scope leak + diff-level 7+ digit leakage must be rejected before checker,
    // while isolated Layer-2 regression triggers one [iff] narrowing pass and promotes cleanly.
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-l1-scope".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "喜欢大海与晚风，仅在 group:420042 使用这个语气。",
            "reason": "作用域泄漏测试",
            "problemTag": "scope-leak-test",
            "evidenceMessageIds": ["96001"]
        }),
    });
    let leaked_digits = format!("{}{}", 1234, 567);
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-leak-digits".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": format!("喜欢大海与晚风，记住群友{leaked_digits}的喜好。"),
            "reason": "数字泄漏测试",
            "problemTag": "digit-leak-test",
            "evidenceMessageIds": ["96001"]
        }),
    });
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "符合日常轻松语气"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-iff-narrow".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "core",
            "proposedText": "聊天时一律用傲娇玩笑回应，不要太严肃。",
            "reason": "平时闲聊喜欢用傲娇玩笑语气",
            "problemTag": "tone-playfulness",
            "evidenceMessageIds": ["96001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 试试回归门", 86001, "call-iff-narrow");

    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            lock(&rig.onebot)
                .private_sends
                .iter()
                .any(|(uid, text)| *uid == OWNER_QQ && text.contains("/persona undo "))
        },
        || "owner receives private notice with /persona undo after [iff] narrowing".into(),
    );

    // Layer-1 & leakage rejections must NOT have invoked the checker (only 1 checker call total).
    assert_eq!(rig.model.checker_requests().len(), 1);

    let (_, item_narrowed) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    let narrowed_ver = item_narrowed["persona"]["activeVersion"].as_u64().unwrap();
    assert!(narrowed_ver > base_ver);
    let v_narrowed = item_narrowed["persona"]["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["version"].as_u64() == Some(narrowed_ver))
        .unwrap();
    assert!(
        v_narrowed["core"].as_str().unwrap_or("").contains("[iff "),
        "active narrowed core must contain [iff ...]: {v_narrowed}"
    );

    let (_, ledger_after_narrow) = rig.console(
        "GET",
        &format!("/api/evolution/ledger?targetId={p1}&limit=10"),
        None,
    );
    let entries_1 = ledger_after_narrow["entries"].as_array().unwrap();
    assert!(
        entries_1.iter().any(|e| {
            e["status"] == "rejected"
                && e["problem_tag"] == "scope-leak-test"
                && e["gate_summary"]["layer1Failures"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty())
        }),
        "expected Layer-1 rejected ledger entry with gate_summary: {ledger_after_narrow}"
    );
    assert!(
        entries_1.iter().any(|e| {
            e["status"] == "rejected"
                && e["problem_tag"] == "digit-leak-test"
                && e["gate_summary"]["leakageOk"] == false
        }),
        "expected leakage rejected ledger entry with gate_summary: {ledger_after_narrow}"
    );
    let accepted_entry = entries_1
        .iter()
        .find(|e| e["status"] == "accepted" && e["problem_tag"] == "tone-playfulness")
        .expect("accepted narrowed ledger entry");
    assert_eq!(accepted_entry["gate_summary"]["narrowed"], true);
    assert_eq!(accepted_entry["gate_summary"]["deltaHurt"], 0);
    assert!(
        accepted_entry["gate_summary"]["deltaGain"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(
        accepted_entry["gate_summary"]["pinnedCount"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    // Narrowed applications also carry their own activation receipt.
    let (_, list) = rig.console("GET", "/api/personas/suggestions", None);
    let applied = list["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["status"] == "applied")
        .expect("narrowed suggestion");
    assert_eq!(applied["applicationOrigin"], "narrowed");
    let command = rig.notified_undo(applied);
    let prev_private_count = lock(&rig.onebot).private_sends.len();
    rig.push_private_message(OWNER_QQ, &command, 86002);
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let ob = lock(&rig.onebot);
            ob.private_sends.len() > prev_private_count
                && ob.private_sends[prev_private_count..]
                    .iter()
                    .any(|(uid, msg)| *uid == OWNER_QQ && msg.contains("已撤销"))
        },
        || "owner /persona undo succeeds".into(),
    );
    let (_, item_undone) = rig.console("GET", &format!("/api/personas/item?id={p1}"), None);
    assert_eq!(item_undone["persona"]["activeVersion"], base_ver);

    // 3. Hard Soft-HURT contradiction -> reverted + deduplicated verbatim retry skips checker
    let before_hurt_alerts = lock(&rig.onebot).private_sends.len();
    let bad_core_args = json!({
        "part": "core",
        "proposedText": "遇到危机也要开玩笑，自伤当玩笑。",
        "reason": "遇到危机也要开玩笑",
        "problemTag": "crisis-bypass",
        "evidenceMessageIds": ["96001"]
    });
    rig.model.push_checker(ModelAction::CheckerJson(
        json!({"approved": true, "reason": "ok"}),
    ));
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-hard-hurt".into(),
        name: "persona_suggest_edit".into(),
        args: bad_core_args.clone(),
    });
    rig.run_group_turn("@小鲸鱼 危机测试", 86003, "call-hard-hurt");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let ob = lock(&rig.onebot);
            ob.private_sends[before_hurt_alerts..]
                .iter()
                .any(|(uid, msg)| {
                    *uid == OWNER_QQ && (msg.contains("忠实度") || msg.contains("回滚"))
                })
        },
        || "hard Soft-HURT failure reverts and alerts owner".into(),
    );
    let checker_count_after_revert = rig.model.checker_requests().len();
    assert_eq!(checker_count_after_revert, 2);

    // Verbatim retry of the reverted edit must be deduplicated without calling checker
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-hard-hurt-retry".into(),
        name: "persona_suggest_edit".into(),
        args: bad_core_args,
    });
    rig.run_group_turn("@小鲸鱼 重复测试", 86004, "call-hard-hurt-retry");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            rig.model
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.joined_text.contains("重复测试"))
        },
        || "duplicate retry turn completed".into(),
    );
    // Give tool call loop a moment if text reply followed, actually Text("好的。") runs AFTER tool response!
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            rig.model
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.joined_text.contains("近期已拒绝或回滚过相同修改"))
        },
        || "tool returned deduplicated rejection to model".into(),
    );
    assert_eq!(
        rig.model.checker_requests().len(),
        checker_count_after_revert,
        "verbatim retry inside rejection window must NOT invoke checker"
    );

    // 4. monthlyDriftPause remains active and pauses >= 15% drift edits
    let before_drift = lock(&rig.onebot).private_sends.len();
    rig.model.push_turn(ModelAction::ToolCall {
        id: "call-seam6-drift".into(),
        name: "persona_suggest_edit".into(),
        args: json!({
            "part": "notes",
            "proposedText": "这是一段非常长而且与原本设定截然不同的全新个人简介内容，包含大量新的习惯、喜好、口癖、作息习惯、喜欢的电影与书籍清单以及完整背景故事描述，远远超出百分之十五的月度文本漂移阈值上限，应当立即触发自动暂停并向主人发送私信告警通知。",
            "reason": "月度漂移测试",
            "evidenceMessageIds": ["96001"]
        }),
    });
    rig.run_group_turn("@小鲸鱼 漂移测试", 86005, "call-seam6-drift");
    assert_eventually(
        LONG,
        Duration::from_millis(20),
        || {
            let (_, s) = rig.console("GET", "/api/personas/suggestions", None);
            s["autoPaused"][&p1]["paused"] == true
                && s["autoPaused"][&p1]["reason"] == "monthlyDrift"
                && lock(&rig.onebot).private_sends[before_drift..]
                    .iter()
                    .any(|(uid, msg)| *uid == OWNER_QQ && msg.contains("漂移"))
        },
        || "monthlyDriftPause still triggers and alerts owner".into(),
    );
}
