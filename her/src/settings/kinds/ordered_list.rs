//! The ordered list kind: an ordered, non-empty, duplicate-free list of fixed options.

use super::SettingKind;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub(crate) struct OrderedList {
    pub options: &'static [&'static str],
    pub default: &'static [&'static str],
}

impl SettingKind for OrderedList {
    fn normalize(&self, value: &Value) -> Option<Value> {
        let items = value.as_array()?;
        if items.is_empty() {
            return None;
        }
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            let text = item.as_str()?;
            if !self.options.contains(&text) || normalized.iter().any(|seen: &String| seen == text) {
                return None;
            }
            normalized.push(text.to_string());
        }
        Some(json!(normalized))
    }

    fn default_value(&self) -> Value {
        json!(self.default)
    }

    fn refusal(&self, key: &str, _value: &Value) -> String {
        format!(
            "{key} must be a non-empty ordered list of unique options from {}",
            self.options.join(", ")
        )
    }

    fn view(&self) -> Value {
        json!({
            "type": "ordered list",
            "options": self.options,
            "minItems": 1,
            "maxItems": self.options.len(),
        })
    }

    fn chat_requirement(&self, name: &str) -> String {
        format!("{name} 只能在控制台修改")
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        assert!(!self.options.is_empty(), "{}: options cannot be empty", setting.key);
        assert!(
            !self.default.is_empty(),
            "{}: default ordered list cannot be empty",
            setting.key
        );
        assert!(
            setting.normalize(&json!(self.default)).is_some(),
            "{}: default must be valid",
            setting.key
        );
        assert_eq!(setting.default_value(), json!(self.default), "{}", setting.key);
        assert!(!setting.chat, "{}: ordered list is not chat-writable", setting.key);

        for option in self.options {
            let single = json!([option]);
            assert_eq!(setting.normalize(&single), Some(single.clone()), "{}", setting.key);
            assert_eq!(
                setting.read(&super::document_at(setting.pointer, single.clone())),
                single,
                "{}",
                setting.key
            );
            let with_space = json!([format!(" {option}")]);
            assert_eq!(setting.normalize(&with_space), None, "{}", setting.key);
        }

        let all = json!(self.options);
        assert_eq!(setting.normalize(&all), Some(all), "{}", setting.key);

        let first = self.options[0];
        for invalid in [
            json!([]),
            json!([first, first]),
            json!(["unknown-option"]),
            json!(first),
            Value::Null,
            json!({}),
        ] {
            assert_eq!(setting.normalize(&invalid), None, "{}: {invalid}", setting.key);
            assert_eq!(
                setting.read(&super::document_at(setting.pointer, invalid)),
                json!(self.default),
                "{}",
                setting.key
            );
        }
    }
}
