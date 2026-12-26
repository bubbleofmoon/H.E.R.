//! Frozen-JS media acquisition/fallbacks, shared by inline delivery and media tools.
use crate::media_normalize::{normalize_while, Normalized};
use crate::onebot::OneBot;
use crate::runtime::RuntimeContext;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::time::Instant;

mod incoming;
mod still;
mod video;
pub(crate) mod visual;
pub(crate) use incoming::model_parts;

struct Budget<'a> {
    deadline: Option<Instant>,
    cancelled: &'a dyn Fn() -> bool,
    reduced: std::cell::Cell<bool>,
}

impl Budget<'_> {
    fn unlimited() -> Self {
        Self {
            deadline: None,
            cancelled: &|| false,
            reduced: std::cell::Cell::new(false),
        }
    }

    fn check(&self) -> Result<(), String> {
        if (self.cancelled)() {
            return Err("preparation_cancelled".into());
        }
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("preparation_timeout".into());
        }
        Ok(())
    }
}

// Reserve the worst-case source size before any I/O. No queued request retains
// source bytes: four permits cap decoded source buffers at 4 * 20 MiB/process.
static SOURCE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

fn source_slot(
    gate: &tokio::sync::Semaphore,
    extra: bool,
) -> Option<tokio::sync::SemaphorePermit<'_>> {
    // ADMISSION is innermost, after any held turn gates and primary permit.
    // Release before I/O or decoding. Releases can only increase the count
    // between this check and acquiring one slot.
    static ADMISSION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ADMISSION.lock().unwrap_or_else(|p| p.into_inner());
    if extra && gate.available_permits() < 2 {
        return None;
    }
    gate.try_acquire().ok()
}

pub fn admit_source() -> Option<tokio::sync::SemaphorePermit<'static>> {
    source_slot(&SOURCE_GATE, false)
}

fn read_image_path_diagnosed(
    path: &std::path::Path,
    max_bytes: usize,
    budget: &Budget<'_>,
) -> Result<Vec<u8>, String> {
    budget.check()?;
    let file = std::fs::File::open(path).map_err(|_| "gateway_local_read_failed".to_string())?;
    budget.check()?;
    let meta_len = file
        .metadata()
        .map_err(|_| "gateway_local_read_failed".to_string())?
        .len();
    if meta_len > max_bytes as u64 {
        return Err(format!(
            "local_bytes_exceeded(bytes={meta_len},max={max_bytes})"
        ));
    }
    read_image_stream(file, max_bytes, budget)
}

fn read_image_stream(
    file: impl std::io::Read,
    max_bytes: usize,
    budget: &Budget<'_>,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut input = file.take(max_bytes as u64 + 1);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        budget.check()?;
        match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("gateway_local_read_failed".into()),
        }
    }
    budget.check()?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "local_bytes_exceeded(bytes={},max={max_bytes})",
            bytes.len()
        ));
    }
    Ok(bytes)
}

pub fn read_image_path(path: &std::path::Path, max_bytes: usize) -> Result<Vec<u8>, ()> {
    read_image_path_diagnosed(path, max_bytes, &Budget::unlimited()).map_err(|_| ())
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub bytes: usize,
    pub pixels: u64,
    pub count: usize,
}

impl Limits {
    pub fn from_config(cfg: &Value) -> Self {
        Self {
            bytes: crate::settings::MEDIA_BYTES.integer(cfg) as usize,
            pixels: crate::settings::MEDIA_PIXELS.integer(cfg) as u64,
            count: crate::settings::MEDIA_COUNT.integer(cfg) as usize,
        }
    }
}

fn safe_file_ref(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= 512
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+=@-".contains(&b))
}

fn emoji_id(media: &Value) -> String {
    let explicit = media
        .get("emojiId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    let file = media.get("file").and_then(Value::as_str).unwrap_or("");
    let lower = file.to_ascii_lowercase();
    if ![".gif", ".png", ".jpg", ".jpeg", ".webp"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        return String::new();
    }
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or("");
    let tail: String = stem
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if tail.len() == 32 {
        tail
    } else {
        String::new()
    }
}

/// Map an internal `safe_fetch` / `guarded_fetch` error string to a content-free symbolic code.
pub fn classify_fetch_error(err: &str) -> &'static str {
    let err = err.trim();
    if err.starts_with("响应体超过大小上限") {
        "fetch_body_too_large"
    } else if err.starts_with("请求超时：")
        || err.starts_with("请求超出时限")
        || err.starts_with("操作超时(")
    {
        "fetch_timeout"
    } else if err.starts_with("抓取失败：HTTP ") {
        "fetch_http_status"
    } else if err.starts_with("已拦截内网或本地地址")
        || err.starts_with("解析结果命中私有或本地 IP")
        || err == "主机名为空"
        || err == "release URL cannot target a private or local address"
        || err == "redirect to loopback address is refused"
        || err == "localhost resolved to a non-loopback address"
    {
        "fetch_blocked_network"
    } else if err.starts_with("DNS 未返回任何记录") || err.starts_with("域名解析失败：")
    {
        "fetch_dns_error"
    } else if err.starts_with("重定向超出次数限制")
        || err.starts_with("重定向缺少 Location")
        || err == "release redirect must remain HTTPS"
    {
        "fetch_redirect_refused"
    } else if err.starts_with("仅允许")
        || err == "URL 无效"
        || err == "URL 不能包含凭据"
        || err == "URL 包含非法控制字符"
        || err == "请求头包含非法控制字符"
        || err == "缺少可用的目标地址"
    {
        "fetch_invalid_url"
    } else if err.starts_with("远端响应并非合法图档") {
        "fetch_non_image_magic"
    } else if err.starts_with("调用 curl 失败") {
        "fetch_curl_exec"
    } else if err.starts_with("响应体读取中断") {
        "fetch_interrupted"
    } else if err.starts_with("请求失败：") {
        "fetch_connect_or_tls"
    } else {
        "fetch_failed"
    }
}

/// Format a standardized `[media] acquire failed:` diagnostic line for stderr logging.
pub fn format_failure_log(media_type: &str, reason: &str) -> String {
    format!("[media] acquire failed: media_type={media_type} reason={reason}")
}

fn accepted_diagnosed(
    bytes: Vec<u8>,
    limits: Limits,
    budget: &Budget<'_>,
) -> Result<(Normalized, usize), String> {
    budget.check()?;
    let raw = bytes.len();
    if raw > limits.bytes {
        return Err(format!("bytes_exceeded(bytes={raw},max={})", limits.bytes));
    }
    let normalized = normalize_while(&bytes, limits.pixels, || budget.check().is_ok())
        .map_err(|e| format!("normalize:{}", e.diagnostic()))?;
    budget.check()?;
    Ok((normalized, raw))
}

fn qq_downscaled_spec_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str() != Some("multimedia.nt.qq.com.cn")
        || parsed.path() != "/download"
    {
        return None;
    }
    let query = parsed.query()?;
    let mut replaced = false;
    let parts: Vec<&str> = query
        .split('&')
        .map(|part| {
            if part == "spec=0" && !replaced {
                replaced = true;
                "spec=720"
            } else {
                part
            }
        })
        .collect();
    if !replaced {
        return None;
    }
    let new_query = parts.join("&");
    let mut out = parsed;
    out.set_query(Some(&new_query));
    Some(out.into())
}

fn fetch_url_bytes_with<F>(
    url: &str,
    max_bytes: usize,
    budget: &Budget<'_>,
    mut fetcher: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    budget.check()?;
    match fetcher(url, max_bytes) {
        Ok(bytes) => Ok(bytes),
        Err(err) => {
            let reason = classify_fetch_error(&err);
            if reason == "fetch_body_too_large" {
                if let Some(fallback_url) = qq_downscaled_spec_url(url) {
                    budget.check()?;
                    if budget.deadline.is_some() && budget.reduced.replace(true) {
                        return Err(reason.to_string());
                    }
                    return fetcher(&fallback_url, max_bytes).map_err(|err2| {
                        format!("{reason};spec720:{}", classify_fetch_error(&err2))
                    });
                }
            }
            Err(reason.to_string())
        }
    }
}

/// Fetch image bytes through `safe_fetch`, retrying oversized QQ NT `spec=0` URLs at `spec=720`.
pub fn fetch_url_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    fetch_url_bytes_with(url, max_bytes, &Budget::unlimited(), |u, cap| {
        crate::safe_fetch::fetch_bytes(u, cap).map(|f| f.bytes)
    })
}

/// Choose the acceptance policy before reading a source. Originals cannot fall
/// through to a thumbnail or a decoder that emits sampled frames.
trait Acquired: Sized {
    const ORIGINAL: bool;
    fn declared(self, _metadata: &Value) -> Result<Self, String> { Ok(self) }
    fn accept(bytes: Vec<u8>, limits: Limits, budget: &Budget<'_>) -> Result<Self, String>;
}

impl Acquired for (Normalized, usize) {
    const ORIGINAL: bool = false;

    fn accept(bytes: Vec<u8>, limits: Limits, budget: &Budget<'_>) -> Result<Self, String> {
        accepted_diagnosed(bytes, limits, budget)
    }
}

fn from_url_diagnosed<T: Acquired>(
    url: &str,
    limits: Limits,
    budget: &Budget<'_>,
) -> Result<T, String> {
    if T::ORIGINAL {
        budget.check()?;
        visual::require_original_url(url)?;
        let fetched = crate::safe_fetch::fetch_original_until(
            url, limits.bytes, budget.deadline, budget.cancelled,
        )?;
        visual::require_original_url(&fetched.url)?;
        return T::accept(fetched.bytes, limits, budget);
    }
    let bytes = fetch_url_bytes_with(url, limits.bytes, budget, |u, cap| {
        crate::safe_fetch::fetch_image_until(u, cap, budget.deadline, budget.cancelled)
            .map(|f| f.bytes)
    })?;
    T::accept(bytes, limits, budget)
}

fn try_gateway_b64_fields<T: Acquired>(
    obj: &Value,
    limits: Limits,
    budget: &Budget<'_>,
    reasons: &mut Vec<String>,
) -> Option<T> {
    for name in ["data", "base64", "file"] {
        budget.check().ok()?;
        let Some(s) = obj.get(name).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        let explicit_b64 = trimmed.starts_with("base64://")
            || (trimmed.starts_with("data:image/") && trimmed.contains(','));
        // Bound encoded input before allocating the whitespace-free representation.
        if s.len() > limits.bytes.saturating_mul(4) / 3 + 4096 {
            if name != "file" || explicit_b64 {
                reasons.push(format!(
                    "gateway_b64:{name}:exceeded(len={},max_bytes={})",
                    s.len(),
                    limits.bytes
                ));
            }
            continue;
        }
        let payload = trimmed
            .strip_prefix("base64://")
            .or_else(|| {
                trimmed
                    .starts_with("data:image/")
                    .then(|| trimmed.split_once(',').map(|(_, b)| b))
                    .flatten()
            })
            .unwrap_or(trimmed);
        let compact: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if compact.is_empty() {
            continue;
        }
        if compact.trim_end_matches('=').len().saturating_mul(3) / 4 > limits.bytes {
            if name != "file" || explicit_b64 {
                reasons.push(format!(
                    "gateway_b64:{name}:exceeded(len={},max_bytes={})",
                    compact.len(),
                    limits.bytes
                ));
            }
            continue;
        }
        match STANDARD.decode(compact) {
            Ok(bytes) => match T::accept(bytes, limits, budget) {
                Ok(img) => return Some(img),
                Err(reason) => reasons.push(format!("gateway_b64:{name}:{reason}")),
            },
            Err(_) => {
                if name != "file" || explicit_b64 {
                    reasons.push(format!("gateway_b64:{name}:decode_failed"));
                }
            }
        }
    }
    None
}

fn from_gateway_diagnosed<T: Acquired>(
    context: &RuntimeContext,
    cfg: &Value,
    ob: &OneBot,
    media: &Value,
    limits: Limits,
    budget: &Budget<'_>,
) -> Result<T, String> {
    let file = media
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "gateway_missing_file".to_string())?;
    if !safe_file_ref(file) {
        return Err("gateway_unsafe_file_ref".to_string());
    }
    budget.check()?;
    let reply = ob
        .request_bounded_until(
            "get_image",
            json!({"file": file}),
            limits.bytes.saturating_mul(4) / 3 + 4096,
            budget.deadline,
        )
        .ok_or_else(|| "gateway_request_failed".to_string())?;
    budget.check()?;
    if reply.get("retcode").and_then(Value::as_i64).unwrap_or(0) != 0 || reply["status"] == "failed"
    {
        return Err("gateway_reply_failed".to_string());
    }
    let obj = reply
        .get("data")
        .ok_or_else(|| "gateway_missing_data".to_string())?;
    if T::ORIGINAL {
        if !visual::size_allowed(obj, limits.bytes) {
            return Err("gateway_size_invalid".into());
        }
        // A gateway can return the same thumbnail as inline bytes or a cache file.
        if let Some(url) = obj["url"].as_str().filter(|url| !url.trim().is_empty()) {
            visual::require_original_url(url)?;
        }
    }
    let mut reasons = Vec::new();
    if let Some(img) = try_gateway_b64_fields::<T>(obj, limits, budget, &mut reasons) {
        return img.declared(obj);
    }
    budget.check()?;
    if let Some(url) = obj.get("url").and_then(Value::as_str) {
        match from_url_diagnosed::<T>(url, limits, budget) {
            Ok(img) => return img.declared(obj),
            Err(reason) => reasons.push(format!("gateway_url:{reason}")),
        }
    }
    let push_joined = |mut reasons: Vec<String>, tail: &str| {
        reasons.push(tail.to_string());
        Err(reasons.join(";"))
    };
    // A gateway-returned local file is trusted only inside the explicitly configured home;
    // selected roots additionally require it to be inside that root (no legacy fallback).
    let Some(raw_path) = obj.get("file").and_then(Value::as_str) else {
        return Err(if reasons.is_empty() {
            "gateway_no_source".to_string()
        } else {
            reasons.join(";")
        });
    };
    budget.check()?;
    let Ok(path) = std::fs::canonicalize(raw_path) else {
        return push_joined(reasons, "gateway_local_missing");
    };
    let Some(home_dir) = cfg.pointer("/snowluma/homeDir").and_then(Value::as_str) else {
        return push_joined(reasons, "gateway_missing_home_dir");
    };
    budget.check()?;
    let Ok(home) = std::fs::canonicalize(home_dir) else {
        return push_joined(reasons, "gateway_missing_home_dir");
    };
    if !path.starts_with(home) {
        return push_joined(reasons, "gateway_local_outside_home");
    }
    budget.check()?;
    let Ok(runtime_root) = std::fs::canonicalize(context.runtime_root()) else {
        return push_joined(reasons, "gateway_missing_runtime_root");
    };
    if !path.starts_with(runtime_root) {
        return push_joined(reasons, "gateway_local_outside_root");
    }
    budget.check()?;
    match read_image_path_diagnosed(&path, limits.bytes, budget) {
        Ok(bytes) => match T::accept(bytes, limits, budget) {
            Ok(img) => img.declared(obj),
            Err(reason) => push_joined(reasons, &reason),
        },
        Err(reason) => push_joined(reasons, &reason),
    }
}

fn try_media_sources<T>(
    sticker: bool,
    urls: impl FnOnce() -> Result<T, String>,
    gateway: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    if sticker {
        match urls() {
            Ok(img) => Ok(img),
            Err(url_err) => match gateway() {
                Ok(img) => Ok(img),
                Err(gw_err) => Err(format!("{url_err};gateway:{gw_err}")),
            },
        }
    } else {
        match gateway() {
            Ok(img) => Ok(img),
            Err(gw_err) => match urls() {
                Ok(img) => Ok(img),
                Err(url_err) => Err(format!("gateway:{gw_err};{url_err}")),
            },
        }
    }
}

fn fetch_image_diagnosed<T: Acquired>(
    context: &RuntimeContext,
    cfg: &Value,
    ob: Option<&OneBot>,
    media: &Value,
    limits: Limits,
    budget: &Budget<'_>,
) -> Result<T, String> {
    let id = emoji_id(media);
    let sticker = media["kind"] == "sticker"
        || !id.is_empty()
        || media
            .get("subType")
            .map(|v| v == "1" || v == 1)
            .unwrap_or(false);
    let gateway = || match ob {
        Some(ob) => from_gateway_diagnosed(context, cfg, ob, media, limits, budget),
        None => Err("gateway_unavailable".to_string()),
    };
    let urls = || {
        let mut errors = Vec::new();
        if let Some(url) = media.get("url").and_then(Value::as_str) {
            match from_url_diagnosed(url, limits, budget) {
                Ok(img) => return Ok(img),
                Err(reason) => errors.push(format!("url:{reason}")),
            }
        }
        if !T::ORIGINAL && (16..=64).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_hexdigit()) {
            let candidate = format!(
                "https://gxh.vip.qq.com/club/item/parcel/item/{}/{id}/raw300.gif",
                &id[..2]
            );
            if media.get("url").and_then(Value::as_str).map(str::trim) != Some(candidate.as_str()) {
                match from_url_diagnosed(&candidate, limits, budget) {
                    Ok(img) => return Ok(img),
                    Err(reason) => errors.push(format!("qq_sticker:{reason}")),
                }
            }
        }
        Err(if errors.is_empty() {
            "url_missing".to_string()
        } else {
            errors.join(";")
        })
    };
    try_media_sources::<T>(sticker, urls, gateway)?.declared(media)
}

pub fn image_values(n: &Normalized) -> Vec<Value> {
    n.images
        .iter()
        .enumerate()
        .map(|(i, img)| {
            let mut v = json!({"mimeType": img.mime});
            v["data"] = Value::String(STANDARD.encode(&img.bytes));
            if n.images.len() > 1 {
                v["frameIndex"] = json!(i + 1);
                if i == 0 {
                    v["text"] = json!(n.note);
                }
            }
            if img.mime != n.original_mime {
                v["originalMimeType"] = json!(n.original_mime);
            }
            v
        })
        .collect()
}

struct Item {
    base: Value,
    kind: &'static str,
}

struct Prepared {
    entries: Vec<Value>,
    raw: usize,
}

impl Item {
    fn new(index: usize, media: &Value, limits: Limits) -> Self {
        let kind = match media.get("kind").and_then(Value::as_str) {
            Some("face") => "face",
            Some("sticker") => "sticker",
            _ => "image",
        };
        let mut base = json!({"index": index + 1, "kind": kind});
        if index >= limits.count {
            let reason = format!(
                "batch_count_exceeded(index={},max={})",
                index + 1,
                limits.count
            );
            eprintln!("{}", format_failure_log(kind, &reason));
            base["text"] = json!(format!("（超过单条上限 {}，已跳过）", limits.count));
            return Self { base, kind };
        }
        if kind == "face" {
            let id = media
                .get("faceId")
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_default();
            if !id.is_empty() {
                base["faceId"] = json!(id);
            }
            let summary = media.get("summary").and_then(Value::as_str).unwrap_or("");
            base["text"] = json!(if summary.is_empty() {
                format!("[表情#{id}]")
            } else {
                format!("[表情:{summary}]")
            });
        } else {
            base["text"] = json!(format!(
                "（{}获取失败）",
                if kind == "sticker" {
                    "表情"
                } else {
                    "图片"
                }
            ));
        }
        Self { base, kind }
    }

    fn failure(&self, reason: &str) -> Prepared {
        eprintln!("{}", format_failure_log(self.kind, reason));
        Prepared {
            entries: vec![self.base.clone()],
            raw: 0,
        }
    }

    fn prepare(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        ob: Option<&OneBot>,
        media: &Value,
        limits: Limits,
        budget: &Budget<'_>,
    ) -> Prepared {
        if let Err(reason) = budget.check() {
            return self.failure(&reason);
        }
        let (image, success_text) = if self.kind == "face" {
            let id = self
                .base
                .get("faceId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parsed = id.parse::<i64>().ok();
            let face = parsed
                .and_then(|face_id| {
                    ob?.request_bounded_until(
                        "fetch_face_entity",
                        json!({"face_id": face_id, "refresh": false}),
                        64 * 1024,
                        budget.deadline,
                    )
                })
                .filter(|r| r.get("retcode").and_then(Value::as_i64).unwrap_or(0) == 0)
                .and_then(|mut r| r.get_mut("data").map(Value::take));
            let desc = face
                .as_ref()
                .and_then(|f| {
                    f.get("q_des")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| f.get("emoji_name_alias")?.as_array()?.first()?.as_str())
                })
                .unwrap_or("");
            let image = match face.as_ref().and_then(|f| f.get("url")?.as_str()) {
                Some(url) => from_url_diagnosed::<(Normalized, usize)>(url, limits, budget),
                None => {
                    let reason = if face.is_some() {
                        "face_missing_url"
                    } else if parsed.is_none() {
                        "face_invalid_id"
                    } else {
                        "face_gateway_failed"
                    };
                    Err(reason.to_string())
                }
            };
            let text = if desc.is_empty() {
                String::new()
            } else {
                format!("[表情:{desc}]")
            };
            (image, text)
        } else {
            (
                fetch_image_diagnosed(context, cfg, ob, media, limits, budget),
                String::new(),
            )
        };
        if let Err(reason) = budget.check() {
            return self.failure(&reason);
        }
        match image {
            Ok((normalized, raw)) => Prepared {
                entries: self.success_entries(&normalized, &success_text),
                raw,
            },
            Err(reason) => {
                let mut missing = self.failure(&reason);
                if !success_text.is_empty() {
                    missing.entries[0]["text"] = Value::String(success_text);
                }
                missing
            }
        }
    }

    fn success_entries(&self, normalized: &Normalized, caption: &str) -> Vec<Value> {
        image_values(normalized)
            .into_iter()
            .map(|mut frame| {
                let note = frame.get("text").and_then(Value::as_str).unwrap_or("");
                let text = match (caption, note) {
                    ("", note) => note.to_owned(),
                    (caption, "") => caption.to_owned(),
                    _ => format!("{caption} {note}"),
                };
                for (field, value) in self.base.as_object().into_iter().flatten() {
                    frame[field] = value.clone();
                }
                frame["text"] = Value::String(text);
                frame
            })
            .collect()
    }

    fn charge(&self, raw: usize, total: &mut usize, limits: Limits) -> Result<(), Value> {
        if raw > limits.bytes - *total {
            let reason = format!(
                "batch_bytes_exceeded(total={total},raw={raw},max={})",
                limits.bytes
            );
            eprintln!("{}", format_failure_log(self.kind, &reason));
            let mut base = self.base.clone();
            base["text"] = json!(format!(
                "（{}体积超过上限，已略过）",
                if self.kind == "sticker" {
                    "表情"
                } else {
                    "图片"
                }
            ));
            return Err(base);
        }
        *total += raw;
        Ok(())
    }
}

pub fn images(context: &RuntimeContext, cfg: &Value, media_list: &[Value]) -> Vec<Value> {
    let limits = Limits::from_config(cfg);
    let ob = crate::console::media_onebot(context, cfg).ok();
    let mut out = Vec::new();
    let mut total = 0;
    for (index, media) in media_list.iter().enumerate() {
        if !media.is_object() && index < limits.count {
            continue;
        }
        let mut item = Item::new(index, media, limits);
        if index >= limits.count {
            out.push(item.base);
            continue;
        }
        if item.kind != "face" {
            for field in ["file", "url", "emojiId", "summary", "subType"] {
                if let Some(v) = media
                    .get(field)
                    .filter(|v| !v.is_null() && *v != "" && *v != 0 && *v != false)
                {
                    item.base[field] = Value::String(
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string()),
                    );
                }
            }
        }
        let Some(_source) = admit_source() else {
            if item.kind == "face" && item.base.get("faceId").is_none() {
                item.base["faceId"] = json!("");
            }
            out.extend(item.failure("source_gate_busy").entries);
            continue;
        };
        let result = item.prepare(
            context,
            cfg,
            ob.as_ref(),
            media,
            limits,
            &Budget::unlimited(),
        );
        match item.charge(result.raw, &mut total, limits) {
            Ok(()) => out.extend(result.entries),
            Err(label) => out.push(label),
        }
    }
    out
}

fn parts_for(entries: Vec<Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    for mut img in entries {
        let label = if img["kind"] == "face" {
            "表情"
        } else {
            "图片"
        };
        let text = format!(
            "[{label}{}]{}",
            img["index"],
            img["text"].as_str().unwrap_or("")
        );
        parts.push(json!({"type": "text", "text": text}));
        if let Some(data) = img.get_mut("data").map(Value::take) {
            let subtype = img["mimeType"]
                .as_str()
                .unwrap_or("image/jpeg")
                .split('/')
                .nth(1)
                .unwrap_or("jpg");
            let mut part = json!({
                "type": "image",
                "mediaType": img["mimeType"],
                "name": format!("qq-image-{}.{}", img["index"], subtype)
            });
            part["data"] = data;
            parts.push(part);
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delayed_file_read_cannot_continue_or_reach_the_decoder_after_stop() {
        use std::cell::Cell;
        struct FileChunk<'a>(&'a Cell<bool>);
        impl std::io::Read for FileChunk<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.replace(true), "read again after cancellation");
                buf[0] = 1;
                Ok(1)
            }
        }
        let cancelled = Cell::new(false);
        let budget = Budget {
            cancelled: &|| cancelled.get(),
            ..Budget::unlimited()
        };
        assert_eq!(
            read_image_stream(FileChunk(&cancelled), 16, &budget).unwrap_err(),
            "preparation_cancelled"
        );
        assert_eq!(
            normalize_while(&[], 1, || !cancelled.get())
                .unwrap_err()
                .diagnostic(),
            "preparation_stopped"
        );
        assert!(read_image_stream(&[0u8; 17][..], 16, &Budget::unlimited())
            .unwrap_err()
            .starts_with("local_bytes_exceeded"));
        assert_eq!(
            read_image_stream(&[0u8; 16][..], 16, &Budget::unlimited())
                .unwrap()
                .len(),
            16
        );
    }

    #[test]
    fn smaller_image_retry_is_shared_by_an_items_sources_and_cannot_outlive_the_turn() {
        let url = "https://multimedia.nt.qq.com.cn/download?spec=0";
        let budget = Budget {
            deadline: Some(Instant::now() + std::time::Duration::from_secs(30)),
            ..Budget::unlimited()
        };
        let mut attempts = Vec::new();
        for _ in 0..2 {
            assert!(fetch_url_bytes_with(url, 10, &budget, |url, limit| {
                attempts.push((url.to_string(), limit));
                Err("响应体超过大小上限".into())
            })
            .is_err());
        }
        assert_eq!(
            attempts,
            [
                (url.to_string(), 10),
                (url.replace("spec=0", "spec=720"), 10),
                (url.to_string(), 10),
            ]
        );
        let stop = std::cell::Cell::new(false);
        let stopped = Budget {
            cancelled: &|| stop.get(),
            reduced: std::cell::Cell::new(false),
            ..budget
        };
        let error = fetch_url_bytes_with(url, 10, &stopped, |raw, _| {
            assert_eq!(raw, url);
            stop.set(true);
            Err("响应体超过大小上限".into())
        });
        assert_eq!(error.unwrap_err(), "preparation_cancelled");
    }

    #[test]
    fn classify_fetch_error_maps_safe_fetch_and_redacts_secrets() {
        assert_eq!(
            classify_fetch_error("响应体超过大小上限"),
            "fetch_body_too_large"
        );
        assert_eq!(classify_fetch_error("请求超出时限"), "fetch_timeout");
        assert_eq!(
            classify_fetch_error("请求超时：example.com"),
            "fetch_timeout"
        );
        assert_eq!(
            classify_fetch_error("请求失败：redirect-loopback.example"),
            "fetch_connect_or_tls"
        );
        assert_eq!(
            classify_fetch_error("抓取失败：HTTP 403"),
            "fetch_http_status"
        );
        assert_eq!(
            classify_fetch_error("已拦截内网或本地地址"),
            "fetch_blocked_network"
        );
        assert_eq!(
            classify_fetch_error("仅允许 http/https"),
            "fetch_invalid_url"
        );
        assert_eq!(
            classify_fetch_error("远端响应并非合法图档（仅接受 PNG、JPEG、GIF 或 WebP）"),
            "fetch_non_image_magic"
        );
        assert_eq!(
            classify_fetch_error("域名解析失败：example.com"),
            "fetch_dns_error"
        );
        assert_eq!(
            classify_fetch_error("something with https://secret.example/x"),
            "fetch_failed"
        );
        let line = format_failure_log("image", "normalize:gif_too_many_frames(frames=300,max=256)");
        assert!(line.contains("[media] acquire failed: media_type=image"));
        assert!(line.contains("reason=normalize:gif_too_many_frames(frames=300,max=256)"));
        assert!(!line.contains("http"));
    }

    #[test]
    fn try_gateway_b64_fields_keeps_bare_file_b64_and_preserves_reasons() {
        let limits = Limits {
            count: 4,
            bytes: 64 * 1024,
            pixels: 64_000_000,
        };
        let mut reasons = Vec::new();
        let png_b64 = STANDARD.encode(crate::media_normalize::fixtures::still(
            image::ImageFormat::Png,
            2,
            2,
            false,
        ));
        let ok_obj = json!({"data": "", "base64": "not-base64!", "file": png_b64});
        let (_, raw) =
            try_gateway_b64_fields::<(Normalized, usize)>(&ok_obj, limits, &Budget::unlimited(), &mut reasons).unwrap();
        assert!(raw > 0);
        assert_eq!(reasons, vec!["gateway_b64:base64:decode_failed"]);

        let mut err_reasons = Vec::new();
        let mut malformed_gif = crate::media_normalize::fixtures::gif(3, 8, 8);
        malformed_gif.pop();
        let bad_gif = STANDARD.encode(malformed_gif);
        let fail_obj = json!({"data": bad_gif, "base64": "", "file": "C:/not/a/file.gif"});
        assert!(
            try_gateway_b64_fields::<(Normalized, usize)>(&fail_obj, limits, &Budget::unlimited(), &mut err_reasons)
                .is_none()
        );
        assert_eq!(
            err_reasons,
            vec!["gateway_b64:data:normalize:gif_missing_trailer"]
        );
    }

    #[test]
    fn accepted_diagnosed_reports_bytes_limit_and_normalize_reason() {
        let limits = Limits {
            count: 4,
            bytes: 10,
            pixels: 64_000_000,
        };
        let err = accepted_diagnosed(vec![0u8; 11], limits, &Budget::unlimited()).unwrap_err();
        assert_eq!(err, "bytes_exceeded(bytes=11,max=10)");

        let err2 =
            accepted_diagnosed(b"<html>".to_vec(), limits, &Budget::unlimited()).unwrap_err();
        assert_eq!(err2, "normalize:unsupported_format");
    }

    #[test]
    fn try_media_sources_and_from_url_diagnosed_redact_urls() {
        let limits = Limits {
            count: 4,
            bytes: 1024,
            pixels: 64_000_000,
        };
        let url_err = from_url_diagnosed::<(Normalized, usize)>(
            "ftp://secret.example/private.png",
            limits,
            &Budget::unlimited(),
        )
        .unwrap_err();
        assert_eq!(url_err, "fetch_invalid_url");
        assert!(!url_err.contains("secret"));

        let sticker_err = try_media_sources::<(Normalized, usize)>(
            true,
            || Err(format!("url:{url_err}")),
            || Err("gateway_unavailable".to_string()),
        )
        .unwrap_err();
        assert_eq!(
            sticker_err,
            "url:fetch_invalid_url;gateway:gateway_unavailable"
        );

        let image_err = try_media_sources::<(Normalized, usize)>(
            false,
            || Err("url:fetch_http_status".to_string()),
            || Err("gateway_reply_failed".to_string()),
        )
        .unwrap_err();
        assert_eq!(
            image_err,
            "gateway:gateway_reply_failed;url:fetch_http_status"
        );
    }

    #[test]
    fn qq_downscaled_spec_url_rewrites_only_qq_download_spec_zero() {
        assert_eq!(
            qq_downscaled_spec_url(
                "https://multimedia.nt.qq.com.cn/download?appid=1406&fileid=abc-123_XYZ&spec=0&rkey=key_1"
            ),
            Some(
                "https://multimedia.nt.qq.com.cn/download?appid=1406&fileid=abc-123_XYZ&spec=720&rkey=key_1"
                    .to_string()
            )
        );
        assert_eq!(
            qq_downscaled_spec_url("https://example.com/download?spec=0"),
            None
        );
        assert_eq!(
            qq_downscaled_spec_url("https://multimedia.nt.qq.com.cn/other?spec=0"),
            None
        );
        assert_eq!(
            qq_downscaled_spec_url("https://multimedia.nt.qq.com.cn/download?spec=720"),
            None
        );
        assert_eq!(
            qq_downscaled_spec_url("https://multimedia.nt.qq.com.cn/download?appid=1406"),
            None
        );
        assert_eq!(
            qq_downscaled_spec_url("ftp://multimedia.nt.qq.com.cn/download?spec=0"),
            None
        );
    }

    #[test]
    fn fetch_url_bytes_with_retries_spec720_only_on_oversize() {
        let orig = "https://multimedia.nt.qq.com.cn/download?appid=1406&fileid=abc&spec=0&rkey=rk";
        let downscaled =
            "https://multimedia.nt.qq.com.cn/download?appid=1406&fileid=abc&spec=720&rkey=rk";

        let mut seen = Vec::new();
        let bytes = fetch_url_bytes_with(orig, 1024, &Budget::unlimited(), |u, _| {
            seen.push(u.to_string());
            if u == orig {
                Err("响应体超过大小上限".to_string())
            } else {
                Ok(b"ok-720".to_vec())
            }
        })
        .unwrap();
        assert_eq!(bytes, b"ok-720");
        assert_eq!(seen, vec![orig.to_string(), downscaled.to_string()]);

        let mut seen_forbidden = Vec::new();
        let err = fetch_url_bytes_with(orig, 1024, &Budget::unlimited(), |u, _| {
            seen_forbidden.push(u.to_string());
            Err("抓取失败：HTTP 403".to_string())
        })
        .unwrap_err();
        assert_eq!(err, "fetch_http_status");
        assert_eq!(seen_forbidden, vec![orig.to_string()]);

        let both_err = fetch_url_bytes_with(orig, 1024, &Budget::unlimited(), |u, _| {
            if u == orig {
                Err("响应体超过大小上限".to_string())
            } else {
                Err("抓取失败：HTTP 404".to_string())
            }
        })
        .unwrap_err();
        assert_eq!(both_err, "fetch_body_too_large;spec720:fetch_http_status");
        assert!(!both_err.contains("rkey"));
        assert!(!both_forbidden_leaks(&both_err));
    }

    fn both_forbidden_leaks(s: &str) -> bool {
        s.contains("http://")
            || s.contains("https://")
            || s.contains("multimedia.nt.qq")
            || s.contains("fileid")
    }
}
