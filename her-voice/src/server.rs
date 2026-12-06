//! Loopback HTTP/1.1 server and CLI configuration for `her-voice`.

use crate::engine::{EngineError, SttEngine, TranscribeResult};
use crate::silk;
use serde::Serialize;
use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const DEFAULT_THREADS: usize = 4;
pub const MIN_THREADS: usize = 1;
pub const MAX_THREADS: usize = 16;

pub const DEFAULT_MAX_SECONDS: u64 = 60;
pub const MIN_MAX_SECONDS: u64 = 1;
pub const MAX_MAX_SECONDS: u64 = 60;

pub const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_MAX_BYTES: usize = 64 * 1024;
pub const MAX_MAX_BYTES: usize = 4 * 1024 * 1024;

pub const REPLY_MAX_BYTES: usize = 16 * 1024;
const HEAD_MAX_BYTES: usize = 8 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_REQUESTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliConfig {
    pub listen: SocketAddr,
    pub model_dir: PathBuf,
    pub threads: usize,
    pub max_seconds: u64,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Run(CliConfig),
}

pub fn parse_loopback_listen(raw: &str) -> Result<SocketAddr, ConfigError> {
    if raw.is_empty()
        || raw.trim() != raw
        || raw
            .chars()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
    {
        return Err(ConfigError(
            "--listen must be a literal loopback <ip>:<port> without whitespace".into(),
        ));
    }
    let addr: SocketAddr = raw.parse().map_err(|_| {
        ConfigError("--listen must be a literal loopback IPv4 or [IPv6]:port address".into())
    })?;
    if !addr.ip().is_loopback() {
        return Err(ConfigError(
            "--listen must use a loopback IP address (127.0.0.1 or [::1])".into(),
        ));
    }
    if addr.port() == 0 {
        return Err(ConfigError("--listen requires a non-zero port".into()));
    }
    Ok(addr)
}

fn take_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
) -> Result<&'a str, ConfigError> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .filter(|value| !value.is_empty() && !value.starts_with("--"))
        .ok_or_else(|| ConfigError(format!("missing value for {flag}")))
}

impl CliConfig {
    pub fn from_args(args: &[String]) -> Result<CliAction, ConfigError> {
        let mut listen: Option<SocketAddr> = None;
        let mut model_dir: Option<PathBuf> = None;
        let mut threads: Option<usize> = None;
        let mut max_seconds: Option<u64> = None;
        let mut max_bytes: Option<usize> = None;

        let mut i = 1usize;
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => return Ok(CliAction::Help),
                "--listen" => {
                    if listen.is_some() {
                        return Err(ConfigError("--listen specified more than once".into()));
                    }
                    let val = take_value(args, &mut i, "--listen")?;
                    listen = Some(parse_loopback_listen(val)?);
                }
                "--model-dir" => {
                    if model_dir.is_some() {
                        return Err(ConfigError("--model-dir specified more than once".into()));
                    }
                    let val = take_value(args, &mut i, "--model-dir")?;
                    if val.trim().is_empty() {
                        return Err(ConfigError("--model-dir must not be empty".into()));
                    }
                    model_dir = Some(PathBuf::from(val));
                }
                "--threads" => {
                    if threads.is_some() {
                        return Err(ConfigError("--threads specified more than once".into()));
                    }
                    let val = take_value(args, &mut i, "--threads")?;
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| ConfigError("--threads must be an integer".into()))?;
                    if !(MIN_THREADS..=MAX_THREADS).contains(&parsed) {
                        return Err(ConfigError(format!(
                            "--threads must be in {MIN_THREADS}..={MAX_THREADS}"
                        )));
                    }
                    threads = Some(parsed);
                }
                "--max-seconds" => {
                    if max_seconds.is_some() {
                        return Err(ConfigError("--max-seconds specified more than once".into()));
                    }
                    let val = take_value(args, &mut i, "--max-seconds")?;
                    let parsed = val
                        .parse::<u64>()
                        .map_err(|_| ConfigError("--max-seconds must be an integer".into()))?;
                    if !(MIN_MAX_SECONDS..=MAX_MAX_SECONDS).contains(&parsed) {
                        return Err(ConfigError(format!(
                            "--max-seconds must be in {MIN_MAX_SECONDS}..={MAX_MAX_SECONDS}"
                        )));
                    }
                    max_seconds = Some(parsed);
                }
                "--max-bytes" => {
                    if max_bytes.is_some() {
                        return Err(ConfigError("--max-bytes specified more than once".into()));
                    }
                    let val = take_value(args, &mut i, "--max-bytes")?;
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| ConfigError("--max-bytes must be an integer".into()))?;
                    if !(MIN_MAX_BYTES..=MAX_MAX_BYTES).contains(&parsed) {
                        return Err(ConfigError(format!(
                            "--max-bytes must be in {MIN_MAX_BYTES}..={MAX_MAX_BYTES}"
                        )));
                    }
                    max_bytes = Some(parsed);
                }
                unknown => {
                    return Err(ConfigError(format!("unknown argument: {unknown}")));
                }
            }
            i += 1;
        }

        let listen = listen.ok_or_else(|| ConfigError("--listen is required".into()))?;
        let model_dir = model_dir.ok_or_else(|| ConfigError("--model-dir is required".into()))?;

        Ok(CliAction::Run(CliConfig {
            listen,
            model_dir,
            threads: threads.unwrap_or(DEFAULT_THREADS),
            max_seconds: max_seconds.unwrap_or(DEFAULT_MAX_SECONDS),
            max_bytes: max_bytes.unwrap_or(DEFAULT_MAX_BYTES),
        }))
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub max_seconds: u64,
    pub max_bytes: usize,
    pub request_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_seconds: DEFAULT_MAX_SECONDS,
            max_bytes: DEFAULT_MAX_BYTES,
            request_timeout: SOCKET_TIMEOUT,
        }
    }
}

impl ServerConfig {
    fn validate(&self) -> Result<(), std::io::Error> {
        if !(MIN_MAX_SECONDS..=MAX_MAX_SECONDS).contains(&self.max_seconds) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_seconds out of range",
            ));
        }
        if !(MIN_MAX_BYTES..=MAX_MAX_BYTES).contains(&self.max_bytes) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_bytes out of range",
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "request_timeout must be non-zero",
            ));
        }
        Ok(())
    }
}

pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

fn emit_log(sink: &Option<LogSink>, line: &str) {
    if let Some(sink) = sink {
        sink(line);
    } else {
        eprintln!("{line}");
    }
}

struct ActiveWorkerGuard(Arc<AtomicUsize>);

impl Drop for ActiveWorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct ServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ServerHandle {
    pub fn start(
        listener: TcpListener,
        config: ServerConfig,
        engine: Arc<dyn SttEngine>,
        log_sink: Option<LogSink>,
    ) -> Result<Self, std::io::Error> {
        config.validate()?;
        let addr = listener.local_addr()?;
        if !addr.ip().is_loopback() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "listener must bind a loopback IP address",
            ));
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_flag = shutdown.clone();
        let join = thread::spawn(move || {
            accept_loop(listener, config, engine, log_sink, stop_flag);
        });
        Ok(Self {
            addr,
            shutdown,
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.stop_inner();
        }
    }
}

pub fn run_blocking(
    listener: TcpListener,
    config: ServerConfig,
    engine: Arc<dyn SttEngine>,
    log_sink: Option<LogSink>,
) -> Result<(), std::io::Error> {
    config.validate()?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "listener must bind a loopback IP address",
        ));
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    accept_loop(listener, config, engine, log_sink, shutdown);
    Ok(())
}

fn accept_loop(
    listener: TcpListener,
    config: ServerConfig,
    engine: Arc<dyn SttEngine>,
    log_sink: Option<LogSink>,
    shutdown: Arc<AtomicBool>,
) {
    let active = Arc::new(AtomicUsize::new(0));
    while !shutdown.load(Ordering::Acquire) {
        let Ok((stream, _peer)) = listener.accept() else {
            break;
        };
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let prev = active.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_REQUESTS {
            active.fetch_sub(1, Ordering::AcqRel);
            let mut stream = stream;
            let _ = write_json_response(
                &mut stream,
                503,
                "Service Unavailable",
                br#"{"error":"busy"}"#,
            );
            continue;
        }
        let guard = ActiveWorkerGuard(active.clone());
        let config = config.clone();
        let engine = engine.clone();
        let log_sink = log_sink.clone();
        thread::spawn(move || {
            let _guard = guard;
            handle_connection(stream, &config, engine.as_ref(), &log_sink);
        });
    }
}

#[derive(Serialize)]
struct TranscribeOk<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    emotion: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    events: &'a Vec<String>,
}

fn bounded_transcribe_json(result: &TranscribeResult) -> Vec<u8> {
    let text = result.text.as_str();
    let emotion = result.emotion.as_deref();
    let events = &result.events;
    if let Ok(full) = serde_json::to_vec(&TranscribeOk {
        text,
        emotion,
        events,
    }) {
        if full.len() <= REPLY_MAX_BYTES {
            return full;
        }
    }
    let indices: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
    let empty_events = Vec::new();
    let (use_emotion, use_events) = match serde_json::to_vec(&TranscribeOk {
        text: "",
        emotion,
        events,
    }) {
        Ok(base) if base.len() <= REPLY_MAX_BYTES => (emotion, events),
        _ => (None, &empty_events),
    };
    let mut lo = 0usize;
    let mut hi = indices.len();
    let mut best = serde_json::to_vec(&TranscribeOk {
        text: "",
        emotion: use_emotion,
        events: use_events,
    })
    .unwrap_or_else(|_| br#"{"text":""}"#.to_vec());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let byte_end = indices.get(mid).copied().unwrap_or(text.len());
        if let Ok(encoded) = serde_json::to_vec(&TranscribeOk {
            text: &text[..byte_end],
            emotion: use_emotion,
            events: use_events,
        }) {
            if encoded.len() <= REPLY_MAX_BYTES {
                best = encoded;
                lo = mid;
                continue;
            }
        }
        hi = mid - 1;
    }
    best
}

fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

type HeadResult = Result<(Vec<u8>, usize), (u16, &'static str, &'static [u8])>;

fn set_remaining_read_timeout(
    stream: &TcpStream,
    deadline: Instant,
) -> Result<(), (u16, &'static str, &'static [u8])> {
    let now = Instant::now();
    if now >= deadline {
        return Err((408, "Request Timeout", br#"{"error":"request_timeout"}"#));
    }
    // Clamp to at least 1 ms so Winsock SO_RCVTIMEO never treats 0 ms as an infinite timeout.
    let remaining = deadline.duration_since(now).max(Duration::from_millis(1));
    let _ = stream.set_read_timeout(Some(remaining));
    Ok(())
}

fn read_request_head(stream: &mut TcpStream, deadline: Instant) -> HeadResult {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok((buf, pos));
        }
        if buf.len() >= HEAD_MAX_BYTES {
            return Err((
                431,
                "Request Header Fields Too Large",
                br#"{"error":"headers_too_large"}"#,
            ));
        }
        set_remaining_read_timeout(stream, deadline)?;
        match stream.read(&mut chunk) {
            Ok(0) => return Err((400, "Bad Request", br#"{"error":"incomplete_request"}"#)),
            Ok(n) => {
                let take = n.min(HEAD_MAX_BYTES - buf.len());
                buf.extend_from_slice(&chunk[..take]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    return Ok((buf, pos));
                }
                if buf.len() >= HEAD_MAX_BYTES {
                    return Err((
                        431,
                        "Request Header Fields Too Large",
                        br#"{"error":"headers_too_large"}"#,
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "Request Timeout", br#"{"error":"request_timeout"}"#));
            }
            Err(_) => return Err((400, "Bad Request", br#"{"error":"read_failed"}"#)),
        }
    }
}

fn read_request_body(
    stream: &mut TcpStream,
    dst: &mut [u8],
    deadline: Instant,
) -> Result<(), (u16, &'static str, &'static [u8])> {
    let mut offset = 0usize;
    while offset < dst.len() {
        set_remaining_read_timeout(stream, deadline)?;
        match stream.read(&mut dst[offset..]) {
            Ok(0) => return Err((400, "Bad Request", br#"{"error":"incomplete_body"}"#)),
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "Request Timeout", br#"{"error":"request_timeout"}"#));
            }
            Err(_) => return Err((400, "Bad Request", br#"{"error":"incomplete_body"}"#)),
        }
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    config: &ServerConfig,
    engine: &dyn SttEngine,
    log_sink: &Option<LogSink>,
) {
    let deadline = Instant::now() + config.request_timeout;
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));

    let (buf, head_end) = match read_request_head(&mut stream, deadline) {
        Ok(parts) => parts,
        Err((code, reason, body)) => {
            let _ = write_json_response(&mut stream, code, reason, body);
            return;
        }
    };

    let Ok(head_str) = std::str::from_utf8(&buf[..head_end]) else {
        let _ = write_json_response(
            &mut stream,
            400,
            "Bad Request",
            br#"{"error":"invalid_utf8"}"#,
        );
        return;
    };

    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) = (
        req_parts.next(),
        req_parts.next(),
        req_parts.next(),
        req_parts.next(),
    ) else {
        let _ = write_json_response(
            &mut stream,
            400,
            "Bad Request",
            br#"{"error":"bad_request_line"}"#,
        );
        return;
    };
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        let _ = write_json_response(
            &mut stream,
            400,
            "Bad Request",
            br#"{"error":"unsupported_http_version"}"#,
        );
        return;
    }

    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            let _ = write_json_response(
                &mut stream,
                400,
                "Bad Request",
                br#"{"error":"malformed_header"}"#,
            );
            return;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            let _ = write_json_response(
                &mut stream,
                400,
                "Bad Request",
                br#"{"error":"chunked_not_supported"}"#,
            );
            return;
        }
        if name.eq_ignore_ascii_case("content-length") {
            let Ok(parsed) = value.parse::<usize>() else {
                let _ = write_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    br#"{"error":"invalid_content_length"}"#,
                );
                return;
            };
            if let Some(prev) = content_length {
                if prev != parsed {
                    let _ = write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        br#"{"error":"conflicting_content_length"}"#,
                    );
                    return;
                }
            }
            content_length = Some(parsed);
        }
    }

    let path = target.split('?').next().unwrap_or(target);
    match (method, path) {
        ("GET", "/v1/health") => {
            if engine.is_ready() {
                let _ = write_json_response(
                    &mut stream,
                    200,
                    "OK",
                    br#"{"ok":true,"ready":true,"status":"ok"}"#,
                );
            } else {
                let _ = write_json_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    br#"{"ok":false,"ready":false,"status":"unavailable"}"#,
                );
            }
        }
        ("POST", "/v1/health") | ("GET", "/v1/transcribe") => {
            let _ = write_json_response(
                &mut stream,
                405,
                "Method Not Allowed",
                br#"{"error":"method_not_allowed"}"#,
            );
        }
        ("POST", "/v1/transcribe") => {
            let Some(len) = content_length else {
                let _ = write_json_response(
                    &mut stream,
                    411,
                    "Length Required",
                    br#"{"error":"length_required"}"#,
                );
                return;
            };
            if len == 0 {
                let _ = write_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    br#"{"error":"empty_body"}"#,
                );
                return;
            }
            if len > config.max_bytes {
                emit_log(log_sink, "[her-voice] transcribe_error=payload_too_large");
                let _ = write_json_response(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    br#"{"error":"payload_too_large"}"#,
                );
                return;
            }

            let initial = &buf[head_end + 4..];
            let mut body = Vec::with_capacity(len);
            if initial.len() >= len {
                body.extend_from_slice(&initial[..len]);
            } else {
                body.extend_from_slice(initial);
                let start = body.len();
                body.resize(len, 0);
                if let Err((code, reason, err_body)) =
                    read_request_body(&mut stream, &mut body[start..], deadline)
                {
                    if code == 400 {
                        emit_log(log_sink, "[her-voice] transcribe_error=incomplete_body");
                    } else if code == 408 {
                        emit_log(log_sink, "[her-voice] transcribe_error=request_timeout");
                    }
                    let _ = write_json_response(&mut stream, code, reason, err_body);
                    return;
                }
            }

            let pcm = match silk::decode_silk_to_16k_f32(&body, config.max_seconds) {
                Ok(pcm) => pcm,
                Err(_) => {
                    emit_log(log_sink, "[her-voice] transcribe_error=invalid_silk");
                    let _ = write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        br#"{"error":"invalid_silk"}"#,
                    );
                    return;
                }
            };

            match engine.transcribe_structured(&pcm) {
                Ok(result) => {
                    let json = bounded_transcribe_json(&result);
                    let _ = write_json_response(&mut stream, 200, "OK", &json);
                }
                Err(EngineError::NotReady) => {
                    emit_log(log_sink, "[her-voice] transcribe_error=engine_unavailable");
                    let _ = write_json_response(
                        &mut stream,
                        503,
                        "Service Unavailable",
                        br#"{"error":"engine_unavailable"}"#,
                    );
                }
                Err(EngineError::Failed(reason)) => {
                    emit_log(log_sink, &format!("[her-voice] transcribe_error={reason}"));
                    let _ = write_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        br#"{"error":"transcription_failed"}"#,
                    );
                }
            }
        }
        (_, "/v1/health") | (_, "/v1/transcribe") => {
            let _ = write_json_response(
                &mut stream,
                405,
                "Method Not Allowed",
                br#"{"error":"method_not_allowed"}"#,
            );
        }
        _ => {
            let _ = write_json_response(&mut stream, 404, "Not Found", br#"{"error":"not_found"}"#);
        }
    }
}
