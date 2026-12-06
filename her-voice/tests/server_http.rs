use her_voice::engine::{EngineError, FakeEngine};
use her_voice::server::{
    parse_loopback_listen, CliAction, CliConfig, LogSink, ServerConfig, ServerHandle,
    REPLY_MAX_BYTES,
};
use serde_json::Value;
use std::ffi::{c_int, c_void};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn encode_silk_v3(samples: &[i16], sample_rate_hz: i32) -> Vec<u8> {
    #[repr(C)]
    #[derive(Default)]
    struct EncControl {
        api_sample_rate: i32,
        max_internal_sample_rate: i32,
        packet_size: c_int,
        bit_rate: i32,
        packet_loss_percentage: c_int,
        complexity: c_int,
        use_in_band_fec: c_int,
        use_dtx: c_int,
    }

    extern "C" {
        fn SKP_Silk_SDK_Get_Encoder_Size(enc_size_bytes: *mut i32) -> c_int;
        fn SKP_Silk_SDK_InitEncoder(enc_state: *mut c_void, enc_status: *mut EncControl) -> c_int;
        fn SKP_Silk_SDK_Encode(
            enc_state: *mut c_void,
            enc_control: *const EncControl,
            samples_in: *const i16,
            n_samples_in: c_int,
            out_data: *mut u8,
            n_bytes_out: *mut i16,
        ) -> c_int;
    }

    let mut size: i32 = 0;
    // SAFETY: `size` is a valid stack pointer.
    assert_eq!(unsafe { SKP_Silk_SDK_Get_Encoder_Size(&mut size) }, 0);
    let mut state = vec![0u64; (size as usize).div_ceil(8)];
    let mut status = EncControl::default();
    // SAFETY: `state` has `size` bytes allocated and 8-byte aligned.
    assert_eq!(
        unsafe { SKP_Silk_SDK_InitEncoder(state.as_mut_ptr().cast::<c_void>(), &mut status) },
        0
    );

    let frame_samples = (sample_rate_hz / 50) as usize;
    let control = EncControl {
        api_sample_rate: sample_rate_hz,
        max_internal_sample_rate: sample_rate_hz.min(24_000),
        packet_size: frame_samples as c_int,
        bit_rate: 24_000,
        packet_loss_percentage: 0,
        complexity: 1,
        use_in_band_fec: 0,
        use_dtx: 0,
    };

    let mut out = vec![0x02];
    out.extend_from_slice(b"#!SILK_V3");
    for chunk in samples.chunks(frame_samples) {
        let mut pkt = [0u8; 1024];
        let mut n_out = pkt.len() as i16;
        // SAFETY: encoder state, control, input frame, and output buffer are valid.
        let rc = unsafe {
            SKP_Silk_SDK_Encode(
                state.as_mut_ptr().cast::<c_void>(),
                &control,
                chunk.as_ptr(),
                chunk.len() as c_int,
                pkt.as_mut_ptr(),
                &mut n_out,
            )
        };
        assert_eq!(rc, 0);
        out.extend_from_slice(&n_out.to_le_bytes());
        out.extend_from_slice(&pkt[..n_out as usize]);
    }
    out.extend_from_slice(&(-1i16).to_le_bytes());
    out
}

fn sine_pcm(sample_rate_hz: usize, duration_ms: usize) -> Vec<i16> {
    (0..sample_rate_hz * duration_ms / 1000)
        .map(|i| {
            let t = i as f32 / sample_rate_hz as f32;
            ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 10_000.0) as i16
        })
        .collect()
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("valid JSON response")
    }
}

fn parse_http_response(raw: &[u8]) -> HttpResponse {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response header separator");
    let head = std::str::from_utf8(&raw[..head_end]).expect("utf8 headers");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let headers: Vec<(String, String)> = lines
        .map(|line| {
            let (k, v) = line.split_once(':').expect("header colon");
            (k.trim().to_string(), v.trim().to_string())
        })
        .collect();
    let body = raw[head_end + 4..].to_vec();
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn send_raw_http(addr: std::net::SocketAddr, raw_request: &[u8]) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect loopback server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    stream.write_all(raw_request).expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    parse_http_response(&raw)
}

fn start_test_server(
    config: ServerConfig,
    engine: Arc<FakeEngine>,
) -> (ServerHandle, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_ref = logs.clone();
    let sink: LogSink = Arc::new(move |line: &str| {
        logs_ref.lock().unwrap().push(line.to_string());
    });
    let handle = ServerHandle::start(listener, config, engine, Some(sink)).expect("start server");
    (handle, logs)
}

#[test]
fn cli_config_validates_loopback_and_bounds() {
    let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        CliConfig::from_args(&args(&["her-voice", "--help"])).unwrap(),
        CliAction::Help
    );

    let ok = CliConfig::from_args(&args(&[
        "her-voice",
        "--listen",
        "127.0.0.1:18080",
        "--model-dir",
        "models/sensevoice",
    ]))
    .expect("valid default cli");
    assert_eq!(
        ok,
        CliAction::Run(CliConfig {
            listen: "127.0.0.1:18080".parse().unwrap(),
            model_dir: PathBuf::from("models/sensevoice"),
            threads: 4,
            max_seconds: 60,
            max_bytes: 4 * 1024 * 1024,
        })
    );

    let v6 = CliConfig::from_args(&args(&[
        "her-voice",
        "--listen",
        "[::1]:18081",
        "--model-dir",
        "m",
        "--threads",
        "16",
        "--max-seconds",
        "1",
        "--max-bytes",
        "65536",
    ]))
    .expect("valid ipv6 and min/max bounds");
    assert!(matches!(v6, CliAction::Run(c) if c.listen == "[::1]:18081".parse().unwrap()));

    for bad_listen in [
        "0.0.0.0:18080",
        "192.168.1.5:18080",
        "[::]:18080",
        "localhost:18080",
        "example.com:18080",
        "127.0.0.1:0",
        "127.0.0.1",
    ] {
        assert!(
            parse_loopback_listen(bad_listen).is_err(),
            "expected rejection for {bad_listen}"
        );
    }

    for bad_args in [
        args(&["her-voice", "--listen", "127.0.0.1:18080"]),
        args(&["her-voice", "--model-dir", "m"]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--threads",
            "0",
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--threads",
            "17",
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--max-seconds",
            "0",
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--max-seconds",
            "61",
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--max-bytes",
            "65535",
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--max-bytes",
            &(4 * 1024 * 1024 + 1).to_string(),
        ]),
        args(&[
            "her-voice",
            "--listen",
            "127.0.0.1:18080",
            "--model-dir",
            "m",
            "--unknown",
        ]),
    ] {
        assert!(
            CliConfig::from_args(&bad_args).is_err(),
            "expected error for {bad_args:?}"
        );
    }
}

#[test]
fn health_endpoint_tracks_engine_readiness_with_content_length() {
    let engine = Arc::new(FakeEngine::new("你好"));
    let (handle, _) = start_test_server(ServerConfig::default(), engine.clone());

    let req = b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let ok = send_raw_http(handle.addr(), req);
    assert_eq!(ok.status, 200);
    assert_eq!(ok.header("connection"), Some("close"));
    assert_eq!(
        ok.header("content-length")
            .and_then(|s| s.parse::<usize>().ok()),
        Some(ok.body.len())
    );
    assert_eq!(ok.json()["status"], "ok");
    assert_eq!(ok.json()["ok"], true);
    assert_eq!(ok.json()["ready"], true);

    engine.set_ready(false);
    let down = send_raw_http(handle.addr(), req);
    assert_eq!(down.status, 503);
    assert_eq!(down.json()["ok"], false);
    assert_eq!(down.json()["ready"], false);
    assert_eq!(down.header("connection"), Some("close"));
    assert_eq!(
        down.header("content-length")
            .and_then(|s| s.parse::<usize>().ok()),
        Some(down.body.len())
    );

    handle.shutdown();
}

#[test]
fn transcribe_endpoint_handles_valid_silk_caps_and_refuses_bad_requests_without_logging_audio() {
    let engine = Arc::new(FakeEngine::new("测试语音转文字"));
    let config = ServerConfig {
        max_seconds: 60,
        max_bytes: 65_536,
        ..ServerConfig::default()
    };
    let (handle, logs) = start_test_server(config, engine.clone());

    // 1. Valid 24 kHz SILK v3 stream
    let silk = encode_silk_v3(&sine_pcm(24_000, 120), 24_000);
    let mut req = format!(
        "POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        silk.len()
    )
    .into_bytes();
    req.extend_from_slice(&silk);

    let resp = send_raw_http(handle.addr(), &req);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("connection"), Some("close"));
    assert!(resp.header("transfer-encoding").is_none());
    let cl = resp
        .header("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .expect("Content-Length");
    assert_eq!(cl, resp.body.len());
    assert!(cl <= REPLY_MAX_BYTES);
    assert_eq!(resp.json()["text"], "测试语音转文字");
    assert_eq!(engine.sample_counts(), vec![16_000 * 120 / 1000]);

    // 2. Oversized reply from engine is capped so JSON body <= 16 KiB and valid UTF-8 JSON.
    engine.set_reply(Ok("字".repeat(20_000)));
    let capped = send_raw_http(handle.addr(), &req);
    assert_eq!(capped.status, 200);
    assert!(capped.body.len() <= REPLY_MAX_BYTES);
    assert!(!capped.json()["text"].as_str().unwrap().is_empty());

    // 3. Oversized request Content-Length (> max_bytes) refused with 413 without reading body.
    let big_req = format!(
        "POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        65_537
    );
    assert_eq!(send_raw_http(handle.addr(), big_req.as_bytes()).status, 413);

    // 4. Chunked transfer encoding refused with 400.
    let chunked = b"POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n";
    assert_eq!(send_raw_http(handle.addr(), chunked).status, 400);

    // 5. Missing Content-Length refused with 411.
    let no_len = b"POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    assert_eq!(send_raw_http(handle.addr(), no_len).status, 411);

    // 6. Malformed SILK refused with 400.
    let bad_silk = b"not-silk";
    let mut bad_req = format!(
        "POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bad_silk.len()
    )
    .into_bytes();
    bad_req.extend_from_slice(bad_silk);
    assert_eq!(send_raw_http(handle.addr(), &bad_req).status, 400);

    // 7. Unknown route / method -> 404 / 405.
    assert_eq!(
        send_raw_http(
            handle.addr(),
            b"GET /other HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .status,
        404
    );
    assert_eq!(
        send_raw_http(
            handle.addr(),
            b"GET /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .status,
        405
    );

    // 8. Engine error -> 500, Engine NotReady -> 503.
    engine.set_reply(Err(EngineError::Failed("decode_error")));
    assert_eq!(send_raw_http(handle.addr(), &req).status, 500);
    engine.set_ready(false);
    assert_eq!(send_raw_http(handle.addr(), &req).status, 503);

    handle.shutdown();

    let joined_logs = logs.lock().unwrap().join("\n");
    assert!(
        !joined_logs.contains("SILK_V3"),
        "audio header leaked to logs"
    );
    assert!(
        !joined_logs.contains("测试语音转文字"),
        "transcript leaked to logs"
    );
    assert!(
        !joined_logs.contains("not-silk"),
        "request body leaked to logs"
    );
}

#[test]
fn slow_dribbling_client_times_out_with_408_and_frees_worker() {
    use std::net::Shutdown;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let engine = Arc::new(FakeEngine::new("ok"));
    let config = ServerConfig {
        request_timeout: Duration::from_millis(200),
        ..ServerConfig::default()
    };
    let (handle, _) = start_test_server(config, engine);

    let run_dribble = |initial: &[u8], dribble_byte: u8| {
        let mut reader = TcpStream::connect(handle.addr()).expect("connect loopback server");
        reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set read timeout");
        let mut writer = reader.try_clone().expect("clone stream");
        writer
            .set_write_timeout(Some(Duration::from_secs(1)))
            .expect("set write timeout");
        writer.write_all(initial).expect("write initial bytes");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = stop.clone();
        let writer_thread = std::thread::spawn(move || {
            for _ in 0..20 {
                if stop_writer.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                if stop_writer.load(Ordering::Acquire) {
                    break;
                }
                if writer.write_all(&[dribble_byte]).is_err() {
                    break;
                }
            }
            let _ = writer.shutdown(Shutdown::Write);
        });

        let started = Instant::now();
        let mut raw = Vec::new();
        let read_res = reader.read_to_end(&mut raw);
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Release);
        let _ = writer_thread.join();

        match read_res {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
            Err(err) => panic!("read timeout response: {err}"),
        }
        let resp = parse_http_response(&raw);
        assert_eq!(
            resp.status, 408,
            "expected 408, got {} ({elapsed:?})",
            resp.status
        );
        assert_eq!(resp.json()["error"], "request_timeout");
        assert!(
            elapsed < Duration::from_secs(2),
            "expected prompt 408 near 200ms, took {elapsed:?}"
        );
    };

    // 1. Dribbling request headers
    run_dribble(b"POST /v1/transcribe ", b'x');
    // 2. Dribbling request body after headers complete
    run_dribble(
        b"POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 64\r\nConnection: close\r\n\r\n",
        0xAA,
    );

    // Worker slot freed and server still serves healthy requests.
    let health = send_raw_http(
        handle.addr(),
        b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(health.status, 200);
    handle.shutdown();
}

#[test]
fn binary_refuses_non_loopback_listen_at_startup() {
    let exe = env!("CARGO_BIN_EXE_her-voice");
    let out = Command::new(exe)
        .args(["--listen", "0.0.0.0:18080", "--model-dir", "."])
        .output()
        .expect("run her-voice");
    assert!(!out.status.success());
}

#[test]
fn transcribe_endpoint_parses_sensevoice_emotion_and_events_backward_compatibly() {
    let engine = Arc::new(FakeEngine::new("<|zh|><|HAPPY|><|Laughter|>今天心情真好"));
    let config = ServerConfig {
        max_seconds: 60,
        max_bytes: 65_536,
        ..ServerConfig::default()
    };
    let (handle, _logs) = start_test_server(config, engine.clone());

    let silk = encode_silk_v3(&sine_pcm(24_000, 120), 24_000);
    let post = || {
        let mut req = format!(
            "POST /v1/transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            silk.len()
        )
        .into_bytes();
        req.extend_from_slice(&silk);
        send_raw_http(handle.addr(), &req)
    };

    let happy = post();
    assert_eq!(happy.status, 200);
    let j = happy.json();
    assert_eq!(j["text"], "今天心情真好");
    assert_eq!(j["emotion"], "HAPPY");
    assert_eq!(j["events"], serde_json::json!(["Laughter"]));

    engine.set_reply(Ok("<|zh|><|NEUTRAL|><|Speech|>普通说话".to_string()));
    let neutral = post();
    assert_eq!(neutral.status, 200);
    let j = neutral.json();
    assert_eq!(j["text"], "普通说话");
    assert_eq!(j["emotion"], "NEUTRAL");
    assert!(j.get("events").is_none(), "Speech-only omits events: {j}");

    engine.set_reply(Ok(
        "<|en|><|ANGRY|><|Applause|><|BGM|><|INJECTED_TAG|>wait <|en|><|ANGRY|><|Laughter|>what"
            .to_string(),
    ));
    let multi = post();
    assert_eq!(multi.status, 200);
    let j = multi.json();
    assert_eq!(j["text"], "wait what");
    assert_eq!(j["emotion"], "ANGRY");
    assert_eq!(
        j["events"],
        serde_json::json!(["Applause", "BGM", "Laughter"])
    );

    engine.set_reply(Ok("纯文本无标签".to_string()));
    let plain = post();
    assert_eq!(plain.status, 200);
    let j = plain.json();
    assert_eq!(j["text"], "纯文本无标签");
    assert!(j.get("emotion").is_none(), "plain text omits emotion: {j}");
    assert!(j.get("events").is_none(), "plain text omits events: {j}");

    engine.set_reply(Ok(format!("<|zh|><|SAD|><|Cry|>{}", "泪".repeat(20_000))));
    let capped = post();
    assert_eq!(capped.status, 200);
    assert!(capped.body.len() <= REPLY_MAX_BYTES);
    let j = capped.json();
    assert_eq!(j["emotion"], "SAD");
    assert_eq!(j["events"], serde_json::json!(["Cry"]));
    assert!(!j["text"].as_str().unwrap().is_empty());

    handle.shutdown();
}
