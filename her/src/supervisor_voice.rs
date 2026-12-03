//! Local voice helper configuration and `/v1/health` readiness probing.
//! Process ownership, recovery and platform dispatch belong to supervisor_dependencies.
use super::*;
use std::io::{Read, Write};

const MAX_HEALTH_HEAD_BYTES: usize = 8 * 1024;
const MAX_HEALTH_BODY_BYTES: usize = 4 * 1024;

pub(super) struct Settings {
    pub arguments: Vec<String>,
}

// Fixed diagnostics only: never log audio or propagate arbitrary upstream text.
pub(super) fn configuration(
    context: &RuntimeContext,
    cfg: &Value,
    endpoint: SocketAddr,
) -> Result<Dependency, String> {
    let value = &cfg["dependencies"]["voice"];
    let folder = pinned_version_folder(context, cfg, "voice")?;
    let program = contained_path("voice", &folder, value["program"].as_str(), false)?;
    let cwd = contained_path("voice", &folder, value["workingDirectory"].as_str(), true)?;
    if let Some(model_dir) = value.get("modelDirectory").filter(|raw| !raw.is_null()) {
        contained_path("voice", &folder, model_dir.as_str(), true)?;
    }
    let arguments = validated_arguments("voice", value, &folder, &cwd, false)?;
    Ok(Dependency {
        name: "voice",
        program,
        script: None,
        cwd,
        endpoint,
        autoload_hook: false,
        relay: None,
        voice: Some(Settings { arguments }),
    })
}

impl Settings {
    pub(super) fn probe(&self, endpoint: SocketAddr, deadline: Instant) -> Result<(), ProbeError> {
        let connect_timeout = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(ProbeError::Connect(std::io::ErrorKind::TimedOut))?;
        // Strict literal loopback IP connection without proxies or DNS resolution.
        let stream = std::net::TcpStream::connect_timeout(&endpoint, connect_timeout)
            .map_err(|err| ProbeError::Connect(err.kind()))?;
        probe_connected(stream, endpoint, deadline).map_err(ProbeError::Request)
    }
}

fn probe_connected(
    mut stream: std::net::TcpStream,
    endpoint: SocketAddr,
    deadline: Instant,
) -> Result<(), String> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or("voice health request timed out")
    };
    let request = format!("GET /v1/health HTTP/1.1\r\nHost: {endpoint}\r\nConnection: close\r\n\r\n");
    let mut pending = request.as_bytes();
    while !pending.is_empty() {
        stream
            .set_write_timeout(Some(remaining()?))
            .map_err(|_| "voice health timeout is unavailable")?;
        match stream.write(pending) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) | Ok(0) => return Err("voice health request failed".into()),
            Ok(count) => pending = &pending[count..],
        }
    }
    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(sep) = head_end(&response) {
            if sep > MAX_HEALTH_HEAD_BYTES {
                return Err("voice health response is invalid".into());
            }
            let expected_len = parse_head_for_length(&response[..sep])?;
            if response.len() >= sep + 4 + expected_len {
                break;
            }
        } else if response.len() > MAX_HEALTH_HEAD_BYTES {
            return Err("voice health response is invalid".into());
        }
        stream
            .set_read_timeout(Some(remaining()?))
            .map_err(|_| "voice health timeout is unavailable")?;
        match stream.read(&mut chunk) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("voice health response failed or timed out".into()),
            Ok(0) => {
                remaining()?;
                break;
            }
            Ok(count) => {
                remaining()?;
                response.extend_from_slice(&chunk[..count]);
                if response.len() > MAX_HEALTH_HEAD_BYTES + MAX_HEALTH_BODY_BYTES {
                    return Err("voice health response is invalid".into());
                }
            }
        }
    }
    parse_health_response(&response)
}

fn head_end(response: &[u8]) -> Option<usize> {
    response.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_head_for_length(head_bytes: &[u8]) -> Result<usize, String> {
    let head = std::str::from_utf8(head_bytes).map_err(|_| "voice health response is invalid")?;
    let mut lines = head.split("\r\n");
    let mut status = lines.next().unwrap_or("").split_whitespace();
    if !matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err("voice health response is invalid".into());
    }
    match status.next() {
        Some("200") => {}
        Some(_) => return Err("voice health request was refused".into()),
        None => return Err("voice health response is invalid".into()),
    }
    let mut length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or("voice health response is invalid")?;
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            return Err("voice health response is invalid".into());
        }
        if name.trim().eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err("voice health response is invalid".into());
            }
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| "voice health response is invalid")?;
            if parsed > MAX_HEALTH_BODY_BYTES {
                return Err("voice health response is invalid".into());
            }
            length = Some(parsed);
        }
    }
    length.ok_or_else(|| "voice health response is invalid".into())
}

fn parse_health_response(response: &[u8]) -> Result<(), String> {
    let sep = head_end(response).ok_or("voice health response is invalid")?;
    if sep > MAX_HEALTH_HEAD_BYTES {
        return Err("voice health response is invalid".into());
    }
    let length = parse_head_for_length(&response[..sep])?;
    let body = response
        .get(sep + 4..sep + 4 + length)
        .ok_or("voice health response failed or timed out")?;
    let value: Value =
        serde_json::from_slice(body).map_err(|_| "voice health response is invalid")?;
    let obj = value
        .as_object()
        .ok_or("voice health response is invalid")?;
    if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("voice helper is not ready".into());
    }
    if let Some(ready) = obj.get("ready") {
        if ready.as_bool() != Some(true) {
            return Err("voice helper is not ready".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    fn http_reply(status: &str, headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn voice_health_accepts_ok_and_optional_ready_and_rejects_bad_replies() {
        assert_eq!(
            parse_health_response(&http_reply("200 OK", "", r#"{"ok":true}"#)),
            Ok(())
        );
        assert_eq!(
            parse_health_response(&http_reply("200 OK", "", r#"{"ok":true,"ready":true}"#)),
            Ok(())
        );
        assert_eq!(
            parse_health_response(&http_reply("200 OK", "", r#"{"ok":true,"ready":false}"#)),
            Err("voice helper is not ready".into())
        );
        assert_eq!(
            parse_health_response(&http_reply("200 OK", "", r#"{"ok":false,"ready":true}"#)),
            Err("voice helper is not ready".into())
        );
        assert_eq!(
            parse_health_response(&http_reply("302 Found", "Location: http://127.0.0.1:9999/\r\n", "{}")),
            Err("voice health request was refused".into())
        );
        assert_eq!(
            parse_health_response(&http_reply("503 Service Unavailable", "", r#"{"ok":false}"#)),
            Err("voice health request was refused".into())
        );
        assert_eq!(
            parse_health_response(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":true}"),
            Err("voice health response is invalid".into())
        );
        assert_eq!(
            parse_health_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            Err("voice health response is invalid".into())
        );
        let pad = "a".repeat(MAX_HEALTH_BODY_BYTES);
        let oversized = format!(r#"{{"ok":true,"pad":"{pad}"}}"#);
        assert!(oversized.len() > MAX_HEALTH_BODY_BYTES);
        assert_eq!(
            parse_health_response(&http_reply("200 OK", "", &oversized)),
            Err("voice health response is invalid".into())
        );
    }

    #[test]
    fn voice_probe_uses_loopback_http_without_redirects_and_honors_deadline() {
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };

        let mode = Arc::new(Mutex::new("ok"));
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let mode_ref = mode.clone();
        let req_ref = requests.clone();
        let stop_ref = stop.clone();
        let server = std::thread::spawn(move || {
            while !stop_ref.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        req_ref
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                        let selected = *mode_ref.lock().unwrap();
                        if selected == "stall" {
                            std::thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                        let raw = match selected {
                            "ok" => http_reply("200 OK", "", r#"{"ok":true}"#),
                            "not-ready" => {
                                http_reply("200 OK", "", r#"{"ok":true,"ready":false}"#)
                            }
                            "redirect" => http_reply(
                                "302 Found",
                                &format!("Location: http://{endpoint}/redirected\r\n"),
                                "{}",
                            ),
                            _ => http_reply("503 Service Unavailable", "", "{}"),
                        };
                        let _ = stream.write_all(&raw);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let settings = Settings {
            arguments: Vec::new(),
        };
        assert!(settings
            .probe(endpoint, Instant::now() + Duration::from_secs(2))
            .is_ok());
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(requests.lock().unwrap()[0].starts_with("GET /v1/health HTTP/1.1\r\n"));

        *mode.lock().unwrap() = "not-ready";
        assert!(matches!(
            settings.probe(endpoint, Instant::now() + Duration::from_secs(2)),
            Err(ProbeError::Request(reason)) if reason == "voice helper is not ready"
        ));

        *mode.lock().unwrap() = "redirect";
        assert!(matches!(
            settings.probe(endpoint, Instant::now() + Duration::from_secs(2)),
            Err(ProbeError::Request(reason)) if reason == "voice health request was refused"
        ));
        assert_eq!(
            requests.lock().unwrap().len(),
            3,
            "redirect must never be followed"
        );

        *mode.lock().unwrap() = "stall";
        assert!(matches!(
            settings.probe(endpoint, Instant::now() + Duration::from_millis(80)),
            Err(ProbeError::Request(reason)) if reason.contains("timed out")
        ));

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
    }
}
