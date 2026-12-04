//! Local voice helper configuration and `/v1/health` readiness probing.
//! Process ownership, recovery and platform dispatch belong to supervisor_dependencies.
use super::*;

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
        self.probe_with(endpoint, deadline, &crate::loopback_http::TcpTransport)
    }

    pub(super) fn probe_with(
        &self,
        endpoint: SocketAddr,
        deadline: Instant,
        transport: &dyn crate::loopback_http::Transport,
    ) -> Result<(), ProbeError> {
        let head = probe_http_head(
            "voice",
            endpoint,
            "/v1/health",
            &[],
            deadline,
            MAX_HEALTH_HEAD_BYTES,
            transport,
        )?;
        if head.status != 200 {
            return Err(ProbeError::Request(
                "voice health request was refused".into(),
            ));
        }
        if head.header("transfer-encoding").is_some() {
            return Err(ProbeError::Request(
                "voice health response is invalid".into(),
            ));
        }
        let length = head
            .header("content-length")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|len| *len <= MAX_HEALTH_BODY_BYTES)
            .ok_or_else(|| ProbeError::Request("voice health response is invalid".into()))?;
        let resp = head
            .read_body(crate::loopback_http::ResponseLimits {
                max_head_bytes: MAX_HEALTH_HEAD_BYTES,
                max_body_bytes: MAX_HEALTH_BODY_BYTES,
            })
            .map_err(|err| probe_http_error("voice", err))?;
        if resp.body.len() != length {
            return Err(ProbeError::Request(
                "voice health response is invalid".into(),
            ));
        }
        validate_health_json(&resp.body).map_err(ProbeError::Request)
    }
}

fn validate_health_json(body: &[u8]) -> Result<(), String> {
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
    use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
    use std::collections::VecDeque;

    fn http_reply(status: &str, headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn probe_reply(raw: Vec<u8>) -> Result<(), ProbeError> {
        let endpoint: SocketAddr = "127.0.0.1:43106".parse().unwrap();
        let transport = MemoryTransport::new(vec![Step::Stream(ScriptedStreamConfig::reply_bytes(raw))]);
        let settings = Settings {
            arguments: Vec::new(),
        };
        settings.probe_with(endpoint, Instant::now() + Duration::from_secs(2), &transport)
    }

    #[test]
    fn voice_health_accepts_ok_and_optional_ready_and_rejects_bad_replies() {
        assert!(probe_reply(http_reply("200 OK", "", r#"{"ok":true}"#)).is_ok());
        assert!(probe_reply(http_reply("200 OK", "", r#"{"ok":true,"ready":true}"#)).is_ok());
        assert!(matches!(
            probe_reply(http_reply("200 OK", "", r#"{"ok":true,"ready":false}"#)),
            Err(ProbeError::Request(reason)) if reason == "voice helper is not ready"
        ));
        assert!(matches!(
            probe_reply(http_reply("200 OK", "", r#"{"ok":false,"ready":true}"#)),
            Err(ProbeError::Request(reason)) if reason == "voice helper is not ready"
        ));
        assert!(matches!(
            probe_reply(http_reply(
                "302 Found",
                "Location: http://127.0.0.1:9999/\r\n",
                "{}"
            )),
            Err(ProbeError::Request(reason)) if reason == "voice health request was refused"
        ));
        assert!(matches!(
            probe_reply(http_reply("503 Service Unavailable", "", r#"{"ok":false}"#)),
            Err(ProbeError::Request(reason)) if reason == "voice health request was refused"
        ));
        assert!(matches!(
            probe_reply(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"ok\":true}".to_vec()),
            Err(ProbeError::Request(reason)) if reason == "voice health response is invalid"
        ));
        assert!(matches!(
            probe_reply(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec()),
            Err(ProbeError::Request(reason)) if reason == "voice health response is invalid"
        ));
        let pad = "a".repeat(MAX_HEALTH_BODY_BYTES);
        let oversized = format!(r#"{{"ok":true,"pad":"{pad}"}}"#);
        assert!(oversized.len() > MAX_HEALTH_BODY_BYTES);
        assert!(matches!(
            probe_reply(http_reply("200 OK", "", &oversized)),
            Err(ProbeError::Request(reason)) if reason == "voice health response is invalid"
        ));
    }

    #[test]
    fn voice_probe_uses_loopback_http_without_redirects_and_honors_deadline() {
        let endpoint: SocketAddr = "127.0.0.1:43106".parse().unwrap();
        let transport = MemoryTransport::new(vec![
            Step::Stream(ScriptedStreamConfig::reply_bytes(http_reply(
                "200 OK",
                "",
                r#"{"ok":true}"#,
            ))),
            Step::Stream(ScriptedStreamConfig::reply_bytes(http_reply(
                "200 OK",
                "",
                r#"{"ok":true,"ready":false}"#,
            ))),
            Step::Stream(ScriptedStreamConfig::reply_bytes(http_reply(
                "302 Found",
                &format!("Location: http://{endpoint}/redirected\r\n"),
                "{}",
            ))),
            Step::Stream(ScriptedStreamConfig {
                write_plan: Vec::new(),
                read_plan: VecDeque::from([Ok(b"HTTP/1.1 200 ".to_vec())]),
                delay_per_read: Duration::from_millis(120),
                delay_per_write: Duration::ZERO,
            }),
            Step::ConnectError(std::io::ErrorKind::ConnectionRefused, "refused"),
        ]);
        let settings = Settings {
            arguments: Vec::new(),
        };

        assert!(settings
            .probe_with(endpoint, Instant::now() + Duration::from_secs(2), &transport)
            .is_ok());
        assert_eq!(transport.connect_count(), 1);
        assert!(transport.written_requests()[0].starts_with("GET /v1/health HTTP/1.1\r\n"));

        assert!(matches!(
            settings.probe_with(endpoint, Instant::now() + Duration::from_secs(2), &transport),
            Err(ProbeError::Request(reason)) if reason == "voice helper is not ready"
        ));

        assert!(matches!(
            settings.probe_with(endpoint, Instant::now() + Duration::from_secs(2), &transport),
            Err(ProbeError::Request(reason)) if reason == "voice health request was refused"
        ));
        assert_eq!(
            transport.connect_count(),
            3,
            "redirect must never be followed"
        );

        assert!(matches!(
            settings.probe_with(endpoint, Instant::now() + Duration::from_millis(80), &transport),
            Err(ProbeError::Request(reason)) if reason.contains("timed out")
        ));

        assert!(matches!(
            settings.probe_with(endpoint, Instant::now() + Duration::from_secs(2), &transport),
            Err(ProbeError::Connect(std::io::ErrorKind::ConnectionRefused))
        ));
    }
}
