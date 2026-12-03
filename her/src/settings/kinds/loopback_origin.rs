//! The loopback HTTP origin kind (such as `voiceTranscription.helper` and `socialV2.voice.tts.endpoint`): unset (`null`/`""`) or `http://<loopback IP literal>:<port>`.

use super::SettingKind;
use serde_json::{json, Value};

const MAX_CHARS: usize = 2048;

#[derive(Clone, Copy)]
pub(crate) struct LoopbackOrigin;

impl SettingKind for LoopbackOrigin {
    fn normalize(&self, value: &Value) -> Option<Value> {
        if value.is_null() {
            return Some(Value::Null);
        }
        let url = value.as_str()?;
        if url.is_empty() {
            return Some(Value::Null);
        }
        (url.chars().count() <= MAX_CHARS && crate::runtime::is_loopback_http_endpoint(url))
            .then(|| Value::String(url.to_string()))
    }

    fn default_value(&self) -> Value {
        Value::Null
    }

    fn refusal(&self, key: &str, _value: &Value) -> String {
        format!(
            "{key} must be empty/null or a loopback HTTP origin http://<loopback IP literal>:<port> without path, query, fragment, userinfo or whitespace, up to {MAX_CHARS} characters"
        )
    }

    fn view(&self) -> Value {
        json!({"type": "loopback origin", "maxChars": MAX_CHARS})
    }

    fn chat_requirement(&self, _: &str) -> String {
        "此项只可在控制台设置".to_string()
    }

    /// Treat null and empty string in `config.json` identically to stored `null`.
    fn file_holds(&self, found: &Value, stored: &Value) -> bool {
        found == stored || self.normalize(found).as_ref() == Some(stored)
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        assert!(!setting.chat, "{}: loopback origin is never chat-writable", setting.key);
        assert_eq!(setting.default_value(), Value::Null, "{}", setting.key);
        assert_eq!(setting.read(&json!({})), Value::Null, "{}", setting.key);
        assert_eq!(setting.text(&json!({})), None, "{}", setting.key);
        for unset in [Value::Null, json!("")] {
            assert_eq!(setting.normalize(&unset), Some(Value::Null), "{}: {unset}", setting.key);
            assert_eq!(
                setting.read(&super::document_at(setting.pointer, unset.clone())),
                Value::Null,
                "{}: {unset}",
                setting.key
            );
            assert_eq!(
                setting.text(&super::document_at(setting.pointer, unset.clone())),
                None,
                "{}: {unset}",
                setting.key
            );
        }
        for valid in ["http://127.0.0.1:9000", "http://[::1]:9000", "http://127.8.9.10:9000"] {
            assert_eq!(setting.normalize(&json!(valid)), Some(json!(valid)), "{}: {valid}", setting.key);
            assert_eq!(
                setting.read(&super::document_at(setting.pointer, json!(valid))),
                json!(valid),
                "{}: {valid}",
                setting.key
            );
        }
        let too_long = format!("http://127.0.0.1:9000{}", "0".repeat(MAX_CHARS));
        for refused in [
            json!(" "),
            json!(" http://127.0.0.1:9000"),
            json!("http://127.0.0.1:9000 "),
            json!("http://localhost:9000"),
            json!("https://127.0.0.1:9000"),
            json!("http://127.0.0.1:9000/"),
            json!("http://127.0.0.1:9000/v1"),
            json!("http://127.0.0.1"),
            json!("http://127.0.0.1:0"),
            json!("http://192.168.1.5:9000"),
            json!("http://user@127.0.0.1:9000"),
            json!("http://127.0.0.1:9000?a=1"),
            json!("http://127.0.0.1:9000#frag"),
            json!(too_long),
            json!(42),
            json!(true),
        ] {
            assert_eq!(setting.normalize(&refused), None, "{}: {refused}", setting.key);
        }
        assert_eq!(
            setting.read(&super::document_at(setting.pointer, json!("http://localhost:9000"))),
            Value::Null,
            "{}",
            setting.key
        );
    }
}
