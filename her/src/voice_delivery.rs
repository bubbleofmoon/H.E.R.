//! Outgoing QQ voice orchestration, reference-audio confinement, staging, outbox settlement,
//! local TTS synthesis/fallback, and duration configuration validation.
//!
//! Sits below `console` so both HTTP console adapters (`console_voice.rs`) and in-process
//! `Harness` tools (`qq_tools.rs`) share one domain implementation behind `Synthesizer` and
//! `VoiceDeliveryAdapter` seams without upward dependencies on HTTP handlers.

use crate::conversation_state::ConversationState;
use crate::onebot::{OneBot, Target};
use crate::parity_clock::now_ms;
use crate::recorded_send::{BeginError, History, Proof, Recorded, BATCH_BUSY};
use crate::run_record::Outcome;
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use crate::send_outbox::{token_epoch, ItemState};
use crate::settings::{
    tool_enabled, VOICE_AUTO_READBACK, VOICE_ENABLED, VOICE_MAX_BYTES, VOICE_MAX_HOUR,
    VOICE_MAX_MINUTE, VOICE_MAX_SECONDS, VOICE_TTS_EMOTION_REFS, VOICE_TTS_ENDPOINT,
    VOICE_TTS_MAX_CHARS, VOICE_TTS_PROMPT_LANG, VOICE_TTS_PROMPT_TEXT, VOICE_TTS_REF_AUDIO,
    VOICE_TTS_TEXT_LANG, VOICE_TTS_TIMEOUT_MS,
};
use crate::social_state::{
    access_allowed, canonical_key, is_js_trim_char, js_number_coercion, js_string, mimic_admitted, mode_checked,
    now_ms as social_now_ms, parse_key, projection_session_allowed, silent_blocks_send, token_ok,
    SocialError,
};
use crate::voice::{self, AudioOptions, Loudness};
use crate::voice_tts::{GptSoVitsClient, SynthesizeRequest, Synthesizer, TempWav, TtsFailure};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const OPERATOR_SCOPE: &str = "operator:cli";
const NOT_FROM_LIBRARY: &str =
    "此处谢绝远端网址或编码串输入，仅受理本地语音曲库里的文件名";
const SEND_CANCELLED_MESSAGE: &str = "发送中止：会话状态、运行模式或访问名单已变动";

/// Delivery seam for outgoing voice and TTS fallback text, keeping `voice_delivery` independent of
/// `console` HTTP handlers and allowing in-memory OneBot/fallback adapters in unit tests.
pub(crate) trait VoiceDeliveryAdapter {
    fn onebot(&self, context: &RuntimeContext, cfg: &Value) -> Result<OneBot, String>;

    fn check_mute(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        token: &str,
    ) -> Result<(), (u16, String)>;

    fn send_fallback_text(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        req: &TextFallbackRequest<'_>,
    ) -> (u16, Value);
}

pub(crate) struct TextFallbackRequest<'a> {
    pub storage_key: &'a str,
    pub kind: &'a str,
    pub id_s: &'a str,
    pub token: &'a str,
    pub canonical_text: &'a str,
}

pub(crate) struct ListVoicesRequest<'a> {
    pub key: &'a str,
    pub agent_token: &'a str,
    pub probe: bool,
}

pub(crate) struct OperatorSendVoiceRequest<'a> {
    pub key: &'a str,
    pub file: &'a str,
    pub volume: Option<&'a Value>,
    pub normalize: bool,
    pub loudness: Option<&'a Value>,
    pub dry_run: bool,
    pub verify: bool,
    pub readback: bool,
}

pub(crate) struct AiSendVoiceRequest<'a> {
    pub key: &'a str,
    pub token: &'a str,
    pub voice: &'a str,
    pub label: &'a str,
    pub volume: Option<&'a Value>,
    pub has_audio_overrides: bool,
    pub normalize: bool,
    pub loudness: Option<&'a Value>,
    pub dry_run: bool,
    pub verify: Option<bool>,
    pub readback: bool,
}

pub(crate) struct SayVoiceRequest<'a> {
    pub key: &'a str,
    pub token: &'a str,
    pub text: &'a str,
    pub emotion: Option<&'a str>,
    pub verify: Option<bool>,
    pub readback: bool,
}

#[derive(Debug)]
pub(crate) struct SayVoiceOutcome {
    pub status: u16,
    pub body: Value,
    pub delivery_unknown: bool,
}

impl SayVoiceOutcome {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body,
            delivery_unknown: false,
        }
    }

    fn err(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({ "ok": false, "error": message.into() }),
            delivery_unknown: false,
        }
    }

    fn from_http(status: u16, body: Value) -> Self {
        let delivery_unknown = is_response_delivery_unknown(status, &body);
        Self {
            status,
            body,
            delivery_unknown,
        }
    }
}

fn is_response_delivery_unknown(status: u16, body: &Value) -> bool {
    let progress = body.get("unknown").and_then(Value::as_array);
    progress.is_some_and(|items| !items.is_empty())
        || (progress.is_some()
            && body["sent"].as_u64().unwrap_or(0) > 0
            && body["pending"].as_array().is_some_and(|p| !p.is_empty()))
        || body.get("outcome").and_then(Value::as_str) == Some("unknown")
        || (progress.is_none() && (status == 408 || status >= 500))
}

/// Selected OneBot adapter for the runtime's configured dependency URL.
pub(crate) fn onebot_for_runtime(context: &RuntimeContext, cfg: &Value) -> Result<OneBot, String> {
    let token = crate::onebot::access_token_from_config(cfg);
    let url = context
        .dependency_url("onebot")
        .ok_or_else(|| "selected OneBot dependency is unavailable".to_string())?;
    OneBot::for_runtime_url(context, url, token)
        .map_err(|error| format!("selected OneBot dependency is invalid: {error}"))
}

// ----- configuration & duration validation -----------------------------------------------------------------

/// Numeric coercion for the legacy voice configuration.
pub(crate) fn voice_config_number(value: &Value) -> f64 {
    js_number_coercion(value)
}

/// Checked numeric coercion for live voice settings and duration warnings: rejects `null`,
/// booleans, empty/whitespace strings, non-scalar values, and non-finite numbers.
pub(crate) fn checked_voice_config_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(_) => {
            let number = voice_config_number(value);
            number.is_finite().then_some(number)
        }
        Value::String(text) if !text.trim_matches(is_js_trim_char).is_empty() => {
            let number = voice_config_number(value);
            number.is_finite().then_some(number)
        }
        _ => None,
    }
}

/// Warn once per process for each configured `socialV2.voice.maxSeconds` exceeding QQ's ceiling.
pub(crate) fn warn_configured_voice_duration(cfg: &Value) {
    static WARNED_SECONDS: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

    let Some(raw) = VOICE_MAX_SECONDS.found_in(cfg) else {
        return;
    };
    let Some(seconds) = checked_voice_config_number(raw) else {
        return;
    };
    let ceiling = voice::QQ_MAX_SECONDS;
    if seconds.is_finite() && seconds > ceiling {
        let Ok(mut warned_seconds) = WARNED_SECONDS.try_lock() else {
            return;
        };
        let first_warning = warned_seconds
            .get_or_insert_with(HashSet::new)
            .insert(seconds.to_bits());
        drop(warned_seconds);
        if first_warning {
            crate::safe_println!(
                "[voice] socialV2.voice.maxSeconds={seconds} exceeds QQ limit; clamped to {ceiling}s"
            );
        }
    }
}

/// Effective voice controls and the local audio processing configuration.
pub(crate) struct VoiceCfg {
    pub enabled: bool,
    pub dir_rel: String,
    pub max_seconds: f64,
    pub max_bytes: f64,
    pub max_per_minute: f64,
    pub max_per_hour: f64,
    default_volume: f64,
    default_volume_text: String,
    loudness: Value,
    ffmpeg_path: Option<String>,
    auto_readback: bool,
}

/// Caps old file values and duration values posted through the legacy social config page.
pub(crate) fn clamp_config_max_seconds(social: &mut Value) {
    if social.pointer("/voice/maxSeconds").is_some() {
        let cfg = json!({"socialV2": &*social});
        warn_configured_voice_duration(&cfg);
        social["voice"]["maxSeconds"] = VOICE_MAX_SECONDS.read(&cfg);
    }
}

pub(crate) fn voice_cfg(cfg: &Value) -> VoiceCfg {
    let section = cfg.pointer("/socialV2/voice").filter(|v| v.is_object());
    let get = |name: &str| section.and_then(|s| s.get(name));
    let volume = get("defaultVolume").map(js_number_coercion).unwrap_or(f64::NAN);
    let default_volume = if volume > 0.0 { volume } else { 1.0 };
    let default_volume_text = match get("defaultVolume") {
        Some(v) if default_volume != 1.0 || !v.is_null() => js_string(v),
        _ => "1".to_string(),
    };
    let loudness = get("loudness")
        .filter(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            Value::Number(n) => n.as_f64() != Some(0.0),
            _ => true,
        })
        .cloned()
        .unwrap_or_else(|| json!("normal"));
    let ffmpeg_path = std::env::var("FFMPEG_PATH")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            get("ffmpegPath")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        });
    VoiceCfg {
        enabled: VOICE_ENABLED.switch(cfg),
        dir_rel: match get("dir") {
            None | Some(Value::Null) => "audio".to_string(),
            Some(v) => js_string(v),
        },
        max_seconds: VOICE_MAX_SECONDS
            .read(cfg)
            .as_f64()
            .unwrap_or(voice::QQ_MAX_SECONDS),
        max_bytes: VOICE_MAX_BYTES.integer(cfg) as f64,
        max_per_minute: VOICE_MAX_MINUTE.read(cfg).as_f64().unwrap_or(0.0),
        max_per_hour: VOICE_MAX_HOUR.read(cfg).as_f64().unwrap_or(0.0),
        default_volume,
        default_volume_text,
        loudness,
        ffmpeg_path,
        auto_readback: VOICE_AUTO_READBACK.switch(cfg),
    }
}

impl VoiceCfg {
    fn limits(&self) -> Value {
        json!({
            "maxSeconds": voice::json_number(self.max_seconds),
            "maxBytes": voice::json_number(self.max_bytes),
            "maxPerMinute": voice::json_number(self.max_per_minute),
            "maxPerHour": voice::json_number(self.max_per_hour),
        })
    }
}

/// The voice part of the config view, with registry values for the live controls.
pub(crate) fn apply_config_defaults(social: &mut Value) {
    let Some(map) = social.as_object_mut() else {
        return;
    };
    let mut voice = json!({
        "enabled": null, "dir": "audio", "maxSeconds": null,
        "maxBytes": null, "maxPerMinute": null, "maxPerHour": null,
        "allowAbsolutePath": false, "defaultVolume": 1, "loudness": "normal", "ffmpegPath": "", "autoReadback": null
    });
    if let (Some(defaults), Some(file)) = (
        voice.as_object_mut(),
        map.get("voice").and_then(Value::as_object),
    ) {
        for (k, v) in file {
            defaults.insert(k.clone(), v.clone());
        }
    }
    let cfg = json!({"socialV2": &*map});
    voice["enabled"] = VOICE_ENABLED.read(&cfg);
    voice["maxSeconds"] = VOICE_MAX_SECONDS.read(&cfg);
    voice["maxBytes"] = VOICE_MAX_BYTES.read(&cfg);
    voice["maxPerMinute"] = VOICE_MAX_MINUTE.read(&cfg);
    voice["maxPerHour"] = VOICE_MAX_HOUR.read(&cfg);
    voice["autoReadback"] = VOICE_AUTO_READBACK.read(&cfg);
    map.insert("voice".to_string(), voice);
}

/// The global `sendVoice` tool switch.
pub(crate) fn send_voice_tool_enabled(cfg: &Value) -> bool {
    tool_enabled(cfg, "sendVoice")
}

fn loudness_arg(value: &Value) -> Loudness {
    match value {
        Value::Number(n) => Loudness::Number(n.as_f64().unwrap_or(f64::NAN)),
        other => Loudness::Name(js_string(other)),
    }
}

fn audio_options(
    vc: &VoiceCfg,
    volume: Option<&Value>,
    normalize: bool,
    loudness: Option<&Value>,
) -> AudioOptions {
    let volume_value = volume.filter(|v| !v.is_null());
    AudioOptions {
        volume: volume_value
            .map(js_number_coercion)
            .unwrap_or(vc.default_volume),
        volume_text: volume_value
            .map(js_string)
            .unwrap_or_else(|| vc.default_volume_text.clone()),
        normalize,
        loudness: loudness_arg(loudness.filter(|v| !v.is_null()).unwrap_or(&vc.loudness)),
    }
}

// ----- library & path confinement --------------------------------------------------------------------------

struct Library {
    root: PathBuf,
    dir_rel: String,
    cwd: PathBuf,
}

/// JS `listAudioFiles` on a selected runtime: hidden names are skipped, only four directory levels
/// below the root are read, and anything that cannot be read is skipped instead of failing the list.
/// Every directory and file still passes the contained resolver, which rejects links and escapes.
fn list_audio_files_for_runtime(context: &RuntimeContext, relative_dir: &str) -> Vec<(String, u64)> {
    let contained = |relative: &str, intent: PathIntent| {
        let path = context
            .resolve_path(RuntimeArea::Resources, relative, intent)
            .ok()?;
        let checked = context
            .resolve_path(RuntimeArea::Resources, relative, intent)
            .ok()?;
        (checked == path).then_some(path)
    };
    let mut files = Vec::new();
    let mut stack = vec![(relative_dir.to_string(), 0usize)];
    while let Some((directory, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Some(path) = contained(&directory, PathIntent::ReadDirectory) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let child = if directory.is_empty() {
                name.clone()
            } else {
                format!("{directory}/{name}")
            };
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.is_dir() {
                stack.push((child, depth + 1));
            } else if metadata.is_file() && voice::is_audio_file(&name) {
                let Some(file_path) = contained(&child, PathIntent::ReadFile) else {
                    continue;
                };
                let Ok(size) = std::fs::metadata(file_path).map(|m| m.len()) else {
                    continue;
                };
                let name = if relative_dir.is_empty() {
                    child
                } else {
                    match child
                        .strip_prefix(relative_dir)
                        .and_then(|rest| rest.strip_prefix('/'))
                    {
                        Some(rest) => rest.to_string(),
                        None => continue,
                    }
                };
                files.push((name, size));
            }
        }
    }
    files.sort_by(|left, right| voice::compare_names(&left.0, &right.0));
    files
}

fn library_dir_missing(resources: &Path, dir_rel: &str) -> bool {
    let mut candidate = resources.to_path_buf();
    for component in Path::new(dir_rel).components() {
        let std::path::Component::Normal(part) = component else {
            return false;
        };
        candidate.push(part);
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata)
                if metadata.is_dir() && !crate::guarded_file::is_link(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

fn open_library(context: &RuntimeContext, vc: &VoiceCfg) -> Result<Library, (u16, String)> {
    let cwd = context
        .resolve_path(RuntimeArea::Resources, "", PathIntent::ReadDirectory)
        .unwrap_or_else(|_| context.resources_dir().to_path_buf());
    let root = match context.resolve_path(
        RuntimeArea::Resources,
        &vc.dir_rel,
        PathIntent::ReadDirectory,
    ) {
        Ok(root) => root,
        Err(_) if library_dir_missing(&cwd, &vc.dir_rel) => cwd.join(&vc.dir_rel),
        Err(_) => return Err((503, "selected voice directory is unavailable".to_string())),
    };
    Ok(Library {
        root: voice::normalize_lexically(&root),
        dir_rel: vc.dir_rel.clone(),
        cwd,
    })
}

impl Library {
    fn files(&self, context: &RuntimeContext) -> Vec<(String, u64)> {
        list_audio_files_for_runtime(context, &self.dir_rel)
    }

    fn file(&self, context: &RuntimeContext, name: &str) -> Option<PathBuf> {
        let full = if self.dir_rel.is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", self.dir_rel.trim_end_matches('/'))
        };
        context
            .resolve_path(RuntimeArea::Resources, &full, PathIntent::ReadFile)
            .ok()
    }

    fn join_existing(&self, context: &RuntimeContext, relative: &str) -> Option<PathBuf> {
        let joined = voice::safe_join_library(&self.root, relative)?;
        if !joined.is_file() {
            return None;
        }
        let real_root = std::fs::canonicalize(&self.root).ok()?;
        let rel = joined
            .strip_prefix(&real_root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        self.file(context, &rel)?;
        Some(joined)
    }

    fn confine(&self, context: &RuntimeContext, absolute: &Path) -> Option<PathBuf> {
        let rel = voice::normalize_lexically(absolute)
            .strip_prefix(&self.root)
            .ok()?
            .to_string_lossy()
            .into_owned();
        if rel.is_empty() || rel.starts_with("..") {
            return None;
        }
        self.join_existing(context, &rel)
    }

    fn dir_name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn display_dir(&self) -> String {
        crate::subprocess::external_path(&self.root).unwrap_or_else(|error| format!("<{error}>"))
    }
}

fn resolve_for_ai(lib: &Library, context: &RuntimeContext, input: &str) -> Result<PathBuf, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("音频文件名不可为空，请填入曲库里存在的条目名称（可先列出曲库查名）".to_string());
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("base64://")
        || lower.starts_with("data:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        return Err(NOT_FROM_LIBRARY.to_string());
    }
    let is_abs = Path::new(raw).has_root() || lower.starts_with("file://") || raw.starts_with('~');
    let resolved = if is_abs {
        let found = voice::resolve_audio_source(raw, None, &lib.cwd);
        match found.path.and_then(|p| lib.confine(context, &p)) {
            Some(path) => Some(path),
            None => {
                return Err(format!(
                    "该工具通道只放行语音库目录（{}）里的音频；就算传入完整磁盘路径也必须位于此目录内，放开任意路径的全局开关对本工具不生效。库外录音请先挪进库中或改经管理台发。",
                    lib.dir_name()
                ));
            }
        }
    } else {
        let mut resolved = lib.join_existing(context, raw);
        if resolved.is_none() && voice::extname(raw).is_empty() {
            resolved = voice::AUDIO_EXTS
                .iter()
                .find_map(|ext| lib.join_existing(context, &format!("{raw}{ext}")));
        }
        if resolved.is_none() {
            let escapes = raw.replace('\\', "/").split('/').any(|part| part == "..")
                || Path::new(raw).has_root();
            if escapes {
                return Err(
                    "已拒绝越界路径：此通道不可传入「..」或根目录路径读取库外文件".to_string(),
                );
            }
        }
        resolved
    };
    if let Some(path) = resolved {
        return Ok(path);
    }
    let names: Vec<String> = lib.files(context).into_iter().map(|(n, _)| n).collect();
    let hint = if names.is_empty() {
        format!("{} 目录目前无音频，请先放入音频文件", lib.dir_name())
    } else {
        let more = if names.len() > 12 {
            format!(" 等 {} 个", names.len())
        } else {
            String::new()
        };
        format!(
            "语音库里现有：{}{more}",
            names.iter().take(12).cloned().collect::<Vec<_>>().join("、")
        )
    };
    let want = voice::base_name(raw).to_lowercase();
    let want_no_ext = want
        .rsplit_once('.')
        .map(|(stem, _)| stem.to_string())
        .unwrap_or_else(|| want.clone());
    let fuzzy: Vec<&String> = names
        .iter()
        .filter(|name| {
            let base = voice::base_name(name).to_lowercase();
            let stem = base
                .rsplit_once('.')
                .map(|(s, _)| s.to_string())
                .unwrap_or_else(|| base.clone());
            base == want || stem == want_no_ext
        })
        .collect();
    let fuzzy = if fuzzy.is_empty() {
        String::new()
    } else {
        format!(
            "；近似匹配：{}",
            fuzzy
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    Err(format!("未在语音库找到「{raw}」{fuzzy}。{hint}"))
}

fn resolve_for_operator(lib: &Library, input: &str) -> Result<(PathBuf, String), String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("缺少音频路径".to_string());
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("base64://")
        || lower.starts_with("data:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        return Err("本接口只接受本机磁盘文件路径，禁止传入网址或内联编码数据".to_string());
    }
    let found = voice::resolve_audio_source(raw, Some(&lib.root), &lib.cwd);
    if let Some(path) = found.path {
        return Ok((path, found.via));
    }
    let fuzzy = if found.candidates.is_empty() {
        String::new()
    } else {
        format!(
            "；语音库近似匹配：{}",
            found
                .candidates
                .iter()
                .map(|c| voice::base_name(&c.to_string_lossy()).to_string())
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    Err(format!("找不到音频「{raw}」{fuzzy}"))
}

fn has_link_component(base: &Path, rel: &str) -> bool {
    let mut cur = base.to_path_buf();
    if std::fs::symlink_metadata(&cur).is_ok_and(|meta| crate::guarded_file::is_link(&meta)) {
        return true;
    }
    for part in rel.replace('\\', "/").split('/').filter(|s| !s.is_empty()) {
        cur.push(part);
        if std::fs::symlink_metadata(&cur)
            .is_ok_and(|meta| crate::guarded_file::is_link(&meta))
        {
            return true;
        }
    }
    false
}

fn check_tts_ref_path_confinement(
    lib: Option<&Library>,
    context: &RuntimeContext,
    raw_ref: &str,
) -> Result<(), TtsFailure> {
    let raw = raw_ref.trim();
    if raw.is_empty() {
        return Err(TtsFailure::RefAudioMissing);
    }
    if !crate::settings::is_confined_ref_path_syntax(raw) {
        return Err(TtsFailure::RefAudioInvalid);
    }
    let rel = raw.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if has_link_component(context.resources_dir(), rel)
        || lib.is_some_and(|l| has_link_component(&l.root, rel) || has_link_component(&l.cwd, rel))
    {
        return Err(TtsFailure::RefAudioInvalid);
    }
    if let Some(lib) = lib {
        let candidate = lib.root.join(rel);
        if std::fs::symlink_metadata(&candidate).is_ok()
            && lib.join_existing(context, raw).is_none()
        {
            return Err(TtsFailure::RefAudioInvalid);
        }
    }
    let res_candidate = context.resources_dir().join(rel);
    if std::fs::symlink_metadata(&res_candidate).is_ok()
        && context
            .resolve_path(RuntimeArea::Resources, rel, PathIntent::ReadFile)
            .is_err()
    {
        return Err(TtsFailure::RefAudioInvalid);
    }
    Ok(())
}

fn confined_emotion_entries<'a>(
    context: &RuntimeContext,
    cfg: &Value,
    refs: &'a serde_json::Map<String, Value>,
) -> Vec<(&'a String, &'a Value)> {
    let vc = voice_cfg(cfg);
    let lib = open_library(context, &vc).ok();
    refs.iter()
        .filter(|(emotion, entry)| {
            if !crate::settings::is_valid_tts_emotion(emotion) {
                return false;
            }
            let ref_raw = entry
                .get("refAudioPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            check_tts_ref_path_confinement(lib.as_ref(), context, ref_raw).is_ok()
        })
        .collect()
}

/// Drops `socialV2.voice.tts.emotionRefs` entries whose `refAudioPath` links outside
/// `socialV2.voice.dir` / `resources/` when loading config from disk.
pub(crate) fn sanitize_loaded_emotion_refs(context: &RuntimeContext, config: &mut Value) {
    let refs = VOICE_TTS_EMOTION_REFS.read(config);
    let Some(map) = refs.as_object() else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let kept: serde_json::Map<String, Value> = confined_emotion_entries(context, config, map)
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if kept.len() != map.len() {
        if let Some(slot) = config.pointer_mut("/socialV2/voice/tts/emotionRefs") {
            *slot = Value::Object(kept);
        }
    }
}

/// Sorted list of configured TTS emotion slot keys whose refs stay confined on disk
/// (keys only, never filesystem paths or prompt texts).
pub(crate) fn configured_tts_emotion_keys(context: &RuntimeContext, cfg: &Value) -> Vec<String> {
    let refs = VOICE_TTS_EMOTION_REFS.read(cfg);
    let mut keys: Vec<String> = refs
        .as_object()
        .map(|map| {
            confined_emotion_entries(context, cfg, map)
                .into_iter()
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    keys.sort();
    keys
}

fn resolve_tts_emotion_params(
    cfg: &Value,
    emotion: Option<&str>,
) -> Result<(String, String, String), (u16, String)> {
    let default_ref = VOICE_TTS_REF_AUDIO.text(cfg).unwrap_or_default();
    let default_prompt_text = VOICE_TTS_PROMPT_TEXT.text(cfg).unwrap_or_default();
    let default_prompt_lang = VOICE_TTS_PROMPT_LANG
        .text(cfg)
        .unwrap_or_else(|| "zh".to_string());
    let Some(emo) = emotion else {
        return Ok((default_ref, default_prompt_text, default_prompt_lang));
    };
    if !crate::settings::is_valid_tts_emotion(emo) {
        return Err((400, "不支持的语音情绪参数".to_string()));
    }
    let refs = VOICE_TTS_EMOTION_REFS.read(cfg);
    if let Some(entry) = refs.get(emo).and_then(Value::as_object) {
        let ref_path = entry
            .get("refAudioPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prompt_text = entry
            .get("promptText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prompt_lang = entry
            .get("promptLang")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(default_prompt_lang);
        return Ok((ref_path, prompt_text, prompt_lang));
    }
    Ok((default_ref, default_prompt_text, default_prompt_lang))
}

/// Validates path confinement (including on-disk symlinks/junctions) for every entry in
/// `socialV2.voice.tts.emotionRefs` at settings write time.
pub(crate) fn validate_emotion_refs_paths(
    context: &RuntimeContext,
    document: &Value,
    refs_val: &Value,
) -> Result<(), (u16, String)> {
    let Some(map) = refs_val.as_object() else {
        return Ok(());
    };
    if map.is_empty() {
        return Ok(());
    }
    let vc = voice_cfg(document);
    let lib = open_library(context, &vc).ok();
    for (emotion, entry) in map {
        let ref_raw = entry
            .get("refAudioPath")
            .and_then(Value::as_str)
            .unwrap_or("");
        check_tts_ref_path_confinement(lib.as_ref(), context, ref_raw).map_err(|_| {
            (
                400,
                format!("socialV2.voice.tts.emotionRefs.{emotion}.refAudioPath escapes or links outside socialV2.voice.dir / resources"),
            )
        })?;
    }
    Ok(())
}

/// Resolves `socialV2.voice.tts.refAudioPath` strictly inside the selected voice library or `resources/`.
fn resolve_tts_ref_audio(
    lib: Option<&Library>,
    context: &RuntimeContext,
    raw_ref: &str,
) -> Result<String, TtsFailure> {
    check_tts_ref_path_confinement(lib, context, raw_ref)?;
    let raw = raw_ref.trim();
    if let Some(lib) = lib {
        if let Some(path) = lib.join_existing(context, raw) {
            return voice::plain_path(&path).map_err(|_| TtsFailure::RefAudioInvalid);
        }
    }
    let rel = raw.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if let Ok(path) = context.resolve_path(RuntimeArea::Resources, rel, PathIntent::ReadFile) {
        return voice::plain_path(&path).map_err(|_| TtsFailure::RefAudioInvalid);
    }
    Err(TtsFailure::RefAudioMissing)
}

// ----- list & prompt summary -------------------------------------------------------------------------------

/// List voice library entries for operator (`/api/voice/list`) or AI (`/api/socialV2/voices`).
pub(crate) fn list_voices(
    context: &RuntimeContext,
    cfg: &Value,
    req: &ListVoicesRequest<'_>,
) -> Result<Value, (u16, String)> {
    let key = req.key.trim();
    let token = req.agent_token;
    let agent_call = !token.is_empty();
    let vc = voice_cfg(cfg);
    if agent_call && !vc.enabled {
        return Err((403, "语音功能已关闭".to_string()));
    }
    if agent_call && key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    if agent_call {
        let doc = ConversationState::for_runtime(context).read_document()?;
        if doc.paused() {
            return Err((403, "当前已暂停，不允许执行 v2 工具".to_string()));
        }
        if !crate::config::social_v2_enabled(cfg) {
            return Err((403, "二代社交功能已停用，禁止调用 v2 工具".to_string()));
        }
        if mode_checked(context).map_err(SocialError::into_http)? != crate::config::Mode::Mimic
        {
            return Err((403, "当前接口仅限 mimic 模式调用".to_string()));
        }
        if !token_ok(context, key, token).map_err(SocialError::into_http)? {
            return Err((403, "agent token 无效".to_string()));
        }
        if !projection_session_allowed(cfg, key) || !mimic_admitted(cfg, key) {
            return Err((403, "目标会话未被当前运行模式放行".to_string()));
        }
        if !send_voice_tool_enabled(cfg) {
            return Err((403, "工具未启用：qq_send_voice".to_string()));
        }
    }
    let lib = open_library(context, &vc)?;
    let files = lib.files(context);
    let ffprobe = voice::ffprobe_path();
    let mut items: Vec<Value> = Vec::new();
    for (name, size) in files.iter().take(100) {
        let mut entry = json!({ "name": name });
        if req.probe {
            let info = match lib.file(context, name) {
                Some(path) => {
                    voice::inspect_audio(&path, vc.max_bytes as u64, vc.max_seconds, &ffprobe)
                }
                None => voice::Inspect {
                    error: Some("无法读取该文件（可能不存在或无权限）".to_string()),
                    ..voice::Inspect::default()
                },
            };
            entry["ok"] = json!(info.ok);
            entry["bytes"] = json!(info.size.unwrap_or(*size));
            entry["detail"] = if info.ok {
                json!(voice::describe_audio(&info))
            } else {
                Value::Null
            };
            entry["seconds"] = info
                .duration
                .map(voice::json_number)
                .unwrap_or(Value::Null);
            if let Some(error) = &info.error {
                entry["error"] = json!(error);
            }
        }
        items.push(entry);
    }
    let hint = if !items.is_empty() {
        "任选条目名填入发语音工具参数即可播发对应录音".to_string()
    } else if agent_call {
        "语音列表为空：请联系管理端先向语音库放入音频文件".to_string()
    } else {
        format!("语音列表为空：请向 {} 放入音频后再试", lib.display_dir())
    };
    let mut out = json!({
        "ok": true,
        "key": if key.is_empty() { Value::Null } else { json!(key) },
        "count": items.len(),
        "voices": items,
        "limits": vc.limits(),
        "hint": hint,
    });
    if !agent_call {
        out["dir"] = json!(lib.display_dir());
    }
    Ok(out)
}

/// The library summary `GET /api/socialV2/prompt` gives the model.
pub(crate) fn prompt_summary(context: &RuntimeContext, cfg: &Value) -> Value {
    let vc = voice_cfg(cfg);
    if !vc.enabled {
        return json!({ "enabled": false });
    }
    let names: Vec<String> = open_library(context, &vc)
        .map(|lib| {
            lib.files(context)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        })
        .unwrap_or_default();
    let mut summary = json!({
        "enabled": true,
        "total": names.len(),
        "names": names.iter().take(12).collect::<Vec<_>>(),
        "maxSeconds": voice::json_number(vc.max_seconds),
        "hint": "请先调用曲库列表接口挑选合规文件名，再交给发语音工具传入对应条目名播发",
    });
    let emotion_keys = configured_tts_emotion_keys(context, cfg);
    if !emotion_keys.is_empty() {
        summary["ttsEmotionKeys"] = json!(emotion_keys);
    }
    summary
}

// ----- sending & outbox settlement -------------------------------------------------------------------------

struct SendArgs<'a> {
    key: &'a str,
    kind: &'a str,
    id_s: &'a str,
    file: &'a Path,
    audio: AudioOptions,
    guard_epoch: Option<&'a str>,
    epoch: String,
    budget_scope: String,
    budget_at: Option<i64>,
}

struct Sent {
    batch_id: String,
    message_id: Option<i64>,
    info: voice::Inspect,
    detail: String,
    audio_processing: String,
    volume: f64,
    loudness: Option<f64>,
    audio_mode: &'static str,
}

enum Failure {
    Plain(String),
    /// Definite local or gateway refusal (#46 mute): 403, never unknown delivery.
    Refused(String),
    /// The final authority check stopped the request after the attempt was recorded.
    Cancelled(u16, String),
    Outcome {
        outcome: &'static str,
        message: String,
        batch_id: String,
    },
}

impl Failure {
    fn reply(self) -> (u16, Value) {
        match self {
            Failure::Plain(message) => (500, json!({ "ok": false, "error": message })),
            Failure::Refused(message) => (403, json!({ "ok": false, "error": message })),
            Failure::Cancelled(status, message) => (status, json!({ "ok": false, "error": message })),
            Failure::Outcome {
                outcome,
                message,
                batch_id,
            } => (
                500,
                json!({
                    "ok": false,
                    "error": message,
                    "outcome": outcome,
                    "batchId": batch_id,
                    "verified": false
                }),
            ),
        }
    }
}

fn should_audit_key(context: &RuntimeContext, cfg: &Value, key: &str) -> bool {
    if mode_checked(context).ok() == Some(crate::config::Mode::ClosedAgent) {
        return !crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key));
    }
    true
}

fn reserved2_voice_guard(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
) -> Result<(), (u16, String)> {
    let cancelled = || (409u16, SEND_CANCELLED_MESSAGE.to_string());
    let current_cfg = context.load_config().map_err(|_| cancelled())?;
    let cfg = &current_cfg;
    let doc = ConversationState::for_runtime(context)
        .read_document()
        .map_err(|_| cancelled())?;
    let conv = doc.conversation(key).ok_or_else(cancelled)?;
    if doc.paused()
        || !crate::config::social_v2_enabled(cfg)
        || !send_voice_tool_enabled(cfg)
        || !conv.matches_generation(epoch)
    {
        return Err(cancelled());
    }
    let mode = mode_checked(context).map_err(|_| cancelled())?;
    if mode != crate::config::Mode::Mimic {
        return Err(cancelled());
    }
    if !mimic_admitted(cfg, key) {
        return Err((403, SEND_CANCELLED_MESSAGE.to_string()));
    }
    if silent_blocks_send(context, cfg, key).map_err(|_| cancelled())? {
        return Err(cancelled());
    }
    if let Some(mute) = crate::group_mute::active(context, key) {
        return Err((403, mute.refusal_text(now_ms(), cfg)));
    }
    Ok(())
}

fn send_voice_core(
    context: &RuntimeContext,
    cfg: &Value,
    vc: &VoiceCfg,
    args: &SendArgs<'_>,
    delivery: &dyn VoiceDeliveryAdapter,
) -> Result<Sent, Failure> {
    let file_name = args
        .file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(mute) = crate::group_mute::active(context, args.key) {
        return Err(Failure::Refused(mute.refusal_text(now_ms(), cfg)));
    }
    if should_audit_key(context, cfg, args.key) {
        let subject = format!("[语音:{file_name}]");
        let secrets = crate::pipeline::outbound_secrets(context, cfg);
        if crate::pipeline::configured_outbound_violation(cfg, &subject, &secrets)
            .is_some()
        {
            crate::safe_println!("[voice] 拦截语音发送 ({})：文件名触发安全审计", args.key);
            return Err(Failure::Plain(
                "检测到音频文件名含敏感内容（路径、凭据或会话密钥），已拦截，请更名后再试"
                    .to_string(),
            ));
        }
    }
    let info = voice::inspect_audio(
        args.file,
        vc.max_bytes as u64,
        vc.max_seconds,
        &voice::ffprobe_path(),
    );
    if !info.ok {
        return Err(Failure::Plain(format!(
            "音频不可发送：{}",
            info.error.clone().unwrap_or_default()
        )));
    }
    let plan = voice::resolve_audio_processing(&args.audio)
        .map_err(|e| Failure::Plain(format!("音量处理失败：{e}")))?;
    let processed = voice::process_audio_volume(args.file, &plan, vc.ffmpeg_path.as_deref())
        .map_err(|e| Failure::Plain(format!("音量处理失败：{e}")))?;
    let temp_path = processed.converted.then(|| processed.path.clone());
    let result = send_processed(context, cfg, args, &processed.path, &file_name, delivery);
    if let Some(path) = temp_path {
        let _ = std::fs::remove_file(path);
    }
    let (message_id, batch_id) = result?;
    Ok(Sent {
        batch_id,
        message_id,
        detail: voice::describe_audio(&info),
        info,
        audio_processing: processed.detail,
        volume: processed.volume,
        loudness: processed.loudness,
        audio_mode: processed.mode,
    })
}

fn commit_budget(args: &SendArgs<'_>) {
    voice::budget_commit(&args.budget_scope, args.budget_at.unwrap_or_else(social_now_ms));
}

fn send_processed(
    context: &RuntimeContext,
    cfg: &Value,
    args: &SendArgs<'_>,
    send_path: &Path,
    file_name: &str,
    delivery: &dyn VoiceDeliveryAdapter,
) -> Result<(Option<i64>, String), Failure> {
    let external_send_path = voice::plain_path(send_path).map_err(Failure::Plain)?;
    let _chain = crate::recorded_send::send_chain();
    if let Some(epoch) = args.guard_epoch {
        reserved2_voice_guard(context, args.key, epoch)
            .map_err(|(status, message)| Failure::Cancelled(status, message))?;
    }
    let ob = delivery.onebot(context, cfg).map_err(Failure::Plain)?;
    let target = if args.kind == "private" {
        Target::Private(args.id_s.parse().unwrap_or(0))
    } else {
        Target::Group(args.id_s.parse().unwrap_or(0))
    };
    let label = format!("[语音:{file_name}]");
    let fields = json!({
        "kind": "voice", "key": args.key, "epoch": args.epoch, "purpose": "reply",
        "messages": [label], "delays": [], "replyTo": Value::Null, "atUser": Value::Null
    });
    let recorded =
        Recorded::begin(context, social_now_ms, social_now_ms(), fields).map_err(|error| {
            match error {
                BeginError::Busy => Failure::Plain(BATCH_BUSY.to_string()),
                BeginError::Intent(error) => {
                    Failure::Plain(format!("发送意图未能持久记录，未发送：{error}"))
                }
                BeginError::Muted(text) => Failure::Refused(text),
            }
        })?;
    let batch_id = recorded.batch_id().to_string();
    let attempt_ms = match recorded.attempt(0, None) {
        Ok(at) => at,
        Err(error) => {
            let _ = recorded.cancelled(0, Some(&error));
            return Err(Failure::Plain(format!(
                "发送意图未能持久记录，未发送：{error}"
            )));
        }
    };
    let history = History {
        ob: &ob,
        kind: args.kind,
        id_s: args.id_s,
    };
    let outcome = if let Some(epoch) = args.guard_epoch {
        let submission = crate::recorded_send::guarded_submission(
            context,
            || reserved2_voice_guard(context, args.key, epoch),
            || ob.transmit_record(&target, &external_send_path, Duration::from_secs(60)),
        );
        match submission {
            Ok(pending) => pending.and_then(crate::onebot::PendingResponse::outcome),
            Err((status, message)) => {
                if let Err(error) = recorded.cancelled(0, Some(&message)) {
                    return Err(Failure::Cancelled(503, format!("语音未发送，取消记录写入失败：{error}")));
                }
                return Err(Failure::Cancelled(status, message));
            }
        }
    } else {
        ob.send_record_outcome(&target, &external_send_path)
    };
    let settled = recorded.settle(0, attempt_ms, outcome, &history, Proof::Segment("record"), &[]);
    if let Some(error) = &settled.record_error {
        crate::safe_println!("[voice] send outbox record failed: {error}");
    }
    let error = settled.error.unwrap_or_default();
    match settled.state {
        ItemState::Confirmed { message_id, .. } => {
            commit_budget(args);
            Ok((message_id,batch_id))
        }
        ItemState::NotCommitted if crate::onebot::is_mute_refusal(&error) => Err(Failure::Refused(
            crate::group_mute::active(context, args.key)
                .map(|mute| mute.refusal_text(now_ms(), cfg))
                .unwrap_or(error),
        )),
        ItemState::NotCommitted => Err(Failure::Outcome {
            outcome: "not_committed",
            message: error,
            batch_id,
        }),
        _ => Err(Failure::Outcome {
            outcome: "unknown",
            message: format!(
                "语音发送结果未知（请求已发出但没有收到可信回执：{error}）；不会自动重发，请先在 QQ 里确认这条语音是否已出现，再决定是否重新发送"
            ),
            batch_id,
        }),
    }
}

fn verify_voice_message(
    cfg: &Value,
    context: &RuntimeContext,
    delivery: &dyn VoiceDeliveryAdapter,
    message_id: Option<i64>,
) -> Option<Option<f64>> {
    let message_id = message_id?;
    let ob = delivery.onebot(context, cfg).ok()?;
    let reply = ob.request_with_timeout(
        "get_msg",
        json!({ "message_id": message_id }),
        Duration::from_secs(30),
    )?;
    if reply.get("status").and_then(Value::as_str) != Some("ok")
        || reply.get("retcode").and_then(Value::as_i64) != Some(0)
    {
        return None;
    }
    let segments = reply.pointer("/data/message").and_then(Value::as_array)?;
    let record = segments
        .iter()
        .find(|s| s.get("type").and_then(Value::as_str) == Some("record"))?;
    Some(
        record
            .pointer("/data/duration")
            .filter(|d| !d.is_null())
            .map(js_number_coercion),
    )
}

fn fetch_transcription(
    cfg: &Value,
    context: &RuntimeContext,
    delivery: &dyn VoiceDeliveryAdapter,
    message_id: Option<i64>,
) -> Option<String> {
    let message_id = message_id?;
    let ob = delivery.onebot(context, cfg).ok()?;
    let reply = ob.request_with_timeout(
        "fetch_ptt_text",
        json!({ "message_id": message_id.to_string() }),
        Duration::from_secs(30),
    )?;
    if reply.get("status").and_then(Value::as_str) != Some("ok")
        || reply.get("retcode").and_then(Value::as_i64) != Some(0)
    {
        return None;
    }
    Some(
        reply
            .pointer("/data/text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    )
}

fn record_voice_sent(
    context: &RuntimeContext,
    key: &str,
    expected_epoch: &str,
    sent: &Sent,
    label: &str,
) -> Result<(), (u16, String)> {
    let display = if label.is_empty() {
        format!("[语音 {}]", sent.detail)
    } else {
        label.to_string()
    };
    let text = crate::text_util::truncate_text(&display, 200);
    let at = social_now_ms();
    let message_id = sent
        .message_id
        .filter(|id| *id != 0)
        .map(|id| json!(id.to_string()))
        .unwrap_or(Value::Null);
    ConversationState::for_runtime(context)
        .update_existing(key, |conv| {
            // Bind settlement to its original session generation across soft resets.
            if conv.token().map(crate::conversation_state::token_epoch).as_deref()
                != Some(expected_epoch)
            {
                return Ok(());
            }
            let reply = match crate::harness::store::verbatim::reply(
                context,
                key,
                &sent.batch_id,
                0,
            ) {
                Ok(found) => found,
                Err((_, error)) => {
                    crate::safe_eprintln!(
                        "[verbatim] voice reply lookup failed for {key} ({}): {error}",
                        sent.batch_id
                    );
                    None
                }
            };
            if let Some(reply) = reply {
                let mut list = conv
                    .field("recentMessages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                list.push(json!({
                    "seq":reply.seq,"messageId": message_id, "sender": "我", "text": text, "plain": text, "quoteTargetIsSelf": false,
                    "isOwner": true, "ownerLabel": "我", "isSelf": true, "at": at
                }));
                if list.len() > 200 {
                    let excess = list.len() - 200;
                    list.drain(0..excess);
                }
                conv.set_field("recentMessages", Value::Array(list));
            }
            crate::wake_sm::record_send_engagement(conv, at, true, true);
            Ok(())
        })?
        .ok_or((404, format!("会话不存在：{key}")))
}

fn budget_scope(context: &RuntimeContext, key: &str) -> String {
    format!("{}|{key}", context.runtime_root().to_string_lossy())
}

fn err(status: u16, message: impl Into<String>) -> (u16, Value) {
    (status, json!({ "ok": false, "error": message.into() }))
}

fn preview_of(
    key: &str,
    path: &Path,
    via: &str,
    info: &voice::Inspect,
    vc: &VoiceCfg,
) -> Result<Map<String, Value>, String> {
    let mut map = Map::new();
    map.insert("key".into(), json!(key));
    map.insert("file".into(), json!(crate::subprocess::external_path(path)?));
    map.insert("via".into(), json!(via));
    map.insert(
        "bytes".into(),
        info.size.map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "duration".into(),
        info.duration.map(voice::json_number).unwrap_or(Value::Null),
    );
    map.insert("codec".into(), json!(info.codec));
    map.insert("detail".into(), json!(voice::describe_audio(info)));
    map.insert("warnings".into(), json!(info.warnings));
    map.insert("limits".into(), vc.limits());
    Ok(map)
}

/// Operator voice send (`POST /api/voice/send` and `POST /api/send/voice`).
pub(crate) fn operator_send_voice(
    context: &RuntimeContext,
    cfg: &Value,
    req: &OperatorSendVoiceRequest<'_>,
    delivery: &dyn VoiceDeliveryAdapter,
) -> (u16, Value) {
    let vc = voice_cfg(cfg);
    let key = req.key.trim().to_string();
    let Some((kind, id_s)) = voice::parse_target_key(&key) else {
        return err(400, "收件对象标识写得不对，须按群号或好友号标准格式给出");
    };
    let mode = match mode_checked(context).map_err(SocialError::into_http) {
        Ok(mode) => mode,
        Err((status, message)) => return err(status, message),
    };
    if !access_allowed(cfg, mode, &key) {
        let list = |name: &str| {
            let joined = cfg
                .pointer(&format!("/allow/{name}"))
                .and_then(Value::as_array)
                .map(|a| a.iter().map(js_string).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            if joined.is_empty() {
                "空".to_string()
            } else {
                joined
            }
        };
        return err(
            403,
            format!(
                "所选会话 {key} 不在放行白名单里（请核对配置中的允许群组与好友清单；群：{}；私聊：{}）",
                list("groups"),
                list("private")
            ),
        );
    }
    let lib = match open_library(context, &vc) {
        Ok(lib) => lib,
        Err((status, message)) => return err(status, message),
    };
    let (file, via) = match resolve_for_operator(&lib, req.file) {
        Ok(found) => found,
        Err(message) => return err(400, message),
    };
    let audio = audio_options(&vc, req.volume, req.normalize, req.loudness);
    if let Err(message) = voice::resolve_audio_processing(&audio) {
        return err(400, message);
    }
    let probe = voice::inspect_audio(
        &file,
        vc.max_bytes as u64,
        vc.max_seconds,
        &voice::ffprobe_path(),
    );
    if !probe.ok {
        return err(400, probe.error.clone().unwrap_or_default());
    }
    let preview = match preview_of(&key, &file, &via, &probe, &vc) {
        Ok(preview) => preview,
        Err(error) => return err(400, error),
    };
    if req.dry_run {
        let mut out = preview;
        out.insert("ok".into(), json!(true));
        out.insert("dryRun".into(), json!(true));
        return (200, Value::Object(out));
    }
    let now = social_now_ms();
    let scope = budget_scope(context, OPERATOR_SCOPE);
    if let Err(message) = voice::budget_check(&scope, now, vc.max_per_minute, vc.max_per_hour) {
        return err(500, message);
    }
    let canonical_key = canonical_key(&key).unwrap_or_else(|| key.clone());
    if let Err((status, error)) = delivery.check_mute(context, cfg, &canonical_key, "") {
        return err(status, error);
    }
    let args = SendArgs {
        key: &canonical_key,
        kind: &kind,
        id_s: &id_s,
        file: &file,
        audio,
        guard_epoch: None,
        epoch: String::new(),
        budget_scope: scope,
        budget_at: Some(now),
    };
    let sent = match send_voice_core(context, cfg, &vc, &args, delivery) {
        Ok(sent) => sent,
        Err(failure) => return failure.reply(),
    };
    crate::safe_println!(
        "[voice] (操作者) 会话 {key} 已顺利发出指定音频条目 {} ({}{})，回执消息序号={}",
        file.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        sent.detail,
        if sent.audio_mode == "original" {
            String::new()
        } else {
            format!("，{}", sent.audio_processing)
        },
        sent.message_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "?".into())
    );
    let verified =
        req.verify && verify_voice_message(cfg, context, delivery, sent.message_id).is_some();
    let readback = if req.readback {
        fetch_transcription(cfg, context, delivery, sent.message_id)
    } else {
        None
    };
    let mut out = preview;
    out.insert("ok".into(), json!(true));
    out.insert(
        "messageId".into(),
        sent.message_id.map(Value::from).unwrap_or(Value::Null),
    );
    out.insert("verified".into(), json!(verified));
    out.insert(
        "readback".into(),
        readback.map(Value::from).unwrap_or(Value::Null),
    );
    out.insert("audioProcessing".into(), json!(sent.audio_processing));
    out.insert("volume".into(), voice::json_number(sent.volume));
    out.insert(
        "loudness".into(),
        sent.loudness
            .map(voice::json_number)
            .unwrap_or(Value::Null),
    );
    (200, Value::Object(out))
}

struct AiVoiceAdmission {
    key: String,
    storage_key: String,
    kind: String,
    id_s: String,
    token: String,
    vc: VoiceCfg,
}

fn admit_ai_voice(
    context: &RuntimeContext,
    cfg: &Value,
    raw_key: &str,
    raw_token: &str,
) -> Result<AiVoiceAdmission, (u16, Value)> {
    let token = raw_token.trim().to_string();
    let key = raw_key.trim().to_string();
    let vc = voice_cfg(cfg);
    if !vc.enabled {
        return Err(err(403, "语音功能已关闭"));
    }
    if key.is_empty() {
        return Err(err(400, "请求体缺少会话标识（须按群组或私聊规范写明）"));
    }
    let doc = ConversationState::for_runtime(context)
        .read_document()
        .map_err(|(status, msg)| err(status, msg))?;
    if doc.paused() {
        return Err(err(403, "当前已暂停，不允许执行 v2 工具"));
    }
    if !crate::config::social_v2_enabled(cfg) {
        return Err(err(403, "二代社交功能已停用，禁止调用 v2 工具"));
    }
    match mode_checked(context).map_err(SocialError::into_http) {
        Ok(crate::config::Mode::Mimic) => {}
        Ok(_) => return Err(err(403, "仅在 mimic 模式下开放此端点")),
        Err((status, message)) => return Err(err(status, message)),
    }
    if token.is_empty() {
        return Err(err(
            403,
            "处于二代仿真态调用该动作时，必须附带对应会话口令",
        ));
    }
    match token_ok(context, &key, &token).map_err(SocialError::into_http) {
        Ok(true) => {}
        Ok(false) => return Err(err(403, "agent token 无效")),
        Err((status, message)) => return Err(err(status, message)),
    }
    if !send_voice_tool_enabled(cfg) {
        return Err(err(403, "工具未启用：qq_send_voice"));
    }
    if !projection_session_allowed(cfg, &key) {
        return Err(err(403, "目标会话未被当前运行模式放行"));
    }
    match silent_blocks_send(context, cfg, &key).map_err(SocialError::into_http) {
        Ok(false) => {}
        Ok(true) => return Err(err(403, "当前处于静默状态，暂停对外发送")),
        Err((status, message)) => return Err(err(status, message)),
    }
    let Some((kind, id_s, id)) = parse_key(&key) else {
        return Err(err(
            400,
            "会话标识格式有误，群聊需写 group:<群ID>，单聊需写 private:<账号>",
        ));
    };
    if id <= 0 || !mimic_admitted(cfg, &key) {
        return Err(err(403, "目标会话未被当前运行模式放行"));
    }
    let storage_key = match canonical_key(&key) {
        Some(k) => k,
        None => return Err(err(400, format!("无效的会话 key：{key}"))),
    };
    Ok(AiVoiceAdmission {
        kind: kind.to_string(),
        id_s: id_s.to_string(),
        key,
        storage_key,
        token,
        vc,
    })
}

/// AI library voice send (`POST /api/socialV2/send-voice`).
pub(crate) fn ai_send_voice(
    context: &RuntimeContext,
    cfg: &Value,
    req: &AiSendVoiceRequest<'_>,
    delivery: &dyn VoiceDeliveryAdapter,
) -> (u16, Value) {
    let AiVoiceAdmission {
        key,
        storage_key,
        kind,
        id_s,
        token,
        vc,
    } = match admit_ai_voice(context, cfg, req.key, req.token) {
        Ok(admitted) => admitted,
        Err(reply) => return reply,
    };
    let lib = match open_library(context, &vc) {
        Ok(lib) => lib,
        Err((status, message)) => return err(status, message),
    };
    let file = match resolve_for_ai(&lib, context, req.voice) {
        Ok(path) => path,
        Err(message) => return err(400, message),
    };
    let scope = budget_scope(context, &key);
    let now = social_now_ms();
    if let Err(message) = voice::budget_check(&scope, now, vc.max_per_minute, vc.max_per_hour) {
        return err(500, message);
    }
    let ffprobe = voice::ffprobe_path();
    if req.dry_run {
        let probe = voice::inspect_audio(&file, vc.max_bytes as u64, vc.max_seconds, &ffprobe);
        if !probe.ok {
            return err(400, probe.error.clone().unwrap_or_default());
        }
        let external_file = match crate::subprocess::external_path(&file) {
            Ok(file) => file,
            Err(error) => return err(400, error),
        };
        return (
            200,
            json!({
                "ok": true,
                "dryRun": true,
                "key": key,
                "file": external_file,
                "detail": voice::describe_audio(&probe)
            }),
        );
    }
    let audio = audio_options(&vc, req.volume, req.normalize, req.loudness);
    if req.has_audio_overrides {
        if let Err(message) = voice::resolve_audio_processing(&audio) {
            return err(500, message);
        }
    }
    let epoch = token_epoch(&token);
    if let Err((status, error)) = delivery.check_mute(context, cfg, &storage_key, &token) {
        return err(status, error);
    }
    let args = SendArgs {
        key: &storage_key,
        kind: &kind,
        id_s: &id_s,
        file: &file,
        audio,
        guard_epoch: Some(&epoch),
        epoch: epoch.clone(),
        budget_scope: scope,
        budget_at: None,
    };
    let sent = match send_voice_core(context, cfg, &vc, &args, delivery) {
        Ok(sent) => sent,
        Err(failure) => return failure.reply(),
    };
    let label: String = req.label.chars().take(100).collect();
    let file_name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::safe_println!(
        "[voice] 会话 {key} 已顺利向对方递出语音条 {file_name} ({})，回执消息序号={}",
        sent.detail,
        sent.message_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "?".into())
    );
    if let Err((_, message)) = record_voice_sent(context, &storage_key, &epoch, &sent, &label) {
        return err(
            500,
            format!(
                "语音已送出（id={}），可本地聊天纪录写回受阻：{message}",
                sent.message_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "?".into())
            ),
        );
    }
    let readback = if req.readback {
        fetch_transcription(cfg, context, delivery, sent.message_id)
    } else {
        None
    };
    let want_verify = req.verify == Some(true) || (req.verify != Some(false) && vc.auto_readback);
    let verified =
        want_verify && verify_voice_message(cfg, context, delivery, sent.message_id).is_some();
    (
        200,
        json!({
            "ok": true,
            "key": key,
            "messageId": sent.message_id.map(Value::from).unwrap_or(Value::Null),
            "file": file_name,
            "detail": sent.detail,
            "audioProcessing": sent.audio_processing,
            "verified": verified,
            "readback": readback.map(Value::from).unwrap_or(Value::Null),
            "warnings": sent.info.warnings,
        }),
    )
}

fn tts_fallback_to_text(
    context: &RuntimeContext,
    cfg: &Value,
    admitted: &AiVoiceAdmission,
    canonical_text: &str,
    failure: TtsFailure,
    delivery: &dyn VoiceDeliveryAdapter,
) -> SayVoiceOutcome {
    crate::voice_tts::record_event(context, failure.outcome(), failure.log_reason());
    // Synthesis can outlive participation. A fallback is a new submission, so the
    // original token and current service grant must still authorize it.
    if let Err((status, message)) =
        reserved2_voice_guard(context, &admitted.storage_key, &token_epoch(&admitted.token))
    {
        return SayVoiceOutcome::err(status, message);
    }
    let req = TextFallbackRequest {
        storage_key: &admitted.storage_key,
        kind: &admitted.kind,
        id_s: &admitted.id_s,
        token: &admitted.token,
        canonical_text,
    };
    let (status, mut out) = delivery.send_fallback_text(context, cfg, &req);
    if status == 200 {
        out["ok"] = json!(true);
        out["fallback"] = json!("text");
        out["reason"] = json!(failure.symbol());
        out["key"] = json!(admitted.key);
        return SayVoiceOutcome::ok(out);
    }
    SayVoiceOutcome::from_http(status, out)
}

/// Local TTS synthesis + OneBot voice send + safe text fallback (`POST /api/socialV2/say-voice`
/// and in-process `Harness` `qq_say_voice`).
///
/// `Failure::Refused` (e.g. mute, red-line, auth) and `ItemState::Unknown` never fall back to
/// text or double-send.
pub(crate) fn say_voice(
    context: &RuntimeContext,
    cfg: &Value,
    req: &SayVoiceRequest<'_>,
    synthesizer: Option<&dyn Synthesizer>,
    delivery: &dyn VoiceDeliveryAdapter,
) -> SayVoiceOutcome {
    let admitted = match admit_ai_voice(context, cfg, req.key, req.token) {
        Ok(admitted) => admitted,
        Err((status, body)) => return SayVoiceOutcome::from_http(status, body),
    };
    if !crate::voice_tts::is_opted_in(context, cfg, &admitted.storage_key) {
        return SayVoiceOutcome::err(403, "当前会话未开启语音合成");
    }
    if let Err((status, error)) =
        delivery.check_mute(context, cfg, &admitted.storage_key, &admitted.token)
    {
        return SayVoiceOutcome::err(status, error);
    }
    let canonical_text = crate::outbound_message::normalize(req.text);
    if canonical_text.is_empty() {
        return SayVoiceOutcome::err(400, "发送内容不能为空");
    }
    let (ref_raw, prompt_text, prompt_lang) = match resolve_tts_emotion_params(cfg, req.emotion) {
        Ok(params) => params,
        Err((status, error)) => return SayVoiceOutcome::err(status, error),
    };
    if should_audit_key(context, cfg, &admitted.storage_key) {
        let secrets = crate::pipeline::outbound_secrets(context, cfg);
        if let Some(why) =
            crate::pipeline::configured_outbound_violation(cfg, &canonical_text, &secrets)
        {
            crate::safe_println!(
                "[voice-tts] 拦截语音合成发送 ({})：{why}",
                admitted.storage_key
            );
            return SayVoiceOutcome::err(403, "内容触及敏感词限制，已拦截该次发送");
        }
    }
    let scope = budget_scope(context, &admitted.key);
    let now = social_now_ms();
    if let Err(message) = voice::budget_check(
        &scope,
        now,
        admitted.vc.max_per_minute,
        admitted.vc.max_per_hour,
    ) {
        return SayVoiceOutcome::err(500, message);
    }

    let max_chars = VOICE_TTS_MAX_CHARS.integer(cfg) as usize;
    if canonical_text.chars().count() > max_chars {
        return tts_fallback_to_text(
            context,
            cfg,
            &admitted,
            &canonical_text,
            TtsFailure::TextTooLong,
            delivery,
        );
    }

    let lib = open_library(context, &admitted.vc).ok();
    let ref_audio_path = match resolve_tts_ref_audio(lib.as_ref(), context, &ref_raw) {
        Ok(path) => path,
        Err(failure) => {
            return tts_fallback_to_text(
                context,
                cfg,
                &admitted,
                &canonical_text,
                failure,
                delivery,
            );
        }
    };

    let client_storage;
    let synth: &dyn Synthesizer = match synthesizer {
        Some(custom) => custom,
        None => {
            let endpoint = VOICE_TTS_ENDPOINT.text(cfg).unwrap_or_default();
            let Some(client) =
                GptSoVitsClient::new(endpoint.trim(), admitted.vc.max_bytes as usize)
            else {
                return tts_fallback_to_text(
                    context,
                    cfg,
                    &admitted,
                    &canonical_text,
                    TtsFailure::NotConfigured,
                    delivery,
                );
            };
            client_storage = client;
            &client_storage
        }
    };

    let synth_req = SynthesizeRequest {
        text: canonical_text.clone(),
        text_lang: VOICE_TTS_TEXT_LANG
            .text(cfg)
            .unwrap_or_else(|| "auto".to_string()),
        ref_audio_path,
        prompt_text,
        prompt_lang,
    };
    let timeout_ms = VOICE_TTS_TIMEOUT_MS.integer(cfg) as u64;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let wav_bytes = match synth.synthesize(&synth_req, deadline) {
        Ok(bytes) => bytes,
        Err(failure) => {
            return tts_fallback_to_text(
                context,
                cfg,
                &admitted,
                &canonical_text,
                failure,
                delivery,
            );
        }
    };
    if wav_bytes.len() > admitted.vc.max_bytes as usize {
        return tts_fallback_to_text(
            context,
            cfg,
            &admitted,
            &canonical_text,
            TtsFailure::TooLarge,
            delivery,
        );
    }

    let temp_wav = match TempWav::create(context, &wav_bytes) {
        Ok(temp) => temp,
        Err(failure) => {
            return tts_fallback_to_text(
                context,
                cfg,
                &admitted,
                &canonical_text,
                failure,
                delivery,
            );
        }
    };
    let probe = voice::inspect_audio(
        temp_wav.path(),
        admitted.vc.max_bytes as u64,
        admitted.vc.max_seconds,
        &voice::ffprobe_path(),
    );
    if !probe.ok {
        let failure = if probe
            .size
            .is_some_and(|s| s > admitted.vc.max_bytes as u64)
        {
            TtsFailure::TooLarge
        } else if probe
            .duration
            .is_some_and(|d| d > admitted.vc.max_seconds)
        {
            TtsFailure::TooLong
        } else {
            TtsFailure::InvalidAudio
        };
        drop(temp_wav);
        return tts_fallback_to_text(
            context,
            cfg,
            &admitted,
            &canonical_text,
            failure,
            delivery,
        );
    }

    let epoch = token_epoch(&admitted.token);
    let audio = audio_options(&admitted.vc, None, false, None);
    let args = SendArgs {
        key: &admitted.storage_key,
        kind: &admitted.kind,
        id_s: &admitted.id_s,
        file: temp_wav.path(),
        audio,
        guard_epoch: Some(&epoch),
        epoch: epoch.clone(),
        budget_scope: scope,
        budget_at: None,
    };
    let send_result = send_voice_core(context, cfg, &admitted.vc, &args, delivery);
    drop(temp_wav);

    let sent = match send_result {
        Ok(sent) => sent,
        Err(Failure::Refused(message)) => {
            return SayVoiceOutcome::err(403, message);
        }
        Err(Failure::Cancelled(status, message)) => {
            return SayVoiceOutcome::err(status, message);
        }
        Err(Failure::Outcome {
            outcome: "unknown",
            message,
            batch_id,
        }) => {
            return SayVoiceOutcome {
                status: 500,
                body: json!({
                    "ok": false,
                    "error": message,
                    "outcome": "unknown",
                    "batchId": batch_id,
                    "verified": false
                }),
                delivery_unknown: true,
            };
        }
        Err(Failure::Plain(_)) | Err(Failure::Outcome { .. }) => {
            return tts_fallback_to_text(
                context,
                cfg,
                &admitted,
                &canonical_text,
                TtsFailure::SendFailed,
                delivery,
            );
        }
    };

    let label: String = crate::text_util::truncate_text(&format!("[语音] {canonical_text}"), 100);
    crate::safe_println!(
        "[voice-tts] 会话 {} 已顺利合成并递出语音条 ({})，回执消息序号={}",
        admitted.key,
        sent.detail,
        sent.message_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "?".into())
    );
    if let Err((_, message)) = record_voice_sent(context, &admitted.storage_key, &epoch, &sent, &label) {
        return SayVoiceOutcome {
            status: 500,
            body: json!({
                "ok": false,
                "error": format!(
                    "语音已送出（id={}），可本地聊天纪录写回受阻：{message}",
                    sent.message_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "?".into())
                ),
            }),
            delivery_unknown: true,
        };
    }
    crate::voice_tts::record_event(context, Outcome::Ok, "synthesized and sent");
    let readback = if req.readback {
        fetch_transcription(cfg, context, delivery, sent.message_id)
    } else {
        None
    };
    let want_verify =
        req.verify == Some(true) || (req.verify != Some(false) && admitted.vc.auto_readback);
    let verified =
        want_verify && verify_voice_message(cfg, context, delivery, sent.message_id).is_some();
    SayVoiceOutcome::ok(json!({
        "ok": true,
        "key": admitted.key,
        "messageId": sent.message_id.map(Value::from).unwrap_or(Value::Null),
        "detail": sent.detail,
        "audioProcessing": sent.audio_processing,
        "verified": verified,
        "readback": readback.map(Value::from).unwrap_or(Value::Null),
        "warnings": sent.info.warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onebot::{MemoryOneBot, MemoryReply};
    use crate::runtime::tests::{runtime_fixture, FixtureRoot};
    use std::sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    };

    fn fixture_runtime(label: &str, token: &str) -> (FixtureRoot, RuntimeContext) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "her-voice-delivery-{label}-{}-{sequence}-{stamp}",
            std::process::id()
        ));
        let config = json!({
            "consoleToken": token,
            "ownerQQ": 7001,
            "allow": { "groups": [], "private": ["7001"] },
        });
        let dependencies = json!({
            "model": "http://127.0.0.1:49102",
            "onebot": "http://127.0.0.1:49103"
        });
        let root = runtime_fixture(root, &config, &dependencies);
        let context = RuntimeContext::from_root(&root.0).expect("fixture runtime must validate");
        (root, context)
    }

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

    struct MemoryVoiceDelivery {
        bot: Arc<MemoryOneBot>,
    }

    impl MemoryVoiceDelivery {
        fn new(bot: Arc<MemoryOneBot>) -> Self {
            Self { bot }
        }
    }

    impl VoiceDeliveryAdapter for MemoryVoiceDelivery {
        fn onebot(&self, _context: &RuntimeContext, _cfg: &Value) -> Result<OneBot, String> {
            Ok(OneBot::in_memory(self.bot.clone()))
        }

        fn check_mute(
            &self,
            context: &RuntimeContext,
            cfg: &Value,
            key: &str,
            _token: &str,
        ) -> Result<(), (u16, String)> {
            if let Some(mute) = crate::group_mute::active(context, key) {
                return Err((403, mute.refusal_text(now_ms(), cfg)));
            }
            Ok(())
        }

        fn send_fallback_text(
            &self,
            context: &RuntimeContext,
            cfg: &Value,
            req: &TextFallbackRequest<'_>,
        ) -> (u16, Value) {
            if let Some(mute) = crate::group_mute::active(context, req.storage_key) {
                return (403, json!({"ok": false, "error": mute.refusal_text(now_ms(), cfg)}));
            }
            let ob = OneBot::in_memory(self.bot.clone());
            let target = if req.kind == "private" {
                Target::Private(req.id_s.parse().unwrap_or(0))
            } else {
                Target::Group(req.id_s.parse().unwrap_or(0))
            };
            let fields = json!({
                "kind": "text",
                "key": req.storage_key,
                "epoch": token_epoch(req.token),
                "purpose": "reply",
                "messages": [req.canonical_text],
                "delays": []
            });
            let recorded = match Recorded::begin(context, social_now_ms, social_now_ms(), fields) {
                Ok(r) => r,
                Err(BeginError::Muted(text)) => return (403, json!({"ok": false, "error": text})),
                Err(_) => return (500, json!({"ok": false, "error": "fallback intent failed"})),
            };
            let attempt_ms = match recorded.attempt(0, None) {
                Ok(at) => at,
                Err(_) => return (500, json!({"ok": false, "error": "fallback attempt failed"})),
            };
            let history = History {
                ob: &ob,
                kind: req.kind,
                id_s: req.id_s,
            };
            let outcome = ob.send_one_outcome(&target, req.canonical_text, None, None);
            let settled =
                recorded.settle(0, attempt_ms, outcome, &history, Proof::Text(req.canonical_text), &[]);
            match settled.state {
                ItemState::Confirmed { message_id, .. } => {
                    (200, json!({ "ok": true, "messageId": message_id }))
                }
                ItemState::NotCommitted => (
                    500,
                    json!({ "ok": false, "error": settled.error.unwrap_or_default() }),
                ),
                _ => (
                    500,
                    json!({ "ok": false, "error": "unknown", "unknown": [0] }),
                ),
            }
        }
    }

    struct FakeSynth {
        calls: AtomicUsize,
        result: Result<Vec<u8>, TtsFailure>,
    }

    impl FakeSynth {
        fn ok(bytes: Vec<u8>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                result: Ok(bytes),
            }
        }
        fn err(failure: TtsFailure) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                result: Err(failure),
            }
        }
        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl Synthesizer for FakeSynth {
        fn synthesize(
            &self,
            _req: &SynthesizeRequest,
            _deadline: Instant,
        ) -> Result<Vec<u8>, TtsFailure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }
    }

    fn setup_say_voice_fixture(
        label: &str,
        token: &str,
        conv_tts: Option<bool>,
        global_tts: bool,
    ) -> (crate::runtime::tests::FixtureRoot, RuntimeContext, Value) {
        let (root, _) = fixture_runtime(label, "fixture-console-token");
        let mut cfg: Value =
            serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap())
                .unwrap();
        cfg["allow"] = json!({ "groups": ["9100"], "private": ["7001"] });
        cfg["snowluma"] = json!({ "httpUrl": "http://127.0.0.1:43199", "accessToken": "fixture-onebot-token" });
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
                    "endpoint": "http://127.0.0.1:9880",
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
        crate::settings::apply_conversation(
            context,
            key,
            crate::settings::CONVERSATION_VOICE_TTS.key,
            &value,
            "administrator",
            "test",
        )
        .unwrap();
    }

    fn set_setting(context: &RuntimeContext, key: &str, value: Value) -> Value {
        crate::settings::apply(context, key, &value, "administrator", "test").unwrap();
        context.load_config().unwrap()
    }

    fn say_req<'a>(key: &'a str, token: &'a str, text: &'a str) -> SayVoiceRequest<'a> {
        SayVoiceRequest {
            key,
            token,
            text,
            emotion: None,
            verify: Some(false),
            readback: false,
        }
    }

    #[test]
    fn service_loss_final_mimic_entry_blocks_agent_voice_listing_and_preserves_operator_access() {
        let key = "private:7001";
        let token = "fixture-voice-list-agent";
        let (root, context, _) = setup_say_voice_fixture("withdraw-voice-list", token, None, false);
        let path = root.0.join("config/config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["allowAllWhenEmpty"] = json!(true);
        std::fs::write(&path, config.to_string()).unwrap();
        let before = context.load_config().unwrap();
        let agent = ListVoicesRequest { key, agent_token: token, probe: false };
        let operator = ListVoicesRequest { key, agent_token: "", probe: false };
        assert!(list_voices(&context, &before, &agent).is_ok());
        crate::settings::apply(&context, "allow.private", &json!([]), "administrator", "console").unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let after = reopened.load_config().unwrap();
        assert_eq!(after.pointer("/rollout/rustGroups"), before.pointer("/rollout/rustGroups"));
        assert!(!crate::social_state::inbound_admitted(&after, key));
        assert!(crate::social_state::session_allowed(&after, key));
        assert!(token_ok(&reopened, key, token).unwrap());
        assert!(list_voices(&reopened, &after, &operator).is_ok());
        assert!(matches!(list_voices(&reopened, &after, &agent), Err((403, _))));
    }

    #[test]
    fn service_loss_replay_voice_pre_attempt_cancellation_never_records_a_technical_failure() {
        struct Withdraw<'a>(&'a RuntimeContext, bool);
        impl Synthesizer for Withdraw<'_> {
            fn synthesize(&self, _: &SynthesizeRequest, _: Instant) -> Result<Vec<u8>, TtsFailure> {
                if self.1 {
                    crate::conversation_state::update_raw(self.0, |doc| {
                        doc["paused"] = json!(true);
                        Ok(())
                    }).unwrap();
                } else {
                    crate::social_state::ensure_or_rotate(self.0, "group:9100", true).unwrap();
                }
                Ok(pcm_wav(1))
            }
        }
        for paused in [false, true] {
            let token = "fixture-before-voice";
            let (root, context, cfg) = setup_say_voice_fixture("pre-attempt-voice", token, Some(true), false);
            let peer = MemoryOneBot::new();
            let outcome = say_voice(
                &context, &cfg, &say_req("group:9100", token, "pending"),
                Some(&Withdraw(&context, paused)), &MemoryVoiceDelivery::new(peer.clone()),
            );
            assert_eq!(outcome.status, 409);
            assert!(!outcome.delivery_unknown);
            assert!(peer.calls().is_empty());
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert!(crate::send_outbox::read_records(&reopened).unwrap().is_empty());
            let log = crate::recovery_log::page(&reopened, &crate::run_record::Query::default()).unwrap();
            assert!(!log.records.iter().any(|record| record.event == "voice-tts"),
                "a permission cancellation was recorded as a technical failure, paused={paused}");
        }
    }

    #[test]
    fn service_loss_transport_stops_synthesized_voice_during_the_attempt_without_fallback() {
        use crate::recorded_send::service_fixture;
        let key = "group:9100";
        let token = "fixture-voice-attempt";
        let (root, context, _) = setup_say_voice_fixture("withdraw-at-send", token, Some(true), false);
        let cfg = set_setting(&context, "rollout.rustGroups", json!([key]));
        let peer = MemoryOneBot::new();
        let delivery = MemoryVoiceDelivery::new(peer.clone());
        let outcome = service_fixture::withdraw_during_attempt(&context, 0, || {
            let synth = FakeSynth::ok(pcm_wav(1));
            say_voice(&context, &cfg, &say_req(key, token, "pending"), Some(&synth), &delivery)
        });
        assert_eq!(peer.count("send_group_msg"), 0, "withdrawn voice or fallback reached the gateway");
        assert_eq!(outcome.status, 403);
        assert!(!outcome.delivery_unknown);
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let rows = crate::send_outbox::read_records(&reopened).unwrap();
        assert_eq!(rows[0]["kind"], "voice");
        assert_eq!(rows.iter().map(|row| row["k"].as_str().unwrap()).collect::<Vec<_>>(),
            ["intent", "attempt", "cancelled"]);
    }

    #[test]
    fn service_loss_during_synthesis_stops_voice_and_text_without_rewriting_receipts() {
        struct Withdraw<'a>(&'a RuntimeContext, bool);
        impl Synthesizer for Withdraw<'_> {
            fn synthesize(&self, _: &SynthesizeRequest, _: Instant) -> Result<Vec<u8>, TtsFailure> {
                crate::settings::reset(self.0, "rollout.rustGroups", "administrator").unwrap();
                if self.1 { Ok(pcm_wav(1)) } else { Err(TtsFailure::Refused) }
            }
        }

        for successful_synthesis in [false, true] {
            let key = "private:7001";
            let token = "fixture-service-voice";
            let (root, context, _) = setup_say_voice_fixture("withdraw-during-voice", token, Some(true), false);
            let cfg = set_setting(&context, "rollout.rustGroups", json!([key]));
            let bot = MemoryOneBot::new();
            bot.push_reply("send_private_msg", MemoryReply::Ok(json!({"message_id":101})));
            bot.push_reply("send_private_msg", MemoryReply::Unknown("receipt lost".into()));
            bot.set_default_reply("get_friend_msg_history", MemoryReply::Ok(json!({"messages":[]})));
            let delivery = MemoryVoiceDelivery::new(bot.clone());
            let fallback = FakeSynth::err(TtsFailure::Refused);
            let say = |text, synth: &dyn Synthesizer| {
                say_voice(&context, &cfg, &say_req(key, token, text), Some(synth), &delivery)
            };
            assert_eq!(say("confirmed", &fallback).status, 200);
            assert!(say("uncertain", &fallback).delivery_unknown);
            let earlier = crate::send_outbox::read_records(&context).unwrap();
            assert!(earlier.iter().any(|row| row["k"] == "confirmed"));
            assert!(earlier.iter().any(|row| row["k"] == "unknown"));
            assert_eq!(bot.count("send_private_msg"), 2);

            let rejected = say("withdrawn", &Withdraw(&context, successful_synthesis));
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let after = reopened.load_config().unwrap();
            assert_eq!(after["rollout"]["rustGroups"], json!([]));
            assert_eq!(crate::social_state::token(&reopened, key).unwrap().as_deref(), Some(token));
            assert_eq!(bot.count("send_private_msg"), 2, "revoked voice or text was submitted");
            assert_eq!(rejected.status, 403);
            assert!(!rejected.delivery_unknown);
            let next = say_voice(&reopened, &after, &say_req(key, token, "new"), Some(&fallback), &delivery);
            assert_eq!(next.status, 403);
            assert_eq!(fallback.call_count(), 2);
            assert_eq!(bot.count("send_private_msg"), 2);
            assert!(crate::send_outbox::read_records(&reopened).unwrap() == earlier);
        }
    }

    #[test]
    fn say_voice_rejects_guards_opt_in_mute_budget_and_secrets_without_fallback() {
        let bot = MemoryOneBot::new();
        bot.push_reply(
            "send_group_msg",
            MemoryReply::Envelope(json!({
                "status": "failed",
                "retcode": 100,
                "message": "sendMsg failed: result=120",
                "wording": "muted"
            })),
        );
        let delivery = MemoryVoiceDelivery::new(bot.clone());
        let token = "fixture-say-voice-guard-agent";
        let (root, context, mut cfg) =
            setup_say_voice_fixture("vd-say-voice-guards", token, Some(true), false);
        let synth = FakeSynth::ok(pcm_wav(1));

        // Wrong mode -> 403
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"closed-agent"}"#).unwrap();
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        assert!(!out.delivery_unknown);
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"reserved2"}"#).unwrap();

        // Wrong token -> 403
        let out = say_voice(&context, &cfg, &say_req("private:7001", "wrong-token", "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);

        // Outbound secret leak -> 403, never synthesizes, never sends text
        let secret_text = format!("leak {token}");
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, &secret_text), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        assert_eq!(synth.call_count(), 0);

        // Per-conversation false overrides global true -> 403
        cfg = set_setting(&context, crate::settings::VOICE_TTS_ENABLED.key, json!(true));
        set_conv_tts(&context, "private:7001", json!(false));
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);

        // Silent mode blocks non-owner group -> 403
        set_conv_tts(&context, "private:7001", json!(true));
        crate::social_state::write_role_state(&context, None, "silent").unwrap();
        let out = say_voice(&context, &cfg, &say_req("group:9100", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        crate::social_state::write_role_state(&context, None, "active").unwrap();

        // Active group mute -> 403, zero fallback, zero OneBot calls
        crate::group_mute::record(
            &context,
            &cfg,
            "group:9100",
            crate::group_mute::Change::Banned(now_ms() + 60_000),
            None,
        );
        let out = say_voice(&context, &cfg, &say_req("group:9100", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        crate::group_mute::record(&context, &cfg, "group:9100", crate::group_mute::Change::Lifted, None);

        // sendVoice disabled -> 403
        let cfg3 = set_setting(&context, "socialV2.tools.sendVoice", json!(false));
        let out = say_voice(&context, &cfg3, &say_req("private:7001", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        set_setting(&context, "socialV2.tools.sendVoice", json!(true));

        // voice.enabled false -> 403
        let cfg4 = set_setting(&context, crate::settings::VOICE_ENABLED.key, json!(false));
        let out = say_voice(&context, &cfg4, &say_req("private:7001", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        set_setting(&context, crate::settings::VOICE_ENABLED.key, json!(true));

        // Voice rate budget exhausted -> 500, no synth, no text fallback, not delivery_unknown
        let scope = budget_scope(&context, "private:7001");
        voice::budget_commit(&scope, social_now_ms());
        let cfg5 = set_setting(&context, crate::settings::VOICE_MAX_MINUTE.key, json!(1));
        let out = say_voice(&context, &cfg5, &say_req("private:7001", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 500);
        assert!(!out.delivery_unknown);
        assert_eq!(synth.call_count(), 0);
        assert_eq!(bot.count("send_group_msg"), 0);

        // Gateway mute refusal (result=120) -> 403 Failure::Refused, NEVER falls back to text
        let out = say_voice(&context, &cfg5, &say_req("group:9100", token, "hello"), Some(&synth), &delivery);
        assert_eq!(out.status, 403);
        assert!(!out.delivery_unknown);
        assert_eq!(bot.count("send_group_msg"), 1);
    }

    #[test]
    fn say_voice_fallbacks_and_unknown_do_not_double_send() {
        let bot = MemoryOneBot::new();
        bot.set_default_reply(
            "get_friend_msg_history",
            MemoryReply::Ok(json!({ "messages": [] })),
        );
        // H1: NotCommitted -> fallback text succeeds (H2); I: Unknown -> NO fallback!
        for _ in 0..7 {
            bot.push_reply("send_private_msg", MemoryReply::Ok(json!({ "message_id": 101 })));
        }
        bot.push_reply(
            "send_private_msg",
            MemoryReply::Envelope(json!({ "status": "failed", "retcode": 1404, "wording": "fixture fail" })),
        );
        bot.push_reply("send_private_msg", MemoryReply::Ok(json!({ "message_id": 108 })));
        bot.push_reply(
            "send_private_msg",
            MemoryReply::Unknown("dropped connection".to_string()),
        );

        let delivery = MemoryVoiceDelivery::new(bot.clone());
        let token = "fixture-say-voice-fb-agent";
        let (root, context, mut cfg) =
            setup_say_voice_fixture("vd-say-voice-fb", token, Some(true), false);

        // A: text_too_long (> maxChars=20)
        let synth_ok = FakeSynth::ok(pcm_wav(1));
        let long_text = "一二三四五六七八九十十一十二十三十四十五十六十七十八十九二十一";
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, long_text), Some(&synth_ok), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "text_too_long");
        assert_eq!(synth_ok.call_count(), 0);

        // B: refAudioPath traversal
        let cfg_b = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("../outside.wav"));
        let out = say_voice(&context, &cfg_b, &say_req("private:7001", token, "短句B"), Some(&synth_ok), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "ref_audio_invalid");

        // C: refAudioPath missing
        let cfg_c = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("missing.wav"));
        let out = say_voice(&context, &cfg_c, &say_req("private:7001", token, "短句C"), Some(&synth_ok), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "ref_audio_missing");

        cfg = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("ref.wav"));

        // D: Synthesizer failure
        let synth_err = FakeSynth::err(TtsFailure::Refused);
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, "短句D"), Some(&synth_err), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "refused");

        // E: Synthesizer output exceeds maxBytes (65_536)
        let synth_big = FakeSynth::ok(pcm_wav(5));
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, "短句E"), Some(&synth_big), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "too_large");

        // F: Invalid audio bytes
        let synth_bad = FakeSynth::ok(b"not-a-valid-wav".to_vec());
        let out = say_voice(&context, &cfg, &say_req("private:7001", token, "短句F"), Some(&synth_bad), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "invalid_audio");

        // G: Too long (> maxSeconds=2)
        let cfg_g = set_setting(&context, crate::settings::VOICE_MAX_BYTES.key, json!(500_000));
        let synth_long = FakeSynth::ok(pcm_wav(8));
        let out = say_voice(&context, &cfg_g, &say_req("private:7001", token, "短句G"), Some(&synth_long), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "too_long");

        // H: OneBot NotCommitted -> fallback text succeeds
        let out = say_voice(&context, &cfg_g, &say_req("private:7001", token, "短句H"), Some(&synth_ok), &delivery);
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "send_failed");

        // I: OneBot Unknown -> 500, delivery_unknown=true, NEVER fallback text
        let count_before = bot.calls().len();
        let out = say_voice(&context, &cfg_g, &say_req("private:7001", token, "短句I"), Some(&synth_ok), &delivery);
        assert_eq!(out.status, 500, "{}", out.body);
        assert!(out.delivery_unknown);
        assert_eq!(out.body["outcome"], "unknown");
        let after: Vec<_> = bot.calls().into_iter().skip(count_before).collect();
        assert!(
            !after.iter().any(|c| {
                c.params["message"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s["type"] == "text"))
            }),
            "unknown delivery must never double-send text: {after:?}"
        );

        let tts_tmp = root.0.join("data/voice/tts-tmp");
        let leftovers: Vec<_> = std::fs::read_dir(&tts_tmp)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        assert!(leftovers.is_empty(), "tts-tmp must be clean: {leftovers:?}");
    }

    #[test]
    fn say_voice_uses_resources_or_falls_back_to_text_when_voice_dir_is_unavailable() {
        let bot = MemoryOneBot::new();
        let delivery = MemoryVoiceDelivery::new(bot);
        let token = "fixture-say-voice-bad-dir-agent";
        let (root, context, _cfg) =
            setup_say_voice_fixture("vd-say-voice-bad-dir", token, Some(true), false);

        std::fs::remove_dir_all(root.0.join("resources/voices")).unwrap();
        std::fs::write(root.0.join("resources/voices"), b"not-a-directory").unwrap();

        std::fs::write(root.0.join("resources/direct-ref.wav"), pcm_wav(1)).unwrap();
        let cfg_direct = set_setting(
            &context,
            crate::settings::VOICE_TTS_REF_AUDIO.key,
            json!("direct-ref.wav"),
        );
        let synth_ok = FakeSynth::ok(pcm_wav(1));
        let out = say_voice(
            &context,
            &cfg_direct,
            &say_req("private:7001", token, "短句A"),
            Some(&synth_ok),
            &delivery,
        );
        assert_eq!(out.status, 200, "{}", out.body);
        assert!(out.body.get("fallback").is_none(), "{}", out.body);

        let cfg_missing = set_setting(
            &context,
            crate::settings::VOICE_TTS_REF_AUDIO.key,
            json!("missing-ref.wav"),
        );
        let out = say_voice(
            &context,
            &cfg_missing,
            &say_req("private:7001", token, "短句B"),
            Some(&synth_ok),
            &delivery,
        );
        assert_eq!(out.status, 200, "{}", out.body);
        assert_eq!(out.body["fallback"], "text");
        assert_eq!(out.body["reason"], "ref_audio_missing");
    }

    #[test]
    fn send_voice_and_list_voices_work_through_adapters() {
        let bot = MemoryOneBot::new();
        let delivery = MemoryVoiceDelivery::new(bot.clone());
        let token = "fixture-send-voice-agent";
        let (root, context, cfg) =
            setup_say_voice_fixture("vd-send-voice", token, Some(true), true);
        std::fs::write(root.0.join("resources/voices/clip.wav"), pcm_wav(1)).unwrap();

        let listed_ai = list_voices(
            &context,
            &cfg,
            &ListVoicesRequest {
                key: "private:7001",
                agent_token: token,
                probe: false,
            },
        )
        .unwrap();
        assert!(listed_ai.get("dir").is_none());
        assert_eq!(listed_ai["count"], 2);

        let listed_op = list_voices(
            &context,
            &cfg,
            &ListVoicesRequest {
                key: "",
                agent_token: "",
                probe: false,
            },
        )
        .unwrap();
        assert!(listed_op.get("dir").is_some());

        let (status, ai_body) = ai_send_voice(
            &context,
            &cfg,
            &AiSendVoiceRequest {
                key: "private:7001",
                token,
                voice: "clip",
                label: "greeting",
                volume: None,
                has_audio_overrides: false,
                normalize: false,
                loudness: None,
                dry_run: false,
                verify: Some(false),
                readback: false,
            },
            &delivery,
        );
        assert_eq!(status, 200, "{ai_body}");
        assert_eq!(ai_body["file"], "clip.wav");

        let (status, op_body) = operator_send_voice(
            &context,
            &cfg,
            &OperatorSendVoiceRequest {
                key: "group:9100",
                file: "clip.wav",
                volume: None,
                normalize: false,
                loudness: None,
                dry_run: false,
                verify: false,
                readback: false,
            },
            &delivery,
        );
        assert_eq!(status, 200, "{op_body}");
        assert_eq!(bot.count("send_private_msg"), 1);
        assert_eq!(bot.count("send_group_msg"), 1);
    }

    #[test]
    fn s4_m1_say_voice_and_send_voice_core_block_raw_secrets() {
        let bot = MemoryOneBot::new();
        let delivery = MemoryVoiceDelivery::new(bot);
        let token = "fixture-say-voice-s4m1-agent";
        let (root, context, _cfg) =
            setup_say_voice_fixture("vd-s4-m1-secrets", token, Some(true), false);
        let model_val = "fixture-voice-val-999";
        let cfg = set_setting(&context, crate::settings::HARNESS_API_KEY.key, json!(model_val));
        let console_secret = "fixture-console-token";
        let onebot_secret = "fixture-onebot-token";
        let synth_ok = FakeSynth::ok(pcm_wav(1));

        for secret in [console_secret, onebot_secret, model_val, token] {
            let out = say_voice(
                &context,
                &cfg,
                &say_req("private:7001", token, &format!("不要说出 {secret}")),
                Some(&synth_ok),
                &delivery,
            );
            assert_eq!(
                out.status, 403,
                "say_voice must block raw secret literal ({secret}): {}",
                out.body
            );
        }

        let secret_wav = root.0.join(format!("resources/voices/{console_secret}.wav"));
        std::fs::write(&secret_wav, pcm_wav(1)).unwrap();
        let (status, body) = ai_send_voice(
            &context,
            &cfg,
            &AiSendVoiceRequest {
                key: "private:7001",
                token,
                voice: console_secret,
                label: "greeting",
                volume: None,
                has_audio_overrides: false,
                normalize: false,
                loudness: None,
                dry_run: false,
                verify: Some(false),
                readback: false,
            },
            &delivery,
        );
        assert_ne!(status, 200, "send_voice_core must block secret filename: {body}");
        assert!(
            body["error"].as_str().unwrap_or("").contains("敏感"),
            "send_voice_core must fail on outbound secret audit: {body}"
        );
    }

    #[test]
    fn wave_d_voice_tags_reply_purpose_and_records_engagement_when_verbatim_none() {
        let token = "fixture-wave-d-voice-token";
        let (root, context) = fixture_runtime("wave-d-voice", token);
        let cfg = context.load_config().unwrap();
        let key = "private:7001";
        let epoch = crate::send_outbox::token_epoch(token);
        crate::conversation_state::ConversationState::for_runtime(&context)
            .update_document(|doc| {
                let mut conv = crate::conversation_state::Conversation::new_default(&context);
                conv.set_token(token);
                doc.set_conversation(key, conv);
                Ok(())
            })
            .unwrap();

        let wav_path = root.0.join("resources/voices/sample.wav");
        std::fs::create_dir_all(wav_path.parent().unwrap()).unwrap();
        std::fs::write(&wav_path, pcm_wav(1)).unwrap();
        let bot = MemoryOneBot::new();
        bot.set_default_reply("send_private_msg", MemoryReply::Ok(json!({"message_id": 555})));
        let delivery = MemoryVoiceDelivery::new(bot);
        let vc = voice_cfg(&cfg);
        let args = SendArgs {
            key,
            kind: "private",
            id_s: "7001",
            file: &wav_path,
            audio: audio_options(&vc, None, false, None),
            guard_epoch: None,
            epoch: epoch.clone(),
            budget_scope: budget_scope(&context, key),
            budget_at: None,
        };
        let (msg_id, batch_id) =
            send_processed(&context, &cfg, &args, &wav_path, "sample.wav", &delivery)
                .ok()
                .expect("send_processed succeeds");

        let records = crate::send_outbox::read_records(&context).unwrap();
        let intent = records
            .iter()
            .find(|r| r["batch"] == batch_id && r["k"] == "intent")
            .unwrap();
        assert_eq!(intent["purpose"], "reply");

        // Passing an unknown batch simulates verbatim::reply returning Ok(None);
        // engagement must still record on the conversation.
        let altered_sent = Sent {
            batch_id: "nonexistent-batch-id".to_string(),
            message_id: msg_id,
            info: voice::Inspect {
                ok: true,
                size: None,
                duration: Some(1.0),
                codec: "pcm_s16le".into(),
                sample_rate: 16000.0,
                channels: 1.0,
                warnings: vec![],
                error: None,
            },
            detail: "1.0s".into(),
            audio_processing: String::new(),
            volume: 1.0,
            loudness: None,
            audio_mode: "",
        };
        record_voice_sent(&context, key, &epoch, &altered_sent, "语音回复").unwrap();
        let conv = crate::conversation_state::ConversationState::for_runtime(&context)
            .read(key)
            .unwrap()
            .unwrap()
            .to_value();
        assert!(conv["lastAiReplyAt"].as_i64().is_some_and(|t| t > 0));
        assert!(conv["lastActionAt"].as_i64().is_some_and(|t| t > 0));
    }
}
