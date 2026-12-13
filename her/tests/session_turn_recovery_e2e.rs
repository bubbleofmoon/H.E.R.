//! ticket 10 external-behaviour acceptance: wake scheduling, crash recovery, pausing of
//! unprovable turns, and refusal of late results from cancelled or replaced turns.
//!
//! Everything runs against real `her` processes (bridge + `--console-serve`) on a synthetic
//! runtime root, a fake OpenAI-compatible SSE model endpoint, a fake OneBot WebSocket gateway
//! and a fake OneBot HTTP API. No real QQ or model endpoint is contacted.

#[path = "support/console.rs"]
mod console_fixture;
#[path = "../src/install_root.rs"]
mod install_root;

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::{accept, HandshakeError, Message, WebSocket};

const GROUP_ID: i64 = 420042;
const GROUP_KEY: &str = "group:420042";
const SELF_ID: i64 = 9001;
const ONEBOT_TOKEN: &str = "ticket10-onebot-token-0001";
const CONSOLE_TOKEN: &str = "ticket10-console-token-0001";
const SEED_TOKEN: &str = "ticket10-seed-agent-token-0001";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as i64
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

/// A fixture read or append of a product-owned ledger can collide with the product's exclusive whole-file lock:
/// on Windows that lock is mandatory, so the fixture's own `ReadFile`/`WriteFile` fails with ERROR_LOCK_VIOLATION
/// (os error 33) for as long as the product holds it. Retry exactly that error for a short bound; any other
/// error, or a lock that outlasts the bound, fails the test with the operation named.
fn retry_lock_violation<T>(what: &str, mut op: impl FnMut() -> std::io::Result<T>) -> T {
    const BOUND: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + BOUND;
    loop {
        match op() {
            Ok(value) => return value,
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(33) => {
                if Instant::now() >= deadline {
                    panic!(
                        "{what}: the file stayed locked by another process for {BOUND:?}: {error}"
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{what}: {error}"),
        }
    }
}

fn read_locked(path: &Path) -> String {
    retry_lock_violation(&format!("read {}", path.display()), || {
        fs::read_to_string(path)
    })
}

/// `read_locked` for a poll that runs before the product has created the file: a missing file reads as empty.
fn read_locked_or_default(path: &Path) -> String {
    retry_lock_violation(
        &format!("read {}", path.display()),
        || match fs::read_to_string(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            other => other,
        },
    )
}

fn open_v3_test_db(root: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
    db.busy_timeout(Duration::from_millis(5000)).unwrap();
    if db
        .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .unwrap()
        == 4
    {
        return db;
    }
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, conversation TEXT NOT NULL, generation TEXT NOT NULL, UNIQUE(conversation,generation));
         CREATE TABLE IF NOT EXISTS turns (id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), conversation TEXT NOT NULL, profile TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT NOT NULL DEFAULT '');
         CREATE UNIQUE INDEX IF NOT EXISTS one_active_turn ON turns(conversation) WHERE state='running';
         CREATE TABLE IF NOT EXISTS model_attempts (id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id), model TEXT NOT NULL, endpoint TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, response TEXT);
         CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id), turn_id TEXT NOT NULL REFERENCES turns(id), attempt_id TEXT REFERENCES model_attempts(id), kind TEXT NOT NULL, payload TEXT NOT NULL, created_ms INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS tool_runs (id TEXT PRIMARY KEY, turn_id TEXT NOT NULL REFERENCES turns(id), attempt_id TEXT NOT NULL REFERENCES model_attempts(id), call_id TEXT NOT NULL, name TEXT NOT NULL, arguments TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT, UNIQUE(attempt_id,call_id));
         CREATE TABLE IF NOT EXISTS turn_ledger_turns (id TEXT PRIMARY KEY, begun_order INTEGER NOT NULL, key TEXT NOT NULL, backend TEXT NOT NULL, reserved2 INTEGER NOT NULL DEFAULT 0, reason TEXT NOT NULL DEFAULT '', wake_claim TEXT, budget TEXT, epoch TEXT NOT NULL DEFAULT '', epochs TEXT NOT NULL DEFAULT '[]', session_id TEXT NOT NULL DEFAULT '', inbound TEXT NOT NULL DEFAULT '[]', begun_at INTEGER NOT NULL, started_at INTEGER, resumed_from TEXT, tools TEXT NOT NULL DEFAULT '[]', state TEXT NOT NULL, outcome_reason TEXT NOT NULL DEFAULT '', pause_reason TEXT NOT NULL DEFAULT '', pause_detail TEXT NOT NULL DEFAULT '', paused_at INTEGER, last_pause_reason TEXT NOT NULL DEFAULT '', pause_notified INTEGER NOT NULL DEFAULT 0, resolution_notified INTEGER NOT NULL DEFAULT 0, notification_intent INTEGER NOT NULL DEFAULT 0, resolution TEXT, resolution_by TEXT NOT NULL DEFAULT '', resolution_applied INTEGER NOT NULL DEFAULT 0, ended_at INTEGER, reattaching INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS turn_ledger_attempts (id INTEGER PRIMARY KEY AUTOINCREMENT, turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE, rpc_id TEXT NOT NULL, session_id TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL, accepted INTEGER NOT NULL DEFAULT 0, dsh_turn INTEGER, layers TEXT);
         CREATE TABLE IF NOT EXISTS turn_ledger_notes (id INTEGER PRIMARY KEY AUTOINCREMENT, turn_id TEXT NOT NULL REFERENCES turn_ledger_turns(id) ON DELETE CASCADE, at INTEGER NOT NULL, verdict TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', rpc_id TEXT, outcome TEXT);
         CREATE TABLE IF NOT EXISTS turn_ledger_replacements (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL, old_session TEXT NOT NULL, new_session TEXT NOT NULL, reason TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS turn_ledger_resets (id INTEGER PRIMARY KEY AUTOINCREMENT, seq INTEGER NOT NULL, at INTEGER NOT NULL, key TEXT NOT NULL, why TEXT, policy TEXT, mode TEXT);
         CREATE TABLE IF NOT EXISTS turn_ledger_held (id INTEGER PRIMARY KEY AUTOINCREMENT, conversation TEXT NOT NULL, event_key TEXT NOT NULL, at INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS turn_ledger_ended_holds (conversation TEXT NOT NULL, event_key TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (conversation, event_key));
         CREATE TABLE IF NOT EXISTS recovery_reported (event_key TEXT PRIMARY KEY, reported_ms INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS turn_ledger_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT OR IGNORE INTO turn_ledger_meta(key, value) VALUES('legacy_migrated', '1');
         PRAGMA user_version=3;",
    )
    .unwrap();
    db
}

fn read_sqlite_ledger(root: &Path) -> Vec<Value> {
    let db_path = root.join("data/conversations.db");
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(Duration::from_millis(5000));
    let version = conn
        .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0);
    if !matches!(version, 3 | 4) {
        return Vec::new();
    }
    let mut records = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, key, backend, reserved2, reason, wake_claim, budget, epoch, epochs,
                session_id, inbound, begun_at, started_at, resumed_from, tools, state,
                outcome_reason, pause_detail, paused_at, last_pause_reason, ended_at
         FROM turn_ledger_turns ORDER BY begun_order ASC",
    ) {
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
                    r.get::<_, Option<i64>>(18)?,
                    r.get::<_, String>(19)?,
                    r.get::<_, Option<i64>>(20)?,
                ))
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for (
            id,
            key,
            backend,
            reserved2,
            reason,
            wake_claim,
            budget,
            epoch,
            _epochs,
            session_id,
            inbound_raw,
            begun_at,
            started_at,
            resumed_from,
            _tools,
            state,
            outcome_reason,
            pause_detail,
            paused_at,
            last_pause_reason,
            ended_at,
        ) in rows
        {
            let mut begun = json!({"k":"begun","turn":id,"t":begun_at,"key":key,"backend":backend,"reason":reason,"epoch":epoch,"sessionId":session_id,"inbound":serde_json::from_str::<Value>(&inbound_raw).unwrap_or_else(|_| json!([])),"resumedFrom":resumed_from});
            if reserved2 {
                begun["mode"] = json!("reserved2");
            }
            records.push(begun);
            if let Some(c) = wake_claim.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                records.push(json!({"k":"wake_claim","turn":id,"t":begun_at,"claim":c}));
            }
            if let Some(b) = budget.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
                records.push(b);
            }
            if let Some(s) = started_at {
                records.push(json!({"k":"started","turn":id,"t":s}));
            }
            if paused_at.is_some() {
                records.push(json!({"k":"unknown","turn":id,"t":paused_at.unwrap_or(begun_at),"reason":last_pause_reason,"detail":pause_detail}));
            }
            if matches!(
                state.as_str(),
                "completed" | "failed" | "cancelled" | "abandoned" | "resumed"
            ) {
                records.push(json!({"k":"ended","turn":id,"t":ended_at.unwrap_or(begun_at),"outcome":state,"reason":outcome_reason}));
            }
        }
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT conversation, event_key, at FROM turn_ledger_held ORDER BY id ASC")
    {
        let rows: Vec<_> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for (conv, evt, at) in rows {
            records.push(json!({"k":"held","t":at,"key":conv,"inbound":[evt]}));
        }
    }
    records
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ───────────────────────── small HTTP helpers ─────────────────────────

struct HttpReq {
    request_line: String,
    body: Vec<u8>,
}

fn read_with_stop(
    stream: &mut TcpStream,
    control: &ListenerControl,
    deadline: Instant,
    mut op: impl FnMut(&mut TcpStream) -> std::io::Result<usize>,
) -> Option<usize> {
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .ok()?;
    while !control.is_stopped() && Instant::now() < deadline {
        match op(stream) {
            Ok(count) => return Some(count),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return None,
        }
    }
    None
}

fn accept_ws(stream: TcpStream, control: &ListenerControl) -> Option<WebSocket<TcpStream>> {
    stream.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut pending = accept(stream);
    loop {
        match pending {
            Ok(socket) => {
                socket.get_ref().set_nonblocking(false).ok()?;
                return Some(socket);
            }
            Err(HandshakeError::Interrupted(mid)) => {
                if control.is_stopped() || Instant::now() >= deadline {
                    return None;
                }
                control.wait_for_stop(Duration::from_millis(10));
                if control.is_stopped() {
                    return None;
                }
                pending = mid.handshake();
            }
            Err(_) => return None,
        }
    }
}

fn read_request(stream: &mut TcpStream, control: &ListenerControl) -> Option<HttpReq> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let count = read_with_stop(stream, control, deadline, |s| s.read(&mut chunk))?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..count]);
        let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..split]).to_string();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if bytes.len() >= split + 4 + length {
            return Some(HttpReq {
                request_line: head.lines().next()?.to_string(),
                body: bytes[split + 4..split + 4 + length].to_vec(),
            });
        }
    }
}

fn respond(stream: &mut TcpStream, status: u16, value: &Value) -> bool {
    let body = value.to_string();
    let text = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(text.as_bytes()).is_ok()
}

fn http_call(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> Option<(u16, Value)> {
    http_call_with_timeout(port, method, path, headers, body, Duration::from_secs(20))
}

fn http_call_with_timeout(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
    timeout: Duration,
) -> Option<(u16, Value)> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let payload = body.map(Value::to_string).unwrap_or_default();
    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(payload.as_bytes()).ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

// ───────────────────────── fake OpenAI-compatible model ─────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    HangWithoutApply,
}

#[derive(Clone)]
struct Plan {
    send: Option<&'static str>,
    hold: bool,
}

#[derive(Clone, Debug)]
struct PromptRec {
    text: String,
    applied: bool,
}

struct ModelInner {
    observation_waits: bool,
    engage_send: Option<&'static str>,
    wait_results: Vec<(u16, Value)>,
    shutting_down: bool,
    close_turns: bool,
    hold_after_send: bool,
    prompts: Vec<PromptRec>,
    plan: Plan,
    fault: Fault,
    released: bool,
    sends: Vec<(u16, Value)>,
}

struct Model {
    inner: Mutex<ModelInner>,
}

impl Model {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(ModelInner {
                observation_waits: false,
                engage_send: None,
                wait_results: Vec::new(),
                shutting_down: false,
                close_turns: true,
                hold_after_send: false,
                prompts: Vec::new(),
                plan: Plan {
                    send: Some("收到，已回复"),
                    hold: false,
                },
                fault: Fault::None,
                released: false,
                sends: Vec::new(),
            }),
        })
    }

    fn set_plan(&self, plan: Plan) {
        let mut inner = lock(&self.inner);
        inner.plan = plan;
        inner.released = false;
    }

    fn set_fault(&self, fault: Fault) {
        lock(&self.inner).fault = fault;
    }

    fn release(&self) {
        lock(&self.inner).released = true;
    }

    fn applied(&self) -> Vec<PromptRec> {
        lock(&self.inner)
            .prompts
            .iter()
            .filter(|p| p.applied)
            .cloned()
            .collect()
    }

    fn received(&self) -> usize {
        lock(&self.inner).prompts.len()
    }

    fn sends(&self) -> Vec<(u16, Value)> {
        lock(&self.inner).sends.clone()
    }
}

fn prompt_key(prompt: &str) -> Option<&str> {
    prompt
        .split_once("【唤醒】")
        .and_then(|(_, rest)| rest.lines().next())
        .or_else(|| {
            prompt
                .split_once("【主动机会】")
                .and_then(|(_, rest)| rest.lines().next())
        })
        .or_else(|| {
            prompt
                .split_once("【引导唤醒】已接入 QQ 对话：")
                .and_then(|(_, rest)| rest.lines().next())
                .map(|line| line.trim_end_matches('。'))
        })
        .map(str::trim)
}

fn relay_send(console_port: u16, prompt: &str, text: &str) -> Option<(u16, Value)> {
    let key = prompt_key(prompt)?;
    let token = prompt
        .lines()
        .find_map(|line| line.strip_prefix("【会话令牌】"))
        .and_then(|line| {
            line.split_once('（')
                .map(|(token, _)| token.trim().to_string())
        })
        .filter(|t| !t.is_empty())?;
    http_call(
        console_port,
        "POST",
        "/api/socialV2/send-message",
        &[
            ("x-console-token", CONSOLE_TOKEN),
            ("x-agent-token", &token),
        ],
        Some(&json!({"key": key, "messages": [text]})),
    )
}

fn write_sse_headers(stream: &mut TcpStream) -> bool {
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        )
        .is_ok()
}

fn write_sse_text_body(stream: &mut TcpStream, text: &str) {
    let chunk = json!({
        "id": "fake-recovery-1",
        "object": "chat.completion.chunk",
        "model": "ticket10-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-recovery-1",
        "object": "chat.completion.chunk",
        "model": "ticket10-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    let _ =
        stream.write_all(format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n").as_bytes());
}

fn write_sse_tool_body(stream: &mut TcpStream, id: &str, name: &str, args: Value) {
    let first = json!({
        "id": "fake-recovery-1",
        "object": "chat.completion.chunk",
        "model": "ticket10-model",
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": args.to_string()}
        }]}, "finish_reason": Value::Null}]
    });
    let done = json!({
        "id": "fake-recovery-1",
        "object": "chat.completion.chunk",
        "model": "ticket10-model",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    });
    let _ =
        stream.write_all(format!("data: {first}\n\ndata: {done}\n\ndata: [DONE]\n\n").as_bytes());
}

fn hold_until_release(
    world: &Arc<Model>,
    stream: &mut TcpStream,
    control: &ListenerControl,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline && !control.is_stopped() {
        {
            let inner = lock(&world.inner);
            if inner.shutting_down || inner.released {
                return !inner.shutting_down;
            }
        }
        if stream.write_all(b": keepalive\n\n").is_err() {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

fn model_connection(world: Arc<Model>, mut stream: TcpStream, connection: &AcceptedSocket) {
    let Some(request) = read_request(&mut stream, &connection.control) else {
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
    let user_prompt = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("")
        .to_string();

    if last_role == "tool" {
        let last_msg = messages.last().unwrap();
        let call_id = last_msg["tool_call_id"].as_str().unwrap_or("");
        let content_str = last_msg["content"].as_str().unwrap_or("");
        let raw_parsed: Value = serde_json::from_str(content_str).unwrap_or(Value::Null);
        let parsed: Value = raw_parsed
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| raw_parsed.clone());
        let explicit_ok =
            raw_parsed["isError"] != true && parsed.get("error").is_none() && parsed["ok"] == true;
        let is_err = raw_parsed["isError"] == true
            || parsed.get("error").is_some()
            || parsed["ok"] == false
            || (!explicit_ok
                && (content_str.contains("revoked")
                    || content_str.contains("authority")
                    || content_str.contains("rejected")
                    || content_str.contains("refused")
                    || content_str.contains("未发送")
                    || content_str.contains("403")
                    || content_str.contains("500")));

        if call_id == "engage-send" {
            let status = if is_err { 500 } else { 200 };
            lock(&world.inner).sends.push((status, parsed));
            if write_sse_headers(&mut stream) {
                write_sse_tool_body(
                    &mut stream,
                    "obs-wait",
                    "qq_wait_for_messages",
                    json!({"key": GROUP_KEY, "token": "", "timeoutMs": 120000}),
                );
            }
            return;
        }
        if call_id == "obs-wait" {
            let status = if parsed["status"] == 403
                || (!explicit_ok
                    && (content_str.contains("403")
                        || content_str.contains("authority")
                        || content_str.contains("revoked")))
            {
                403
            } else if is_err {
                500
            } else {
                200
            };
            let end = status != 200 || parsed["nextAction"] == "end_turn";
            lock(&world.inner).wait_results.push((status, parsed));
            if write_sse_headers(&mut stream) {
                if end {
                    write_sse_text_body(&mut stream, "synthetic turn complete");
                } else {
                    write_sse_tool_body(
                        &mut stream,
                        "obs-wait",
                        "qq_wait_for_messages",
                        json!({"key": GROUP_KEY, "token": "", "timeoutMs": 120000}),
                    );
                }
            }
            return;
        }
        if call_id == "plan-send" {
            let status = if is_err { 500 } else { 200 };
            let (hold_after, close_turns) = {
                let mut inner = lock(&world.inner);
                inner.sends.push((status, parsed));
                (inner.hold_after_send, inner.close_turns)
            };
            if hold_after {
                if write_sse_headers(&mut stream)
                    && hold_until_release(&world, &mut stream, &connection.control)
                {
                    write_sse_text_body(&mut stream, "synthetic turn complete");
                }
                return;
            }
            if write_sse_headers(&mut stream) {
                if close_turns {
                    let key = prompt_key(&user_prompt).unwrap_or(GROUP_KEY);
                    write_sse_tool_body(
                        &mut stream,
                        "close-mark",
                        "qq_mark_read",
                        json!({"key": key, "token": "", "throughSeq": 0}),
                    );
                } else {
                    write_sse_text_body(&mut stream, "synthetic turn complete");
                }
            }
            return;
        }
        if call_id == "close-mark" {
            if parsed.get("preSleepWaitRemainingMs").is_some() {
                if write_sse_headers(&mut stream) {
                    let key = prompt_key(&user_prompt).unwrap_or(GROUP_KEY);
                    write_sse_tool_body(
                        &mut stream,
                        "close-wake",
                        "qq_set_wake_config",
                        json!({"key": key, "token": "", "config": {"mode": "active"}}),
                    );
                }
                return;
            }
            if write_sse_headers(&mut stream) {
                write_sse_text_body(&mut stream, "synthetic turn complete");
            }
            return;
        }
        if call_id == "close-wake" {
            if write_sse_headers(&mut stream) {
                write_sse_text_body(&mut stream, "synthetic turn complete");
            }
            return;
        }
        if write_sse_headers(&mut stream) {
            write_sse_text_body(&mut stream, "synthetic turn complete");
        }
        return;
    }

    let (fault, plan, obs, engage, _close_turns, hold_after) = {
        let mut inner = lock(&world.inner);
        let applied = inner.fault == Fault::None;
        inner.prompts.push(PromptRec {
            text: user_prompt.clone(),
            applied,
        });
        (
            inner.fault,
            inner.plan.clone(),
            inner.observation_waits,
            inner.engage_send,
            inner.close_turns,
            inner.hold_after_send,
        )
    };

    match fault {
        Fault::HangWithoutApply => {
            while !connection.control.is_stopped() && !lock(&world.inner).shutting_down {
                thread::sleep(Duration::from_millis(50));
            }
            return;
        }
        Fault::None => {}
    }

    if !write_sse_headers(&mut stream) {
        return;
    }
    if obs {
        if let Some(text) = engage {
            write_sse_tool_body(
                &mut stream,
                "engage-send",
                "qq_send_message",
                json!({"key": GROUP_KEY, "token": "", "messages": [text]}),
            );
        } else {
            write_sse_tool_body(
                &mut stream,
                "obs-wait",
                "qq_wait_for_messages",
                json!({"key": GROUP_KEY, "token": "", "timeoutMs": 120000}),
            );
        }
        return;
    }
    if plan.hold && !hold_after && !hold_until_release(&world, &mut stream, &connection.control) {
        return;
    }
    let (plan, close_turns) = {
        let inner = lock(&world.inner);
        (inner.plan.clone(), inner.close_turns)
    };
    let key = prompt_key(&user_prompt).unwrap_or(GROUP_KEY);
    if let Some(text) = plan.send {
        write_sse_tool_body(
            &mut stream,
            "plan-send",
            "qq_send_message",
            json!({"key": key, "token": "", "messages": [text]}),
        );
    } else if close_turns {
        write_sse_tool_body(
            &mut stream,
            "close-mark",
            "qq_mark_read",
            json!({"key": key, "token": "", "throughSeq": 0}),
        );
    } else {
        write_sse_text_body(&mut stream, "synthetic turn complete");
    }
}

// ───────────────────────── owned fake listeners ─────────────────────────

#[derive(Default)]
struct ListenerState {
    stopped: bool,
    next_connection: usize,
    sockets: HashMap<usize, TcpStream>,
}

#[derive(Default)]
struct ListenerControl {
    state: Mutex<ListenerState>,
    stopped: Condvar,
}

impl ListenerControl {
    fn stop(&self) {
        let mut state = lock(&self.state);
        state.stopped = true;
        for stream in state.sockets.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.stopped.notify_all();
    }

    fn is_stopped(&self) -> bool {
        lock(&self.state).stopped
    }

    fn wait_for_stop(&self, timeout: Duration) -> bool {
        let (state, _) = self
            .stopped
            .wait_timeout_while(lock(&self.state), timeout, |state| !state.stopped)
            .unwrap_or_else(|poison| poison.into_inner());
        state.stopped
    }

    fn register(self: &Arc<Self>, stream: &TcpStream) -> Option<AcceptedSocket> {
        let mut state = lock(&self.state);
        if state.stopped {
            return None;
        }
        let interrupt = stream.try_clone().expect("clone fake listener socket");
        state.next_connection += 1;
        let id = state.next_connection;
        state.sockets.insert(id, interrupt);
        Some(AcceptedSocket {
            control: self.clone(),
            id,
        })
    }
}

struct AcceptedSocket {
    control: Arc<ListenerControl>,
    id: usize,
}

impl Drop for AcceptedSocket {
    fn drop(&mut self) {
        lock(&self.control.state).sockets.remove(&self.id);
    }
}

#[derive(Default)]
struct FakeListeners {
    control: Arc<ListenerControl>,
    accept_loops: Vec<thread::JoinHandle<()>>,
    addresses: Vec<SocketAddr>,
}

impl FakeListeners {
    fn start(
        &mut self,
        listener: TcpListener,
        concurrent: bool,
        handle: impl Fn(TcpStream, &AcceptedSocket) + Send + Sync + 'static,
    ) {
        listener
            .set_nonblocking(true)
            .expect("set fake listener nonblocking");
        self.addresses
            .push(listener.local_addr().expect("fake listener address"));
        let control = self.control.clone();
        let handle = Arc::new(handle);
        self.accept_loops.push(thread::spawn(move || {
            let mut connections: Vec<thread::JoinHandle<()>> = Vec::new();
            while !control.is_stopped() {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Accepted sockets use blocking I/O, including on Windows.
                        stream
                            .set_nonblocking(false)
                            .expect("set fake socket blocking");
                        let Some(registration) = control.register(&stream) else {
                            break;
                        };
                        if concurrent {
                            connections.retain(|worker| !worker.is_finished());
                            let handle = handle.clone();
                            connections.push(thread::spawn(move || handle(stream, &registration)));
                        } else {
                            handle(stream, &registration);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        control.wait_for_stop(Duration::from_millis(5));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => panic!("fake listener accept: {error}"),
                }
            }
            drop(listener);
            for worker in connections {
                let _ = worker.join();
            }
        }));
    }

    fn join(&mut self) {
        for worker in self.accept_loops.drain(..) {
            let _ = worker.join();
        }
    }
}

// ───────────────────────── fake OneBot (HTTP + WebSocket gateway) ─────────────────────────

#[derive(Default)]
struct Gateway {
    reject_send: bool,
    requests: Vec<(String, Value)>,
    sends: Vec<Value>,
    paths: Vec<String>,
    /// Accept a send request and close without answering (the receipt is lost).
    drop_send_reply: bool,
    hold_send_reply: bool,
    next_message_id: i64,
    scripts: Vec<Vec<Step>>,
    frames: Vec<Value>,
}

#[derive(Clone)]
enum Step {
    Mention { message_id: i64, text: &'static str },
    Frame(Value),
    Wait(u64),
    WaitForTurnStart(Arc<Model>),
    WaitForSends(usize),
    WaitForConfirmation(Arc<AtomicBool>),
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

fn gateway_connection(stream: TcpStream, gateway: &Mutex<Gateway>, control: &ListenerControl) {
    let Some(mut socket) = accept_ws(stream, control) else {
        return;
    };
    let script = {
        let mut g = lock(gateway);
        if g.scripts.is_empty() {
            Vec::new()
        } else {
            g.scripts.remove(0)
        }
    };
    for step in script {
        if control.is_stopped() {
            return;
        }
        match step {
            Step::Frame(value) => {
                if socket.send(Message::Text(value.to_string())).is_err() {
                    break;
                }
            }
            Step::Mention { message_id, text } => {
                if socket
                    .send(Message::Text(mention_event(message_id, text).to_string()))
                    .is_err()
                {
                    break;
                }
            }
            Step::Wait(ms) => {
                control.wait_for_stop(Duration::from_millis(ms));
            }
            Step::WaitForSends(count) => {
                assert!(
                    wait_for(LONG, || control.is_stopped()
                        || lock(gateway).sends.len() >= count),
                    "script did not observe {count} gateway sends"
                );
            }
            Step::WaitForConfirmation(confirmed) => {
                assert!(
                    wait_for(LONG, || control.is_stopped()
                        || confirmed.load(Ordering::Acquire)),
                    "script did not observe a confirmed send"
                );
            }
            Step::WaitForTurnStart(model) => {
                assert!(
                    wait_for(LONG, || control.is_stopped() || !model.applied().is_empty()),
                    "script did not observe a running model turn"
                );
            }
        }
    }
    // hold the connection open until the bridge goes away
    let _ = socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(200)));
    let end = Instant::now() + Duration::from_secs(300);
    while !control.is_stopped() && Instant::now() < end {
        for frame in std::mem::take(&mut lock(gateway).frames) {
            if socket.send(Message::Text(frame.to_string())).is_err() {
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

fn onebot_connection(mut stream: TcpStream, gateway: &Mutex<Gateway>, control: &ListenerControl) {
    let Some(request) = read_request(&mut stream, control) else {
        return;
    };
    let path = request
        .request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let mut hold_before_drop = false;
    let reply = {
        let mut g = lock(gateway);
        g.paths.push(path.clone());
        g.requests.push((path.clone(), body.clone()));
        match path.as_str() {
            "/get_msg" => Some(
                json!({"status":"ok","retcode":0,"data":{"group_id":GROUP_ID,"sender":{"user_id":SELF_ID.to_string()}}}),
            ),
            "/send_group_msg" | "/send_private_msg" | "/send_msg" => {
                if g.reject_send {
                    respond(
                        &mut stream,
                        200,
                        &json!({"status":"failed","retcode":1404,"wording":"synthetic refusal"}),
                    );
                    return;
                }
                g.sends.push(body.clone());
                if g.drop_send_reply {
                    hold_before_drop = g.hold_send_reply;
                    None
                } else {
                    g.next_message_id += 1;
                    Some(
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 880000 + g.next_message_id}}),
                    )
                }
            }
            "/get_group_msg_history" => {
                Some(json!({"status": "ok", "retcode": 0, "data": {"messages": []}}))
            }
            _ => Some(
                json!({"status": "ok", "retcode": 0, "data": {"card": "", "nickname": "tester", "user_id": SELF_ID}}),
            ),
        }
    };
    let Some(reply) = reply else {
        if hold_before_drop {
            while !control.is_stopped() && lock(gateway).hold_send_reply {
                thread::sleep(Duration::from_millis(20));
            }
        }
        return; // close without a reply
    };
    respond(&mut stream, 200, &reply);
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

struct Rig {
    epoch: Option<i64>,
    clock_advance_file: Option<PathBuf>,
    root: PathBuf,
    console_port: u16,
    model: Arc<Model>,
    gateway: Arc<Mutex<Gateway>>,
    console: Option<Child>,
    candidate: Option<Child>,
    listeners: FakeListeners,
}

impl Drop for Rig {
    fn drop(&mut self) {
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
            eprintln!(
                "---- turn ledger ----\n{:?}",
                read_sqlite_ledger(&self.root)
            );
        }
        lock(&self.model.inner).shutting_down = true;
        self.listeners.control.stop();
        if let Some(mut c) = self.candidate.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(mut console) = self.console.take() {
            let _ = console.kill();
            let _ = console.wait();
        }
        self.listeners.join();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn new(name: &str) -> Self {
        Self::configured(name, None, |_| {})
    }

    fn configured(name: &str, epoch: Option<i64>, configure: impl FnOnce(&mut Value)) -> Self {
        Self::new_with_console_hook(name, epoch, configure, |_| {})
    }

    // The hook runs in the reservation-to-child-bind interval, only in this fixture.
    fn new_with_console_hook(
        name: &str,
        epoch: Option<i64>,
        configure: impl FnOnce(&mut Value),
        mut after_release: impl FnMut(u16),
    ) -> Self {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-ticket10-{name}-{}-{}",
            std::process::id(),
            now_ms()
        )));
        let console_reservation = console_fixture::reserve_port();
        let console_port = console_reservation
            .local_addr()
            .expect("console addr")
            .port();
        let model = Model::new();
        let gateway = Arc::new(Mutex::new(Gateway::default()));
        let mut rig = Self {
            root,
            console_port,
            model: model.clone(),
            gateway: gateway.clone(),
            console: None,
            candidate: None,
            epoch,
            clock_advance_file: None,
            listeners: FakeListeners::default(),
        };
        let root = &rig.root;
        for dir in ["config", "data/logs", "resources", "ambient"] {
            fs::create_dir_all(root.join(dir)).expect("create runtime dir");
        }

        let model_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind model");
        let model_url = format!(
            "http://127.0.0.1:{}",
            model_listener.local_addr().unwrap().port()
        );
        let ob_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind onebot");
        let ob_url = format!(
            "http://127.0.0.1:{}",
            ob_listener.local_addr().unwrap().port()
        );
        let ws_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ws");
        let ws_url = format!(
            "ws://127.0.0.1:{}",
            ws_listener.local_addr().unwrap().port()
        );
        // Console startup imports registered settings. Apply the fixture's initial
        // configuration before either process can store it.
        let mut config = json!({
            "consoleToken": CONSOLE_TOKEN, "ownerQQ": 8808,
            "allow": {"groups": [GROUP_ID], "private": []},
            "snowluma": {"accessToken": ONEBOT_TOKEN, "httpUrl": ob_url, "wsUrl": ws_url},
            "socialV2": {
                "wake": {"batchWindowMs": 1000, "maxWakePerMinute": 30, "maxWakePerHour": 100, "directedMaxWakePerMinute": 30, "directedMaxWakePerHour": 100},
                "social": {"skipProbability": 0.0},
                "tools": {"sendMessage": true, "getPrompt": true},
                "send": {"mergeMultiIntoOne": true, "maxMessageChars": 800, "maxSendPerMinute": 0, "maxSendPerHour": 0, "burstIntervalMinMs": 0, "maxGapMs": 0, "gapBaseMs": 0, "gapPerCharMs": 0},
                "recovery": {"waitSecs": 30}
            },
            "slang": {"enabled": false},
            "harness": {"model": "ticket10-model", "summaries": false, "fallbacks": []},
            "rollout": {"enabled": false, "rustGroups": []}
        });
        configure(&mut config);
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({"conversations": {GROUP_KEY: {
                "agentToken": SEED_TOKEN, "unread": [], "recentMessages": [], "bootstrapSent": true,
                "wakeConfig": {"mode": "active", "infinite": true,
                    "triggers": {"atMention": true, "nameMention": false, "question": false, "poke": false, "anyMessage": false, "probability": 0.0},
                    "batchWindowMs": 1000}
            }}})
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        fs::write(root.join("config/harness-api-key"), "ticket10-digest-key").unwrap();
        fs::write(
            root.join("dependencies.json"),
            json!({"model": model_url, "onebot": ob_url, "onebot_ws": ws_url}).to_string(),
        )
        .unwrap();
        rig.listeners
            .start(model_listener, true, move |stream, connection| {
                model_connection(model.clone(), stream, connection);
            });
        let onebot = gateway.clone();
        rig.listeners
            .start(ob_listener, true, move |stream, connection| {
                onebot_connection(stream, &onebot, &connection.control);
            });
        rig.listeners
            .start(ws_listener, false, move |stream, connection| {
                gateway_connection(stream, &gateway, &connection.control);
            });

        drop(console_reservation);
        after_release(console_port);
        rig.console = Some(spawn_console_at_epoch(root, console_port, epoch, None));
        rig.wait_for_console_with_hook(Duration::from_secs(20), &mut after_release);
        rig
    }

    fn start_candidate(&mut self, script: Vec<Step>) {
        self.start_candidate_groups(script, GROUP_KEY);
    }

    fn start_candidate_groups(&mut self, script: Vec<Step>, groups: &str) {
        lock(&self.gateway).scripts.push(script);
        let log = |name: &str| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.join(name))
                .unwrap()
        };
        let ambient = self.root.join("ambient");
        let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
        if let Some(epoch) = self.epoch {
            command.env("HER_PARITY_EPOCH_MS", epoch.to_string());
        }
        command.env_remove("HER_PARITY_ADVANCE_FILE");
        if let Some(path) = &self.clock_advance_file {
            command.env("HER_PARITY_ADVANCE_FILE", path);
        }
        command
            .arg("--runtime-root")
            .arg(&self.root)
            .arg("--live")
            .arg("--live-groups")
            .arg(groups)
            .arg("--console-port")
            .arg(self.console_port.to_string())
            .env_remove("HER_RUNTIME_ROOT")
            .env("HOME", &ambient)
            .env("USERPROFILE", &ambient)
            .env("APPDATA", ambient.join("Roaming"))
            .env("LOCALAPPDATA", ambient.join("Local"))
            .stdout(Stdio::from(log("candidate-out.log")))
            .stderr(Stdio::from(log("candidate-err.log")));
        hide_window(&mut command);
        self.candidate = Some(command.spawn().expect("spawn candidate"));
    }

    fn reset_model(&self) {
        let (status, result) = self.console(
            "POST",
            "/api/settings/reset",
            Some(&json!({"setting":"harness.model"})),
        );
        assert_eq!(status, 200, "{result}");
    }

    fn set_setting(&self, setting: &str, value: Value) {
        let (status, result) = self.console(
            "POST",
            "/api/settings/set",
            Some(&json!({"setting":setting,"value":value})),
        );
        assert_eq!(status, 200, "{result}");
    }

    fn kill_candidate(&mut self) {
        if let Some(mut c) = self.candidate.take() {
            c.kill().expect("hard-kill candidate");
            let _ = c.wait();
        }
    }

    fn restart(&mut self, script: Vec<Step>) {
        self.kill_candidate();
        self.start_candidate(script);
    }

    fn restart_console_at_epoch(&mut self) {
        self.kill_candidate();
        let console = self.console.as_mut().expect("owned console");
        console.kill().unwrap();
        console.wait().unwrap();
        *console = spawn_console_at_epoch(
            &self.root,
            self.console_port,
            self.epoch,
            self.clock_advance_file.as_deref(),
        );
        self.wait_for_console(LONG);
    }

    fn wait_for_console(&mut self, timeout: Duration) {
        self.wait_for_console_with_hook(timeout, &mut |_| {});
    }

    fn wait_for_console_with_hook(
        &mut self,
        timeout: Duration,
        after_release: &mut impl FnMut(u16),
    ) {
        console_fixture::wait_for_console(
            self.console.as_mut().expect("owned console"),
            &mut self.console_port,
            &self.root,
            CONSOLE_TOKEN,
            timeout,
            |port| {
                after_release(port);
                spawn_console_at_epoch(
                    &self.root,
                    port,
                    self.epoch,
                    self.clock_advance_file.as_deref(),
                )
            },
        );
    }

    fn console(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        http_call(
            self.console_port,
            method,
            path,
            &[("x-console-token", CONSOLE_TOKEN)],
            body,
        )
        .unwrap_or((0, Value::Null))
    }

    fn turns(&self) -> Vec<Value> {
        self.console("GET", "/api/turns", None).1["turns"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn view(&self) -> Value {
        self.console("GET", "/api/turns", None).1
    }

    fn turn_state(&self, index: usize) -> String {
        self.turns()
            .get(index)
            .and_then(|t| t["state"].as_str())
            .unwrap_or("")
            .to_string()
    }

    fn inbound(&self) -> Value {
        self.console("GET", "/api/inbound/gaps", None).1
    }

    fn onebot_sends(&self) -> Vec<Value> {
        lock(&self.gateway)
            .sends
            .iter()
            .filter(|body| body["group_id"] == GROUP_ID)
            .cloned()
            .collect()
    }

    fn agent_token(&self) -> String {
        let state: Value =
            serde_json::from_slice(&fs::read(self.root.join("data/social-v2.json")).unwrap())
                .unwrap();
        state["conversations"][GROUP_KEY]["agentToken"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }
}

fn spawn_console_at_epoch(
    root: &Path,
    port: u16,
    epoch: Option<i64>,
    advance_file: Option<&Path>,
) -> Child {
    let ambient = root.join("ambient");
    let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
    if let Some(epoch) = epoch {
        command.env("HER_PARITY_EPOCH_MS", epoch.to_string());
    }
    command.env_remove("HER_PARITY_ADVANCE_FILE");
    if let Some(path) = advance_file {
        command.env("HER_PARITY_ADVANCE_FILE", path);
    }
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

fn mention(id: i64, text: &'static str) -> Vec<Step> {
    vec![
        Step::Wait(500),
        Step::Mention {
            message_id: id,
            text,
        },
    ]
}

const LONG: Duration = Duration::from_secs(45);

#[test]
fn fixture_drop_joins_all_listeners_with_silent_peers() {
    let rig = Rig::new("listener-shutdown");
    let addresses = rig.listeners.addresses.clone();
    assert_eq!(addresses.len(), 3);
    let peers: Vec<_> = addresses
        .iter()
        .map(|address| TcpStream::connect_timeout(address, Duration::from_secs(2)).unwrap())
        .collect();
    assert!(
        wait_for(Duration::from_secs(5), || {
            lock(&rig.listeners.control.state).sockets.len() == peers.len()
        }),
        "all fake listeners must accept their silent peer before drop"
    );

    let (done, dropped) = std::sync::mpsc::channel();
    let dropper = thread::spawn(move || {
        drop(rig);
        let _ = done.send(());
    });
    dropped
        .recv_timeout(Duration::from_secs(5))
        .expect("Rig drop did not join all fake listeners with connected silent peers");
    dropper.join().unwrap();
    for address in addresses {
        let err = TcpStream::connect_timeout(&address, Duration::from_secs(5))
            .expect_err("fake listener still accepts connections after Rig drop");
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
            ),
            "unexpected connect error after Rig drop: {err:?}"
        );
    }
    drop(peers);
}

#[test]
fn fixture_console_retries_port_taken_after_reservation_release() {
    let mut collision = None;
    let mut attempts = Vec::new();
    let mut rig = Rig::new_with_console_hook(
        "console-bind-collision",
        None,
        |_| {},
        |port| {
            attempts.push(port);
            if collision.is_none() {
                // Synchronously take the released reservation before Command::spawn can bind.
                collision = Some(
                    TcpListener::bind(("127.0.0.1", port)).expect("occupy released console port"),
                );
            }
        },
    );
    assert_eq!(
        attempts.len(),
        2,
        "one forced collision must cause one retry"
    );
    assert_ne!(
        rig.console_port,
        collision.as_ref().unwrap().local_addr().unwrap().port()
    );
    let (status, health) = rig.console("GET", "/api/health", None);
    assert_eq!(status, 200);
    assert_eq!(health["ok"], true);
    assert_eq!(health["pid"], rig.console.as_ref().unwrap().id());
    assert_eq!(health["port"], rig.console_port);
    // Fake DSH tools must follow the replacement port too.
    rig.start_candidate(mention(142001, "wake after console bind collision"));
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    assert_eq!(rig.onebot_sends().len(), 1);
}

#[test]
fn scheduling_unclosed_wake_gets_one_reminder_then_resets_its_counter() {
    let mut rig = Rig::new("unclosed-wake");
    lock(&rig.model.inner).close_turns = false;
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(mention(16104, "wake without closing tool"));
    assert!(
        wait_for(Duration::from_secs(8), || rig.model.applied().len() == 2),
        "an unclosed wake never received its closing reminder"
    );
    assert!(wait_for(LONG, || rig.turn_state(1) == "completed"));
    assert!(
        wait_for(Duration::from_secs(2), || {
            let state: Value =
                serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
                    .unwrap();
            state["conversations"][GROUP_KEY]["wakeConfig"]["wakeCount"] == 0
        }),
        "scheduler did not reset the completed unclosed wake"
    );
    assert!(rig.model.applied()[1]
        .text
        .contains("【提醒】本轮对话还没执行收尾动作"));
    assert!(
        !rig.model.applied()[1].text.contains("【本次消息快照】"),
        "JS reminders do not offer a wake snapshot"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(
        state["conversations"][GROUP_KEY]["wakeConfig"]["wakeCount"],
        0
    );
    assert_eq!(
        state["conversations"][GROUP_KEY]["directedWakeTimes"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "a reminder is not another wake"
    );
    assert!(
        state["conversations"][GROUP_KEY]
            .get("wakeTimes")
            .and_then(|v| v.as_array())
            .is_none_or(|a| a.is_empty()),
        "directed wake must not consume opportunistic wakeTimes"
    );
    thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.model.applied().len(), 2, "reminders must be bounded");
}

#[test]
fn scheduling_wake_snapshot_grants_only_offered_receipts_in_the_console_process() {
    let mut rig = Rig::configured("wake-receipts", None, |cfg| {
        cfg["socialV2"]["context"] = json!({"wakeMessageLimit":1})
    });
    rig.model.set_plan(Plan {
        send: None,
        hold: true,
    });
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Mention {
            message_id: 16103,
            text: "offered in wake snapshot",
        },
        Step::Wait(100),
        Step::Mention {
            message_id: 16105,
            text: "outside the snapshot budget",
        },
    ]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    assert!(
        wait_for(LONG, || {
            let state: Value = serde_json::from_slice(
                &fs::read(rig.root.join("data/social-v2.json")).unwrap_or_default(),
            )
            .unwrap_or(Value::Null);
            state["conversations"][GROUP_KEY]["recentMessages"]
                .as_array()
                .is_some_and(|messages| {
                    messages
                        .iter()
                        .any(|message| message["messageId"] == "16105")
                })
        }),
        "the second message never reached persisted ingress state"
    );
    let response = rig.console(
        "POST",
        "/api/socialV2/wake-config",
        Some(&json!({"key":GROUP_KEY,"config":{"mode":"active"}})),
    );
    assert_eq!(response.0, 200, "{response:?}");
    assert_eq!(
        response.1["readThroughSeq"], 1,
        "wake snapshot was delivered but its process receipts never reached the console"
    );
    assert_eq!(response.1["markedCount"], 0);
    assert_eq!(response.1["unreadCount"], 2);
    assert!(rig.model.applied()[0].text.contains("【本次消息快照】"));
    let disk = fs::read_to_string(rig.root.join("data/social-v2.json")).unwrap();
    assert!(
        !disk.contains("modelSeenSeqs"),
        "prompt receipts must not survive a process restart"
    );
}

#[test]
fn scheduling_first_typing_budget_subtracts_time_already_spent_in_the_turn() {
    let mut rig = Rig::configured(
        "filled-typing",
        None,
        |c| c["socialV2"]["send"] = json!({"firstGapEnabled":true,"fillTypingBudget":true,"firstGapBaseMs":3000,"firstGapPerCharMs":10,"maxGapMs":4000,"burstIntervalMinMs":100,"duplicateWindowMs":0}),
    );
    rig.model.set_plan(Plan {
        send: Some("filled budget"),
        hold: true,
    });
    rig.start_candidate(mention(16908, "model has already spent time"));
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    let mut started_at = None;
    assert!(
        wait_for(LONG, || {
            started_at = read_sqlite_ledger(&rig.root)
                .into_iter()
                .filter(|record| record["k"] == "started")
                .filter_map(|record| record["t"].as_i64())
                .max();
            started_at.is_some()
        }),
        "the held turn never published its durable start"
    );
    let started_at = started_at.unwrap();
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    let incoming_at = state["conversations"][GROUP_KEY]["lastIncomingAt"]
        .as_i64()
        .unwrap();
    // Thinking fills the entire jittered typing budget, independently of the urgent quiet hold.
    assert!(
        wait_for(LONG, || now_ms() >= started_at + 4000
            && now_ms() >= incoming_at + 6000),
        "the held turn did not reach both timing deadlines"
    );
    assert!(
        rig.onebot_sends().is_empty(),
        "a held DSH turn must not send before release"
    );
    let released = Instant::now();
    rig.model.release();
    assert!(
        wait_for(Duration::from_millis(1500), || rig.onebot_sends().len()
            == 1),
        "typing budget was charged again after four seconds of model time"
    );
    assert!(released.elapsed() < Duration::from_millis(1500));
}

#[test]
fn scheduling_refused_dispatch_restores_finite_sleep_and_retries_without_ingress() {
    let mut rig = Rig::new("refused-dispatch");
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["infinite"] = json!(false);
    state["conversations"][GROUP_KEY]["wakeConfig"]["sleepUntil"] =
        json!("2020-01-01T00:00:00.000Z");
    fs::write(&path, state.to_string()).unwrap();
    rig.reset_model();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![]);
    assert!(wait_for(Duration::from_secs(5), || rig.turn_state(0) == "failed"));
    assert!(
        wait_for(Duration::from_secs(2), || serde_json::from_slice::<Value>(
            &fs::read(&path).unwrap()
        )
        .unwrap()["conversations"][GROUP_KEY]["wakeConfig"]["sleepUntil"]
            == "2020-01-01T00:00:00.000Z"),
        "refused delivery consumed the finite deadline"
    );
    assert!(rig.model.applied().is_empty());
    rig.set_setting("harness.model", json!("ticket10-model"));
    assert!(
        wait_for(Duration::from_secs(9), || rig.model.applied().len() == 1),
        "dispatch lease prevented the safe retry"
    );
}

#[test]
fn scheduling_failed_send_does_not_advance_read_or_reply_state() {
    let mut rig = Rig::configured("send-refused", None, |c| {
        c["socialV2"]["autoReplyCheckMs"] = json!(1000);
        c["socialV2"]["send"]["firstGapEnabled"] = json!(false);
    });
    lock(&rig.gateway).reject_send = true;
    rig.model.set_plan(Plan {
        send: Some("refused text"),
        hold: false,
    });
    rig.start_candidate(mention(16907, "send will fail"));
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    assert_eq!(rig.model.sends()[0].0, 500);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(rig.model.applied().len(), 1);
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(
        state["conversations"][GROUP_KEY]["lastAiReplyAt"]
            .as_i64()
            .unwrap_or(0),
        0
    );
    assert_eq!(
        state["conversations"][GROUP_KEY]["lastReadThroughSeq"]
            .as_i64()
            .unwrap_or(0),
        0
    );
    assert_eq!(
        state["conversations"][GROUP_KEY]["unread"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(rig.onebot_sends().is_empty());
}

#[test]
fn scheduling_explicit_read_mark_consumes_busy_work_without_replaying_it() {
    let mut rig = Rig::new("read-busy");
    rig.model.set_plan(Plan {
        send: None,
        hold: true,
    });
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Mention {
            message_id: 16905,
            text: "first",
        },
        Step::Wait(2500),
        Step::Mention {
            message_id: 16906,
            text: "busy but handled",
        },
    ]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    assert!(wait_for(
        Duration::from_secs(5),
        || serde_json::from_slice::<Value>(
            &fs::read(rig.root.join("data/social-v2.json")).unwrap()
        )
        .unwrap()["conversations"][GROUP_KEY]["lastUnreadSeq"]
            == 2
    ));
    // A console cursor is not model-delivery evidence: the fake model first reads the messages.
    let token = rig.agent_token();
    let (status, packet) = http_call(
        rig.console_port,
        "GET",
        &format!("/api/socialV2/unread?key={GROUP_KEY}"),
        &[
            ("x-console-token", CONSOLE_TOKEN),
            ("x-agent-token", &token),
        ],
        None,
    )
    .unwrap();
    assert_eq!(status, 200, "{packet}");
    assert!(
        packet["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["seq"] == 2),
        "{packet}"
    );
    let marked = rig.console(
        "POST",
        "/api/socialV2/mark-read",
        Some(&json!({"key":GROUP_KEY,"throughSeq":2})),
    );
    assert_eq!(marked.0, 200, "{marked:?}");
    assert_eq!(marked.1["markedCount"], 2);
    rig.model.release();
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(rig.model.applied().len(), 1);
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(state["conversations"][GROUP_KEY]["lastReadThroughSeq"], 2);
    assert!(state["conversations"][GROUP_KEY]["unread"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn scheduling_console_wake_setting_changes_next_message_and_delivered_prompt() {
    let mut rig = Rig::new("console-wake");
    let mut first = mention_event(16903, "first quiet message");
    first["message"] = json!([{"type":"text","data":{"text":"first quiet message"}}]);
    let mut second = first.clone();
    second["message_id"] = json!(16904);
    second["message"] = json!([{"type":"text","data":{"text":"next active message"}}]);
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![Step::Frame(first)]);
    assert!(wait_for(LONG, || read_locked_or_default(
        &rig.root.join("data/social-v2.json")
    )
    .contains("first quiet message")));
    assert!(rig.model.applied().is_empty());
    let configured = rig.console(
        "POST",
        "/api/socialV2/wake-config",
        Some(&json!({"key":GROUP_KEY,"config":{"mode":"active","infinite":true}})),
    );
    assert_eq!(configured.0, 200, "{configured:?}");
    lock(&rig.gateway).frames.push(second);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    let prompt = &rig.model.applied()[0].text;
    assert!(prompt.contains("【当前唤醒】活跃，无限"));
    assert!(prompt.contains("任意消息"));
    assert!(prompt.contains("next active message"));
}

#[test]
fn scheduling_silent_turn_does_not_invent_a_send_or_reply_check() {
    let mut rig = Rig::configured("silent-outcome", None, |c| {
        c["socialV2"]["autoReplyCheckMs"] = json!(1000)
    });
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(mention(16902, "model chooses silence"));
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(
        rig.model.applied().len(),
        1,
        "model text created an unsolicited reply check"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(
        state["conversations"][GROUP_KEY]["lastAiReplyAt"]
            .as_i64()
            .unwrap_or(0),
        0
    );
    assert_eq!(
        state["conversations"][GROUP_KEY]["unread"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(rig.onebot_sends().is_empty());
}

#[test]
fn scheduling_signed_quote_with_string_sender_identity_wakes_actual_conversation() {
    let mut rig = Rig::new("signed-quote");
    let mut frame = mention_event(16901, "signed quote");
    frame["self_id"] = json!(SELF_ID.to_string());
    frame["group_id"] = json!(GROUP_ID.to_string());
    frame["user_id"] = json!("1001");
    frame["message"] = json!([{"type":"reply","data":{"id":-1234}},{"type":"text","data":{"text":"signed quote"}}]);
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![Step::Wait(500), Step::Frame(frame)]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    assert_eq!(
        lock(&rig.gateway)
            .requests
            .iter()
            .find(|(p, _)| p == "/get_msg")
            .unwrap()
            .1["message_id"],
        -1234
    );
}

#[test]
fn scheduling_timer_held_by_recovery_is_released_without_new_ingress() {
    let mut rig = Rig::new("timer-held");
    let db = open_v3_test_db(&rig.root);
    let t = now_ms();
    db.execute(
        "INSERT INTO turn_ledger_turns(id, begun_order, key, backend, epoch, epochs, inbound, begun_at, state, paused_at, pause_reason, last_pause_reason, pause_detail)
         VALUES('paused-before-wake', 1, ?1, 'dsh', 'old', '[\"old\"]', '[]', ?2, 'paused', ?2, 'test-unproven', 'test-unproven', 'synthetic paused recovery')",
        rusqlite::params![GROUP_KEY, t],
    )
    .unwrap();
    drop(db);
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["infinite"] = json!(false);
    state["conversations"][GROUP_KEY]["wakeConfig"]["sleepUntil"] =
        json!("2020-01-01T00:00:00.000Z");
    fs::write(path, state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![]);
    assert!(wait_for(LONG, || {
        read_locked_or_default(&rig.root.join("candidate-out.log"))
            .contains("turn ended: Held { blocking_turn: \"paused-before-wake\" }")
    }));
    assert!(rig.model.applied().is_empty());
    let resolved = rig.console(
        "POST",
        "/api/turns/resolve",
        Some(&json!({"turnId":"paused-before-wake","action":"abandon"})),
    );
    assert_eq!(resolved.0, 200, "{resolved:?}");
    assert!(
        wait_for(LONG, || rig.model.applied().len() == 1),
        "timer wake lost behind recovery dispatch lease"
    );
}

#[test]
fn scheduling_restart_keeps_rate_limit_and_console_config_changes_next_dispatch() {
    let mut rig = Rig::configured("rate-restart", None, |c| {
        c["socialV2"]["wake"]["directedMaxWakePerMinute"] = json!(1)
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["directedWakeTimes"] = json!([now_ms()]);
    fs::write(&path, state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(mention(16801, "rate limited after restart"));
    let decisions = rig.root.join("data/logs/rbridge-live.jsonl");
    assert!(
        wait_for(LONG, || read_locked_or_default(&decisions)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(
                |event| event["key"] == GROUP_KEY && event["reason"] == "atMention"
            )),
        "the mention must reach the wake scheduler before the cooldown is tested"
    );
    assert!(
        !wait_for(Duration::from_secs(4), || !rig.model.applied().is_empty()),
        "restart reset the persisted cooldown"
    );
    rig.set_setting("wake.directedMaxWakePerMinute", json!(0));
    assert!(
        wait_for(Duration::from_secs(4), || rig.model.applied().len() == 1),
        "new wake rate settings did not release the queued retry"
    );
}

#[test]
fn scheduling_elapsed_finite_wake_is_consumed_once_and_recorded() {
    let mut rig = Rig::new("finite-once");
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["infinite"] = json!(false);
    state["conversations"][GROUP_KEY]["wakeConfig"]["sleepUntil"] =
        json!("2020-01-01T00:00:00.000Z");
    fs::write(&path, state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![]);
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(
        rig.model.applied().len(),
        1,
        "expired deadline replayed at every turn end"
    );
    let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(state["conversations"][GROUP_KEY]["wakeConfig"]["sleepUntil"].is_null());
    assert_eq!(
        state["conversations"][GROUP_KEY]["lastWakeReason"],
        "timeout"
    );
    assert_eq!(
        state["conversations"][GROUP_KEY]["wakeConfig"]["wakeCount"],
        1
    );
}

#[test]
fn scheduling_paused_batch_is_not_dispatched_and_does_not_return_on_resume() {
    let mut rig = Rig::configured("pause-batch", None, |c| {
        c["socialV2"]["reply"] = json!({"wakeQuietMs":15_000})
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"]["anyMessage"] = json!(true);
    fs::write(&path, state.to_string()).unwrap();
    let mut incoming = mention_event(16701, "pause queued work");
    incoming["message"] = json!([{"type":"text","data":{"text":"pause queued work"}}]);
    rig.start_candidate(vec![Step::Frame(incoming)]);
    let log_path = rig.root.join("data/logs/rbridge-live.jsonl");
    assert!(wait_for(LONG, || {
        read_locked_or_default(&path).contains("pause queued work")
            && read_locked_or_default(&log_path).contains("\"anyMessage\"")
    }));
    let paused = rig.console(
        "POST",
        "/api/socialV2/activity",
        Some(&json!({"paused":true})),
    );
    assert_eq!(paused.0, 200, "{paused:?}");
    assert!(
        wait_for(LONG, || {
            read_locked_or_default(&log_path).contains("\"suspended\"")
        }),
        "hub did not invalidate armed batch on pause"
    );
    assert!(rig.model.applied().is_empty(), "paused timer reached DSH");
    assert_eq!(
        rig.console(
            "POST",
            "/api/socialV2/activity",
            Some(&json!({"paused":false}))
        )
        .0,
        200
    );
    thread::sleep(Duration::from_secs(2));
    assert!(
        rig.model.applied().is_empty(),
        "cancelled batch came back on resume"
    );
}

#[test]
fn scheduling_successful_tool_send_arms_reply_check_for_later_nontrigger_message() {
    let mut rig = Rig::configured("reply-check", None, |c| {
        c["socialV2"]["autoReplyCheckMs"] = json!(3000);
        c["socialV2"]["send"]["firstGapEnabled"] = json!(false);
    });
    let mut follow = mention_event(16601, "nontrigger follow up");
    follow["message"] = json!([{"type":"text","data":{"text":"nontrigger follow up"}}]);
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![Step::WaitForSends(1), Step::Frame(follow)]);
    assert!(wait_for(Duration::from_secs(5), || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("connected")));
    thread::sleep(Duration::from_millis(750)); // allow the initial driver synchronization before the tool call
    let send = relay_send(
        rig.console_port,
        &format!("【唤醒】{GROUP_KEY}\n【会话令牌】{SEED_TOKEN}（test）"),
        "sent first",
    )
    .unwrap();
    assert_eq!(send.0, 200, "{send:?}");
    assert_eq!(
        send.1["sent"], 1,
        "HTTP 200 must mean delivery, not reviseRequired: {send:?}"
    );
    assert_ne!(send.1["reviseRequired"], true, "{send:?}");
    assert_eq!(
        rig.onebot_sends().len(),
        1,
        "initial gateway delivery must precede the follow-up"
    );
    assert!(
        wait_for(Duration::from_secs(8), || rig.model.applied().len() == 1),
        "successful tool send never armed scheduleReplyCheckV2"
    );
    let wakes = read_locked(&rig.root.join("data/logs/rbridge-live-wakes.jsonl"));
    assert_eq!(
        serde_json::from_str::<Value>(wakes.lines().next().unwrap()).unwrap()["reason"],
        "replyCheck"
    );
    assert!(rig.model.applied()[0].text.contains("nontrigger follow up"));
}

#[test]
fn scheduling_busy_reply_check_is_suppressed_after_turn_answers_and_marks_read() {
    let mut rig = Rig::configured("busy-reply-check", None, |c| {
        c["socialV2"]["autoReplyCheckMs"] = json!(5000);
        c["socialV2"]["proactive"]["enabled"] = json!(false);
        c["socialV2"]["send"]["firstGapEnabled"] = json!(false);
    });
    rig.model.set_plan(Plan {
        send: Some("answered busy input"),
        hold: true,
    });
    let mut follow = mention_event(16603, "new nontrigger input during reply check");
    follow["message"] =
        json!([{"type":"text","data":{"text":"new nontrigger input during reply check"}}]);
    // Transport receipt alone can precede the outbound sequence commit.
    let confirmed = Arc::new(AtomicBool::new(false));
    rig.start_candidate(vec![
        Step::Frame(mention_event(16602, "start the busy turn")),
        Step::WaitForConfirmation(confirmed.clone()),
        Step::Frame(follow),
    ]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    let send = relay_send(
        rig.console_port,
        &format!("【唤醒】{GROUP_KEY}\n【会话令牌】{SEED_TOKEN}（test）"),
        "first successful send",
    )
    .unwrap();
    assert_eq!(send.0, 200, "{send:?}");
    assert_eq!(
        send.1["sent"], 1,
        "HTTP 200 must mean delivery, not reviseRequired: {send:?}"
    );
    assert_ne!(send.1["reviseRequired"], true, "{send:?}");
    assert_eq!(
        rig.onebot_sends().len(),
        1,
        "initial gateway delivery must precede the follow-up"
    );
    confirmed.store(true, Ordering::Release);
    // Inbound, confirmed reply, then inbound. Only the two inbound rows are unread.
    assert!(wait_for(LONG, || serde_json::from_slice::<Value>(
        &fs::read(rig.root.join("data/social-v2.json")).unwrap()
    )
    .unwrap()["conversations"][GROUP_KEY]["lastUnreadSeq"]
        == 3));
    thread::sleep(Duration::from_secs(6)); // the first send's check expires while DSH holds the turn
    assert_eq!(rig.model.applied().len(), 1);
    let marked = rig.console(
        "POST",
        "/api/socialV2/mark-read",
        Some(&json!({"key":GROUP_KEY,"throughSeq":3})),
    );
    assert_eq!(marked.0, 200, "{marked:?}");
    assert_eq!(marked.1["markedCount"], 2);
    rig.model.release();
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    thread::sleep(Duration::from_secs(7)); // cover both immediate replay and the rearmed check
    assert_eq!(
        rig.model.applied().len(),
        1,
        "a busy check must re-read the reply state instead of starting an extra turn"
    );
    assert_eq!(
        rig.onebot_sends().len(),
        2,
        "only the initial send and the actual answer are sent"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(state["conversations"][GROUP_KEY]["unread"], json!([]));
    assert_eq!(
        state["conversations"][GROUP_KEY]["wakeConfig"]["infinite"],
        true
    );
}

#[test]
fn scheduling_persisted_conversation_gets_proactive_opportunity_without_ingress() {
    // The console checks the bridge's absolute snapshot deadline. Both need the same daytime clock.
    let daytime_epoch = 1_793_001_600_000; // 2026-10-26 08:00 UTC
    let mut rig = Rig::configured("proactive", Some(daytime_epoch), |c| {
        c["socialV2"]["proactive"] = json!({"enabled":true,"checkIntervalMinMs":60000,"checkIntervalMaxMs":60000,"idleThresholdMs":1,"probability":1})
    });
    let mut state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "sender": "阿明", "userId": "1001", "text": "在吗", "isSelf": false, "time": daytime_epoch - 60_000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(vec![]);
    assert!(
        wait_for(Duration::from_secs(66), || rig.model.applied().len() == 1),
        "no proactive turn without ingress"
    );
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    let wakes: Vec<Value> = read_locked(&rig.root.join("data/logs/rbridge-live-wakes.jsonl"))
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(wakes[0]["reason"], "proactiveCheck");
}

#[test]
fn scheduling_mode_roundtrip_invalidates_batched_work_and_old_token() {
    let mut rig = Rig::configured("mode-queue", None, |c| {
        c["socialV2"]["reply"] = json!({"wakeQuietMs":4000})
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"]["anyMessage"] = json!(true);
    fs::write(&path, state.to_string()).unwrap();
    let mut incoming = mention_event(16501, "queued before mode switch");
    incoming["message"] = json!([{"type":"text","data":{"text":"queued before mode switch"}}]);
    rig.start_candidate(vec![Step::Wait(500), Step::Frame(incoming)]);
    assert!(wait_for(Duration::from_secs(5), || fs::read_to_string(
        &path
    )
    .unwrap_or_default()
    .contains("queued before mode switch")));
    assert_eq!(
        rig.console("POST", "/api/mode", Some(&json!({"mode":"chat"})))
            .0,
        200
    );
    // Round trip inside a single synchronization tick must also revoke queued work.
    assert_eq!(
        rig.console("POST", "/api/mode", Some(&json!({"mode":"reserved2"})))
            .0,
        200
    );
    thread::sleep(Duration::from_secs(5));
    assert!(
        rig.model.applied().is_empty(),
        "old batch survived mode round trip"
    );
    assert_ne!(rig.agent_token(), SEED_TOKEN);
    let late = relay_send(
        rig.console_port,
        &format!("【唤醒】{GROUP_KEY}\n【会话令牌】{SEED_TOKEN}（old）"),
        "late",
    )
    .unwrap();
    assert!(matches!(late.0, 401 | 403));
}

#[test]
fn scheduling_preemption_cancels_pipeline_and_refuses_late_tool_calls() {
    let mut rig = Rig::configured("preempt", None, |c| {
        c["socialV2"]["wake"]["preemptAfterMs"] = json!(500)
    });
    rig.model.set_plan(Plan {
        send: None,
        hold: true,
    });
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Mention {
            message_id: 16401,
            text: "held",
        },
        Step::WaitForTurnStart(rig.model.clone()),
        Step::Wait(2000),
        Step::Mention {
            message_id: 16402,
            text: "preempt me",
        },
    ]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    assert!(
        wait_for(LONG, || rig.turn_state(0) == "cancelled"),
        "Pipeline::cancel did not finish: {}",
        rig.view()
    );
    assert!(
        wait_for(LONG, || rig.agent_token() != SEED_TOKEN),
        "cancel did not durably revoke the old epoch"
    );
    let late = relay_send(
        rig.console_port,
        &format!("【唤醒】{GROUP_KEY}\n【会话令牌】{SEED_TOKEN}（old）"),
        "迟到的发送",
    )
    .unwrap();
    assert!(matches!(late.0, 401 | 403), "{late:?}");
    assert!(rig.onebot_sends().is_empty());
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.model.release();
    assert!(wait_for(LONG, || rig.model.applied().len() == 2));
}

#[test]
fn scheduling_busy_ingress_remains_unread_and_replays_once_after_turn_end() {
    let mut rig = Rig::new("busy-replay");
    rig.model.set_plan(Plan {
        send: None,
        hold: true,
    });
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Mention {
            message_id: 16301,
            text: "first",
        },
        Step::Wait(3000),
        Step::Mention {
            message_id: 16302,
            text: "busy second",
        },
        Step::Mention {
            message_id: 16303,
            text: "busy third",
        },
    ]);
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    let state = || -> Value {
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
            .unwrap_or(Value::Null)
    };
    assert!(
        wait_for(Duration::from_secs(6), || state()["conversations"]
            [GROUP_KEY]["unread"]
            .as_array()
            .is_some_and(|a| a.len() == 3)),
        "busy ingress was not received while DSH held the turn"
    );
    assert_eq!(
        rig.model.applied().len(),
        1,
        "one active turn per conversation"
    );
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.model.release();
    assert!(
        wait_for(LONG, || rig.model.applied().len() == 2),
        "busy triggers must coalesce and replay"
    );
    assert!(wait_for(LONG, || rig.turn_state(1) == "completed"));
    assert!(rig.model.applied()[1].text.contains("busy third"));
    assert_eq!(
        state()["conversations"][GROUP_KEY]["unread"]
            .as_array()
            .unwrap()
            .len(),
        3,
        "silence does not acknowledge messages"
    );
}

#[test]
fn scheduling_priority_upgrade_flushes_quiet_on_mention() {
    let mut rig = Rig::configured("batch-upgrade", None, |c| {
        c["socialV2"]["reply"] = json!({"wakeQuietMs": 30_000})
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"]["keywords"] = json!(["lower"]);
    fs::write(path, state.to_string()).unwrap();
    let mut first = mention_event(16201, "first lower priority");
    first["message"] = json!([{"type":"text","data":{"text":"first lower priority"}}]);
    rig.start_candidate(vec![Step::Frame(first)]);
    let records = |file: &str| -> Vec<Value> {
        read_locked_or_default(&rig.root.join(file))
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    assert!(
        wait_for(LONG, || {
            records("data/logs/rbridge-live.jsonl").iter().any(|v| {
                v["key"] == GROUP_KEY
                    && v["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("keyword:"))
            })
        }),
        "keyword quiet timer was not armed before mention upgrade"
    );
    lock(&rig.gateway)
        .frames
        .push(mention_event(16202, "upgrade"));
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    let decisions = records("data/logs/rbridge-live.jsonl");
    let keyword_ts = decisions
        .iter()
        .find(|v| {
            v["key"] == GROUP_KEY
                && v["reason"]
                    .as_str()
                    .is_some_and(|r| r.starts_with("keyword:"))
        })
        .unwrap()["ts"]
        .as_i64()
        .unwrap();
    let urgent = decisions
        .iter()
        .find(|v| v["key"] == GROUP_KEY && v["reason"] == "atMention")
        .unwrap()["ts"]
        .as_i64()
        .unwrap();
    let wakes = records("data/logs/rbridge-live-wakes.jsonl");
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["reason"], "atMention");
    let wake_ts = wakes[0]["ts"].as_i64().unwrap();
    assert!(
        wake_ts >= urgent && wake_ts < keyword_ts + 30_000,
        "mention did not flush quiet before 30s quiet expiry: wake_ts={wake_ts}, urgent={urgent}, keyword_ts={keyword_ts}"
    );
}

#[test]
fn scheduling_private_poke_uses_actual_peer_and_not_group_zero() {
    let mut rig = Rig::configured("private-poke", None, |c| {
        c["allow"]["private"] = json!([1001])
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["conversations"]["private:1001"] = state["conversations"][GROUP_KEY].clone();
    state["conversations"]["private:1001"]["wakeConfig"]["triggers"]["poke"] = json!(true);
    fs::write(path, state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate_groups(vec![Step::Wait(500), Step::Frame(json!({
        "post_type":"notice", "sub_type":"poke", "self_id":"9001", "user_id":"1001", "target_id":"9001"
    }))], "private:1001");
    assert!(wait_for(LONG, || rig.model.applied().len() == 1));
    assert!(rig.model.applied()[0].text.contains("private:1001"));
}

#[test]
fn scheduling_ingress_denied_and_unknown_routes_do_not_lookup_quotes() {
    let mut rig = Rig::new("route-gate");
    let mut denied = mention_event(16101, "denied");
    denied["group_id"] = json!(420043);
    denied["message"] = json!([{"type":"reply","data":{"id": "-1234"}}]);
    let mut unknown = denied.clone();
    unknown["group_id"] = json!(GROUP_ID);
    unknown["message_type"] = json!("unknown");
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Frame(denied),
        Step::Frame(unknown),
        Step::Wait(1000),
        Step::Mention {
            message_id: 16102,
            text: "allowed",
        },
    ]);
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    assert_eq!(rig.model.applied().len(), 1);
    assert_eq!(
        lock(&rig.gateway)
            .paths
            .iter()
            .filter(|p| *p == "/get_msg")
            .count(),
        0
    );
}

#[test]
fn scheduling_ingress_self_echo_is_filtered_before_quote_lookup_or_turn() {
    let mut rig = Rig::new("self-echo");
    let mut own = mention_event(16001, "own echo");
    own["user_id"] = json!(SELF_ID);
    own["message"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"reply","data":{"id":"-1234"}}));
    rig.start_candidate(vec![
        Step::Wait(500),
        Step::Frame(own),
        Step::Wait(2500),
        Step::Mention {
            message_id: 16002,
            text: "real peer",
        },
    ]);
    assert!(wait_for(LONG, || !rig.model.applied().is_empty()));
    assert!(wait_for(LONG, || rig.turn_state(0) == "completed"));
    assert_eq!(rig.model.applied().len(), 1);
    assert!(!rig.model.applied()[0].text.contains("own echo"));
    assert_eq!(
        lock(&rig.gateway)
            .paths
            .iter()
            .filter(|p| *p == "/get_msg")
            .count(),
        0
    );
}

// ───────────────────────── AC1: one session mapping ─────────────────────────

#[cfg(feature = "parity-clock")]
#[test]
fn hf136_observation_budget_sleeps_once_and_restart_does_not_reopen() {
    use sha2::{Digest, Sha256};
    for forced_cap in [false, true] {
        let mut rig = Rig::configured("hf136-observation", None, |c| {
            c["socialV2"]["wake"]["preSleepWaitMs"] = json!(1);
            c["socialV2"]["wake"]["turnHardCapMs"] = json!(180000);
            c["socialV2"]["wait"] = json!({"minMs":100,"maxMs":120000,"minQuietAfterNewMs":0,
                "batchWindowMs":100,"batchMaxMs":100,"maxPerTurn":1000});
        });
        let origin = now_ms();
        // Deliberate clock skew forces the cap to interrupt an actual pending HTTP wait,
        // exercising the fallback even though normal synchronized clocks clip it first.
        let advance_file = rig.root.join("clock-advance-ms");
        if !forced_cap {
            rig.clock_advance_file = Some(advance_file.clone());
        }
        rig.epoch = Some(origin - if forced_cap { 60000 } else { 0 });
        rig.restart_console_at_epoch();
        rig.epoch = Some(origin);
        rig.clock_advance_file = Some(advance_file.clone());
        {
            let mut inner = lock(&rig.model.inner);
            inner.observation_waits = true;
            inner.close_turns = false;
            inner.plan = Plan {
                send: None,
                hold: false,
            };
        }
        rig.start_candidate(mention(13601, "observation budget"));
        assert!(wait_for(LONG, || !rig.model.applied().is_empty()));
        // Prompt/tool delivery is too early: admission and ledger reads precede lease
        // publication. Witness the same request's held OS lock before crossing the cap.
        assert!(
            wait_for(Duration::from_secs(10), || {
                let state: Value = fs::read(rig.root.join("data/social-v2.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or(Value::Null);
                let active = &state["conversations"][GROUP_KEY]["activeWait"];
                let (Some(console), Some(request), Some(turn)) = (
                    active["console"].as_str(),
                    active["id"].as_str(),
                    active["turn"].as_str(),
                ) else {
                    return false;
                };
                if active["purpose"] != "messages"
                    || rig.turns().first().is_none_or(|t| t["turnId"] != turn)
                {
                    return false;
                }
                let digest = Sha256::digest(format!("{console}:{request}").as_bytes());
                let path = rig
                    .root
                    .join(format!("data/locks/observation-wait-{digest:x}.lock"));
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .ok()
                    .is_some_and(|file| {
                        matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
                    })
            }),
            "forced={forced_cap}: observation wait never became live"
        );
        assert!(
            lock(&rig.model.inner).wait_results.is_empty(),
            "the first observation must still be pending"
        );
        // Publish once by rename so neither process can read a partially written offset.
        // Synchronized clocks hit the closing margin; only the live clock jumps in the
        // forced case, keeping the witnessed console wait pending across the cap tick.
        let staged = rig.root.join("clock-advance-ms.tmp");
        fs::write(&staged, if forced_cap { "180001" } else { "160001" }).unwrap();
        fs::rename(staged, advance_file).unwrap();
        assert!(
            wait_for(Duration::from_secs(45), || rig.turn_state(0) == "completed"),
            "forced={forced_cap}: {:?}",
            rig.turns()
        );
        assert!(
            wait_for(Duration::from_secs(5), || fs::read_to_string(
                rig.root.join("candidate-out.log")
            )
            .unwrap()
            .contains("observation budget ended; keeping wake config")),
            "hub did not collect the sleeping turn"
        );
        assert!(
            wait_for(Duration::from_secs(5), || rig.inbound()["stages"]
                ["handled"]
                .as_i64()
                == Some(1)),
            "restart must witness durable ingress settlement"
        );
        let ends = |root: &Path| {
            read_sqlite_ledger(root)
                .into_iter()
                .filter(|r| r["k"] == "ended")
                .collect::<Vec<_>>()
        };
        if !forced_cap {
            assert!(wait_for(Duration::from_secs(5), || !lock(&rig.model.inner)
                .wait_results
                .is_empty()));
            let results = lock(&rig.model.inner).wait_results.clone();
            assert_eq!(
                results.len(),
                1,
                "one witnessed observation must cover the budget exit"
            );
            assert_eq!(results[0].0, 200);
            assert_eq!(results[0].1["nextAction"], "end_turn");
            assert_eq!(results[0].1["turnBudgetExhausted"], true);
            assert_eq!(results[0].1["preSleepWaitSatisfied"], false);
        } else {
            // Harness aborts the live wait when the cap revokes authority and settles directly as
            // observationSleep without issuing another model request.
            assert!(lock(&rig.model.inner).wait_results.is_empty());
        }
        assert_eq!(ends(&rig.root).len(), 1, "forced={forced_cap}");
        assert_eq!(ends(&rig.root)[0]["reason"], "observationSleep");
        let state: Value =
            serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
                .unwrap();
        let wake = state["conversations"][GROUP_KEY]["wakeConfig"].clone();
        assert_eq!(
            state["conversations"][GROUP_KEY]["lastReadThroughSeq"]
                .as_i64()
                .unwrap_or(0),
            0
        );
        assert_eq!(
            state["conversations"][GROUP_KEY]["unread"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(rig.onebot_sends().is_empty());
        rig.restart(vec![]);
        thread::sleep(Duration::from_secs(3));
        assert_eq!(rig.turn_state(0), "completed");
        assert_eq!(
            rig.model.applied().len(),
            1,
            "recovery reopened the sleeping turn"
        );
        assert_eq!(ends(&rig.root).len(), 1);
        let after: Value =
            serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
                .unwrap();
        assert_eq!(
            after["conversations"][GROUP_KEY]["wakeConfig"], wake,
            "sleep must retain the wake config"
        );
        assert!(fs::read_to_string(rig.root.join("candidate-out.log"))
            .unwrap()
            .contains("observation budget ended; keeping wake config"));
    }
}

fn chatter_event(message_id: i64, text: &str) -> Value {
    json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": message_id, "group_id": GROUP_ID, "user_id": 1002,
        "sender": {"nickname": "chatter", "card": ""},
        "message": [{"type": "text", "data": {"text": text}}], "raw_message": text, "font": 0
    })
}

/// Engagement window: after her send, chatter returns one message at a time (not for her) and
/// never extends the window; its end is a clean sleep with exactly one terminal record.
#[test]
fn engage_window_end_is_a_clean_sleep_with_one_terminal_record() {
    let mut rig = Rig::configured("engage-window", None, |c| {
        c["socialV2"]["wake"]["preSleepWaitMs"] = json!(8000);
        c["socialV2"]["wait"] = json!({"minMs":100,"maxMs":120000,"minQuietAfterNewMs":0,
            "batchWindowMs":100,"batchMaxMs":100});
        c["socialV2"]["reply"] = json!({"quietMedianMs":1,"quietMinMs":1,"quietMaxMs":1});
        c["socialV2"]["send"]["firstGapEnabled"] = json!(false);
    });
    {
        let mut inner = lock(&rig.model.inner);
        inner.observation_waits = true;
        inner.engage_send = Some("我来啦");
        inner.close_turns = false;
        inner.plan = Plan {
            send: None,
            hold: false,
        };
    }
    rig.start_candidate(mention(13701, "engage window"));
    assert!(
        wait_for(LONG, || !rig.onebot_sends().is_empty()),
        "her reply never went out"
    );
    lock(&rig.gateway)
        .frames
        .push(chatter_event(13702, "随便聊聊天气"));
    assert!(
        wait_for(LONG, || rig.turn_state(0) == "completed"),
        "{:?}",
        rig.turns()
    );
    assert!(
        wait_for(Duration::from_secs(5), || fs::read_to_string(
            rig.root.join("candidate-out.log")
        )
        .unwrap()
        .contains("observation budget ended; keeping wake config")),
        "hub did not collect the sleeping turn"
    );
    let sends = lock(&rig.model.inner).sends.clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0, 200, "{sends:?}");
    let results = lock(&rig.model.inner).wait_results.clone();
    let last = &results.last().unwrap().1;
    assert_eq!(last["engagementEnded"], true, "{results:?}");
    // Chatter does not end an engaged wait; it returns with the window end, marked not for her.
    assert!(
        last["newMessages"].as_array().is_some_and(|m| m.len() == 1
            && m[0]["forYou"] == false
            && m[0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("随便聊聊天气"))),
        "chatter returns with the window end, marked not for her: {results:?}"
    );
    assert!(
        results
            .iter()
            .all(|(_, body)| body["waitLimitReached"] != true),
        "{results:?}"
    );
    assert_eq!(last["nextAction"], "end_turn");
    let records = read_sqlite_ledger(&rig.root);
    let ends: Vec<&Value> = records.iter().filter(|r| r["k"] == "ended").collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["reason"], "observationSleep");
    let budget = records
        .iter()
        .find(|r| r["k"] == "budget")
        .expect("budget record");
    assert!(
        budget["capMs"].as_i64().is_some_and(|ms| ms > 0),
        "{budget}"
    );
    assert!(
        budget["ceiling"]
            .as_i64()
            .is_some_and(|at| at >= budget["deadline"].as_i64().unwrap() + 1_000_000),
        "{budget}"
    );
    let state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    assert_eq!(
        state["conversations"][GROUP_KEY]["wakeConfig"]["mode"], "active",
        "wake config kept"
    );
}

#[test]
fn harness_exhausted_wait_completes_as_observation_sleep_and_rearms_deadline() {
    let mut rig = Rig::configured("harness-wait-limit-closeout", None, |cfg| {
        let wake = &mut cfg["socialV2"]["wake"];
        wake["preSleepWaitEnabled"] = json!(false);
        wake["recommendedSleepMinMs"] = json!(75_000);
        wake["recommendedSleepMaxMs"] = json!(90_000);
        cfg["socialV2"]["wait"] = json!({"minMs":100,"maxMs":1000,"maxPerTurn":2});
    });
    let path = rig.root.join("data/social-v2.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let wake = &mut state["conversations"][GROUP_KEY]["wakeConfig"];
    let consumed_deadline = json!("2020-01-01T00:00:00.000Z");
    wake["infinite"] = json!(false);
    wake["sleepUntil"] = consumed_deadline.clone();
    let previous = wake.clone();
    fs::write(&path, state.to_string()).unwrap();
    {
        let mut inner = lock(&rig.model.inner);
        inner.observation_waits = true;
        inner.close_turns = false;
        inner.plan = Plan {
            send: None,
            hold: false,
        };
    }

    rig.start_candidate(vec![]);
    assert!(
        wait_for(LONG, || rig.turn_state(0) == "completed"),
        "{:?}",
        rig.turns()
    );
    let waits = lock(&rig.model.inner).wait_results.clone();
    assert_eq!(waits.len(), 2, "{waits:?}");
    assert!(waits.iter().all(|(status, _)| *status == 200), "{waits:?}");
    assert_ne!(waits[0].1["waitLimitReached"], true);
    assert_eq!(waits[1].1["waitLimitReached"], true);
    assert_eq!(waits[1].1["nextAction"], "end_turn");

    let ends: Vec<Value> = read_sqlite_ledger(&rig.root)
        .into_iter()
        .filter(|record| record["k"] == "ended")
        .collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(
        ends[0]["reason"], "observationSleep",
        "DSH completion must honor the exhausted wait"
    );

    assert!(
        wait_for(Duration::from_secs(5), || {
            fs::read_to_string(rig.root.join("candidate-out.log"))
                .unwrap()
                .contains("observation budget ended; keeping wake config")
        }),
        "hub did not collect the sleeping turn"
    );
    let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let wake = &state["conversations"][GROUP_KEY]["wakeConfig"];
    let deadline = wake["sleepUntil"]
        .as_str()
        .expect("consumed finite deadline was not rearmed");
    assert!(deadline > consumed_deadline.as_str().unwrap(), "{wake}");
    assert_eq!(wake["sleepRangeMs"], json!([75_000, 90_000]));
    for field in ["mode", "infinite", "triggers"] {
        assert_eq!(wake[field], previous[field], "{wake}");
    }
}

fn running_turn_with_send(rig: &mut Rig, id: i64) {
    {
        let mut inner = lock(&rig.model.inner);
        inner.close_turns = false;
        inner.hold_after_send = true;
        inner.plan = Plan {
            send: Some("回复一次"),
            hold: false,
        };
        inner.released = false;
    }
    rig.restart(mention(id, "会被打断的回合"));
    assert!(
        wait_for(LONG, || rig.model.applied().len() == 1),
        "turn never reached model"
    );
    assert!(
        wait_for(LONG, || rig.onebot_sends().len() == 1),
        "the send never reached the gateway"
    );
    assert!(
        wait_for(LONG, || rig.turn_state(0) == "running"),
        "{:?}",
        rig.turns()
    );
}

fn paused_turn(rig: &mut Rig, id: i64) -> String {
    fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
    rig.model.set_fault(Fault::HangWithoutApply);
    rig.restart(mention(id, "无法核实"));
    assert!(
        wait_for(LONG, || rig.model.received() == 1),
        "prompt request never reached model"
    );
    rig.kill_candidate();
    rig.model.set_fault(Fault::None);
    {
        let mut inner = lock(&rig.model.inner);
        inner.prompts.clear();
        inner.close_turns = false;
        inner.plan = Plan {
            send: None,
            hold: false,
        };
    }
    rig.start_candidate(mention(id + 1, "暂停期间到来"));
    assert!(
        wait_for(LONG, || rig.view()["pausedCount"].as_i64() == Some(1)),
        "an interrupted turn must pause: {}",
        rig.view()
    );
    rig.view()["paused"][0]["turnId"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn seed_paused(rig: &Rig, key: &str, reason: &str, at: i64) {
    let db = open_v3_test_db(&rig.root);
    db.execute(
        "INSERT INTO turn_ledger_turns(id, begun_order, key, backend, epoch, epochs, inbound, begun_at, state, paused_at, pause_reason, last_pause_reason, pause_detail)
         VALUES('turn-hf84-synthetic', 1, ?1, 'dsh', 'synthetic', '[\"synthetic\"]', '[]', ?2, 'paused', ?3, ?4, ?4, 'synthetic pause')",
        rusqlite::params![key, at - 600_000, at, reason],
    )
    .unwrap();
}

fn owner_messages(rig: &Rig) -> Vec<String> {
    lock(&rig.gateway)
        .requests
        .iter()
        .filter(|(path, body)| path == "/send_private_msg" && body["user_id"] == json!(8808))
        .map(|(_, body)| body["message"].to_string())
        .collect()
}

fn turn_messages(rig: &Rig, code: &str) -> Vec<String> {
    owner_messages(rig)
        .into_iter()
        .filter(|message| message.contains(code))
        .collect()
}

fn private_message(user: i64, id: i64, text: &str) -> Value {
    json!({"time":now_ms()/1000,"self_id":SELF_ID,"post_type":"message","message_type":"private",
        "sub_type":"friend","message_id":id,"user_id":user,"sender":{"user_id":user,"nickname":"tester"},
        "message":[{"type":"text","data":{"text":text}}],"raw_message":text})
}

fn restart_with_owner_route(rig: &mut Rig, script: Vec<Step>) {
    rig.kill_candidate();
    rig.start_candidate_groups(script, "group:420042,private:8808");
}

#[test]
fn hf84_owner_private_commands_resolve_before_model_dispatch() {
    for (index, command) in ["放弃", "重试", "abandon", "retry"].iter().enumerate() {
        let mut rig = Rig::configured(&format!("hf84-owner-{index}"), None, |c| {
            c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0);
            c["allow"]["private"] = json!([8808]);
        });
        let id = paused_turn(&mut rig, 84_100 + index as i64 * 10);
        assert!(
            wait_for(LONG, || rig.inbound()["stages"]["handled"]
                .as_i64()
                .unwrap_or(0)
                >= 1),
            "paused input must be durably held before restart"
        );
        let original = rig.turns().into_iter().find(|t| t["turnId"] == id).unwrap();
        let code = original["code"].as_str().unwrap();
        // The pause record precedes delivery. Restart only after the owner has received the code.
        assert!(
            wait_for(LONG, || turn_messages(&rig, code).len() == 1),
            "pause notice missing before owner command"
        );
        let input = format!("{command} {code}");
        restart_with_owner_route(
            &mut rig,
            vec![Step::Frame(private_message(8808, 84_500, &input))],
        );
        assert!(
            wait_for(Duration::from_secs(10), || rig.turn_state(0) == "resolved"),
            "owner command was not consumed: {input}, {}",
            rig.view()
        );
        let action = if matches!(*command, "重试" | "retry") {
            "retry"
        } else {
            "abandon"
        };
        assert_eq!(rig.turns()[0]["resolution"], action);
        assert_eq!(rig.turns()[0]["resolutionBy"], "chat");
        assert!(
            wait_for(LONG, || !rig.model.applied().is_empty()),
            "held/retried input was not released"
        );
        assert!(
            wait_for(Duration::from_secs(6), || turn_messages(&rig, code)
                .iter()
                .any(|m| m.contains("已处理") && m.contains("chat"))),
            "chat resolution notice missing"
        );
        assert!(wait_for(LONG, || rig.turn_state(1) == "completed"));
        let turns = rig.turns();
        assert!(
            turns.iter().all(|t| t["key"] != "private:8808"),
            "the command must start no owner model turn"
        );
        let original_input = original["inbound"].as_array().unwrap();
        let retried = turns
            .iter()
            .skip(1)
            .filter(|t| {
                t["inbound"]
                    .as_array()
                    .is_some_and(|events| events.iter().any(|event| original_input.contains(event)))
            })
            .count();
        assert_eq!(
            retried,
            usize::from(action == "retry"),
            "only explicit retry returns the old input"
        );
        assert!(
            rig.model.applied().iter().all(|p| !p.text.contains(&input)),
            "owner command leaked into a prompt"
        );
        assert_eq!(
            turn_messages(&rig, code).len(),
            2,
            "one pause alert and one chat resolution notice"
        );
    }
}

#[test]
fn hf84_unknown_send_retry_requires_confirmation_and_stale_codes_stay_out_of_models() {
    for (index, confirmation) in ["确认", "confirm"].iter().enumerate() {
        let mut rig = Rig::configured(&format!("hf84-confirm-{index}"), None, |c| {
            c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0);
            c["allow"]["private"] = json!([8808]);
        });
        seed_paused(&rig, GROUP_KEY, "send-unresolved", now_ms());
        let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
        let retry = format!("重试 {code}");
        rig.start_candidate_groups(
            vec![Step::Frame(private_message(8808, 84_600, &retry))],
            "group:420042,private:8808",
        );
        let request = format!("重试 {code} 确认");
        assert!(
            wait_for(Duration::from_secs(10), || owner_messages(&rig)
                .iter()
                .any(|m| m.contains(&request) && m.contains("重复"))),
            "explicit duplicate-send confirmation request missing: {:?}",
            owner_messages(&rig)
        );
        assert_eq!(rig.turn_state(0), "paused");
        assert_eq!(
            rig.agent_token(),
            SEED_TOKEN,
            "an unconfirmed retry must not change authority"
        );
        restart_with_owner_route(
            &mut rig,
            vec![Step::Frame(private_message(
                8808,
                84_601,
                &format!("retry {code} {confirmation}"),
            ))],
        );
        assert!(
            wait_for(Duration::from_secs(10), || rig.turn_state(0) == "resolved"),
            "confirmed retry was not resolved"
        );
        assert_eq!(rig.turns()[0]["resolution"], "retry");
        assert_eq!(rig.turns()[0]["resolutionBy"], "chat");
        assert!(wait_for(Duration::from_secs(6), || turn_messages(
            &rig, &code
        )
        .iter()
        .any(|m| m.contains("已处理") && m.contains("chat"))));
        let before = owner_messages(&rig).len();
        restart_with_owner_route(
            &mut rig,
            vec![Step::Frame(private_message(
                8808,
                84_602,
                &format!("放弃 {code}"),
            ))],
        );
        assert!(
            wait_for(Duration::from_secs(6), || owner_messages(&rig)
                .iter()
                .skip(before)
                .any(|m| m.contains("已失效"))),
            "stale code needs a short reply"
        );
        let before = owner_messages(&rig).len();
        restart_with_owner_route(
            &mut rig,
            vec![Step::Frame(private_message(
                8808,
                84_603,
                "abandon 0badc0de",
            ))],
        );
        assert!(
            wait_for(Duration::from_secs(6), || owner_messages(&rig)
                .iter()
                .skip(before)
                .any(|m| m.contains("回合码不存在"))),
            "unknown code needs a short reply"
        );
        assert_eq!(
            rig.model.received(),
            0,
            "commands and confirmation must never reach a model"
        );
        assert!(rig.turns().iter().all(|t| t["key"] != "private:8808"));
        let (status, state) = rig.console("GET", "/api/socialV2/state?key=private:8808", None);
        assert_eq!(status, 200, "{state}");
        assert_eq!(
            state["recentCount"], 0,
            "command text must not enter chat history"
        );
        assert_eq!(
            state["unreadCount"], 0,
            "command text must not enter model-readable unread"
        );
        assert_eq!(
            turn_messages(&rig, &code)
                .iter()
                .filter(|m| m.contains("回合暂停"))
                .count(),
            1
        );
        assert_eq!(
            turn_messages(&rig, &code)
                .iter()
                .filter(|m| m.contains("已处理"))
                .count(),
            1
        );
    }
}

#[test]
fn hf84_auto_abandon_waits_until_timeout_revokes_unknown_sends_and_notifies_once() {
    let mut rig = Rig::configured("hf84-auto", None, |c| {
        c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(1)
    });
    let origin = now_ms();
    seed_paused(&rig, GROUP_KEY, "send-unresolved", origin);
    let db = open_v3_test_db(&rig.root);
    db.execute(
        "UPDATE turn_ledger_turns SET pause_detail='probe repeated' WHERE id='turn-hf84-synthetic'",
        [],
    )
    .unwrap();
    drop(db);
    rig.epoch = Some(origin + 50_000);
    rig.start_candidate(vec![]);
    assert!(
        wait_for(Duration::from_secs(5), || owner_messages(&rig)
            .iter()
            .any(|m| m.contains("放弃") && m.contains("重试"))),
        "pause alert missing"
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.turn_state(0),
        "paused",
        "must not abandon before one minute since pause"
    );
    assert_eq!(rig.agent_token(), SEED_TOKEN, "no revocation before expiry");
    assert!(
        wait_for(Duration::from_secs(12), || rig.turn_state(0) == "resolved"),
        "timeout must abandon: {}",
        rig.view()
    );
    assert_ne!(
        rig.agent_token(),
        SEED_TOKEN,
        "auto abandon revokes send-unresolved authority"
    );
    assert_eq!(rig.turns()[0]["resolution"], "abandon");
    assert_eq!(rig.turns()[0]["resolutionBy"], "auto");
    let turn = rig.turns().remove(0);
    let code = turn["code"].as_str().expect("short turn code");
    assert!(
        wait_for(Duration::from_secs(5), || turn_messages(&rig, code).len()
            == 2),
        "resolution notice missing: {:?}",
        owner_messages(&rig)
    );
    let messages = turn_messages(&rig, code);
    assert_eq!(code.len(), 8);
    assert_eq!(
        turn["pausedAt"],
        json!(origin),
        "repeated probes preserve first pause time"
    );
    assert!(messages[0].contains(code));
    assert!(
        regex::Regex::new(r"\d{4}/\d{1,2}/\d{1,2} \d{2}:\d{2}:\d{2}")
            .unwrap()
            .is_match(&messages[0]),
        "human-readable expiry time: {}",
        messages[0]
    );
    assert!(messages[0].contains(GROUP_KEY) && messages[0].contains("send-unresolved"));
    assert!(messages[0].contains("自动放弃") && messages[1].contains("auto"));
    rig.restart(vec![]);
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        turn_messages(&rig, code).len(),
        2,
        "restart must not repeat either notice"
    );
    assert_eq!(rig.model.received(), 0, "expiry never retries");
}

#[test]
fn hf84_default_expiry_is_ten_minutes_from_the_pause() {
    let mut rig = Rig::new("hf84-default");
    let origin = now_ms();
    seed_paused(&rig, GROUP_KEY, "dsh-history-incomplete", origin);
    let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
    rig.epoch = Some(origin + 590_000);
    rig.start_candidate(vec![]);
    assert!(wait_for(Duration::from_secs(5), || !turn_messages(
        &rig, &code
    )
    .is_empty()));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.turn_state(0),
        "paused",
        "default must not expire before ten minutes"
    );
    assert!(
        wait_for(Duration::from_secs(12), || rig.turn_state(0) == "resolved"),
        "default ten-minute expiry missing"
    );
    assert_eq!(rig.turns()[0]["resolution"], "abandon");
    assert_eq!(rig.turns()[0]["resolutionBy"], "auto");
    assert_eq!(rig.model.received(), 0, "expiry must never retry");
}

#[test]
fn hf84_zero_disables_expiry_and_console_resolution_is_notified_once() {
    let mut rig = Rig::configured("hf84-disabled", None, |c| {
        c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0)
    });
    let origin = now_ms();
    seed_paused(&rig, GROUP_KEY, "send-unresolved", origin);
    let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
    rig.epoch = Some(origin + 3_600_000);
    rig.start_candidate(vec![]);
    assert!(wait_for(Duration::from_secs(5), || turn_messages(
        &rig, &code
    )
    .iter()
    .any(|m| m.contains("自动放弃已禁用"))));
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        rig.turn_state(0),
        "paused",
        "zero must disable expiry even after an hour"
    );
    assert_eq!(rig.agent_token(), SEED_TOKEN);
    let (status, body) = rig.console(
        "POST",
        "/api/turns/resolve",
        Some(&json!({"turnId":"turn-hf84-synthetic", "action":"abandon"})),
    );
    assert_eq!(status, 200, "{body}");
    assert_ne!(
        rig.agent_token(),
        SEED_TOKEN,
        "console abandon still revokes unknown-send authority"
    );
    assert_eq!(rig.turns()[0]["resolutionBy"], "console");
    assert!(wait_for(Duration::from_secs(6), || turn_messages(
        &rig, &code
    )
    .iter()
    .any(|m| m.contains("已处理") && m.contains("console"))));
    rig.restart(vec![]);
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        turn_messages(&rig, &code).len(),
        2,
        "console resolution must not repeat notices after restart"
    );
    assert_eq!(rig.model.received(), 0);
}

#[test]
fn hf84_commands_bypass_a_paused_owner_conversation_in_every_mode() {
    for mode in ["chat", "closed-agent", "reserved2"] {
        let mut rig = Rig::configured(&format!("hf84-mode-{mode}"), None, |c| {
            c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0);
            c["allow"]["private"] = json!([8808]);
        });
        fs::write(
            rig.root.join("data/mode.json"),
            json!({"mode":mode}).to_string(),
        )
        .unwrap();
        seed_paused(&rig, "private:8808", "dsh-history-incomplete", now_ms());
        let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
        let command = private_message(8808, 84_700, &format!("abandon {code}"));
        rig.start_candidate_groups(
            vec![Step::Frame(command.clone())],
            "group:420042,private:8808",
        );
        assert!(
            wait_for(Duration::from_secs(10), || rig.turn_state(0) == "resolved"),
            "paused owner command failed in {mode}"
        );
        assert_eq!(rig.turns()[0]["resolutionBy"], "chat");
        assert!(
            wait_for(Duration::from_secs(6), || turn_messages(&rig, &code).len()
                == 2),
            "notice missing in {mode}"
        );
        restart_with_owner_route(&mut rig, vec![Step::Frame(command)]);
        thread::sleep(Duration::from_secs(3));
        assert_eq!(
            turn_messages(&rig, &code).len(),
            2,
            "a duplicate command must stay consumed in {mode}"
        );
        assert_eq!(
            rig.turns().len(),
            1,
            "command created a model turn in {mode}"
        );
        assert_eq!(rig.model.received(), 0, "command reached DSH in {mode}");
        let (status, state) = rig.console("GET", "/api/socialV2/state?key=private:8808", None);
        assert_eq!(status, 200, "{state}");
        assert_eq!(state["recentCount"], 0, "command entered history in {mode}");
        assert_eq!(state["unreadCount"], 0, "command entered unread in {mode}");
    }
}

#[test]
fn hf84_non_owner_private_and_owner_group_commands_are_ordinary_model_input() {
    let mut rig = Rig::configured("hf84-ordinary", None, |c| {
        c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0);
        c["allow"]["private"] = json!([7707]);
        c["allow"]["groups"] = json!([GROUP_ID, GROUP_ID + 1]);
    });
    fs::write(
        rig.root.join("data/mode.json"),
        json!({"mode":"chat"}).to_string(),
    )
    .unwrap();
    seed_paused(&rig, GROUP_KEY, "dsh-history-incomplete", now_ms());
    let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
    let input = format!("放弃 {code}");
    let mut group = mention_event(84_801, &input);
    group["group_id"] = json!(GROUP_ID + 1);
    group["user_id"] = json!(8808);
    group["sender"] = json!({"user_id":8808,"nickname":"owner"});
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate_groups(
        vec![
            Step::Frame(private_message(7707, 84_800, &input)),
            Step::Frame(group),
        ],
        "group:420042,group:420043,private:7707",
    );
    assert!(
        wait_for(Duration::from_secs(30), || rig
            .model
            .applied()
            .iter()
            .filter(|p| p.text.contains(&input))
            .count()
            == 2),
        "ordinary command text did not reach both model sessions: {:?}",
        rig.model.applied()
    );
    assert_eq!(
        rig.turn_state(0),
        "paused",
        "neither non-owner nor owner-in-group may resolve the turn"
    );
    assert!(rig.turns().iter().any(|t| t["key"] == "private:7707"));
    assert!(rig.turns().iter().any(|t| t["key"] == "group:420043"));
    assert!(!turn_messages(&rig, &code)
        .iter()
        .any(|m| m.contains("已处理")));
}

#[test]
fn owner_private_text_that_only_starts_with_a_recovery_verb_is_ordinary_model_input() {
    let mut rig = Rig::configured("hf84-verb-words", None, |c| {
        c["socialV2"]["pausedTurnAutoAbandonMinutes"] = json!(0);
        c["allow"]["private"] = json!([8808]);
    });
    fs::write(
        rig.root.join("data/mode.json"),
        json!({"mode":"chat"}).to_string(),
    )
    .unwrap();
    seed_paused(&rig, GROUP_KEY, "dsh-history-incomplete", now_ms());
    let code = rig.turns()[0]["code"].as_str().unwrap().to_string();
    let inputs = [
        "retry later please".to_string(),
        "放弃 吧".to_string(),
        "重试 一下".to_string(),
        "abandon unknown84".to_string(),
        "重试 20261109 的任务".to_string(),
        format!("retry {code} 吗"),
        format!("放弃 {code} 吧"),
    ];
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate_groups(
        inputs
            .iter()
            .enumerate()
            .map(|(i, text)| Step::Frame(private_message(8808, 84_900 + i as i64, text)))
            .collect(),
        "group:420042,private:8808",
    );
    assert!(
        wait_for(Duration::from_secs(20), || {
            let applied = rig.model.applied();
            inputs
                .iter()
                .all(|input| applied.iter().any(|p| p.text.contains(input.as_str())))
        }),
        "ordinary owner text did not reach the model: {:?}",
        rig.model.applied()
    );
    assert_eq!(rig.turn_state(0), "paused", "no recovery command ran");
    assert!(!owner_messages(&rig).iter().any(|m| m.contains("已处理")
        || m.contains("不存在")
        || m.contains("已失效")
        || m.contains("用法")));
    assert!(!turn_messages(&rig, &code)
        .iter()
        .any(|m| m.contains("已处理")));
}

#[test]
fn admin_retry_of_a_paused_turn_runs_it_once() {
    let mut rig = Rig::new("retry");
    let id = paused_turn(&mut rig, 9101);
    let (status, _) = rig.console(
        "POST",
        "/api/turns/resolve",
        Some(&json!({"turnId": id, "action": "retry"})),
    );
    assert_eq!(status, 200);
    assert!(
        wait_for(LONG, || !rig.model.applied().is_empty()),
        "retry must run the turn: {}",
        rig.view()
    );
    thread::sleep(Duration::from_secs(5));
    let applied = rig.model.applied();
    let texts: HashSet<&str> = applied.iter().map(|p| p.text.as_str()).collect();
    assert!(
        applied.len() <= 2,
        "the retried and the held wake run at most once each: {applied:?}"
    );
    assert!(!texts.is_empty());
    let (again, _) = rig.console(
        "POST",
        "/api/turns/resolve",
        Some(&json!({"turnId": id, "action": "retry"})),
    );
    assert_eq!(again, 409, "a settled turn cannot be resolved twice");
}

#[test]
fn an_unknown_send_result_pauses_the_finished_turn_and_is_never_resent() {
    let mut rig = Rig::new("send-unknown");
    {
        let mut g = lock(&rig.gateway);
        g.drop_send_reply = true;
        g.hold_send_reply = true;
    }
    running_turn_with_send(&mut rig, 10001);
    rig.kill_candidate();
    lock(&rig.gateway).hold_send_reply = false;
    rig.start_candidate(vec![]);
    assert!(
        wait_for(LONG, || rig.view()["paused"]
            .as_array()
            .map(|p| p.iter().any(|t| t["reason"] == json!("send-unresolved")))
            .unwrap_or(false)),
        "an unresolved send must pause the turn: {}",
        rig.view()
    );
    let detail = rig.view()["paused"][0]["detail"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        detail.contains("resumeBatchId"),
        "the administrator is pointed at the batch: {detail}"
    );
    let turn = rig.turns()[0].clone();
    assert_eq!(
        turn["sends"][0]["unknown"],
        json!([0]),
        "the lost receipt is linked to the turn: {turn}"
    );
    thread::sleep(Duration::from_secs(3));
    assert_eq!(
        rig.onebot_sends().len(),
        1,
        "an unknown send is never resent by recovery"
    );
    assert_eq!(rig.model.applied().len(), 1);
}

/// A damaged send-ledger line (not a truncated prefix of a record, which the reader skips) leaves the send
/// state unknown, which recovery must treat like any other unknown send: pause as `send-unresolved` and rotate
/// the token, never close the turn.
#[test]
fn an_unreadable_send_ledger_pauses_the_finished_turn_and_rotates_the_token() {
    let mut rig = Rig::new("send-ledger-torn");
    running_turn_with_send(&mut rig, 10101);
    rig.kill_candidate();
    let before = rig.agent_token();
    let outbox = rig.root.join("data/send-outbox.jsonl");
    let damage: &[u8] = b"{\"k\":\"attempt\",\"batch\":\"b\"}}\n";
    let mut file = retry_lock_violation("open the send ledger", || {
        fs::OpenOptions::new().append(true).open(&outbox)
    });
    let mut written = 0;
    while written < damage.len() {
        // Retry each write from the offset already written, so a retry never appends a prefix twice.
        let count = retry_lock_violation("damage the last send-ledger line", || {
            std::io::Write::write(&mut file, &damage[written..])
        });
        assert!(
            count > 0,
            "damage the last send-ledger line: the ledger accepted no bytes"
        );
        written += count;
    }
    drop(file);
    rig.start_candidate(vec![]);
    // The console's own turn view reads the same ledger and refuses while it is torn, so observe the verdict
    // recovery recorded in the turn ledger.
    let records = || -> Vec<Value> { read_sqlite_ledger(&rig.root) };
    assert!(
        wait_for(LONG, || records().iter().any(|r| r["k"]
            == json!("unknown")
            && r["reason"] == json!("send-unresolved"))),
        "an unreadable send ledger must pause the turn instead of closing it: {:?}",
        records()
    );
    assert!(
        records().iter().all(|r| r["k"] != json!("ended")),
        "the turn must not be closed: {:?}",
        records()
    );
    assert!(
        wait_for(LONG, || rig.agent_token() != before),
        "the agent token must be rotated when the send state is unknown"
    );
    thread::sleep(Duration::from_secs(3));
    assert_eq!(rig.onebot_sends().len(), 1, "nothing is sent again");
    assert_eq!(rig.model.applied().len(), 1);
}

/// Total search hits of the fixture memory database (the live bridge holds it open in WAL mode).
fn memory_hits(rig: &Rig) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        rig.root.join("data/memory.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open memory.db");
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.query_row("SELECT COALESCE(SUM(hits), 0) FROM memory", [], |row| {
        row.get(0)
    })
    .expect("sum hits")
}

#[test]
fn recall_hits_count_once_per_accepted_delivery_and_not_for_a_refused_attempt() {
    let mut rig = Rig::new("recall-hits");
    let written = http_call(rig.console_port, "POST", "/api/memory/write", &[("x-console-token", CONSOLE_TOKEN), ("x-agent-token", SEED_TOKEN)],
        Some(&json!({"key": GROUP_KEY, "kind": "fact", "subject": "测试", "content": "zebra148kw 的回忆内容"}))).expect("memory write reply");
    assert_eq!(written.0, 200, "{:?}", written.1);
    assert_eq!(memory_hits(&rig), 0);
    rig.reset_model();
    rig.model.set_plan(Plan {
        send: None,
        hold: false,
    });
    rig.start_candidate(mention(14801, "zebra148kw 你还记得吗"));
    assert!(
        wait_for(LONG, || rig.turn_state(0) == "failed"),
        "the refused dispatch did not fail: {:?}",
        rig.turns()
    );
    assert!(rig.model.applied().is_empty());
    assert_eq!(
        memory_hits(&rig),
        0,
        "a refused submission delivered no recall, so it counts no hit"
    );
    rig.set_setting("harness.model", json!("ticket10-model"));
    assert!(
        wait_for(Duration::from_secs(20), || !rig.model.applied().is_empty()),
        "the retry was never accepted"
    );
    assert!(
        wait_for(LONG, || rig
            .turns()
            .iter()
            .any(|t| t["state"] == "completed")),
        "{:?}",
        rig.turns()
    );
    let delivered = rig.model.applied();
    assert_eq!(delivered.len(), 1, "one accepted delivery");
    assert!(
        delivered[0].text.contains("zebra148kw 的回忆内容"),
        "the accepted wake carries the recall: {}",
        delivered[0].text
    );
    assert_eq!(
        memory_hits(&rig),
        1,
        "the one accepted delivery counts the one recalled memory once"
    );
}

#[test]
fn historic_open_dsh_turn_pauses_safely_without_rpc() {
    let mut rig = Rig::new("historic-open-dsh");
    let t = now_ms();
    let db = open_v3_test_db(&rig.root);
    db.execute(
        "INSERT INTO turn_ledger_turns(id, begun_order, key, backend, epoch, epochs, session_id, inbound, begun_at, state)
         VALUES('historic-dsh-turn', 1, ?1, 'dsh', 'old-epoch', '[\"old-epoch\"]', 'sess-old', '[]', ?2, 'attempted')",
        rusqlite::params![GROUP_KEY, t],
    )
    .unwrap();
    db.execute(
        "INSERT INTO turn_ledger_attempts(turn_id, rpc_id, session_id, at)
         VALUES('historic-dsh-turn', 'rpc-old', 'sess-old', ?1)",
        [t + 1],
    )
    .unwrap();
    drop(db);
    rig.start_candidate(vec![]);
    assert!(
        wait_for(LONG, || rig.view()["paused"].as_array().is_some_and(|p| p
            .iter()
            .any(|t| t["turnId"] == "historic-dsh-turn"))),
        "leftover open historic DSH turn must pause safely on startup: {}",
        rig.view()
    );
    assert!(rig.model.applied().is_empty());
}

fn seed_neediness_persona(root: &Path, neediness: u8) {
    let doc = json!({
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
                    "at": 1,
                    "by": "owner",
                    "source": "console",
                    "approved": true,
                    "name": "测试鲸",
                    "core": "你是群里的朋友小测试。",
                    "notes": "",
                    "compact": "",
                    "names": ["测试鲸"],
                    "traits": {"neediness": neediness},
                    "editMode": "auto",
                    "autoRules": {"parts": ["notes"], "perWeek": 3, "monthlyDriftPause": true, "notify": true},
                    "failureLine": null
                }]
            }
        }
    });
    fs::write(root.join("data/personas.json"), doc.to_string()).unwrap();
}

fn set_clock_advance(path: &Path, advance_ms: i64) {
    let staged = path.with_extension("tmp");
    fs::write(&staged, advance_ms.to_string()).unwrap();
    fs::rename(staged, path).unwrap();
}

#[test]
fn neediness_0_disables_reachouts_and_neediness_scales_frequency_monotonically_seam3() {
    let daytime_epoch = 1_793_001_600_000; // 2026-10-26 08:00 UTC (16:00 CST)
                                           // 1) neediness = 0 disables reach-outs even when idle threshold is met and probability is 1.0
    {
        let mut rig = Rig::configured("neediness-0", Some(daytime_epoch), |c| {
            c["time"] = json!({"zone": "Asia/Shanghai"});
            c["socialV2"]["proactive"] = json!({
                "enabled": true,
                "checkIntervalMinMs": 60_000,
                "checkIntervalMaxMs": 60_000,
                "idleThresholdMs": 1,
                "probability": 1.0
            });
        });
        let advance_file = rig.root.join("clock-advance-ms");
        rig.clock_advance_file = Some(advance_file.clone());
        set_clock_advance(&advance_file, 0);
        rig.restart_console_at_epoch();
        seed_neediness_persona(&rig.root, 0);
        let mut state: Value =
            serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
                .unwrap();
        state["conversations"][GROUP_KEY]["lastIncomingAt"] = json!(daytime_epoch - 60_000);
        state["conversations"][GROUP_KEY]["recentMessages"] = json!([
            {"seq": 1, "sender": "阿明", "userId": "1001", "text": "早上好", "isSelf": false, "time": daytime_epoch - 60_000}
        ]);
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.model.set_plan(Plan {
            send: Some("早呀"),
            hold: false,
        });
        rig.start_candidate(vec![]);
        assert!(
            wait_for(Duration::from_secs(10), || {
                fs::read_to_string(rig.root.join("candidate-out.log"))
                    .unwrap_or_default()
                    .contains("[her] connected")
            }),
            "candidate did not connect"
        );
        thread::sleep(Duration::from_millis(1000));
        set_clock_advance(&advance_file, 1_200_000);
        thread::sleep(Duration::from_millis(2000));
        assert!(
            rig.model.applied().is_empty(),
            "neediness=0 must disable proactive reach-outs, got: {:?}",
            rig.model.applied()
        );
    }

    // 2) neediness = 3 fires before neediness = 2, which fires before neediness = 1
    let mut fired_at_ms = Vec::new();
    for neediness in [3u8, 2, 1] {
        let mut rig = Rig::configured(
            &format!("neediness-{neediness}"),
            Some(daytime_epoch),
            |c| {
                c["time"] = json!({"zone": "Asia/Shanghai"});
                c["socialV2"]["proactive"] = json!({
                    "enabled": true,
                    "checkIntervalMinMs": 600_000,
                    "checkIntervalMaxMs": 600_000,
                    "idleThresholdMs": 1,
                    "probability": 1.0
                });
            },
        );
        let advance_file = rig.root.join("clock-advance-ms");
        rig.clock_advance_file = Some(advance_file.clone());
        set_clock_advance(&advance_file, 0);
        rig.restart_console_at_epoch();
        seed_neediness_persona(&rig.root, neediness);
        let mut state: Value =
            serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap())
                .unwrap();
        state["conversations"][GROUP_KEY]["lastIncomingAt"] = json!(daytime_epoch - 60_000);
        state["conversations"][GROUP_KEY]["recentMessages"] = json!([
            {"seq": 1, "sender": "阿明", "userId": "1001", "text": "早上好", "isSelf": false, "time": daytime_epoch - 60_000}
        ]);
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.model.set_plan(Plan {
            send: Some("冒泡"),
            hold: false,
        });
        rig.start_candidate(vec![]);
        // Wait until the hub records the initial ReachOut timer in schedule-timers.json
        assert!(
            wait_for(Duration::from_secs(10), || {
                fs::read_to_string(rig.root.join("data/schedule-timers.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v["timers"].as_array().cloned())
                    .is_some_and(|timers| timers.iter().any(|t| t["kind"] == "reachOut"))
            }),
            "hub did not publish ReachOut timer for neediness={neediness}"
        );
        let sched: Value = serde_json::from_str(
            &fs::read_to_string(rig.root.join("data/schedule-timers.json")).unwrap(),
        )
        .unwrap();
        let timer_at = sched["timers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == "reachOut")
            .unwrap()["at"]
            .as_i64()
            .unwrap();
        let delay = timer_at - daytime_epoch;
        fired_at_ms.push(delay);
        set_clock_advance(&advance_file, delay + 5_000);
        assert!(
            wait_for(LONG, || rig.model.applied().len() == 1
                && rig.onebot_sends().len() == 1),
            "neediness={neediness} reach-out did not fire after advancing to {delay}ms"
        );
    }
    assert!(
        fired_at_ms[0] < fired_at_ms[1] && fired_at_ms[1] < fired_at_ms[2],
        "reach-out intervals must decrease monotonically with neediness 3 < 2 < 1, got: {fired_at_ms:?}"
    );
}

#[test]
fn proactive_unanswered_cap_stops_at_two_and_resets_on_reply_seam3() {
    let daytime_epoch = 1_793_001_600_000; // 2026-10-26 08:00 UTC (16:00 CST)
    let mut rig = Rig::configured("cap-reset", Some(daytime_epoch), |c| {
        c["time"] = json!({"zone": "Asia/Shanghai"});
        c["socialV2"]["proactive"] = json!({
            "enabled": true,
            "checkIntervalMinMs": 60_000,
            "checkIntervalMaxMs": 60_000,
            "idleThresholdMs": 1,
            "probability": 1.0
        });
    });
    let advance_file = rig.root.join("clock-advance-ms");
    rig.clock_advance_file = Some(advance_file.clone());
    set_clock_advance(&advance_file, 0);
    rig.restart_console_at_epoch();
    seed_neediness_persona(&rig.root, 2);
    let mut state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["lastIncomingAt"] = json!(daytime_epoch - 60_000);
    state["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "sender": "阿明", "userId": "1001", "text": "聊会儿", "isSelf": false, "time": daytime_epoch - 60_000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: Some("阿明在干嘛"),
        hold: false,
    });
    rig.start_candidate(vec![]);

    let wait_reach_out_at = |min_at: i64| -> i64 {
        assert!(
            wait_for(Duration::from_secs(10), || {
                fs::read_to_string(rig.root.join("data/schedule-timers.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v["timers"].as_array().cloned())
                    .and_then(|timers| timers.into_iter().find(|t| t["kind"] == "reachOut"))
                    .and_then(|t| t["at"].as_i64())
                    .is_some_and(|at| at > min_at)
            }),
            "hub did not publish ReachOut timer > {min_at}"
        );
        let sched: Value = serde_json::from_str(
            &fs::read_to_string(rig.root.join("data/schedule-timers.json")).unwrap(),
        )
        .unwrap();
        sched["timers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == "reachOut")
            .unwrap()["at"]
            .as_i64()
            .unwrap()
    };

    // Reach-out 1
    let t1 = wait_reach_out_at(daytime_epoch);
    set_clock_advance(&advance_file, (t1 - daytime_epoch) + 5_000);
    assert!(wait_for(LONG, || rig.onebot_sends().len() == 1
        && rig.turn_state(0) == "completed"));

    // Reach-out 2
    let t2 = wait_reach_out_at(t1);
    set_clock_advance(&advance_file, (t2 - daytime_epoch) + 5_000);
    assert!(wait_for(LONG, || rig.onebot_sends().len() == 2
        && rig.turn_state(1) == "completed"));

    // Cap of 2 reached: advancing clock well past interval must NOT trigger a 3rd reach-out
    set_clock_advance(&advance_file, (t2 - daytime_epoch) + 250_000);
    thread::sleep(Duration::from_millis(2000));
    assert_eq!(
        rig.model.applied().len(),
        2,
        "unanswered cap of 2 must stop reach-outs"
    );
    assert_eq!(rig.onebot_sends().len(), 2);

    // Model prompts must NEVER expose the unanswered cap counter or target bookkeeping
    for prompt in rig.model.applied() {
        assert!(
            !prompt.text.contains("unansweredReachOuts"),
            "model prompt leaked unansweredReachOuts"
        );
        assert!(
            !prompt.text.contains("lastReachOutTarget"),
            "model prompt leaked lastReachOutTarget"
        );
        assert!(
            !prompt.text.contains("reachOutPending"),
            "model prompt leaked reachOutPending"
        );
        assert!(
            prompt.text.contains("阿明"),
            "group reach-out must address the specific member 阿明: {}",
            prompt.text
        );
        assert!(
            prompt.text.contains("不要面向整个群"),
            "group reach-out must forbid addressing the whole room: {}",
            prompt.text
        );
    }

    // Unrelated group chatter from another member must NOT reset the unanswered cap
    lock(&rig.gateway)
        .frames
        .push(chatter_event(99000, "大家今天吃什么"));
    assert!(
        wait_for(LONG, || {
            fs::read_to_string(rig.root.join("data/social-v2.json"))
                .unwrap_or_default()
                .contains("大家今天吃什么")
        }),
        "unrelated chatter was not recorded"
    );
    set_clock_advance(&advance_file, (t2 - daytime_epoch) + 400_000);
    thread::sleep(Duration::from_millis(2000));
    assert_eq!(
        rig.model.applied().len(),
        2,
        "unrelated group chatter must not reset unanswered cap"
    );
    assert_eq!(rig.onebot_sends().len(), 2);

    // A non-bot group member answering her (@bot) resets the cap so a 3rd reach-out can fire later
    let reply_frame = mention_event(99001, "在忙呢，刚看到");
    lock(&rig.gateway).frames.push(reply_frame);
    assert!(
        wait_for(LONG, || rig.turn_state(2) == "completed"),
        "member reply turn did not complete"
    );
    let sends_after_reply = rig.onebot_sends().len();

    let t3 = wait_reach_out_at(t2 + 400_000);
    set_clock_advance(&advance_file, (t3 - daytime_epoch) + 5_000);
    assert!(
        wait_for(LONG, || rig.onebot_sends().len() > sends_after_reply),
        "reach-outs must resume after member reply resets unanswered cap"
    );
}

#[test]
fn proactive_quiet_hours_and_empty_group_skip_seam3() {
    // 23:30 Asia/Shanghai (15:30 UTC) -> inside quiet hours 23..8
    let quiet_epoch = 1_793_028_600_000; // 2026-10-26 15:30:00 UTC = 2026-10-26 23:30:00 CST
    let mut rig = Rig::configured("quiet-hours", Some(quiet_epoch), |c| {
        c["time"] = json!({"zone": "Asia/Shanghai"});
        c["socialV2"]["proactive"] = json!({
            "enabled": true,
            "checkIntervalMinMs": 60_000,
            "checkIntervalMaxMs": 60_000,
            "idleThresholdMs": 1,
            "quietStartHour": 23,
            "quietEndHour": 8,
            "probability": 1.0
        });
    });
    let advance_file = rig.root.join("clock-advance-ms");
    rig.clock_advance_file = Some(advance_file.clone());
    set_clock_advance(&advance_file, 0);
    rig.restart_console_at_epoch();
    seed_neediness_persona(&rig.root, 3);
    let mut state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    state["conversations"][GROUP_KEY]["lastIncomingAt"] = json!(quiet_epoch - 60_000);
    state["conversations"][GROUP_KEY]["recentMessages"] = json!([
        {"seq": 1, "sender": "阿明", "userId": "1001", "text": "晚安前聊一句", "isSelf": false, "time": quiet_epoch - 60_000}
    ]);
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: Some("早安呀"),
        hold: false,
    });
    rig.start_candidate(vec![]);

    // Advance 20 min inside quiet hours (23:50 CST): must NOT fire
    set_clock_advance(&advance_file, 1_200_000);
    thread::sleep(Duration::from_millis(2000));
    assert!(
        rig.model.applied().is_empty(),
        "quiet hours must block reach-outs"
    );

    // Advance past 08:00 CST (next morning 08:05 CST = +8h35m = 30_900_000ms): fires!
    set_clock_advance(&advance_file, 30_900_000);
    assert!(
        wait_for(LONG, || rig.onebot_sends().len() == 1),
        "reach-out must fire once quiet hours end"
    );

    // Empty group (no recent non-bot messages and no impressions) must skip reach-out
    let daytime_epoch = 1_793_001_600_000;
    let mut empty_rig = Rig::configured("empty-group", Some(daytime_epoch), |c| {
        c["time"] = json!({"zone": "Asia/Shanghai"});
        c["socialV2"]["proactive"] = json!({
            "enabled": true,
            "checkIntervalMinMs": 60_000,
            "checkIntervalMaxMs": 60_000,
            "idleThresholdMs": 1,
            "probability": 1.0
        });
    });
    let empty_adv = empty_rig.root.join("clock-advance-ms");
    empty_rig.clock_advance_file = Some(empty_adv.clone());
    set_clock_advance(&empty_adv, 0);
    empty_rig.restart_console_at_epoch();
    seed_neediness_persona(&empty_rig.root, 3);
    empty_rig.model.set_plan(Plan {
        send: Some("有人吗"),
        hold: false,
    });
    empty_rig.start_candidate(vec![]);
    assert!(
        wait_for(Duration::from_secs(10), || {
            fs::read_to_string(empty_rig.root.join("candidate-out.log"))
                .unwrap_or_default()
                .contains("[her] connected")
        }),
        "empty-group candidate did not connect"
    );
    thread::sleep(Duration::from_millis(1000));
    set_clock_advance(&empty_adv, 120_000);
    thread::sleep(Duration::from_millis(2000));
    assert!(
        empty_rig.model.applied().is_empty(),
        "empty group with no eligible recent/known person must skip reach-out"
    );
}

#[test]
fn private_chat_neediness_and_unanswered_cap_reset_seam3() {
    let daytime_epoch = 1_793_001_600_000; // 2026-10-26 08:00 UTC (16:00 CST)
    let mut rig = Rig::configured("private-cap", Some(daytime_epoch), |c| {
        c["time"] = json!({"zone": "Asia/Shanghai"});
        c["allow"]["private"] = json!([7001]);
        c["socialV2"]["proactive"] = json!({
            "enabled": true,
            "checkIntervalMinMs": 60_000,
            "checkIntervalMaxMs": 60_000,
            "idleThresholdMs": 1,
            "probability": 1.0
        });
    });
    let advance_file = rig.root.join("clock-advance-ms");
    rig.clock_advance_file = Some(advance_file.clone());
    set_clock_advance(&advance_file, 0);
    rig.restart_console_at_epoch();
    seed_neediness_persona(&rig.root, 2);
    let mut state: Value =
        serde_json::from_slice(&fs::read(rig.root.join("data/social-v2.json")).unwrap()).unwrap();
    if let Some(convs) = state["conversations"].as_object_mut() {
        convs.remove(GROUP_KEY);
    }
    state["conversations"]["private:7001"] = json!({
        "kind": "private",
        "lastIncomingAt": daytime_epoch - 60_000,
        "recentMessages": [
            {"seq": 1, "sender": "小北", "userId": "7001", "text": "在干嘛", "isSelf": false, "time": daytime_epoch - 60_000}
        ],
        "memberNames": {"7001": "小北"}
    });
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.model.set_plan(Plan {
        send: Some("在摸鱼呢"),
        hold: false,
    });
    rig.start_candidate_groups(vec![], "private:7001");

    let private_sends = |rig: &Rig| -> usize {
        lock(&rig.gateway)
            .sends
            .iter()
            .filter(|body| body["user_id"] == 7001)
            .count()
    };
    let wait_reach_out_at = |min_at: i64| -> i64 {
        assert!(
            wait_for(Duration::from_secs(10), || {
                fs::read_to_string(rig.root.join("data/schedule-timers.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v["timers"].as_array().cloned())
                    .and_then(|timers| {
                        timers.into_iter().find(|t| {
                            t["kind"] == "reachOut" && t["conversation"] == "private:7001"
                        })
                    })
                    .and_then(|t| t["at"].as_i64())
                    .is_some_and(|at| at > min_at)
            }),
            "hub did not publish private ReachOut timer > {min_at}"
        );
        let sched: Value = serde_json::from_str(
            &fs::read_to_string(rig.root.join("data/schedule-timers.json")).unwrap(),
        )
        .unwrap();
        sched["timers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == "reachOut" && t["conversation"] == "private:7001")
            .unwrap()["at"]
            .as_i64()
            .unwrap()
    };

    // Private reach-out 1 & 2
    let t1 = wait_reach_out_at(daytime_epoch);
    set_clock_advance(&advance_file, (t1 - daytime_epoch) + 5_000);
    assert!(wait_for(LONG, || private_sends(&rig) == 1
        && rig.turn_state(0) == "completed"));

    let t2 = wait_reach_out_at(t1);
    set_clock_advance(&advance_file, (t2 - daytime_epoch) + 5_000);
    assert!(wait_for(LONG, || private_sends(&rig) == 2
        && rig.turn_state(1) == "completed"));

    // Cap of 2 stops further private reach-outs
    set_clock_advance(&advance_file, (t2 - daytime_epoch) + 250_000);
    thread::sleep(Duration::from_millis(2000));
    assert_eq!(
        rig.model.applied().len(),
        2,
        "private unanswered cap of 2 must stop reach-outs"
    );
    assert_eq!(private_sends(&rig), 2);

    for prompt in rig.model.applied() {
        assert!(
            !prompt.text.contains("unansweredReachOuts"),
            "private prompt leaked unansweredReachOuts"
        );
        assert!(
            !prompt.text.contains("lastReachOutTarget"),
            "private prompt leaked lastReachOutTarget"
        );
        assert!(
            !prompt.text.contains("reachOutPending"),
            "private prompt leaked reachOutPending"
        );
        assert!(
            !prompt.text.contains("不要面向整个群"),
            "private reach-out must not use group room instruction"
        );
    }

    // Target user replies in private chat -> resets cap so reach-out resumes
    lock(&rig.gateway)
        .frames
        .push(private_message(7001, 99101, "刚忙完，怎么啦"));
    assert!(
        wait_for(LONG, || rig.turn_state(2) == "completed"),
        "private reply turn did not complete"
    );
    let sends_after_reply = private_sends(&rig);

    let t3 = wait_reach_out_at(t2 + 250_000);
    set_clock_advance(&advance_file, (t3 - daytime_epoch) + 5_000);
    assert!(
        wait_for(LONG, || private_sends(&rig) > sends_after_reply),
        "private reach-outs must resume after target reply resets cap"
    );
}
