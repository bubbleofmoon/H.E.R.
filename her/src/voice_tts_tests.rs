//! Unit tests of `voice_tts` (#193): loopback-only enforcement, GPT-SoVITS HTTP client, TempWav RAII/sweep,
//! Component::Tts run-record serialization, and per-conversation opt-in.

use super::*;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn valid_pcm_wav(duration_half_secs: usize) -> Vec<u8> {
    let data_bytes = 16_000 * duration_half_secs; // 16kHz mono 16-bit = 32000 B/s
    let riff_size = 36 + data_bytes;
    let mut out = Vec::with_capacity(8 + riff_size);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(riff_size as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    out.resize(out.len() + data_bytes, 0);
    out
}

fn runtime(label: &str) -> (PathBuf, RuntimeContext) {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-tts-{label}-{}", crate::turn_ledger::mint_id(""))),
    );
    for dir in ["config", "data/logs", "resources/audio", "user/dsh"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(
        root.join("config/config.json"),
        json!({"consoleToken": "synthetic-tts-token-123456"}).to_string(),
    )
    .unwrap();
    std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    (root, context)
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    line: String,
    body: Value,
}

struct FakeTtsServer {
    origin: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

fn spawn_fake_tts(reply: Option<Vec<u8>>) -> FakeTtsServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            let captured = loop {
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&data[..end]).to_string();
                    let length = head
                        .split("\r\n")
                        .skip(1)
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + length {
                        let line = head.split("\r\n").next().unwrap_or("").to_string();
                        let body = serde_json::from_slice(&data[end + 4..end + 4 + length]).unwrap_or(Value::Null);
                        break CapturedRequest { line, body };
                    }
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break CapturedRequest { line: String::new(), body: Value::Null },
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            };
            seen.lock().unwrap().push(captured);
            match &reply {
                Some(bytes) => {
                    let _ = stream.write_all(bytes);
                }
                None => held.push(stream),
            }
        }
    });
    FakeTtsServer { origin, requests }
}

fn http_wav_reply(wav: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        wav.len()
    )
    .into_bytes();
    reply.extend_from_slice(wav);
    reply
}

#[test]
fn gpt_sovits_client_refuses_non_loopback_endpoints() {
    for valid in ["http://127.0.0.1:9880", "http://[::1]:9880", "http://127.0.0.2:9880"] {
        assert!(GptSoVitsClient::new(valid, 1_048_576).is_some(), "{valid}");
    }
    for invalid in [
        "http://localhost:9880",
        "https://127.0.0.1:9880",
        "http://127.0.0.1:9880/tts",
        "http://192.168.1.20:9880",
        "https://api.example.test:443",
        "http://user@127.0.0.1:9880",
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "",
    ] {
        assert!(GptSoVitsClient::new(invalid, 1_048_576).is_none(), "must refuse non-loopback {invalid}");
    }
}

#[test]
fn gpt_sovits_client_posts_payload_and_validates_wav_response_and_failures() {
    let wav = valid_pcm_wav(1);
    let server = spawn_fake_tts(Some(http_wav_reply(&wav)));
    let client = GptSoVitsClient::new(&server.origin, 1_048_576).unwrap();
    let req = SynthesizeRequest {
        text: "你好世界".into(),
        text_lang: "auto".into(),
        ref_audio_path: "ref.wav".into(),
        prompt_text: "示例参考".into(),
        prompt_lang: "zh".into(),
    };
    let got = client.synthesize(&req, Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(got, wav);
    let captured = server.requests.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].line, "POST /tts HTTP/1.1");
    assert_eq!(
        captured[0].body,
        json!({
            "text": "你好世界",
            "text_lang": "auto",
            "ref_audio_path": "ref.wav",
            "prompt_text": "示例参考",
            "prompt_lang": "zh",
            "media_type": "wav",
            "streaming_mode": false,
        })
    );

    // 500 -> Refused
    let err_500 = spawn_fake_tts(Some(b"HTTP/1.1 500 Err\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec()));
    assert_eq!(
        GptSoVitsClient::new(&err_500.origin, 1_048_576).unwrap().synthesize(&req, Instant::now() + Duration::from_secs(5)),
        Err(TtsFailure::Refused)
    );

    // Non-RIFF/WAVE body -> InvalidReply
    let bad_wav = spawn_fake_tts(Some(http_wav_reply(b"not a wav clip")));
    assert_eq!(
        GptSoVitsClient::new(&bad_wav.origin, 1_048_576).unwrap().synthesize(&req, Instant::now() + Duration::from_secs(5)),
        Err(TtsFailure::InvalidReply)
    );

    // Body exceeding max_bytes -> TooLarge
    let too_big = spawn_fake_tts(Some(http_wav_reply(&wav)));
    assert_eq!(
        GptSoVitsClient::new(&too_big.origin, wav.len() - 1).unwrap().synthesize(&req, Instant::now() + Duration::from_secs(5)),
        Err(TtsFailure::TooLarge)
    );

    // Timeout -> TimedOut
    let silent = spawn_fake_tts(None);
    assert_eq!(
        GptSoVitsClient::new(&silent.origin, 1_048_576).unwrap().synthesize(&req, Instant::now() + Duration::from_millis(250)),
        Err(TtsFailure::TimedOut)
    );

    // Closed port -> Unreachable
    assert_eq!(
        GptSoVitsClient::new("http://127.0.0.1:1", 1_048_576).unwrap().synthesize(&req, Instant::now() + Duration::from_secs(5)),
        Err(TtsFailure::Unreachable)
    );
}

#[test]
fn temp_wav_drops_unconditionally_and_sweeps_stale_files() {
    let (root, context) = runtime("temp-wav");
    let wav = valid_pcm_wav(1);
    let staged_path = {
        let temp = TempWav::create(&context, &wav).unwrap();
        let p = temp.path().to_path_buf();
        assert!(p.exists());
        assert!(p.starts_with(std::fs::canonicalize(root.join("data/voice/tts-tmp")).unwrap()));
        assert_eq!(std::fs::read(&p).unwrap(), wav);
        p
    };
    assert!(!staged_path.exists(), "TempWav Drop must delete the temp file");

    // Stale file from a dead child process is swept; unrelated file and live-pid file stay.
    let mut child = crate::subprocess::command_without_console(std::env::current_exe().unwrap())
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let dead_pid = child.id();
    let _ = child.wait();

    let tmp_dir = root.join("data/voice/tts-tmp");
    let stale = tmp_dir.join(format!("tts-{dead_pid}-1-0.wav"));
    let live_recent = tmp_dir.join(format!(
        "tts-{}-{}-99.wav",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
    ));
    let keep = tmp_dir.join("unrelated.wav");
    std::fs::write(&stale, b"stale").unwrap();
    std::fs::write(&live_recent, b"live").unwrap();
    std::fs::write(&keep, b"keep").unwrap();

    let removed = TempWav::sweep_stale(&context);
    assert_eq!(removed, 1);
    assert!(!stale.exists(), "dead-pid tts temp file must be swept");
    assert!(live_recent.exists(), "live-pid recent temp file must not be swept");
    assert!(keep.exists(), "non-tts temp file must not be swept");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn component_tts_serializes_and_opt_in_resolves_conversation_then_global() {
    let (root, context) = runtime("opt-in");
    assert_eq!(serde_json::to_value(Component::Tts).unwrap(), json!("tts"));
    assert_eq!(serde_json::from_value::<Component>(json!("tts")).unwrap(), Component::Tts);

    record_event(&context, Outcome::Failed, TtsFailure::Unreachable.log_reason());
    let page = crate::recovery_log::page(&context, &crate::run_record::Query {
        component: Some(Component::Tts),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].component, Component::Tts);

    let cfg_off = json!({});
    assert!(!is_opted_in(&context, &cfg_off, "group:101"), "default off");
    let cfg_on = json!({"socialV2": {"voice": {"tts": {"enabled": true}}}});
    assert!(is_opted_in(&context, &cfg_on, "group:101"));

    // Admitted conversation override wins over global.
    let mut cfg_admit = cfg_on.clone();
    cfg_admit["allow"] = json!({"groups": [101], "private": []});
    std::fs::write(root.join("config/config.json"), cfg_admit.to_string()).unwrap();
    crate::settings::apply_conversation(&context, "group:101", "conversation.voiceTts", &json!(false), "administrator", "console").unwrap();
    assert!(!is_opted_in(&context, &cfg_on, "group:101"));

    crate::settings::reset_conversation(&context, "group:101", "conversation.voiceTts", "administrator").unwrap();
    assert!(is_opted_in(&context, &cfg_on, "group:101"));

    let _ = std::fs::remove_dir_all(&root);
}
