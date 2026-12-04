//! QQ voice core (ticket 21): the audio rules of the frozen JS `src/voice-core.js` and the voice
//! limits of `src/bridge.js`, without any HTTP or runtime-state dependency.
//!
//! External tools keep the JS contract: `ffprobe` (`FFPROBE_PATH` or PATH) writes its JSON to a
//! temporary file and `ffmpeg` (`FFMPEG_PATH`, `socialV2.voice.ffmpegPath` or PATH) writes a
//! processed copy for volume/loudness; both run without a console window and with null stdio.

use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Audio extensions the gateway takes directly (it converts to SILK itself).
pub const AUDIO_EXTS: [&str; 13] = [
    ".mp3", ".wav", ".ogg", ".oga", ".opus", ".m4a", ".aac", ".flac", ".amr", ".silk", ".slk", ".wma", ".spx",
];
pub const DEFAULT_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// QQ non-member duration ceiling, used for both the default and the configured upper bound.
pub const QQ_MAX_SECONDS: f64 = 60.0;
pub const VOLUME_MIN: f64 = 0.1;
pub const VOLUME_MAX: f64 = 4.0;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(120);

/// Node `path.extname` of the last path component.
pub fn extname(name: &str) -> &str {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(0) | None => "",
        Some(index) => &base[index..],
    }
}

pub fn is_audio_file(name: &str) -> bool {
    let ext = extname(name).to_lowercase();
    AUDIO_EXTS.contains(&ext.as_str())
}

/// QQ voice magic: `#!SILK_V3`, optionally after one 0x02 byte.
pub fn looks_like_silk(bytes: &[u8]) -> bool {
    let body = if bytes.first() == Some(&0x02) { &bytes[1..] } else { bytes };
    body.starts_with(b"#!SILK_V3")
}

/// JS `Number.prototype.toFixed` for a non-negative finite value: exact decimal rounding where an
/// exact tie rounds up (Rust's formatter rounds a tie to even).
pub(crate) fn js_to_fixed(value: f64, digits: usize) -> String {
    let exact = format!("{value:.60}");
    let (_, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let tail = fraction.get(digits..).unwrap_or("");
    let is_tie = tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0');
    let adjusted = if is_tie { f64::from_bits(value.to_bits() + 1) } else { value };
    format!("{adjusted:.digits$}")
}

pub fn format_bytes(bytes: f64) -> String {
    let v = if bytes.is_finite() && bytes != 0.0 { bytes } else { 0.0 };
    if v < 1024.0 {
        format!("{} B", crate::qq_tools::js_number(v))
    } else if v < 1024.0 * 1024.0 {
        format!("{} KB", js_to_fixed(v / 1024.0, 1))
    } else {
        format!("{} MB", js_to_fixed(v / 1024.0 / 1024.0, 2))
    }
}

pub fn format_duration(seconds: f64) -> String {
    let s = if seconds.is_finite() { seconds.round().max(0.0) as u64 } else { 0 };
    let (m, r) = (s / 60, s % 60);
    if m > 0 {
        format!("{m}分{r:02}秒")
    } else {
        format!("{r}秒")
    }
}

fn is_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF)
}

const HAN_ORDER: &str = include_str!("role_han_order.txt");

fn han_rank(c: char) -> u32 {
    static RANKS: std::sync::OnceLock<HashMap<char, u32>> = std::sync::OnceLock::new();
    let ranks = RANKS.get_or_init(|| HAN_ORDER.chars().enumerate().map(|(i, c)| (c, i as u32)).collect());
    ranks.get(&c).copied().unwrap_or(c as u32)
}

fn han_group_key(s: &str) -> Vec<(u8, u32)> {
    s.chars()
        .map(|c| {
            if is_han(c) {
                (2, han_rank(c))
            } else if c.is_alphabetic() {
                (3, c.to_lowercase().next().unwrap_or(c) as u32)
            } else if c.is_numeric() {
                (1, c as u32)
            } else {
                (0, c as u32)
            }
        })
        .collect()
}

fn latin_key(s: &str) -> Vec<(u8, char)> {
    s.chars()
        .map(|c| {
            let class = if c.is_alphabetic() {
                2
            } else if c.is_numeric() {
                1
            } else {
                0
            };
            (class, c.to_lowercase().next().unwrap_or(c))
        })
        .collect()
}

/// JS `a.localeCompare(b, 'zh-Hans-CN')` for library names: Han by pinyin first, then Latin.
pub fn compare_names(a: &str, b: &str) -> std::cmp::Ordering {
    let (ha, hb) = (a.chars().next().is_some_and(is_han), b.chars().next().is_some_and(is_han));
    if ha != hb {
        return if ha { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
    }
    if ha {
        return han_group_key(a)
            .cmp(&han_group_key(b))
            // same letters: lowercase first, as ICU's tertiary level does
            .then_with(|| b.cmp(a));
    }
    latin_key(a)
        .cmp(&latin_key(b))
        // same letters: lowercase first, as ICU's tertiary level does
        .then_with(|| b.cmp(a))
}

/// Normalize `.`/`..` without touching the filesystem (Node `path.resolve`).
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Windows `canonicalize` yields a `\\?\C:\...` verbatim path; the gateway wants the plain form.
pub fn plain_path(path: &Path) -> Result<String, String> {
    crate::subprocess::external_path(path)
}

/// Recursively list the audio files of a plain directory (`listAudioFiles`): hidden entries are
/// skipped, depth is limited to four directory levels, order is the library order.
pub fn list_audio_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(current: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(current) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            // Node's Dirent reports a symlink as neither file nor directory.
            if kind.is_dir() {
                walk(&path, depth + 1, out);
            } else if kind.is_file() && is_audio_file(&name) {
                out.push(path);
            }
        }
    }
    let root = normalize_lexically(dir);
    let mut out = Vec::new();
    walk(&root, 0, &mut out);
    out.sort_by(|a, b| {
        let rel = |p: &PathBuf| p.strip_prefix(&root).unwrap_or(p).to_string_lossy().replace('\\', "/");
        compare_names(&rel(a), &rel(b))
    });
    out
}

/// `safeJoinLibrary`: a library-relative path made absolute, refusing traversal and symlink escape.
pub fn safe_join_library(root: &Path, relative: &str) -> Option<PathBuf> {
    let root = normalize_lexically(root);
    let rel = relative.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let abs = normalize_lexically(&root.join(rel));
    if abs != root && !abs.starts_with(&root) {
        return None;
    }
    match (std::fs::canonicalize(&abs), std::fs::canonicalize(&root)) {
        (Ok(real), Ok(real_root)) => {
            if real != real_root && !real.starts_with(&real_root) {
                return None;
            }
            Some(real)
        }
        _ => Some(abs),
    }
}

/// `parseTargetKey`: `group:N` / `private:N` with N a positive integer without leading zero.
pub fn parse_target_key(key: &str) -> Option<(String, String)> {
    let key = key.trim();
    let (kind, id) = key.split_once(':')?;
    if (kind != "group" && kind != "private") || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) || id.starts_with('0') {
        return None;
    }
    Some((kind.to_string(), id.to_string()))
}

// ----- source resolution ---------------------------------------------------------------------------------

pub struct Resolved {
    pub path: Option<PathBuf>,
    pub via: String,
    pub candidates: Vec<PathBuf>,
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

/// `resolveAudioSource`: absolute path / `file://` -> relative to `cwd` -> the same name in the
/// library -> a missing extension filled in -> fuzzy library match by base name.
pub fn resolve_audio_source(input: &str, voice_dir: Option<&Path>, cwd: &Path) -> Resolved {
    let raw = input.trim();
    if raw.is_empty() {
        return Resolved { path: None, via: "empty".into(), candidates: vec![] };
    }
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let mut add = |path: PathBuf, via: &str| {
        let abs = if path.is_absolute() { normalize_lexically(&path) } else { normalize_lexically(&cwd.join(path)) };
        if !candidates.iter().any(|(p, _)| *p == abs) {
            candidates.push((abs, via.to_string()));
        }
    };
    let is_url = raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("file://");
    if is_url {
        let rest = &raw[7..];
        let path_part = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
        if let Some(mut decoded) = percent_decode(path_part.split(['?', '#']).next().unwrap_or("")) {
            let b = decoded.as_bytes();
            if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
                decoded.remove(0);
            }
            add(PathBuf::from(decoded), "file-url");
        }
    } else if Path::new(raw).has_root() || raw.starts_with('~') {
        if let Some(rest) = raw.strip_prefix('~') {
            let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
            add(PathBuf::from(home).join(rest.trim_start_matches(['/', '\\'])), "absolute");
        } else {
            add(PathBuf::from(raw), "absolute");
        }
    } else {
        add(cwd.join(raw), "cwd");
    }
    let dir = voice_dir.map(normalize_lexically);
    if let Some(dir) = &dir {
        if !Path::new(raw).has_root() && !is_url {
            add(dir.join(raw), "voice-dir");
        }
    }
    for (path, via) in &candidates {
        if is_file(path) {
            return Resolved { path: Some(path.clone()), via: via.clone(), candidates: vec![] };
        }
    }
    if extname(raw).is_empty() {
        for (path, via) in &candidates {
            for ext in AUDIO_EXTS {
                let with_ext = PathBuf::from(format!("{}{ext}", path.to_string_lossy()));
                if is_file(&with_ext) {
                    return Resolved { path: Some(with_ext), via: format!("{via}+ext"), candidates: vec![] };
                }
            }
        }
    }
    let mut fuzzy = Vec::new();
    if let Some(dir) = &dir {
        let want = base_name(raw).to_lowercase();
        let want_no_ext = strip_ext(&want);
        for file in list_audio_files(dir) {
            let base = base_name(&file.to_string_lossy()).to_lowercase();
            if base == want || strip_ext(&base) == want_no_ext {
                fuzzy.push(file);
            }
        }
    }
    Resolved { path: None, via: "not-found".into(), candidates: fuzzy }
}

pub fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// `name.replace(/\.[^.]+$/, '')`.
fn strip_ext(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[..i],
        _ => name,
    }
}

// ----- probing and inspection ----------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Inspect {
    pub ok: bool,
    pub size: Option<u64>,
    pub duration: Option<f64>,
    pub codec: String,
    pub sample_rate: f64,
    pub channels: f64,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

fn io_reason(program: &str, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => format!("spawn {program} ENOENT"),
        std::io::ErrorKind::PermissionDenied => format!("spawn {program} EACCES"),
        _ => error.to_string(),
    }
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{}-{:x}", std::process::id(), nanos / 1_000_000, nanos as u64 ^ (SEQ.fetch_add(1, Ordering::Relaxed) << 20))
}

enum Run {
    Exit(Option<i32>),
    SpawnFailed(std::io::Error),
    TimedOut,
}

/// Start a hidden child with null stdio and wait for it, killing it at the deadline.
fn run_tool(program: &str, args: &[String], timeout: Duration) -> Run {
    let external = |path: &str| crate::subprocess::external_path(path).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error));
    let (program, args) = match external(program).and_then(|program| args.iter().map(|arg| external(arg)).collect::<Result<Vec<_>, _>>().map(|args| (program, args))) {
        Ok(values) => values,
        Err(error) => return Run::SpawnFailed(error),
    };
    let mut command = crate::subprocess::command_without_console(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Run::SpawnFailed(error),
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Run::Exit(status.code()),
            Ok(None) => {}
            Err(error) => return Run::SpawnFailed(error),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Run::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub struct ProbeOk {
    pub duration: f64,
    pub codec: String,
    pub sample_rate: f64,
    pub channels: f64,
}

fn number_of(value: Option<&Value>) -> f64 {
    let n = match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if n.is_finite() {
        n
    } else {
        0.0
    }
}

enum ProbeError {
    SpawnFailed(String),
    Failed(String),
}

/// `probeAudio`: ffprobe's JSON goes through a temporary file (restricted sandboxes forbid pipes).
fn probe_audio_inner(file: &Path, ffprobe: &str, tmp_dir: Option<&Path>) -> Result<ProbeOk, ProbeError> {
    let mut dirs: Vec<PathBuf> = tmp_dir.map(Path::to_path_buf).into_iter().collect();
    dirs.push(std::env::temp_dir().join("voice-probe"));
    let dir = dirs
        .into_iter()
        .find(|d| std::fs::create_dir_all(d).is_ok() && std::fs::metadata(d).map(|m| !m.permissions().readonly()).unwrap_or(false))
        .ok_or_else(|| ProbeError::Failed("找不到可写入 ffprobe 输出的临时目录".to_string()))?;
    let out_file = dir.join(format!("p-{}.json", unique_suffix()));
    let args: Vec<String> = [
        "-v", "error", "-show_entries", "format=duration,format_name", "-show_entries",
        "stream=codec_name,codec_type,sample_rate,channels", "-of", "json", "-o",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([out_file.to_string_lossy().into_owned(), file.to_string_lossy().into_owned()])
    .collect();
    let result = (|| {
        let code = match run_tool(ffprobe, &args, PROBE_TIMEOUT) {
            Run::SpawnFailed(error) => return Err(ProbeError::SpawnFailed(format!("ffprobe 不可用：{}", io_reason(ffprobe, &error)))),
            Run::TimedOut => return Err(ProbeError::Failed("ffprobe 超时".to_string())),
            Run::Exit(code) => code.map(|c| c.to_string()).unwrap_or_else(|| "null".into()),
        };
        if code != "0" {
            return Err(ProbeError::Failed(format!("ffprobe 执行失败（退出码 {code}）")));
        }
        let raw = std::fs::read_to_string(&out_file)
            .map_err(|error| ProbeError::Failed(format!("ffprobe 未生成输出文件（退出码 {code}，{error}）")))?;
        if raw.trim().is_empty() {
            return Err(ProbeError::Failed(format!("ffprobe 结果为空（退出码 {code}）")));
        }
        let json: Value = serde_json::from_str(&raw).map_err(|error| ProbeError::Failed(format!("ffprobe 输出解析失败：{error}")))?;
        let duration = json.pointer("/format/duration").filter(|v| !v.is_null())
            .ok_or_else(|| ProbeError::Failed("ffprobe 缺少时长元数据（format.duration）".to_string()))?;
        let duration = match duration {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| ProbeError::Failed("ffprobe 时长元数据无效（需为有限正数）".to_string()))?;
        let audio = json
            .get("streams")
            .and_then(Value::as_array)
            .and_then(|streams| streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio")));
        let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
        Ok(ProbeOk {
            duration,
            codec: text(audio.and_then(|a| a.get("codec_name"))),
            sample_rate: number_of(audio.and_then(|a| a.get("sample_rate"))),
            channels: number_of(audio.and_then(|a| a.get("channels"))),
        })
    })();
    let _ = std::fs::remove_file(&out_file);
    result
}

/// Pure-Rust PCM WAV duration probe used only when `ffprobe` cannot be spawned.
pub fn probe_wav_pcm(file: &Path) -> Option<ProbeOk> {
    use std::io::{Read, Seek, SeekFrom};
    let mut input = std::fs::File::open(file).ok()?;
    let file_len = input.metadata().ok()?.len();
    if file_len < 12 {
        return None;
    }
    let mut riff = [0u8; 12];
    input.read_exact(&mut riff).ok()?;
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return None;
    }
    let riff_size = u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]) as u64;
    if riff_size < 4 {
        return None;
    }
    let riff_end = 8u64.checked_add(riff_size)?;
    if riff_end > file_len {
        return None;
    }
    let mut pos = 12u64;
    let mut fmt: Option<(u16, u32, u32, u16, u16)> = None;
    let mut data_bytes: Option<u64> = None;
    while pos + 8 <= riff_end {
        let mut header = [0u8; 8];
        input.read_exact(&mut header).ok()?;
        let chunk_id = [header[0], header[1], header[2], header[3]];
        let chunk_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
        let data_start = pos + 8;
        let data_end = data_start.checked_add(chunk_size)?;
        if data_end > riff_end {
            return None;
        }
        if &chunk_id == b"fmt " {
            if fmt.is_some() || chunk_size < 16 {
                return None;
            }
            let mut body = [0u8; 16];
            input.read_exact(&mut body).ok()?;
            let audio_format = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let byte_rate = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
            let block_align = u16::from_le_bytes([body[12], body[13]]);
            let bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
            if audio_format != 1
                || !(1..=8).contains(&channels)
                || sample_rate == 0
                || !matches!(bits_per_sample, 8 | 16 | 24 | 32)
            {
                return None;
            }
            let expected_block_align = channels.checked_mul(bits_per_sample / 8)?;
            let expected_byte_rate = sample_rate.checked_mul(u32::from(expected_block_align))?;
            if block_align != expected_block_align || byte_rate != expected_byte_rate {
                return None;
            }
            fmt = Some((channels, sample_rate, byte_rate, expected_block_align, bits_per_sample));
            if chunk_size > 16 {
                input.seek(SeekFrom::Start(data_end)).ok()?;
            }
        } else if &chunk_id == b"data" {
            if data_bytes.is_some() {
                return None;
            }
            data_bytes = Some(chunk_size);
            input.seek(SeekFrom::Start(data_end)).ok()?;
        } else {
            input.seek(SeekFrom::Start(data_end)).ok()?;
        }
        let pad = chunk_size % 2;
        let next = data_end.checked_add(pad)?;
        if next > riff_end {
            break;
        }
        if pad == 1 {
            input.seek(SeekFrom::Start(next)).ok()?;
        }
        pos = next;
    }
    let (channels, sample_rate, byte_rate, expected_block_align, bits_per_sample) = fmt?;
    let data_len = data_bytes.filter(|&n| n > 0 && n % u64::from(expected_block_align) == 0)?;
    let duration = data_len as f64 / byte_rate as f64;
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let codec = match bits_per_sample {
        8 => "pcm_u8",
        16 => "pcm_s16le",
        24 => "pcm_s24le",
        32 => "pcm_s32le",
        _ => "pcm",
    };
    Some(ProbeOk {
        duration,
        codec: codec.into(),
        sample_rate: sample_rate as f64,
        channels: channels as f64,
    })
}

pub fn ffprobe_path() -> String {
    std::env::var("FFPROBE_PATH").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "ffprobe".to_string())
}

/// Validate SILK v3 packets and report a safe duration upper bound, not a decoded duration.
/// Each packet holds up to five 20 ms frames; DTX packets also count as up to 100 ms.
fn probe_silk(file: &Path) -> Result<ProbeOk, String> {
    use std::io::{BufRead, Read};
    let parse = || -> Result<u64, String> {
        let input = std::fs::File::open(file).map_err(|e| format!("无法读取文件：{e}"))?;
        let mut input = std::io::BufReader::new(input);
        if input.fill_buf().map_err(|e| e.to_string())?.first() == Some(&0x02) {
            input.consume(1);
        }
        let mut header = [0; 9];
        input.read_exact(&mut header).map_err(|_| "文件头不完整".to_string())?;
        if &header != b"#!SILK_V3" {
            return Err("文件头不是 #!SILK_V3".into());
        }
        let mut packets = 0_u64;
        let mut payload = [0; i16::MAX as usize];
        while !input.fill_buf().map_err(|e| e.to_string())?.is_empty() {
            let mut length = [0; 2];
            input.read_exact(&mut length).map_err(|_| "帧长度不完整".to_string())?;
            let length = i16::from_le_bytes(length);
            // Standard SILK may end with -1; QQ files normally end after the last packet.
            if length == -1 && input.fill_buf().map_err(|e| e.to_string())?.is_empty() {
                break;
            }
            if length < 0 {
                return Err("帧长度无效".into());
            }
            // DTX silence has a zero-length payload but still occupies one packet.
            input.read_exact(&mut payload[..length as usize]).map_err(|_| "帧数据不完整".to_string())?;
            packets += 1;
        }
        if packets == 0 {
            return Err("没有音频帧".into());
        }
        Ok(packets)
    };
    let packets = parse().map_err(|reason| format!("SILK 格式无效：{reason}"))?;
    Ok(ProbeOk {
        duration: packets as f64 / 10.0,
        codec: "silk".into(),
        sample_rate: 0.0,
        channels: 0.0,
    })
}

/// `inspectAudio`: is this file fit to be sent as a QQ voice?
pub fn inspect_audio(file: &Path, max_bytes: u64, max_seconds: f64, ffprobe: &str) -> Inspect {
    let mut warnings = Vec::new();
    let meta = match std::fs::metadata(file) {
        Ok(meta) => meta,
        Err(error) => {
            return Inspect { error: Some(format!("无法读取音频文件：{error}")), ..Inspect::default() };
        }
    };
    if !meta.is_file() {
        return Inspect { error: Some("不是文件（目录？）".into()), ..Inspect::default() };
    }
    let size = meta.len();
    if size == 0 {
        return Inspect { error: Some("文件为空".into()), ..Inspect::default() };
    }
    if size > max_bytes {
        return Inspect {
            size: Some(size),
            error: Some(format!("文件过大（{} > 上限 {}）", format_bytes(size as f64), format_bytes(max_bytes as f64))),
            ..Inspect::default()
        };
    }
    let name = file.to_string_lossy();
    if !is_audio_file(&name) {
        let ext = extname(&name);
        warnings.push(format!("扩展名 {} 非常见音频后缀，将由网关尝试识别", if ext.is_empty() { "(无)" } else { ext }));
    }
    let lower_ext = extname(&name).to_lowercase();
    let is_silk = lower_ext == ".silk" || lower_ext == ".slk";
    let is_wav = lower_ext == ".wav";
    let probe = if is_silk {
        probe_silk(file)
    } else {
        match probe_audio_inner(file, ffprobe, None) {
            Ok(probe) => Ok(probe),
            Err(ProbeError::SpawnFailed(reason)) if is_wav => probe_wav_pcm(file).ok_or(reason),
            Err(ProbeError::SpawnFailed(reason) | ProbeError::Failed(reason)) => Err(reason),
        }
    };
    let probe = match probe {
        Ok(probe) => probe,
        Err(reason) => {
            return Inspect { size: Some(size), warnings, error: Some(format!("无法确定音频时长：{reason}")), ..Inspect::default() };
        }
    };
    if probe.duration > max_seconds {
        let error = if is_silk {
            "SILK 文件时长无法确认，请改用 mp3/wav/ogg 等常见格式".to_string()
        } else {
            format!("时长 {} 超过上限 {}", format_duration(probe.duration), format_duration(max_seconds))
        };
        return Inspect {
            size: Some(size),
            duration: Some(probe.duration),
            codec: probe.codec,
            error: Some(error),
            ..Inspect::default()
        };
    }
    if probe.duration > 60.0 {
        warnings.push(format!("音频时长 {} 较长，QQ 端将展示为长语音", format_duration(probe.duration)));
    }
    if probe.codec.is_empty() {
        warnings.push("未检测到音频流，网关可能无法完成转码".into());
    }
    Inspect {
        ok: true,
        size: Some(size),
        duration: Some(probe.duration),
        codec: probe.codec,
        sample_rate: probe.sample_rate,
        channels: probe.channels,
        warnings,
        error: None,
    }
}

/// `describeAudio`.
pub fn describe_audio(info: &Inspect) -> String {
    let mut parts = Vec::new();
    if let Some(d) = info.duration.filter(|d| *d != 0.0) {
        parts.push(format_duration(d));
    }
    if let Some(s) = info.size.filter(|s| *s != 0) {
        parts.push(format_bytes(s as f64));
    }
    if !info.codec.is_empty() {
        parts.push(info.codec.clone());
    }
    if info.sample_rate != 0.0 {
        parts.push(format!("{}kHz", js_to_fixed(info.sample_rate / 1000.0, 1)));
    }
    if info.channels != 0.0 {
        parts.push(if info.channels == 1.0 { "单声道".to_string() } else { format!("{}声道", crate::qq_tools::js_number(info.channels)) });
    }
    if parts.is_empty() {
        "未知音频".to_string()
    } else {
        parts.join(" · ")
    }
}

/// A JSON number the way JS serializes it (an integral double has no fraction).
pub fn json_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9.0e15 {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
    }
}

// ----- volume and loudness -----------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Loudness {
    Number(f64),
    Name(String),
}

#[derive(Debug, Clone)]
pub struct AudioOptions {
    /// `Number(volume)`; `volume_text` is `String(volume)` for the error message.
    pub volume: f64,
    pub volume_text: String,
    pub normalize: bool,
    pub loudness: Loudness,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub volume: f64,
    pub loudness: Option<f64>,
}

/// `resolveAudioProcessing`: loudness normalization wins over a gain factor.
pub fn resolve_audio_processing(options: &AudioOptions) -> Result<Plan, String> {
    if options.normalize {
        return match &options.loudness {
            Loudness::Number(n) => {
                if !n.is_finite() || *n < -40.0 || *n > -5.0 {
                    Err(format!("目标响度须介于 -40 至 -5 LUFS，当前为 {}", crate::qq_tools::js_number(*n)))
                } else {
                    Ok(Plan { volume: 1.0, loudness: Some(*n) })
                }
            }
            Loudness::Name(name) => {
                let target = match name.as_str() {
                    "quiet" => -20.0,
                    "normal" => -16.0,
                    "loud" => -13.0,
                    _ => {
                        return Err(format!(
                            "不支持的响度预设「{name}」（可用 quiet / normal / loud，或直接传入 -40~-5 的 LUFS 数值）"
                        ))
                    }
                };
                Ok(Plan { volume: 1.0, loudness: Some(target) })
            }
        };
    }
    let v = options.volume;
    if !v.is_finite() {
        return Err(format!("音量参数须为有效数字，当前收到「{}」", options.volume_text));
    }
    if !(VOLUME_MIN..=VOLUME_MAX).contains(&v) {
        return Err(format!(
            "音量倍率限制为 {}~{}（1.0 表示原音量），当前收到 {}",
            crate::qq_tools::js_number(VOLUME_MIN),
            crate::qq_tools::js_number(VOLUME_MAX),
            crate::qq_tools::js_number(v)
        ));
    }
    Ok(Plan { volume: v, loudness: None })
}

/// `resolveFfmpeg`: an existing configured file, else an existing `FFMPEG_PATH`, else the bare command.
pub fn resolve_ffmpeg(configured: Option<&str>) -> String {
    let env = std::env::var("FFMPEG_PATH").ok();
    for candidate in [configured.map(str::to_string), env].into_iter().flatten().filter(|c| !c.is_empty()) {
        if is_file(Path::new(&candidate)) {
            return candidate;
        }
    }
    "ffmpeg".to_string()
}

pub struct Processed {
    pub path: PathBuf,
    pub converted: bool,
    pub volume: f64,
    pub loudness: Option<f64>,
    pub mode: &'static str,
    pub detail: String,
}

/// `processAudioVolume`: the original file when nothing changes, else an ffmpeg-made temp copy
/// the caller must delete (`converted`).
pub fn process_audio_volume(file: &Path, plan: &Plan, ffmpeg_configured: Option<&str>) -> Result<Processed, String> {
    if plan.loudness.is_none() && (plan.volume - 1.0).abs() < 1e-9 {
        return Ok(Processed {
            path: file.to_path_buf(),
            converted: false,
            volume: 1.0,
            loudness: None,
            mode: "original",
            detail: "原始音量".into(),
        });
    }
    let ffmpeg = resolve_ffmpeg(ffmpeg_configured);
    let dir = std::env::temp_dir().join("voice-processed");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let name = file.to_string_lossy();
    let ext = extname(&name).to_string();
    let mut out_path = dir.join(format!("vol-{}{}", unique_suffix(), if ext.is_empty() { ".wav" } else { &ext }));
    let filter = match plan.loudness {
        Some(target) => format!("loudnorm=I={}:TP=-1.5:LRA=11", crate::qq_tools::js_number(target)),
        None => format!("volume={}", crate::qq_tools::js_number(plan.volume)),
    };
    let args_for = |out: &Path| -> Vec<String> {
        ["-hide_banner", "-loglevel", "error", "-y", "-i"]
            .iter()
            .map(|s| s.to_string())
            .chain([name.to_string(), "-af".to_string(), filter.clone(), "-ac".to_string(), "1".to_string(), out.to_string_lossy().into_owned()])
            .collect()
    };
    enum Outcome {
        Code(Option<i32>),
        Error(String),
    }
    let run = |out: &Path, first: bool| -> Outcome {
        match run_tool(&ffmpeg, &args_for(out), FFMPEG_TIMEOUT) {
            Run::Exit(code) => Outcome::Code(code),
            Run::TimedOut => Outcome::Error("ffmpeg 超时".into()),
            Run::SpawnFailed(error) if first && error.kind() == std::io::ErrorKind::NotFound => Outcome::Error(
                "本机找不到 ffmpeg 转码程序（请在环境变量或配置中指明可用路径）".into(),
            ),
            Run::SpawnFailed(error) => Outcome::Error(format!("ffmpeg 不可用：{}", io_reason(&ffmpeg, &error))),
        }
    };
    let mut leftovers = vec![out_path.clone()];
    let mut result = run(&out_path, true);
    let failed = |result: &Outcome, out: &Path| !matches!(result, Outcome::Code(Some(0))) || !out.exists();
    if failed(&result, &out_path) && !ext.is_empty() && ext.to_lowercase() != ".wav" {
        // The original extension may have no encoder (.amr/.silk are read-only): retry as wav.
        let wav = out_path.with_extension("wav");
        leftovers.push(wav.clone());
        let retry = run(&wav, false);
        if matches!(retry, Outcome::Code(Some(0))) && wav.exists() {
            out_path = wav;
        }
        result = retry;
    }
    let cleanup = |keep: Option<&Path>| {
        for path in &leftovers {
            if Some(path.as_path()) != keep {
                let _ = std::fs::remove_file(path);
            }
        }
    };
    match result {
        Outcome::Error(message) => {
            cleanup(None);
            return Err(message);
        }
        Outcome::Code(code) if !matches!(code, Some(0)) || !out_path.exists() => {
            cleanup(None);
            return Err(format!("ffmpeg 音量转码异常（退出码 {}）", code.map(|c| c.to_string()).unwrap_or_else(|| "null".into())));
        }
        Outcome::Code(_) => {}
    }
    if std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0) == 0 {
        cleanup(None);
        return Err("ffmpeg 生成的音频为空文件，请检查源音频是否损坏".into());
    }
    cleanup(Some(&out_path));
    let detail = match plan.loudness {
        Some(target) => format!("响度均衡模式（目标 {} LUFS）", crate::qq_tools::js_number(target)),
        None if plan.volume > 1.0 => format!("音量提升至 {}%", (plan.volume * 100.0).round() as i64),
        None => format!("音量压低至 {}%", (plan.volume * 100.0).round() as i64),
    };
    Ok(Processed {
        path: out_path,
        converted: true,
        volume: plan.volume,
        loudness: plan.loudness,
        mode: if plan.loudness.is_some() { "loudnorm" } else { "volume" },
        detail,
    })
}

// ----- send budget ---------------------------------------------------------------------------------------------

fn budgets() -> &'static Mutex<HashMap<String, Vec<i64>>> {
    static BUDGETS: std::sync::OnceLock<Mutex<HashMap<String, Vec<i64>>>> = std::sync::OnceLock::new();
    BUDGETS.get_or_init(Default::default)
}

/// `voiceBudgetCheck`: checks only; the quota is spent by `budget_commit` after a send.
pub fn budget_check(scope: &str, now: i64, per_minute: f64, per_hour: f64) -> Result<(), String> {
    let map = budgets().lock().unwrap_or_else(|p| p.into_inner());
    let bucket = map.get(scope).cloned().unwrap_or_default();
    let in_minute = bucket.iter().filter(|t| now - **t < 60_000).count() as f64;
    let in_hour = bucket.iter().filter(|t| now - **t < 3_600_000).count() as f64;
    if per_minute > 0.0 && in_minute + 1.0 > per_minute {
        return Err(format!("已达每分钟语音配额上限（{} 条），请稍后重试", crate::qq_tools::js_number(per_minute)));
    }
    if per_hour > 0.0 && in_hour + 1.0 > per_hour {
        return Err(format!("已达每小时语音配额上限（{} 条），请稍后重试", crate::qq_tools::js_number(per_hour)));
    }
    Ok(())
}

/// `voiceBudgetCommit`: spend one slot (older than an hour are dropped).
pub fn budget_commit(scope: &str, at: i64) {
    let mut map = budgets().lock().unwrap_or_else(|p| p.into_inner());
    let bucket = map.entry(scope.to_string()).or_default();
    bucket.retain(|t| at - *t < 3_600_000);
    bucket.push(at);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_js_including_exact_ties() {
        assert_eq!(format_bytes(512.0), "512 B");
        assert_eq!(format_bytes(2048.0), "2.0 KB");
        // 1280 / 1024 = 1.25 is an exact tie: JS toFixed rounds it up, Rust's {:.1} would give 1.2.
        assert_eq!(format_bytes(1280.0), "1.3 KB");
        assert_eq!(format_bytes(3.0 * 1024.0 * 1024.0), "3.00 MB");
        assert_eq!(format_duration(45.0), "45秒");
        assert_eq!(format_duration(95.0), "1分35秒");
        assert_eq!(format_duration(12.5), "13秒");
        assert_eq!(format_duration(f64::NAN), "0秒");
    }

    #[test]
    fn extensions_and_target_keys_follow_the_baseline() {
        assert!(is_audio_file("a.mp3") && is_audio_file("A.WAV") && is_audio_file("x.silk") && is_audio_file("y.spx"));
        assert!(!is_audio_file("a.txt") && !is_audio_file("a") && !is_audio_file(".mp3"));
        assert_eq!(parse_target_key(" group:123 "), Some(("group".into(), "123".into())));
        assert_eq!(parse_target_key("private:456"), Some(("private".into(), "456".into())));
        for bad in ["123", "group:abc", "group:0", "group:007", "friend:1", "group:"] {
            assert_eq!(parse_target_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn library_join_refuses_traversal_and_keeps_inside_paths() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("voice-join-{}", unique_suffix())));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.mp3"), b"x").unwrap();
        assert!(safe_join_library(&root, "sub/a.mp3").is_some());
        assert!(safe_join_library(&root, "/sub\\a.mp3").is_some(), "leading slash and backslashes are normalized");
        assert!(safe_join_library(&root, "../x.mp3").is_none());
        assert!(safe_join_library(&root, "sub/../../x.mp3").is_none());
        assert!(safe_join_library(&root, "").is_none());
        #[cfg(unix)]
        {
            let outside = crate::install_root::development_root(std::env::temp_dir().join(format!("voice-out-{}", unique_suffix())));
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("s.mp3"), b"x").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            assert!(safe_join_library(&root, "link/s.mp3").is_none(), "symlink escape is refused");
            let _ = std::fs::remove_dir_all(&outside);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn processing_validation_messages_match_the_baseline() {
        let options = |volume: f64, text: &str, normalize: bool, loudness: Loudness| AudioOptions {
            volume,
            volume_text: text.into(),
            normalize,
            loudness,
        };
        assert_eq!(
            resolve_audio_processing(&options(2.0, "2", false, Loudness::Name("normal".into()))),
            Ok(Plan { volume: 2.0, loudness: None })
        );
        assert_eq!(resolve_audio_processing(&options(9.0, "9", false, Loudness::Name("normal".into()))).unwrap_err(), "音量倍率限制为 0.1~4（1.0 表示原音量），当前收到 9");
        assert_eq!(resolve_audio_processing(&options(f64::NAN, "loud", false, Loudness::Name("normal".into()))).unwrap_err(), "音量参数须为有效数字，当前收到「loud」");
        assert_eq!(
            resolve_audio_processing(&options(1.0, "1", true, Loudness::Name("loud".into()))),
            Ok(Plan { volume: 1.0, loudness: Some(-13.0) })
        );
        assert_eq!(resolve_audio_processing(&options(1.0, "1", true, Loudness::Number(-18.0))), Ok(Plan { volume: 1.0, loudness: Some(-18.0) }));
        assert_eq!(resolve_audio_processing(&options(1.0, "1", true, Loudness::Number(-3.0))).unwrap_err(), "目标响度须介于 -40 至 -5 LUFS，当前为 -3");
    }

    #[test]
    fn budget_check_does_not_spend_and_commit_does() {
        let scope = format!("unit-{}", unique_suffix());
        let now = 1_000_000;
        assert!(budget_check(&scope, now, 1.0, 10.0).is_ok());
        assert!(budget_check(&scope, now, 1.0, 10.0).is_ok(), "checking is free");
        budget_commit(&scope, now);
        assert_eq!(budget_check(&scope, now + 1, 1.0, 10.0).unwrap_err(), "已达每分钟语音配额上限（1 条），请稍后重试");
        assert!(budget_check(&scope, now + 60_001, 1.0, 10.0).is_ok(), "a minute later the slot is free");
        assert_eq!(budget_check(&scope, now + 60_001, 0.0, 1.0).unwrap_err(), "已达每小时语音配额上限（1 条），请稍后重试");
        assert!(budget_check(&scope, now + 1, 0.0, 0.0).is_ok(), "zero means unlimited");
    }

    #[test]
    fn plain_path_converts_drive_and_unc_paths_for_external_tools() {
        assert_eq!(plain_path(Path::new(r"\\?\C:\a\b.mp3")).unwrap(), r"C:\a\b.mp3");
        assert_eq!(plain_path(Path::new(r"\\?\UNC\host\share\b.mp3")).unwrap(), r"\\host\share\b.mp3");
        assert_eq!(plain_path(Path::new("/tmp/a.mp3")).unwrap(), "/tmp/a.mp3");
    }

    #[test]
    fn silk_magic_detection() {
        assert!(looks_like_silk(b"#!SILK_V3") && looks_like_silk(b"\x02#!SILK_V3"));
        assert!(!looks_like_silk(b"\x03#!SILK_V3") && !looks_like_silk(b"#!SILK") && !looks_like_silk(b""));
    }

    #[test]
    fn voice_names_sort_han_first_by_pinyin_then_latin_case_insensitively() {
        let mut names = vec!["crlf", "Beta", "alpha", "新语音", "测试语音", "10x"];
        names.sort_by(|a, b| compare_names(a, b));
        assert_eq!(names, vec!["测试语音", "新语音", "10x", "alpha", "Beta", "crlf"]);
    }

    #[test]
    fn han_names_follow_the_node_icu_zh_cn_order_on_every_platform() {
        let expected = [
            "阿", "啊", "艾", "爱", "白", "测 x", "测-x", "测1", "测试", "测试10", "测试2", "测试角色", "测a", "测A",
            "龘", "二", "角色二", "角色一", "角色a", "角色B", "鲸", "李四", "龙", "哦", "三", "十", "王五", "小鲸", "小鲸鱼",
            "新角色", "行", "一", "乙", "银行", "张三", "长", "长城", "赵六", "中", "重", "㐀",
        ];
        let mut names: Vec<&str> = expected.iter().rev().copied().collect();
        names.sort_by(|a, b| compare_names(a, b));
        assert_eq!(names, expected);
    }

    fn pcm_wav(sample_rate: u32, channels: u16, bits_per_sample: u16, audio_format: u16, data_bytes: usize, extra_junk: bool) -> Vec<u8> {
        let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = channels * (bits_per_sample / 8);
        let junk_len = if extra_junk { 6usize } else { 0usize };
        let junk_chunk = if extra_junk { 8 + junk_len } else { 0 };
        let riff_size = 4 + junk_chunk + 24 + 8 + data_bytes;
        let mut out = Vec::with_capacity(8 + riff_size);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(riff_size as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        if extra_junk {
            out.extend_from_slice(b"JUNK");
            out.extend_from_slice(&(junk_len as u32).to_le_bytes());
            out.extend_from_slice(&[0u8; 6]);
        }
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&audio_format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
        out.resize(out.len() + data_bytes, 0);
        out
    }

    #[test]
    fn wav_pcm_fallback_proves_duration_only_when_ffprobe_cannot_spawn() {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!("voice-wav-{}", unique_suffix())));
        std::fs::create_dir_all(&dir).unwrap();
        let valid_wav = dir.join("ok.wav");
        // 16 kHz, 1 channel, 16-bit PCM => 32000 bytes/sec => 16000 bytes = 0.5 s
        std::fs::write(&valid_wav, pcm_wav(16_000, 1, 16, 1, 16_000, true)).unwrap();

        let info = inspect_audio(&valid_wav, 1_000_000, 60.0, "missing-ffprobe-binary-193");
        assert!(info.ok, "valid PCM .wav should inspect ok when ffprobe cannot spawn: {:?}", info.error);
        assert_eq!(info.duration, Some(0.5));
        assert_eq!(info.sample_rate, 16_000.0);
        assert_eq!(info.channels, 1.0);
        assert_eq!(info.codec, "pcm_s16le");

        // Duration limit still enforced on WAV fallback.
        let too_long = inspect_audio(&valid_wav, 1_000_000, 0.25, "missing-ffprobe-binary-193");
        assert!(!too_long.ok);
        assert!(too_long.error.as_deref().unwrap_or("").contains("超过上限"));

        // Non-PCM (IEEE float = 3), zero-data, invalid header, and non-.wav extensions fail closed.
        let float_wav = dir.join("float.wav");
        std::fs::write(&float_wav, pcm_wav(16_000, 1, 32, 3, 16_000, false)).unwrap();
        assert!(probe_wav_pcm(&float_wav).is_none());
        assert!(!inspect_audio(&float_wav, 1_000_000, 60.0, "missing-ffprobe-binary-193").ok);

        let empty_data_wav = dir.join("empty-data.wav");
        std::fs::write(&empty_data_wav, pcm_wav(16_000, 1, 16, 1, 0, false)).unwrap();
        assert!(probe_wav_pcm(&empty_data_wav).is_none());
        assert!(!inspect_audio(&empty_data_wav, 1_000_000, 60.0, "missing-ffprobe-binary-193").ok);

        let corrupt_wav = dir.join("corrupt.wav");
        std::fs::write(&corrupt_wav, b"RIFF\x10\x00\x00\x00WAVEfmt ").unwrap();
        assert!(probe_wav_pcm(&corrupt_wav).is_none());
        assert!(!inspect_audio(&corrupt_wav, 1_000_000, 60.0, "missing-ffprobe-binary-193").ok);

        let disguised_mp3 = dir.join("wav-bytes.mp3");
        std::fs::write(&disguised_mp3, pcm_wav(16_000, 1, 16, 1, 16_000, false)).unwrap();
        assert!(!inspect_audio(&disguised_mp3, 1_000_000, 60.0, "missing-ffprobe-binary-193").ok);

        // When a binary DOES spawn and exits non-zero (not SpawnFailed), never fall back.
        let mut cmd_probe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        if let Some(stripped) = cmd_probe.strip_prefix(r"\\?\") {
            cmd_probe = stripped.to_string();
        }
        // Running a non-existent sub-test / unknown flag on the test binary returns non-zero exit (not SpawnFailed).
        let spawned_fail = inspect_audio(&valid_wav, 1_000_000, 60.0, &cmd_probe);
        assert!(!spawned_fail.ok, "non-zero ffprobe exit must not fall back to probe_wav_pcm");
        assert!(spawned_fail.error.as_deref().unwrap_or("").contains("ffprobe 执行失败"), "{:?}", spawned_fail.error);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_pcm_rejects_tampered_header_and_truncated_frames() {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!("voice-wav-strict-{}", unique_suffix())));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Tampered byte_rate (fmt bytes 28..32 in standard header -> body[8..12]).
        let mut bad_byte_rate = pcm_wav(16_000, 1, 16, 1, 16_000, false);
        bad_byte_rate[28..32].copy_from_slice(&1_000u32.to_le_bytes());
        let p1 = dir.join("bad-byte-rate.wav");
        std::fs::write(&p1, &bad_byte_rate).unwrap();
        assert!(probe_wav_pcm(&p1).is_none(), "tampered byte_rate must be rejected");

        // 2. Mismatched block_align (fmt body[12..14], offset 32..34).
        let mut bad_align = pcm_wav(16_000, 1, 16, 1, 16_000, false);
        bad_align[32..34].copy_from_slice(&4u16.to_le_bytes());
        let p2 = dir.join("bad-align.wav");
        std::fs::write(&p2, &bad_align).unwrap();
        assert!(probe_wav_pcm(&p2).is_none(), "mismatched block_align must be rejected");

        // 3. Unsupported bits_per_sample (12, 0).
        for bits in [12u16, 0u16] {
            let mut bad_bits = pcm_wav(16_000, 1, 16, 1, 16_000, false);
            bad_bits[34..36].copy_from_slice(&bits.to_le_bytes());
            let p = dir.join(format!("bad-bits-{bits}.wav"));
            std::fs::write(&p, &bad_bits).unwrap();
            assert!(probe_wav_pcm(&p).is_none(), "unsupported bits_per_sample={bits} must be rejected");
        }

        // 4. Truncated frame data_len (stereo 16-bit => block_align=4, data_len=15_999).
        let truncated = pcm_wav(16_000, 2, 16, 1, 15_999, false);
        let p4 = dir.join("truncated-frame.wav");
        std::fs::write(&p4, &truncated).unwrap();
        assert!(probe_wav_pcm(&p4).is_none(), "truncated frame data_len must be rejected");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
