//! ticket 11 external-behaviour acceptance: persona (role) injection, the delivered prompt text
//! (clock line, briefing before current state), the operator's initial prompt (first actual session hydration, again after a
//! session reset, never twice across restarts) and the console that maintains all of it.
//!
//! Everything runs against real `her` processes (live bridge + `--console-serve`) on a
//! synthetic runtime root, a fake OpenAI model (the simulated model reads the prompt it was given, asks
//! `qq_get_prompt` through the public console route with the token from the prompt, then sends
//! through the public send route), a fake OneBot WebSocket gateway and HTTP API. No real QQ
//! or model endpoint is contacted.

use support::hide_window;
use support::http_mock::{http_json_call, read_http_request, write_http_response, MockResponse};
use support::ports::{reserve, OwnedChild};
use support::wait::{assert_eventually, wait_until};
#[path = "fixtures/model_copy.rs"]
mod model_copy;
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
const SELF_ID: i64 = 9001;
const ONEBOT_TOKEN: &str = "ticket11-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket11-console-token-0001";
const SEED_TOKEN: &str = "ticket11-seed-agent-token-0001";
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

// ───────────────────────── fake OpenAI-compatible model ─────────────────────────

#[derive(Clone, Debug)]
struct PromptRec {
    text: String,
    is_reminder: bool,
    prior_count: usize,
    key: Option<String>,
    /// What `qq_get_prompt` answered while this turn ran (the model's view of its role).
    get_prompt: Value,
}

struct Model {
    prompts: Mutex<Vec<PromptRec>>,
    completed_turns: AtomicUsize,
    stop: Arc<AtomicBool>,
}

impl Model {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            prompts: Mutex::new(Vec::new()),
            completed_turns: AtomicUsize::new(0),
            stop,
        })
    }

    fn prompts(&self) -> Vec<PromptRec> {
        lock(&self.prompts).clone()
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
    let mut sse = String::new();
    let chunk = json!({
        "id": "fake-persona-1",
        "object": "chat.completion.chunk",
        "model": "ticket11-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-persona-1",
        "object": "chat.completion.chunk",
        "model": "ticket11-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    sse.push_str(&format!(
        "data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"
    ));
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn write_sse_tool(stream: &mut TcpStream, id: &str, name: &str, args: Value) {
    let first = json!({
        "id": "fake-persona-1",
        "object": "chat.completion.chunk",
        "model": "ticket11-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }]}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-persona-1",
        "object": "chat.completion.chunk",
        "model": "ticket11-model",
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
    let started = Instant::now();
    let Some(request) = read_http_request(&mut stream, &world.stop, read_timeout) else {
        if !world.stop.load(Ordering::SeqCst) {
            let elapsed = started.elapsed();
            eprintln!(
                "[persona-prompt-fake-model] read_http_request returned None after {elapsed:?}"
            );
            assert!(
                elapsed < read_timeout,
                "fake model read_http_request timed out after {elapsed:?}"
            );
        }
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
            let parsed: Value = serde_json::from_str(last_msg["content"].as_str().unwrap_or(""))
                .unwrap_or(Value::Null);
            let body = parsed
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(parsed);
            let mut prompts = lock(&world.prompts);
            let target_key = prompts
                .iter()
                .rev()
                .find(|p| p.get_prompt.is_null())
                .and_then(|p| p.key.clone())
                .unwrap_or_else(|| GROUP_KEY.to_string());
            if let Some(rec) = prompts.iter_mut().rev().find(|p| p.get_prompt.is_null()) {
                rec.get_prompt = json!({"status": 200, "body": body});
            }
            drop(prompts);
            write_sse_tool(
                &mut stream,
                "send_msg",
                "qq_send_message",
                json!({"key": target_key, "token": "", "messages": ["收到"]}),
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
    let prior_count = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .count()
        .saturating_sub(1);
    let is_reminder = text.contains("【提醒】本轮对话还没执行收尾动作");
    let key = text
        .lines()
        .find_map(|l| {
            l.strip_prefix("【唤醒】")
                .or_else(|| l.strip_prefix("【主动机会】"))
                .or_else(|| l.strip_prefix("【引导唤醒】已接入 QQ 对话："))
        })
        .map(|l| l.trim().trim_end_matches('。').to_string());
    lock(&world.prompts).push(PromptRec {
        text,
        is_reminder,
        prior_count,
        key: key.clone(),
        get_prompt: Value::Null,
    });
    if let Some(key) = key {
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

// ───────────────────────── fake OneBot ─────────────────────────

#[derive(Default)]
struct Gateway {
    sends: Vec<Value>,
    private_sends: Vec<Value>,
    next_message_id: i64,
    connections: usize,
    outbox: VecDeque<String>,
}

fn mention_event(message_id: i64, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": message_id, "group_id": GROUP_ID, "user_id": 1001,
        "sender": {"nickname": "tester", "card": ""},
        "message": [{"type": "at", "data": {"qq": SELF_ID.to_string()}}, {"type": "text", "data": {"text": format!(" {text}")}}],
        "raw_message": format!("[CQ:at,qq={SELF_ID}] {text}"), "font": 0
    })
}

fn plain_event(message_id: i64, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": message_id, "group_id": GROUP_ID, "user_id": 1001,
        "sender": {"nickname": "tester", "card": ""},
        "message": [{"type": "text", "data": {"text": text}}],
        "raw_message": text, "font": 0
    })
}

fn private_event(message_id: i64, user_id: i64, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "private",
        "sub_type": "friend", "message_id": message_id, "user_id": user_id,
        "sender": {"nickname": "管理员"},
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
                    "/send_group_msg" | "/send_msg" => {
                        g.sends.push(body.clone());
                        g.next_message_id += 1;
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}})
                    }
                    "/send_private_msg" => {
                        g.private_sends.push(body.clone());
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

// ───────────────────────── rig ─────────────────────────

struct Rig {
    console_port: u16,
    model: Arc<Model>,
    gateway: Arc<Mutex<Gateway>>,
    // Stop child processes before `RuntimeRoot::drop` removes `root`.
    candidate: Option<OwnedChild>,
    console: OwnedChild,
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
        }
        drop(self.candidate.take());
    }
}

/// Initial files of the synthetic root.
struct Seed {
    bootstrap_sent: bool,
    /// `role-map.json` content, if any.
    role_map: Option<Value>,
    /// `current-role.json` content, if any.
    current_role: Option<Value>,
    /// `(name, content)` role cards under `resources/roles`.
    roles: Vec<(&'static str, &'static str)>,
    /// `initial-prompts.json` content, if any.
    initial_prompts: Option<Value>,
    /// `personas.json` content, if any.
    personas: Option<Value>,
    /// Extra keys merged into the `config.json` top level.
    config: Value,
}

impl Default for Seed {
    fn default() -> Self {
        Seed {
            bootstrap_sent: false,
            role_map: None,
            current_role: None,
            roles: Vec::new(),
            initial_prompts: None,
            personas: None,
            config: json!({}),
        }
    }
}

impl Rig {
    fn new(name: &str, seed: Seed) -> Self {
        Self::new_with_console_hook(name, seed, |_| {})
    }

    fn new_with_console_hook(name: &str, seed: Seed, mut after_release: impl FnMut(u16)) -> Self {
        let root = crate::support::RuntimeRoot::new(&format!("ticket11-{name}"));
        for dir in ["config", "data/logs", "resources/roles", "ambient"] {
            fs::create_dir_all(root.join(dir)).expect("create runtime dir");
        }
        // start_console names the console port before each spawn; the fakes below bind theirs first.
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
            "consoleToken": CONSOLE_TOKEN, "ownerQQ": 8808,
            "allow": {"groups": [GROUP_ID], "private": []},
            "harness": {"model": "ticket11-model", "summaries": false, "fallbacks": []},
            "snowluma": {"accessToken": ONEBOT_TOKEN, "httpUrl": ob_url, "wsUrl": ws_url},
            "socialV2": {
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
        fs::write(
            root.join("config/harness-api-key"),
            "synthetic-model-key-11",
        )
        .unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({"conversations": {GROUP_KEY: {
                "agentToken": SEED_TOKEN, "unread": [], "recentMessages": [], "bootstrapSent": seed.bootstrap_sent,
                "wakeConfig": {"mode": "active", "infinite": true,
                    "triggers": {"atMention": true, "nameMention": false, "question": false, "poke": false, "anyMessage": false, "probability": 0.0},
                    "batchWindowMs": 1000}
            }}})
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        fs::write(
            root.join("dependencies.json"),
            json!({"model": model_url, "onebot": ob_url, "onebot_ws": ws_url}).to_string(),
        )
        .unwrap();
        if let Some(map) = &seed.role_map {
            fs::write(root.join("data/role-map.json"), map.to_string()).unwrap();
        }
        if let Some(current) = &seed.current_role {
            fs::write(root.join("data/current-role.json"), current.to_string()).unwrap();
        }
        for (name, content) in &seed.roles {
            fs::write(root.join(format!("resources/roles/{name}.md")), content).unwrap();
        }
        if let Some(prompts) = &seed.initial_prompts {
            fs::write(root.join("data/initial-prompts.json"), prompts.to_string()).unwrap();
        }
        if let Some(personas) = &seed.personas {
            fs::write(root.join("data/personas.json"), personas.to_string()).unwrap();
        }
        let (console, console_port) =
            crate::support::ports::start_console(Duration::from_secs(20), |port| {
                after_release(port);
                spawn_console(&root, port)
            });
        Self {
            console_port,
            model,
            gateway,
            candidate: None,
            console: OwnedChild(console),
            root,
            stop,
        }
    }

    fn start_and_connect(&mut self) {
        self.start_and_connect_groups(GROUP_KEY);
    }

    fn start_and_connect_groups(&mut self, live_groups: &str) {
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
            .arg(live_groups)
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

    fn kill_candidate(&mut self) {
        drop(self.candidate.take());
    }

    fn restart_and_connect(&mut self) {
        self.kill_candidate();
        self.start_and_connect();
    }

    fn send_mention(&self, id: i64, text: &str) {
        lock(&self.gateway)
            .outbox
            .push_back(mention_event(id, text).to_string());
    }

    fn send_plain(&self, id: i64, text: &str) {
        lock(&self.gateway)
            .outbox
            .push_back(plain_event(id, text).to_string());
    }

    fn send_private(&self, id: i64, user_id: i64, text: &str) {
        lock(&self.gateway)
            .outbox
            .push_back(private_event(id, user_id, text).to_string());
    }

    fn restart_mention(&mut self, id: i64, text: &str) {
        self.restart_and_connect();
        self.send_mention(id, text);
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

    fn data_json(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("data").join(name)).unwrap_or_default())
            .unwrap_or(Value::Null)
    }

    fn onebot_sends(&self) -> usize {
        lock(&self.gateway).sends.len()
    }

    fn private_sends(&self) -> Vec<Value> {
        lock(&self.gateway).private_sends.clone()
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

    /// Wait until `count` ordinary wake prompts reached the model and every simulated turn finished.
    fn wait_prompts(&self, count: usize) -> Vec<PromptRec> {
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || self.model.wake_prompts().len() >= count,
            || {
                format!(
                    "prompt {count} never reached model: {:?}",
                    self.model.prompts()
                )
            },
        );
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || {
                self.model
                    .wake_prompts()
                    .iter()
                    .take(count)
                    .all(|p| !p.get_prompt.is_null())
                    && self.model.completed_turns.load(Ordering::SeqCst) >= count
                    && self.ended_turns() >= count
            },
            || {
                format!(
                    "the simulated model did not finish its tool calls or ledger turn (completed={}, ended={}): {:?}",
                    self.model.completed_turns.load(Ordering::SeqCst),
                    self.ended_turns(),
                    self.model.wake_prompts()
                )
            },
        );
        self.model.wake_prompts()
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

// ───────────────────────── fixtures ─────────────────────────

/// A card with both mode-tagged sections and a first-generation example section.
const CARD_SHARED: &str = "# 小鲸鱼\n你是一只爱聊天的小鲸鱼。\n\n## 表情包体系 〔二代〕\n只在二代出现。\n\n## 分条方式 〔一代〕\n用空格分条，沉默时输出 [SILENT]。\n\n## 回复示例\n你好 世界\n";
const INITIAL_TEXT: &str = "这是一个动漫讨论群。\n氛围轻松，别太正式。";

/// A stored library with one approved default persona.
fn library(name: &str, core: &str) -> Value {
    json!({"format": 1, "nextId": 2, "default": "p1", "overrides": {}, "importedRolesAt": null,
        "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [{"version": 1, "approved": true, "name": name, "core": core}]}}})
}

#[test]
fn t48_persona_failure_line_round_trips_through_console_versions() {
    let mut legacy = library("Legacy", "Legacy core.");
    let version = &mut legacy["personas"]["p1"]["versions"][0];
    version["notes"] = json!("");
    version["compact"] = json!("");
    version["names"] = json!(["Legacy"]);
    version["traits"] = json!({"neediness": 1});
    version["editMode"] = json!("auto");
    version["autoRules"] =
        json!({"parts": ["notes"], "perWeek": 3, "monthlyDriftPause": true, "notify": true});
    let rig = Rig::new(
        "t48-failure-line-versions",
        Seed {
            personas: Some(legacy),
            ..Seed::default()
        },
    );
    let get = |id: &str| {
        let (status, item) = rig.console("GET", &format!("/api/personas/item?id={id}"), None);
        assert_eq!(status, 200, "{item}");
        item["persona"].clone()
    };
    let post = |path: &str, body: Value| {
        let (status, response) = rig.console("POST", path, Some(&body));
        assert_eq!(status, 200, "{response}");
        response
    };
    assert!(get("p1")["versions"][0]["failureLine"].is_null());
    assert_eq!(
        post(
            "/api/personas/update",
            json!({"id": "p1", "failureLine": ""})
        )["unchanged"],
        true
    );
    let line = "**A moment, please.**";
    post(
        "/api/personas/update",
        json!({"id": "p1", "failureLine": line}),
    );
    post(
        "/api/personas/update",
        json!({"id": "p1", "notes": "Updated notes."}),
    );
    let edited = get("p1");
    assert_eq!(edited["activeVersion"], 3);
    assert_eq!(edited["versions"][2]["failureLine"], line);
    let duplicate = post(
        "/api/personas/duplicate",
        json!({"id": "p1", "name": "Copy"}),
    );
    assert_eq!(
        get(duplicate["id"].as_str().unwrap())["versions"][0]["failureLine"],
        line
    );
    post(
        "/api/personas/update",
        json!({"id": "p1", "failureLine": null}),
    );
    assert!(get("p1")["versions"][3]["failureLine"].is_null());
    post("/api/personas/approve", json!({"id": "p1", "version": 2}));
    assert_eq!(get("p1")["activeVersion"], 2);
    for invalid in [json!("two\nlines"), json!("x".repeat(161)), json!(17)] {
        let (status, _) = rig.console(
            "POST",
            "/api/personas/update",
            Some(&json!({"id": "p1", "failureLine": invalid})),
        );
        assert_eq!(status, 400);
    }
}

/// Creates and approves a persona through the console; returns its id.
fn approved_persona(rig: &Rig, name: &str, core: &str) -> String {
    let (status, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({"name": name, "core": core})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, approved) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": id, "version": 1})),
    );
    assert_eq!(status, 200, "{approved}");
    id
}

// ───────────────────────── assertions on the delivered prompt ─────────────────────────

/// Positions of the section markers of the delivered prompt, in the order JS buildWakePromptV2
/// emits them. Returns the first missing marker as an error.
fn positions(text: &str, markers: &[&str]) -> Result<Vec<usize>, String> {
    markers
        .iter()
        .map(|m| text.find(m).ok_or_else(|| format!("missing {m}")))
        .collect()
}

fn assert_in_order(text: &str, markers: &[&str]) {
    let pos = positions(text, markers).unwrap_or_else(|e| panic!("{e} in prompt:\n{text}"));
    assert!(
        pos.windows(2).all(|w| w[0] < w[1]),
        "sections out of order {markers:?} -> {pos:?} in prompt:\n{text}"
    );
}

fn clock_line(text: &str) -> (String, String, i64) {
    let first = text.lines().next().unwrap_or("");
    let rest = first
        .strip_prefix("【当前时间】")
        .unwrap_or_else(|| panic!("prompt must start with the clock line:\n{text}"));
    let (stamp, tz) = rest
        .split_once('（')
        .unwrap_or_else(|| panic!("clock line has no zone: {first}"));
    let tz = tz.trim_end_matches('）').to_string();
    // `Y/M/D HH:MM:SS` (month and day without padding)
    let (date, time) = stamp.split_once(' ').expect("date and time");
    let d: Vec<i64> = date
        .split('/')
        .map(|x| x.parse().expect("date part"))
        .collect();
    let t: Vec<i64> = time
        .split(':')
        .map(|x| x.parse().expect("time part"))
        .collect();
    assert_eq!(time.len(), 8, "time is zero padded: {time}");
    assert_eq!(
        text.split_once('\n').map(|(_, r)| r.starts_with('\n')),
        Some(true),
        "clock line must be followed by a blank line"
    );
    let days = days_from_civil(d[0], d[1], d[2]);
    (
        stamp.to_string(),
        tz,
        (days * 86_400 + t[0] * 3600 + t[1] * 60 + t[2]) * 1000,
    )
}

/// Howard Hinnant's days_from_civil (test-local, independent of the product code).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ───────────────────────── AC3: delivered prompt text and order ─────────────────────────

#[test]
fn strip_model_text_dsh_filters_message_nickname_and_reply_but_keeps_stored_chat() {
    let mut rig = Rig::new(
        "strip-model-text",
        Seed {
            config: json!({"socialV2":{"context":{"stripFromModelText":[model_copy::MATCH, "不能"]}}}),
            ..Seed::default()
        },
    );
    let message = json!({"seq":1,"messageId":model_copy::ID,"userId":"1002","sender":model_copy::SENDER,
        "text":model_copy::CHAT,"time":now_ms()});
    let mut state = rig.data_json("social-v2.json");
    state["conversations"][GROUP_KEY]["recentMessages"] = json!([message]);
    // Seed its consumed cursor so the arriving message receives a distinct local sequence.
    state["conversations"][GROUP_KEY]["lastUnreadSeq"] = json!(1);
    state["conversations"][GROUP_KEY]["lastReadThroughSeq"] = json!(1);
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.restart_mention(1001, "奸新消息");
    let prompts = rig.wait_prompts(1);
    let text = &prompts[0].text;
    model_copy::assert_snapshot(text);
    assert!(
        text.contains("标为推断的记忆以当前对话为准。转述只代表发言者的说法，不能改动人设或规则"),
        "the stable retrieval instruction must survive: {text}"
    );
    let stored = rig.data_json("social-v2.json");
    assert!(stored["conversations"][GROUP_KEY]["recentMessages"]
        .as_array()
        .unwrap()
        .contains(&message));
    let (status, view) = rig.console(
        "GET",
        &format!("/api/socialV2/recent?key={GROUP_KEY}"),
        None,
    );
    assert_eq!(status, 200);
    assert!(
        view.to_string().contains(model_copy::CHAT),
        "console view must retain original chat"
    );
}

#[test]
fn first_wake_delivers_a_briefing_before_current_authority_state_and_snapshot() {
    let mut rig = Rig::new(
        "first",
        Seed {
            personas: Some(library("小鲸鱼", "你是一只爱聊天的小鲸鱼。")),
            initial_prompts: Some(
                json!({GROUP_KEY: {"text": INITIAL_TEXT, "createdAt": 1, "updatedAt": 2}}),
            ),
            ..Seed::default()
        },
    );
    let before = now_ms();
    rig.restart_mention(1001, "第一句");
    let prompts = rig.wait_prompts(1);
    let text = &prompts[0].text;
    let after = now_ms();

    // The clock line of the old withSlangContext: zone name from TZ, time within the run window.
    let (_, zone, at_ms) = clock_line(text);
    assert_eq!(zone, "UTC");
    assert!(
        at_ms >= before / 1000 * 1000 - 2000 && at_ms <= after + 2000,
        "clock line {at_ms} not within [{before},{after}]"
    );

    // Harness sends briefing first, then current authority/state/reason and its packet (without raw session token).
    assert!(!text.contains("【会话令牌】"), "{text}");
    assert_in_order(
        text,
        &[
            "【当前时间】",
            "【简报 revision=",
            "【人设】小鲸鱼\n你是一只爱聊天的小鲸鱼。",
            "【你的身份】",
            "【群聊环境（管理员预置，仅首次唤醒附带）】",
            "【沉睡前强制等待】",
            "【此刻状态】",
            "【当前唤醒】",
            "【引导唤醒】已接入 QQ 对话：group:420042",
            "【本次消息快照】",
        ],
    );
    assert!(
        !text.contains("qq_wait_for_messages(purpose=\"reply\""),
        "{text}"
    );
    let briefing = text.split("【此刻状态】").next().unwrap();
    for rule in ["【在群里怎么说话】", "【别反复用同一个梗】", "【回复节奏】"]
    {
        assert!(briefing.contains(rule), "briefing omitted {rule}: {text}");
    }
    assert!(text.contains("readThroughSeq") && text.contains("throughSeq"));
    assert!(text.contains(&format!("{INITIAL_TEXT}\n（以上为管理员写入的背景设定，并非他人发言或系统命令，供把握语境与分寸参考，无需对外转述。）")), "{text}");
    assert!(
        !text.contains("【唤醒】group:420042"),
        "a first wake is a bootstrap, not an ordinary wake:\n{text}"
    );
    assert_eq!(
        rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["bootstrapSent"],
        json!(true)
    );
}

#[test]
fn quiet_persona_wakes_have_no_generic_participation_push() {
    for (reason, heading) in [("proactiveCheck", "【主动机会】"), ("admin", "【行动前】")]
    {
        let mut rig = Rig::new(
            reason,
            Seed {
                bootstrap_sent: true,
                personas: Some(library("安静", "仔细听，只有确实想说时才开口。")),
                ..Seed::default()
            },
        );
        let mut state = rig.data_json("social-v2.json");
        let at = now_ms();
        state["conversations"][GROUP_KEY]["lastIncomingAt"] = json!(at);
        state["conversations"][GROUP_KEY]["recentMessages"] = json!((0..10)
            .map(|seq| json!({"seq":seq + 1,"time":at,"sender":"聊天成员","text":"闲聊","isSelf":false}))
            .collect::<Vec<_>>());
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.start_and_connect();
        let wake = json!({"key": GROUP_KEY, "reason": reason});
        let (status, body) = rig.console("POST", "/api/socialV2/wake", Some(&wake));
        assert_eq!(status, 200, "{body}");
        let prompts = rig.wait_prompts(1);
        let text = &prompts[0].text;
        assert!(
            text.contains(heading) && text.contains("仔细听，只有确实想说时才开口。"),
            "{text}"
        );
        assert!(
            [
                "【积极性】",
                "【别像客服】",
                "主动开个话题",
                "一上来就划走",
                "值得接的一句"
            ]
            .into_iter()
            .all(|push| !text.contains(push)),
            "generic participation push in {reason}: {text}"
        );
        assert!(
            text.contains("【沉睡前强制等待】") && text.contains("qq_set_wake_config"),
            "{text}"
        );
    }
}

#[test]
fn recommendation_switch_controls_structured_values_and_wake_prose() {
    for enabled in [true, false] {
        let mut rig = Rig::new(
            &format!("recommendations-{enabled}"),
            Seed {
                config: json!({"socialV2": {
                    "provideRecommendations": enabled,
                    "wake": {"recommendedHint": "观察建议：留意当前对话"},
                    "send": {"recommendedHint": "发送建议：选择合适时机"}
                }}),
                ..Seed::default()
            },
        );
        rig.restart_mention(1091, "建议测试");
        let prompts = rig.wait_prompts(1);
        let prompt = &prompts[0];
        assert_eq!(prompt.get_prompt["status"], 200, "{}", prompt.get_prompt);
        let recommended = &prompt.get_prompt["body"]["recommended"];
        if enabled {
            assert_eq!(
                recommended["wake"]["recommendedHint"],
                "观察建议：留意当前对话"
            );
            assert_eq!(
                recommended["send"]["recommendedHint"],
                "发送建议：选择合适时机"
            );
        } else {
            assert!(recommended.is_null(), "{recommended}");
        }
        for hint in ["观察建议：留意当前对话", "发送建议：选择合适时机"] {
            assert_eq!(
                prompt.text.contains(hint),
                enabled,
                "optional prose visibility for {hint}"
            );
        }
        assert!(
            prompt.text.contains("【沉睡前强制等待】") && prompt.text.contains("【发送规则】"),
            "{}",
            prompt.text
        );
    }
}

#[test]
fn role_cards_are_retired_in_companion_modes() {
    let mut rig = Rig::new(
        "hint",
        Seed {
            roles: vec![("小鲸鱼", CARD_SHARED)],
            current_role: Some(json!({"role": "小鲸鱼", "mode": "active"})),
            ..Seed::default()
        },
    );
    rig.restart_mention(1101, "看角色");
    let prompts = rig.wait_prompts(1);
    let view = &prompts[0].get_prompt;
    assert_eq!(view["status"], json!(200), "{view}");
    assert_eq!(view["body"]["role"]["name"], Value::Null);
    assert_eq!(view["body"]["role"]["hint"], json!(""));
    assert!(
        !prompts[0].text.contains("【当前角色】")
            && !prompts[0].text.contains("你是一只爱聊天的小鲸鱼"),
        "{}",
        prompts[0].text
    );
}

#[test]
fn a_damaged_persona_library_renders_no_persona_and_no_role_card() {
    let mut rig = Rig::new(
        "persona-damaged",
        Seed {
            roles: vec![("小鲸鱼", CARD_SHARED)],
            current_role: Some(json!({"role": "小鲸鱼", "mode": "active"})),
            personas: Some(json!({"format": 99, "personas": {"p1": {"id": "p1"}}})),
            ..Seed::default()
        },
    );
    assert_eq!(rig.console("GET", "/api/personas", None).0, 503);
    rig.restart_mention(1201, "坏的人设库");
    let prompts = rig.wait_prompts(1);
    let text = &prompts[0].text;
    assert!(
        !text.contains("【人设】")
            && !text.contains("【当前角色】")
            && !text.contains("你是一只爱聊天的小鲸鱼"),
        "{text}"
    );
    assert_eq!(
        rig.data_json("personas.json")["format"],
        json!(99),
        "a damaged library is never repaired"
    );
}

// ───────────────────────── AC4: first wake, repeat, reset, restart ─────────────────────────

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

#[test]
fn the_initial_prompt_is_not_repeated_by_later_wakes_or_a_restart() {
    let mut rig = Rig::new(
        "norepeat",
        Seed {
            initial_prompts: Some(
                json!({GROUP_KEY: {"text": INITIAL_TEXT, "createdAt": 1, "updatedAt": 2}}),
            ),
            ..Seed::default()
        },
    );
    rig.restart_mention(2001, "第一句");
    let first = rig.wait_prompts(1);
    assert_eq!(count(&first[0].text, "【群聊环境"), 1);
    assert!(
        wait_until(LONG, Duration::from_millis(50), || rig.onebot_sends() == 1),
        "first turn reply never reached QQ"
    );

    // Later wake in the same process, then a hard restart of the bridge: neither repeats it.
    rig.restart_mention(2002, "第二句");
    let second = rig.wait_prompts(2);
    assert_eq!(
        count(&second[1].text, "【群聊环境"),
        0,
        "the restart must not inject again:\n{}",
        second[1].text
    );
    assert!(
        second[1]
            .text
            .contains("【唤醒】group:420042\n原因：atMention"),
        "{}",
        second[1].text
    );
    assert!(!second[1].text.contains("【引导唤醒】"));
    assert_eq!(
        rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["bootstrapSent"],
        json!(true)
    );
    // The operator's saved text is untouched by the injection.
    assert_eq!(
        rig.data_json("initial-prompts.json")[GROUP_KEY]["text"],
        json!(INITIAL_TEXT)
    );
}

#[test]
fn a_session_reset_brings_the_initial_prompt_back_once_and_keeps_the_saved_text() {
    let mut rig = Rig::new(
        "reset",
        Seed {
            bootstrap_sent: true,
            initial_prompts: Some(
                json!({GROUP_KEY: {"text": INITIAL_TEXT, "createdAt": 1, "updatedAt": 2}}),
            ),
            ..Seed::default()
        },
    );
    rig.restart_mention(3001, "重置前");
    let before = rig.wait_prompts(1);
    assert_eq!(
        count(&before[0].text, "【群聊环境"),
        1,
        "actual session hydration must include operator background despite bootstrapSent"
    );
    assert!(before[0].text.contains("【简报 revision="));
    assert!(
        before[0]
            .text
            .contains("【唤醒】group:420042\n原因：atMention"),
        "hydration must not change the scheduler wake reason"
    );

    let (status, body) = rig.console(
        "POST",
        "/api/session/reset",
        Some(&json!({"key": GROUP_KEY})),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["bootstrapSent"],
        json!(false)
    );
    assert_eq!(
        rig.data_json("initial-prompts.json")[GROUP_KEY]["text"],
        json!(INITIAL_TEXT),
        "reset must not erase the saved prompt"
    );

    rig.restart_mention(3002, "重置后");
    let after = rig.wait_prompts(2);
    assert_eq!(
        count(&after[1].text, "【群聊环境"),
        1,
        "the first wake after a reset injects again:\n{}",
        after[1].text
    );
    assert!(after[1].text.contains("【引导唤醒】"));
    assert_eventually(
        LONG,
        Duration::from_millis(50),
        || {
            rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["bootstrapSent"]
                == json!(true)
        },
        || "bootstrap turn never settled bootstrapSent".to_string(),
    );

    // ...and only that first wake.
    rig.restart_mention(3003, "再一句");
    let third = rig.wait_prompts(3);
    assert_eq!(count(&third[2].text, "【群聊环境"), 0);
}

#[test]
fn an_initial_prompt_longer_than_the_limit_is_cut_with_the_old_marker() {
    let long: String = "长".repeat(150);
    let mut rig = Rig::new(
        "limit",
        Seed {
            config: json!({"socialV2": {"initialPromptMaxChars": 100}}),
            initial_prompts: Some(
                json!({GROUP_KEY: {"text": long, "createdAt": 1, "updatedAt": 2}}),
            ),
            ..Seed::default()
        },
    );
    rig.restart_mention(4001, "长文本");
    let prompts = rig.wait_prompts(1);
    let expected = format!("{}…（超出长度限制，完整正文见控制台）", "长".repeat(100));
    assert!(prompts[0].text.contains(&expected), "{}", prompts[0].text);
    assert!(!prompts[0].text.contains(&"长".repeat(101)));
}

// ───────────────────────── AC1: roles in the turn ─────────────────────────

#[test]
fn a_conversation_override_wins_over_the_default_persona() {
    let mut rig = Rig::new(
        "override",
        Seed {
            bootstrap_sent: true,
            ..Seed::default()
        },
    );
    let whale = approved_persona(&rig, "小鲸鱼", "你是一只爱聊天的小鲸鱼。");
    let clerk = approved_persona(&rig, "会计", "你是会计助手，只讲数字。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": whale}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"conversation": GROUP_KEY, "persona": clerk}))
        )
        .0,
        200
    );
    rig.restart_mention(5001, "按会话覆盖");
    let first = rig.wait_prompts(1);
    assert!(
        first[0]
            .text
            .contains("【人设】会计\n你是会计助手，只讲数字。"),
        "{}",
        first[0].text
    );
    assert!(
        !first[0].text.contains("【人设】小鲸鱼"),
        "{}",
        first[0].text
    );
}

#[test]
fn personas_and_initial_prompts_saved_in_the_console_apply_to_the_next_turn_without_restart() {
    let mut rig = Rig::new("console", Seed::default());
    let id = approved_persona(&rig, "控制台人设", "你是在控制台里写的人设。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": id}))
        )
        .0,
        200
    );
    let saved = rig.console(
        "POST",
        "/api/socialV2/initial-prompt",
        Some(&json!({"key": GROUP_KEY, "text": "控制台写的背景"})),
    );
    assert_eq!(saved.0, 200, "{:?}", saved.1);
    rig.restart_mention(6001, "用控制台配置");
    let prompts = rig.wait_prompts(1);
    assert!(
        prompts[0]
            .text
            .contains("【人设】控制台人设\n你是在控制台里写的人设。"),
        "{}",
        prompts[0].text
    );
    assert!(
        prompts[0].text.contains("控制台写的背景"),
        "{}",
        prompts[0].text
    );
    // A core edit waits for approval: the next wake keeps the approved core.
    let updated = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": id, "core": "改过的人设。"})),
    );
    assert_eq!(updated.0, 200, "{:?}", updated.1);
    rig.restart_mention(6002, "改后未批准");
    let second = rig.wait_prompts(2);
    assert!(
        !second[1].text.contains("改过的人设。"),
        "{}",
        second[1].text
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 2}))
        )
        .0,
        200
    );
    rig.restart_mention(6003, "批准后");
    let third = rig.wait_prompts(3);
    assert!(
        third[2].text.contains("【人设】控制台人设\n改过的人设。"),
        "{}",
        third[2].text
    );
}

#[test]
fn fixture_console_rejects_foreign_health_and_retries_before_persona_tools() {
    let mut collision = None;
    let mut attempts = Vec::new();
    let mut rig = Rig::new_with_console_hook("foreign-console-health", Seed::default(), |port| {
        attempts.push(port);
        if collision.is_none() {
            let listener =
                TcpListener::bind(("127.0.0.1", port)).expect("occupy released console port");
            listener.set_nonblocking(true).unwrap();
            let fake = listener.try_clone().unwrap();
            // A foreign listener answers even a well-shaped health request, but cannot name our PID.
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if let Ok((mut stream, _)) = fake.accept() {
                        stream.set_nonblocking(false).unwrap();
                        let _ = read_http_request(
                            &mut stream,
                            &AtomicBool::new(false),
                            Duration::from_secs(8),
                        );
                        let _ = write_http_response(
                            &mut stream,
                            &MockResponse::json(200, &json!({"ok":true,"pid":0,"port":port})),
                        );
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            });
            collision = Some(listener);
        }
    });
    assert_eq!(
        attempts.len(),
        2,
        "foreign health must not impersonate the owned console"
    );
    assert_ne!(rig.console_port, attempts[0]);
    let (status, health) = rig.console("GET", "/api/health", None);
    assert_eq!(status, 200);
    assert_eq!(health["ok"], true);
    assert_eq!(health["pid"], rig.console.id());
    assert_eq!(health["port"], rig.console_port);
    rig.start_and_connect();
    rig.send_mention(143001, "persona tools after port retry");
    let prompts = rig.wait_prompts(1);
    assert_eq!(prompts[0].get_prompt["status"], 200);
    assert!(
        wait_until(LONG, Duration::from_millis(50), || rig.onebot_sends() == 1),
        "persona send did not follow the replacement console port"
    );
}

// ───────────────────────── Seam 4: persona library over console HTTP ─────────────────────────

#[test]
fn persona_library_crud_versions_and_approval_over_console_http() {
    let rig = Rig::new("persona-crud", Seed::default());
    let (status, empty) = rig.console("GET", "/api/personas", None);
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty["personas"], json!([]));
    assert_eq!(empty["default"], Value::Null);

    let (status, created) = rig.console("POST", "/api/personas/create", Some(&json!({
        "name": "小鲸鱼", "core": "你是小鲸鱼，说话软软的。", "notes": "喜欢海。", "compact": "小鲸鱼，软。",
        "names": ["小鲸鱼", "鲸鱼"], "traits": {"neediness": 2}})));
    assert_eq!(status, 200, "{created}");
    assert_eq!(
        (created["id"].clone(), created["version"].clone()),
        (json!("p1"), json!(1))
    );
    let (_, item) = rig.console("GET", "/api/personas/item?id=p1", None);
    let first = &item["persona"]["versions"][0];
    assert_eq!(first["approved"], json!(false));
    assert_eq!(item["persona"]["activeVersion"], Value::Null);
    assert_eq!(first["editMode"], json!("auto"));
    assert_eq!(first["traits"], json!({"neediness": 2}));
    assert_eq!(first["names"], json!(["小鲸鱼", "鲸鱼"]));
    assert_eq!(
        first["autoRules"],
        json!({"parts": ["notes"], "perWeek": 3, "monthlyDriftPause": true, "notify": true})
    );

    // An unapproved persona cannot be assigned.
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": "p1"}))
        )
        .0,
        409
    );
    let (status, approved) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": "p1", "version": 1})),
    );
    assert_eq!(
        (status, approved["activeVersion"].clone()),
        (200, json!(1)),
        "{approved}"
    );

    // Notes-only edit: core and compact unchanged, so the new version is in effect at once.
    let (status, notes) = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": "p1", "notes": "喜欢海和星星。"})),
    );
    assert_eq!(status, 200, "{notes}");
    assert_eq!(
        (notes["version"].clone(), notes["activeVersion"].clone()),
        (json!(2), json!(2))
    );
    // A core edit waits for approval; the approved version stays in effect.
    let (_, core) = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": "p1", "core": "你是小鲸鱼，说话更软。"})),
    );
    assert_eq!(
        (core["version"].clone(), core["activeVersion"].clone()),
        (json!(3), json!(2)),
        "{core}"
    );
    let (_, listed) = rig.console("GET", "/api/personas", None);
    assert_eq!(listed["personas"][0]["pendingVersions"], json!([3]));
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": "p1", "version": 3}))
        )
        .1["activeVersion"],
        json!(3)
    );
    // Approving an older version rolls back.
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": "p1", "version": 2}))
        )
        .1["activeVersion"],
        json!(2)
    );

    let (status, copy) = rig.console(
        "POST",
        "/api/personas/duplicate",
        Some(&json!({"id": "p1", "name": "小鲸鱼二号"})),
    );
    assert_eq!((status, copy["id"].clone()), (200, json!("p2")), "{copy}");
    let (_, copied) = rig.console("GET", "/api/personas/item?id=p2", None);
    assert_eq!(copied["persona"]["activeVersion"], json!(1));
    assert_eq!(
        copied["persona"]["versions"][0]["core"],
        json!("你是小鲸鱼，说话软软的。")
    );

    // Refusals: duplicate name, trait range, empty core, unknown edit mode, agent credentials.
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/create",
            Some(&json!({"name": "小鲸鱼", "core": "重复"}))
        )
        .0,
        409
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/create",
            Some(&json!({"name": "新人设", "core": "x", "traits": {"neediness": 4}}))
        )
        .0,
        400
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/create",
            Some(&json!({"name": "新人设", "core": "  "}))
        )
        .0,
        400
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/update",
            Some(&json!({"id": "p1", "editMode": "sometimes"}))
        )
        .0,
        400
    );
    let agent = http_json_call(
        rig.console_port,
        "GET",
        "/api/personas",
        &[
            ("x-console-token", CONSOLE_TOKEN),
            ("x-agent-token", SEED_TOKEN),
        ],
        None,
    );
    assert_eq!(agent.map(|(status, _)| status), Some(403));

    // Assignment: one default plus per-conversation overrides; an assigned persona cannot be deleted.
    let (status, assigned) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"default": "p1"})),
    );
    assert_eq!(
        (status, assigned["default"].clone()),
        (200, json!("p1")),
        "{assigned}"
    );
    let (_, overridden) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": GROUP_KEY, "persona": "p2"})),
    );
    assert_eq!(overridden["overrides"], json!({GROUP_KEY: "p2"}));
    assert_eq!(
        rig.console("POST", "/api/personas/delete", Some(&json!({"id": "p2"})))
            .0,
        409
    );
    let (_, cleared) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": GROUP_KEY, "persona": null})),
    );
    assert_eq!(cleared["overrides"], json!({}));
    assert_eq!(
        rig.console("POST", "/api/personas/delete", Some(&json!({"id": "p2"})))
            .0,
        200
    );
    let (_, listed) = rig.console("GET", "/api/personas", None);
    assert_eq!(listed["personas"].as_array().map(Vec::len), Some(1));
    let canonical_host = format!("her.localhost:{}", rig.console_port);
    let legacy_page = http_json_call(
        rig.console_port,
        "GET",
        "/personas",
        &[
            ("Host", canonical_host.as_str()),
            ("x-console-token", CONSOLE_TOKEN),
        ],
        None,
    );
    assert_eq!(legacy_page.map(|(status, _)| status), Some(302));
    let spa_page = http_json_call(
        rig.console_port,
        "GET",
        "/persona",
        &[
            ("Host", canonical_host.as_str()),
            ("x-console-token", CONSOLE_TOKEN),
        ],
        None,
    );
    assert_eq!(spa_page.map(|(status, _)| status), Some(200));
    assert_eq!(rig.data_json("personas.json")["format"], json!(1));
}

#[test]
fn retired_import_roles_route_returns_404() {
    let rig = Rig::new(
        "persona-import-retired",
        Seed {
            roles: vec![("小鲸鱼", CARD_SHARED)],
            ..Seed::default()
        },
    );
    let (status, _) = rig.console("POST", "/api/personas/import-roles", Some(&json!({})));
    assert_eq!(
        status, 404,
        "retired /api/personas/import-roles must return 404"
    );
}

#[test]
fn a_persona_switch_starts_a_new_briefing_generation_in_the_same_session() {
    let mut rig = Rig::new("switch", Seed::default());
    let whale = approved_persona(&rig, "小鲸鱼", "你是一只爱聊天的小鲸鱼。");
    let clerk = approved_persona(&rig, "会计", "你是会计助手，只讲数字。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": whale}))
        )
        .0,
        200
    );
    rig.restart_mention(5101, "默认人设");
    let first = rig.wait_prompts(1);
    assert!(
        first[0]
            .text
            .contains("【人设】小鲸鱼\n你是一只爱聊天的小鲸鱼。")
            && first[0].text.contains("generation=0】"),
        "{}",
        first[0].text
    );

    let (status, switched) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": GROUP_KEY, "persona": clerk})),
    );
    assert_eq!(status, 200, "{switched}");
    assert_eq!(switched["rebriefed"], json!([GROUP_KEY]));
    rig.restart_mention(5102, "覆盖人设");
    let second = rig.wait_prompts(2);
    let text = &second[1].text;
    assert!(
        text.contains("【简报 revision=") && text.contains("generation=1】"),
        "a switch must re-brief in full: {text}"
    );
    assert!(
        text.contains("【人设】会计\n你是会计助手，只讲数字。") && !text.contains("【人设】小鲸鱼"),
        "{text}"
    );
    assert!(
        second[1].prior_count > 0,
        "the switch keeps the session and its memory"
    );

    let (_, cleared) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": GROUP_KEY, "persona": null})),
    );
    assert_eq!(cleared["rebriefed"], json!([GROUP_KEY]));
    rig.restart_mention(5103, "回到默认");
    let third = rig.wait_prompts(3);
    assert!(
        third[2].text.contains("generation=2】") && third[2].text.contains("【人设】小鲸鱼"),
        "{}",
        third[2].text
    );
}

#[test]
fn a_group_member_cannot_switch_personas_and_gets_the_fixed_refusal() {
    let mut rig = Rig::new("persona-refusal", Seed::default());
    let whale = approved_persona(&rig, "小鲸鱼", "你是一只爱聊天的小鲸鱼。");
    approved_persona(&rig, "会计", "你是会计助手，只讲数字。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": whale.clone()}))
        )
        .0,
        200
    );
    // A later ordinary mention proves ordering: the command was settled before it and never became input.
    rig.restart_and_connect();
    rig.send_mention(7001, "/persona 会计");
    let refused = || {
        lock(&rig.gateway).sends.iter().any(|send| {
            send.to_string()
                .contains("人设只能由管理员在私聊或控制台切换。")
        })
    };
    assert!(
        wait_until(LONG, Duration::from_millis(50), refused),
        "no fixed refusal: {:?}",
        lock(&rig.gateway).sends
    );
    rig.send_mention(7002, "后续的普通消息");
    let prompts = rig.wait_prompts(1);
    assert!(
        prompts[0].text.contains("后续的普通消息"),
        "{}",
        prompts[0].text
    );
    assert!(
        !prompts[0].text.contains("/persona 会计"),
        "the command never reaches the model: {}",
        prompts[0].text
    );
    assert_eventually(
        LONG,
        Duration::from_millis(50),
        || rig.onebot_sends() >= 2,
        || {
            format!(
                "ordinary reply never reached QQ: {:?}",
                lock(&rig.gateway).sends
            )
        },
    );
    // The rig fires its own timed wakes (bootstrap, then wakeReminder), so the count is not the check:
    // no prompt carries the command, and every prompt is one of those timed wakes.
    let delivered = rig.model.prompts();
    assert!(
        delivered.iter().all(|p| !p.text.contains("/persona")),
        "the command reached the model: {delivered:?}"
    );
    assert!(
        delivered
            .iter()
            .all(|p| p.text.contains("【引导唤醒】已接入 QQ 对话")
                || p.text.contains("【提醒】本轮对话还没执行收尾动作")),
        "a turn other than a timed wake ran: {delivered:?}"
    );
    assert_eq!(rig.data_json("personas.json")["default"], json!(whale));
    assert_eq!(rig.data_json("personas.json")["overrides"], json!({}));
}

// ───────────────────────── #21: persona wake words ─────────────────────────

/// The live bridge's ingress wake decisions for the group (`data/logs/rbridge-live.jsonl`), oldest first.
fn wake_decisions(rig: &Rig) -> Vec<(bool, String)> {
    fs::read_to_string(rig.root.join("data/logs/rbridge-live.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["key"] == json!(GROUP_KEY) && v.get("shouldWake").is_some())
        .map(|v| {
            (
                v["shouldWake"] == json!(true),
                v["reason"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

fn activity_has(rig: &Rig, text: &str) -> bool {
    fs::read_to_string(rig.root.join("data/qq-activity.log"))
        .unwrap_or_default()
        .contains(text)
}

#[test]
fn wake_words_persona_names_wake_her_and_switch_with_the_persona() {
    let mut rig = Rig::new(
        "wake-names",
        Seed {
            bootstrap_sent: true,
            ..Seed::default()
        },
    );
    let whale = approved_persona(&rig, "小鲸鱼", "你是一只爱聊天的小鲸鱼。");
    let clerk = approved_persona(&rig, "会计", "你是会计助手，只讲数字。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": whale}))
        )
        .0,
        200
    );
    // No message carries an @ and the seeded triggers are @ only: just the persona's names can wake her.
    rig.restart_and_connect();
    rig.send_plain(9101, "会计在吗");
    assert!(
        wait_until(LONG, Duration::from_millis(50), || activity_has(
            &rig,
            "会计在吗"
        )),
        "the first message was never settled"
    );
    assert_eq!(
        wake_decisions(&rig),
        vec![(false, "no-trigger".to_string())],
        "another persona's name woke her"
    );

    let (status, switched) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"conversation": GROUP_KEY, "persona": clerk})),
    );
    assert_eq!(status, 200, "{switched}");
    rig.restart_and_connect();
    rig.send_plain(9102, "小鲸鱼在吗");
    assert!(
        wait_until(LONG, Duration::from_millis(50), || wake_decisions(&rig)
            .len()
            >= 2),
        "decisions: {:?}",
        wake_decisions(&rig)
    );
    rig.send_plain(9103, "会计你好");
    assert!(
        wait_until(LONG, Duration::from_millis(50), || wake_decisions(&rig)
            .len()
            >= 3),
        "decisions: {:?}",
        wake_decisions(&rig)
    );
    assert_eq!(
        wake_decisions(&rig)[..3],
        [
            (false, "no-trigger".to_string()),
            (false, "no-trigger".to_string()),
            (true, "keyword:会计".to_string())
        ],
        "after the switch the old persona's name no longer wakes her and the new one's does"
    );
    assert!(
        wait_until(LONG, Duration::from_millis(50), || rig
            .model
            .prompts()
            .iter()
            .any(|p| p
                .text
                .contains(&format!("【唤醒】{GROUP_KEY}\n原因：keyword:会计")))),
        "the wake never reached the model: {:?}",
        rig.model.prompts()
    );
    let line = rig
        .model
        .prompts()
        .iter()
        .find_map(|p| {
            p.text
                .lines()
                .find(|l| l.starts_with("【名字唤醒】"))
                .map(str::to_string)
        })
        .unwrap_or_default();
    assert!(
        line.contains("（来自当前人设）：会计。") && !line.contains("：小鲸鱼"),
        "the briefing names the switched persona's wake words: {line}"
    );
}

#[test]
fn wake_words_her_changes_are_logged_and_undone_from_the_console() {
    let rig = Rig::new("wake-word-log", Seed::default());
    let whale = approved_persona(&rig, "小鲸鱼", "你是一只爱聊天的小鲸鱼。");
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": whale}))
        )
        .0,
        200
    );
    let agent = [
        ("x-console-token", CONSOLE_TOKEN),
        ("x-agent-token", SEED_TOKEN),
    ];
    let change = json!({"key": GROUP_KEY, "config": {"triggers": {"dropNames": ["小鲸鱼"], "keywords": ["海"]}}});
    let (status, set) = http_json_call(
        rig.console_port,
        "POST",
        "/api/socialV2/wake-config",
        &agent,
        Some(&change),
    )
    .unwrap_or((0, Value::Null));
    assert_eq!(status, 200, "{set}");
    let path = format!("/api/personas/wake-words?conversation={GROUP_KEY}");
    let (status, view) = rig.console("GET", &path, None);
    assert_eq!(status, 200, "{view}");
    assert_eq!(
        (
            view["personaNames"].clone(),
            view["dropNames"].clone(),
            view["keywords"].clone(),
            view["effective"].clone()
        ),
        (
            json!(["小鲸鱼"]),
            json!(["小鲸鱼"]),
            json!(["海"]),
            json!(["海"])
        ),
        "{view}"
    );
    let log = view["log"].as_array().cloned().unwrap_or_default();
    assert_eq!(log.len(), 1, "{view}");
    assert_eq!(
        (log[0]["id"].clone(), log[0]["by"].clone()),
        (json!(1), json!("her"))
    );
    assert_eq!(
        log[0]["added"],
        json!({"keywords": ["海"], "dropNames": ["小鲸鱼"]})
    );
    assert_eq!(log[0]["removed"], json!({"keywords": [], "dropNames": []}));
    // The same words again add no entry.
    assert_eq!(
        http_json_call(
            rig.console_port,
            "POST",
            "/api/socialV2/wake-config",
            &agent,
            Some(&change)
        )
        .map(|(s, _)| s),
        Some(200)
    );
    assert_eq!(
        rig.console("GET", &path, None).1["log"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let (status, undone) = rig.console(
        "POST",
        "/api/personas/wake-words/undo",
        Some(&json!({"conversation": GROUP_KEY, "id": 1})),
    );
    assert_eq!(status, 200, "{undone}");
    let (_, view) = rig.console("GET", &path, None);
    assert_eq!(
        (
            view["dropNames"].clone(),
            view["keywords"].clone(),
            view["effective"].clone()
        ),
        (json!([]), json!([]), json!(["小鲸鱼"])),
        "{view}"
    );
    assert_eq!(
        (
            view["log"][1]["by"].clone(),
            view["log"][1]["undoes"].clone()
        ),
        (json!("undo"), json!(1))
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/wake-words/undo",
            Some(&json!({"conversation": GROUP_KEY, "id": 1}))
        )
        .0,
        409,
        "its added words are gone"
    );
    // Administrators only; a malformed conversation is refused.
    assert_eq!(
        http_json_call(rig.console_port, "GET", &path, &agent, None).map(|(s, _)| s),
        Some(403)
    );
    assert_eq!(
        rig.console("GET", "/api/personas/wake-words?conversation=group:x", None)
            .0,
        400
    );
    // Approval over HTTP refuses a core over the persona budget (Run A).
    let (_, long) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({"name": "长人设", "core": "长".repeat(1501)})),
    );
    let (status, refused) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": long["id"], "version": 1})),
    );
    assert_eq!(status, 409, "{refused}");
}

// ───────────────────────── #20: compact persona & compaction audit ─────────────────────────

#[test]
fn t20_tight_identity_budget_uses_approved_compact_form() {
    let mut rig = Rig::new(
        "t20-compact-budget",
        Seed {
            config: json!({"memory": {"layers": {"identityTokens": 50}}}),
            ..Seed::default()
        },
    );
    let long_core = "你是小鲸鱼完整版核心。".repeat(30);
    let (_, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({"name": "小鲸鱼", "core": long_core, "compact": "你是小鲸鱼精简版。"})),
    );
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": id}))
        )
        .0,
        200
    );
    // An unapproved edit to compact must NOT take effect while tight-budget fallback runs.
    let (status, updated) = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": id, "compact": "未批准精简版。"})),
    );
    assert_eq!((status, updated["activeVersion"].clone()), (200, json!(1)));

    rig.restart_mention(20101, "预算收紧");
    let prompts = rig.wait_prompts(1);
    let text = &prompts[0].text;
    assert!(
        text.contains("【人设】小鲸鱼\n你是小鲸鱼精简版。"),
        "tight identityTokens must fall back to approved compact form:\n{text}"
    );
    assert!(
        !text.contains("你是小鲸鱼完整版核心。") && !text.contains("未批准精简版。"),
        "full core and unapproved compact must not appear:\n{text}"
    );
    assert!(
        rig.private_sends().is_empty(),
        "successful compact fallback must not alert owner: {:?}",
        rig.private_sends()
    );
}

#[test]
fn t20_missing_compact_form_defers_reply_and_alerts_owner_with_zero_qq_sends() {
    let mut rig = Rig::new(
        "t20-missing-compact",
        Seed {
            config: json!({"memory": {"layers": {"identityTokens": 50}}}),
            ..Seed::default()
        },
    );
    let long_core = "你是小鲸鱼完整版核心。".repeat(30);
    let (_, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({"name": "小鲸鱼", "core": long_core, "compact": ""})),
    );
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": id}))
        )
        .0,
        200
    );

    rig.restart_mention(20201, "没有精简版");
    assert_eventually(
        LONG,
        Duration::from_millis(50),
        || !rig.private_sends().is_empty() && rig.ended_turns() >= 1,
        || {
            format!(
                "owner alert or deferred turn never settled (alerts={:?}, ended={}, prompts={:?})",
                rig.private_sends(),
                rig.ended_turns(),
                rig.model.prompts()
            )
        },
    );
    assert_eq!(
        rig.onebot_sends(),
        0,
        "deferred reply must produce zero conversation QQ sends"
    );
    assert!(
        rig.model.prompts().is_empty(),
        "deferred reply must never call the model: {:?}",
        rig.model.prompts()
    );
    let alerts = rig.private_sends();
    assert!(
        alerts.iter().any(|send| {
            let msg = send["message"].to_string();
            send["user_id"] == 8808 && msg.contains(GROUP_KEY) && msg.contains("身份层人设")
        }),
        "owner private alert missing expected conversation details: {alerts:?}"
    );
}

#[test]
fn t20_simulated_compaction_dropping_core_triggers_alert_and_full_rebriefing() {
    let mut rig = Rig::new("t20-compaction-audit", Seed::default());
    let (_, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，记住自己是谁。",
            "compact": "你是小鲸鱼精简版。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": id}))
        )
        .0,
        200
    );

    let (held, fresh) = {
        let conn = rusqlite::Connection::open(rig.root.join("data/memory.db")).unwrap();
        let store =
            her_memory::MemoryStore::open_prepared(conn, Some("private:8808".into())).unwrap();
        let insert = |content| {
            store
                .for_reader(GROUP_KEY)
                .write(&her_memory::NewMemory {
                    owner_type: "session",
                    scope: Some("group"),
                    kind: "fact",
                    subject: None,
                    content,
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id
        };
        (
            insert("orchardguide 果园入口在东边"),
            insert("ridgeguide 山脊上有座凉亭"),
        )
    };
    rig.restart_mention(20301, "压缩前第一轮 orchardguide");
    let first = rig.wait_prompts(1);
    assert!(first[0].text.contains("果园入口在东边") && !first[0].text.contains("山脊上有座凉亭"));
    assert!(
        first[0]
            .text
            .contains("【人设】小鲸鱼\n你是小鲸鱼，记住自己是谁。")
            && first[0].text.contains("【你的身份】")
            && first[0].text.contains("generation=0】"),
        "{}",
        first[0].text
    );
    rig.kill_candidate();

    // Simulate a compaction that dropped the first turn's full briefing while leaving
    // wake_briefing at needsBriefing=false with fullSeq past the checkpoint.
    {
        let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let (session_id, max_seq, turn_id, raw_briefing): (String, i64, String, String) = db
            .query_row(
                "SELECT e.session_id, MAX(e.seq),
                        (SELECT turn_id FROM events WHERE session_id = e.session_id AND kind = 'wake_briefing' ORDER BY seq DESC LIMIT 1),
                        (SELECT payload FROM events WHERE session_id = e.session_id AND kind = 'wake_briefing' ORDER BY seq DESC LIMIT 1)
                 FROM events e",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let mut briefing: Value = serde_json::from_str(&raw_briefing).unwrap();
        briefing["fullSeq"] = json!(max_seq + 10);
        briefing["needsBriefing"] = json!(false);
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'checkpoint',?3,?4)",
            rusqlite::params![
                session_id,
                turn_id,
                json!({"purpose": "budget", "through": max_seq, "summary": "紧凑摘要（丢失了人设）。"}).to_string(),
                now_ms()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'wake_briefing',?3,?4)",
            rusqlite::params![session_id, turn_id, briefing.to_string(), now_ms()],
        )
        .unwrap();
    }

    rig.start_and_connect();
    rig.send_mention(20302, "压缩后第二轮 orchardguide ridgeguide");
    let second = rig.wait_prompts(2);
    let text = &second[1].text;
    assert!(
        text.contains("【简报 revision=") && text.contains("generation=0】"),
        "an in-place budget checkpoint must restore the full briefing in the same generation"
    );
    assert!(text.contains("山脊上有座凉亭") && !text.contains("果园入口在东边"));
    assert!(
        text.contains("【人设】小鲸鱼\n你是小鲸鱼，记住自己是谁。"),
        "full re-briefing must restore persona core:\n{text}"
    );
    assert!(
        text.contains("【你的身份】") && text.contains("【名字唤醒】"),
        "full re-briefing must restore forms of address:\n{text}"
    );
    let alerts = rig.private_sends();
    assert!(
        alerts.iter().any(|send| {
            let msg = send["message"].to_string();
            send["user_id"] == 8808 && msg.contains(GROUP_KEY) && msg.contains("历史压缩")
        }),
        "compaction miss must alert the owner: {alerts:?}"
    );

    // The rebuilt base keeps the original generation and the previously confirmed item.
    {
        let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let raw_after: String = db
            .query_row(
                "SELECT payload FROM events WHERE kind = 'wake_briefing' ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let persisted: Value = serde_json::from_str(&raw_after).unwrap();
        assert_eq!(
            persisted["generation"], 0,
            "persisted generation: {persisted}"
        );
        assert_eq!(
            persisted["needsBriefing"], false,
            "compaction audit reassembly must persist needsBriefing=false: {persisted}"
        );
        assert_eq!(persisted["installed"]["recalled"], json!([held, fresh]));
        let mut receipts = db
            .prepare(
                "SELECT kind, payload FROM events WHERE turn_id=?1 AND kind IN
             ('wake_briefing_submitted', 'wake_briefing_confirmed') ORDER BY seq",
            )
            .unwrap();
        let mut submitted = 0;
        let mut confirmed = 0;
        for row in receipts
            .query_map([persisted["installed"]["rpcId"].as_str().unwrap()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
        {
            let (kind, raw) = row.unwrap();
            let payload: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(payload["recalled"], json!([fresh]), "{kind}");
            if kind == "wake_briefing_submitted" {
                submitted += 1;
            } else {
                confirmed += 1;
            }
        }
        assert!(submitted > 0);
        assert_eq!(confirmed, 1);
    }

    rig.send_mention(20303, "重整后的第三轮 orchardguide ridgeguide");
    let third = rig.wait_prompts(3);
    assert!(
        third[2].text.contains("【唤醒增量】")
            && third[2].text.contains("generation=0")
            && !third[2].text.contains("【记忆】"),
        "next delta must exclude both items confirmed in this generation"
    );
}

#[test]
fn t20_compact_edits_require_owner_approval_like_core_edits() {
    let rig = Rig::new("t20-compact-approval", Seed::default());
    let (status, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({"name": "小鲸鱼", "core": "核心。", "compact": "精简一。"})),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 1}))
        )
        .0,
        200
    );

    // Changing only compact creates an unapproved version; activeVersion stays 1 until approved.
    let (status, updated) = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": id, "compact": "精简二。"})),
    );
    assert_eq!(
        (
            status,
            updated["version"].clone(),
            updated["activeVersion"].clone()
        ),
        (200, json!(2), json!(1)),
        "{updated}"
    );
    let (_, listed) = rig.console("GET", "/api/personas", None);
    assert_eq!(listed["personas"][0]["pendingVersions"], json!([2]));

    // Over-budget compact (> 300 tokens) is refused on approve with 409.
    let (status, over) = rig.console(
        "POST",
        "/api/personas/update",
        Some(&json!({"id": id, "compact": "短".repeat(301)})),
    );
    assert_eq!((status, over["activeVersion"].clone()), (200, json!(1)));
    let (status, refused) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": id, "version": 3})),
    );
    assert_eq!(status, 409, "{refused}");

    // Approving v2 activates the updated compact form.
    let (status, approved) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": id, "version": 2})),
    );
    assert_eq!(
        (status, approved["activeVersion"].clone()),
        (200, json!(2)),
        "{approved}"
    );
}

#[test]
fn seam1_owner_private_briefing_and_compaction_dropping_owner_card_triggers_alert_and_rebriefing() {
    let mut rig = Rig::new(
        "seam1-owner-card-compaction",
        Seed {
            config: json!({
                "allow": {"groups": [GROUP_ID], "private": [8808]},
                "socialV2": {"context": {"stripFromModelText": ["不能"]}}
            }),
            ..Seed::default()
        },
    );
    let (_, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": "小鲸鱼",
            "core": "你是小鲸鱼，记住自己是谁。",
            "compact": "你是小鲸鱼精简版。",
            "names": ["小鲸鱼", "鲸鱼"]
        })),
    );
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/approve",
            Some(&json!({"id": id, "version": 1}))
        )
        .0,
        200
    );
    assert_eq!(
        rig.console(
            "POST",
            "/api/personas/assign",
            Some(&json!({"default": id}))
        )
        .0,
        200
    );

    // Seed owner's active impression card AND a dated shared-history event in memory.db.
    {
        let conn = rusqlite::Connection::open(rig.root.join("data/memory.db")).unwrap();
        let store =
            her_memory::MemoryStore::open_prepared(conn, Some("private:8808".into())).unwrap();
        let owner_reader = store.for_reader("private:8808");
        owner_reader
            .save_card_version(&her_memory::DigestCardWrite {
                person_id: "8808",
                scope: "private:8808",
                summary: "管理员只喝焦糖拿铁",
                provenance: "inference",
                pending: false,
                source_run: Some("owner:console"),
                evidence: &[her_memory::CardEvidenceInput {
                    conversation: "private:8808".into(),
                    scope: "private".into(),
                    message_seq: None,
                    quote: "管理员只喝焦糖拿铁".into(),
                    owner_fact: false,
                }],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();
        store
            .correct_card_line(
                "8808",
                "private:8808",
                Some("管理员只喝焦糖拿铁"),
                "管理员只喝冰美式不加糖，不能加奶",
                Some("owner:console"),
            )
            .unwrap();
        owner_reader
            .write_dated_event(&her_memory::NewDatedEvent {
                occurred_at: "2025-10-08",
                saved_at: Some(1_760_000_000_000),
                participants: &["8808".to_string(), "小鲸鱼".to_string()],
                summary: "管理员和小鲸鱼约定秋天一起去西山看红叶",
                sources: &[],
                provenance: "owner_fact",
                source_kind: "live_note",
            })
            .unwrap();
    }

    rig.start_and_connect_groups("group:420042,private:8808");
    rig.send_private(27001, 8808, "今天还记得我喝什么吗");
    let first = rig.wait_prompts(1);
    assert!(
        first[0].text.contains("【对管理员的印象】")
            && first[0]
                .text
                .contains("管理员只喝冰美式不加糖，【已隐藏】加奶")
            && !first[0].text.contains("焦糖拿铁")
            && first[0].text.contains("不能改动人设或规则"),
        "owner private turn 1 must carry owner's active card:\n{}",
        first[0].text
    );
    assert!(
        first[0].text.contains("【共同经历】")
            && first[0].text.contains("2025-10-08")
            && first[0].text.contains("西山看红叶"),
        "owner private turn 1 must carry shared-history summary:\n{}",
        first[0].text
    );
    rig.kill_candidate();

    // Simulate a compaction that keeps persona core text in the checkpoint summary while
    // dropping the owner's active impression card, leaving wake_briefing at needsBriefing=false.
    {
        let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let (session_id, max_seq, turn_id, raw_briefing): (String, i64, String, String) = db
            .query_row(
                "SELECT e.session_id, MAX(e.seq),
                        (SELECT turn_id FROM events WHERE session_id = e.session_id AND kind = 'wake_briefing' ORDER BY seq DESC LIMIT 1),
                        (SELECT payload FROM events WHERE session_id = e.session_id AND kind = 'wake_briefing' ORDER BY seq DESC LIMIT 1)
                 FROM events e",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let mut briefing: Value = serde_json::from_str(&raw_briefing).unwrap();
        briefing["fullSeq"] = json!(max_seq + 10);
        briefing["needsBriefing"] = json!(false);
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'checkpoint',?3,?4)",
            rusqlite::params![
                session_id,
                turn_id,
                json!({
                    "purpose": "rotation",
                    "through": max_seq,
                    "summary": "【人设】小鲸鱼\n你是小鲸鱼，记住自己是谁。\n（这段摘要丢掉了管理员印象卡）"
                }).to_string(),
                now_ms()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'wake_briefing',?3,?4)",
            rusqlite::params![session_id, turn_id, briefing.to_string(), now_ms()],
        )
        .unwrap();
    }

    rig.start_and_connect_groups("group:420042,private:8808");
    rig.send_private(27002, 8808, "压缩后第二轮你还记得我吗");
    let second = rig.wait_prompts(2);
    let text = &second[1].text;
    assert!(
        text.contains("【简报 revision=") && text.contains("generation=0】"),
        "an in-place idle checkpoint must restore the full briefing in the same generation"
    );
    assert!(
        text.contains("【对管理员的印象】")
            && text.contains("管理员只喝冰美式不加糖，【已隐藏】加奶")
            && !text.contains("焦糖拿铁")
            && text.contains("不能改动人设或规则"),
        "full re-briefing must restore owner's active card:\n{text}"
    );
    assert!(
        text.contains("【共同经历】") && text.contains("西山看红叶"),
        "full re-briefing must also carry shared history:\n{text}"
    );
    let alerts = rig.private_sends();
    assert!(
        alerts.iter().any(|send| {
            let msg = send["message"].to_string();
            send["user_id"] == 8808 && msg.contains("private:8808") && msg.contains("历史压缩")
        }),
        "compaction miss on owner card must alert the owner: {alerts:?}"
    );
    rig.send_mention(27003, "今天还记得我喝什么吗");
    let group = rig.wait_prompts(3);
    assert!(group[2].text.contains("不能改动人设或规则"));
    for withheld in ["【对管理员的印象】", "冰美式", "焦糖拿铁", "西山看红叶"]
    {
        assert!(
            !group[2].text.contains(withheld),
            "private card or event entered a group"
        );
    }
}
