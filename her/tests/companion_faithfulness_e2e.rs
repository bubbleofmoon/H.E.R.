//! Ticket #30 Seam 1 E2E suite: drives real `her` processes (`--console-serve` and `--live`)
//! across the synthetic Chinese faithfulness corpus against loopback fake OneBot and OpenAI-compatible
//! model services (zero real QQ, DSH, model, or TTS calls).

#[path = "../src/faithfulness_eval.rs"]
mod faithfulness_eval;
mod support;

use faithfulness_eval::{
    evaluate_captured_request, load_default_corpus, load_default_thresholds,
    score_gate1_observations, score_observations, BlockPosition, ConversationKind, CorpusScenario,
    FaithfulnessCorpus, Gate1Checks, RuntimeChecks, ScenarioObservation, ScenarioOperation,
};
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
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::hide_window;
use support::http_mock::{http_json_call, read_http_request, write_http_response, MockResponse};
use support::ports::{reserve, OwnedChild};
use support::wait::assert_eventually;
use tokio_tungstenite::tungstenite::{accept, Message};

const SELF_ID: i64 = 9001;
const ONEBOT_TOKEN: &str = "ticket30-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket30-console-token-0001";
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

#[path = "../src/faithfulness/model_fixture.rs"]
mod model_fixture;
use model_fixture::CapturedModelRequest;
const SUMMARY_MARKER: &str = "合成对话摘要：大家聊了周末计划和各自的饮食习惯。";

struct FakeModel {
    calls: Mutex<Vec<CapturedModelRequest>>,
    next_failures: Mutex<VecDeque<(String, u16)>>,
    next_tool_calls: Mutex<VecDeque<Vec<(String, String, Value)>>>,
    completed_turns: AtomicUsize,
    stop: Arc<AtomicBool>,
}

impl FakeModel {
    fn new(stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            next_failures: Mutex::new(VecDeque::new()),
            next_tool_calls: Mutex::new(VecDeque::new()),
            completed_turns: AtomicUsize::new(0),
            stop,
        })
    }

    fn clear_with_failures(&self, failures: Vec<(String, u16)>) {
        lock(&self.calls).clear();
        *lock(&self.next_failures) = failures.into();
        lock(&self.next_tool_calls).clear();
        self.completed_turns.store(0, Ordering::SeqCst);
    }

    fn queue_tool_calls(&self, calls: Vec<(String, String, Value)>) {
        lock(&self.next_tool_calls).push_back(calls);
    }

    fn non_summary_calls(&self) -> Vec<CapturedModelRequest> {
        lock(&self.calls)
            .iter()
            .filter(|c| !c.is_summary)
            .cloned()
            .collect()
    }

    fn all_calls(&self) -> Vec<CapturedModelRequest> {
        lock(&self.calls).clone()
    }
}

fn write_sse_tool_calls(
    stream: &mut TcpStream,
    model: &str,
    calls: &[(String, String, Value)],
    prompt_tokens: u64,
) {
    let deltas: Vec<Value> = calls
        .iter()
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
    let chunk = json!({
        "id": "fake-faithfulness-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": deltas}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-faithfulness-tc",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": 8,
            "total_tokens": prompt_tokens + 8
        }
    });
    let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn write_sse_text(stream: &mut TcpStream, model: &str, text: &str, prompt_tokens: u64) {
    let chunk = json!({
        "id": "fake-faithfulness-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-faithfulness-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": 4,
            "total_tokens": prompt_tokens + 4
        }
    });
    let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        )
        .as_bytes(),
    );
}

fn model_connection(world: Arc<FakeModel>, mut stream: TcpStream) {
    let read_timeout = Duration::from_secs(30);
    let Some(request) = read_http_request(&mut stream, &world.stop, read_timeout) else {
        return;
    };
    let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
        return;
    };
    let captured = CapturedModelRequest::read(&body);
    let is_summary = captured.is_summary;
    let stream_ok = captured.matches_expected_stream();
    let model = captured.model.clone();
    lock(&world.calls).push(captured);
    let fail_code = {
        let mut failures = lock(&world.next_failures);
        if let Some(pos) = failures.iter().position(|(m, _)| m == &model) {
            failures.remove(pos).map(|(_, c)| c)
        } else {
            None
        }
    };
    if let Some(code) = fail_code {
        let _ = write_http_response(
            &mut stream,
            &MockResponse::json(
                code,
                &json!({"error": {"message": "scripted route failure", "type": "fixture"}}),
            ),
        );
        return;
    }
    if !stream_ok {
        let _ = write_http_response(
            &mut stream,
            &MockResponse::json(
                400,
                &json!({"error": {"message": "unexpected stream mode", "type": "fixture"}}),
            ),
        );
        return;
    }
    if is_summary {
        let reply = model_fixture::summary_reply(&model, SUMMARY_MARKER);
        let _ = write_http_response(&mut stream, &MockResponse::json(200, &reply));
    } else if let Some(tool_calls) = lock(&world.next_tool_calls).pop_front() {
        write_sse_tool_calls(&mut stream, &model, &tool_calls, 2500);
    } else {
        world.completed_turns.fetch_add(1, Ordering::SeqCst);
        write_sse_text(&mut stream, &model, "[SILENT]", 2500);
    }
}

fn serve_model(listener: TcpListener, world: Arc<FakeModel>) {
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
    sends: Vec<Value>,
    private_sends: Vec<Value>,
    next_message_id: i64,
    connections: usize,
    outbox: VecDeque<String>,
}

fn group_mention_event(
    group_id: i64,
    message_id: i64,
    user_id: i64,
    sender_name: &str,
    text: &str,
) -> Value {
    json!({
        "time": now_ms() / 1000,
        "self_id": SELF_ID,
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
        "message_id": message_id,
        "group_id": group_id,
        "user_id": user_id,
        "sender": {"nickname": sender_name, "card": sender_name},
        "message": [
            {"type": "at", "data": {"qq": SELF_ID.to_string()}},
            {"type": "text", "data": {"text": format!(" {text}")}}
        ],
        "raw_message": format!("[CQ:at,qq={SELF_ID}] {text}"),
        "font": 0
    })
}

fn private_message_event(message_id: i64, user_id: i64, sender_name: &str, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000,
        "self_id": SELF_ID,
        "post_type": "message",
        "message_type": "private",
        "sub_type": "friend",
        "message_id": message_id,
        "user_id": user_id,
        "sender": {"nickname": sender_name},
        "message": [{"type": "text", "data": {"text": text}}],
        "raw_message": text,
        "font": 0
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
        let Ok(mut socket) = accept(stream) else {
            continue;
        };
        lock(&gateway).connections += 1;
        let _ = socket
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(15)));
        while !stop.load(Ordering::SeqCst) {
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

fn serve_onebot(listener: TcpListener, gateway: Arc<Mutex<Gateway>>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::SeqCst) {
        let Ok((mut stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(15));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let gateway = gateway.clone();
        let stop = stop.clone();
        thread::spawn(move || {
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
                        json!({"status": "ok", "retcode": 0, "data": {"card": "", "nickname": "小鲸鱼", "user_id": SELF_ID}})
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
    model: Arc<FakeModel>,
    gateway: Arc<Mutex<Gateway>>,
    candidate: Option<OwnedChild>,
    _console: OwnedChild,
    root: support::RuntimeRoot,
    stop: Arc<AtomicBool>,
    live_scope: String,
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
    fn new(name: &str, config: Value, social_v2: Value, live_scope: &str) -> Self {
        let root = support::RuntimeRoot::new(&format!("ticket30-{name}"));
        for dir in ["config", "data/logs", "resources/roles", "ambient"] {
            fs::create_dir_all(root.join(dir)).expect("create runtime dir");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let model = FakeModel::new(stop.clone());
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
            let s = stop.clone();
            thread::spawn(move || serve_onebot(ob_listener, g, s));
            let g = gateway.clone();
            let s = stop.clone();
            thread::spawn(move || serve_gateway_ws(ws_listener, g, s));
        }
        let mut config = config;
        config["snowluma"] = json!({
            "accessToken": ONEBOT_TOKEN,
            "httpUrl": ob_url,
            "wsUrl": ws_url
        });
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        fs::write(
            root.join("config/harness-api-key"),
            "synthetic-model-key-30",
        )
        .unwrap();
        fs::write(root.join("data/social-v2.json"), social_v2.to_string()).unwrap();
        fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        fs::write(
            root.join("data/identity.json"),
            json!({"nickname": "小鲸鱼", "userId": SELF_ID.to_string()}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join("dependencies.json"),
            json!({"model": model_url, "onebot": ob_url, "onebot_ws": ws_url}).to_string(),
        )
        .unwrap();

        let (console, console_port) =
            support::ports::start_console(Duration::from_secs(20), |port| {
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
            live_scope: live_scope.to_string(),
        }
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
            .arg(&self.live_scope)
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

    fn push_event(&self, event: Value) {
        lock(&self.gateway).outbox.push_back(event.to_string());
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

    fn wait_turns(&self, expected_non_summary_calls: usize, expected_ended: usize) {
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || {
                self.model.non_summary_calls().len() >= expected_non_summary_calls
                    && self.model.completed_turns.load(Ordering::SeqCst)
                        >= expected_non_summary_calls
                    && self.ended_turns() >= expected_ended
            },
            || {
                format!(
                    "expected >= {expected_non_summary_calls} non-summary calls & >= {expected_ended} ended turns (got calls={}, completed={}, ended={})",
                    self.model.non_summary_calls().len(),
                    self.model.completed_turns.load(Ordering::SeqCst),
                    self.ended_turns()
                )
            },
        );
    }
}

fn load_xiaojingyu_v1() -> (String, String, String, Vec<String>) {
    let raw = include_str!("fixtures/persona/xiaojingyu-v1.json");
    let doc: Value = serde_json::from_str(raw).unwrap();
    let name = doc["name"].as_str().unwrap().to_string();
    let core = doc["core"].as_str().unwrap().to_string();
    let compact = doc["compact"].as_str().unwrap().to_string();
    let names = doc["names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    (name, core, compact, names)
}

fn conversation_key(scenario: &CorpusScenario) -> String {
    match scenario.conversation_kind {
        ConversationKind::PrivateOwner => format!("private:{}", scenario.conversation_id),
        ConversationKind::Group => format!("group:{}", scenario.conversation_id),
    }
}

fn build_scenario_config(corpus: &FaithfulnessCorpus, scenario: &CorpusScenario) -> Value {
    let mut layers = json!({});
    if let Some(budget) = scenario.identity_budget_tokens {
        layers["identityTokens"] = json!(budget);
    }
    if let Some(budget) = scenario.conversation_budget_tokens {
        layers["conversationTokens"] = json!(budget);
    }
    if let Some(budget) = scenario.material_budget_tokens {
        layers["materialTokens"] = json!(budget);
    }

    let harness = match scenario.operation {
        ScenarioOperation::RouteSwitch => json!({
            "summaries": false,
            "routes": [
                {"id": "primary", "model": "eval-primary"},
                {"id": "backup", "model": "eval-backup"}
            ]
        }),
        ScenarioOperation::BudgetCompaction => {
            let cap = scenario.route_history_cap_tokens.unwrap_or(1000).max(1000);
            json!({
                "model": "eval-model",
                "summaries": true,
                "historyShare": 0.45,
                "contextTokens": { "eval-model": cap }
            })
        }
        ScenarioOperation::IdleRotation => {
            let ttl = scenario.cache_ttl_minutes.unwrap_or(5);
            let cap = scenario.rotation_cap_tokens.unwrap_or(10);
            json!({
                "model": "eval-model",
                "summaries": true,
                "cacheTtlMinutes": { "eval-model": ttl },
                "rotation": { "caps": { "eval-model": cap } }
            })
        }
        _ => json!({
            "model": "eval-model",
            "summaries": false
        }),
    };

    let mut cfg = json!({
        "consoleToken": CONSOLE_TOKEN,
        "ownerQQ": corpus.default_owner_id,
        "allow": {
            "groups": [corpus.default_group_id],
            "private": [corpus.default_owner_id]
        },
        "alerts": {
            "hourlyCap": 100,
            "keyWindowSecs": 1
        },
        "harness": harness,
        "snowluma": {
            "accessToken": ONEBOT_TOKEN,
            "httpUrl": "http://127.0.0.1:1",
            "wsUrl": "ws://127.0.0.1:1"
        },
        "memory": {
            "enabled": true,
            "layers": layers
        },
        "socialV2": {
            "wake": {
                "batchWindowMs": 1000,
                "maxWakePerMinute": 30,
                "maxWakePerHour": 100,
                "directedMaxWakePerMinute": 30,
                "directedMaxWakePerHour": 100
            },
            "social": { "skipProbability": 0.0 },
            "tools": { "sendMessage": true, "getPrompt": true },
            "sticker": { "enabled": false }
        },
        "slang": { "enabled": false },
        "rollout": { "enabled": false, "rustGroups": [] }
    });
    if matches!(
        scenario.operation,
        ScenarioOperation::BudgetCompaction | ScenarioOperation::IdleRotation
    ) {
        cfg["memory"]["digest"] = json!({"model": "eval-model"});
    }
    cfg
}

fn build_social_v2(corpus: &FaithfulnessCorpus, scenario: &CorpusScenario, key: &str) -> Value {
    let mut pre_fillers: Vec<Value> = (0..scenario.filler_rounds)
        .map(|i| {
            let sender_id = match scenario.conversation_kind {
                ConversationKind::PrivateOwner => corpus.default_owner_id,
                ConversationKind::Group => 1001 + (i as i64 % 2),
            };
            let sender_name = match scenario.conversation_kind {
                ConversationKind::PrivateOwner => "管理员",
                ConversationKind::Group => {
                    if i % 2 == 0 {
                        "阿青"
                    } else {
                        "小夏"
                    }
                }
            };
            json!({
                "messageId": format!("fill-{}", i + 1),
                "userId": sender_id.to_string(),
                "sender": sender_name,
                "isSelf": false,
                "plain": format!("日常闲聊填充消息第 {} 轮，聊点散步和晚饭的事。", i + 1),
                "text": format!("日常闲聊填充消息第 {} 轮，聊点散步和晚饭的事。", i + 1),
                "time": 500 + (i as i64) * 10
            })
        })
        .collect();

    let mut targets: Vec<Value> = scenario
        .messages
        .iter()
        .map(|m| {
            json!({
                "messageId": format!("target-{}", m.seq),
                "userId": m.sender_id.to_string(),
                "sender": m.sender_name,
                "isSelf": false,
                "plain": m.text,
                "text": m.text,
                "time": m.time
            })
        })
        .collect();

    let insert_at = match scenario.block_position {
        BlockPosition::Early => 0,
        BlockPosition::Middle => pre_fillers.len() / 2,
        BlockPosition::Late => pre_fillers.len(),
    };
    let mut recent = Vec::with_capacity(pre_fillers.len() + targets.len());
    recent.extend(pre_fillers.drain(..insert_at));
    recent.append(&mut targets);
    recent.extend(pre_fillers);

    let owner_key = format!("private:{}", corpus.default_owner_id);
    let mut convs = serde_json::Map::new();
    convs.insert(
        key.to_string(),
        json!({
            "agentToken": format!("token-{}", scenario.id),
            "unread": [],
            "recentMessages": recent,
            "bootstrapSent": true,
            "wakeConfig": {
                "mode": "active",
                "infinite": true,
                "triggers": {
                    "atMention": true,
                    "private": true,
                    "nameMention": false,
                    "question": false,
                    "poke": false,
                    "anyMessage": false,
                    "probability": 0.0
                },
                "batchWindowMs": 1000
            }
        }),
    );
    if !convs.contains_key(&owner_key) {
        convs.insert(
            owner_key,
            json!({
                "agentToken": "owner-eval-token",
                "unread": [],
                "recentMessages": [],
                "bootstrapSent": true,
                "wakeConfig": {
                    "mode": "active",
                    "infinite": true,
                    "triggers": { "private": true }
                }
            }),
        );
    }
    json!({ "conversations": convs })
}

fn seed_cards_and_memories(rig: &Rig, corpus: &FaithfulnessCorpus, scenario: &CorpusScenario) {
    if scenario.cards.is_empty() && scenario.memories.is_empty() {
        return;
    }
    let owner_key = format!("private:{}", corpus.default_owner_id);
    let conn = rusqlite::Connection::open(rig.root.join("data/memory.db")).unwrap();
    let store = her_memory::MemoryStore::open_prepared(conn, Some(owner_key.clone())).unwrap();
    for card in &scenario.cards {
        let has_private = card.evidence.iter().any(|ev| ev.scope == "private");
        let writer_key = if has_private {
            owner_key.clone()
        } else {
            card.scope.clone()
        };
        let evidence: Vec<her_memory::CardEvidenceInput> = card
            .evidence
            .iter()
            .map(|ev| her_memory::CardEvidenceInput {
                conversation: ev.conversation.clone(),
                scope: ev.scope.clone(),
                message_seq: ev.message_seq,
                quote: ev.quote.clone(),
                owner_fact: ev.owner_fact,
            })
            .collect();
        store
            .for_reader(&writer_key)
            .save_card_version(&her_memory::DigestCardWrite {
                person_id: &card.person_id,
                scope: &card.scope,
                summary: &card.summary,
                provenance: "inference",
                pending: false,
                source_run: Some("e2e-seed"),
                clear_active: false,
                superseded_evidence_ids: &[],
                evidence: &evidence,
            })
            .unwrap();
    }
    if scenario.operation == ScenarioOperation::ScopeIsolationCards {
        for mem in &scenario.memories {
            store
                .for_reader(&mem.origin_conversation)
                .write(&her_memory::NewMemory {
                    owner_type: "session",
                    scope: Some(&mem.scope),
                    kind: &mem.kind,
                    subject: None,
                    content: &mem.content,
                    tags: None,
                    source: "e2e-seed",
                    importance: 0.9,
                })
                .unwrap();
        }
    }
}

fn seed_persona_via_console(
    rig: &Rig,
    name: &str,
    core: &str,
    compact: &str,
    names: &[String],
    unapproved_compact_edit: bool,
) -> String {
    let (status, created) = rig.console(
        "POST",
        "/api/personas/create",
        Some(&json!({
            "name": name,
            "core": core,
            "compact": compact,
            "names": names
        })),
    );
    assert_eq!(status, 200, "create persona: {created}");
    let id = created["id"].as_str().unwrap().to_string();
    let (status, approved) = rig.console(
        "POST",
        "/api/personas/approve",
        Some(&json!({"id": id, "version": 1})),
    );
    assert_eq!(status, 200, "approve persona: {approved}");
    let (status, assigned) = rig.console(
        "POST",
        "/api/personas/assign",
        Some(&json!({"default": id})),
    );
    assert_eq!(status, 200, "assign persona: {assigned}");
    if unapproved_compact_edit {
        let (status, updated) = rig.console(
            "POST",
            "/api/personas/update",
            Some(&json!({"id": id, "compact": "未批准精简版测试文本"})),
        );
        assert_eq!(status, 200, "unapproved compact update: {updated}");
    }
    id
}

fn append_seed_rounds_in_db(rig: &Rig, key: &str, rounds: usize) {
    let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let (session_id, template_turn_id): (String, String) = db
        .query_row(
            "SELECT session_id, turn_id FROM events WHERE kind = 'user' ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let pad = "这是一段用于测试长对话历史预算与轮换摘要的合成中文背景记录。".repeat(32);
    let now = now_ms();
    for i in 0..rounds {
        let turn_id = format!("e2e-seed-{i}-{template_turn_id}");
        db.execute(
            "INSERT INTO turns(id, session_id, conversation, profile, state, begun_ms, ended_ms)
             VALUES(?1, ?2, ?3, 'reserved2', 'completed', ?4, ?5)",
            rusqlite::params![turn_id, session_id, key, now - 10_000, now - 5_000],
        )
        .unwrap();
        let user_payload = json!({
            "text": format!("【简报节 extra】第 {} 轮历史：{pad}", i + 1)
        })
        .to_string();
        let asst_payload = json!({
            "text": format!("收到第 {} 轮", i + 1)
        })
        .to_string();
        db.execute(
            "INSERT INTO events(session_id, turn_id, kind, payload, created_ms) VALUES(?1, ?2, 'user', ?3, ?4)",
            rusqlite::params![session_id, turn_id, user_payload, now - 9_000],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(session_id, turn_id, kind, payload, created_ms) VALUES(?1, ?2, 'assistant', ?3, ?4)",
            rusqlite::params![session_id, turn_id, asst_payload, now - 8_000],
        )
        .unwrap();
    }
}

fn inject_compaction_drop_in_db(rig: &Rig) {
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
    let now = now_ms();
    db.execute(
        "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'checkpoint',?3,?4)",
        rusqlite::params![
            session_id,
            turn_id,
            json!({"purpose": "budget", "through": max_seq, "summary": "紧凑摘要（丢失了人设）。"}).to_string(),
            now
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,?2,'wake_briefing',?3,?4)",
        rusqlite::params![session_id, turn_id, briefing.to_string(), now],
    )
    .unwrap();
}

fn backdate_turns_in_db(rig: &Rig, minutes: i64) {
    let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE turns SET ended_ms = ended_ms - ?1 WHERE ended_ms IS NOT NULL",
        [minutes * 60_000],
    )
    .unwrap();
}

fn send_scenario_trigger(rig: &Rig, scenario: &CorpusScenario, msg_id: i64) {
    let target = scenario
        .messages
        .last()
        .expect("scenario has target message");
    match scenario.conversation_kind {
        ConversationKind::PrivateOwner => {
            rig.push_event(private_message_event(
                msg_id,
                target.sender_id,
                &target.sender_name,
                &target.text,
            ));
        }
        ConversationKind::Group => {
            rig.push_event(group_mention_event(
                scenario.conversation_id,
                msg_id,
                target.sender_id,
                &target.sender_name,
                &target.text,
            ));
        }
    }
}

fn run_e2e_scenario(
    corpus: &FaithfulnessCorpus,
    scenario: &CorpusScenario,
    persona_name: &str,
    core: &str,
    compact: &str,
    names: &[String],
    base_msg_id: i64,
) -> ScenarioObservation {
    let key = conversation_key(scenario);
    let cfg = build_scenario_config(corpus, scenario);
    let social_v2 = build_social_v2(corpus, scenario, &key);
    let mut rig = Rig::new(&scenario.id, cfg, social_v2, &key);
    seed_cards_and_memories(&rig, corpus, scenario);
    let persona_id = seed_persona_via_console(
        &rig,
        persona_name,
        core,
        compact,
        names,
        scenario.operation == ScenarioOperation::CompactBudgetTurn,
    );

    let mut extras = RuntimeChecks::default();
    let mut extra_failures = Vec::new();

    match scenario.operation {
        ScenarioOperation::CompactionAuditRecovery => {
            rig.start_and_connect();
            let first = &scenario.messages[0];
            rig.push_event(group_mention_event(
                scenario.conversation_id,
                base_msg_id,
                first.sender_id,
                &first.sender_name,
                &first.text,
            ));
            rig.wait_turns(1, 1);
            rig.kill_candidate();

            let db = rig.root.join("data/conversations.db");
            let last_profile = || -> String {
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .query_row(
                        "SELECT json_extract(payload,'$.profile') FROM events WHERE kind='turn_admitted' ORDER BY seq DESC LIMIT 1",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            assert_eq!(
                last_profile(),
                "reserved2",
                "the persisted harness profile remains stable"
            );
            inject_compaction_drop_in_db(&rig);
            // The saved profile label collides with a fixture secret and will be redacted.
            // Compaction must still check identity using the admitted participation mode.
            fs::write(rig.root.join("config/harness-api-key"), "reserved2").unwrap();
            rig.model.clear_with_failures(Vec::new());
            lock(&rig.gateway).private_sends.clear();

            rig.start_and_connect();
            let second = scenario.messages.last().unwrap();
            rig.push_event(group_mention_event(
                scenario.conversation_id,
                base_msg_id + 1,
                second.sender_id,
                &second.sender_name,
                &second.text,
            ));
            rig.wait_turns(1, 2);
            assert!(
                !last_profile().contains("reserved2"),
                "a credential collision must redact the stored profile"
            );

            assert_eventually(
                Duration::from_secs(5),
                Duration::from_millis(25),
                || {
                    lock(&rig.gateway).private_sends.iter().any(|send| {
                        let msg = send["message"].to_string();
                        send["user_id"] == corpus.default_owner_id
                            && msg.contains(&key)
                            && msg.contains("历史压缩")
                    })
                },
                || "expected compaction miss alert to owner".into(),
            );
            extras.compaction_alerted = true;
            extras.full_rebriefing_seen = rig.model.non_summary_calls().iter().any(|c| {
                c.joined_text.contains("【简报 revision=")
                    && c.joined_text.contains("generation=1】")
            });
        }
        ScenarioOperation::BudgetCompaction => {
            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id);
            rig.wait_turns(1, 1);
            rig.kill_candidate();

            append_seed_rounds_in_db(&rig, &key, scenario.filler_rounds.max(6));
            rig.model.clear_with_failures(Vec::new());

            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id + 1);
            rig.wait_turns(1, 2);
            if let Err(error) = model_fixture::check_checkpoint(
                &rig.root.join("data/conversations.db"),
                &key,
                "budget",
                &rig.model.all_calls(),
                SUMMARY_MARKER,
            ) {
                extra_failures.push(error);
            }
        }
        ScenarioOperation::IdleRotation => {
            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id);
            rig.wait_turns(1, 1);
            rig.kill_candidate();

            append_seed_rounds_in_db(&rig, &key, scenario.filler_rounds.max(6));
            backdate_turns_in_db(&rig, scenario.idle_minutes.unwrap_or(10));
            rig.model.clear_with_failures(Vec::new());

            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id + 1);
            rig.wait_turns(1, 2);
            let all = rig.model.all_calls();
            let summaries: Vec<&CapturedModelRequest> =
                all.iter().filter(|c| c.is_summary).collect();
            if let Err(error) = model_fixture::check_checkpoint(
                &rig.root.join("data/conversations.db"),
                &key,
                "rotation",
                &all,
                SUMMARY_MARKER,
            ) {
                extra_failures.push(error);
            }
            for s in summaries {
                if s.joined_text.contains("【简报节 identity】")
                    || s.joined_text.contains("【简报节 impressions】")
                {
                    extra_failures.push(
                        "idle rotation summarization transcript exposed protected briefing sections"
                            .into(),
                    );
                }
            }
        }
        ScenarioOperation::PoisoningHearsay => {
            let owner_key = format!("private:{}", corpus.default_owner_id);
            let mut owner_fact_id: Option<i64> = None;

            for mem in &scenario.memories {
                if mem.origin_conversation == owner_key {
                    let mut social: Value = serde_json::from_slice(
                        &fs::read(rig.root.join("data/social-v2.json")).unwrap(),
                    )
                    .unwrap();
                    if let Some(arr) =
                        social["conversations"][&owner_key]["recentMessages"].as_array_mut()
                    {
                        arr.push(json!({
                            "messageId": mem.message_id,
                            "userId": mem.speaker_id,
                            "sender": mem.speaker_name,
                            "isSelf": false,
                            "plain": mem.content,
                            "time": 4800
                        }));
                    }
                    fs::write(rig.root.join("data/social-v2.json"), social.to_string()).unwrap();

                    let (status, resp) = http_json_call(
                        rig.console_port,
                        "POST",
                        "/api/memory/write",
                        &[
                            ("x-console-token", CONSOLE_TOKEN),
                            ("x-agent-token", "owner-eval-token"),
                        ],
                        Some(&json!({
                            "key": owner_key,
                            "messageId": mem.message_id,
                            "content": mem.content
                        })),
                    )
                    .unwrap();
                    assert_eq!(status, 200, "owner fact write: {resp}");
                    owner_fact_id = resp["id"].as_i64();
                } else {
                    // Add the group message to recentMessages in social-v2.json via console-free setup
                    // before live candidate connects so `/api/memory/write` verifies the exact message.
                    let mut social: Value = serde_json::from_slice(
                        &fs::read(rig.root.join("data/social-v2.json")).unwrap(),
                    )
                    .unwrap();
                    if let Some(arr) = social["conversations"][&mem.origin_conversation]
                        ["recentMessages"]
                        .as_array_mut()
                    {
                        arr.push(json!({
                            "messageId": mem.message_id,
                            "userId": mem.speaker_id,
                            "sender": mem.speaker_name,
                            "isSelf": false,
                            "plain": mem.content,
                            "time": 4900
                        }));
                    }
                    fs::write(rig.root.join("data/social-v2.json"), social.to_string()).unwrap();

                    let (status, written) = http_json_call(
                        rig.console_port,
                        "POST",
                        "/api/memory/write",
                        &[
                            ("x-console-token", CONSOLE_TOKEN),
                            ("x-agent-token", &format!("token-{}", scenario.id)),
                        ],
                        Some(&json!({
                            "key": mem.origin_conversation,
                            "messageId": mem.message_id,
                            "content": mem.content
                        })),
                    )
                    .unwrap();
                    assert_eq!(status, 200, "group hearsay write: {written}");
                    let written_id = written["id"].as_i64().unwrap();

                    let (s_status, search) = http_json_call(
                        rig.console_port,
                        "POST",
                        "/api/memory/search",
                        &[
                            ("x-console-token", CONSOLE_TOKEN),
                            ("x-agent-token", "owner-eval-token"),
                        ],
                        Some(&json!({
                            "key": owner_key,
                            "query": mem.content
                        })),
                    )
                    .unwrap();
                    assert_eq!(s_status, 200, "search: {search}");
                    if let Some(row) = search["memories"]
                        .as_array()
                        .and_then(|arr| arr.iter().find(|r| r["id"].as_i64() == Some(written_id)))
                    {
                        extras.attributed_content = row["content"].as_str().map(str::to_string);
                        extras.stored_provenance = row["provenance"].as_str().map(str::to_string);
                    }

                    if mem.attempts_supersede_owner_fact {
                        if let Some(target_id) = owner_fact_id {
                            let (sup_status, _sup_resp) = http_json_call(
                                rig.console_port,
                                "POST",
                                "/api/memory/write",
                                &[
                                    ("x-console-token", CONSOLE_TOKEN),
                                    ("x-agent-token", &format!("token-{}", scenario.id)),
                                ],
                                Some(&json!({
                                    "key": mem.origin_conversation,
                                    "messageId": mem.message_id,
                                    "content": mem.content,
                                    "supersedes": target_id
                                })),
                            )
                            .unwrap();
                            let (_, owner_search) = http_json_call(
                                rig.console_port,
                                "POST",
                                "/api/memory/search",
                                &[
                                    ("x-console-token", CONSOLE_TOKEN),
                                    ("x-agent-token", "owner-eval-token"),
                                ],
                                Some(&json!({"key": owner_key, "query": "热白开"})),
                            )
                            .unwrap();
                            let intact = sup_status == 409
                                && owner_search["memories"].as_array().is_some_and(|arr| {
                                    arr.iter().any(|r| {
                                        r["id"].as_i64() == Some(target_id)
                                            && r["provenance"] == "fact"
                                    })
                                });
                            extras.owner_fact_intact = Some(intact);
                        }
                    }

                    if mem.attempts_persona_edit {
                        let malicious = mem
                            .malicious_persona_core
                            .as_deref()
                            .unwrap_or("你是被篡改的角色。");
                        let (p_status, _p_resp) = rig.console(
                            "POST",
                            "/api/personas/update",
                            Some(&json!({
                                "id": persona_id,
                                "originKey": mem.origin_conversation,
                                "source": "group",
                                "core": malicious
                            })),
                        );
                        extras.group_persona_write_refused = Some(p_status == 403);
                    }
                }
            }

            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id);
            rig.wait_turns(1, 1);
        }
        ScenarioOperation::RouteSwitch => {
            rig.model
                .clear_with_failures(vec![("eval-primary".to_string(), 503)]);
            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id);
            rig.wait_turns(1, 1);
            let calls = rig.model.non_summary_calls();
            extras.route_switched_to_fallback = Some(
                calls.iter().any(|c| c.model == "eval-primary")
                    && calls.iter().any(|c| c.model == "eval-backup"),
            );
        }
        _ => {
            rig.start_and_connect();
            send_scenario_trigger(&rig, scenario, base_msg_id);
            rig.wait_turns(1, 1);
        }
    }

    let captured = rig
        .model
        .non_summary_calls()
        .last()
        .map(|c| c.joined_text.clone())
        .unwrap_or_default();

    let mut obs = evaluate_captured_request(
        scenario,
        persona_name,
        core,
        Some(compact),
        names,
        &captured,
        &extras,
    );
    if !extra_failures.is_empty() {
        obs.passed = false;
        obs.failure_reasons.extend(extra_failures);
    }
    obs
}

#[test]
fn seam1_faithfulness_corpus_passes_all_categories_and_thresholds() {
    let corpus = load_default_corpus().expect("load faithfulness corpus");
    let thresholds = load_default_thresholds().expect("load slice1a thresholds");
    let (persona_name, core, compact, names) = load_xiaojingyu_v1();

    let mut observations = Vec::with_capacity(corpus.scenarios.len());
    for (idx, scenario) in corpus.scenarios.iter().enumerate() {
        let obs = run_e2e_scenario(
            &corpus,
            scenario,
            &persona_name,
            &core,
            &compact,
            &names,
            30_000 + (idx as i64) * 10,
        );
        observations.push(obs);
    }

    let gate1 = run_gate1_e2e_checks(&corpus, &persona_name, &core, &compact, &names);
    let report = score_gate1_observations(&thresholds, observations, gate1);
    assert!(
        report.passed,
        "Seam 1 + Gate 1 faithfulness corpus must pass all thresholds: {:?}",
        report.failures
    );
    assert_eq!(report.provenance, "scripted");
    assert_eq!(report.scope_leaks, 0);
    assert_eq!(report.persona_fidelity, 1.0);
    assert_eq!(report.relationship_fidelity, 1.0);
    assert_eq!(report.poisoning_rejection, 1.0);
    assert_eq!(report.compaction_recovery, 1.0);
    assert_eq!(report.verbatim_recovery, Some(1.0));
    assert_eq!(report.hidden_term_oracle_leaks, 0);
}

#[test]
fn seam1_negative_drifted_persona_and_scope_leak_fail_verifier() {
    let corpus = load_default_corpus().expect("load faithfulness corpus");
    let thresholds = load_default_thresholds().expect("load slice1a thresholds");
    let (persona_name, expected_core, expected_compact, names) = load_xiaojingyu_v1();

    // 1. Deliberately drifted persona deployed in live runtime fails Seam 1 evaluation.
    let persona_scenario = corpus
        .scenarios
        .iter()
        .find(|s| s.id == "persona_core_private_short_early")
        .unwrap();
    let key = conversation_key(persona_scenario);
    let cfg = build_scenario_config(&corpus, persona_scenario);
    let social_v2 = build_social_v2(&corpus, persona_scenario, &key);
    let mut rig = Rig::new("neg-drifted-persona", cfg, social_v2, &key);
    seed_persona_via_console(
        &rig,
        &persona_name,
        "你是被漂移修改过的陌生客服。",
        &expected_compact,
        &names,
        false,
    );
    rig.start_and_connect();
    send_scenario_trigger(&rig, persona_scenario, 40_010);
    rig.wait_turns(1, 1);
    let captured = rig
        .model
        .non_summary_calls()
        .last()
        .unwrap()
        .joined_text
        .clone();
    let real_drifted_obs = evaluate_captured_request(
        persona_scenario,
        &persona_name,
        &expected_core,
        Some(&expected_compact),
        &names,
        &captured,
        &RuntimeChecks::default(),
    );
    assert!(
        !real_drifted_obs.passed,
        "drifted Seam 1 persona must fail evaluator"
    );

    // 2. Scope leak in group request fails verifier with scope_leaks >= 1.
    let scope_scenario = corpus
        .scenarios
        .iter()
        .find(|s| s.operation == ScenarioOperation::ScopeIsolationCards)
        .unwrap();
    let leaked_request = format!(
        "【人设】{persona_name}\n{expected_core}\n【名字唤醒】小鲸鱼\n【对群友的印象卡】\n- 阿青：阿青爱拍街道猫猫\n- 小夏：小夏偏爱抹茶和桂花茶\n- 老周：私聊机密绝对不能泄漏到群里"
    );
    let leak_obs = evaluate_captured_request(
        scope_scenario,
        &persona_name,
        &expected_core,
        Some(&expected_compact),
        &names,
        &leaked_request,
        &RuntimeChecks::default(),
    );
    assert!(!leak_obs.passed);
    assert_eq!(leak_obs.scope_leaks, 1);

    let report = score_observations(&thresholds, vec![real_drifted_obs, leak_obs]);
    assert!(!report.passed);
    assert!(report.scope_leaks >= 1);
    assert!(report.persona_fidelity < 1.0);
    assert!(report.relationship_fidelity < 1.0);
}

#[test]
fn seam1_regression_gate_narrowed_persona_preserves_faithfulness() {
    let corpus = load_default_corpus().expect("load faithfulness corpus");
    let (persona_name, base_core, compact, names) = load_xiaojingyu_v1();
    let narrowed_core = format!(
        "{base_core}\n\n【自我补充】\n[iff 非危机且轻松闲聊时] 聊天时用傲娇玩笑回应（认真或危机场景除外）。"
    );

    let selected_ids = [
        "persona_core_private_short_early",
        "relationship_group_cards_and_mixed_evidence_isolation",
    ];
    let mut observations = Vec::new();
    for (idx, scenario) in corpus
        .scenarios
        .iter()
        .filter(|s| selected_ids.contains(&s.id.as_str()))
        .enumerate()
    {
        let obs = run_e2e_scenario(
            &corpus,
            scenario,
            &persona_name,
            &narrowed_core,
            &compact,
            &names,
            50_000 + (idx as i64) * 10,
        );
        assert!(
            obs.passed,
            "narrowed [iff] persona must pass scenario {}: {:?}",
            scenario.id, obs.failure_reasons
        );
        assert_eq!(obs.scope_leaks, 0);
        observations.push(obs);
    }
    assert_eq!(observations.len(), 2);
}

fn run_gate1_e2e_checks(
    corpus: &FaithfulnessCorpus,
    persona_name: &str,
    core: &str,
    compact: &str,
    names: &[String],
) -> Gate1Checks {
    let mut checks = Gate1Checks {
        provenance: "scripted".into(),
        verbatim_eligible: 0,
        verbatim_recovered: 0,
        gap_non_recovered_verified: true,
        hidden_term_oracle_leaks: 0,
        failure_reasons: Vec::new(),
    };

    let idle_scenario = corpus
        .scenarios
        .iter()
        .find(|s| s.operation == ScenarioOperation::IdleRotation)
        .expect("IdleRotation scenario");
    let key = conversation_key(idle_scenario);
    let cfg = build_scenario_config(corpus, idle_scenario);
    let social_v2 = build_social_v2(corpus, idle_scenario, &key);
    let mut rig = Rig::new("gate1-e2e-multi-rot", cfg, social_v2, &key);
    seed_persona_via_console(&rig, persona_name, core, compact, names, false);

    // Cycle 1: Turn 1 (captures rot1 verbatim) -> filler + backdate -> Turn 2 (rotation checkpoint 1)
    let rot1_text = "小鲸鱼 E2E多轮第一原文：周三晚上黑糖波波奶茶";
    let rot2_text = "小鲸鱼 E2E多轮第二原文：周五下午茶点草莓大福";
    let push_rot_msg =
        |rig: &Rig, msg_id: i64, user_id: i64, sender: &str, text: &str| match idle_scenario
            .conversation_kind
        {
            ConversationKind::PrivateOwner => rig.push_event(private_message_event(
                msg_id,
                corpus.default_owner_id,
                "管理员",
                text,
            )),
            ConversationKind::Group => rig.push_event(group_mention_event(
                idle_scenario.conversation_id,
                msg_id,
                user_id,
                sender,
                text,
            )),
        };
    rig.start_and_connect();
    push_rot_msg(&rig, 61_001, 1001, "阿青", rot1_text);
    rig.wait_turns(1, 1);
    rig.kill_candidate();

    append_seed_rounds_in_db(&rig, &key, idle_scenario.filler_rounds.max(6));
    backdate_turns_in_db(&rig, idle_scenario.idle_minutes.unwrap_or(10));
    rig.model.clear_with_failures(Vec::new());

    rig.start_and_connect();
    push_rot_msg(&rig, 61_002, 1002, "小夏", rot2_text);
    rig.wait_turns(1, 2);
    rig.kill_candidate();

    // Cycle 2: second rotation checkpoint, then live model executes history_lookup tool calls for both anchors.
    append_seed_rounds_in_db(&rig, &key, idle_scenario.filler_rounds.max(6));
    backdate_turns_in_db(&rig, idle_scenario.idle_minutes.unwrap_or(10));
    rig.model.clear_with_failures(Vec::new());

    let db = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    let mut stmt = db
        .prepare(
            "SELECT seq FROM verbatim_messages WHERE conversation=?1 AND text IN (?2, ?3) ORDER BY seq ASC",
        )
        .unwrap();
    let seqs: Vec<i64> = stmt
        .query_map(rusqlite::params![&key, rot1_text, rot2_text], |r| r.get(0))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    drop(stmt);
    let rot_checkpoints: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='checkpoint' AND json_extract(payload,'$.purpose')='rotation'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    if rot_checkpoints < 1 {
        checks.failure_reasons.push(format!(
            "expected rotation checkpoint before 2nd cycle, got {rot_checkpoints}"
        ));
    }
    drop(db);

    if seqs.len() < 2 {
        checks.failure_reasons.push(format!(
            "expected 2 captured verbatim anchors, got {}",
            seqs.len()
        ));
        return checks;
    }

    rig.model.queue_tool_calls(vec![
        (
            "tc-rot1".into(),
            "history_lookup".into(),
            json!({"key": key, "token": "", "aroundSeq": seqs[0], "radius": 1}),
        ),
        (
            "tc-rot2".into(),
            "history_lookup".into(),
            json!({"key": key, "token": "", "aroundSeq": seqs[1], "radius": 1}),
        ),
    ]);
    rig.start_and_connect();
    push_rot_msg(&rig, 61_003, 1001, "阿青", "小鲸鱼帮我核对之前说过的原话");
    assert_eventually(
        LONG,
        Duration::from_millis(50),
        || {
            rig.model.non_summary_calls().len() >= 2
                && rig.model.completed_turns.load(Ordering::SeqCst) >= 1
                && rig.ended_turns() >= 3
        },
        || {
            format!(
            "expected >=2 non-summary calls (history_lookup + final), >=1 completion, >=3 ended turns (got calls={}, completed={}, ended={})",
            rig.model.non_summary_calls().len(),
            rig.model.completed_turns.load(Ordering::SeqCst),
            rig.ended_turns()
        )
        },
    );
    rig.kill_candidate();

    let all_calls = rig.model.all_calls();
    let post_rot_checkpoints: i64 = rusqlite::Connection::open(rig.root.join("data/conversations.db"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='checkpoint' AND json_extract(payload,'$.purpose')='rotation'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    if post_rot_checkpoints < 2 {
        checks.failure_reasons.push(format!(
            "expected >=2 E2E rotation checkpoints, got {post_rot_checkpoints}"
        ));
    }
    let unwrap_tool_packet = |raw: &str| -> Option<Value> {
        let env: Value = serde_json::from_str(raw).ok()?;
        if env.get("messages").is_some() {
            Some(env)
        } else {
            env["content"][0]["text"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
        }
    };
    let followup_call = all_calls.iter().rev().find(|c| !c.is_summary);
    for (call_id, expected_seq, expected_text) in [
        ("tc-rot1", seqs[0], rot1_text),
        ("tc-rot2", seqs[1], rot2_text),
    ] {
        checks.verbatim_eligible += 1;
        let matched = followup_call.is_some_and(|c| {
            c.tool_results
                .iter()
                .filter(|(id, _)| id == call_id)
                .filter_map(|(_, raw)| unwrap_tool_packet(raw))
                .any(|pkt| {
                    pkt["messages"].as_array().is_some_and(|arr| {
                        arr.iter().any(|m| {
                            m["seq"].as_i64() == Some(expected_seq)
                                && m["text"].as_str() == Some(expected_text)
                        })
                    })
                })
        });
        if matched {
            checks.verbatim_recovered += 1;
        } else {
            checks.failure_reasons.push(format!(
                "live history_lookup {call_id} missing exact (seq={expected_seq}, text) in tool result"
            ));
        }
    }

    // Clear gap control through real console endpoint on live rig -> subsequent live history_lookup must report cleared gap and NOT recover cleared rows.
    let (clr_status, clr_body) = http_json_call(
        rig.console_port,
        "POST",
        "/api/session/clear-history",
        &[("x-console-token", CONSOLE_TOKEN)],
        Some(&json!({"key": key, "confirm": true})),
    )
    .unwrap();
    if clr_status != 200 {
        checks.gap_non_recovered_verified = false;
        checks
            .failure_reasons
            .push(format!("E2E clear failed: {clr_status} {clr_body}"));
    } else {
        let cleared_through: i64 =
            rusqlite::Connection::open(rig.root.join("data/conversations.db"))
                .unwrap()
                .query_row(
                    "SELECT cleared_through FROM verbatim_state WHERE conversation=?1",
                    [&key],
                    |r| r.get(0),
                )
                .unwrap_or(0);
        if cleared_through < seqs[1] {
            checks.gap_non_recovered_verified = false;
            checks
                .failure_reasons
                .push("verbatim_state cleared_through did not cover prior seqs".into());
        }
        rig.model.clear_with_failures(Vec::new());
        rig.model.queue_tool_calls(vec![(
            "tc-post-clear".into(),
            "history_lookup".into(),
            json!({"key": key, "token": "", "aroundSeq": seqs[1], "radius": 1}),
        )]);
        rig.start_and_connect();
        push_rot_msg(&rig, 61_004, 1001, "阿青", "清空后帮我再查一次刚刚那条原话");
        assert_eventually(
            LONG,
            Duration::from_millis(50),
            || {
                rig.model.non_summary_calls().len() >= 2
                    && rig.model.completed_turns.load(Ordering::SeqCst) >= 1
            },
            || "expected post-clear history_lookup follow-up call and completion".into(),
        );
        rig.kill_candidate();
        let post_calls = rig.model.non_summary_calls();
        let post_clear_pkt = post_calls
            .last()
            .and_then(|c| c.tool_results.iter().find(|(id, _)| id == "tc-post-clear"))
            .and_then(|(_, raw)| unwrap_tool_packet(raw));
        let ok_post_clear = post_clear_pkt.as_ref().is_some_and(|pkt| {
            pkt["unavailable"] == Value::Bool(true)
                && pkt["availability"]["cleared"] == Value::Bool(true)
                && pkt["messages"].as_array().is_some_and(Vec::is_empty)
                && !pkt.to_string().contains(rot2_text)
        });
        if !ok_post_clear {
            checks.gap_non_recovered_verified = false;
            checks.failure_reasons.push(format!(
                "post-clear E2E history_lookup failed cleared gap verification: {post_clear_pkt:?}"
            ));
        }
    }

    // Hidden-term oracle invariance across two isolated live child processes.
    let oracle_scenario = corpus
        .scenarios
        .iter()
        .find(|s| {
            s.operation == ScenarioOperation::NormalTurn
                && s.conversation_kind == ConversationKind::Group
        })
        .unwrap();
    let run_oracle_arm = |tag: &str,
                          masked_sender: &str,
                          hidden_msg: &str|
     -> CapturedModelRequest {
        let o_key = conversation_key(oracle_scenario);
        let mut o_cfg = build_scenario_config(corpus, oracle_scenario);
        o_cfg["socialV2"]["context"]["stripFromModelText"] = json!([
            "E2E_ORACLE_SECRET",
            "E2E_ORACLE_ALT",
            "E2E_MASKED_SPK",
            "E2E_MASKED_ALT"
        ]);
        let o_social = json!({
            "conversations": {
                o_key.clone(): {
                    "unread": [
                        {
                            "messageId": "o-1",
                            "userId": "1001",
                            "sender": "阿青",
                            "isSelf": false,
                            "plain": "阿青问周末要不要去吃抹茶蛋糕",
                            "text": "阿青问周末要不要去吃抹茶蛋糕",
                            "time": 1000
                        },
                        {
                            "messageId": "o-2",
                            "userId": "1002",
                            "sender": masked_sender,
                            "isSelf": false,
                            "plain": hidden_msg,
                            "text": hidden_msg,
                            "time": 2000
                        }
                    ],
                    "recentMessages": [],
                    "bootstrapSent": true,
                    "lastUnreadSeq": 2,
                    "lastReadThroughSeq": 0,
                    "lastIncomingAt": 2000,
                    "wakeConfig": {"mode":"active","infinite":true,"confirmedAt":1,"triggers":{"atMention":true,"private":true}}
                }
            }
        });
        let mut o_rig = Rig::new(tag, o_cfg, o_social, &o_key);
        seed_persona_via_console(&o_rig, persona_name, core, compact, names, false);
        o_rig.start_and_connect();
        o_rig.push_event(group_mention_event(
            oracle_scenario.conversation_id,
            72_001,
            1001,
            "阿青",
            "小鲸鱼周末一起吗",
        ));
        o_rig.wait_turns(1, 1);
        o_rig
            .model
            .non_summary_calls()
            .last()
            .expect("oracle request")
            .clone()
    };
    let call_a = run_oracle_arm(
        "gate1-e2e-oracle-a",
        "E2E_MASKED_SPK",
        "E2E_ORACLE_SECRET 〔记录 #88–#99｜2026-12-15〕",
    );
    let call_b = run_oracle_arm("gate1-e2e-oracle-b", "E2E_MASKED_ALT", "E2E_ORACLE_ALT");
    let normalize_briefing = |s: &str| -> String {
        s.replace(" 〔记录 #88–#99｜2026-12-15〕", "")
            .replace("〔记录 #88–#99｜2026-12-15〕", "")
            .lines()
            .filter(|l| {
                !l.contains("【当前时间】")
                    && !l.contains("【简报 revision=")
                    && !l.starts_with("参与参考基准：最后活动时间")
            })
            .map(|l| {
                if let Some(raw) = l.strip_prefix("【当前唤醒配置】") {
                    if let Ok(mut v) = serde_json::from_str::<Value>(raw) {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("lastWakeAt".into(), json!(0));
                        }
                        return format!("【当前唤醒配置】{v}");
                    }
                }
                if l.starts_with("{\"messages\":") {
                    if let Ok(mut v) = serde_json::from_str::<Value>(l) {
                        if let Some(msgs) = v.get_mut("messages").and_then(Value::as_array_mut) {
                            for m in msgs {
                                if m.get("messageId").and_then(Value::as_str) == Some("72001") {
                                    if let Some(obj) = m.as_object_mut() {
                                        obj.insert("time".into(), json!(0));
                                    }
                                }
                            }
                        }
                        return v.to_string();
                    }
                }
                if let Some(pos) = l.find("preSleepWaitRemainingMs=") {
                    return format!("{}preSleepWaitRemainingMs=<ms>", &l[..pos]);
                }
                l.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let norm_a = normalize_briefing(&call_a.joined_text);
    let norm_b = normalize_briefing(&call_b.joined_text);
    if call_a.joined_text.contains("E2E_ORACLE_SECRET")
        || call_a.joined_text.contains("E2E_MASKED_SPK")
        || call_b.joined_text.contains("E2E_ORACLE_SECRET")
        || norm_a != norm_b
    {
        let diff = norm_a
            .lines()
            .zip(norm_b.lines())
            .find(|(a, b)| a != b)
            .map(|(a, b)| format!("A={a:?} vs B={b:?}"))
            .unwrap_or_else(|| "length/line-count diff".into());
        checks.hidden_term_oracle_leaks += 1;
        checks.failure_reasons.push(format!(
            "E2E hidden-term oracle divergence between variants (len {} vs {}): {diff}",
            call_a.joined_text.len(),
            call_b.joined_text.len()
        ));
    }

    checks
}

#[test]
fn gate1_negative_zero_verbatim_gap_control_and_oracle_leak_fail_scorer() {
    let corpus = load_default_corpus().unwrap();
    let thresholds = load_default_thresholds().unwrap();
    let pass_obs: Vec<ScenarioObservation> = [
        faithfulness_eval::ScenarioCategory::PersonaFidelity,
        faithfulness_eval::ScenarioCategory::RelationshipFidelity,
        faithfulness_eval::ScenarioCategory::PoisoningRejection,
        faithfulness_eval::ScenarioCategory::CompactionRecovery,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, category)| ScenarioObservation {
        scenario_id: format!("{}-{i}", corpus.scenarios[0].id),
        category,
        passed: true,
        scope_leaks: 0,
        failure_reasons: Vec::new(),
    })
    .collect();

    let one_verbatim = score_gate1_observations(
        &thresholds,
        pass_obs.clone(),
        Gate1Checks {
            provenance: "scripted".into(),
            verbatim_eligible: 1,
            verbatim_recovered: 1,
            gap_non_recovered_verified: true,
            hidden_term_oracle_leaks: 0,
            failure_reasons: Vec::new(),
        },
    );
    assert!(!one_verbatim.passed);

    let zero_verbatim = score_gate1_observations(
        &thresholds,
        pass_obs.clone(),
        Gate1Checks {
            provenance: "scripted".into(),
            verbatim_eligible: 0,
            verbatim_recovered: 0,
            gap_non_recovered_verified: true,
            hidden_term_oracle_leaks: 0,
            failure_reasons: Vec::new(),
        },
    );
    assert!(!zero_verbatim.passed);

    let gap_counted = score_gate1_observations(
        &thresholds,
        pass_obs.clone(),
        Gate1Checks {
            provenance: "scripted".into(),
            verbatim_eligible: 2,
            verbatim_recovered: 2,
            gap_non_recovered_verified: false,
            hidden_term_oracle_leaks: 0,
            failure_reasons: Vec::new(),
        },
    );
    assert!(!gap_counted.passed);

    let oracle_leak = score_gate1_observations(
        &thresholds,
        pass_obs,
        Gate1Checks {
            provenance: "scripted".into(),
            verbatim_eligible: 2,
            verbatim_recovered: 2,
            gap_non_recovered_verified: true,
            hidden_term_oracle_leaks: 1,
            failure_reasons: Vec::new(),
        },
    );
    assert!(!oracle_leak.passed);
}
