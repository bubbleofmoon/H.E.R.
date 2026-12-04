//! Voice surface of the console (ticket 21): library listing, agent/operator playback routes,
//! and prompt summary.
//!
//! This module is a child of `console.rs` (`#[path]`) and uses that file's private helpers.
//!
//! Sends go through the durable send outbox like every other send (`send_outbox.rs`): an intent
//! (`kind: "voice"`) and an attempt are recorded before the OneBot request, and the outcome after
//! it. A lost or unparsable reply is `unknown`: the history is searched for the delivered voice,
//! and without evidence the item stays unknown and is never sent again by this bridge.

use super::*;
use crate::settings::{
    VOICE_AUTO_READBACK, VOICE_ENABLED, VOICE_MAX_BYTES, VOICE_MAX_HOUR, VOICE_MAX_MINUTE, VOICE_MAX_SECONDS,
    VOICE_TTS_ENDPOINT, VOICE_TTS_MAX_CHARS, VOICE_TTS_PROMPT_LANG, VOICE_TTS_PROMPT_TEXT,
    VOICE_TTS_REF_AUDIO, VOICE_TTS_TEXT_LANG, VOICE_TTS_TIMEOUT_MS,
};
use crate::voice::{self, AudioOptions, Loudness};
use crate::voice_tts::{GptSoVitsClient, SynthesizeRequest, Synthesizer, TempWav, TtsFailure};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const OPERATOR_SCOPE: &str = "operator:cli";
const NOT_FROM_LIBRARY: &str = "此处谢绝远端网址或编码串输入，仅受理本地语音曲库里的文件名";

// ----- configuration ---------------------------------------------------------------------------------------

/// Effective voice controls and the local audio processing configuration.
pub(super) struct VoiceCfg {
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

/// The legacy social page caps old file values and duration values posted through that page.
pub(super) fn clamp_config_max_seconds(social: &mut Value) {
    if social.pointer("/voice/maxSeconds").is_some() {
        let cfg = json!({"socialV2": &*social});
        warn_configured_voice_duration(&cfg);
        social["voice"]["maxSeconds"] = VOICE_MAX_SECONDS.read(&cfg);
    }
}

pub(super) fn voice_cfg(cfg: &Value) -> VoiceCfg {
    let section = cfg.pointer("/socialV2/voice").filter(|v| v.is_object());
    let get = |name: &str| section.and_then(|s| s.get(name));
    let volume = agent::js_number(get("defaultVolume"));
    let default_volume = if volume > 0.0 { volume } else { 1.0 };
    let default_volume_text = match get("defaultVolume") {
        Some(v) if default_volume != 1.0 || !v.is_null() => social_policy_js_string(v),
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
        .or_else(|| get("ffmpegPath").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string));
    VoiceCfg {
        enabled: VOICE_ENABLED.switch(cfg),
        dir_rel: match get("dir") {
            None | Some(Value::Null) => "audio".to_string(),
            Some(v) => social_policy_js_string(v),
        },
        max_seconds: VOICE_MAX_SECONDS.read(cfg).as_f64().expect("voice duration is a number"),
        max_bytes: VOICE_MAX_BYTES.integer(cfg) as f64,
        max_per_minute: VOICE_MAX_MINUTE.read(cfg).as_f64().expect("voice minute quota is a number"),
        max_per_hour: VOICE_MAX_HOUR.read(cfg).as_f64().expect("voice hour quota is a number"),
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
pub(super) fn apply_config_defaults(social: &mut Value) {
    let Some(map) = social.as_object_mut() else { return };
    let mut voice = json!({
        "enabled": null, "dir": "audio", "maxSeconds": null,
        "maxBytes": null, "maxPerMinute": null, "maxPerHour": null,
        "allowAbsolutePath": false, "defaultVolume": 1, "loudness": "normal", "ffmpegPath": "", "autoReadback": null
    });
    if let (Some(defaults), Some(file)) = (voice.as_object_mut(), map.get("voice").and_then(Value::as_object)) {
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

/// The global sendVoice tool switch.
pub(super) fn send_voice_tool_enabled(cfg: &Value) -> bool {
    tool_enabled(cfg, "sendVoice")
}

fn loudness_arg(value: &Value) -> Loudness {
    match value {
        Value::Number(n) => Loudness::Number(n.as_f64().unwrap_or(f64::NAN)),
        other => Loudness::Name(social_policy_js_string(other)),
    }
}

/// Audio options from request members: `body.x ?? config default`.
fn audio_options(vc: &VoiceCfg, volume: Option<&Value>, normalize: bool, loudness: Option<&Value>) -> AudioOptions {
    let volume_value = volume.filter(|v| !v.is_null());
    AudioOptions {
        volume: volume_value.map(|v| agent::js_number(Some(v))).unwrap_or(vc.default_volume),
        volume_text: volume_value.map(social_policy_js_string).unwrap_or_else(|| vc.default_volume_text.clone()),
        normalize,
        loudness: loudness_arg(loudness.filter(|v| !v.is_null()).unwrap_or(&vc.loudness)),
    }
}

// ----- the library -----------------------------------------------------------------------------------------

struct Library {
    root: PathBuf,
    dir_rel: String,
    cwd: PathBuf,
}

/// True when `dir_rel` names a directory that simply does not exist below the resources root (every
/// existing component is a real directory). A traversal, a link or a non-directory is not "missing".
fn library_dir_missing(resources: &Path, dir_rel: &str) -> bool {
    let mut candidate = resources.to_path_buf();
    for component in Path::new(dir_rel).components() {
        let std::path::Component::Normal(part) = component else { return false };
        candidate.push(part);
        match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() && !crate::guarded_file::is_link(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

/// The library of the selected configuration. A missing directory is an empty library (JS
/// `listAudioFiles` swallows `readdir` errors) instead of a failure, so the operator route still sends
/// any file by path; a directory that escapes the resources area or is a link stays refused. Every
/// file still passes the contained resolver before it is read.
fn open_library(context: &RuntimeContext, vc: &VoiceCfg) -> Result<Library, (u16, String)> {
    // The analogue of the JS `ROOT`: relative operator paths resolve against it.
    let cwd = context
        .resolve_path(RuntimeArea::Resources, "", PathIntent::ReadDirectory)
        .unwrap_or_else(|_| context.resources_dir().to_path_buf());
    let root = match context.resolve_path(RuntimeArea::Resources, &vc.dir_rel, PathIntent::ReadDirectory) {
        Ok(root) => root,
        Err(_) if library_dir_missing(&cwd, &vc.dir_rel) => cwd.join(&vc.dir_rel),
        Err(_) => return Err((503, "selected voice directory is unavailable".to_string())),
    };
    Ok(Library { root: voice::normalize_lexically(&root), dir_rel: vc.dir_rel.clone(), cwd })
}

impl Library {
    /// `(relative name, size)` of every audio file, in library order.
    fn files(&self, context: &RuntimeContext) -> Vec<(String, u64)> {
        list_audio_files_for_runtime(context, &self.dir_rel)
    }

    /// A library file by its listed name; in a selected runtime the path is resolved again through
    /// the contained resolver (links and escapes fail closed).
    fn file(&self, context: &RuntimeContext, name: &str) -> Option<PathBuf> {
        let full = if self.dir_rel.is_empty() { name.to_string() } else { format!("{}/{name}", self.dir_rel.trim_end_matches('/')) };
        context.resolve_path(RuntimeArea::Resources, &full, PathIntent::ReadFile).ok()
    }

    /// Existing regular file for a library-relative reference (`safeJoinLibrary` plus the checks the
    /// AI resolver applies to the result).
    fn join_existing(&self, context: &RuntimeContext, relative: &str) -> Option<PathBuf> {
        let joined = voice::safe_join_library(&self.root, relative)?;
        if !joined.is_file() {
            return None;
        }
        let real_root = std::fs::canonicalize(&self.root).ok()?;
        let rel = joined.strip_prefix(&real_root).ok()?.to_string_lossy().replace('\\', "/");
        self.file(context, &rel)?;
        Some(joined)
    }

    /// `voicePathInsideLibrary`: an absolute path is accepted only when it lies inside the library.
    fn confine(&self, context: &RuntimeContext, absolute: &Path) -> Option<PathBuf> {
        let rel = voice::normalize_lexically(absolute).strip_prefix(&self.root).ok()?.to_string_lossy().into_owned();
        if rel.is_empty() || rel.starts_with("..") {
            return None;
        }
        self.join_existing(context, &rel)
    }

    fn dir_name(&self) -> String {
        self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    fn display_dir(&self) -> String {
        crate::subprocess::external_path(&self.root).unwrap_or_else(|error| format!("<{error}>"))
    }
}

/// `resolveVoicePathForV2`: the AI may only name files inside the library.
fn resolve_for_ai(lib: &Library, context: &RuntimeContext, input: &str) -> Result<PathBuf, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("音频文件名不可为空，请填入曲库里存在的条目名称（可先列出曲库查名）".to_string());
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("base64://") || lower.starts_with("data:") || lower.starts_with("http://") || lower.starts_with("https://") {
        return Err(NOT_FROM_LIBRARY.to_string());
    }
    // Node path.isAbsolute also accepts drive-less Windows roots (/foo, \foo).
    let is_abs = Path::new(raw).has_root() || lower.starts_with("file://") || raw.starts_with('~');
    let resolved = if is_abs {
        let found = voice::resolve_audio_source(raw, None, &lib.cwd);
        match found.path.and_then(|p| lib.confine(context, &p)) {
            Some(path) => Some(path),
            None => {
                // Only the directory name: this message goes back to a model facing untrusted chat.
                return Err(format!(
                    "该工具通道只放行语音库目录（{}）里的音频；就算传入完整磁盘路径也必须位于此目录内，放开任意路径的全局开关对本工具不生效。库外录音请先挪进库中或改经管理台发。",
                    lib.dir_name()
                ));
            }
        }
    } else {
        let mut resolved = lib.join_existing(context, raw);
        if resolved.is_none() && voice::extname(raw).is_empty() {
            resolved = voice::AUDIO_EXTS.iter().find_map(|ext| lib.join_existing(context, &format!("{raw}{ext}")));
        }
        if resolved.is_none() {
            let escapes = raw.replace('\\', "/").split('/').any(|part| part == "..") || Path::new(raw).has_root();
            if escapes {
                return Err("已拒绝越界路径：此通道不可传入「..」或根目录路径读取库外文件".to_string());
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
        let more = if names.len() > 12 { format!(" 等 {} 个", names.len()) } else { String::new() };
        format!("语音库里现有：{}{more}", names.iter().take(12).cloned().collect::<Vec<_>>().join("、"))
    };
    let want = voice::base_name(raw).to_lowercase();
    let want_no_ext = want.rsplit_once('.').map(|(stem, _)| stem.to_string()).unwrap_or_else(|| want.clone());
    let fuzzy: Vec<&String> = names
        .iter()
        .filter(|name| {
            let base = voice::base_name(name).to_lowercase();
            let stem = base.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or_else(|| base.clone());
            base == want || stem == want_no_ext
        })
        .collect();
    let fuzzy = if fuzzy.is_empty() { String::new() } else { format!("；近似匹配：{}", fuzzy.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("、")) };
    Err(format!("未在语音库找到「{raw}」{fuzzy}。{hint}"))
}

/// `resolveVoicePathForOperator`: operators may name any local file; library names resolve too.
fn resolve_for_operator(lib: &Library, input: &str) -> Result<(PathBuf, String), String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("缺少音频路径".to_string());
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("base64://") || lower.starts_with("data:") || lower.starts_with("http://") || lower.starts_with("https://") {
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
            found.candidates.iter().map(|c| voice::base_name(&c.to_string_lossy()).to_string()).collect::<Vec<_>>().join("、")
        )
    };
    Err(format!("找不到音频「{raw}」{fuzzy}"))
}

// ----- list ---------------------------------------------------------------------------------------------------

/// `GET /api/voice/list` and `GET /api/socialV2/voices` (one handler in JS).
///
/// `voice.enabled` closes only the AI channel; the operator panel can always list the library.
/// The AI answer carries no filesystem path (neither in `dir` nor in the hint).
pub(super) fn handle_voice_list(
    context: &RuntimeContext,
    params: &HashMap<String, String>,
    headers: &HashMap<String, String>,
    cfg: &Value,
) -> Result<Value, (u16, String)> {
    let key = params.get("key").map(|s| s.trim().to_string()).unwrap_or_default();
    let token = headers.get("x-agent-token").cloned().unwrap_or_default();
    let agent_call = !token.is_empty();
    let vc = voice_cfg(cfg);
    if agent_call && !vc.enabled {
        return Err((403, "语音功能已关闭".to_string()));
    }
    if agent_call && key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    if agent_call {
        if !agent_token_ok_for(context, &key, &token)? {
            return Err((403, "agent token 无效".to_string()));
        }
        if !social_v2_projection_session_allowed(cfg, &key) {
            return Err((403, "目标会话未被当前运行模式放行".to_string()));
        }
        if !send_voice_tool_enabled(cfg) {
            return Err((403, "工具未启用：qq_send_voice".to_string()));
        }
    }
    let lib = open_library(context, &vc)?;
    let files = lib.files(context);
    let want_probe = params.get("probe").map(|p| p != "0").unwrap_or(true);
    let ffprobe = voice::ffprobe_path();
    let mut items: Vec<Value> = Vec::new();
    for (name, size) in files.iter().take(100) {
        let mut entry = json!({ "name": name });
        if want_probe {
            let info = match lib.file(context, name) {
                Some(path) => voice::inspect_audio(&path, vc.max_bytes as u64, vc.max_seconds, &ffprobe),
                None => voice::Inspect { error: Some("无法读取该文件（可能不存在或无权限）".to_string()), ..voice::Inspect::default() },
            };
            entry["ok"] = json!(info.ok);
            entry["bytes"] = json!(info.size.unwrap_or(*size));
            entry["detail"] = if info.ok { json!(voice::describe_audio(&info)) } else { Value::Null };
            entry["seconds"] = info.duration.map(voice::json_number).unwrap_or(Value::Null);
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
pub(super) fn prompt_summary(context: &RuntimeContext, cfg: &Value) -> Value {
    let vc = voice_cfg(cfg);
    if !vc.enabled {
        return json!({ "enabled": false });
    }
    let names: Vec<String> = open_library(context, &vc)
        .map(|lib| lib.files(context).into_iter().map(|(name, _)| name).collect())
        .unwrap_or_default();
    json!({
        "enabled": true,
        "total": names.len(),
        "names": names.iter().take(12).collect::<Vec<_>>(),
        "maxSeconds": voice::json_number(vc.max_seconds),
        "hint": "请先调用曲库列表接口挑选合规文件名，再交给发语音工具传入对应条目名播发",
    })
}

// ----- sending --------------------------------------------------------------------------------------------------

struct SendArgs<'a> {
    /// Canonical conversation key.
    key: &'a str,
    kind: &'a str,
    id_s: &'a str,
    file: &'a Path,
    audio: AudioOptions,
    /// AI channel: the agent token's epoch and the validity policy checked right before the request.
    guard: Option<(&'a str, GuardPolicy<'a>)>,
    epoch: String,
    budget_scope: String,
    /// Timestamp the budget slot is spent at after a confirmed send. JS: the AI channel stamps after
    /// the send (`voiceBudgetCommit(key)`), the operator channel with the time taken before it.
    budget_at: Option<i64>,
}

struct Sent {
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
    Outcome { outcome: &'static str, message: String, batch_id: String },
}

impl Failure {
    fn reply(self) -> (u16, Value) {
        match self {
            Failure::Plain(message) => (500, json!({ "ok": false, "error": message })),
            Failure::Refused(message) => (403, json!({ "ok": false, "error": message })),
            Failure::Outcome { outcome, message, batch_id } => (
                500,
                json!({ "ok": false, "error": message, "outcome": outcome, "batchId": batch_id, "verified": false }),
            ),
        }
    }
}

fn known_tokens(context: &RuntimeContext) -> Vec<String> {
    crate::conversation_state::read_active_tokens(context).unwrap_or_default()
}

/// `shouldAuditKey`: closed-agent skips the audit only for the owner's private chat.
fn should_audit_key(context: &RuntimeContext, cfg: &Value, key: &str) -> bool {
    if current_mode_for(context) == Ok(crate::config::Mode::ClosedAgent) {
        return !crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key));
    }
    true
}

/// `sendVoiceV2` plus the outbox discipline: audit, inspect, local volume processing, then
/// intent -> attempt -> request -> outcome. Returns the delivered voice or the exact failure.
fn send_voice_core(
    context: &RuntimeContext,
    cfg: &Value,
    vc: &VoiceCfg,
    args: &SendArgs<'_>,
) -> Result<Sent, Failure> {
    let file_name = args.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(mute) = crate::group_mute::active(context, args.key) {
        return Err(Failure::Refused(mute.refusal_text(crate::parity_clock::now_ms(), cfg)));
    }
    if should_audit_key(context, cfg, args.key) {
        let subject = format!("[语音:{file_name}]");
        if crate::pipeline::configured_outbound_violation(cfg, &subject, &known_tokens(context)).is_some() {
            crate::safe_println!("[voice] 拦截语音发送 ({})：文件名触发安全审计", args.key);
            return Err(Failure::Plain("检测到音频文件名含敏感内容（路径、凭据或会话密钥），已拦截，请更名后再试".to_string()));
        }
    }
    let info = voice::inspect_audio(args.file, vc.max_bytes as u64, vc.max_seconds, &voice::ffprobe_path());
    if !info.ok {
        return Err(Failure::Plain(format!("音频不可发送：{}", info.error.clone().unwrap_or_default())));
    }
    let plan = voice::resolve_audio_processing(&args.audio).map_err(|e| Failure::Plain(format!("音量处理失败：{e}")))?;
    let processed = voice::process_audio_volume(args.file, &plan, vc.ffmpeg_path.as_deref())
        .map_err(|e| Failure::Plain(format!("音量处理失败：{e}")))?;
    let temp_path = processed.converted.then(|| processed.path.clone());
    let result = send_processed(context, cfg, args, &processed.path, &file_name);
    if let Some(path) = temp_path {
        let _ = std::fs::remove_file(path);
    }
    let message_id = result?;
    Ok(Sent {
        message_id,
        detail: voice::describe_audio(&info),
        info,
        audio_processing: processed.detail,
        volume: processed.volume,
        loudness: processed.loudness,
        audio_mode: processed.mode,
    })
}

/// `voiceBudgetCommit`: only a delivered (confirmed) send spends the budget.
fn commit_budget(args: &SendArgs<'_>) {
    voice::budget_commit(&args.budget_scope, args.budget_at.unwrap_or_else(now_ms));
}

/// The recorded part of the send: validity check, intent, attempt, request, outcome.
fn send_processed(
    context: &RuntimeContext,
    cfg: &Value,
    args: &SendArgs<'_>,
    send_path: &Path,
    file_name: &str,
) -> Result<Option<i64>, Failure> {
    use crate::onebot::Target;
    use crate::recorded_send::{BeginError, History, Proof, Recorded, BATCH_BUSY};
    use crate::send_outbox::ItemState;
    let external_send_path = voice::plain_path(send_path).map_err(Failure::Plain)?;
    // JS `sendChain`: a voice is one more item on the chain every text, burst and sticker send uses.
    let _chain = agent::send_chain();
    if let Some((epoch, policy)) = args.guard {
        send_guard_for(context, cfg, args.key, epoch, policy, "sendVoice")
            .map_err(|(status, message)| if status == 403 { Failure::Refused(message) } else { Failure::Plain(message) })?;
    }
    let ob = onebot_for_runtime(context, cfg).map_err(Failure::Plain)?;
    let target = if args.kind == "private" { Target::Private(args.id_s.parse().unwrap_or(0)) } else { Target::Group(args.id_s.parse().unwrap_or(0)) };
    let label = format!("[语音:{file_name}]");
    let fields = json!({
        "kind": "voice", "key": args.key, "epoch": args.epoch,
        "messages": [label], "delays": [], "replyTo": Value::Null, "atUser": Value::Null
    });
    let recorded = Recorded::begin(context, now_ms, now_ms(), fields).map_err(|error| match error {
        BeginError::Busy => Failure::Plain(BATCH_BUSY.to_string()),
        BeginError::Intent(error) => Failure::Plain(format!("发送意图未能持久记录，未发送：{error}")),
        BeginError::Muted(text) => Failure::Refused(text),
    })?;
    let batch_id = recorded.batch_id().to_string();
    let attempt_ms = match recorded.attempt(0, None) {
        Ok(at) => at,
        Err(error) => {
            let _ = recorded.cancelled(0, Some(&error));
            return Err(Failure::Plain(format!("发送意图未能持久记录，未发送：{error}")));
        }
    };
    // An unknown send spends nothing (JS commits only after a delivered send); a record segment
    // of ours in history after the attempt can still confirm it.
    let history = History { ob: &ob, kind: args.kind, id_s: args.id_s };
    let outcome = ob.send_record_outcome(&target, &external_send_path);
    let settled = recorded.settle(0, attempt_ms, outcome, &history, Proof::Segment("record"), &[]);
    if let Some(error) = &settled.record_error {
        crate::safe_println!("[voice] send outbox record failed: {error}");
    }
    let error = settled.error.unwrap_or_default();
    match settled.state {
        ItemState::Confirmed { message_id, .. } => {
            commit_budget(args);
            Ok(message_id)
        }
        ItemState::NotCommitted if crate::onebot::is_mute_refusal(&error) => Err(Failure::Refused(
            crate::group_mute::active(context, args.key)
                .map(|mute| mute.refusal_text(crate::parity_clock::now_ms(), cfg))
                .unwrap_or(error),
        )),
        ItemState::NotCommitted => Err(Failure::Outcome { outcome: "not_committed", message: error, batch_id }),
        _ => Err(Failure::Outcome {
            outcome: "unknown",
            message: format!(
                "语音发送结果未知（请求已发出但没有收到可信回执：{error}）；不会自动重发，请先在 QQ 里确认这条语音是否已出现，再决定是否重新发送"
            ),
            batch_id,
        }),
    }
}

/// `verifyVoiceMessageSent`: read the message back and check it carries a `record` segment.
/// The reply keeps only "confirmed" and the duration, never a file path.
fn verify_voice_message(cfg: &Value, context: &RuntimeContext, message_id: Option<i64>) -> Option<Option<f64>> {
    let message_id = message_id?;
    let ob = onebot_for_runtime(context, cfg).ok()?;
    let reply = ob.request_with_timeout("get_msg", json!({ "message_id": message_id }), std::time::Duration::from_secs(30))?;
    if reply.get("status").and_then(Value::as_str) != Some("ok") || reply.get("retcode").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    let segments = reply.pointer("/data/message").and_then(Value::as_array)?;
    let record = segments.iter().find(|s| s.get("type").and_then(Value::as_str) == Some("record"))?;
    Some(record.pointer("/data/duration").filter(|d| !d.is_null()).map(|d| agent::js_number(Some(d))))
}

/// `fetch_ptt_text` readback; `None` when the gateway has no transcription.
fn fetch_transcription(cfg: &Value, context: &RuntimeContext, message_id: Option<i64>) -> Option<String> {
    let message_id = message_id?;
    let ob = onebot_for_runtime(context, cfg).ok()?;
    let reply = ob.request_with_timeout("fetch_ptt_text", json!({ "message_id": message_id.to_string() }), std::time::Duration::from_secs(30))?;
    if reply.get("status").and_then(Value::as_str) != Some("ok") || reply.get("retcode").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    Some(reply.pointer("/data/text").and_then(Value::as_str).unwrap_or("").to_string())
}

/// `recordVoiceSentV2`: let the model see what it just said in its own conversation record.
fn record_voice_sent(context: &RuntimeContext, key: &str, sent: &Sent, label: &str) -> Result<(), (u16, String)> {
    let display = if label.is_empty() { format!("[语音 {}]", sent.detail) } else { label.to_string() };
    let text = crate::social_mem::truncate_text(&display, 200);
    let at = now_ms();
    let message_id = sent.message_id.filter(|id| *id != 0).map(|id| json!(id.to_string())).unwrap_or(Value::Null);
    crate::conversation_state::ConversationState::for_runtime(context)
        .update_existing(key, |conv| {
            let mut list = conv
                .field("recentMessages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            list.push(json!({
                "messageId": message_id, "sender": "我", "text": text, "plain": text, "quoteTargetIsSelf": false,
                "isOwner": true, "ownerLabel": "我", "isSelf": true, "at": at
            }));
            if list.len() > 200 {
                let excess = list.len() - 200;
                list.drain(0..excess);
            }
            conv.set_field("recentMessages", Value::Array(list));
            // A delivered voice message is her send: it (re)starts her engagement window and, like a
            // text, sticker or poke send, a new pre-sleep observation.
            crate::wake_sm::record_send_engagement(conv, at, true, true);
            Ok(())
        })?
        .ok_or((404, format!("会话不存在：{key}")))
}

fn budget_scope(context: &RuntimeContext, key: &str) -> String {
    format!("{}|{key}", context.runtime_root().to_string_lossy())
}

fn js_member(body: &Value, name: &str) -> String {
    body.get(name).filter(|v| !v.is_null()).map(social_policy_js_string).unwrap_or_default()
}

/// First of `a ?? b ?? ''` as a string.
fn first_member(body: &Value, names: &[&str]) -> String {
    names.iter().find_map(|n| body.get(*n).filter(|v| !v.is_null()).map(social_policy_js_string)).unwrap_or_default()
}

fn err(status: u16, message: impl Into<String>) -> (u16, Value) {
    (status, json!({ "ok": false, "error": message.into() }))
}

fn parse_body(body: &str) -> Value {
    serde_json::from_str::<Value>(body).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn preview_of(key: &str, path: &Path, via: &str, info: &voice::Inspect, vc: &VoiceCfg) -> Result<serde_json::Map<String, Value>, String> {
    let mut map = serde_json::Map::new();
    map.insert("key".into(), json!(key));
    map.insert("file".into(), json!(crate::subprocess::external_path(path)?));
    map.insert("via".into(), json!(via));
    map.insert("bytes".into(), info.size.map(Value::from).unwrap_or(Value::Null));
    map.insert("duration".into(), info.duration.map(voice::json_number).unwrap_or(Value::Null));
    map.insert("codec".into(), json!(info.codec));
    map.insert("detail".into(), json!(voice::describe_audio(info)));
    map.insert("warnings".into(), json!(info.warnings));
    map.insert("limits".into(), vc.limits());
    Ok(map)
}

/// `POST /api/voice/send` and `POST /api/send/voice` (operator channel, console token).
pub(super) fn operator_send(
    context: &RuntimeContext,
    cfg: &Value,
    path: &str,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    let b = parse_body(body);
    let vc = voice_cfg(cfg);
    let agent_token = headers.get("x-agent-token").map(|t| t.trim().to_string()).unwrap_or_default();
    // /api/send/voice is the AI tool entrance when a token is present: never a way around "own session only".
    if path == "/api/send/voice" && !agent_token.is_empty() {
        return err(403, "这个接口口令仅限发起二代仿真语音投递时使用，填报参数请写齐目标对话和口令密码后再递交");
    }
    let key = first_member(&b, &["target", "key"]).trim().to_string();
    let Some((kind, id_s)) = voice::parse_target_key(&key) else {
        return err(400, "收件对象标识写得不对，须按群号或好友号标准格式给出");
    };
    let mode = match current_mode_for(context) {
        Ok(mode) => mode,
        Err((status, message)) => return err(status, message),
    };
    if !agent::mode_allowed(cfg, mode, &key) {
        let list = |name: &str| {
            let joined = cfg
                .pointer(&format!("/allow/{name}"))
                .and_then(Value::as_array)
                .map(|a| a.iter().map(social_policy_js_string).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            if joined.is_empty() { "空".to_string() } else { joined }
        };
        return err(403, format!("所选会话 {key} 不在放行白名单里（请核对配置中的允许群组与好友清单；群：{}；私聊：{}）", list("groups"), list("private")));
    }
    let lib = match open_library(context, &vc) {
        Ok(lib) => lib,
        Err((status, message)) => return err(status, message),
    };
    let (file, via) = match resolve_for_operator(&lib, &first_member(&b, &["file", "path"])) {
        Ok(found) => found,
        Err(message) => return err(400, message),
    };
    let audio = audio_options(&vc, b.get("volume"), b.get("normalize") == Some(&json!(true)), b.get("loudness"));
    if let Err(message) = voice::resolve_audio_processing(&audio) {
        return err(400, message);
    }
    let probe = voice::inspect_audio(&file, vc.max_bytes as u64, vc.max_seconds, &voice::ffprobe_path());
    if !probe.ok {
        return err(400, probe.error.clone().unwrap_or_default());
    }
    let preview = match preview_of(&key, &file, &via, &probe, &vc) {
        Ok(preview) => preview,
        Err(error) => return err(400, error),
    };
    if b.get("dryRun") == Some(&json!(true)) {
        let mut out = json!({ "ok": true, "dryRun": true });
        out.as_object_mut().unwrap().extend(preview);
        return (200, out);
    }
    let now = now_ms();
    let scope = budget_scope(context, OPERATOR_SCOPE);
    if let Err(message) = voice::budget_check(&scope, now, vc.max_per_minute, vc.max_per_hour) {
        return err(500, message);
    }
    let canonical_key = canonical_v2_key(&key).unwrap_or_else(|| key.clone());
    if let Err((status, error)) = mute_send_denial(context, cfg, &canonical_key, "") {
        return err(status, error);
    }
    let args = SendArgs {
        key: &canonical_key, kind: &kind, id_s: &id_s, file: &file, audio, guard: None, epoch: String::new(),
        budget_scope: scope, budget_at: Some(now),
    };
    let sent = match send_voice_core(context, cfg, &vc, &args) {
        Ok(sent) => sent,
        Err(failure) => return failure.reply(),
    };
    crate::safe_println!(
        "[voice] (操作者) 会话 {key} 已顺利发出指定音频条目 {} ({}{})，回执消息序号={}",
        file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        sent.detail,
        if sent.audio_mode == "original" { String::new() } else { format!("，{}", sent.audio_processing) },
        sent.message_id.map(|id| id.to_string()).unwrap_or_else(|| "?".into())
    );
    let verified = b.get("verify") != Some(&json!(false)) && verify_voice_message(cfg, context, sent.message_id).is_some();
    let readback = if b.get("readback") == Some(&json!(true)) { fetch_transcription(cfg, context, sent.message_id) } else { None };
    let mut out = json!({ "ok": true });
    out.as_object_mut().unwrap().extend(preview);
    out["messageId"] = sent.message_id.map(Value::from).unwrap_or(Value::Null);
    out["verified"] = json!(verified);
    out["readback"] = readback.map(Value::from).unwrap_or(Value::Null);
    out["audioProcessing"] = json!(sent.audio_processing);
    out["volume"] = voice::json_number(sent.volume);
    out["loudness"] = sent.loudness.map(voice::json_number).unwrap_or(Value::Null);
    (200, out)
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
    headers: &HashMap<String, String>,
    b: &Value,
) -> Result<AiVoiceAdmission, (u16, Value)> {
    let token = {
        let from_body = b.get("token").filter(|v| !v.is_null()).map(social_policy_js_string);
        from_body.or_else(|| headers.get("x-agent-token").cloned()).unwrap_or_default().trim().to_string()
    };
    let key = first_member(b, &["key", "target"]).trim().to_string();
    let vc = voice_cfg(cfg);
    if !vc.enabled {
        return Err(err(403, "语音功能已关闭"));
    }
    if key.is_empty() {
        return Err(err(400, "请求体缺少会话标识（须按群组或私聊规范写明）"));
    }
    match current_mode_for(context) {
        Ok(crate::config::Mode::Reserved2) => {}
        Ok(_) => return Err(err(403, "仅在 reserved2 模式下开放此端点")),
        Err((status, message)) => return Err(err(status, message)),
    }
    if token.is_empty() {
        return Err(err(403, "处于二代仿真态调用该动作时，必须附带对应会话口令"));
    }
    match agent_token_ok_for(context, &key, &token) {
        Ok(true) => {}
        Ok(false) => return Err(err(403, "agent token 无效")),
        Err((status, message)) => return Err(err(status, message)),
    }
    if !send_voice_tool_enabled(cfg) {
        return Err(err(403, "工具未启用：qq_send_voice"));
    }
    if !social_v2_projection_session_allowed(cfg, &key) {
        return Err(err(403, "目标会话未被当前运行模式放行"));
    }
    match silent_blocks_send(context, cfg, &key) {
        Ok(false) => {}
        Ok(true) => return Err(err(403, "当前处于静默状态，暂停对外发送")),
        Err((status, message)) => return Err(err(status, message)),
    }
    let Some((kind, id_s, id)) = agent::parse_key(&key) else {
        return Err(err(400, "会话标识格式有误，群聊需写 group:<群ID>，单聊需写 private:<账号>"));
    };
    if id <= 0 || !agent::mode_allowed(cfg, crate::config::Mode::Reserved2, &key) {
        return Err(err(403, "目标会话未被当前运行模式放行"));
    }
    let storage_key = match canonical_v2_key(&key) {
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

/// `POST /api/socialV2/send-voice` (AI channel: reserved2, agent token, its own conversation only).
pub(super) fn ai_send(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> (u16, Value) {
    let b = parse_body(body);
    let AiVoiceAdmission { key, storage_key, kind, id_s, token, vc } = match admit_ai_voice(context, cfg, headers, &b) {
        Ok(admitted) => admitted,
        Err(reply) => return reply,
    };
    let lib = match open_library(context, &vc) {
        Ok(lib) => lib,
        Err((status, message)) => return err(status, message),
    };
    let reference = first_member(&b, &["voice", "file"]);
    let file = match resolve_for_ai(&lib, context, &reference) {
        Ok(path) => path,
        Err(message) => return err(400, message),
    };
    let scope = budget_scope(context, &key);
    let now = now_ms();
    if let Err(message) = voice::budget_check(&scope, now, vc.max_per_minute, vc.max_per_hour) {
        return err(500, message);
    }
    let ffprobe = voice::ffprobe_path();
    if b.get("dryRun") == Some(&json!(true)) {
        let probe = voice::inspect_audio(&file, vc.max_bytes as u64, vc.max_seconds, &ffprobe);
        if !probe.ok {
            return err(400, probe.error.clone().unwrap_or_default());
        }
        let external_file = match crate::subprocess::external_path(&file) {
            Ok(file) => file,
            Err(error) => return err(400, error),
        };
        return (200, json!({ "ok": true, "dryRun": true, "key": key, "file": external_file, "detail": voice::describe_audio(&probe) }));
    }
    let has_audio = b.get("volume").is_some() || b.get("normalize") == Some(&json!(true)) || b.get("loudness").is_some();
    let audio = audio_options(&vc, b.get("volume"), b.get("normalize") == Some(&json!(true)), b.get("loudness"));
    if has_audio {
        // Checked first so a wrong value is a readable error rather than an ffmpeg failure.
        if let Err(message) = voice::resolve_audio_processing(&audio) {
            return err(500, message);
        }
    }
    let epoch = crate::send_outbox::token_epoch(&token);
    if let Err((status, error)) = mute_send_denial(context, cfg, &storage_key, &token) {
        return err(status, error);
    }
    let args = SendArgs {
        key: &storage_key, kind: &kind, id_s: &id_s, file: &file, audio, guard: Some((&epoch, GuardPolicy::Reserved2)), epoch: epoch.clone(),
        budget_scope: scope, budget_at: None,
    };
    let sent = match send_voice_core(context, cfg, &vc, &args) {
        Ok(sent) => sent,
        Err(failure) => return failure.reply(),
    };
    let label: String = js_member(&b, "label").chars().take(100).collect();
    let file_name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    crate::safe_println!(
        "[voice] 会话 {key} 已顺利向对方递出语音条 {file_name} ({})，回执消息序号={}",
        sent.detail,
        sent.message_id.map(|id| id.to_string()).unwrap_or_else(|| "?".into())
    );
    if let Err((_, message)) = record_voice_sent(context, &storage_key, &sent, &label) {
        return err(500, format!("语音已送出（id={}），可本地聊天纪录写回受阻：{message}", sent.message_id.map(|id| id.to_string()).unwrap_or_else(|| "?".into())));
    }
    let readback = if b.get("readback") == Some(&json!(true)) { fetch_transcription(cfg, context, sent.message_id) } else { None };
    let want_verify = b.get("verify") == Some(&json!(true)) || (b.get("verify") != Some(&json!(false)) && vc.auto_readback);
    let verified = want_verify && verify_voice_message(cfg, context, sent.message_id).is_some();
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

fn has_link_component(base: &Path, rel: &str) -> bool {
    let mut cur = base.to_path_buf();
    for part in rel.replace('\\', "/").split('/').filter(|s| !s.is_empty()) {
        cur.push(part);
        if std::fs::symlink_metadata(&cur).is_ok_and(|meta| crate::guarded_file::is_link(&meta)) {
            return true;
        }
    }
    false
}

/// Resolves `socialV2.voice.tts.refAudioPath` strictly inside the selected voice library or `resources/`.
fn resolve_tts_ref_audio(lib: Option<&Library>, context: &RuntimeContext, raw_ref: &str) -> Result<String, TtsFailure> {
    let raw = raw_ref.trim();
    if raw.is_empty() {
        return Err(TtsFailure::RefAudioMissing);
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("base64://")
        || lower.starts_with("data:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || raw.starts_with('~')
        || Path::new(raw).has_root()
        || raw.contains('\0')
        || raw.replace('\\', "/").split('/').any(|part| part == "..")
        || Path::new(raw).components().any(|c| {
            matches!(
                c,
                std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::ParentDir
            )
        })
    {
        return Err(TtsFailure::RefAudioInvalid);
    }
    if let Some(lib) = lib {
        if let Some(path) = lib.join_existing(context, raw) {
            return voice::plain_path(&path).map_err(|_| TtsFailure::RefAudioInvalid);
        }
    }
    let rel = raw.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if let Ok(path) = context.resolve_path(RuntimeArea::Resources, rel, crate::runtime::PathIntent::ReadFile) {
        return voice::plain_path(&path).map_err(|_| TtsFailure::RefAudioInvalid);
    }
    if has_link_component(context.resources_dir(), rel)
        || lib.is_some_and(|l| has_link_component(&l.root, rel) || has_link_component(&l.cwd, rel))
    {
        return Err(TtsFailure::RefAudioInvalid);
    }
    Err(TtsFailure::RefAudioMissing)
}

fn tts_fallback_to_text(
    context: &RuntimeContext,
    cfg: &Value,
    admitted: &AiVoiceAdmission,
    canonical_text: &str,
    body: &Value,
    failure: TtsFailure,
) -> (u16, Value) {
    crate::voice_tts::record_event(context, failure.outcome(), failure.log_reason());
    let messages = match agent::prepare_text_batch(cfg, vec![canonical_text.to_string()], "say-voice-fallback") {
        Ok(messages) => messages,
        Err((status, msg)) => return err(status, msg),
    };
    let call = agent::SendCall {
        key: &admitted.storage_key,
        kind: &admitted.kind,
        id_s: &admitted.id_s,
        token: &admitted.token,
        messages,
        reply_ref: String::new(),
        at_user: None,
        gap_mode: "auto",
        body,
        flavor: agent::SendFlavor::Message,
        policy: GuardPolicy::Reserved2,
        resolved_quote: None,
    };
    match agent::execute_send(context, cfg, &call) {
        Ok((200, mut out)) => {
            out["ok"] = json!(true);
            out["fallback"] = json!("text");
            out["reason"] = json!(failure.symbol());
            out["key"] = json!(admitted.key);
            (200, out)
        }
        Ok((status, out)) => (status, out),
        Err((status, msg)) => err(status, msg),
    }
}

/// `POST /api/socialV2/say-voice` (AI channel: reserved2, agent token, per-conversation TTS opt-in).
pub(super) fn ai_say_voice(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    ai_say_voice_with_synthesizer(context, cfg, headers, body, None)
}

pub(super) fn ai_say_voice_with_synthesizer(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
    synthesizer: Option<&dyn Synthesizer>,
) -> (u16, Value) {
    let b = parse_body(body);
    let admitted = match admit_ai_voice(context, cfg, headers, &b) {
        Ok(admitted) => admitted,
        Err(reply) => return reply,
    };
    if !crate::voice_tts::is_opted_in(context, cfg, &admitted.storage_key) {
        return err(403, "当前会话未开启语音合成");
    }
    if let Err((status, error)) = mute_send_denial(context, cfg, &admitted.storage_key, &admitted.token) {
        return err(status, error);
    }
    let raw_text = js_member(&b, "text");
    let canonical_text = crate::outbound_message::normalize(&raw_text);
    if canonical_text.is_empty() {
        return err(400, "发送内容不能为空");
    }
    if should_audit_key(context, cfg, &admitted.storage_key) {
        if let Some(why) = crate::pipeline::configured_outbound_violation(cfg, &canonical_text, &known_tokens(context)) {
            crate::safe_println!("[voice-tts] 拦截语音合成发送 ({})：{why}", admitted.storage_key);
            return err(403, "内容触及敏感词限制，已拦截该次发送");
        }
    }
    let scope = budget_scope(context, &admitted.key);
    let now = now_ms();
    if let Err(message) = voice::budget_check(&scope, now, admitted.vc.max_per_minute, admitted.vc.max_per_hour) {
        return err(500, message);
    }

    let max_chars = VOICE_TTS_MAX_CHARS.integer(cfg) as usize;
    if canonical_text.chars().count() > max_chars {
        return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, TtsFailure::TextTooLong);
    }

    let lib = open_library(context, &admitted.vc).ok();
    let ref_raw = VOICE_TTS_REF_AUDIO.text(cfg).unwrap_or_default();
    let ref_audio_path = match resolve_tts_ref_audio(lib.as_ref(), context, &ref_raw) {
        Ok(path) => path,
        Err(failure) => return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, failure),
    };

    let client_storage;
    let synth: &dyn Synthesizer = match synthesizer {
        Some(custom) => custom,
        None => {
            let endpoint = VOICE_TTS_ENDPOINT.text(cfg).unwrap_or_default();
            let Some(client) = GptSoVitsClient::new(endpoint.trim(), admitted.vc.max_bytes as usize) else {
                return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, TtsFailure::NotConfigured);
            };
            client_storage = client;
            &client_storage
        }
    };

    let req = SynthesizeRequest {
        text: canonical_text.clone(),
        text_lang: VOICE_TTS_TEXT_LANG.text(cfg).unwrap_or_else(|| "auto".to_string()),
        ref_audio_path,
        prompt_text: VOICE_TTS_PROMPT_TEXT.text(cfg).unwrap_or_default(),
        prompt_lang: VOICE_TTS_PROMPT_LANG.text(cfg).unwrap_or_else(|| "zh".to_string()),
    };
    let timeout_ms = VOICE_TTS_TIMEOUT_MS.integer(cfg) as u64;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let wav_bytes = match synth.synthesize(&req, deadline) {
        Ok(bytes) => bytes,
        Err(failure) => return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, failure),
    };
    if wav_bytes.len() > admitted.vc.max_bytes as usize {
        return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, TtsFailure::TooLarge);
    }

    let temp_wav = match TempWav::create(context, &wav_bytes) {
        Ok(temp) => temp,
        Err(failure) => return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, failure),
    };
    let probe = voice::inspect_audio(
        temp_wav.path(),
        admitted.vc.max_bytes as u64,
        admitted.vc.max_seconds,
        &voice::ffprobe_path(),
    );
    if !probe.ok {
        let failure = if probe.size.is_some_and(|s| s > admitted.vc.max_bytes as u64) {
            TtsFailure::TooLarge
        } else if probe.duration.is_some_and(|d| d > admitted.vc.max_seconds) {
            TtsFailure::TooLong
        } else {
            TtsFailure::InvalidAudio
        };
        drop(temp_wav);
        return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, failure);
    }

    let epoch = crate::send_outbox::token_epoch(&admitted.token);
    let audio = audio_options(&admitted.vc, None, false, None);
    let args = SendArgs {
        key: &admitted.storage_key,
        kind: &admitted.kind,
        id_s: &admitted.id_s,
        file: temp_wav.path(),
        audio,
        guard: Some((&epoch, GuardPolicy::Reserved2)),
        epoch: epoch.clone(),
        budget_scope: scope,
        budget_at: None,
    };
    let send_result = send_voice_core(context, cfg, &admitted.vc, &args);
    drop(temp_wav);

    let sent = match send_result {
        Ok(sent) => sent,
        Err(Failure::Refused(message)) => return Failure::Refused(message).reply(),
        Err(Failure::Outcome { outcome: "unknown", message, batch_id }) => {
            return Failure::Outcome { outcome: "unknown", message, batch_id }.reply();
        }
        Err(Failure::Plain(_)) | Err(Failure::Outcome { .. }) => {
            return tts_fallback_to_text(context, cfg, &admitted, &canonical_text, &b, TtsFailure::SendFailed);
        }
    };

    let label: String = crate::social_mem::truncate_text(&format!("[语音] {canonical_text}"), 100);
    crate::safe_println!(
        "[voice-tts] 会话 {} 已顺利合成并递出语音条 ({})，回执消息序号={}",
        admitted.key,
        sent.detail,
        sent.message_id.map(|id| id.to_string()).unwrap_or_else(|| "?".into())
    );
    if let Err((_, message)) = record_voice_sent(context, &admitted.storage_key, &sent, &label) {
        return err(
            500,
            format!(
                "语音已送出（id={}），可本地聊天纪录写回受阻：{message}",
                sent.message_id.map(|id| id.to_string()).unwrap_or_else(|| "?".into())
            ),
        );
    }
    crate::voice_tts::record_event(context, crate::run_record::Outcome::Ok, "synthesized and sent");
    let readback = if b.get("readback") == Some(&json!(true)) {
        fetch_transcription(cfg, context, sent.message_id)
    } else {
        None
    };
    let want_verify = b.get("verify") == Some(&json!(true))
        || (b.get("verify") != Some(&json!(false)) && admitted.vc.auto_readback);
    let verified = want_verify && verify_voice_message(cfg, context, sent.message_id).is_some();
    (
        200,
        json!({
            "ok": true,
            "key": admitted.key,
            "messageId": sent.message_id.map(Value::from).unwrap_or(Value::Null),
            "detail": sent.detail,
            "audioProcessing": sent.audio_processing,
            "verified": verified,
            "readback": readback.map(Value::from).unwrap_or(Value::Null),
            "warnings": sent.info.warnings,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::tests::fixture_runtime;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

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

    #[derive(Clone, Copy)]
    enum OneBotReply {
        Ok(i64),
        Fail(i64),
        Muted,
        Drop,
    }

    struct ScriptedOneBot {
        url: String,
        seen: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        stop: std::sync::mpsc::Sender<()>,
    }

    impl ScriptedOneBot {
        fn start(script: Vec<OneBotReply>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_bg = seen.clone();
            let (stop, stopped) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                let mut idx = 0usize;
                loop {
                    if !matches!(stopped.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                        break;
                    }
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut raw_body = vec![0u8; len];
                    let _ = reader.read_exact(&mut raw_body);
                    let json_body: Value = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);
                    seen_bg.lock().unwrap().push((path.clone(), json_body.clone()));
                    let action = if path == "/get_msg_history" || path == "/get_group_msg_history" || path == "/get_friend_msg_history" {
                        OneBotReply::Ok(0)
                    } else if script.len() == 1 && matches!(script[0], OneBotReply::Muted) && json_body["group_id"].is_null() {
                        // Ignore owner admin-alert private messages when testing group mute refusal.
                        OneBotReply::Ok(900)
                    } else {
                        let r = script.get(idx).copied().unwrap_or(OneBotReply::Ok(777));
                        idx += 1;
                        r
                    };
                    let reply = match action {
                        OneBotReply::Ok(_) if path.contains("history") => {
                            json!({ "status": "ok", "retcode": 0, "data": { "messages": [] } })
                        }
                        OneBotReply::Ok(id) => {
                            json!({ "status": "ok", "retcode": 0, "data": { "message_id": id } })
                        }
                        OneBotReply::Fail(code) => {
                            json!({ "status": "failed", "retcode": code, "wording": "fixture fail" })
                        }
                        OneBotReply::Muted => {
                            json!({ "status": "failed", "retcode": 100, "message": "sendMsg failed: result=120", "wording": "muted" })
                        }
                        OneBotReply::Drop => {
                            drop(reader);
                            continue;
                        }
                    };
                    let body = reply.to_string();
                    let wire = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = reader.get_mut().write_all(wire.as_bytes());
                }
            });
            Self { url, seen, stop }
        }
    }

    impl Drop for ScriptedOneBot {
        fn drop(&mut self) {
            let _ = self.stop.send(());
        }
    }

    struct FakeSynth {
        calls: AtomicUsize,
        result: Result<Vec<u8>, TtsFailure>,
    }

    impl FakeSynth {
        fn ok(bytes: Vec<u8>) -> Self {
            Self { calls: AtomicUsize::new(0), result: Ok(bytes) }
        }
        fn err(failure: TtsFailure) -> Self {
            Self { calls: AtomicUsize::new(0), result: Err(failure) }
        }
        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl Synthesizer for FakeSynth {
        fn synthesize(&self, _req: &SynthesizeRequest, _deadline: Instant) -> Result<Vec<u8>, TtsFailure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }
    }

    fn setup_say_voice_fixture(
        label: &str,
        onebot_url: &str,
        token: &str,
        conv_tts: Option<bool>,
        global_tts: bool,
    ) -> (crate::runtime::tests::FixtureRoot, RuntimeContext, Value) {
        let (root, _) = fixture_runtime(label, "fixture-console-token");
        let mut cfg: Value = serde_json::from_slice(&std::fs::read(root.0.join("config/config.json")).unwrap()).unwrap();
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
                    "endpoint": "http://127.0.0.1:9880",
                    "refAudioPath": "ref.wav",
                    "maxChars": 20,
                    "timeoutMs": 5000
                }
            }
        });
        std::fs::write(root.0.join("config/config.json"), serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
        let mut deps: Value = serde_json::from_slice(&std::fs::read(root.0.join("dependencies.json")).unwrap()).unwrap();
        deps["onebot"] = json!(onebot_url);
        std::fs::write(root.0.join("dependencies.json"), serde_json::to_vec(&deps).unwrap()).unwrap();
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
        std::fs::write(root.0.join("data/social-v2.json"), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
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

    fn say_headers(token: &str) -> HashMap<String, String> {
        HashMap::from([("x-agent-token".to_string(), token.to_string())])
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
    fn say_voice_rejects_guards_opt_in_mute_budget_and_secrets_without_fallback() {
        let bot = ScriptedOneBot::start(vec![OneBotReply::Muted]);
        let token = "fixture-say-voice-guard-agent";
        let (root, context, mut cfg) = setup_say_voice_fixture("say-voice-guards", &bot.url, token, Some(true), false);
        let synth = FakeSynth::ok(pcm_wav(1));
        let headers = say_headers(token);
        let payload = json!({"key": "private:7001", "text": "hello"}).to_string();

        // Wrong mode -> 403
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"closed-agent"}"#).unwrap();
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &headers, &payload, Some(&synth));
        assert_eq!(status, 403);
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"reserved2"}"#).unwrap();

        // Wrong token -> 403
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &say_headers("wrong-token"), &payload, Some(&synth));
        assert_eq!(status, 403);

        // Outbound secret leak -> 403, never synthesizes, never sends text
        let secret_payload = json!({"key": "private:7001", "text": format!("leak {token}")}).to_string();
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &headers, &secret_payload, Some(&synth));
        assert_eq!(status, 403);
        assert_eq!(synth.call_count(), 0);

        // Per-conversation false overrides global true -> 403
        cfg = set_setting(&context, crate::settings::VOICE_TTS_ENABLED.key, json!(true));
        set_conv_tts(&context, "private:7001", json!(false));
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &headers, &payload, Some(&synth));
        assert_eq!(status, 403);

        // Re-enable conversation opt-in, test silent mode block (non-owner group) -> 403
        set_conv_tts(&context, "private:7001", json!(true));
        crate::social_state::write_role_state(&context, None, "silent").unwrap();
        let group_payload = json!({"key": "group:9100", "text": "hello"}).to_string();
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &headers, &group_payload, Some(&synth));
        assert_eq!(status, 403);
        crate::social_state::write_role_state(&context, None, "normal").unwrap();

        // Active group mute -> 403, zero fallback, zero OneBot calls
        crate::group_mute::record(
            &context,
            &cfg,
            "group:9100",
            crate::group_mute::Change::Banned(now_ms() + 60_000),
            None,
        );
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg, &headers, &group_payload, Some(&synth));
        assert_eq!(status, 403);
        crate::group_mute::record(&context, &cfg, "group:9100", crate::group_mute::Change::Lifted, None);

        // sendVoice disabled -> 403
        let cfg3 = set_setting(&context, "socialV2.tools.sendVoice", json!(false));
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg3, &headers, &payload, Some(&synth));
        assert_eq!(status, 403);
        set_setting(&context, "socialV2.tools.sendVoice", json!(true));

        // voice.enabled false -> 403
        let cfg4 = set_setting(&context, crate::settings::VOICE_ENABLED.key, json!(false));
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg4, &headers, &payload, Some(&synth));
        assert_eq!(status, 403);
        set_setting(&context, crate::settings::VOICE_ENABLED.key, json!(true));

        // Voice rate budget exhausted -> 500, no synth, no text fallback
        let scope = budget_scope(&context, "private:7001");
        voice::budget_commit(&scope, now_ms());
        let cfg5 = set_setting(&context, crate::settings::VOICE_MAX_MINUTE.key, json!(1));
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg5, &headers, &payload, Some(&synth));
        assert_eq!(status, 500);

        assert_eq!(synth.call_count(), 0);
        assert!(
            !bot.seen.lock().unwrap().iter().any(|(p, _)| p == "/send_group_msg"),
            "no group voice/text send may reach OneBot before gateway mute test"
        );

        // Gateway mute refusal (result=120) -> 403 Failure::Refused, NEVER falls back to text
        let (status, _) = ai_say_voice_with_synthesizer(&context, &cfg5, &headers, &group_payload, Some(&synth));
        assert_eq!(status, 403);
        let group_reqs: Vec<_> = bot
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/send_group_msg")
            .cloned()
            .collect();
        assert_eq!(group_reqs.len(), 1);
    }

    #[test]
    fn say_voice_fallbacks_and_unknown_do_not_double_send() {
        let bot = ScriptedOneBot::start(vec![
            OneBotReply::Ok(101),  // A: text_too_long fallback
            OneBotReply::Ok(102),  // B: ref_audio_invalid fallback
            OneBotReply::Ok(103),  // C: ref_audio_missing fallback
            OneBotReply::Ok(104),  // D: refused fallback
            OneBotReply::Ok(105),  // E: too_large fallback
            OneBotReply::Ok(106),  // F: invalid_audio fallback
            OneBotReply::Ok(107),  // G: too_long fallback
            OneBotReply::Fail(1404), // H1: voice send definite failure (NotCommitted)
            OneBotReply::Ok(108),   // H2: fallback text succeeds
            OneBotReply::Drop,      // I: voice send drops -> unknown -> NO fallback!
        ]);
        let token = "fixture-say-voice-fb-agent";
        let (root, context, mut cfg) = setup_say_voice_fixture("say-voice-fb", &bot.url, token, Some(true), false);
        let headers = say_headers(token);

        // A: text_too_long (> maxChars=20)
        let synth_ok = FakeSynth::ok(pcm_wav(1));
        let long_text = "一二三四五六七八九十十一十二十三十四十五十六十七十八十九二十一";
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "text": long_text}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "text_too_long");
        assert_eq!(synth_ok.call_count(), 0);

        // B: refAudioPath traversal
        let cfg_b = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("../outside.wav"));
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_b,
            &headers,
            &json!({"key": "private:7001", "text": "短句B"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "ref_audio_invalid");

        // C: refAudioPath missing
        let cfg_c = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("missing.wav"));
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_c,
            &headers,
            &json!({"key": "private:7001", "text": "短句C"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "ref_audio_missing");

        // Restore valid ref.wav for D..I
        cfg = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("ref.wav"));

        // D: Synthesizer failure
        let synth_err = FakeSynth::err(TtsFailure::Refused);
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "text": "短句D"}).to_string(),
            Some(&synth_err),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "refused");

        // E: Synthesizer output exceeds maxBytes (65_536)
        let synth_big = FakeSynth::ok(pcm_wav(5)); // ~80KB
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "text": "短句E"}).to_string(),
            Some(&synth_big),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "too_large");

        // F: Invalid audio bytes
        let synth_bad = FakeSynth::ok(b"not-a-valid-wav".to_vec());
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg,
            &headers,
            &json!({"key": "private:7001", "text": "短句F"}).to_string(),
            Some(&synth_bad),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "invalid_audio");

        // G: Too long (> maxSeconds=2; raise maxBytes so duration check fires)
        let cfg_g = set_setting(&context, crate::settings::VOICE_MAX_BYTES.key, json!(500_000));
        let synth_long = FakeSynth::ok(pcm_wav(8)); // 4.0s > 2s
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_g,
            &headers,
            &json!({"key": "private:7001", "text": "短句G"}).to_string(),
            Some(&synth_long),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "too_long");

        // H: Valid synth -> OneBot definite NotCommitted -> fallback text succeeds
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_g,
            &headers,
            &json!({"key": "private:7001", "text": "短句H"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "send_failed");

        // I: Valid synth -> OneBot drops connection -> Outcome::Unknown -> 500, NEVER fallback text
        let count_before = bot.seen.lock().unwrap().len();
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_g,
            &headers,
            &json!({"key": "private:7001", "text": "短句I"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 500, "{body}");
        assert_eq!(body["outcome"], "unknown");
        let after: Vec<_> = bot.seen.lock().unwrap().drain(count_before..).collect();
        assert!(
            !after.iter().any(|(_, b)| {
                b["message"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s["type"] == "text"))
            }),
            "unknown delivery must never double-send text: {after:?}"
        );

        let tts_tmp = root.0.join("data/voice/tts-tmp");
        let leftovers: Vec<_> = std::fs::read_dir(&tts_tmp).into_iter().flatten().flatten().collect();
        assert!(leftovers.is_empty(), "tts-tmp must be clean: {leftovers:?}");
    }

    #[test]
    fn say_voice_tool_advertisement_follows_effective_per_conversation_tts_opt_in() {
        let bot = ScriptedOneBot::start(vec![]);
        let token = "fixture-say-voice-adv-agent";
        let (_root, context, cfg) = setup_say_voice_fixture("say-voice-adv", &bot.url, token, None, false);

        // Global false, conversation unset -> hidden in MCP and handle_prompt enabledTools
        let mcp_off = crate::mcp::discovered_tools_for_runtime(
            Some(&context),
            &cfg,
            Some(crate::config::Mode::Reserved2),
            Some("private:7001"),
        );
        assert!(!mcp_off.iter().any(|t| t["name"] == "qq_say_voice"));
        let prompt_off = handle_prompt(&context, &cfg, "private:7001");
        assert!(!prompt_off["enabledTools"].as_array().unwrap().iter().any(|t| t == "qq_say_voice"));

        // Per-conversation true (global still false) -> advertised!
        set_conv_tts(&context, "private:7001", json!(true));
        let mcp_on = crate::mcp::discovered_tools_for_runtime(
            Some(&context),
            &cfg,
            Some(crate::config::Mode::Reserved2),
            Some("private:7001"),
        );
        assert!(mcp_on.iter().any(|t| t["name"] == "qq_say_voice"));
        let prompt_on = handle_prompt(&context, &cfg, "private:7001");
        assert!(prompt_on["enabledTools"].as_array().unwrap().iter().any(|t| t == "qq_say_voice"));

        // Global true + per-conversation false -> hidden!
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

    #[test]
    fn say_voice_uses_resources_or_falls_back_to_text_when_voice_dir_is_unavailable() {
        let bot = ScriptedOneBot::start(vec![OneBotReply::Ok(201), OneBotReply::Ok(202)]);
        let token = "fixture-say-voice-bad-dir-agent";
        let (root, context, cfg) = setup_say_voice_fixture("say-voice-bad-dir", &bot.url, token, Some(true), false);
        let headers = say_headers(token);

        // Make socialV2.voice.dir ("voices") a regular file so open_library fails.
        std::fs::remove_dir_all(root.0.join("resources/voices")).unwrap();
        std::fs::write(root.0.join("resources/voices"), b"not-a-directory").unwrap();

        // (a) refAudioPath exists directly in resources/ -> say-voice succeeds.
        std::fs::write(root.0.join("resources/direct-ref.wav"), pcm_wav(1)).unwrap();
        let cfg_direct = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("direct-ref.wav"));
        let synth_ok = FakeSynth::ok(pcm_wav(1));
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_direct,
            &headers,
            &json!({"key": "private:7001", "text": "短句A"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "say-voice must succeed via resources/ when voice.dir is unavailable: {body}");
        assert!(body.get("fallback").is_none(), "expected synthesized voice, got: {body}");

        // (b) refAudioPath is missing and voice.dir is unavailable -> clean text fallback (200, never 503).
        let cfg_missing = set_setting(&context, crate::settings::VOICE_TTS_REF_AUDIO.key, json!("missing-ref.wav"));
        let (status, body) = ai_say_voice_with_synthesizer(
            &context,
            &cfg_missing,
            &headers,
            &json!({"key": "private:7001", "text": "短句B"}).to_string(),
            Some(&synth_ok),
        );
        assert_eq!(status, 200, "say-voice must fall back to text, never 503: {body}");
        assert_eq!(body["fallback"], "text");
        assert_eq!(body["reason"], "ref_audio_missing");
        let _ = cfg;
    }
}
