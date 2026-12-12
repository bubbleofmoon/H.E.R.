use super::*;

#[test]
fn settings_batch_gate_warns_once_per_excessive_voice_duration() {
    const WORKER: &str = "HER_VOICE_WARNING_TEST_WORKER";
    if std::env::var_os(WORKER).is_some() {
        let (root, context) = settings_fixture("voice warning");
        for seconds in [300, 300, 301, 60, 300] {
            write_config(&root, |cfg| cfg["socialV2"]["voice"]["maxSeconds"] = json!(seconds));
            assert_eq!(context.load_config().unwrap()["socialV2"]["voice"]["maxSeconds"], json!(60));
        }
        return;
    }

    let output = crate::subprocess::command_without_console(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "console::tests::settings_tests::live_controls::settings_batch_gate_warns_once_per_excessive_voice_duration",
            "--nocapture",
        ])
        .env(WORKER, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    let warnings: Vec<_> = stdout.lines()
        .filter(|line| line.starts_with("[voice] socialV2.voice.maxSeconds="))
        .collect();
    assert_eq!(warnings, [
        "[voice] socialV2.voice.maxSeconds=300 exceeds QQ limit; clamped to 60s",
        "[voice] socialV2.voice.maxSeconds=301 exceeds QQ limit; clamped to 60s",
    ]);
}

#[test]
fn settings_batch_gate_reports_the_minimum_voice_duration() {
    let (_root, context) = settings_fixture("voice duration minimum");
    let setting = "socialV2.voice.maxSeconds";
    let minimum = setting_view(&context, setting)["kind"]["min"].as_f64().unwrap();
    assert_eq!(minimum, f64::from_bits(1), "the duration minimum must be the smallest positive value");
    for (value, expected) in [(0.0, 400), (minimum, 200)] {
        let (status, reply) = post(&context, "/api/settings/set", json!({"setting":setting,"value":value}));
        assert_eq!(status, expected, "{value}: {reply}");
    }
    assert_eq!(setting_view(&context, "socialV2.voice.maxPerMinute")["kind"]["min"], 0);
}

#[test]
fn settings_batch_tools_seed_without_changing_the_effective_switch() {
    let (root, context) = settings_fixture("settings tool upgrade");
    write_config(&root, |cfg| cfg["socialV2"] = json!({"tools":{"sendVoice":null}}));
    assert!(tool_enabled(&context.load_config().unwrap(), "sendVoice"));
    let (status, answer) = post(&context, "/api/settings/set", json!({"setting":"socialV2.tools.getImages","value":false}));
    assert_eq!(status, 200, "{answer}");
    assert_eq!(setting_view(&context, "socialV2.tools.sendVoice")["stored"], true);
    assert_eq!(stored_config(&root).pointer("/socialV2/tools/sendVoice"), Some(&Value::Null));
    let rows = audit_rows(&root);
    assert!(rows.iter().any(|row| row["key"] == "socialV2.tools.sendVoice" && row["source"] == "migration"), "{rows:?}");
    let (status, reply) = post(&context, "/api/socialV2/config", json!({"tools":{"sendVoice":false}}));
    assert_eq!(status, 200, "{reply}");
    assert_eq!(setting_view(&context, "socialV2.tools.sendVoice")["stored"], false);
    assert_eq!(reply["config"]["tools"]["getImages"], false, "an omitted stored switch keeps its value");
    assert!(!tool_enabled(&context.load_config().unwrap(), "sendVoice"));
}

#[test]
fn settings_batch_media_uses_the_live_limits_at_both_edges() {
    let (root, context) = settings_fixture("settings media");
    assert_eq!(
        context.load_config().unwrap()["socialV2"]["media"]["maxBytes"],
        20_971_520
    );
    write_config(&root, |cfg| cfg["socialV2"]["media"] = json!({"maxBytes":0,"maxPixels":99_999_999,"maxCount":"2.4"}));
    let loaded = context.load_config().unwrap();
    assert_eq!(loaded["socialV2"]["media"], json!({"maxBytes":20_971_520,"maxPixels":64_000_000,"maxCount":2}));
    for (key, min, max) in [
        ("maxBytes", 262_144, 20_971_520),
        ("maxPixels", 1_000_000, 64_000_000),
        ("maxCount", 1, 8),
    ] {
        for (value, status, effective) in [(min, 200, min), (min - 1, 400, min), (max, 200, max), (max + 1, 400, max)] {
            let (actual, answer) = post(&context, "/api/settings/set", json!({
                "setting": format!("socialV2.media.{key}"), "value": value
            }));
            assert_eq!(actual, status, "{key}={value}: {answer}");
            let limits = crate::media::Limits::from_config(&context.load_config().unwrap());
            let read = match key {
                "maxBytes" => limits.bytes as i64,
                "maxPixels" => limits.pixels as i64,
                "maxCount" => limits.count as i64,
                _ => unreachable!(),
            };
            assert_eq!(read, effective, "media reader for {key}={value}");
        }
    }
}

#[test]
fn settings_batch_sticker_chat_spelling_writes_the_live_sticker_switch() {
    let (root, context) = chat_fixture("settings sticker chat switch");
    write_config(&root, |cfg| cfg["socialV2"]["sticker"]["stickerEnabled"] = json!(false));
    assert!(crate::sticker::enabled(&context.load_config().unwrap()), "old unused file member has no effect");
    let name = "socialV2.sticker.stickerEnabled";
    let reply = chat(&context, "settings-set", json!({"settingKey":name,"value":false})).expect("legacy sticker chat path");
    assert_eq!(reply["value"], false);
    assert!(!crate::sticker::enabled(&context.load_config().unwrap()), "the chat change disables stickers");
    assert!(stored_config(&root).pointer("/socialV2/sticker/enabled").is_none());
    let cfg = context.load_config().unwrap();
    assert!(!crate::prompt::sticker_parts_with_runtime(&context, &cfg).0, "the prompt reports the disabled feature");
    let reply = chat(&context, "settings-set", json!({"settingKey":name,"value":true})).unwrap();
    assert_eq!(reply["value"], true);
    let cfg = context.load_config().unwrap();
    assert!(crate::prompt::sticker_parts_with_runtime(&context, &cfg).0, "the next prompt reports the re-enabled feature");
    let key = "socialV2.sticker.collect.maxBytes";
    let answer = chat(&context, "settings-set", json!({"settingKey":key,"value":1024})).unwrap();
    assert_eq!(answer["value"], 1024);
    assert_eq!(setting_view(&context, key)["stored"], 1024);
    assert!(chat(&context, "settings-set", json!({"settingKey":key,"value":20_971_521})).is_err());
    assert_eq!(setting_view(&context, key)["stored"], 1024, "invalid chat edit leaves the cap in place");
}

#[test]
fn settings_batch_legacy_sticker_enabled_in_config_warns_once_at_load() {
    const WORKER: &str = "HER_LEGACY_STICKER_WARNING_TEST_WORKER";
    if std::env::var_os(WORKER).is_some() {
        let (root, context) = settings_fixture("legacy sticker warning");
        assert!(crate::sticker::enabled(&context.load_config().unwrap()));
        assert!(context.load_config_document().is_ok());

        for value in [json!(false), json!(true), Value::Null] {
            write_config(&root, |cfg| {
                cfg["socialV2"]["sticker"]["stickerEnabled"] = value;
            });
            assert!(crate::sticker::enabled(&context.load_config().unwrap()));
            assert!(context.load_config_document().is_ok());
        }
        return;
    }

    let output = crate::subprocess::command_without_console(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "console::tests::settings_tests::live_controls::settings_batch_legacy_sticker_enabled_in_config_warns_once_at_load",
            "--nocapture",
        ])
        .env(WORKER, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{stderr}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let warnings: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("socialV2.sticker.stickerEnabled"))
        .collect();
    assert_eq!(
        warnings,
        ["[settings] socialV2.sticker.stickerEnabled in config.json has no effect; use socialV2.sticker.enabled"]
    );
}

#[test]
fn settings_batch_alert_uses_live_limits_without_clearing_spent_budget() {
    use crate::admin_alert::{AlertLimiter, AlertVerdict};
    let (_root, context) = settings_fixture("settings live alert limits");
    let fallback = context.load_config().unwrap();
    let mut limiter = AlertLimiter::new();
    assert_eq!(limiter.check_current(&context, &fallback, "first", 1000), AlertVerdict::Send);
    for (setting, value) in [("alerts.keyWindowSecs", 2), ("alerts.hourlyCap", 1)] {
        assert_eq!(post(&context, "/api/settings/set", json!({"setting":setting,"value":value})).0, 200);
    }
    assert_eq!(limiter.check_current(&context, &fallback, "first", 2999), AlertVerdict::SkipKeyWindow);
    assert_eq!(limiter.check_current(&context, &fallback, "first", 3000), AlertVerdict::SkipHourlyCap, "the live window must end at exactly two seconds");
    assert_eq!(limiter.check_current(&context, &fallback, "second", 3000), AlertVerdict::SkipHourlyCap, "lowering the cap keeps the existing charge");
    assert_eq!(limiter.check_current(&context, &fallback, "second", 3_600_999), AlertVerdict::SkipHourlyCap);
    assert_eq!(limiter.check_current(&context, &fallback, "second", 3_601_000), AlertVerdict::Send);
}

#[test]
fn settings_batch_gateway_silence_uses_the_live_threshold() {
    let (root, context) = settings_fixture("settings live silence threshold");
    write_config(&root, |cfg| cfg["snowluma"]["silenceWarnMs"] = json!(5_000));
    let mut health = crate::gateway_health::GatewayHealth::new();
    health.note_packet("message", 1000);
    health.configure(&context.load_config().unwrap());
    assert_eq!(health.snapshot(61_000)["silent"], false);
    assert_eq!(health.snapshot(61_001)["silent"], true, "legacy values clamp to the safety minimum");
    let setting = "snowluma.silenceWarnMs";
    assert_eq!(post(&context, "/api/settings/set", json!({"setting":setting,"value":59_999})).0, 400);
    assert_eq!(post(&context, "/api/settings/set", json!({"setting":setting,"value":120_000})).0, 200);
    health.configure(&context.load_config().unwrap());
    assert_eq!(health.snapshot(61_001)["silent"], false, "the next poll must use the new threshold");
    assert_eq!(health.snapshot(121_000)["silent"], false);
    assert_eq!(health.snapshot(121_001)["silent"], true);
}

#[test]
fn voice_number_rejects_null_bool_empty_and_non_finite_values() {
    const WORKER: &str = "HER_VOICE_INVALID_WARNING_TEST_WORKER";
    if std::env::var_os(WORKER).is_some() {
        let (root, context) = settings_fixture("voice invalid warning");
        for raw in [
            Value::Null,
            json!(true),
            json!(false),
            json!(""),
            json!("   "),
            json!("Infinity"),
            json!("-Infinity"),
            json!("NaN"),
        ] {
            write_config(&root, |cfg| {
                cfg["socialV2"]["voice"] = json!({
                    "maxSeconds": raw,
                    "maxPerMinute": raw,
                    "maxPerHour": raw,
                });
            });
            let loaded = context.load_config().unwrap();
            assert_eq!(crate::settings::VOICE_MAX_SECONDS.read(&loaded), json!(60), "{raw}");
            assert_eq!(crate::settings::VOICE_MAX_MINUTE.read(&loaded), json!(2), "{raw}");
            assert_eq!(crate::settings::VOICE_MAX_HOUR.read(&loaded), json!(10), "{raw}");
        }
        // Invalid config values must not be seeded when another setting is stored.
        assert_eq!(set_quiet(&context, json!(4500)).0, 200);
        let entries = history_page(&context, "").0;
        assert!(
            !entries.iter().any(|row| row["setting"].as_str().is_some_and(|k| k.starts_with("socialV2.voice."))),
            "invalid voice settings must not seed: {entries:?}"
        );
        return;
    }

    let output = crate::subprocess::command_without_console(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "console::tests::settings_tests::live_controls::voice_number_rejects_null_bool_empty_and_non_finite_values",
            "--nocapture",
        ])
        .env(WORKER, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    let warnings: Vec<_> = stdout
        .lines()
        .filter(|line| line.starts_with("[voice] socialV2.voice.maxSeconds="))
        .collect();
    assert!(warnings.is_empty(), "invalid inputs must not emit duration warnings: {warnings:?}");
}

#[test]
fn voice_transcription_global_settings_validate_clamp_and_canonicalize_empty_helper() {
    let (root, context) = settings_fixture("voice stt global settings");
    // Missing, null, and "" helper are canonicalized identically.
    assert_eq!(crate::settings::VOICE_STT_HELPER.read(&context.load_config().unwrap()), Value::Null);
    write_config(&root, |cfg| {
        cfg["voiceTranscription"] = json!({"helper": "", "maxBytes": 10, "maxSeconds": 120, "timeoutMs": 500});
    });
    let loaded = context.load_config().unwrap();
    assert_eq!(loaded["voiceTranscription"]["enabled"], json!(false));
    assert_eq!(loaded["voiceTranscription"]["helper"], Value::Null);
    assert_eq!(loaded["voiceTranscription"]["maxBytes"], json!(65_536));
    assert_eq!(loaded["voiceTranscription"]["maxSeconds"], json!(60));
    assert_eq!(loaded["voiceTranscription"]["timeoutMs"], json!(1_000));

    // Setting empty string or null stores null; setting valid loopback origin stores it.
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "voiceTranscription.helper", "value": "http://127.0.0.1:9000"}));
    assert_eq!((status, body["value"].clone()), (200, json!("http://127.0.0.1:9000")), "{body}");
    assert_eq!(context.load_config().unwrap()["voiceTranscription"]["helper"], "http://127.0.0.1:9000");
    assert_eq!(stored_config(&root)["voiceTranscription"]["helper"], "");

    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "voiceTranscription.helper", "value": ""}));
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(true)), "{body}");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "voiceTranscription.helper", "value": Value::Null}));
    assert_eq!((status, body["value"].clone(), body["changed"].clone()), (200, Value::Null, json!(false)), "{body}");

    // Refused helper values leave the store unchanged.
    for invalid in ["http://localhost:9000", "https://127.0.0.1:9000", "http://127.0.0.1:9000/v1", "http://127.0.0.1", "   "] {
        let (status, body) = post(&context, "/api/settings/set", json!({"setting": "voiceTranscription.helper", "value": invalid}));
        assert_eq!(status, 400, "{invalid}: {body}");
    }
    assert_eq!(setting_view(&context, "voiceTranscription.helper")["stored"], Value::Null);

    // Numeric bounds at edges.
    for (key, min, max) in [
        ("voiceTranscription.maxBytes", 65_536, 4_194_304),
        ("voiceTranscription.maxSeconds", 1, 60),
        ("voiceTranscription.timeoutMs", 1_000, 20_000),
    ] {
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": min - 1})).0, 400);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": min})).0, 200);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": max + 1})).0, 400);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": max})).0, 200);
    }
}

#[test]
fn voice_tts_settings_validate_clamp_and_enforce_loopback_endpoint() {
    let (root, context) = settings_fixture("voice tts global settings");
    for key in [
        "socialV2.voice.tts.enabled",
        "socialV2.voice.tts.endpoint",
        "socialV2.voice.tts.maxChars",
        "socialV2.voice.tts.timeoutMs",
        "socialV2.voice.tts.refAudioPath",
        "socialV2.voice.tts.promptText",
        "socialV2.voice.tts.promptLang",
        "socialV2.voice.tts.textLang",
    ] {
        let setting = crate::settings::find(key).unwrap_or_else(|| panic!("{key} must be registered"));
        assert_eq!(setting.group, "voice", "{key}");
        assert_eq!(setting.applies, "live", "{key}");
        assert!(!setting.chat, "{key}");
        assert!(!setting.secret, "{key}");
    }

    write_config(&root, |cfg| {
        cfg["socialV2"] = json!({
            "voice": {
                "tts": {
                    "endpoint": "",
                    "maxChars": 5,
                    "timeoutMs": 500,
                    "promptLang": "invalid",
                    "textLang": "invalid"
                }
            }
        });
    });
    let loaded = context.load_config().unwrap();
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["enabled"], json!(false));
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["endpoint"], Value::Null);
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["maxChars"], json!(10));
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["timeoutMs"], json!(2_000));
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["promptLang"], json!("zh"));
    assert_eq!(loaded["socialV2"]["voice"]["tts"]["textLang"], json!("auto"));

    // Valid loopback endpoint stores; hostname/cloud/path/non-loopback are refused.
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.endpoint", "value": "http://127.0.0.1:9880"}));
    assert_eq!((status, body["value"].clone()), (200, json!("http://127.0.0.1:9880")), "{body}");
    for invalid in ["http://localhost:9880", "https://127.0.0.1:9880", "http://127.0.0.1:9880/tts", "http://192.168.1.10:9880", "http://127.0.0.1"] {
        let (status, body) = post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.endpoint", "value": invalid}));
        assert_eq!(status, 400, "{invalid}: {body}");
    }

    // Numeric bounds at edges.
    for (key, min, max) in [
        ("socialV2.voice.tts.maxChars", 10, 500),
        ("socialV2.voice.tts.timeoutMs", 2_000, 60_000),
    ] {
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": min - 1})).0, 400);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": min})).0, 200);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": max + 1})).0, 400);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": max})).0, 200);
    }

    // Choices & text fields.
    for (key, valid, invalid) in [
        ("socialV2.voice.tts.promptLang", "ja", "auto"),
        ("socialV2.voice.tts.textLang", "yue", "fr"),
    ] {
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": valid})).0, 200);
        assert_eq!(post(&context, "/api/settings/set", json!({"setting": key, "value": invalid})).0, 400);
    }
    assert_eq!(post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.refAudioPath", "value": "ref.wav"})).0, 200);
    assert_eq!(post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.promptText", "value": "你好世界"})).0, 200);
}

#[test]
fn voice_tts_plain_string_allows_non_prompt_terms_and_enforces_line_rules() {
    let (_root, context) = settings_fixture("voice tts plain string");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.refAudioPath", "value": "gpt-sovits/ref.wav"}));
    assert_eq!(status, 200, "refAudioPath must accept gpt-sovits/ref.wav: {body}");
    let (status, body) = post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.refAudioPath", "value": "a\nb"}));
    assert_eq!(status, 400, "refAudioPath must reject newline: {body}");
    for term in ["AI", "模型", "第一行\n第二行"] {
        let (status, body) = post(&context, "/api/settings/set", json!({"setting": "socialV2.voice.tts.promptText", "value": term}));
        assert_eq!(status, 200, "promptText must accept {term:?}: {body}");
    }
}
