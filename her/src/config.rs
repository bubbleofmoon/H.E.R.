//! Runtime configuration normalization, typed mode re-export, owner id, and participation settings.

pub use crate::mode::Mode;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

/// Largest QQ id accepted by the runtime (JavaScript `Number.MAX_SAFE_INTEGER`).
pub const SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;

/// Canonical positive owner QQ identifier (`1..=SAFE_INTEGER_MAX`).
#[derive(Clone, Copy)]
pub struct OwnerId {
    id: u64,
    buf: [u8; 16],
    len: u8,
}

impl OwnerId {
    /// Construct from a raw `u64` if it is within `1..=SAFE_INTEGER_MAX`.
    pub fn new(id: u64) -> Option<Self> {
        if !(1..=SAFE_INTEGER_MAX).contains(&id) {
            return None;
        }
        let mut buf = [0u8; 16];
        let mut n = id;
        let mut idx = buf.len();
        while n > 0 {
            idx -= 1;
            buf[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        let digits = buf.len() - idx;
        buf.copy_within(idx.., 0);
        Some(Self {
            id,
            buf,
            len: digits as u8,
        })
    }

    /// Parse a trimmed string of ASCII digits within `1..=SAFE_INTEGER_MAX`.
    pub fn parse_str(raw: &str) -> Option<Self> {
        let text = raw.trim();
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>().ok().and_then(Self::new)
    }

    /// Parse from a JSON integer (`u64`) or numeric string (`Value::String`).
    pub fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::Number(number) => number.as_u64().and_then(Self::new),
            Value::String(text) => Self::parse_str(text),
            _ => None,
        }
    }

    #[cfg(test)]
    pub const fn as_u64(self) -> u64 {
        self.id
    }

    pub const fn as_i64(self) -> i64 {
        self.id as i64
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..usize::from(self.len)]).expect("OwnerId digits are ASCII")
    }

    pub fn conversation_key(self) -> String {
        format!("private:{}", self.id)
    }

    pub fn matches_sender(&self, sender: &str) -> bool {
        sender == self.as_str()
    }

    pub fn matches_conversation(&self, key: &str) -> bool {
        key.strip_prefix("private:") == Some(self.as_str())
    }
}

impl fmt::Debug for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OwnerId").field(&self.id).finish()
    }
}

impl fmt::Display for OwnerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for OwnerId {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for OwnerId {}

impl Hash for OwnerId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialOrd for OwnerId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OwnerId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.id.cmp(&other.id)
    }
}

/// Canonical owner reader for configuration objects (`cfg["ownerQQ"]`).
pub fn owner_id(cfg: &Value) -> Option<OwnerId> {
    cfg.get("ownerQQ").and_then(OwnerId::from_json)
}

/// Apply the closed-agent owner overlay document (`data/closed-agent-owner.json`) onto `config`.
pub(crate) fn overlay_closed_agent_owner(
    overlay_doc: &Value,
    config: &mut Value,
) -> Result<(), &'static str> {
    match overlay_doc.get("ownerQQ") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(()),
        Some(value) => {
            let owner = OwnerId::from_json(value).ok_or("runtime owner policy is invalid")?;
            config["ownerQQ"] = json!(owner.as_i64());
            Ok(())
        }
    }
}

/// Typed edge-parsed participation settings for `socialV2.context`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocialV2ContextSettings {
    pub recent_limit: usize,
    pub unread_limit: usize,
    pub inline_wake_messages: bool,
    pub wake_message_limit: usize,
    pub wake_recent_limit: usize,
    pub wake_max_chars: usize,
    pub full_text_max_chars: i64,
}

impl SocialV2ContextSettings {
    pub fn from_config(cfg: &Value) -> Self {
        let context = cfg.get("socialV2").and_then(|s| s.get("context"));
        let positive_limit = |key: &str, fallback: usize| -> usize {
            context
                .and_then(|c| c.get(key))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_f64().filter(|n| n.is_finite() && *n >= 1.0).map(|n| n as u64))
                })
                .filter(|n| *n > 0)
                .map_or(fallback, |n| n as usize)
        };
        let bounded_js = |key: &str, fallback: f64, min: f64, max: f64| -> usize {
            context
                .and_then(|c| c.get(key))
                .filter(|v| !v.is_null())
                .map(crate::social_state::js_number_coercion)
                .filter(|n| n.is_finite())
                .unwrap_or(fallback)
                .round()
                .clamp(min, max) as usize
        };
        let full_text_max_chars = context
            .and_then(|c| c.get("fullTextMaxChars"))
            .filter(|v| !v.is_null())
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
            .filter(|n| n.is_finite())
            .map_or(4000, |n| n.round().clamp(200.0, 20000.0) as i64);
        Self {
            recent_limit: positive_limit("recentLimit", 100),
            unread_limit: positive_limit("unreadLimit", 30),
            inline_wake_messages: context
                .and_then(|c| c.get("inlineWakeMessages"))
                .and_then(Value::as_bool)
                != Some(false),
            wake_message_limit: bounded_js("wakeMessageLimit", 12.0, 1.0, 100.0),
            wake_recent_limit: bounded_js("wakeRecentLimit", 4.0, 0.0, 20.0),
            wake_max_chars: bounded_js("wakeMaxChars", 6000.0, 500.0, 20000.0),
            full_text_max_chars,
        }
    }
}

/// Typed edge-parsed `socialV2` participation settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocialV2Settings {
    pub enabled: bool,
    pub provide_recommendations: bool,
    pub initial_prompt_max_chars: usize,
    pub context: SocialV2ContextSettings,
}

impl SocialV2Settings {
    pub fn from_config(cfg: &Value) -> Self {
        let social = cfg.get("socialV2");
        let initial_prompt_max_chars = social
            .and_then(|v| v.get("initialPromptMaxChars"))
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| n.round() as i64)
            .unwrap_or(2000)
            .clamp(100, 8000) as usize;
        Self {
            enabled: social.and_then(|s| s.get("enabled")).and_then(Value::as_bool) != Some(false),
            provide_recommendations: social
                .and_then(|s| s.get("provideRecommendations"))
                .and_then(Value::as_bool)
                != Some(false),
            initial_prompt_max_chars,
            context: SocialV2ContextSettings::from_config(cfg),
        }
    }
}

pub fn social_v2(cfg: &Value) -> SocialV2Settings {
    SocialV2Settings::from_config(cfg)
}

pub fn social_v2_enabled(cfg: &Value) -> bool {
    cfg.get("socialV2")
        .and_then(|s| s.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false)
}

/// The effective runtime configuration. Stored keys stay in place and are read through their
/// aliases; the returned notes name every place the canonical view differs from the raw file.
pub fn canonical_config(raw: &Value) -> Result<(Value, Vec<String>), String> {
    let mut config = raw.clone();
    let root = config
        .as_object_mut()
        .ok_or("config is not a JSON object")?;
    let mut notes = Vec::new();

    match root.get("ownerQQ").cloned() {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                root.remove("ownerQQ");
                notes.push("ownerQQ: empty string -> unset".to_string());
            } else {
                let owner = OwnerId::parse_str(&text)
                    .ok_or_else(|| "ownerQQ must be a positive QQ number".to_string())?;
                root.insert("ownerQQ".into(), json!(owner.as_i64()));
                notes.push("ownerQQ: string -> number".to_string());
            }
        }
        Some(Value::Number(number)) => {
            OwnerId::from_json(&Value::Number(number))
                .ok_or_else(|| "ownerQQ must be a positive QQ number".to_string())?;
        }
        Some(_) => return Err("ownerQQ must be a QQ number".to_string()),
    }

    for section in ["allow", "deny"] {
        let Some(object) = root.get(section).cloned() else {
            continue;
        };
        let object = object
            .as_object()
            .ok_or_else(|| format!("{section} must be a JSON object"))?;
        let private = resolve_list(object, "private", "privates");
        let groups = resolve_list(object, "groups", "group");
        let mut updated = object.clone();
        if !object.contains_key("private") && object.contains_key("privates") {
            notes.push(format!("{section}.privates -> {section}.private (alias)"));
        }
        if !object.contains_key("groups") && object.contains_key("group") {
            notes.push(format!("{section}.group -> {section}.groups (alias)"));
        }
        updated.insert("private".into(), json!(private));
        updated.insert("groups".into(), json!(groups));
        root.insert(section.into(), Value::Object(updated));
    }

    if raw["backup"].get("keep").is_some() {
        notes.push("backup.keep: retired; default backup.keepDays is 7".to_string());
    }
    root.insert("backup".into(), backup_config(raw)?);
    if raw.get("update").is_some() { root.insert("update".into(), crate::release::settings(raw)?); }

    Ok((config, notes))
}

/// Backup migration is shared by effective reads, saves and fresh per-run raw reads.
pub fn backup_config(raw: &Value) -> Result<Value, String> {
    if !raw.is_object() {
        return Err("config is not a JSON object".into());
    }
    let mut backup = match raw.get("backup") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(fields)) => fields.clone(),
        _ => return Err("backup must be a JSON object".into()),
    };
    backup.remove("keep");
    for (key, default) in [
        ("keepDays", json!(7)),
        ("time", crate::settings::BACKUP_TIME.default_value()),
        ("includeState", json!(true)),
    ] {
        if backup.get(key).is_none_or(Value::is_null) {
            backup.insert(key.into(), default);
        }
    }
    if backup["keepDays"].as_u64().is_none_or(|days| days < 1) {
        return Err("backup.keepDays must be an integer of at least 1".into());
    }
    if !backup["includeState"].is_boolean() {
        return Err("backup.includeState must be a boolean".into());
    }
    if backup["time"].as_str().and_then(crate::settings::daily_parts).is_none() {
        return Err("backup.time must be HH:MM (00:00-23:59)".into());
    }
    match backup.get("dir") {
        None | Some(Value::Null) => {}
        Some(Value::String(value)) => {
            if value.is_empty() {
                backup.insert("dir".into(), Value::Null);
            }
        }
        _ => return Err("backup.dir must be a path string or null".into()),
    }
    Ok(Value::Object(backup))
}

type Map = serde_json::Map<String, Value>;

/// ID-list normalization with nullish alias precedence: a present non-array value gives an empty list.
fn resolve_list(section: &Map, preferred: &str, alias: &str) -> Vec<String> {
    let value = match section.get(preferred) {
        Some(value) if !value.is_null() => Some(value),
        _ => section.get(alias).filter(|value| !value.is_null()),
    };
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(text) => text.trim().to_string(),
            other => other.to_string(),
        })
        .filter(|text| !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

#[cfg(test)]
mod backup_settings_tests {
    use super::*;

    #[test]
    fn backup_old_count_migrates_to_seven_days_in_effective_config() {
        let (config, _) =
            canonical_config(&json!({"backup":{"keep":42,"includeState":false}})).unwrap();
        assert_eq!(config["backup"]["keepDays"], 7);
        assert!(config["backup"].get("keep").is_none());
        assert_eq!(config["backup"]["time"], "04:00");
        assert_eq!(config["backup"]["includeState"], false);
    }

    #[test]
    fn owner_id_reader_handles_canonical_edge_cases() {
        assert_eq!(owner_id(&json!({})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": null})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": ""})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": "   "})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": 0})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": -42})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": 1.5})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": "+123"})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": "abc"})), None);
        assert_eq!(owner_id(&json!({"ownerQQ": SAFE_INTEGER_MAX + 1})), None);

        let from_int = owner_id(&json!({"ownerQQ": 7001})).unwrap();
        let from_str = owner_id(&json!({"ownerQQ": " 07001 "})).unwrap();
        let from_max = owner_id(&json!({"ownerQQ": SAFE_INTEGER_MAX})).unwrap();
        assert_eq!(from_int, from_str);
        assert_eq!(from_int.as_i64(), 7001);
        assert_eq!(from_int.as_u64(), 7001);
        assert_eq!(from_int.as_str(), "7001");
        assert_eq!(from_int.conversation_key(), "private:7001");
        assert!(from_int.matches_sender("7001"));
        assert!(!from_int.matches_sender("07001"));
        assert!(from_int.matches_conversation("private:7001"));
        assert!(!from_int.matches_conversation("group:7001"));
        assert!(!from_int.matches_conversation("private:07001"));
        assert_eq!(from_max.as_u64(), SAFE_INTEGER_MAX);
        assert_eq!(from_max.as_str(), SAFE_INTEGER_MAX.to_string());
    }

    #[test]
    fn social_v2_settings_parse_defaults_and_bounds() {
        let defaults = social_v2(&json!({}));
        assert!(defaults.enabled);
        assert!(defaults.provide_recommendations);
        assert_eq!(defaults.initial_prompt_max_chars, 2000);
        assert_eq!(defaults.context.recent_limit, 100);
        assert_eq!(defaults.context.unread_limit, 30);
        assert!(defaults.context.inline_wake_messages);
        assert_eq!(defaults.context.wake_message_limit, 12);
        assert_eq!(defaults.context.wake_recent_limit, 4);
        assert_eq!(defaults.context.wake_max_chars, 6000);
        assert_eq!(defaults.context.full_text_max_chars, 4000);

        let custom = social_v2(&json!({
            "socialV2": {
                "enabled": false,
                "provideRecommendations": false,
                "initialPromptMaxChars": 5,
                "context": {
                    "recentLimit": -10,
                    "unreadLimit": 0,
                    "inlineWakeMessages": false,
                    "wakeMessageLimit": "150",
                    "wakeRecentLimit": "0",
                    "wakeMaxChars": "700",
                    "fullTextMaxChars": "50"
                }
            }
        }));
        assert!(!custom.enabled);
        assert!(!custom.provide_recommendations);
        assert_eq!(custom.initial_prompt_max_chars, 100);
        assert_eq!(custom.context.recent_limit, 100);
        assert_eq!(custom.context.unread_limit, 30);
        assert!(!custom.context.inline_wake_messages);
        assert_eq!(custom.context.wake_message_limit, 100);
        assert_eq!(custom.context.wake_recent_limit, 0);
        assert_eq!(custom.context.wake_max_chars, 700);
        assert_eq!(custom.context.full_text_max_chars, 200);
    }
}
