//! Read-only SnowLuma login observation. Offline is distinct from login-needed.
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const EPISODE_FILE: &str = "qq-login-episode.json";
const RETRY_MS: i64 = 60_000;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Episode {
    v: u8,
    active: bool,
    episode: u64,
    checks: u64,
    state: String,
    #[serde(default)]
    notified: bool,
    #[serde(default)]
    retry_after_ms: i64,
}

/// Supervisor-owned polling remains available even if the bridge is not running.
pub fn start(context: RuntimeContext) {
    let failure_context = context.clone();
    if std::thread::Builder::new()
        .name("qq-login".into())
        .spawn(move || loop {
            if let Ok(cfg) = context.load_config() {
                if observe(&context, &cfg).is_err() {
                    record_failure(&context);
                }
            }
            std::thread::sleep(Duration::from_secs(30));
        })
        .is_err()
    {
        record_failure(&failure_context);
    }
}

fn record_failure(context: &RuntimeContext) {
    crate::recovery_log::record(
        context,
        crate::run_record::Trigger::Timer,
        crate::run_record::Component::Snowluma,
        "qq-login",
        crate::run_record::Outcome::Failed,
        "QQ login episode state is unavailable; notice withheld",
    );
}

fn load_episode(context: &RuntimeContext) -> Result<Episode, String> {
    let mut episode = match context.read_optional_text(RuntimeArea::Data, EPISODE_FILE)? {
        Some(text) => {
            serde_json::from_str::<Episode>(&text).map_err(|_| "invalid login episode")?
        }
        None => Episode {
            v: 2,
            active: false,
            episode: 0,
            checks: 0,
            state: "unknown".into(),
            notified: false,
            retry_after_ms: 0,
        },
    };
    if !matches!(episode.v, 1 | 2)
        || !matches!(
            episode.state.as_str(),
            "unknown" | "logged-in" | "needs-login"
        )
    {
        return Err("unsupported login episode".into());
    }
    if episode.v == 1 {
        // Legacy active claims have no delivery receipt. Keep them pending;
        // episodes already closed by confirmed recovery stay closed.
        episode.v = 2;
        episode.notified = !episode.active;
    }
    Ok(episode)
}

fn save_episode(context: &RuntimeContext, episode: &Episode) -> Result<(), String> {
    let bytes = serde_json::to_vec(episode).map_err(|_| "invalid login episode")?;
    context.write_atomic(RuntimeArea::Data, EPISODE_FILE, &bytes)
}

fn observe(context: &RuntimeContext, cfg: &Value) -> Result<(), String> {
    let kind = crate::onebot::GatewayKind::from_config(cfg);
    let snapshot = probe(context, cfg);
    let state = snapshot["state"]
        .as_str()
        .ok_or("invalid login observation")?;
    let gate = context.authority_gate()?;
    let mut episode = load_episode(context)?;
    let claim = !kind.is_onebot11() && state == "needs-login" && !episode.active;
    if claim {
        episode.episode = episode
            .episode
            .checked_add(1)
            .ok_or("login episode overflow")?;
        episode.active = true;
        episode.notified = false;
    } else if state == "logged-in" {
        episode.active = false;
    } else if kind.is_onebot11() {
        episode.active = false;
        if !episode.notified {
            episode.notified = true;
        }
    }
    // Recovery rearms detection but never erases an undelivered notice. A new
    // episode coalesces any older pending notice without bypassing its retry bound.
    episode.state = state.into();
    episode.checks = episode
        .checks
        .checked_add(1)
        .ok_or("login check overflow")?;
    let now = crate::parity_clock::now_ms();
    let attempt = episode.episode > 0
        && !episode.notified
        && now >= episode.retry_after_ms
        && (!kind.is_onebot11() || state == "logged-in");
    if attempt {
        // Persist before sending so rapid supervisor restarts cannot hammer QQ.
        episode.retry_after_ms = now.saturating_add(RETRY_MS);
    }
    save_episode(context, &episode)?;
    drop(gate);
    if attempt {
        let text = if state == "logged-in" {
            Some("HER detected QQ needs login earlier. QQ is now logged in; this notice was pending while delivery was unavailable.")
        } else if !kind.is_onebot11() {
            Some("QQ needs login. Open HER and choose Open QQ login window to sign in in the native QQ window.")
        } else {
            None
        };
        if let Some(text) = text {
            if crate::admin_alert::notify_notice_wait(
                context,
                cfg,
                text,
                &format!("qq-login-episode-{}", episode.episode),
            ) {
                let _gate = context.authority_gate()?;
                let mut current = load_episode(context)?;
                if current.episode == episode.episode {
                    current.notified = true;
                    save_episode(context, &current)?;
                }
            }
        }
    }
    Ok(())
}

pub fn probe(context: &RuntimeContext, cfg: &Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(2);
    let kind = crate::onebot::GatewayKind::from_config(cfg);
    let processes = if kind.is_snowluma() {
        webui_processes(context, cfg)
    } else {
        None
    };
    let status = crate::dependency_watch::probe_status(context, cfg, Some(deadline));
    probe_with(kind, status, processes)
}

#[cfg(test)]
fn probe_with_onebot(
    kind: crate::onebot::GatewayKind,
    ob: &crate::onebot::OneBot,
    webui: Option<Vec<Value>>,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = ob.request_with_deadline("get_status", json!({}), deadline);
    probe_with(kind, status, webui)
}

fn probe_with(
    kind: crate::onebot::GatewayKind,
    status: Result<Value, String>,
    processes: Option<Vec<Value>>,
) -> Value {
    if kind.is_onebot11() {
        let online = status
            .ok()
            .filter(crate::onebot::status_reply_ok)
            .and_then(|body| body.pointer("/data/online").and_then(Value::as_bool));
        let state = if online == Some(true) {
            "logged-in"
        } else {
            "unknown"
        };
        return json!({"ok": true, "state": state, "processes": []});
    }
    let online = status
        .ok()
        .filter(|body| body["status"] == "ok" && body["retcode"] == 0)
        .and_then(|body| body["data"]["online"].as_bool());
    let mut loaded = Vec::new();
    let mut logged_in = false;
    let mut unknown = false;
    for process in processes.as_ref().into_iter().flatten() {
        if process["connected"] != true {
            continue;
        }
        match (
            process["injected"].as_bool(),
            process["loggedIn"].as_bool(),
            process["status"].as_str(),
        ) {
            (Some(true), Some(false), Some("loaded")) => loaded.push(process),
            (Some(true), Some(true), Some("online")) => logged_in = true,
            _ => unknown = true,
        }
    }
    // Never collapse an offline/failed probe into a login requirement. A loaded,
    // connected hook is the explicit login-needed signal in SnowLuma 1.14.22.
    let state = if unknown
        || (!loaded.is_empty() && (logged_in || online == Some(true)))
        || (logged_in && online == Some(false))
    {
        "unknown"
    } else if !loaded.is_empty() {
        "needs-login"
    } else if logged_in || online == Some(true) {
        "logged-in"
    } else {
        "unknown"
    };
    let targets = if state == "needs-login" {
        loaded
            .into_iter()
            .filter_map(verified_target)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    json!({"ok":true,"state":state,"processes":targets})
}

fn webui_processes(context: &RuntimeContext, cfg: &Value) -> Option<Vec<Value>> {
    let endpoint = cfg
        .pointer("/snowluma/webuiUrl")?
        .as_str()?
        .trim_end_matches('/');
    // Reuse the strict endpoint validator: explicit port, literal loopback HTTP,
    // no URL credentials, path, query or redirect. There is no guessed endpoint.
    let parsed_endpoint = crate::loopback_http::LoopbackEndpoint::parse(endpoint).ok()?;
    let token = context
        .read_optional_text(RuntimeArea::Data, "snowluma-webui-token")
        .ok()??;
    let token = token.trim();
    if token.is_empty() || token.len() > 4096 || token.chars().any(char::is_control) {
        return None;
    }
    let auth = format!("Bearer {token}");
    let reply = crate::loopback_http::request(
        &crate::loopback_http::TcpTransport,
        &parsed_endpoint,
        &crate::loopback_http::HttpRequest {
            method: "GET",
            path: "/api/processes",
            headers: &[("Authorization", auth.as_str())],
            body: None,
        },
        crate::loopback_http::Deadlines::with_shared_transmit(
            Duration::from_secs(1),
            Duration::from_secs(1),
        ),
        crate::loopback_http::ResponseLimits::new(1024 * 1024),
    )
    .ok()?;
    if reply.status != 200 {
        return None;
    }
    let (body, _) = reply
        .parse_json::<Value>(crate::loopback_http::JsonSurrogates::Strict)
        .ok()?;
    body["list"].as_array().cloned()
}

fn verified_target(process: &Value) -> Option<Value> {
    let pid = u32::try_from(process["pid"].as_u64()?)
        .ok()
        .filter(|pid| *pid != 0)?;
    let reported = std::path::Path::new(process["path"].as_str()?);
    if !reported.is_absolute()
        || !reported
            .file_name()?
            .to_string_lossy()
            .eq_ignore_ascii_case("QQ.exe")
    {
        return None;
    }
    let native = crate::process_identity::identity_of(pid).ok()??;
    if !std::path::Path::new(&native.exe)
        .file_name()?
        .to_string_lossy()
        .eq_ignore_ascii_case("QQ.exe")
    {
        return None;
    }
    if std::fs::canonicalize(reported).ok()? != std::fs::canonicalize(&native.exe).ok()? {
        return None;
    }
    // Only PID/start cross the console boundary; neither paths nor account IDs do.
    Some(json!({"pid":native.pid,"start":native.start}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn onebot11_mode_ignores_decoy_webui_and_derives_state_from_get_status() {
        let webui_hits = Arc::new(AtomicUsize::new(0));
        let webui_stop = Arc::new(AtomicBool::new(false));
        let webui_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let webui_port = webui_listener.local_addr().unwrap().port();
        webui_listener.set_nonblocking(true).unwrap();
        let hits = webui_hits.clone();
        let stop = webui_stop.clone();
        let webui_worker = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match webui_listener.accept() {
                    Ok((mut stream, _)) => {
                        hits.fetch_add(1, Ordering::SeqCst);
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
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let ob_online = Arc::new(AtomicBool::new(true));
        let ob_stop = Arc::new(AtomicBool::new(false));
        let ob_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ob_port = ob_listener.local_addr().unwrap().port();
        ob_listener.set_nonblocking(true).unwrap();
        let online_flag = ob_online.clone();
        let stop2 = ob_stop.clone();
        let ob_worker = std::thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match ob_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let online = online_flag.load(Ordering::SeqCst);
                        let body = json!({"status":"ok","retcode":0,"data":{"online":online}}).to_string();
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-qq-login-ob11-{}", crate::turn_ledger::mint_id(""))),
        );
        let cfg = json!({
            "consoleToken": "fixture-console-token",
            "gateway": {"kind": "onebot11", "accessToken": "tok"},
            "snowluma": {"webuiUrl": format!("http://127.0.0.1:{webui_port}")}
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            root,
            &cfg,
            &json!({"onebot": format!("http://127.0.0.1:{ob_port}"), "dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        context
            .write_atomic(RuntimeArea::Data, "snowluma-webui-token", b"decoy-webui-token")
            .unwrap();

        let logged_in = probe(&context, &cfg);
        assert_eq!(logged_in, json!({"ok": true, "state": "logged-in", "processes": []}));

        ob_online.store(false, Ordering::SeqCst);
        let offline = probe(&context, &cfg);
        assert_eq!(offline, json!({"ok": true, "state": "unknown", "processes": []}));
        assert_eq!(webui_hits.load(Ordering::SeqCst), 0, "onebot11 mode must never probe snowluma.webuiUrl");

        webui_stop.store(true, Ordering::SeqCst);
        ob_stop.store(true, Ordering::SeqCst);
        let _ = webui_worker.join();
        let _ = ob_worker.join();
    }

    #[test]
    fn onebot11_mode_memory_onebot_maps_online_unknown_and_ignores_webui_data() {
        let mem = crate::onebot::MemoryOneBot::new();
        let ob = crate::onebot::OneBot::in_memory(mem.clone());
        let decoy_webui = Some(vec![json!({
            "pid": 123,
            "path": "C:/QQ.exe",
            "injected": true,
            "connected": true,
            "loggedIn": false,
            "status": "loaded"
        })]);

        // online: true -> logged-in even with decoy WebUI loaded/not-logged-in process
        mem.push_reply(
            "get_status",
            crate::onebot::MemoryReply::Ok(json!({"online": true})),
        );
        assert_eq!(
            probe_with_onebot(crate::onebot::GatewayKind::OneBot11, &ob, decoy_webui.clone()),
            json!({"ok": true, "state": "logged-in", "processes": []})
        );

        // online: false -> unknown (never needs-login)
        mem.push_reply(
            "get_status",
            crate::onebot::MemoryReply::Ok(json!({"online": false})),
        );
        assert_eq!(
            probe_with_onebot(crate::onebot::GatewayKind::OneBot11, &ob, decoy_webui.clone()),
            json!({"ok": true, "state": "unknown", "processes": []})
        );

        // online: null -> unknown
        mem.push_reply(
            "get_status",
            crate::onebot::MemoryReply::Ok(json!({"online": null})),
        );
        assert_eq!(
            probe_with_onebot(crate::onebot::GatewayKind::OneBot11, &ob, decoy_webui.clone()),
            json!({"ok": true, "state": "unknown", "processes": []})
        );

        // gateway failure -> unknown
        mem.push_reply(
            "get_status",
            crate::onebot::MemoryReply::Unknown("timeout".into()),
        );
        assert_eq!(
            probe_with_onebot(crate::onebot::GatewayKind::OneBot11, &ob, decoy_webui),
            json!({"ok": true, "state": "unknown", "processes": []})
        );

        // retcode: null / omitted retcode behave identically to retcode: 0
        assert_eq!(
            probe_with(
                crate::onebot::GatewayKind::OneBot11,
                Ok(json!({"status": "ok", "retcode": null, "data": {"online": true}})),
                None,
            ),
            json!({"ok": true, "state": "logged-in", "processes": []})
        );
        assert_eq!(
            probe_with(
                crate::onebot::GatewayKind::OneBot11,
                Ok(json!({"status": "ok", "data": {"online": true}})),
                None,
            ),
            json!({"ok": true, "state": "logged-in", "processes": []})
        );
        assert_eq!(
            probe_with(
                crate::onebot::GatewayKind::OneBot11,
                Ok(json!({"status": "ok", "retcode": 1404, "data": {"online": true}})),
                None,
            ),
            json!({"ok": true, "state": "unknown", "processes": []})
        );
    }

    #[test]
    fn switching_to_onebot11_retires_stale_unnotified_needs_login_episode_without_alert() {
        let send_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let hits = send_hits.clone();
        let stop_ref = stop.clone();
        let worker = std::thread::spawn(move || {
            while !stop_ref.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.starts_with("POST /get_status") {
                            json!({"status": "ok", "retcode": 0, "data": {"online": false}}).to_string()
                        } else {
                            hits.fetch_add(1, Ordering::SeqCst);
                            json!({"status": "ok", "retcode": 0, "data": {"message_id": 1}}).to_string()
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-qq-login-switch-{}", crate::turn_ledger::mint_id(""))),
        );
        let cfg = json!({
            "consoleToken": "fixture-console-token",
            "ownerQQ": 12345,
            "gateway": {"kind": "onebot11", "accessToken": "tok"}
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            root.clone(),
            &cfg,
            &json!({"onebot": format!("http://127.0.0.1:{port}"), "dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let stale = Episode {
            v: 2,
            active: true,
            episode: 1,
            checks: 1,
            state: "needs-login".into(),
            notified: false,
            retry_after_ms: 0,
        };
        save_episode(&context, &stale).unwrap();

        observe(&context, &cfg).unwrap();
        let updated = load_episode(&context).unwrap();
        assert!(!updated.active);
        assert!(updated.notified);
        assert_eq!(updated.state, "unknown");
        assert_eq!(send_hits.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(root);
    }
}
