//! The plain-string kind: arbitrary non-prompt strings (paths, transcripts) without model-text term denials.

use super::{text_shape_ok, SettingKind};
use serde_json::{json, Value};

/// A plain JSON string of at most `max_chars` Unicode scalar values with no control characters
/// (except line feed and tab when `!single_line`). Unlike `Text`, this kind does not run
/// `model_text_policy::denied_terms` and has `text_default() == None`.
#[derive(Clone, Copy)]
pub(crate) struct PlainString {
    pub max_chars: usize,
    pub single_line: bool,
    pub default: &'static str,
}

impl SettingKind for PlainString {
    fn normalize(&self, value: &Value) -> Option<Value> {
        value
            .as_str()
            .filter(|text| text_shape_ok(text, self.max_chars, self.single_line))
            .map(|text| json!(text))
    }

    fn default_value(&self) -> Value {
        json!(self.default)
    }

    fn refusal(&self, key: &str, _value: &Value) -> String {
        let max_chars = self.max_chars;
        if self.single_line {
            format!("{key} must be a single-line string of at most {max_chars} characters, with no control characters")
        } else {
            format!("{key} must be a string of at most {max_chars} characters, with no control character but line feed and tab")
        }
    }

    fn view(&self) -> Value {
        json!({"type": "string", "maxChars": self.max_chars, "singleLine": self.single_line})
    }

    fn chat_requirement(&self, name: &str) -> String {
        let max_chars = self.max_chars;
        if self.single_line {
            format!("{name} 必须是不超过 {max_chars} 个字符的单行字符串，不含控制字符")
        } else {
            format!("{name} 必须是不超过 {max_chars} 个字符的字符串，除换行和制表符外不含控制字符")
        }
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        let PlainString { max_chars, single_line, default } = *self;
        assert_eq!(setting.normalize(&json!(default)), Some(json!(default)), "{}", setting.key);
        assert_eq!(setting.default_value(), json!(default), "{}", setting.key);
        assert_eq!(setting.text(&json!({})).as_deref(), Some(default), "{}", setting.key);
        assert_eq!(setting.normalize(&json!("")), Some(json!("")), "{}", setting.key);

        let longest = "鲸".repeat(max_chars);
        assert_eq!(setting.normalize(&json!(longest)), Some(json!(longest)), "{}", setting.key);
        assert_eq!(setting.normalize(&json!(format!("{longest}鲸"))), None, "{}", setting.key);

        for refused in [json!("a\rb"), json!("a\0b"), json!(1), Value::Null] {
            assert_eq!(setting.normalize(&refused), None, "{}: {refused}", setting.key);
        }

        for multi in ["a\nb", "a\tb"] {
            if single_line {
                assert_eq!(setting.normalize(&json!(multi)), None, "{}: {multi:?}", setting.key);
            } else {
                assert_eq!(setting.normalize(&json!(multi)), Some(json!(multi)), "{}: {multi:?}", setting.key);
            }
        }

        for non_prompt in ["gpt-sovits/ref.wav", "AI", "助手"] {
            assert_eq!(
                setting.normalize(&json!(non_prompt)),
                Some(json!(non_prompt)),
                "{}: {non_prompt}",
                setting.key
            );
        }
    }
}
