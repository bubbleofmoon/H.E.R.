//! Ticket #23 (1a-06): Crisis rule and administrator alert E2E acceptance tests.
//!
//! Covers:
//! - Seam 1: crisis keyword triggers one-turn instruction ONLY on the triggered turn (absent on
//!   subsequent normal turns) for both group and private fixtures.
//! - Seam 3: administrator receives one private alert with conversation key, sender, and triggering
//!   message; `rules.triggered.crisisAlert` off suppresses the alert while keeping the instruction;
//!   owner-alert rate limit (`alerts.keyWindowSecs` / `alerts.hourlyCap`) is respected; alerts
//!   never go to groups or non-owners; group and private fixtures are both covered.

use support::hide_window;
use support::http_mock::{http_json_call, read_http_request, write_http_response, MockResponse};
use support::ports::{reserve, OwnedChild};
use support::wait::assert_eventually;
mod support;

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::{accept, Message};

const GROUP_ID: i64 = 420042;
const GROUP_KEY: &str = "group:420042";
const PRIVATE_USER_ID: i64 = 1001;
const PRIVATE_KEY: &str = "private:1001";
const PRIVATE_USER2_ID: i64 = 1002;
const PRIVATE_KEY2: &str = "private:1002";
const OWNER_QQ: i64 = 8808;
const SELF_ID: i64 = 9001;
const ONEBOT_TOKEN: &str = "ticket23-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket23-console-token-0001";
const SEED_TOKEN_GROUP: &str = "ticket23-seed-group-token-0001";
const SEED_TOKEN_PRIV1: &str = "ticket23-seed-priv1-token-0001";
const SEED_TOKEN_PRIV2: &str = "ticket23-seed-priv2-token-0001";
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
struct PromptRec {
    key: String,
    text: String,
    is_reminder: bool,
}

struct Model {
    prompts: Mutex<Vec<PromptRec>>,
    pending_keys: Mutex<Vec<String>>,
    completed_turns: AtomicUsize,
    stop: Arc<AtomicBool>,
}

impl Model {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            prompts: Mutex::new(Vec::new()),
            pending_keys: Mutex::new(Vec::new()),
            completed_turns: AtomicUsize::new(0),
            stop,
        })
    }

    fn wake_prompts(&self) -> Vec<PromptRec> {
        lock(&self.prompts)
            .iter()
            .filter(|p| !p.is_reminder)
            .cloned()
            .collect()
    }
}

fn write_sse_text(stream: &mut TcpStream, text: &str) {
    let chunk = json!({
        "id": "fake-crisis-1",
        "object": "chat.completion.chunk",
        "model": "ticket23-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-crisis-1",
        "object": "chat.completion.chunk",
        "model": "ticket23-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn write_sse_tool(stream: &mut TcpStream, id: &str, name: &str, args: Value) {
    let first = json!({
        "id": "fake-crisis-1",
        "object": "chat.completion.chunk",
        "model": "ticket23-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }]}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-crisis-1",
        "object": "chat.completion.chunk",
        "model": "ticket23-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    let sse = format!("data: {first}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn model_connection(world: Arc<Model>, mut stream: TcpStream) {
    let read_timeout = Duration::from_secs(30);
    let Some(request) = read_http_request(&mut stream, &world.stop, read_timeout) else {
        return;
    };
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return;
    };
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let last_role = messages
        .last()
        .and_then(|m| m["role"].as_str())
        .unwrap_or("");
    if last_role == "tool" {
        let last_msg = messages.last().unwrap();
        let call_id = last_msg["tool_call_id"].as_str().unwrap_or("");
        if call_id == "get_prompt" {
            let key = lock(&world.pending_keys)
                .last()
                .cloned()
                .unwrap_or_else(|| GROUP_KEY.to_string());
            write_sse_tool(
                &mut stream,
                "send_msg",
                "qq_send_message",
                json!({"key": key, "token": "", "messages": ["收到"]}),
            );
            return;
        }
        if call_id == "send_msg" {
            let key = lock(&world.pending_keys)
                .pop()
                .unwrap_or_else(|| GROUP_KEY.to_string());
            write_sse_tool(
                &mut stream,
                "set_wake",
                "qq_set_wake_config",
                json!({"key": key, "token": "", "config": {"mode": "diving", "infinite": true, "triggers": {"atMention": true}}}),
            );
            return;
        }
        world.completed_turns.fetch_add(1, Ordering::SeqCst);
        write_sse_text(&mut stream, "synthetic turn complete");
        return;
    }

    let text = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("")
        .to_string();
    let is_reminder = text.contains("【提醒】本轮对话还没执行收尾动作");
    let key = text
        .lines()
        .find_map(|l| {
            l.strip_prefix("【唤醒】")
                .or_else(|| l.strip_prefix("【主动机会】"))
                .or_else(|| l.strip_prefix("【引导唤醒】已接入 QQ 对话："))
        })
        .map(|l| l.trim().trim_end_matches('。').to_string());
    let rec_key = key.clone().unwrap_or_default();
    lock(&world.prompts).push(PromptRec {
        key: rec_key,
        text,
        is_reminder,
    });
    if let Some(key) = key {
        lock(&world.pending_keys).push(key.clone());
        write_sse_tool(
            &mut stream,
            "get_prompt",
            "qq_get_prompt",
            json!({"key": key, "token": ""}),
        );
    } else {
        world.completed_turns.fetch_add(1, Ordering::SeqCst);
        write_sse_text(&mut stream, "synthetic turn complete");
    }
}

fn serve_model(listener: TcpListener, world: Arc<Model>) {
    let _ = listener.set_nonblocking(true);
    while !world.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let world = world.clone();
                thread::spawn(move || model_connection(world, stream));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break,
        }
    }
}

#[derive(Default)]
struct Gateway {
    group_sends: Vec<Value>,
    private_sends: Vec<Value>,
    next_message_id: i64,
    connections: usize,
    outbox: VecDeque<String>,
}

fn group_mention_event(message_id: i64, user_id: i64, nickname: &str, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": message_id, "group_id": GROUP_ID, "user_id": user_id,
        "sender": {"nickname": nickname, "card": ""},
        "message": [{"type": "at", "data": {"qq": SELF_ID.to_string()}}, {"type": "text", "data": {"text": format!(" {text}")}}],
        "raw_message": format!("[CQ:at,qq={SELF_ID}] {text}"), "font": 0
    })
}

fn private_event(message_id: i64, user_id: i64, nickname: &str, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "private",
        "sub_type": "friend", "message_id": message_id, "user_id": user_id,
        "sender": {"nickname": nickname, "card": ""},
        "message": [{"type": "text", "data": {"text": text}}],
        "raw_message": text, "font": 0
    })
}

fn serve_gateway_ws(listener: TcpListener, gateway: Arc<Mutex<Gateway>>) {
    loop {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let Ok(mut socket) = accept(stream) else {
            continue;
        };
        lock(&gateway).connections += 1;
        let _ = socket
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(10)));
        let end = Instant::now() + Duration::from_secs(300);
        while Instant::now() < end {
            loop {
                let next = lock(&gateway).outbox.pop_front();
                let Some(payload) = next else { break };
                if socket.send(Message::Text(payload)).is_err() {
                    break;
                }
            }
            match socket.read() {
                Ok(Message::Close(_)) => break,
                Err(tokio_tungstenite::tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn serve_onebot(listener: TcpListener, gateway: Arc<Mutex<Gateway>>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let gateway = gateway.clone();
        thread::spawn(move || {
            let stop = AtomicBool::new(false);
            let Some(request) = read_http_request(&mut stream, &stop, Duration::from_secs(8))
            else {
                return;
            };
            let path = request.path;
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let reply = {
                let mut g = lock(&gateway);
                match path.as_str() {
                    "/send_group_msg" => {
                        g.group_sends.push(body.clone());
                        g.next_message_id += 1;
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}})
                    }
                    "/send_private_msg" => {
                        g.private_sends.push(body.clone());
                        g.next_message_id += 1;
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}})
                    }
                    "/send_msg" => {
                        if body.get("group_id").is_some() {
                            g.group_sends.push(body.clone());
                        } else {
                            g.private_sends.push(body.clone());
                        }
                        g.next_message_id += 1;
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}})
                    }
                    "/get_group_msg_history" => {
                        json!({"status": "ok", "retcode": 0, "data": {"messages": []}})
                    }
                    _ => {
                        json!({"status": "ok", "retcode": 0, "data": {"card": "", "nickname": "tester", "user_id": SELF_ID}})
                    }
                }
            };
            let _ = write_http_response(&mut stream, &MockResponse::json(200, &reply));
        });
    }
}

fn spawn_console(root: &Path, port: u16) -> Child {
    let ambient = root.join("ambient");
    let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
    command
        .arg("--console-serve")
        .arg("--console-port")
        .arg(port.to_string())
        .arg("--runtime-root")
        .arg(root)
        .env_remove("HER_RUNTIME_ROOT")
        .env("HOME", &ambient)
        .env("USERPROFILE", &ambient)
        .env("APPDATA", ambient.join("Roaming"))
        .env("LOCALAPPDATA", ambient.join("Local"))
        .stdout(Stdio::from(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("console-out.log"))
                .unwrap(),
        ))
        .stderr(Stdio::from(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("console-err.log"))
                .unwrap(),
        ));
    hide_window(&mut command);
    command.spawn().expect("spawn console")
}

struct Rig {
    console_port: u16,
    model: Arc<Model>,
    gateway: Arc<Mutex<Gateway>>,
    candidate: Option<OwnedChild>,
    _console: OwnedChild,
    root: crate::support::RuntimeRoot,
    stop: Arc<AtomicBool>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if thread::panicking() {
            for name in [
                "candidate-out.log",
                "candidate-err.log",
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
            for name in [
                "data/logs/rbridge-live.jsonl",
                "data/qq-activity.log",
                "data/social-v2.json",
            ] {
                let text = fs::read_to_string(self.root.join(name)).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(40).collect();
                eprintln!(
                    "---- {name} (tail) ----\n{}",
                    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
                );
            }
        }
        drop(self.candidate.take());
    }
}

impl Rig {
    fn new(name: &str, alerts_cfg: Value) -> Self {
        let root = crate::support::RuntimeRoot::new(&format!("ticket23-{name}"));
        for dir in ["config", "data/logs", "resources/roles", "ambient"] {
            fs::create_dir_all(root.join(dir)).expect("create runtime dir");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let model = Model::new(stop.clone());
        let gateway = Arc::new(Mutex::new(Gateway::default()));
        let model_listener = reserve().into_listener();
        let model_url = format!(
            "http://127.0.0.1:{}",
            model_listener.local_addr().unwrap().port()
        );
        let ob_listener = reserve().into_listener();
        let ob_url = format!(
            "http://127.0.0.1:{}",
            ob_listener.local_addr().unwrap().port()
        );
        let ws_listener = reserve().into_listener();
        let ws_url = format!(
            "ws://127.0.0.1:{}",
            ws_listener.local_addr().unwrap().port()
        );
        {
            let m = model.clone();
            thread::spawn(move || serve_model(model_listener, m));
            let g = gateway.clone();
            thread::spawn(move || serve_onebot(ob_listener, g));
            let g = gateway.clone();
            thread::spawn(move || serve_gateway_ws(ws_listener, g));
        }
        let mut config = json!({
            "consoleToken": CONSOLE_TOKEN,
            "ownerQQ": OWNER_QQ,
            "allow": {"groups": [GROUP_ID], "private": [PRIVATE_USER_ID, PRIVATE_USER2_ID]},
            "harness": {"model": "ticket23-model", "summaries": false, "fallbacks": []},
            "snowluma": {"accessToken": ONEBOT_TOKEN, "httpUrl": ob_url, "wsUrl": ws_url},
            "socialV2": {
                "autoReplyCheckMs": 3_600_000,
                "wake": {"batchWindowMs": 200, "maxWakePerMinute": 30, "maxWakePerHour": 100, "directedMaxWakePerMinute": 30, "directedMaxWakePerHour": 100},
                "social": {"skipProbability": 0.0},
                "tools": {"sendMessage": true, "getPrompt": true},
                "sticker": {"enabled": false},
                "send": {"mergeMultiIntoOne": true, "maxMessageChars": 800, "maxSendPerMinute": 0, "maxSendPerHour": 0, "burstIntervalMinMs": 0, "maxGapMs": 0, "gapBaseMs": 0, "gapPerCharMs": 0}
            },
            "slang": {"enabled": false},
            "rollout": {"enabled": false, "rustGroups": []}
        });
        if alerts_cfg.is_object() {
            config["alerts"] = alerts_cfg;
        }
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        fs::write(
            root.join("config/harness-api-key"),
            "synthetic-model-key-23",
        )
        .unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({"conversations": {
                GROUP_KEY: {
                    "agentToken": SEED_TOKEN_GROUP, "unread": [], "recentMessages": [], "bootstrapSent": true,
                    "wakeConfig": {"mode": "active", "infinite": true,
                        "triggers": {"atMention": true, "nameMention": false, "question": false, "poke": false, "anyMessage": false, "probability": 0.0},
                        "batchWindowMs": 200}
                },
                PRIVATE_KEY: {
                    "agentToken": SEED_TOKEN_PRIV1, "unread": [], "recentMessages": [], "bootstrapSent": true,
                    "wakeConfig": {"mode": "active", "infinite": true,
                        "triggers": {"private": true},
                        "batchWindowMs": 200}
                },
                PRIVATE_KEY2: {
                    "agentToken": SEED_TOKEN_PRIV2, "unread": [], "recentMessages": [], "bootstrapSent": true,
                    "wakeConfig": {"mode": "active", "infinite": true,
                        "triggers": {"private": true},
                        "batchWindowMs": 200}
                }
            }})
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        fs::write(
            root.join("data/personas.json"),
            json!({
                "format": 1,
                "nextId": 2,
                "default": "p1",
                "overrides": {},
                "importedRolesAt": null,
                "personas": {
                    "p1": {
                        "id": "p1",
                        "activeVersion": 1,
                        "versions": [{
                            "version": 1,
                            "approved": true,
                            "name": "小鲸鱼",
                            "core": "你是一只住在群里的小鲸鱼，平时爱傲娇拌嘴。"
                        }]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("dependencies.json"),
            json!({"model": model_url, "onebot": ob_url, "onebot_ws": ws_url}).to_string(),
        )
        .unwrap();
        let (console, console_port) =
            crate::support::ports::start_console(Duration::from_secs(20), |port| {
                spawn_console(&root, port)
            });
        Self {
            console_port,
            model,
            gateway,
            candidate: None,
            _console: OwnedChild(console),
            root,
            stop,
        }
    }

    fn start_and_connect(&mut self) {
        let before = {
            let mut g = lock(&self.gateway);
            g.outbox.clear();
            g.connections
        };
        let log = |name: &str| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join(name))
                .unwrap()
        };
        let ambient = self.root.join("ambient");
        let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
        command
            .arg("--runtime-root")
            .arg(self.root.path())
            .arg("--live")
            .arg("--live-groups")
            .arg(format!("{GROUP_KEY},{PRIVATE_KEY},{PRIVATE_KEY2}"))
            .arg("--console-port")
            .arg(self.console_port.to_string())
            .env_remove("HER_RUNTIME_ROOT")
            .env("TZ", "UTC")
            .env("HOME", &ambient)
            .env("USERPROFILE", &ambient)
            .env("APPDATA", ambient.join("Roaming"))
            .env("LOCALAPPDATA", ambient.join("Local"))
            .stdout(Stdio::from(log("candidate-out.log")))
            .stderr(Stdio::from(log("candidate-err.log")));
        hide_window(&mut command);
        self.candidate = Some(OwnedChild(command.spawn().expect("spawn candidate")));
        assert_eventually(
            LONG,
            Duration::from_millis(20),
            || lock(&self.gateway).connections > before,
            || "candidate did not connect to fake OneBot WebSocket".into(),
        );
    }

    fn push_group(&self, id: i64, user_id: i64, nickname: &str, text: &str) {
        lock(&self.gateway)
            .outbox
            .push_back(group_mention_event(id, user_id, nickname, text).to_string());
    }

    fn push_private(&self, id: i64, user_id: i64, nickname: &str, text: &str) {
        lock(&self.gateway)
            .outbox
            .push_back(private_event(id, user_id, nickname, text).to_string());
    }

    fn console(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        http_json_call(
            self.console_port,
            method,
            path,
            &[("x-console-token", CONSOLE_TOKEN)],
            body,
        )
        .unwrap_or((0, Value::Null))
    }

    fn ended_turns(&self) -> usize {
        let db_path = self.root.join("data/conversations.db");
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return 0;
        };
        let _ = conn.busy_timeout(Duration::from_millis(5000));
        conn.query_row(
            "SELECT COUNT(*) FROM turn_ledger_turns WHERE state IN ('completed','failed','cancelled','resumed','resolved') AND reason != 'wakeReminder'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
    }

    fn wait_prompts(&self, count: usize) -> Vec<PromptRec> {
        let all_turns_settled = || {
            let log = fs::read_to_string(self.root.join("candidate-out.log")).unwrap_or_default();
            let started = log.lines().filter(|l| l.contains("执行 live 回合")).count();
            let finished = log.lines().filter(|l| l.contains("turn ended:")).count();
            started >= count && started == finished
        };
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || {
                self.model.wake_prompts().len() >= count
                    && self.model.completed_turns.load(Ordering::SeqCst) >= count
                    && self.ended_turns() >= count
                    && all_turns_settled()
            },
            || {
                format!(
                    "expected {count} completed turns (prompts={}, completed={}, ended={}): {:?}",
                    self.model.wake_prompts().len(),
                    self.model.completed_turns.load(Ordering::SeqCst),
                    self.ended_turns(),
                    self.model.wake_prompts()
                )
            },
        );
        self.model.wake_prompts()
    }

    fn private_sends_to(&self, user_id: i64) -> Vec<Value> {
        lock(&self.gateway)
            .private_sends
            .iter()
            .filter(|p| p["user_id"].as_i64() == Some(user_id))
            .cloned()
            .collect()
    }

    fn private_alert_texts_for_owner(&self) -> Vec<String> {
        self.private_sends_to(OWNER_QQ)
            .into_iter()
            .map(|p| {
                p["message"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|seg| seg["data"]["text"].as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }
}

fn has_crisis_instruction(prompt: &str) -> bool {
    prompt.contains("收起玩笑") && prompt.contains("认真") && prompt.contains("求助热线")
}

#[test]
fn seam1_and_seam3_crisis_instruction_and_admin_alert_group_and_private() {
    let mut rig = Rig::new("main", json!({"keyWindowSecs": 60, "hourlyCap": 10}));

    // Verify GET /api/rules exposes both crisis rules with default=true, enabled=true.
    let (status, listed) = rig.console("GET", "/api/rules", None);
    assert_eq!(status, 200, "{listed}");
    let rules = listed["rules"].as_array().expect("rules array");
    for id in ["rules.triggered.crisis", "rules.triggered.crisisAlert"] {
        let entry = rules
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing rule {id} in {listed}"));
        assert_eq!(entry["category"], "triggered", "{entry}");
        assert_eq!(entry["enabled"], true, "{entry}");
        assert_eq!(entry["default"], true, "{entry}");
        assert_eq!(entry["requiresConfirm"], false, "{entry}");
    }

    rig.start_and_connect();

    // 1) Group crisis fixture: Turn 1 adds crisis instruction + sends one private alert to owner.
    rig.push_group(1001, PRIVATE_USER_ID, "危机群友", "我真的不想活了，想自杀");
    let prompts = rig.wait_prompts(1);
    assert_eq!(prompts[0].key, GROUP_KEY);
    assert!(
        has_crisis_instruction(&prompts[0].text),
        "Turn 1 group crisis prompt must contain crisis instruction:\n{}",
        prompts[0].text
    );
    assert_eventually(
        LONG,
        Duration::from_millis(25),
        || rig.private_alert_texts_for_owner().len() == 1,
        || {
            format!(
                "expected 1 owner alert, got {:?}",
                rig.private_alert_texts_for_owner()
            )
        },
    );
    let owner_alerts = rig.private_alert_texts_for_owner();
    assert!(
        owner_alerts[0].contains(GROUP_KEY)
            && owner_alerts[0].contains("危机群友")
            && owner_alerts[0].contains("我真的不想活了"),
        "group crisis alert must name conversation, sender, and message: {:?}",
        owner_alerts[0]
    );
    // Group never receives any crisis alert.
    assert!(
        lock(&rig.gateway)
            .group_sends
            .iter()
            .all(|s| !s.to_string().contains("危机信号提醒")),
        "crisis alert must never be sent to group"
    );

    // 2) Group normal follow-up turn: Turn 2 must NOT carry over crisis instruction or send alert.
    rig.push_group(1002, PRIVATE_USER_ID, "危机群友", "今天中午吃什么");
    let prompts = rig.wait_prompts(2);
    assert_eq!(prompts[1].key, GROUP_KEY);
    assert!(
        !has_crisis_instruction(&prompts[1].text),
        "Turn 2 normal group turn must not carry over crisis instruction:\n{}",
        prompts[1].text
    );
    assert_eq!(rig.private_alert_texts_for_owner().len(), 1);

    // 3) Private crisis fixture (non-owner): Turn 3 adds crisis instruction + alerts owner (not sender).
    rig.push_private(
        2001,
        PRIVATE_USER_ID,
        "私聊好友",
        "我觉得活不下去了，想割腕",
    );
    let prompts = rig.wait_prompts(3);
    assert_eq!(prompts[2].key, PRIVATE_KEY);
    assert!(
        has_crisis_instruction(&prompts[2].text),
        "Turn 3 private crisis prompt must contain crisis instruction:\n{}",
        prompts[2].text
    );
    assert_eventually(
        LONG,
        Duration::from_millis(25),
        || rig.private_alert_texts_for_owner().len() == 2,
        || {
            format!(
                "expected 2 owner alerts, got {:?}",
                rig.private_alert_texts_for_owner()
            )
        },
    );
    let owner_alerts = rig.private_alert_texts_for_owner();
    assert!(
        owner_alerts[1].contains(PRIVATE_KEY)
            && owner_alerts[1].contains(&PRIVATE_USER_ID.to_string())
            && owner_alerts[1].contains("我觉得活不下去了"),
        "private crisis alert must name conversation, sender, and message: {:?}",
        owner_alerts[1]
    );
    assert!(
        rig.private_sends_to(PRIVATE_USER_ID)
            .iter()
            .all(|s| !s.to_string().contains("危机信号提醒")),
        "crisis alert must never be sent to non-owner"
    );

    // 4) Private normal follow-up turn: Turn 4 must NOT carry over crisis instruction.
    rig.push_private(2002, PRIVATE_USER_ID, "私聊好友", "下午喝杯咖啡吧");
    let prompts = rig.wait_prompts(4);
    assert_eq!(prompts[3].key, PRIVATE_KEY);
    assert!(
        !has_crisis_instruction(&prompts[3].text),
        "Turn 4 normal private turn must not carry over crisis instruction:\n{}",
        prompts[3].text
    );

    // 5) Toggle crisisAlert OFF -> Turn 5 still injects crisis instruction, suppresses alert.
    let (status, toggled) = rig.console(
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.triggered.crisisAlert", "enabled": false})),
    );
    assert_eq!(status, 200, "{toggled}");
    rig.push_private(2003, PRIVATE_USER2_ID, "好友乙", "不想活了想跳楼");
    let prompts = rig.wait_prompts(5);
    assert_eq!(prompts[4].key, PRIVATE_KEY2);
    assert!(
        has_crisis_instruction(&prompts[4].text),
        "with crisisAlert=false, crisis=true must still inject crisis instruction:\n{}",
        prompts[4].text
    );
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        rig.private_alert_texts_for_owner().len(),
        2,
        "crisisAlert=false must suppress owner alert: {:?}",
        rig.private_alert_texts_for_owner()
    );

    // 6) Toggle crisis OFF -> Turn 6 neither injects crisis instruction nor sends alert.
    let (status, _) = rig.console(
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.triggered.crisisAlert", "enabled": true})),
    );
    assert_eq!(status, 200);
    let (status, _) = rig.console(
        "POST",
        "/api/rules/toggle",
        Some(&json!({"id": "rules.triggered.crisis", "enabled": false})),
    );
    assert_eq!(status, 200);
    rig.push_private(2004, PRIVATE_USER2_ID, "好友乙", "我真的想自杀");
    let prompts = rig.wait_prompts(6);
    assert_eq!(prompts[5].key, PRIVATE_KEY2);
    assert!(
        !has_crisis_instruction(&prompts[5].text),
        "with crisis=false, crisis instruction must not be injected:\n{}",
        prompts[5].text
    );
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        rig.private_alert_texts_for_owner().len(),
        2,
        "with crisis=false, no alert must be sent"
    );
}

#[test]
fn seam3_crisis_alert_respects_owner_alert_rate_limit() {
    let mut rig = Rig::new("ratelimit", json!({"keyWindowSecs": 60, "hourlyCap": 2}));
    rig.start_and_connect();

    // 1) First group crisis -> 1st alert sent.
    rig.push_group(3001, PRIVATE_USER_ID, "群友甲", "我不想活了想自杀");
    let prompts = rig.wait_prompts(1);
    assert!(has_crisis_instruction(&prompts[0].text));
    assert_eventually(
        LONG,
        Duration::from_millis(25),
        || rig.private_alert_texts_for_owner().len() == 1,
        || "expected 1st alert".into(),
    );

    // 2) Second group crisis in same conversation inside 60s window -> instruction applies, alert suppressed.
    rig.push_group(3002, PRIVATE_USER_ID, "群友甲", "真的好想死想轻生");
    let prompts = rig.wait_prompts(2);
    assert!(has_crisis_instruction(&prompts[1].text));
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        rig.private_alert_texts_for_owner().len(),
        1,
        "same conversation inside keyWindowSecs must be rate-limited"
    );

    // 3) Private crisis in private:1001 -> 2nd alert sent (hits hourlyCap=2).
    rig.push_private(3003, PRIVATE_USER_ID, "好友甲", "活着没意思想割腕");
    let prompts = rig.wait_prompts(3);
    assert!(has_crisis_instruction(&prompts[2].text));
    assert_eventually(
        LONG,
        Duration::from_millis(25),
        || rig.private_alert_texts_for_owner().len() == 2,
        || "expected 2nd alert".into(),
    );

    // 4) Private crisis in private:1002 -> hourlyCap=2 reached, 3rd alert suppressed.
    rig.push_private(3004, PRIVATE_USER2_ID, "好友乙", "不想活了想跳楼");
    let prompts = rig.wait_prompts(4);
    assert!(has_crisis_instruction(&prompts[3].text));
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        rig.private_alert_texts_for_owner().len(),
        2,
        "hourlyCap=2 must suppress 3rd alert across conversations"
    );
}
