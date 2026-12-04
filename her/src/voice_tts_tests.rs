//! Unit tests of `voice_tts` (#193): loopback-only enforcement, GPT-SoVITS HTTP client, TempWav RAII/sweep,
//! Component::Tts run-record serialization, and per-conversation opt-in.

use super::*;
use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
use std::collections::VecDeque;
use std::sync::Arc;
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
    let ok_transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(http_wav_reply(&wav)),
    )]));
    let client = GptSoVitsClient::with_transport(
        "http://127.0.0.1:9880",
        1_048_576,
        Arc::clone(&ok_transport) as Arc<dyn crate::loopback_http::Transport>,
    )
    .unwrap();
    let req = SynthesizeRequest {
        text: "你好世界".into(),
        text_lang: "auto".into(),
        ref_audio_path: "ref.wav".into(),
        prompt_text: "示例参考".into(),
        prompt_lang: "zh".into(),
    };
    let got = client.synthesize(&req, Instant::now() + Duration::from_secs(5)).unwrap();
    assert_eq!(got, wav);
    let sent = &ok_transport.written_requests()[0];
    let (head, body_str) = sent.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST /tts HTTP/1.1\r\n"));
    let captured_body: Value = serde_json::from_str(body_str).unwrap();
    assert_eq!(
        captured_body,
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

    let call = |step: Step, max_bytes: usize, timeout: Duration| {
        let transport = Arc::new(MemoryTransport::new(vec![step]));
        GptSoVitsClient::with_transport("http://127.0.0.1:9880", max_bytes, transport)
            .unwrap()
            .synthesize(&req, Instant::now() + timeout)
    };

    // 500 -> Refused
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 500 Err\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec(),
            )),
            1_048_576,
            Duration::from_secs(5),
        ),
        Err(TtsFailure::Refused)
    );

    // 302 redirect -> Refused (no redirect follow)
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9880/next\r\nContent-Length: 0\r\n\r\n".to_vec(),
            )),
            1_048_576,
            Duration::from_secs(5),
        ),
        Err(TtsFailure::Refused)
    );

    // Non-RIFF/WAVE body -> InvalidReply
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig::reply_bytes(http_wav_reply(b"not a wav clip"))),
            1_048_576,
            Duration::from_secs(5),
        ),
        Err(TtsFailure::InvalidReply)
    );

    // Body exceeding max_bytes -> TooLarge (both declared Content-Length and chunked/unbounded)
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig::reply_bytes(http_wav_reply(&wav))),
            wav.len() - 1,
            Duration::from_secs(5),
        ),
        Err(TtsFailure::TooLarge)
    );
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig::reply_bytes(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nRIFF0000WAVEexcess".to_vec(),
            )),
            12,
            Duration::from_secs(5),
        ),
        Err(TtsFailure::TooLarge)
    );

    // Timeout -> TimedOut
    assert_eq!(
        call(
            Step::Stream(ScriptedStreamConfig {
                write_plan: Vec::new(),
                read_plan: VecDeque::from([Ok(b"HTTP/1.1 200 OK\r\n".to_vec())]),
                delay_per_read: Duration::from_millis(120),
                delay_per_write: Duration::ZERO,
            }),
            1_048_576,
            Duration::from_millis(80),
        ),
        Err(TtsFailure::TimedOut)
    );

    // Connect refused -> Unreachable
    assert_eq!(
        call(
            Step::ConnectError(std::io::ErrorKind::ConnectionRefused, "refused"),
            1_048_576,
            Duration::from_secs(5),
        ),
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
