//! Thin HTTP console adapter over `voice_delivery` for `/api/voice/*`, `/api/send/voice`,
//! `/api/socialV2/voices`, `/api/socialV2/send-voice`, and `/api/socialV2/say-voice`.

use super::*;
use crate::voice_delivery::{
    self, AiSendVoiceRequest, ListVoicesRequest, OperatorSendVoiceRequest, SayVoiceRequest,
    TextFallbackRequest, VoiceDeliveryAdapter,
};

struct ConsoleVoiceDelivery;

impl VoiceDeliveryAdapter for ConsoleVoiceDelivery {
    fn onebot(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
    ) -> Result<crate::onebot::OneBot, String> {
        voice_delivery::onebot_for_runtime(context, cfg)
    }

    fn check_mute(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        token: &str,
    ) -> Result<(), (u16, String)> {
        mute_send_denial(context, cfg, key, token)
    }

    fn send_fallback_text(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        req: &TextFallbackRequest<'_>,
    ) -> (u16, Value) {
        say_voice_fallback_text(context, cfg, req)
    }
}

fn parse_body(body: &str) -> Value {
    serde_json::from_str::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn js_member(body: &Value, name: &str) -> String {
    body.get(name)
        .filter(|v| !v.is_null())
        .map(social_policy_js_string)
        .unwrap_or_default()
}

fn first_member(body: &Value, names: &[&str]) -> String {
    names
        .iter()
        .find_map(|n| {
            body.get(*n)
                .filter(|v| !v.is_null())
                .map(social_policy_js_string)
        })
        .unwrap_or_default()
}

fn err(status: u16, message: impl Into<String>) -> (u16, Value) {
    (status, json!({ "ok": false, "error": message.into() }))
}

/// `GET /api/voice/list` and `GET /api/socialV2/voices`.
pub(super) fn handle_voice_list(
    context: &RuntimeContext,
    params: &HashMap<String, String>,
    headers: &HashMap<String, String>,
    cfg: &Value,
) -> Result<Value, (u16, String)> {
    let key = params.get("key").map(|s| s.trim()).unwrap_or("");
    let agent_token = headers
        .get("x-agent-token")
        .map(String::as_str)
        .unwrap_or("");
    let probe = params.get("probe").map(|p| p != "0").unwrap_or(true);
    voice_delivery::list_voices(
        context,
        cfg,
        &ListVoicesRequest {
            key,
            agent_token,
            probe,
        },
    )
}

/// `POST /api/voice/send` and `POST /api/send/voice` (operator channel, console token).
pub(super) fn operator_send(
    context: &RuntimeContext,
    cfg: &Value,
    path: &str,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let agent_token = headers
        .get("x-agent-token")
        .map(|t| t.trim())
        .unwrap_or("");
    if path == "/api/send/voice" && !agent_token.is_empty() {
        return err(
            403,
            "这个接口口令仅限发起二代仿真语音投递时使用，填报参数请写齐目标对话和口令密码后再递交",
        );
    }
    let b = parse_body(body);
    let key = first_member(&b, &["target", "key"]);
    let file = first_member(&b, &["file", "path"]);
    voice_delivery::operator_send_voice(
        context,
        cfg,
        &OperatorSendVoiceRequest {
            key: &key,
            file: &file,
            volume: b.get("volume"),
            normalize: b.get("normalize") == Some(&json!(true)),
            loudness: b.get("loudness"),
            dry_run: b.get("dryRun") == Some(&json!(true)),
            verify: b.get("verify") != Some(&json!(false)),
            readback: b.get("readback") == Some(&json!(true)),
        },
        &ConsoleVoiceDelivery,
    )
}

/// `POST /api/socialV2/send-voice` (AI channel: reserved2, agent token, its own conversation only).
pub(super) fn ai_send(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let b = parse_body(body);
    let token = b
        .get("token")
        .filter(|v| !v.is_null())
        .map(social_policy_js_string)
        .or_else(|| headers.get("x-agent-token").cloned())
        .unwrap_or_default();
    let key = first_member(&b, &["key", "target"]);
    let voice = first_member(&b, &["voice", "file"]);
    let label = js_member(&b, "label");
    let has_audio_overrides = b.get("volume").is_some()
        || b.get("normalize") == Some(&json!(true))
        || b.get("loudness").is_some();
    voice_delivery::ai_send_voice(
        context,
        cfg,
        &AiSendVoiceRequest {
            key: &key,
            token: &token,
            voice: &voice,
            label: &label,
            volume: b.get("volume"),
            has_audio_overrides,
            normalize: b.get("normalize") == Some(&json!(true)),
            loudness: b.get("loudness"),
            dry_run: b.get("dryRun") == Some(&json!(true)),
            verify: b.get("verify").and_then(Value::as_bool),
            readback: b.get("readback") == Some(&json!(true)),
        },
        &ConsoleVoiceDelivery,
    )
}

/// `POST /api/socialV2/say-voice` (AI channel: reserved2, agent token, per-conversation TTS opt-in).
pub(super) fn ai_say_voice(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let b = parse_body(body);
    let token = b
        .get("token")
        .filter(|v| !v.is_null())
        .map(social_policy_js_string)
        .or_else(|| headers.get("x-agent-token").cloned())
        .unwrap_or_default();
    let key = first_member(&b, &["key", "target"]);
    let text = js_member(&b, "text");
    let emotion = match b.get("emotion") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return (
                400,
                json!({ "ok": false, "error": "emotion 必须是字符串" }),
            );
        }
    };
    let outcome = voice_delivery::say_voice(
        context,
        cfg,
        &SayVoiceRequest {
            key: &key,
            token: &token,
            text: &text,
            emotion,
            verify: b.get("verify").and_then(Value::as_bool),
            readback: b.get("readback") == Some(&json!(true)),
        },
        None,
        &ConsoleVoiceDelivery,
    );
    (outcome.status, outcome.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::tests::fixture_runtime;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn pcm_wav(half_secs: usize) -> Vec<u8> {
        let data_bytes = 16_000 * half_secs;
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

    struct LoopbackStub {
        url: String,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        stop: std::sync::mpsc::Sender<()>,
    }

    impl LoopbackStub {
        fn start(reply_builder: impl Fn(&str, &Value) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_bg = seen.clone();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || loop {
                if !matches!(stopped.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    break;
                }
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..split]);
                        let len = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if raw.len() >= split + 4 + len {
                            break;
                        }
                    }
                }
                let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
                let head = String::from_utf8_lossy(&raw[..split]);
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let body_bytes = raw.get(split + 4..).unwrap_or(&[]);
                let body_val = serde_json::from_slice::<Value>(body_bytes).unwrap_or(Value::Null);
                seen_bg.lock().unwrap().push((path.clone(), body_val.clone()));
                let (status, content_type, body) = reply_builder(&path, &body_val);
                let wire = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(wire.as_bytes());
                let _ = stream.write_all(&body);
            });
            Self { url, seen, stop }
        }
    }

    impl Drop for LoopbackStub {
        fn drop(&mut self) {
            let _ = self.stop.send(());
        }
    }

    fn setup_http_fixture(
        label: &str,
        onebot_url: &str,
        tts_url: &str,
        token: &str,
        conv_tts: Option<bool>,
        global_tts: bool,
    ) -> (crate::runtime::tests::FixtureRoot, RuntimeContext, Value) {
        let (root, _) = fixture_runtime(label, "fixture-console-token");
        let mut cfg: Value =
            serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap())
                .unwrap();
        cfg["allow"] = json!({ "groups": ["9100"], "private": ["7001"] });
        cfg["snowluma"] = json!({ "httpUrl": onebot_url, "accessToken": "fixture-onebot-token" });
        cfg["socialV2"] = json!({
            "tools": { "sendMessage": true, "sendVoice": true },
            "send": { "maxSendPerMinute": 0, "maxSendPerHour": 0, "firstGapEnabled": false },
            "voice": {
                "enabled": true,
                "dir": "voices",
                "maxSeconds": 2,
                "maxBytes": 65_536,
                "maxPerMinute": 10,
                "maxPerHour": 20,
                "autoReadback": false,
                "tts": {
                    "enabled": global_tts,
                    "endpoint": tts_url,
                    "refAudioPath": "ref.wav",
                    "maxChars": 20,
                    "timeoutMs": 5000
                }
            }
        });
        std::fs::write(
            root.0.join("config/config.json"),
            serde_json::to_vec_pretty(&cfg).unwrap(),
        )
        .unwrap();
        let mut deps: Value =
            serde_json::from_slice(&std::fs::read(root.0.join("dependencies.json")).unwrap())
                .unwrap();
        deps["onebot"] = json!(onebot_url);
        std::fs::write(
            root.0.join("dependencies.json"),
            serde_json::to_vec(&deps).unwrap(),
        )
        .unwrap();
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"reserved2"}"#).unwrap();
        std::fs::create_dir_all(root.0.join("resources/voices")).unwrap();
        std::fs::write(root.0.join("resources/voices/ref.wav"), pcm_wav(1)).unwrap();

        let conv = json!({
            "agentToken": token,
            "unread": [{ "seq": 1, "content": "hi" }],
            "modelSeenSeqs": [],
            "lastUnreadSeq": 1,
            "sendTimes": [],
        });
        let state = json!({
            "paused": false,
            "conversations": {
                "group:9100": conv.clone(),
                "private:7001": conv,
            }
        });
        std::fs::write(
            root.0.join("data/social-v2.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        if let Some(flag) = conv_tts {
            set_conv_tts(&context, "private:7001", json!(flag));
            set_conv_tts(&context, "group:9100", json!(flag));
        }
        let loaded_cfg = context.load_config().unwrap();
        (root, context, loaded_cfg)
    }

    fn set_conv_tts(context: &RuntimeContext, key: &str, value: Value) {
        let (status, body) = admin_request(
            context,
            "POST",
            "/api/settings/conversation/set",
            Some(&json!({
                "conversation": key,
                "setting": crate::settings::CONVERSATION_VOICE_TTS.key,
                "value": value,
            })),
        );
        assert_eq!(status, 200, "set_conv_tts failed: {body}");
    }

    fn set_setting(context: &RuntimeContext, key: &str, value: Value) -> Value {
        let (status, body) = admin_request(
            context,
            "POST",
            "/api/settings/set",
            Some(&json!({ "setting": key, "value": value })),
        );
        assert_eq!(status, 200, "set_setting {key} failed: {body}");
        context.load_config().unwrap()
    }

    #[test]
    fn http_adapters_delegate_list_send_and_say_voice_cleanly() {
        let bot = LoopbackStub::start(|_, _| {
            (
                200,
                "application/json",
                json!({"status":"ok","retcode":0,"data":{"message_id":701}})
                    .to_string()
                    .into_bytes(),
            )
        });
        let wav = pcm_wav(1);
        let tts = LoopbackStub::start(move |_, _| (200, "audio/wav", wav.clone()));
        let token = "fixture-http-voice-adapter-agent";
        let (_root, context, cfg) =
            setup_http_fixture("voice-http-adapter", &bot.url, &tts.url, token, Some(true), false);
        let headers = HashMap::from([("x-agent-token".to_string(), token.to_string())]);

        // List adapter (operator vs AI)
        let op_list = handle_voice_list(
            &context,
            &HashMap::from([("probe".to_string(), "0".to_string())]),
            &HashMap::new(),
            &cfg,
        )
        .unwrap();
        assert!(op_list.get("dir").is_some());
        let ai_list = handle_voice_list(
            &context,
            &HashMap::from([
                ("key".to_string(), "private:7001".to_string()),
                ("probe".to_string(), "0".to_string()),
            ]),
            &headers,
            &cfg,
        )
        .unwrap();
        assert!(ai_list.get("dir").is_none());

        // Legacy /api/send/voice rejects agent token
        let (status, _) = operator_send(
            &context,
            &cfg,
            "/api/send/voice",
            &headers,
            &json!({"target": "private:7001", "file": "ref.wav"}).to_string(),
        );
        assert_eq!(status, 403);

        // /api/voice/send + /api/socialV2/send-voice + /api/socialV2/say-voice
        let (status, body) = operator_send(
            &context,
            &cfg,
            "/api/voice/send",
            &HashMap::new(),
            &json!({"target": "private:7001", "file": "ref.wav", "verify": false}).to_string(),
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = ai_send(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "voice": "ref", "verify": false}).to_string(),
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = ai_say_voice(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "text": "你好", "verify": false}).to_string(),
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.get("fallback").is_none(), "{body}");
        assert_eq!(tts.seen.lock().unwrap().len(), 1);
        assert_eq!(
            bot.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p == "/send_private_msg")
                .count(),
            3
        );
    }

    #[test]
    fn say_voice_tool_advertisement_follows_effective_per_conversation_tts_opt_in() {
        let bot = LoopbackStub::start(|_, _| {
            (
                200,
                "application/json",
                json!({"status":"ok","retcode":0,"data":{"message_id":1}})
                    .to_string()
                    .into_bytes(),
            )
        });
        let token = "fixture-say-voice-adv-agent";
        let (_root, context, cfg) =
            setup_http_fixture("say-voice-adv", &bot.url, "http://127.0.0.1:9880", token, None, false);

        let mcp_off = crate::mcp::discovered_tools_for_runtime(
            Some(&context),
            &cfg,
            Some(crate::config::Mode::Reserved2),
            Some("private:7001"),
        );
        assert!(!mcp_off.iter().any(|t| t["name"] == "qq_say_voice"));
        let prompt_off = handle_prompt(&context, &cfg, "private:7001");
        assert!(!prompt_off["enabledTools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "qq_say_voice"));

        set_conv_tts(&context, "private:7001", json!(true));
        let mcp_on = crate::mcp::discovered_tools_for_runtime(
            Some(&context),
            &cfg,
            Some(crate::config::Mode::Reserved2),
            Some("private:7001"),
        );
        assert!(mcp_on.iter().any(|t| t["name"] == "qq_say_voice"));
        let prompt_on = handle_prompt(&context, &cfg, "private:7001");
        assert!(prompt_on["enabledTools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "qq_say_voice"));

        let cfg2 = set_setting(&context, crate::settings::VOICE_TTS_ENABLED.key, json!(true));
        set_conv_tts(&context, "private:7001", json!(false));
        let mcp_override_off = crate::mcp::discovered_tools_for_runtime(
            Some(&context),
            &cfg2,
            Some(crate::config::Mode::Reserved2),
            Some("private:7001"),
        );
        assert!(!mcp_override_off.iter().any(|t| t["name"] == "qq_say_voice"));
    }
}
