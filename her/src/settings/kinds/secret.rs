use super::SettingKind;
use crate::console_auth::AdministratorPasswordHash;
use serde_json::{json, Value};

pub(crate) struct ApiKey;

const MIN_BYTES: usize = 8;
const MAX_BYTES: usize = 4096;
pub(crate) const MAX_POOL_KEYS: usize = 32;

fn is_valid_api_key(key: &str) -> bool {
    (MIN_BYTES..=MAX_BYTES).contains(&key.len())
        && key.bytes().all(|byte| byte.is_ascii_graphic())
        && !matches!(key, "(hidden)" | "(已隐藏)")
}

impl SettingKind for ApiKey {
    fn normalize(&self, value: &Value) -> Option<Value> {
        let key = value.as_str()?;
        is_valid_api_key(key).then(|| value.clone())
    }

    fn default_value(&self) -> Value {
        Value::Null
    }

    fn refusal(&self, key: &str, _: &Value) -> String {
        format!("{key} requires 8 to 4096 printable ASCII bytes without spaces")
    }

    fn view(&self) -> Value {
        json!({"type": "password", "minBytes": MIN_BYTES, "maxBytes": MAX_BYTES})
    }

    fn chat_requirement(&self, _: &str) -> String {
        "此项只可在本地设置".to_string()
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        assert_eq!(setting.default_value(), Value::Null);
        for (size, accepted) in [(7, false), (8, true), (4096, true), (4097, false)] {
            assert_eq!(setting.normalize(&json!("x".repeat(size))).is_some(), accepted, "length {size}");
        }
        for invalid in [json!(42), json!("prefix\r\nheader"), json!("has space"), json!("fixture中文")] {
            assert!(setting.normalize(&invalid).is_none());
        }
    }
}

pub(crate) struct ApiKeyPool;

impl SettingKind for ApiKeyPool {
    fn normalize(&self, value: &Value) -> Option<Value> {
        let items = value.as_array()?;
        if items.is_empty() || items.len() > MAX_POOL_KEYS {
            return None;
        }
        let mut keys = Vec::with_capacity(items.len());
        for item in items {
            let key = item.as_str()?;
            if !is_valid_api_key(key) || keys.iter().any(|seen: &String| seen == key) {
                return None;
            }
            keys.push(key.to_string());
        }
        Some(json!(keys))
    }

    fn default_value(&self) -> Value {
        Value::Null
    }

    fn refusal(&self, key: &str, _: &Value) -> String {
        format!(
            "{key} requires 1 to {MAX_POOL_KEYS} unique keys of 8 to 4096 printable ASCII bytes without spaces"
        )
    }

    fn view(&self) -> Value {
        json!({
            "type": "password list",
            "minItems": 1,
            "maxItems": MAX_POOL_KEYS,
            "minBytes": MIN_BYTES,
            "maxBytes": MAX_BYTES,
        })
    }

    fn chat_requirement(&self, _: &str) -> String {
        "此项只可在本地设置".to_string()
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        assert_eq!(setting.default_value(), Value::Null);
        assert!(setting.secret && !setting.chat, "{}", setting.key);
        assert!(setting.normalize(&json!(["sk-valid-1", "sk-valid-2"])).is_some());
        for invalid in [
            json!([]),
            json!(["sk-valid-1", "sk-valid-1"]),
            json!(["short"]),
            json!(["has space 123"]),
            json!(["(hidden)"]),
            json!("sk-single-string"),
            Value::Null,
        ] {
            assert!(setting.normalize(&invalid).is_none(), "{invalid}");
        }
        let too_many: Vec<String> = (0..=MAX_POOL_KEYS).map(|i| format!("sk-key-{i:04}")).collect();
        assert!(setting.normalize(&json!(too_many)).is_none());
    }
}

pub(crate) struct AdministratorPasswordPhc;

impl SettingKind for AdministratorPasswordPhc {
    fn normalize(&self, value: &Value) -> Option<Value> {
        AdministratorPasswordHash::parse(value.as_str()?)?;
        Some(value.clone())
    }

    fn default_value(&self) -> Value {
        Value::Null
    }

    fn read(&self, _: &Value) -> Option<Value> {
        None
    }

    fn refusal(&self, _: &str, _: &Value) -> String {
        "unsupported administrator password hash".to_string()
    }

    fn view(&self) -> Value {
        json!({"type": "password"})
    }

    fn chat_requirement(&self, _: &str) -> String {
        "此项只可在本地设置".to_string()
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        let supported = json!(crate::console_auth::tests::supported_phc());
        assert!(setting.normalize(&supported).is_some());
        assert!(setting.normalize(&Value::Null).is_none());
        assert!(self.read(&supported).is_none());
        assert_eq!(setting.default_value(), Value::Null);
    }
}
