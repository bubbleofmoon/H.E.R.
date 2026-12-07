//! Ticket 25 external-behaviour acceptance: dependency recovery, the candidate chain and the administrator alerts, against
//! real `her` processes (live bridge + console) and the fault-injecting fake OneBot/model world of
//! `her/tests/fixtures/fake-world.mjs`. Each test runs one case of `her/tests/fixtures/dependency-recovery-cases.mjs` (Node) and
//! passes only when that case printed `PASS <case>` and exited 0; a missing Node or a failed assertion is a failure, never
//! a skip. The fault seam of the crash case exists only in a `--features parity-clock` build, so run this target as
//!
//!   cargo test --test dependency_recovery_e2e --features parity-clock -- --test-threads=1
//!
//! No real QQ or model endpoint is contacted; every run uses synthetic roots under the system temp directory.

mod support;

use std::path::PathBuf;
use std::process::Command;

fn run_case(case: &str) {
    let candidate = env!("CARGO_BIN_EXE_her");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/dependency-recovery-cases.mjs");
    let out = crate::support::install_root::development_root(std::env::temp_dir().join(format!(
        "her-dependency-recovery-{}-{case}",
        std::process::id()
    )));
    let output = Command::new("node")
        .arg(&script)
        .args(["--candidate", candidate, "--case", case, "--out"])
        .arg(&out)
        .output()
        .expect("node must be installed to run the dependency recovery cases");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success()
            && stdout
                .lines()
                .any(|l| l.starts_with(&format!("PASS {case}"))),
        "case {case} did not pass (exit {:?})\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        output.status.code()
    );
    let _ = std::fs::remove_dir_all(out);
}

macro_rules! cases {
    ($($test:ident => $case:expr),+ $(,)?) => { $(#[test] fn $test() { run_case($case); })+ };
}

cases! {
    rust_world_native_console_transport => "rust-world-native-console-transport",
    a_reply_timeout_never_redelivers_the_prompt_to_the_next_candidate => "turn-timeout-never-redelivers-the-prompt",
    a_stale_model_error_note_never_hides_a_later_different_failure => "a-stale-model-error-note-does-not-hide-a-later-different-failure",
    a_model_error_fails_over_alerts_the_owner_and_leaks_nothing => "model-error-fails-over-with-alerts-and-no-leaks",
    every_candidate_failing_sends_one_content_free_owner_alert => "all-candidates-fail-exhausted-alert-and-texts",
    a_second_failover_step_alert_inside_a_minute_is_deduplicated => "second-failover-step-alert-is-deduplicated-inside-a-minute",
    the_failover_retry_cap_holds_across_messages_and_the_degraded_candidate_is_sticky => "retry-cap-holds-across-messages-and-the-degraded-candidate-is-sticky",
    startup_failures_are_on_the_run_record_before_the_console_and_served_behind_the_token => "startup-failure-is-on-the-run-record-and-served-behind-the-token",
    a_long_gateway_outage_is_paced_by_backoff_not_a_storm => "gateway-reconnects-back_off-instead-of-storming",
    a_stale_snowluma_token_is_healed_into_the_selected_config_only => "snowluma-token-self-heal-writes-only-the-selected-config",
    follow_discovered_endpoint_false_never_persists_the_endpoint => "snowluma-follow-discovered-endpoint-false-never-writes-the-endpoint",
    a_crash_after_a_turn_ended_resumed_is_visible_and_never_reruns_it => "a-crash-after-a-turn-ended-resumed-is-visible-and-never-reruns-it",
}

#[test]
fn t570_snowluma_heal_interrupted_before_config_mirror_recovers_on_restart() {
    use futures_util::{SinkExt, StreamExt};
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    struct WsAttempt {
        phase: u8,
        auth: String,
        accepted: bool,
    }

    struct PrefixedStream {
        prefix: std::io::Cursor<Vec<u8>>,
        inner: tokio::net::TcpStream,
    }

    impl tokio::io::AsyncRead for PrefixedStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let pos = self.prefix.position() as usize;
            let len = self.prefix.get_ref().len();
            if pos < len {
                let n = std::cmp::min(buf.remaining(), len - pos);
                buf.put_slice(&self.prefix.get_ref()[pos..pos + n]);
                self.prefix.set_position((pos + n) as u64);
                return std::task::Poll::Ready(Ok(()));
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for PrefixedStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    const STALE_TOKEN: &str = "stale-token-570-secret";
    const HEALED_TOKEN: &str = "healed-token-570-secret";

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let phase = Arc::new(AtomicU8::new(1));
    let ws_attempts: Arc<Mutex<Vec<WsAttempt>>> = Arc::new(Mutex::new(Vec::new()));
    let phase2_ws_ok = Arc::new(AtomicUsize::new(0));

    let (port, shutdown_tx) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake snowluma");
        let port = listener.local_addr().expect("local addr").port();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        let phase_c = Arc::clone(&phase);
        let ws_attempts_c = Arc::clone(&ws_attempts);
        let phase2_ws_ok_c = Arc::clone(&phase2_ws_ok);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let phase_conn = phase_c.clone();
                        let attempts_conn = ws_attempts_c.clone();
                        let p2_ok_conn = phase2_ws_ok_c.clone();
                        tokio::spawn(async move {
                            let mut buf = Vec::with_capacity(4096);
                            let mut tmp = [0u8; 1024];
                            let header_end = loop {
                                match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                            break pos + 4;
                                        }
                                        if buf.len() > 64 * 1024 {
                                            return;
                                        }
                                    }
                                }
                            };
                            let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                            let mut is_ws = false;
                            let mut auth = String::new();
                            let mut content_length = 0usize;
                            for line in header_text.lines() {
                                let lower = line.to_ascii_lowercase();
                                if lower.starts_with("upgrade:") && lower.contains("websocket") {
                                    is_ws = true;
                                } else if lower.starts_with("authorization:") {
                                    auth = line.split_once(':').map(|(_, v)| v.trim().to_string()).unwrap_or_default();
                                } else if lower.starts_with("content-length:") {
                                    if let Some((_, v)) = line.split_once(':') {
                                        content_length = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                            if is_ws {
                                let cur_phase = phase_conn.load(Ordering::SeqCst);
                                let expected_auth = format!("Bearer {HEALED_TOKEN}");
                                let accepted = auth == expected_auth;
                                attempts_conn.lock().expect("lock attempts").push(WsAttempt {
                                    phase: cur_phase,
                                    auth,
                                    accepted,
                                });
                                if !accepted {
                                    let _ = stream
                                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                    let _ = stream.shutdown().await;
                                    return;
                                }
                                let prefixed = PrefixedStream {
                                    prefix: std::io::Cursor::new(buf),
                                    inner: stream,
                                };
                                if let Ok(mut ws) = tokio_tungstenite::accept_async(prefixed).await {
                                    if cur_phase == 2 {
                                        p2_ok_conn.fetch_add(1, Ordering::SeqCst);
                                    }
                                    while let Some(Ok(msg)) = ws.next().await {
                                        if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
                                            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) {
                                                let echo = req.get("echo").cloned().unwrap_or(serde_json::Value::Null);
                                                let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("");
                                                let data = if action == "get_status" {
                                                    serde_json::json!({ "online": true, "good": true })
                                                } else {
                                                    serde_json::json!({ "user_id": 401, "nickname": "test-bot" })
                                                };
                                                let reply = serde_json::json!({
                                                    "status": "ok",
                                                    "retcode": 0,
                                                    "data": data,
                                                    "echo": echo,
                                                });
                                                if ws.send(tokio_tungstenite::tungstenite::Message::Text(reply.to_string())).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                return;
                            }

                            while buf.len() < header_end + content_length {
                                match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            if auth == format!("Bearer {HEALED_TOKEN}") {
                                let body = serde_json::json!({
                                    "status": "ok",
                                    "retcode": 0,
                                    "data": { "user_id": 401, "nickname": "test-bot" }
                                })
                                .to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                            } else {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .await;
                            }
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });
        (port, tx)
    });

    let candidate = PathBuf::from(env!("CARGO_BIN_EXE_her"));
    let root = crate::support::install_root::development_root(
        std::env::temp_dir().join(format!("her-t570-heal-interrupted-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["config", "data", "resources", "logs"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir root subdir");
    }
    let snowluma_home = root.join("snowluma-home");
    std::fs::create_dir_all(snowluma_home.join("config")).expect("mkdir snowluma config");
    let onebot_cfg = serde_json::json!({
        "networks": {
            "httpServers": [{ "accessToken": HEALED_TOKEN, "host": "127.0.0.1", "port": port }],
            "wsServers": [{ "accessToken": HEALED_TOKEN, "host": "127.0.0.1", "port": port }]
        }
    });
    std::fs::write(
        snowluma_home.join("config").join("onebot_401.json"),
        serde_json::to_string_pretty(&onebot_cfg).expect("serialize onebot cfg"),
    )
    .expect("write onebot cfg");

    let initial_cfg = serde_json::json!({
        "ownerQQ": 8808,
        "allow": { "private": ["8808"], "groups": [420042] },
        "snowluma": {
            "accessToken": STALE_TOKEN,
            "homeDir": snowluma_home,
            "httpUrl": format!("http://127.0.0.1:{port}"),
            "wsUrl": format!("ws://127.0.0.1:{port}")
        },
        "harness": { "apiBaseUrl": "http://127.0.0.1:1", "model": "m" },
        "bot": { "reconnect": true },
        "consoleToken": "parity-console-token"
    });
    let cfg_path = root.join("config").join("config.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&initial_cfg).expect("serialize initial cfg"),
    )
    .expect("write initial cfg");
    std::fs::write(
        root.join("config").join("harness-api-key"),
        "fixture-harness-key",
    )
    .expect("write harness key");
    std::fs::write(
        root.join("data").join("mode.json"),
        r#"{"mode":"reserved2"}"#,
    )
    .expect("write mode");
    std::fs::write(
        root.join("data").join("social-v2.json"),
        r#"{"conversations":{}}"#,
    )
    .expect("write social-v2");
    let deps_doc = serde_json::json!({
        "model": "http://127.0.0.1:1",
        "onebot": format!("http://127.0.0.1:{port}"),
        "onebot_ws": format!("ws://127.0.0.1:{port}")
    });
    std::fs::write(
        root.join("dependencies.json"),
        serde_json::to_string_pretty(&deps_doc).expect("serialize dependencies.json"),
    )
    .expect("write dependencies.json");

    // Pick an unused console port string (live process takes --console-port but does not bind console itself).
    let console_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        l.local_addr().expect("addr").port()
    };

    // Phase 1: fault between Step 1 (settings.db commit) and Step 2 (config.json mirror).
    let mut cmd1 = Command::new(&candidate);
    cmd1.current_dir(&root)
        .args([
            "--runtime-root",
            root.to_str().expect("root utf8"),
            "--live",
            "--live-groups",
            "group:420042",
            "--console-port",
            &console_port.to_string(),
        ])
        .env("HER_TEST_FAIL_SNOWLUMA_MIRROR", "exit")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd1.creation_flags(0x0800_0000);
    }
    let mut child1 = cmd1.spawn().expect("spawn her phase 1");
    let deadline1 = Instant::now() + Duration::from_secs(20);
    let status1 = loop {
        if let Some(st) = child1.try_wait().expect("try_wait phase 1") {
            break st;
        }
        if Instant::now() >= deadline1 {
            let _ = child1.kill();
            let _ = child1.wait();
            panic!("phase 1 did not exit at HER_TEST_FAIL_SNOWLUMA_MIRROR seam within 20s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stdout1 = String::new();
    let mut stderr1 = String::new();
    if let Some(mut s) = child1.stdout.take() {
        let _ = s.read_to_string(&mut stdout1);
    }
    if let Some(mut s) = child1.stderr.take() {
        let _ = s.read_to_string(&mut stderr1);
    }
    assert_eq!(
        status1.code(),
        Some(87),
        "phase 1 must exit 87 at HER_TEST_FAIL_SNOWLUMA_MIRROR seam\nstdout:\n{stdout1}\nstderr:\n{stderr1}"
    );

    // Step 2 did NOT run: config.json must still carry the stale token.
    let cfg_after_p1: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&cfg_path).expect("read config.json after phase 1"),
    )
    .expect("parse config.json after phase 1");
    assert_eq!(
        cfg_after_p1
            .pointer("/snowluma/accessToken")
            .and_then(|v| v.as_str()),
        Some(STALE_TOKEN),
        "config.json mirror must still hold stale token after interruption"
    );

    // Step 1 DID commit: settings.db has healed token, redacted audit, and secret hashes.
    let settings_db = root.join("data").join("settings.db");
    assert!(
        settings_db.exists(),
        "Step 1 must commit SnowLuma token into settings.db before mirror"
    );
    let conn = rusqlite::Connection::open(&settings_db).expect("open settings.db");
    let stored_token: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'snowluma.accessToken'",
            [],
            |r| r.get(0),
        )
        .expect("settings.db must hold snowluma.accessToken");
    assert_eq!(
        serde_json::from_str::<String>(&stored_token).expect("json token"),
        HEALED_TOKEN
    );
    let audit_rows: Vec<(String, Option<String>, Option<String>)> = {
        let mut stmt = conn
            .prepare("SELECT key, old_value, new_value FROM settings_audit WHERE key = 'snowluma.accessToken'")
            .expect("prepare audit query");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query audit")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect audit")
    };
    assert!(
        !audit_rows.is_empty(),
        "settings_audit must record snowluma.accessToken change"
    );
    for (_, old_v, new_v) in &audit_rows {
        let combined = format!(
            "{} {}",
            old_v.as_deref().unwrap_or(""),
            new_v.as_deref().unwrap_or("")
        );
        assert!(
            !combined.contains(HEALED_TOKEN) && !combined.contains(STALE_TOKEN),
            "settings_audit leaked raw SnowLuma token: {combined}"
        );
        assert!(
            new_v.as_deref().unwrap_or("").contains("已隐藏"),
            "settings_audit new_value must use (已隐藏) redaction marker, got: {:?}",
            new_v
        );
    }
    let scrubbed_hashes: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = '__scrubbed.knownSecretHashes'",
            [],
            |r| r.get(0),
        )
        .expect("settings.db must record __scrubbed.knownSecretHashes");
    assert!(
        !scrubbed_hashes.is_empty() && scrubbed_hashes != "[]",
        "__scrubbed.knownSecretHashes must be populated"
    );
    drop(conn);

    assert!(
        !stdout1.contains(HEALED_TOKEN)
            && !stdout1.contains(STALE_TOKEN)
            && !stderr1.contains(HEALED_TOKEN)
            && !stderr1.contains(STALE_TOKEN),
        "phase 1 output leaked raw token"
    );

    let p1_record_bytes = std::fs::read(root.join("data").join("run-record.jsonl"))
        .map(|b| b.len())
        .unwrap_or(0);

    // Phase 2: restart normally; bridge must reconcile settings.db -> config.json BEFORE first WS dial.
    phase.store(2, Ordering::SeqCst);
    let mut cmd2 = Command::new(&candidate);
    cmd2.current_dir(&root)
        .args([
            "--runtime-root",
            root.to_str().expect("root utf8"),
            "--live",
            "--live-groups",
            "group:420042",
            "--console-port",
            &console_port.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd2.creation_flags(0x0800_0000);
    }
    let mut child2 = cmd2.spawn().expect("spawn her phase 2");
    let deadline2 = Instant::now() + Duration::from_secs(20);
    while phase2_ws_ok.load(Ordering::SeqCst) == 0 {
        if let Some(st) = child2.try_wait().expect("try_wait phase 2") {
            panic!("phase 2 exited early before WS connected: {:?}", st.code());
        }
        if Instant::now() >= deadline2 {
            let _ = child2.kill();
            let _ = child2.wait();
            panic!("phase 2 did not connect over WS within 20s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Give config.json mirror / run-record flush a moment, then stop child2 cleanly.
    std::thread::sleep(Duration::from_millis(200));
    let _ = child2.kill();
    let _ = child2.wait();
    let mut stdout2 = String::new();
    let mut stderr2 = String::new();
    if let Some(mut s) = child2.stdout.take() {
        let _ = s.read_to_string(&mut stdout2);
    }
    if let Some(mut s) = child2.stderr.take() {
        let _ = s.read_to_string(&mut stderr2);
    }

    let attempts = ws_attempts.lock().expect("lock attempts").clone();
    let p2_attempts: Vec<_> = attempts.iter().filter(|a| a.phase == 2).collect();
    assert!(
        !p2_attempts.is_empty(),
        "phase 2 must make at least one WS connection attempt"
    );
    assert!(
        p2_attempts.iter().all(|a| a.accepted),
        "phase 2 must dial immediately with healed token and zero 401 churn: {p2_attempts:?}"
    );
    assert_eq!(
        p2_attempts[0].auth,
        format!("Bearer {HEALED_TOKEN}"),
        "first phase 2 WS dial must use reconciled healed token"
    );

    let cfg_after_p2: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&cfg_path).expect("read config.json after phase 2"),
    )
    .expect("parse config.json after phase 2");
    assert_eq!(
        cfg_after_p2
            .pointer("/snowluma/accessToken")
            .and_then(|v| v.as_str()),
        Some(HEALED_TOKEN),
        "config.json must be reconciled from settings.db on restart"
    );
    assert!(
        cfg_after_p2.pointer("/snowluma/wsAccessToken").is_none(),
        "single-token heal must not inject snowluma.wsAccessToken: {cfg_after_p2}"
    );

    let record_all =
        std::fs::read_to_string(root.join("data").join("run-record.jsonl")).unwrap_or_default();
    assert!(
        !record_all.contains(HEALED_TOKEN) && !record_all.contains(STALE_TOKEN),
        "run-record.jsonl leaked raw token"
    );
    let record_p2 = if p1_record_bytes <= record_all.len() {
        &record_all[p1_record_bytes..]
    } else {
        ""
    };
    assert!(
        !record_p2.contains("\"event\":\"token-heal\"")
            && !record_p2.contains("\"event\": \"token-heal\""),
        "phase 2 must not trigger token-heal churn after restart reconciliation: {record_p2}"
    );
    assert!(
        !stdout2.contains(HEALED_TOKEN)
            && !stdout2.contains(STALE_TOKEN)
            && !stderr2.contains(HEALED_TOKEN)
            && !stderr2.contains(STALE_TOKEN),
        "phase 2 output leaked raw token"
    );

    let _ = shutdown_tx.send(());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn t570_snowluma_split_credentials_interrupted_before_config_mirror_recovers_on_restart() {
    use futures_util::{SinkExt, StreamExt};
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    struct WsAttempt {
        phase: u8,
        auth: String,
        accepted: bool,
    }

    #[derive(Debug, Clone)]
    struct HttpAttempt {
        phase: u8,
        path: String,
        auth: String,
        accepted: bool,
    }

    struct PrefixedStream {
        prefix: std::io::Cursor<Vec<u8>>,
        inner: tokio::net::TcpStream,
    }

    impl tokio::io::AsyncRead for PrefixedStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let pos = self.prefix.position() as usize;
            let len = self.prefix.get_ref().len();
            if pos < len {
                let n = std::cmp::min(buf.remaining(), len - pos);
                buf.put_slice(&self.prefix.get_ref()[pos..pos + n]);
                self.prefix.set_position((pos + n) as u64);
                return std::task::Poll::Ready(Ok(()));
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for PrefixedStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    const STALE_HTTP_TOKEN: &str = "stale-http-570-split-secret";
    const STALE_WS_TOKEN: &str = "stale-ws-570-split-secret";
    const HEALED_HTTP_TOKEN: &str = "healed-http-570-split-secret";
    const HEALED_WS_TOKEN: &str = "healed-ws-570-split-secret";
    const CONSOLE_TOKEN: &str = "parity-console-split-token";

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let phase = Arc::new(AtomicU8::new(1));
    let ws_attempts: Arc<Mutex<Vec<WsAttempt>>> = Arc::new(Mutex::new(Vec::new()));
    let http_attempts: Arc<Mutex<Vec<HttpAttempt>>> = Arc::new(Mutex::new(Vec::new()));
    let phase2_ws_ok = Arc::new(AtomicUsize::new(0));
    let phase2_http_ok = Arc::new(AtomicUsize::new(0));

    let (port, shutdown_tx) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake split snowluma");
        let port = listener.local_addr().expect("local addr").port();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        let phase_c = Arc::clone(&phase);
        let ws_attempts_c = Arc::clone(&ws_attempts);
        let http_attempts_c = Arc::clone(&http_attempts);
        let phase2_ws_ok_c = Arc::clone(&phase2_ws_ok);
        let phase2_http_ok_c = Arc::clone(&phase2_http_ok);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let phase_conn = phase_c.clone();
                        let ws_conn = ws_attempts_c.clone();
                        let http_conn = http_attempts_c.clone();
                        let p2_ws_ok = phase2_ws_ok_c.clone();
                        let p2_http_ok = phase2_http_ok_c.clone();
                        tokio::spawn(async move {
                            let mut buf = Vec::with_capacity(4096);
                            let mut tmp = [0u8; 1024];
                            let header_end = loop {
                                match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                            break pos + 4;
                                        }
                                        if buf.len() > 64 * 1024 {
                                            return;
                                        }
                                    }
                                }
                            };
                            let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                            let req_path = header_text
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_string();
                            let mut is_ws = false;
                            let mut auth = String::new();
                            let mut content_length = 0usize;
                            for line in header_text.lines() {
                                let lower = line.to_ascii_lowercase();
                                if lower.starts_with("upgrade:") && lower.contains("websocket") {
                                    is_ws = true;
                                } else if lower.starts_with("authorization:") {
                                    auth = line.split_once(':').map(|(_, v)| v.trim().to_string()).unwrap_or_default();
                                } else if lower.starts_with("content-length:") {
                                    if let Some((_, v)) = line.split_once(':') {
                                        content_length = v.trim().parse::<usize>().unwrap_or(0);
                                    }
                                }
                            }
                            let cur_phase = phase_conn.load(Ordering::SeqCst);
                            if is_ws {
                                let expected_ws_auth = format!("Bearer {HEALED_WS_TOKEN}");
                                let accepted = auth == expected_ws_auth;
                                ws_conn.lock().expect("lock ws attempts").push(WsAttempt {
                                    phase: cur_phase,
                                    auth,
                                    accepted,
                                });
                                if !accepted {
                                    let _ = stream
                                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                    let _ = stream.shutdown().await;
                                    return;
                                }
                                let prefixed = PrefixedStream {
                                    prefix: std::io::Cursor::new(buf),
                                    inner: stream,
                                };
                                if let Ok(mut ws) = tokio_tungstenite::accept_async(prefixed).await {
                                    if cur_phase == 2 {
                                        p2_ws_ok.fetch_add(1, Ordering::SeqCst);
                                    }
                                    while let Some(Ok(msg)) = ws.next().await {
                                        if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
                                            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) {
                                                let echo = req.get("echo").cloned().unwrap_or(serde_json::Value::Null);
                                                let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("");
                                                let data = if action == "get_status" {
                                                    serde_json::json!({ "online": true, "good": true })
                                                } else {
                                                    serde_json::json!({ "user_id": 401, "nickname": "test-bot" })
                                                };
                                                let reply = serde_json::json!({
                                                    "status": "ok",
                                                    "retcode": 0,
                                                    "data": data,
                                                    "echo": echo,
                                                });
                                                if ws.send(tokio_tungstenite::tungstenite::Message::Text(reply.to_string())).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                return;
                            }

                            while buf.len() < header_end + content_length {
                                match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let expected_http_auth = format!("Bearer {HEALED_HTTP_TOKEN}");
                            let accepted = auth == expected_http_auth;
                            http_conn.lock().expect("lock http attempts").push(HttpAttempt {
                                phase: cur_phase,
                                path: req_path.clone(),
                                auth,
                                accepted,
                            });
                            if accepted {
                                if cur_phase == 2 {
                                    p2_http_ok.fetch_add(1, Ordering::SeqCst);
                                }
                                let data = if req_path.contains("get_group_member_info") {
                                    serde_json::json!({ "card": "bot-card" })
                                } else if req_path.contains("get_status") {
                                    serde_json::json!({ "online": true, "good": true })
                                } else {
                                    serde_json::json!({ "user_id": 401, "nickname": "test-bot" })
                                };
                                let body = serde_json::json!({
                                    "status": "ok",
                                    "retcode": 0,
                                    "data": data,
                                })
                                .to_string();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes()).await;
                            } else {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                    .await;
                            }
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });
        (port, tx)
    });

    let candidate = PathBuf::from(env!("CARGO_BIN_EXE_her"));
    let root = crate::support::install_root::development_root(
        std::env::temp_dir().join(format!("her-t570-split-heal-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["config", "data", "resources", "logs"] {
        std::fs::create_dir_all(root.join(dir)).expect("mkdir root subdir");
    }
    let snowluma_home = root.join("snowluma-home");
    std::fs::create_dir_all(snowluma_home.join("config")).expect("mkdir snowluma config");
    let onebot_cfg = serde_json::json!({
        "networks": {
            "httpServers": [{ "accessToken": HEALED_HTTP_TOKEN, "host": "127.0.0.1", "port": port }],
            "wsServers": [{ "accessToken": HEALED_WS_TOKEN, "host": "127.0.0.1", "port": port }]
        }
    });
    std::fs::write(
        snowluma_home.join("config").join("onebot_401.json"),
        serde_json::to_string_pretty(&onebot_cfg).expect("serialize onebot cfg"),
    )
    .expect("write onebot cfg");

    let initial_cfg = serde_json::json!({
        "ownerQQ": 8808,
        "allow": { "private": ["8808"], "groups": [420042] },
        "snowluma": {
            "accessToken": STALE_HTTP_TOKEN,
            "wsAccessToken": STALE_WS_TOKEN,
            "homeDir": snowluma_home,
            "httpUrl": format!("http://127.0.0.1:{port}"),
            "wsUrl": format!("ws://127.0.0.1:{port}")
        },
        "harness": {
            "apiBaseUrl": "http://127.0.0.1:1",
            "model": "m",
            "routes": [{ "id": "r-main", "model": "m" }]
        },
        "bot": { "reconnect": true },
        "consoleToken": CONSOLE_TOKEN
    });
    let cfg_path = root.join("config").join("config.json");
    std::fs::write(
        &cfg_path,
        serde_json::to_string_pretty(&initial_cfg).expect("serialize initial cfg"),
    )
    .expect("write initial cfg");
    std::fs::write(
        root.join("config").join("harness-api-key"),
        "fixture-harness-key",
    )
    .expect("write harness key");
    std::fs::write(
        root.join("data").join("mode.json"),
        r#"{"mode":"reserved2"}"#,
    )
    .expect("write mode");
    std::fs::write(
        root.join("data").join("social-v2.json"),
        r#"{"conversations":{"group:420042":{"agentToken":"agent-tok-split-570"}}}"#,
    )
    .expect("write social-v2");
    let deps_doc = serde_json::json!({
        "model": "http://127.0.0.1:1",
        "onebot": format!("http://127.0.0.1:{port}"),
        "onebot_ws": format!("ws://127.0.0.1:{port}")
    });
    std::fs::write(
        root.join("dependencies.json"),
        serde_json::to_string_pretty(&deps_doc).expect("serialize dependencies.json"),
    )
    .expect("write dependencies.json");

    let unused_live_console_port = crate::support::ports::reserve().release();

    // Phase 1: fault between Step 1 (settings.db commit) and Step 2 (config.json mirror).
    let mut cmd1 = Command::new(&candidate);
    cmd1.current_dir(&root)
        .args([
            "--runtime-root",
            root.to_str().expect("root utf8"),
            "--live",
            "--live-groups",
            "group:420042",
            "--console-port",
            &unused_live_console_port.to_string(),
        ])
        .env("HER_TEST_FAIL_SNOWLUMA_MIRROR", "exit")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::support::hide_window(&mut cmd1);
    let mut child1 = cmd1.spawn().expect("spawn her phase 1");
    let deadline1 = Instant::now() + Duration::from_secs(20);
    let status1 = loop {
        if let Some(st) = child1.try_wait().expect("try_wait phase 1") {
            break st;
        }
        if Instant::now() >= deadline1 {
            let _ = child1.kill();
            let _ = child1.wait();
            panic!("phase 1 did not exit at HER_TEST_FAIL_SNOWLUMA_MIRROR seam within 20s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stdout1 = String::new();
    let mut stderr1 = String::new();
    if let Some(mut s) = child1.stdout.take() {
        let _ = s.read_to_string(&mut stdout1);
    }
    if let Some(mut s) = child1.stderr.take() {
        let _ = s.read_to_string(&mut stderr1);
    }
    assert_eq!(
        status1.code(),
        Some(87),
        "phase 1 must exit 87 at HER_TEST_FAIL_SNOWLUMA_MIRROR seam\nstdout:\n{stdout1}\nstderr:\n{stderr1}"
    );

    // Step 2 did NOT run: config.json must still carry both stale tokens.
    let cfg_after_p1: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&cfg_path).expect("read config.json after phase 1"),
    )
    .expect("parse config.json after phase 1");
    assert_eq!(
        cfg_after_p1
            .pointer("/snowluma/accessToken")
            .and_then(|v| v.as_str()),
        Some(STALE_HTTP_TOKEN)
    );
    assert_eq!(
        cfg_after_p1
            .pointer("/snowluma/wsAccessToken")
            .and_then(|v| v.as_str()),
        Some(STALE_WS_TOKEN)
    );

    // Step 1 DID commit: settings.db has BOTH healed tokens, redacted audit rows, and hashes.
    let settings_db = root.join("data").join("settings.db");
    let conn = rusqlite::Connection::open(&settings_db).expect("open settings.db");
    for (key, expected) in [
        ("snowluma.accessToken", HEALED_HTTP_TOKEN),
        ("snowluma.wsAccessToken", HEALED_WS_TOKEN),
    ] {
        let stored_token: String = conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .expect("settings.db must hold snowluma token");
        assert_eq!(
            serde_json::from_str::<String>(&stored_token).expect("json token"),
            expected
        );

        let audit_rows: Vec<(String, Option<String>, Option<String>)> = {
            let mut stmt = conn
                .prepare("SELECT key, old_value, new_value FROM settings_audit WHERE key = ?1")
                .expect("prepare audit query");
            stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("query audit")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect audit")
        };
        assert!(
            !audit_rows.is_empty(),
            "settings_audit must record {key} change"
        );
        for (_, old_v, new_v) in &audit_rows {
            let combined = format!(
                "{} {}",
                old_v.as_deref().unwrap_or(""),
                new_v.as_deref().unwrap_or("")
            );
            for secret in [
                STALE_HTTP_TOKEN,
                STALE_WS_TOKEN,
                HEALED_HTTP_TOKEN,
                HEALED_WS_TOKEN,
            ] {
                assert!(
                    !combined.contains(secret),
                    "settings_audit leaked {secret}: {combined}"
                );
            }
            assert!(
                new_v.as_deref().unwrap_or("").contains("已隐藏"),
                "audit must use (已隐藏): {new_v:?}"
            );
        }
    }
    let scrubbed_hashes: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = '__scrubbed.knownSecretHashes'",
            [],
            |r| r.get(0),
        )
        .expect("settings.db must record __scrubbed.knownSecretHashes");
    assert!(
        scrubbed_hashes.contains(&format!("{}", HEALED_HTTP_TOKEN.len()))
            && scrubbed_hashes.contains(&format!("{}", HEALED_WS_TOKEN.len())),
        "__scrubbed.knownSecretHashes must cover both tokens: {scrubbed_hashes}"
    );
    drop(conn);

    for secret in [
        STALE_HTTP_TOKEN,
        STALE_WS_TOKEN,
        HEALED_HTTP_TOKEN,
        HEALED_WS_TOKEN,
    ] {
        assert!(
            !stdout1.contains(secret) && !stderr1.contains(secret),
            "phase 1 output leaked {secret}"
        );
    }

    let p1_record_bytes = std::fs::read(root.join("data").join("run-record.jsonl"))
        .map(|b| b.len())
        .unwrap_or(0);

    // Phase 2: restart normally; bridge must reconcile BOTH tokens and use distinct credentials on WS vs HTTP.
    phase.store(2, Ordering::SeqCst);
    let mut cmd2 = Command::new(&candidate);
    cmd2.current_dir(&root)
        .args([
            "--runtime-root",
            root.to_str().expect("root utf8"),
            "--live",
            "--live-groups",
            "group:420042",
            "--console-port",
            &unused_live_console_port.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::support::hide_window(&mut cmd2);
    let mut child2 = cmd2.spawn().expect("spawn her phase 2");
    let deadline2 = Instant::now() + Duration::from_secs(20);
    while phase2_ws_ok.load(Ordering::SeqCst) == 0 || phase2_http_ok.load(Ordering::SeqCst) == 0 {
        if let Some(st) = child2.try_wait().expect("try_wait phase 2") {
            panic!(
                "phase 2 exited early before WS+HTTP verified: {:?}",
                st.code()
            );
        }
        if Instant::now() >= deadline2 {
            let _ = child2.kill();
            let _ = child2.wait();
            panic!(
                "phase 2 did not complete WS ({}) and HTTP ({}) within 20s",
                phase2_ws_ok.load(Ordering::SeqCst),
                phase2_http_ok.load(Ordering::SeqCst)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    let _ = child2.kill();
    let _ = child2.wait();
    let mut stdout2 = String::new();
    let mut stderr2 = String::new();
    if let Some(mut s) = child2.stdout.take() {
        let _ = s.read_to_string(&mut stdout2);
    }
    if let Some(mut s) = child2.stderr.take() {
        let _ = s.read_to_string(&mut stderr2);
    }

    let p2_ws: Vec<_> = ws_attempts
        .lock()
        .expect("lock ws")
        .iter()
        .filter(|a| a.phase == 2)
        .cloned()
        .collect();
    assert!(!p2_ws.is_empty(), "phase 2 must make WS dial");
    assert!(
        p2_ws.iter().all(|a| a.accepted),
        "phase 2 WS must dial with healed WS token and zero 401s: {p2_ws:?}"
    );
    assert_eq!(p2_ws[0].auth, format!("Bearer {HEALED_WS_TOKEN}"));

    let p2_http: Vec<_> = http_attempts
        .lock()
        .expect("lock http")
        .iter()
        .filter(|a| a.phase == 2)
        .cloned()
        .collect();
    assert!(!p2_http.is_empty(), "phase 2 must make HTTP calls");
    assert!(
        p2_http
            .iter()
            .all(|a| a.accepted && a.auth == format!("Bearer {HEALED_HTTP_TOKEN}")),
        "phase 2 HTTP must use healed HTTP token with zero 401s: {p2_http:?}"
    );
    assert!(
        p2_http
            .iter()
            .any(|a| a.path.contains("get_group_member_info")),
        "expected HTTP get_group_member_info after login: {p2_http:?}"
    );

    let cfg_after_p2: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&cfg_path).expect("read config.json after phase 2"),
    )
    .expect("parse config.json after phase 2");
    assert_eq!(
        cfg_after_p2
            .pointer("/snowluma/accessToken")
            .and_then(|v| v.as_str()),
        Some(HEALED_HTTP_TOKEN)
    );
    assert_eq!(
        cfg_after_p2
            .pointer("/snowluma/wsAccessToken")
            .and_then(|v| v.as_str()),
        Some(HEALED_WS_TOKEN)
    );

    let record_all =
        std::fs::read_to_string(root.join("data").join("run-record.jsonl")).unwrap_or_default();
    let record_p2 = if p1_record_bytes <= record_all.len() {
        &record_all[p1_record_bytes..]
    } else {
        ""
    };
    assert!(
        !record_p2.contains("\"event\":\"token-heal\"")
            && !record_p2.contains("\"event\": \"token-heal\""),
        "phase 2 must not trigger token-heal churn after restart reconciliation: {record_p2}"
    );
    for secret in [
        STALE_HTTP_TOKEN,
        STALE_WS_TOKEN,
        HEALED_HTTP_TOKEN,
        HEALED_WS_TOKEN,
    ] {
        assert!(
            !record_all.contains(secret),
            "run-record.jsonl leaked {secret}"
        );
        assert!(
            !stdout2.contains(secret) && !stderr2.contains(secret),
            "phase 2 output leaked {secret}"
        );
    }

    // Phase 3: verify console settings / history / model-view / status surfaces hide all tokens.
    let (console_child, console_port) =
        crate::support::ports::start_console(Duration::from_secs(10), |port| {
            let mut cmd = Command::new(&candidate);
            cmd.current_dir(&root)
                .args([
                    "--console-serve",
                    "--console-port",
                    &port.to_string(),
                    "--runtime-root",
                    root.to_str().expect("root utf8"),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::support::hide_window(&mut cmd);
            cmd.spawn().expect("spawn console")
        });
    let _console_guard = crate::support::ports::OwnedChild(console_child);

    let fetch_console = |path: &str, agent_token: Option<&str>| -> (u16, String) {
        let agent_hdr = agent_token
            .map(|t| format!("X-Agent-Token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{console_port}\r\nX-Console-Token: {CONSOLE_TOKEN}\r\n{agent_hdr}Connection: close\r\n\r\n"
        );
        let mut stream = TcpStream::connect(("127.0.0.1", console_port)).expect("connect console");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(req.as_bytes())
            .expect("write console request");
        let mut raw = String::new();
        stream
            .read_to_string(&mut raw)
            .expect("read console response");
        let (head, body) = raw.split_once("\r\n\r\n").expect("http response split");
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_string())
    };

    for (path, agent) in [
        ("/api/settings", None),
        ("/api/settings/history", None),
        ("/api/settings/models", None),
        ("/api/status", None),
        ("/api/recovery-record", None),
        (
            "/api/socialV2/prompt?key=group:420042",
            Some("agent-tok-split-570"),
        ),
    ] {
        let (status, body) = fetch_console(path, agent);
        assert_eq!(status, 200, "{path} failed: {body}");
        for secret in [
            STALE_HTTP_TOKEN,
            STALE_WS_TOKEN,
            HEALED_HTTP_TOKEN,
            HEALED_WS_TOKEN,
        ] {
            assert!(!body.contains(secret), "{path} leaked {secret}: {body}");
        }
        if path == "/api/settings/history" {
            let parsed: serde_json::Value = serde_json::from_str(&body).expect("history json");
            let entries = parsed["entries"].as_array().expect("history entries");
            for key in ["snowluma.accessToken", "snowluma.wsAccessToken"] {
                let row = entries
                    .iter()
                    .find(|e| e["setting"] == key)
                    .unwrap_or_else(|| panic!("missing history entry for {key}: {body}"));
                assert_eq!(row["old"], "(hidden)", "{key}: {row}");
                assert_eq!(row["new"], "(hidden)", "{key}: {row}");
            }
        }
    }

    drop(_console_guard);
    let _ = shutdown_tx.send(());
    let _ = std::fs::remove_dir_all(&root);
}
