//! Integration tests for generic OneBot v11 gateway adapter mode (`gateway.kind = "onebot11"`).
//!
//! Verifies against real `her` and `her-cli` binaries using only loopback fake HTTP/WS servers
//! and disposable runtime roots (no real QQ, NapCat, LLOneBot, SnowLuma, DSH, or model services).

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

mod support;

use support::ports::{reserve, start_console, OwnedChild};
use support::runtime::RuntimeRoot;
use support::wait::wait_until;

const CONSOLE_TOKEN: &str = "onebot11-console-token-fixture";
const HTTP_TOKEN: &str = "synthetic-ob11-http";
const WS_TOKEN: &str = "synthetic-ob11-ws";
const DECOY_TOKEN: &str = "decoy-snowluma-home-token";
const OWNER_QQ: i64 = 7001;
const SELF_ID: i64 = 9001;
const GROUP_ID: i64 = 420042;

#[derive(Debug, Clone)]
struct RecordedHttpRequest {
    path: String,
    auth: Option<String>,
}

struct OneBot11HttpServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    status_reply: Arc<Mutex<Value>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl OneBot11HttpServer {
    fn start(initial_status: Value) -> Self {
        let listener = reserve().into_listener();
        listener
            .set_nonblocking(true)
            .expect("nonblocking ob11 http");
        let port = listener.local_addr().expect("ob11 http addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let status_reply = Arc::new(Mutex::new(initial_status));
        let stop = Arc::new(AtomicBool::new(false));
        let (req_ref, status_ref, stop_ref) =
            (requests.clone(), status_reply.clone(), stop.clone());
        let worker = thread::spawn(move || {
            while !stop_ref.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let req_ref = req_ref.clone();
                        let status_ref = status_ref.clone();
                        thread::spawn(move || handle_ob11_http(stream, &req_ref, &status_ref));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            requests,
            status_reply,
            stop,
            worker: Some(worker),
        }
    }

    fn set_status(&self, reply: Value) {
        *self.status_reply.lock().unwrap() = reply;
    }

    fn requests(&self) -> Vec<RecordedHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for OneBot11HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_http(stream: &mut TcpStream) -> Option<RecordedHttpRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let _method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut len = 0usize;
    let mut auth = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(RecordedHttpRequest { path, auth })
}

fn handle_ob11_http(
    mut stream: TcpStream,
    requests: &Mutex<Vec<RecordedHttpRequest>>,
    status_reply: &Mutex<Value>,
) {
    let Some(req) = read_http(&mut stream) else {
        return;
    };
    requests.lock().unwrap().push(req.clone());

    let expected = format!("Bearer {HTTP_TOKEN}");
    let (code, body) = if req.auth.as_deref() != Some(expected.as_str()) {
        (
            401,
            json!({"status":"failed","retcode":1403,"wording":"unauthorized"}),
        )
    } else {
        match req.path.as_str() {
            "/get_status" => (200, status_reply.lock().unwrap().clone()),
            "/get_login_info" => (
                200,
                json!({"status":"ok","retcode":0,"data":{"user_id":SELF_ID,"nickname":"ob11-bot"}}),
            ),
            "/get_group_member_info" => (
                200,
                json!({"status":"ok","retcode":0,"data":{"group_id":GROUP_ID,"user_id":SELF_ID,"card":"ob11-card"}}),
            ),
            "/get_group_msg_history" => (
                200,
                json!({"status":"ok","retcode":0,"data":{"messages":[]}}),
            ),
            "/send_group_msg" => (
                200,
                json!({"status":"ok","retcode":0,"data":{"message_id":91001}}),
            ),
            _ => (
                404,
                json!({"status":"failed","retcode":1404,"wording":"unknown action"}),
            ),
        }
    };
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

struct DecoyWebUiServer {
    url: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl DecoyWebUiServer {
    fn start() -> Self {
        let listener = reserve().into_listener();
        listener.set_nonblocking(true).expect("nonblocking decoy");
        let port = listener.local_addr().expect("decoy addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (hits_ref, stop_ref) = (hits.clone(), stop.clone());
        let worker = thread::spawn(move || {
            while !stop_ref.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_ref.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 256];
                        let _ = stream.read(&mut buf);
                        let body = r#"{"list":[{"pid":123,"path":"C:/QQ.exe","injected":true,"connected":true,"loggedIn":false,"status":"loaded"}]}"#;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}"),
            hits,
            stop,
            worker: Some(worker),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for DecoyWebUiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct OneBot11WsServer {
    url: String,
    auth_headers: Arc<Mutex<Vec<Option<String>>>>,
    connections: Arc<AtomicUsize>,
    close_first: Arc<AtomicBool>,
    reject_reconnects: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl OneBot11WsServer {
    fn start() -> Self {
        let listener = reserve().into_listener();
        listener.set_nonblocking(true).expect("nonblocking ob11 ws");
        let port = listener.local_addr().expect("ob11 ws addr").port();
        let auth_headers = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let close_first = Arc::new(AtomicBool::new(false));
        let reject_reconnects = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (auth_ref, conn_ref, close_ref, reject_ref, stop_ref) = (
            auth_headers.clone(),
            connections.clone(),
            close_first.clone(),
            reject_reconnects.clone(),
            stop.clone(),
        );
        let worker = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("ob11 ws runtime");
            rt.block_on(async move {
                let listener =
                    tokio::net::TcpListener::from_std(listener).expect("tokio ws listener");
                while !stop_ref.load(Ordering::SeqCst) {
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let Ok(Ok((socket, _))) = accept else {
                        continue;
                    };
                    if reject_ref.load(Ordering::SeqCst) {
                        drop(socket);
                        continue;
                    }
                    let idx = conn_ref.fetch_add(1, Ordering::SeqCst);
                    let auth_slot = Arc::new(Mutex::new(None::<String>));
                    let slot = auth_slot.clone();
                    #[allow(clippy::result_large_err)]
                    let Ok(mut ws) =
                        accept_hdr_async(socket, move |req: &Request, resp: Response| {
                            *slot.lock().unwrap() = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            Ok(resp)
                        })
                        .await
                    else {
                        continue;
                    };
                    auth_ref
                        .lock()
                        .unwrap()
                        .push(auth_slot.lock().unwrap().clone());

                    if let Ok(Some(Ok(Message::Text(txt)))) =
                        tokio::time::timeout(Duration::from_secs(5), ws.next()).await
                    {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if v["action"] == "get_login_info" {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({
                                            "status": "ok",
                                            "retcode": 0,
                                            "echo": v["echo"],
                                            "data": {"user_id": SELF_ID, "nickname": "ob11-bot"}
                                        })
                                        .to_string(),
                                    ))
                                    .await;
                            }
                        }
                    }

                    if idx == 0 {
                        let _ = ws
                            .send(Message::Text(
                                json!({
                                    "post_type": "meta_event",
                                    "meta_event_type": "heartbeat",
                                    "time": 1_700_000_000,
                                    "self_id": SELF_ID,
                                    "status": {"online": true}
                                })
                                .to_string(),
                            ))
                            .await;
                        let _ = ws
                            .send(Message::Text(
                                json!({
                                    "post_type": "message",
                                    "message_type": "group",
                                    "group_id": GROUP_ID,
                                    "user_id": OWNER_QQ,
                                    "self_id": SELF_ID,
                                    "message_id": 50001,
                                    "raw_message": "/status",
                                    "message": [{"type": "text", "data": {"text": "/status"}}],
                                    "sender": {"nickname": "owner"}
                                })
                                .to_string(),
                            ))
                            .await;

                        while !stop_ref.load(Ordering::SeqCst) && !close_ref.load(Ordering::SeqCst)
                        {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        let _ = ws.send(Message::Close(None)).await;
                    } else {
                        while !stop_ref.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        let _ = ws.send(Message::Close(None)).await;
                    }
                }
            });
        });
        Self {
            url: format!("ws://127.0.0.1:{port}"),
            auth_headers,
            connections,
            close_first,
            reject_reconnects,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for OneBot11WsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn hidden_cmd(exe: &str) -> Command {
    let mut cmd = Command::new(exe);
    support::hide_window(&mut cmd);
    cmd.env_remove("HER_RUNTIME_ROOT");
    cmd
}

fn http_get_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))
            .expect("connect console");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nx-console-token: {CONSOLE_TOKEN}\r\nConnection: close\r\n\r\n"
    )
    .expect("write console request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read console reply");
    let (head, body) = raw.split_once("\r\n\r\n").expect("http split");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("http status");
    (status, serde_json::from_str(body).expect("json body"))
}

fn http_get_public_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))
            .expect("connect console");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("write public console request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read public reply");
    let (head, body) = raw.split_once("\r\n\r\n").expect("http split");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("http status");
    (status, serde_json::from_str(body).expect("json body"))
}

fn assert_running(root: &Path) -> (i32, Value) {
    let out = hidden_cmd(env!("CARGO_BIN_EXE_her-cli"))
        .args(["lifecycle", "assert-running", "--runtime-root"])
        .arg(root)
        .stdin(Stdio::null())
        .output()
        .expect("run assert-running");
    let code = out.status.code().unwrap_or(-1);
    let body: Value = serde_json::from_slice(&out.stdout).expect("assert-running json");
    (code, body)
}

fn disabled_tasks() -> Value {
    let mut tasks = json!({});
    for task in [
        "watchdog",
        "console-restart",
        "start-all",
        "memory-digest",
        "memory-digest-check",
        "backup",
        "memory-backup",
        "memory-restore-test",
    ] {
        tasks[task] = json!({"enabled": false});
    }
    tasks
}

#[test]
fn onebot11_fallback_adapter_e2e() {
    let root = RuntimeRoot::new("onebot11-e2e");
    let decoy_home = root.join("decoy-snowluma-home");
    fs::create_dir_all(decoy_home.join("config")).unwrap();
    fs::write(
        decoy_home.join("config/onebot_99999.json"),
        json!({
            "networks": {
                "httpServers": [{"accessToken": DECOY_TOKEN, "host": "127.0.0.1", "port": 3000}],
                "wsServers": [{"accessToken": DECOY_TOKEN, "host": "127.0.0.1", "port": 3001}]
            }
        })
        .to_string(),
    )
    .unwrap();

    let ob_http = OneBot11HttpServer::start(json!({
        "status": "ok",
        "retcode": 0,
        "data": {"online": true, "good": true}
    }));
    let ob_ws = OneBot11WsServer::start();
    let decoy_webui = DecoyWebUiServer::start();

    fs::write(
        root.join("data/social-v2.json"),
        json!({"conversations": {}}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("data/mode.json"),
        json!({"mode": "chat"}).to_string(),
    )
    .unwrap();
    fs::write(root.join("data/snowluma-webui-token"), "decoy-webui-token").unwrap();
    support::write_dependencies(&root, "http://127.0.0.1:1", &ob_http.url, Some(&ob_ws.url));

    let mut config = json!({
        "consoleToken": CONSOLE_TOKEN,
        "consolePort": 0,
        "ownerQQ": OWNER_QQ,
        "allow": {"groups": [GROUP_ID], "private": []},
        "gateway": {
            "kind": "onebot11",
            "accessToken": HTTP_TOKEN,
            "wsAccessToken": WS_TOKEN
        },
        "snowluma": {
            "webuiUrl": decoy_webui.url,
            "homeDir": decoy_home
        },
        "tasks": disabled_tasks(),
        "backends": {"mcpRustBridge": false},
        "rollout": {"rustGroups": []}
    });

    let (console_child, console_port) = start_console(Duration::from_secs(15), |port| {
        config["consolePort"] = json!(port);
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        hidden_cmd(env!("CARGO_BIN_EXE_her"))
            .args(["--console-serve", "--console-port", &port.to_string()])
            .arg("--runtime-root")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn console")
    });
    config["consolePort"] = json!(console_port);
    let _console = OwnedChild(console_child);

    let _supervisor = OwnedChild(
        hidden_cmd(env!("CARGO_BIN_EXE_her"))
            .arg("supervise")
            .arg("--runtime-root")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn supervisor"),
    );

    let mut last_status = Value::Null;
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
            let out = hidden_cmd(env!("CARGO_BIN_EXE_her-cli"))
                .args(["lifecycle", "status", "--runtime-root"])
                .arg(root.path())
                .stdin(Stdio::null())
                .output()
                .ok();
            last_status = out
                .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
                .unwrap_or(Value::Null);
            last_status["owners"]["console"]["state"] == "held"
                && last_status["owners"]["console"]["owner"].is_object()
                && last_status["owners"]["supervisor"]["state"] == "held"
                && last_status["owners"]["supervisor"]["owner"].is_object()
        }),
        "owners did not become ready: {last_status}"
    );

    // 1. assert-running passes with standard OneBot v11 `get_status` (good: true AND good omitted),
    // and fails cleanly when online: false or good: false.
    let (code, verdict) = assert_running(&root);
    assert_eq!(code, 0, "good=true verdict: {verdict}");
    assert_eq!(verdict["parts"]["snowluma"]["verdict"], "pass", "{verdict}");

    ob_http.set_status(json!({"status": "ok", "retcode": 0, "data": {"online": true}}));
    let (code, verdict) = assert_running(&root);
    assert_eq!(
        code, 0,
        "omitted good must pass in onebot11 mode: {verdict}"
    );

    ob_http.set_status(json!({"status": "ok", "retcode": 0, "data": {"online": false}}));
    let (code, verdict) = assert_running(&root);
    assert_eq!(code, 1, "online=false must fail: {verdict}");

    ob_http
        .set_status(json!({"status": "ok", "retcode": 0, "data": {"online": true, "good": false}}));
    let (code, verdict) = assert_running(&root);
    assert_eq!(code, 1, "good=false must fail: {verdict}");

    // 2. GET /api/qq/login returns logged-in on online: true and unknown (never needs-login) on online: false,
    // with 0 requests to decoy snowluma.webuiUrl.
    ob_http.set_status(json!({"status": "ok", "retcode": 0, "data": {"online": true}}));
    let (status, login) = http_get_json(console_port, "/api/qq/login");
    assert_eq!(status, 200);
    assert_eq!(
        login,
        json!({"ok": true, "state": "logged-in", "processes": []})
    );

    ob_http.set_status(json!({"status": "ok", "retcode": 0, "data": {"online": false}}));
    let (status, login) = http_get_json(console_port, "/api/qq/login");
    assert_eq!(status, 200);
    assert_eq!(
        login,
        json!({"ok": true, "state": "unknown", "processes": []})
    );
    assert_eq!(
        decoy_webui.hits(),
        0,
        "onebot11 mode must never hit snowluma.webuiUrl"
    );

    // 3. Live bridge connects with wsAccessToken, sends HTTP actions with accessToken,
    // reconnects cleanly on WS close without SnowLuma token-heal, and publishes dependency-health.json.
    ob_http.set_status(json!({"status": "ok", "retcode": 0, "data": {"online": true}}));
    let _live = OwnedChild(
        hidden_cmd(env!("CARGO_BIN_EXE_her"))
            .args([
                "--live",
                "--live-groups",
                &format!("group:{GROUP_ID}"),
                "--console-port",
                &console_port.to_string(),
            ])
            .arg("--runtime-root")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn live bridge"),
    );

    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            ob_http
                .requests()
                .iter()
                .any(|r| r.path == "/send_group_msg")
        }),
        "live bridge did not send /send_group_msg; seen={:?}",
        ob_http.requests()
    );

    // Close the first WS connection and verify clean reconnect without SnowLuma token-heal.
    ob_ws.close_first.store(true, Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            ob_ws.connections.load(Ordering::SeqCst) >= 2
        }),
        "live bridge did not reconnect after WS close"
    );

    let ws_auths = ob_ws.auth_headers.lock().unwrap().clone();
    assert!(ws_auths.len() >= 2, "{ws_auths:?}");
    for auth in &ws_auths {
        assert_eq!(auth.as_deref(), Some(format!("Bearer {WS_TOKEN}").as_str()));
    }

    let http_reqs = ob_http.requests();
    assert!(http_reqs.iter().any(|r| r.path == "/send_group_msg"));
    for req in &http_reqs {
        assert_eq!(
            req.auth.as_deref(),
            Some(format!("Bearer {HTTP_TOKEN}").as_str()),
            "unexpected HTTP auth for {}: {:?}",
            req.path,
            req.auth
        );
        assert_ne!(
            req.auth.as_deref(),
            Some(format!("Bearer {DECOY_TOKEN}").as_str()),
            "decoy SnowLuma home token must never be used"
        );
    }

    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
            fs::read_to_string(root.join("data/dependency-health.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| v["snowluma"]["gatewayKind"] == "onebot11")
        }),
        "dependency-health.json missing gatewayKind=onebot11"
    );

    let run_record = fs::read_to_string(root.join("data/run-record.jsonl")).unwrap_or_default();
    assert!(
        !run_record.contains("\"token-heal\""),
        "onebot11 mode must not run SnowLuma token-heal: {run_record}"
    );
    assert_eq!(decoy_webui.hits(), 0, "decoy WebUI must remain untouched");
}

#[test]
fn t570_onebot11_readiness_fails_on_disconnect_and_recovers_on_reconnect() {
    let root = RuntimeRoot::new("t570-ob11-readiness");
    let ob_http = OneBot11HttpServer::start(json!({
        "status": "ok",
        "retcode": 0,
        "data": {"online": true}
    }));
    let ob_ws = OneBot11WsServer::start();

    fs::write(
        root.join("data/social-v2.json"),
        json!({"conversations": {}}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("data/mode.json"),
        json!({"mode": "chat"}).to_string(),
    )
    .unwrap();
    support::write_dependencies(&root, "http://127.0.0.1:1", &ob_http.url, Some(&ob_ws.url));

    let mut config = json!({
        "consoleToken": CONSOLE_TOKEN,
        "consolePort": 0,
        "ownerQQ": OWNER_QQ,
        "allow": {"groups": [GROUP_ID], "private": []},
        "gateway": {
            "kind": "onebot11",
            "accessToken": HTTP_TOKEN,
            "wsAccessToken": WS_TOKEN
        },
        "tasks": disabled_tasks(),
        "backends": {"mcpRustBridge": false},
        "rollout": {"rustGroups": []}
    });

    let (console_child, console_port) = start_console(Duration::from_secs(15), |port| {
        config["consolePort"] = json!(port);
        fs::write(root.join("config/config.json"), config.to_string()).unwrap();
        hidden_cmd(env!("CARGO_BIN_EXE_her"))
            .args(["--console-serve", "--console-port", &port.to_string()])
            .arg("--runtime-root")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn console")
    });
    let _console = OwnedChild(console_child);

    let _live = OwnedChild(
        hidden_cmd(env!("CARGO_BIN_EXE_her"))
            .args([
                "--live",
                "--live-groups",
                &format!("group:{GROUP_ID}"),
                "--console-port",
                &console_port.to_string(),
            ])
            .arg("--runtime-root")
            .arg(root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn live bridge"),
    );

    // 1. Connected + logged in => /api/health & /api/status report onebot11 ready=true.
    let mut last_health = Value::Null;
    let mut last_status_ep = Value::Null;
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            let (hc, hb) = http_get_public_json(console_port, "/api/health");
            let (sc, sb) = http_get_json(console_port, "/api/status");
            last_health = hb.clone();
            last_status_ep = sb.clone();
            hc == 200
                && sc == 200
                && hb["gateway"]["gatewayKind"] == "onebot11"
                && hb["gateway"]["connected"] == true
                && hb["gateway"]["ready"] == true
                && sb["gateway"]["ready"] == true
                && sb["snowluma"]["ready"] == true
        }),
        "initial readiness did not turn true: health={last_health} status={last_status_ep}"
    );

    // 2. Disconnect WS and temporarily reject reconnects => readiness must fail promptly.
    ob_ws.reject_reconnects.store(true, Ordering::SeqCst);
    ob_ws.close_first.store(true, Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            let (_, hb) = http_get_public_json(console_port, "/api/health");
            let (_, sb) = http_get_json(console_port, "/api/status");
            last_health = hb.clone();
            last_status_ep = sb.clone();
            hb["gateway"]["connected"] == false
                && hb["gateway"]["ready"] == false
                && sb["gateway"]["connected"] == false
                && sb["gateway"]["ready"] == false
                && sb["snowluma"]["ready"] == false
        }),
        "disconnected gateway did not fail readiness: health={last_health} status={last_status_ep}"
    );

    // 3. Allow reconnect => readiness recovers to true.
    ob_ws.reject_reconnects.store(false, Ordering::SeqCst);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(25), || {
            let (_, hb) = http_get_public_json(console_port, "/api/health");
            let (_, sb) = http_get_json(console_port, "/api/status");
            last_health = hb.clone();
            last_status_ep = sb.clone();
            ob_ws.connections.load(Ordering::SeqCst) >= 2
                && hb["gateway"]["connected"] == true
                && hb["gateway"]["ready"] == true
                && sb["gateway"]["connected"] == true
                && sb["gateway"]["ready"] == true
                && sb["snowluma"]["ready"] == true
        }),
        "reconnected gateway did not recover readiness: health={last_health} status={last_status_ep}"
    );
}
