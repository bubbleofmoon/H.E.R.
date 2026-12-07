//! Emotion reference map for GPT-SoVITS (`socialV2.voice.tts.emotionRefs`).

use super::{text_shape_ok, SettingKind};
use serde_json::{json, Map, Value};

pub(crate) const TTS_EMOTIONS: &[&str] = &["neutral", "happy", "sad", "angry", "gentle", "playful"];
pub(crate) const TTS_PROMPT_LANGS: &[&str] = &["zh", "en", "ja", "yue", "ko"];
const REF_PATH_MAX_CHARS: usize = 512;
const PROMPT_TEXT_MAX_CHARS: usize = 1_000;

pub(crate) fn is_valid_tts_emotion(emotion: &str) -> bool {
    TTS_EMOTIONS.contains(&emotion)
}

fn has_scheme_prefix(raw: &str) -> bool {
    if raw.contains("://") {
        return true;
    }
    let Some((scheme, _)) = raw.split_once(':') else {
        return false;
    };
    !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Checks syntactic path confinement for TTS reference audio paths: must be a non-empty,
/// single-line relative path inside `socialV2.voice.dir` / `resources/`, rejecting traversal,
/// roots, Windows drive prefixes, UNC paths, home-relative `~`, URL schemes/data URIs, and NUL bytes.
pub(crate) fn is_confined_ref_path_syntax(raw_ref: &str) -> bool {
    let raw = raw_ref.trim();
    if raw.is_empty() || !text_shape_ok(raw, REF_PATH_MAX_CHARS, true) {
        return false;
    }
    if has_scheme_prefix(raw)
        || raw.starts_with('~')
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || std::path::Path::new(raw).has_root()
        || raw.contains('\0')
        || raw.replace('\\', "/").split('/').any(|part| part == "..")
        || std::path::Path::new(raw).components().any(|c| {
            matches!(
                c,
                std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::ParentDir
            )
        })
    {
        return false;
    }
    true
}

fn normalize_entry(value: &Value) -> Option<Value> {
    let obj = value.as_object()?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "refAudioPath" | "promptText" | "promptLang") {
            return None;
        }
    }
    let ref_path = obj
        .get("refAudioPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_confined_ref_path_syntax(s))?;
    let prompt_text = obj
        .get("promptText")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && text_shape_ok(s, PROMPT_TEXT_MAX_CHARS, false))?;
    let prompt_lang = match obj.get("promptLang") {
        None | Some(Value::Null) => None,
        Some(Value::String(lang)) if TTS_PROMPT_LANGS.contains(&lang.as_str()) => {
            Some(lang.as_str())
        }
        Some(_) => return None,
    };

    let mut out = Map::new();
    out.insert("refAudioPath".to_string(), json!(ref_path));
    out.insert("promptText".to_string(), json!(prompt_text));
    if let Some(lang) = prompt_lang {
        out.insert("promptLang".to_string(), json!(lang));
    }
    Some(Value::Object(out))
}

pub(crate) struct EmotionRefsMap;

impl SettingKind for EmotionRefsMap {
    fn normalize(&self, value: &Value) -> Option<Value> {
        let map = value.as_object()?;
        let mut out = Map::with_capacity(map.len());
        for (emotion, entry) in map {
            if !is_valid_tts_emotion(emotion) {
                return None;
            }
            out.insert(emotion.clone(), normalize_entry(entry)?);
        }
        Some(Value::Object(out))
    }

    fn default_value(&self) -> Value {
        json!({})
    }

    fn refusal(&self, key: &str, _value: &Value) -> String {
        format!(
            "{key} must be a JSON object mapping emotions ({}) to {{ refAudioPath, promptText, promptLang? }} with confined relative paths",
            TTS_EMOTIONS.join(", ")
        )
    }

    fn view(&self) -> Value {
        json!({
            "type": "emotion refs",
            "emotions": TTS_EMOTIONS,
            "promptLangs": TTS_PROMPT_LANGS,
            "maxPathChars": REF_PATH_MAX_CHARS,
            "maxPromptChars": PROMPT_TEXT_MAX_CHARS,
        })
    }

    fn chat_requirement(&self, name: &str) -> String {
        format!(
            "{name} 必须是情绪（{}）到 {{ refAudioPath, promptText, promptLang? }} 的映射对象",
            TTS_EMOTIONS.join(" / ")
        )
    }

    #[cfg(test)]
    fn check_entry(&self, setting: &crate::settings::Setting) {
        assert_eq!(setting.default_value(), json!({}), "{}", setting.key);
        assert_eq!(setting.read(&json!({})), json!({}), "{}", setting.key);

        let valid = json!({
            "happy": {
                "refAudioPath": "happy.wav",
                "promptText": "太好了！",
                "promptLang": "zh"
            },
            "gentle": {
                "refAudioPath": "sub/gentle.wav",
                "promptText": "别急，慢慢来"
            }
        });
        assert_eq!(setting.normalize(&valid), Some(valid.clone()), "{}", setting.key);
        assert_eq!(
            setting.read(&super::document_at(setting.pointer, valid.clone())),
            valid,
            "{}",
            setting.key
        );

        for bad in [
            json!([]),
            json!("x"),
            Value::Null,
            json!({"unknown": {"refAudioPath": "a.wav", "promptText": "hi"}}),
            json!({"HAPPY": {"refAudioPath": "a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "../a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "C:\\a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "\\\\srv\\share\\a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "/abs/a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "http://127.0.0.1/a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "ftp://host/a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "smb://server/share/a.wav", "promptText": "hi"}}),
            json!({"happy": {"refAudioPath": "a.wav", "promptText": "   "}}),
            json!({"happy": {"refAudioPath": "a.wav", "promptText": "hi", "promptLang": "fr"}}),
            json!({"happy": {"refAudioPath": "a.wav", "promptText": "hi", "extra": true}}),
            json!({
                "happy": {"refAudioPath": "a.wav", "promptText": "hi"},
                "sad": {"refAudioPath": "../escape.wav", "promptText": "bye"}
            }),
        ] {
            assert_eq!(setting.normalize(&bad), None, "{}: {bad}", setting.key);
            assert_eq!(
                setting.read(&super::document_at(setting.pointer, bad.clone())),
                json!({}),
                "{}: invalid config must not partially load: {bad}",
                setting.key
            );
        }
    }
}
