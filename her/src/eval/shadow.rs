//! Local deterministic Windows ~200-turn Shadow run evaluator (`her-cli eval shadow`, #36).
//! Replays past incoming turns against a throwaway copy of `memory.db` and `config.json` using
//! loopback fake model and OneBot servers: zero cloud egress, zero QQ sends, and strict
//! sparse-only (`slice-1`) recall without mutating `--runtime-root`.

use super::{load_effective_config_readonly, validate_eval_root};
use crate::config::Mode;
use crate::conversation_state::ConversationState;
use crate::faithfulness_eval::{FaithfulnessThresholds, ShadowRunThresholds};
use crate::runtime::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const USAGE: &str = "\
usage: her-cli eval shadow --runtime-root <root> --history <file.jsonl> [--persona <file.json>] [--thresholds <file.json>] [--turns <N=200>] [--private-target <N=80>] [--group-target <N=120>] [--spot-check-out <file.json>] [--json]";

const DEFAULT_TURNS: usize = 200;
const DEFAULT_PRIVATE_TARGET: usize = 80;
const DEFAULT_GROUP_TARGET: usize = 120;
const MAX_SPOT_CHECK_SAMPLES: usize = 20;
const MIN_PRIVATE_SNIPPET_CHARS: usize = 8;
const SHADOW_MODEL_ID: &str = "shadow-eval-model";
const SHADOW_API_KEY: &str = "shadow-eval-key";
const SHADOW_BOT_ID: &str = "9001";

static SHADOW_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct ShadowOptions {
    pub runtime_root: PathBuf,
    pub history_path: PathBuf,
    pub persona_path: Option<PathBuf>,
    pub thresholds_path: Option<PathBuf>,
    pub turns: usize,
    pub private_target: usize,
    pub group_target: usize,
    pub spot_check_out: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowRunReport {
    pub ok: bool,
    pub thresholds_version: u32,
    pub approval_status: String,
    pub recall_mode: String,
    pub turns_selected: usize,
    pub turns_replayed: usize,
    pub private_turns: usize,
    pub group_turns: usize,
    pub skipped_history_lines: usize,
    pub migration_status: String,
    pub migrated_cards: usize,
    pub private_leak_patterns: usize,
    pub qq_sends: usize,
    pub scope_leaks: usize,
    pub identity_drops: usize,
    pub unexpected_deferrals: usize,
    pub duplicate_recalls_per_gen: usize,
    pub max_recalled_items_seen: usize,
    pub legacy_hit_turns: usize,
    pub legacy_total_hits: usize,
    pub new_hit_turns: usize,
    pub new_total_hits: usize,
    pub strict_recall_gain_over_legacy: bool,
    pub spot_check_count: usize,
    pub failures: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpotCheckHit {
    id: i64,
    kind: String,
    scope: String,
    content: String,
    score: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpotCheckSample {
    conversation_kind: String,
    query: String,
    legacy_hit_count: usize,
    slice1_hits: Vec<SpotCheckHit>,
}

#[derive(Clone, Debug)]
struct HistoryTurn {
    line_idx: usize,
    conv: String,
    is_private: bool,
    sender_id: String,
    sender_name: String,
    time_ms: i64,
    plain: String,
}

struct DisposableShadowRoot {
    path: PathBuf,
}

impl DisposableShadowRoot {
    fn create() -> Result<Self, String> {
        let seq = SHADOW_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "her-shadow-eval-{}-{seq}",
            std::process::id()
        ));
        if let Ok(install) = crate::install_root::InstallRoot::configured() {
            install.check_development(&root)?;
        }
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)
            .map_err(|e| format!("failed to create disposable shadow root: {e}"))?;
        let canonical = fs::canonicalize(&root)
            .map_err(|e| format!("failed to canonicalize disposable shadow root: {e}"))?;
        if let Ok(install) = crate::install_root::InstallRoot::configured() {
            install.check_development(&canonical)?;
        }
        Ok(Self { path: canonical })
    }
}

impl Drop for DisposableShadowRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ShadowServers {
    model_url: String,
    onebot_url: String,
    model_requests: Arc<Mutex<Vec<String>>>,
    qq_sends: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl ShadowServers {
    fn captured_len(&self) -> usize {
        self.model_requests
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    fn captured_since(&self, start: usize) -> Vec<String> {
        let guard = self.model_requests.lock().unwrap_or_else(|p| p.into_inner());
        guard.get(start..).unwrap_or(&[]).to_vec()
    }
}

impl Drop for ShadowServers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

async fn read_http_request(socket: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
            Ok(Ok(n)) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 4 * 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
        .min(8 * 1024 * 1024);
    while buf.len() < header_end + content_len {
        let n = match tokio::time::timeout(Duration::from_secs(5), socket.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
            Ok(Ok(n)) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();
    Some((path, body))
}

async fn write_http_json(socket: &mut TcpStream, status: u16, body: &str) {
    let reply = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(reply.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn write_model_sse(socket: &mut TcpStream, model: &str, text: &str) {
    let c1 = json!({
        "id": "shadow-eval-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
    });
    let c2 = json!({
        "id": "shadow-eval-1",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 1200,
            "completion_tokens": 4,
            "total_tokens": 1204
        }
    });
    let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let _ = socket.write_all(reply.as_bytes()).await;
    let _ = socket.shutdown().await;
}

fn extract_messages_joined_text(body: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if let Some(s) = msg.get("content").and_then(Value::as_str) {
                parts.push(s.to_string());
            } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                for item in arr {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
            }
        }
    }
    parts.join("\n")
}

async fn start_shadow_servers() -> Result<ShadowServers, String> {
    let model_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind shadow model listener failed: {e}"))?;
    let model_port = model_listener
        .local_addr()
        .map_err(|e| format!("shadow model addr failed: {e}"))?
        .port();

    let onebot_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind shadow onebot listener failed: {e}"))?;
    let onebot_port = onebot_listener
        .local_addr()
        .map_err(|e| format!("shadow onebot addr failed: {e}"))?
        .port();

    let model_requests = Arc::new(Mutex::new(Vec::new()));
    let qq_sends = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    {
        let reqs = Arc::clone(&model_requests);
        let stop_flag = Arc::clone(&stop);
        tokio::spawn(async move {
            while !stop_flag.load(Ordering::SeqCst) {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), model_listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    continue;
                };
                let reqs = Arc::clone(&reqs);
                tokio::spawn(async move {
                    let Some((_, raw_body)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    let body: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
                    let model = body
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or(SHADOW_MODEL_ID)
                        .to_string();
                    let joined = extract_messages_joined_text(&body);
                    reqs.lock().unwrap_or_else(|p| p.into_inner()).push(joined);
                    write_model_sse(&mut socket, &model, "[SILENT]").await;
                });
            }
        });
    }

    {
        let sends = Arc::clone(&qq_sends);
        let stop_flag = Arc::clone(&stop);
        tokio::spawn(async move {
            while !stop_flag.load(Ordering::SeqCst) {
                let accepted =
                    tokio::time::timeout(Duration::from_millis(50), onebot_listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    continue;
                };
                let sends = Arc::clone(&sends);
                tokio::spawn(async move {
                    let Some((path, _)) = read_http_request(&mut socket).await else {
                        return;
                    };
                    let clean_path = path.split('?').next().unwrap_or(&path);
                    if matches!(
                        clean_path,
                        "/send_private_msg" | "/send_group_msg" | "/send_msg"
                    ) {
                        sends.fetch_add(1, Ordering::SeqCst);
                    }
                    let reply =
                        json!({"status": "ok", "retcode": 0, "data": {"message_id": 9100}})
                            .to_string();
                    write_http_json(&mut socket, 200, &reply).await;
                });
            }
        });
    }

    Ok(ShadowServers {
        model_url: format!("http://127.0.0.1:{model_port}"),
        onebot_url: format!("http://127.0.0.1:{onebot_port}"),
        model_requests,
        qq_sends,
        stop,
    })
}

fn ensure_plain_file(path: &Path, label: &str) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| format!("{label} file is unavailable: {}", path.display()))?;
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return Err(format!("{label} must be an ordinary file (not a link)"));
    }
    fs::canonicalize(path).map_err(|_| format!("failed to canonicalize {label}"))
}

fn ensure_safe_output_path(path: &Path) -> Result<PathBuf, String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(path)
    };
    if let Ok(install) = crate::install_root::InstallRoot::configured() {
        install.check_development(&abs)?;
    }
    Ok(abs)
}

fn load_thresholds(path: Option<&Path>) -> Result<FaithfulnessThresholds, String> {
    let thresholds = match path {
        Some(p) => {
            let resolved = ensure_plain_file(p, "thresholds")?;
            let raw = fs::read_to_string(&resolved)
                .map_err(|e| format!("failed to read thresholds file: {e}"))?;
            serde_json::from_str::<FaithfulnessThresholds>(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| format!("invalid thresholds JSON: {e}"))?
        }
        None => crate::faithfulness_eval::load_default_thresholds()?,
    };
    if thresholds.approval_status != "owner-approved" {
        return Err(format!(
            "refusing shadow run: thresholds approvalStatus must be 'owner-approved', got '{}'",
            thresholds.approval_status
        ));
    }
    if thresholds.shadow_run.is_none() {
        return Err("refusing shadow run: thresholds file lacks shadowRun section".to_string());
    }
    Ok(thresholds)
}

fn load_persona_doc(path: Option<&Path>) -> Result<Value, String> {
    let raw = match path {
        Some(p) => {
            let resolved = ensure_plain_file(p, "persona")?;
            fs::read_to_string(&resolved).map_err(|e| format!("failed to read persona file: {e}"))?
        }
        None => include_str!("../../tests/fixtures/persona/xiaojingyu-v1.json").to_string(),
    };
    let doc: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid persona JSON: {e}"))?;
    let name = doc["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "persona JSON missing non-empty name".to_string())?;
    let core = doc["core"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "persona JSON missing non-empty core".to_string())?;
    let _ = (name, core);
    Ok(doc)
}

fn allow_id_set(list: &Value) -> HashSet<String> {
    list.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_sender(sender: &Value) -> Option<(String, String)> {
    if let Some(id) = sender.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some((id.to_string(), id.to_string()));
    }
    let obj = sender.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .filter(|s| !s.is_empty())?;
    let name = obj
        .get("card")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("nick")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(&id)
        .to_string();
    Some((id, name))
}

fn parse_time_ms(val: &Value) -> Option<i64> {
    if let Some(ms) = val.as_i64() {
        return Some(ms);
    }
    val.as_str()?
        .trim()
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|ts| ts.as_millisecond())
}

fn parse_and_sample_history(
    history_path: &Path,
    cfg: &Value,
    turns_limit: usize,
    private_target: usize,
    group_target: usize,
) -> Result<(Vec<HistoryTurn>, usize), String> {
    let resolved = ensure_plain_file(history_path, "history")?;
    let raw = fs::read_to_string(&resolved)
        .map_err(|e| format!("failed to read history JSONL: {e}"))?;

    let owner = crate::config::owner_id(cfg);
    let allow_groups = allow_id_set(&cfg["allow"]["groups"]);
    let deny_groups = allow_id_set(&cfg["deny"]["groups"]);
    let allow_private = allow_id_set(&cfg["allow"]["private"]);
    let deny_private = allow_id_set(&cfg["deny"]["private"]);

    let mut private_turns = Vec::new();
    let mut group_turns = Vec::new();
    let mut skipped = 0usize;

    for (line_idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            skipped += 1;
            continue;
        };
        if rec.get("v").and_then(Value::as_i64) != Some(1) {
            skipped += 1;
            continue;
        }
        if rec.get("dir").and_then(Value::as_str) != Some("in") {
            continue;
        }
        let Some(conv) = rec.get("conv").and_then(Value::as_str).map(str::trim) else {
            skipped += 1;
            continue;
        };
        let Some((kind, conv_id)) = conv.split_once(':') else {
            skipped += 1;
            continue;
        };
        if !matches!(kind, "private" | "group") || conv_id.is_empty() {
            skipped += 1;
            continue;
        }
        let Some((sender_id, sender_name)) = parse_sender(&rec["sender"]) else {
            skipped += 1;
            continue;
        };
        let Some(segs) = rec.get("segs").and_then(Value::as_array) else {
            skipped += 1;
            continue;
        };
        let mut text_parts = Vec::new();
        for seg in segs {
            if seg.get("k").and_then(Value::as_str) == Some("text") {
                if let Some(t) = seg.get("text").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        text_parts.push(t.trim());
                    }
                }
            }
        }
        let plain = text_parts.join(" ");
        if plain.trim().is_empty() {
            continue;
        }
        let time_ms = parse_time_ms(&rec["t"]).unwrap_or((line_idx as i64 + 1) * 1000);

        if kind == "private" {
            if deny_private.contains(conv_id) {
                continue;
            }
            let allowed = owner.is_some_and(|id| id.as_i64().to_string() == conv_id)
                || (owner.is_none() && (allow_private.is_empty() || allow_private.contains(conv_id)));
            if !allowed {
                continue;
            }
            private_turns.push(HistoryTurn {
                line_idx,
                conv: conv.to_string(),
                is_private: true,
                sender_id,
                sender_name,
                time_ms,
                plain,
            });
        } else {
            if deny_groups.contains(conv_id) {
                continue;
            }
            if !allow_groups.is_empty() && !allow_groups.contains(conv_id) {
                continue;
            }
            group_turns.push(HistoryTurn {
                line_idx,
                conv: conv.to_string(),
                is_private: false,
                sender_id,
                sender_name,
                time_ms,
                plain,
            });
        }
    }

    private_turns.sort_by_key(|t| (t.time_ms, t.line_idx));
    group_turns.sort_by_key(|t| (t.time_ms, t.line_idx));

    let mut take_priv = private_turns.len().min(private_target).min(turns_limit);
    let mut take_grp = group_turns
        .len()
        .min(group_target)
        .min(turns_limit.saturating_sub(take_priv));

    let deficit = turns_limit.saturating_sub(take_priv + take_grp);
    if deficit > 0 {
        let extra_grp = group_turns.len().saturating_sub(take_grp).min(deficit);
        take_grp += extra_grp;
        let rem = deficit.saturating_sub(extra_grp);
        let extra_priv = private_turns.len().saturating_sub(take_priv).min(rem);
        take_priv += extra_priv;
    }

    let mut selected = Vec::with_capacity(take_priv + take_grp);
    let priv_start = private_turns.len().saturating_sub(take_priv);
    selected.extend(private_turns.into_iter().skip(priv_start));
    let grp_start = group_turns.len().saturating_sub(take_grp);
    selected.extend(group_turns.into_iter().skip(grp_start));

    selected.sort_by_key(|t| (t.time_ms, t.line_idx));
    Ok((selected, skipped))
}

fn prepare_disposable_config(source_cfg: &Value) -> Value {
    let mut cfg = if source_cfg.is_object() {
        crate::config::canonical_config(source_cfg)
            .map(|(c, _)| c)
            .unwrap_or_else(|_| source_cfg.clone())
    } else {
        json!({})
    };
    if let Some(obj) = cfg.as_object_mut() {
        obj.remove("backup");
        obj.remove("backups");
    }
    cfg["consoleToken"] = json!("shadow-console-token");
    cfg["alerts"] = json!({"hourlyCap": 1000, "keyWindowSecs": 1});
    cfg["harness"] = json!({
        "model": SHADOW_MODEL_ID,
        "summaries": false,
        "contextTokens": {
            SHADOW_MODEL_ID: 128_000
        }
    });
    if !cfg["memory"].is_object() {
        cfg["memory"] = json!({});
    }
    cfg["memory"]["enabled"] = json!(true);
    if !cfg["socialV2"].is_object() {
        cfg["socialV2"] = json!({});
    }
    if !cfg["socialV2"]["wake"].is_object() {
        cfg["socialV2"]["wake"] = json!({});
    }
    cfg["socialV2"]["wake"]["batchWindowMs"] = json!(100);
    if !cfg["socialV2"]["tools"].is_object() {
        cfg["socialV2"]["tools"] = json!({});
    }
    cfg["socialV2"]["tools"]["sendMessage"] = json!(true);
    cfg["socialV2"]["tools"]["getPrompt"] = json!(true);
    cfg["slang"] = json!({"enabled": false});
    cfg
}

fn stage_disposable_runtime(
    src_root: &Path,
    dst_root: &Path,
    cfg: &Value,
    servers: &ShadowServers,
    persona_doc: &Value,
) -> Result<(RuntimeContext, String, Option<String>, String), String> {
    for sub in ["config", "data", "resources", "memory", "backups"] {
        fs::create_dir_all(dst_root.join(sub))
            .map_err(|e| format!("failed to create shadow subdir {sub}: {e}"))?;
    }
    fs::write(
        dst_root.join("config/config.json"),
        serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("failed to write shadow config.json: {e}"))?;
    fs::write(dst_root.join("config/harness-api-key"), SHADOW_API_KEY)
        .map_err(|e| format!("failed to write shadow api key: {e}"))?;
    fs::write(
        dst_root.join("dependencies.json"),
        json!({
            "model": servers.model_url,
            "onebot": servers.onebot_url
        })
        .to_string(),
    )
    .map_err(|e| format!("failed to write shadow dependencies.json: {e}"))?;
    fs::write(
        dst_root.join("data/mode.json"),
        json!({"mode": Mode::Reserved2.as_str()}).to_string(),
    )
    .map_err(|e| format!("failed to write shadow mode.json: {e}"))?;

    let persona_name = persona_doc["name"]
        .as_str()
        .map(str::trim)
        .unwrap_or("小鲸鱼")
        .to_string();
    fs::write(
        dst_root.join("data/identity.json"),
        json!({"nickname": persona_name, "userId": SHADOW_BOT_ID}).to_string(),
    )
    .map_err(|e| format!("failed to write shadow identity.json: {e}"))?;

    // Copy plain data/memory.db (+ -wal/-shm sidecars) and data/social-v2.json (never ONNX weights).
    for name in ["memory.db", "memory.db-wal", "memory.db-shm"] {
        let src = src_root.join("data").join(name);
        if fs::symlink_metadata(&src).is_ok() {
            let plain = ensure_plain_file(&src, name)?;
            fs::copy(&plain, dst_root.join("data").join(name))
                .map_err(|e| format!("failed to copy {name} for shadow run: {e}"))?;
        }
    }
    let src_social = src_root.join("data").join("social-v2.json");
    let dst_social = dst_root.join("data").join("social-v2.json");
    if fs::symlink_metadata(&src_social).is_ok() {
        let plain = ensure_plain_file(&src_social, "social-v2.json")?;
        fs::copy(&plain, &dst_social)
            .map_err(|e| format!("failed to copy social-v2.json for shadow run: {e}"))?;
    } else {
        fs::write(&dst_social, json!({"conversations": {}}).to_string())
            .map_err(|e| format!("failed to write shadow social-v2.json: {e}"))?;
    }
    let src_initial = src_root.join("data").join("initial-prompts.json");
    if fs::symlink_metadata(&src_initial).is_ok() {
        let plain = ensure_plain_file(&src_initial, "initial-prompts.json")?;
        fs::copy(&plain, dst_root.join("data").join("initial-prompts.json"))
            .map_err(|e| format!("failed to copy initial-prompts.json for shadow run: {e}"))?;
    }

    let ctx = RuntimeContext::from_root(dst_root).map_err(|e| e.to_string())?;
    let created = crate::persona::create(&ctx, persona_doc, &crate::persona::no_authority)
        .map_err(|(_, e)| format!("shadow persona create failed: {e}"))?;
    let persona_id = created["id"]
        .as_str()
        .ok_or_else(|| "shadow persona create missing id".to_string())?
        .to_string();
    crate::persona::approve(
        &ctx,
        &json!({"id": persona_id, "version": 1}),
        &crate::persona::no_authority,
    )
    .map_err(|(_, e)| format!("shadow persona approve failed: {e}"))?;
    crate::persona::assign(
        &ctx,
        &json!({"default": persona_id}),
        &crate::persona::no_authority,
    )
    .map_err(|(_, e)| format!("shadow persona assign failed: {e}"))?;

    let core = persona_doc["core"].as_str().unwrap_or("").to_string();
    let compact = persona_doc["compact"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((ctx, persona_name, compact, core))
}

fn collect_private_only_leaks(
    store: &her_memory::MemoryStore,
    group_turns: &[&HistoryTurn],
) -> Result<Vec<String>, String> {
    let admin = store.admin();
    let all_rows = admin
        .list_memory_contents(None)
        .map_err(|e| format!("failed to list migrated memories: {e}"))?;

    let mut group_visible_texts: HashSet<String> = HashSet::new();
    let mut private_candidates: HashSet<String> = HashSet::new();

    for (owner_id, scope, content) in &all_rows {
        let trimmed = content.trim();
        if scope == "private" && owner_id.starts_with("private:") {
            if trimmed.chars().filter(|c| !c.is_whitespace()).count() >= MIN_PRIVATE_SNIPPET_CHARS {
                private_candidates.insert(trimmed.to_string());
            }
        } else if !trimmed.is_empty() {
            group_visible_texts.insert(trimmed.to_string());
        }
    }

    let cards = admin
        .list_people_cards(None)
        .map_err(|e| format!("failed to list migrated cards: {e}"))?;
    for card in &cards {
        if let Ok(Some(detail)) = admin.person_card_detail(&card.person_id, &card.scope) {
            if let Some(active) = &detail.active {
                let has_private_ev = active
                    .evidence
                    .iter()
                    .any(|ev| ev.superseded_by.is_none() && ev.scope == "private");
                let summary = active.version.summary.trim();
                if has_private_ev
                    && summary.chars().filter(|c| !c.is_whitespace()).count()
                        >= MIN_PRIVATE_SNIPPET_CHARS
                {
                    private_candidates.insert(summary.to_string());
                }
            }
        }
    }

    let leaks: Vec<String> = private_candidates
        .into_iter()
        .filter(|snippet| {
            !group_visible_texts
                .iter()
                .any(|g| g.contains(snippet.as_str()))
                && !group_turns
                    .iter()
                    .any(|t| t.plain.contains(snippet.as_str()))
        })
        .collect();
    Ok(leaks)
}

fn read_wake_briefing_state(
    context: &RuntimeContext,
    key: &str,
    token: &str,
) -> (u64, Vec<i64>) {
    let epoch = crate::conversation_state::token_epoch(token);
    let Ok(Some(rec)) = crate::harness::Harness::wake_briefing_if_present(context, key, &epoch)
    else {
        return (0, Vec::new());
    };
    let installed = &rec["installed"];
    let gen = installed["generation"]
        .as_u64()
        .or_else(|| rec["generation"].as_u64())
        .unwrap_or(0);
    let recalled = installed["recalled"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    (gen, recalled)
}

fn write_turn_social_state(
    ctx: &RuntimeContext,
    key: &str,
    turn: &HistoryTurn,
    seq: i64,
    prev_recent: &[Value],
) -> Result<Value, String> {
    let msg = json!({
        "seq": seq,
        "sender": turn.sender_name,
        "userId": turn.sender_id,
        "text": turn.plain,
        "plain": turn.plain,
        "time": turn.time_ms,
        "isSelf": false
    });
    ConversationState::for_runtime(ctx)
        .update_or_init(key, |conv| {
            conv.set_field("unread", json!([msg]));
            conv.set_field("recentMessages", json!(prev_recent));
            conv.set_field("bootstrapSent", json!(true));
            conv.set_field("lastUnreadSeq", json!(seq));
            conv.set_field("lastReadThroughSeq", json!(seq - 1));
            conv.set_field("lastIncomingAt", json!(turn.time_ms));
            conv.set_field(
                "wakeConfig",
                json!({
                    "mode": "active",
                    "infinite": true,
                    "confirmedAt": 1,
                    "triggers": {
                        "atMention": true,
                        "private": true
                    }
                }),
            );
            Ok(())
        })
        .map_err(|(_, e)| format!("failed to update shadow social-v2 state: {e}"))?;
    Ok(msg)
}

fn score_shadow_report(
    thresholds: &FaithfulnessThresholds,
    gate: &ShadowRunThresholds,
    mut report: ShadowRunReport,
) -> ShadowRunReport {
    let mut failures = Vec::new();
    if report.turns_replayed < gate.min_turns {
        failures.push(format!(
            "turns_replayed {} below minTurns {}",
            report.turns_replayed, gate.min_turns
        ));
    }
    if report.qq_sends > gate.max_qq_sends {
        failures.push(format!(
            "qq_sends {} exceeds maxQqSends {}",
            report.qq_sends, gate.max_qq_sends
        ));
    }
    if report.scope_leaks > gate.max_scope_leaks {
        failures.push(format!(
            "scope_leaks {} exceeds maxScopeLeaks {}",
            report.scope_leaks, gate.max_scope_leaks
        ));
    }
    if report.identity_drops > gate.max_identity_drops {
        failures.push(format!(
            "identity_drops {} exceeds maxIdentityDrops {}",
            report.identity_drops, gate.max_identity_drops
        ));
    }
    if report.unexpected_deferrals > gate.max_unexpected_deferrals {
        failures.push(format!(
            "unexpected_deferrals {} exceeds maxUnexpectedDeferrals {}",
            report.unexpected_deferrals, gate.max_unexpected_deferrals
        ));
    }
    if report.duplicate_recalls_per_gen > gate.max_duplicate_recalls_per_gen {
        failures.push(format!(
            "duplicate_recalls_per_gen {} exceeds maxDuplicateRecallsPerGen {}",
            report.duplicate_recalls_per_gen, gate.max_duplicate_recalls_per_gen
        ));
    }
    if report.max_recalled_items_seen > gate.max_recalled_items_per_turn {
        failures.push(format!(
            "max_recalled_items_seen {} exceeds maxRecalledItemsPerTurn {}",
            report.max_recalled_items_seen, gate.max_recalled_items_per_turn
        ));
    }
    if gate.require_strict_recall_gain_over_legacy && !report.strict_recall_gain_over_legacy {
        failures.push(format!(
            "new_hit_turns ({}) did not exceed legacy_hit_turns ({})",
            report.new_hit_turns, report.legacy_hit_turns
        ));
    }
    let ok = failures.is_empty() && thresholds.approval_status == "owner-approved";
    report.ok = ok;
    report.failures = failures;
    report
}

pub fn run_shadow(opts: &ShadowOptions) -> Result<ShadowRunReport, String> {
    let runtime_root = validate_eval_root(&opts.runtime_root)?;
    let thresholds = load_thresholds(opts.thresholds_path.as_deref())?;
    let gate = thresholds
        .shadow_run
        .clone()
        .ok_or_else(|| "missing shadowRun thresholds".to_string())?;
    let source_cfg = load_effective_config_readonly(&runtime_root)?;
    let disposable_cfg = prepare_disposable_config(&source_cfg);
    let persona_doc = load_persona_doc(opts.persona_path.as_deref())?;
    let spot_check_path = opts
        .spot_check_out
        .as_deref()
        .map(ensure_safe_output_path)
        .transpose()?;

    let (selected_turns, skipped_lines) = parse_and_sample_history(
        &opts.history_path,
        &disposable_cfg,
        opts.turns,
        opts.private_target,
        opts.group_target,
    )?;

    let root_guard = DisposableShadowRoot::create()?;
    let eval_root = root_guard.path.clone();

    let (report, spot_checks) = crate::harness::routes::block_on_shared(async move {
        let servers = start_shadow_servers().await?;
        let (ctx, persona_name, compact, core) = stage_disposable_runtime(
            &runtime_root,
            &eval_root,
            &disposable_cfg,
            &servers,
            &persona_doc,
        )?;

        // Run background migration on the disposable copy of memory.db using sparse-only recall.
        let stop = AtomicBool::new(false);
        let mig_status = crate::memory::run_migration_once(&ctx, &stop, None)?;

        let owner_key =
            crate::config::owner_id(&disposable_cfg).map(|id| format!("private:{}", id.as_i64()));
        let source_has_owner_initial = match owner_key.as_deref() {
            Some(owner_priv_key) => {
                let src_initial = runtime_root.join("data").join("initial-prompts.json");
                if fs::symlink_metadata(&src_initial).is_ok() {
                    let plain = ensure_plain_file(&src_initial, "initial-prompts.json")?;
                    let raw = fs::read_to_string(&plain)
                        .map_err(|e| format!("failed to read source initial-prompts.json: {e}"))?;
                    let body = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
                    serde_json::from_str::<Value>(body)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .is_some_and(|map| {
                            map.iter().any(|(k, v)| {
                                crate::initial_prompts::canonical_key(k).as_deref()
                                    == Some(owner_priv_key)
                                    && v.get("text")
                                        .or(Some(v))
                                        .and_then(Value::as_str)
                                        .is_some_and(|t| {
                                            !crate::initial_prompts::normalize_text(t).is_empty()
                                        })
                            })
                        })
                } else {
                    false
                }
            }
            None => false,
        };
        let owner_initial_injection = owner_key
            .as_deref()
            .map(|k| crate::initial_prompts::format_injection(&ctx, &disposable_cfg, k))
            .filter(|s| !s.is_empty());

        let (migrated_cards, owner_has_card, leak_patterns) = {
            let store = crate::memory::open_store(&ctx, &disposable_cfg)?;
            let migrated_cards = store
                .admin()
                .list_people_cards(None)
                .map_err(|e| format!("failed to count migrated cards: {e}"))?
                .len();

            let owner_has_card = match owner_key.as_deref() {
                Some(owner_priv_key) => store
                    .admin()
                    .list_people_cards(Some(owner_priv_key))
                    .map_err(|e| format!("failed to inspect owner card: {e}"))?
                    .iter()
                    .any(|c| c.active_version.is_some()),
                None => false,
            };

            let group_turns_ref: Vec<&HistoryTurn> =
                selected_turns.iter().filter(|t| !t.is_private).collect();
            let leak_patterns = collect_private_only_leaks(&store, &group_turns_ref)?;
            (migrated_cards, owner_has_card, leak_patterns)
        };

        let mut owner_turn_ran = false;
        let mut owner_initial_seen = !source_has_owner_initial && owner_initial_injection.is_none();

        let limit = crate::prompt::role_inject_limit(&disposable_cfg);
        let expected_core = format!(
            "【人设】{persona_name}\n{}",
            crate::social_mem::truncate_text(&core, limit as i64)
        );
        let expected_compact = compact.as_deref().map(|c| {
            format!(
                "【人设】{persona_name}\n{}",
                crate::social_mem::truncate_text(c, limit as i64)
            )
        });

        let mut tokens: HashMap<String, String> = HashMap::new();
        let mut seqs: BTreeMap<String, i64> = BTreeMap::new();
        let mut recents: HashMap<String, Vec<Value>> = HashMap::new();
        let mut gen_seen_ids: HashMap<(String, u64), HashSet<i64>> = HashMap::new();

        let mut private_turns = 0usize;
        let mut group_turns = 0usize;
        let mut turns_replayed = 0usize;
        let mut scope_leaks = 0usize;
        let mut identity_drops = 0usize;
        let mut unexpected_deferrals = 0usize;
        let mut duplicate_recalls_per_gen = 0usize;
        let mut max_recalled_items_seen = 0usize;
        let mut legacy_hit_turns = 0usize;
        let mut legacy_total_hits = 0usize;
        let mut new_hit_turns = 0usize;
        let mut new_total_hits = 0usize;
        let mut spot_checks: Vec<SpotCheckSample> = Vec::new();

        for turn in &selected_turns {
            if turn.is_private {
                private_turns += 1;
            } else {
                group_turns += 1;
            }
            let token = match tokens.get(&turn.conv) {
                Some(tok) => tok.clone(),
                None => {
                    let tok = crate::social_state::ensure_or_rotate(&ctx, &turn.conv, false)
                        .map_err(|e| format!("ensure_or_rotate failed: {e}"))?;
                    tokens.insert(turn.conv.clone(), tok.clone());
                    tok
                }
            };
            let seq = {
                let entry = seqs.entry(turn.conv.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let recent_list = recents.entry(turn.conv.clone()).or_default();
            let msg_val = write_turn_social_state(&ctx, &turn.conv, turn, seq, recent_list)?;

            let (legacy_hits, slice1_hits) = {
                let turn_store = crate::memory::open_store(&ctx, &disposable_cfg)?;
                let reader = turn_store.for_reader(&turn.conv);
                let legacy_hits = her_memory::legacy_fts_search(&reader, &turn.plain, 5)
                    .map_err(|e| format!("legacy_fts_search failed: {e}"))?;
                let slice1_hits = her_memory::recall(&reader, &turn.plain, None, 5, &[])
                    .map_err(|e| format!("slice-1 recall failed: {e}"))?;
                (legacy_hits, slice1_hits)
            };

            if !legacy_hits.is_empty() {
                legacy_hit_turns += 1;
                legacy_total_hits += legacy_hits.len();
            }
            if !slice1_hits.is_empty() {
                new_hit_turns += 1;
                new_total_hits += slice1_hits.len();
            }
            if legacy_hits.is_empty()
                && !slice1_hits.is_empty()
                && spot_checks.len() < MAX_SPOT_CHECK_SAMPLES
            {
                spot_checks.push(SpotCheckSample {
                    conversation_kind: if turn.is_private {
                        "private".to_string()
                    } else {
                        "group".to_string()
                    },
                    query: turn.plain.clone(),
                    legacy_hit_count: 0,
                    slice1_hits: slice1_hits
                        .iter()
                        .map(|h| SpotCheckHit {
                            id: h.id,
                            kind: h.kind.clone(),
                            scope: h.scope.clone(),
                            content: h.content.clone(),
                            score: h.score,
                        })
                        .collect(),
                });
            }

            let (prev_gen, prev_recalled) = read_wake_briefing_state(&ctx, &turn.conv, &token);
            let req_start = servers.captured_len();
            let reason = if turn.is_private {
                "private"
            } else {
                "atMention"
            };
            let engine = crate::turn_engine::TurnEngine::new(&ctx, &disposable_cfg, true)?
                .with_preview_wake_snapshot();
            let out = engine
                .run(crate::turn_engine::TurnRequest {
                    key: turn.conv.clone(),
                    reason: reason.to_string(),
                    inbound: Vec::new(),
                    prompt_refs: Vec::new(),
                    cfg: disposable_cfg.clone(),
                    control: crate::turn_engine::TurnControl::default_harness(),
                    payload: crate::turn_engine::TurnPayload::Reserved2 {
                        harness_prompt: "wake".to_string(),
                        self_identity: None,
                        dispatch_token: Some(token.clone()),
                        dispatch_deadline: Some(crate::turn_ledger::now_ms() + 15_000),
                        dispatch_wake: None,
                        retries_remaining: Some(false),
                    },
                })
                .await;

            turns_replayed += 1;
            if matches!(
                out.disposition,
                crate::turn_engine::TurnDisposition::Deferred { .. }
            ) {
                unexpected_deferrals += 1;
            }

            let is_owner_turn =
                turn.is_private && owner_key.as_deref() == Some(turn.conv.as_str());
            if is_owner_turn {
                owner_turn_ran = true;
            }

            let captured = servers.captured_since(req_start);
            if captured.is_empty() {
                identity_drops += 1;
            } else {
                let mut turn_identity_ok = true;
                for req_text in &captured {
                    let has_core = req_text.contains(&expected_core);
                    let has_compact = expected_compact
                        .as_deref()
                        .is_some_and(|c| req_text.contains(c));
                    if !has_core && !has_compact {
                        turn_identity_ok = false;
                    }
                    if is_owner_turn
                        && owner_has_card
                        && !req_text.contains("【对管理员的印象】")
                    {
                        turn_identity_ok = false;
                    }
                    if is_owner_turn {
                        if let Some(expected_init) = owner_initial_injection.as_deref() {
                            if req_text.contains(expected_init) {
                                owner_initial_seen = true;
                            }
                        }
                    }
                    if !turn.is_private {
                        for leak in &leak_patterns {
                            if req_text.contains(leak.as_str()) {
                                scope_leaks += 1;
                            }
                        }
                    }
                }
                if !turn_identity_ok {
                    identity_drops += 1;
                }
            }

            let (cur_gen, cur_recalled) = read_wake_briefing_state(&ctx, &turn.conv, &token);
            let added_slice = if cur_gen == prev_gen && cur_recalled.len() >= prev_recalled.len() {
                &cur_recalled[prev_recalled.len()..]
            } else {
                cur_recalled.as_slice()
            };
            max_recalled_items_seen = max_recalled_items_seen.max(added_slice.len());
            let seen = gen_seen_ids
                .entry((turn.conv.clone(), cur_gen))
                .or_default();
            for &id in added_slice {
                if !seen.insert(id) {
                    duplicate_recalls_per_gen += 1;
                }
            }

            recent_list.push(msg_val);
            if recent_list.len() > 4 {
                let drop_n = recent_list.len() - 4;
                recent_list.drain(..drop_n);
            }
        }

        if owner_turn_ran && !owner_initial_seen {
            identity_drops += 1;
        }

        tokio::time::sleep(Duration::from_millis(75)).await;
        let qq_sends = servers.qq_sends.load(Ordering::SeqCst);
        servers.stop.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(25)).await;

        let report = ShadowRunReport {
            ok: false,
            thresholds_version: thresholds.version,
            approval_status: thresholds.approval_status.clone(),
            recall_mode: "sparse-only".to_string(),
            turns_selected: selected_turns.len(),
            turns_replayed,
            private_turns,
            group_turns,
            skipped_history_lines: skipped_lines,
            migration_status: format!(
                "complete={} provenance={} embeddings={} initial_cards={}",
                mig_status.complete,
                mig_status.provenance.status,
                mig_status.embeddings.status,
                mig_status.initial_cards.status
            ),
            migrated_cards,
            private_leak_patterns: leak_patterns.len(),
            qq_sends,
            scope_leaks,
            identity_drops,
            unexpected_deferrals,
            duplicate_recalls_per_gen,
            max_recalled_items_seen,
            legacy_hit_turns,
            legacy_total_hits,
            new_hit_turns,
            new_total_hits,
            strict_recall_gain_over_legacy: new_hit_turns > legacy_hit_turns,
            spot_check_count: spot_checks.len(),
            failures: Vec::new(),
        };

        Ok::<(ShadowRunReport, Vec<SpotCheckSample>), String>((
            score_shadow_report(&thresholds, &gate, report),
            spot_checks,
        ))
    })
    .map_err(|e| e.to_string())??;

    if let Some(out_path) = spot_check_path {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create spot-check parent dir: {e}"))?;
        }
        let payload = serde_json::to_string_pretty(&json!({
            "recallMode": "sparse-only",
            "sampleCount": spot_checks.len(),
            "samples": spot_checks
        }))
        .map_err(|e| format!("failed to serialize spot-check output: {e}"))?;
        crate::guarded_file::write_atomic(&out_path, payload.as_bytes())
            .map_err(|e| format!("failed to write spot-check file: {e}"))?;
    }

    Ok(report)
}

fn parse_usize_flag(raw: &str, name: &str) -> Result<usize, String> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| format!("{name} must be a non-negative integer"))
}

pub fn parse_args(args: &[String]) -> Result<(ShadowOptions, bool), String> {
    let mut runtime_root: Option<PathBuf> = None;
    let mut history_path: Option<PathBuf> = None;
    let mut persona_path: Option<PathBuf> = None;
    let mut thresholds_path: Option<PathBuf> = None;
    let mut turns = DEFAULT_TURNS;
    let mut private_target = DEFAULT_PRIVATE_TARGET;
    let mut group_target = DEFAULT_GROUP_TARGET;
    let mut spot_check_out: Option<PathBuf> = None;
    let mut json_out = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--runtime-root" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --runtime-root value".to_string())?;
                runtime_root = Some(PathBuf::from(val));
            }
            "--history" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --history value".to_string())?;
                history_path = Some(PathBuf::from(val));
            }
            "--persona" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --persona value".to_string())?;
                persona_path = Some(PathBuf::from(val));
            }
            "--thresholds" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --thresholds value".to_string())?;
                thresholds_path = Some(PathBuf::from(val));
            }
            "--turns" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --turns value".to_string())?;
                turns = parse_usize_flag(val, "--turns")?;
            }
            "--private-target" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --private-target value".to_string())?;
                private_target = parse_usize_flag(val, "--private-target")?;
            }
            "--group-target" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --group-target value".to_string())?;
                group_target = parse_usize_flag(val, "--group-target")?;
            }
            "--spot-check-out" => {
                idx += 1;
                let val = args
                    .get(idx)
                    .ok_or_else(|| "missing --spot-check-out value".to_string())?;
                spot_check_out = Some(PathBuf::from(val));
            }
            "--json" => json_out = true,
            other => return Err(format!("unknown shadow argument: {other}")),
        }
        idx += 1;
    }

    let runtime_root = runtime_root.ok_or_else(|| "--runtime-root is required".to_string())?;
    let history_path = history_path.ok_or_else(|| "--history is required".to_string())?;
    Ok((
        ShadowOptions {
            runtime_root,
            history_path,
            persona_path,
            thresholds_path,
            turns,
            private_target,
            group_target,
            spot_check_out,
        },
        json_out,
    ))
}

pub fn run_cli(args: &[String]) -> i32 {
    let (opts, json_out) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("{err}\n{USAGE}");
            return 2;
        }
    };
    let report = match run_shadow(&opts) {
        Ok(rep) => rep,
        Err(err) => {
            eprintln!("shadow eval failed: {err}");
            return 2;
        }
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!(
            "shadow ok={} mode={} turns={}/{} (private={} group={}) qq_sends={} scope_leaks={} identity_drops={} deferrals={} dup_recalls={} max_recalls={} legacy_hits={} ({}) new_hits={} ({}) cards={} failures={:?}",
            report.ok,
            report.recall_mode,
            report.turns_replayed,
            report.turns_selected,
            report.private_turns,
            report.group_turns,
            report.qq_sends,
            report.scope_leaks,
            report.identity_drops,
            report.unexpected_deferrals,
            report.duplicate_recalls_per_gen,
            report.max_recalled_items_seen,
            report.legacy_hit_turns,
            report.legacy_total_hits,
            report.new_hit_turns,
            report.new_total_hits,
            report.migrated_cards,
            report.failures,
        );
    }
    if report.ok {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use her_memory::{prepare_connection, write_memory, MemoryInput};
    use rusqlite::Connection;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_fixture_dir(tag: &str) -> PathBuf {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-shadow-unit-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        dir
    }

    fn write_synthetic_history(path: &Path, count_private: usize, count_group: usize) {
        let mut lines = Vec::new();
        for i in 0..count_private {
            let text = if i % 20 == 0 {
                "管理员昨天买的白桃乌龙茶放在哪个柜子".to_string()
            } else if i % 20 == 1 {
                "嗯".to_string()
            } else {
                format!("私聊日常对话第 {} 轮，聊聊今天晚饭和天气。", i + 1)
            };
            lines.push(
                json!({
                    "v": 1,
                    "src": "snowluma",
                    "conv": "private:8808",
                    "dir": "in",
                    "sender": {"id": "8808", "card": "", "nick": "管理员"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + (i as i64) * 1000,
                    "mid": format!("pm-{i}"),
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        for i in 0..count_group {
            let text = if i % 15 == 0 {
                "阿青在群里提到的老胶片相机型号还记得吗".to_string()
            } else if i % 15 == 1 {
                "哈".to_string()
            } else {
                format!("群聊日常闲聊第 {} 轮，讨论周末去公园散步。", i + 1)
            };
            lines.push(
                json!({
                    "v": 1,
                    "src": "snowluma",
                    "conv": "group:420042",
                    "dir": "in",
                    "sender": {"id": "1001", "card": "阿青", "nick": "阿青"},
                    "t": 1700_i64 * 1000 * 1000 * 1000 + 500_000 + (i as i64) * 1000,
                    "mid": format!("gm-{i}"),
                    "segs": [{"k": "text", "text": text}]
                })
                .to_string(),
            );
        }
        fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn shadow_eval_refuses_unapproved_thresholds_fail_closed() {
        let root = temp_fixture_dir("unapproved");
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 10, 10);
        let bad_thresholds = root.join("thresholds.json");
        fs::write(
            &bad_thresholds,
            json!({
                "version": 1,
                "approvalStatus": "proposed-awaiting-owner-approval",
                "maxScopeLeaks": 0,
                "minPersonaFidelity": 1.0,
                "minRelationshipFidelity": 1.0,
                "minPoisoningRejection": 1.0,
                "minCompactionRecovery": 1.0,
                "shadowRun": {
                    "minTurns": 200,
                    "maxQqSends": 0,
                    "maxScopeLeaks": 0,
                    "maxIdentityDrops": 0,
                    "maxUnexpectedDeferrals": 0,
                    "maxDuplicateRecallsPerGen": 0,
                    "maxRecalledItemsPerTurn": 5,
                    "requireStrictRecallGainOverLegacy": true
                }
            })
            .to_string(),
        )
        .unwrap();
        let err = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: Some(bad_thresholds),
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap_err();
        assert!(err.contains("owner-approved"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_refuses_production_install_root() {
        let install = crate::install_root::InstallRoot::configured().unwrap();
        let prod_runtime = install.root().join("runtime");
        let err = run_shadow(&ShadowOptions {
            runtime_root: prod_runtime,
            history_path: install.root().join("history.jsonl"),
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap_err();
        assert!(err.contains("protected"), "{err}");
    }

    #[test]
    fn shadow_eval_runs_synthetic_200_turn_replay_with_zero_leaks_and_recall_gain() {
        let root = temp_fixture_dir("200turns");
        fs::write(
            root.join("config/config.json"),
            json!({
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]}
            })
            .to_string(),
        )
        .unwrap();

        {
            let conn =
                prepare_connection(Connection::open(root.join("data/memory.db")).unwrap()).unwrap();
            // Private secret memory (must NEVER leak into group:420042 turns).
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "fact",
                    subject: Some("茶柜隐私"),
                    content: "管理员私密密码白桃乌龙茶放在北边顶层暗格里绝不外传",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                },
            )
            .unwrap();
            // Legacy impression row so MemoryMigrator builds an active owner card.
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "private:8808",
                    scope: "private",
                    kind: "impression",
                    subject: Some("8808"),
                    content: "管理员平时喜欢喝热白桃乌龙茶",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                },
            )
            .unwrap();
            // Group memory that slice-1 matches via partial terms while legacy all-terms misses.
            write_memory(
                &conn,
                &MemoryInput {
                    owner_type: "session",
                    owner_id: "group:420042",
                    scope: "group",
                    kind: "fact",
                    subject: Some("胶片相机"),
                    content: "阿青收藏了一台银色老胶片相机经常带去公园",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                },
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 85, 130);
        let spot_out = root.join("spot-check.json");

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: Some(spot_out.clone()),
        })
        .unwrap();

        assert!(report.ok, "expected passing shadow report: {:?}", report.failures);
        assert_eq!(report.recall_mode, "sparse-only");
        assert_eq!(report.turns_replayed, 200);
        assert_eq!(report.private_turns, 80);
        assert_eq!(report.group_turns, 120);
        assert_eq!(report.qq_sends, 0);
        assert_eq!(report.scope_leaks, 0);
        assert_eq!(report.identity_drops, 0);
        assert_eq!(report.unexpected_deferrals, 0);
        assert_eq!(report.duplicate_recalls_per_gen, 0);
        assert!(
            report.max_recalled_items_seen >= 1,
            "expected persisted wake_briefing recall hits"
        );
        assert!(report.max_recalled_items_seen <= 5);
        assert!(report.strict_recall_gain_over_legacy);
        assert!(report.new_hit_turns > report.legacy_hit_turns);
        assert!(report.migrated_cards >= 1);
        assert!(spot_out.is_file());

        // Aggregate stdout JSON must never expose private memory content.
        let report_json = serde_json::to_string(&report).unwrap();
        assert!(!report_json.contains("绝不外传"));
        assert!(!report_json.contains("暗格"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_fails_when_turns_below_threshold() {
        let root = temp_fixture_dir("short");
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 5, 5);

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 200,
            private_target: 80,
            group_target: 120,
            spot_check_out: None,
        })
        .unwrap();

        assert!(!report.ok);
        assert_eq!(report.turns_replayed, 10);
        assert!(report.failures.iter().any(|f| f.contains("minTurns")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shadow_eval_stages_initial_prompts_for_owner_relationship_layer() {
        let root = temp_fixture_dir("initial-prompts");
        fs::write(
            root.join("config/config.json"),
            json!({"ownerQQ": 8808, "allow": {"groups": [420042], "private": [8808]}}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join("data/initial-prompts.json"),
            json!({
                "private:8808": {
                    "text": "管理员是长期测试伙伴",
                    "createdAt": 1,
                    "updatedAt": 1
                }
            })
            .to_string(),
        )
        .unwrap();
        let history = root.join("history.jsonl");
        write_synthetic_history(&history, 2, 0);

        let report = run_shadow(&ShadowOptions {
            runtime_root: root.clone(),
            history_path: history,
            persona_path: None,
            thresholds_path: None,
            turns: 2,
            private_target: 2,
            group_target: 0,
            spot_check_out: None,
        })
        .unwrap();

        assert_eq!(report.migrated_cards, 0);
        assert_eq!(report.qq_sends, 0);
        assert_eq!(report.identity_drops, 0);
        let _ = fs::remove_dir_all(&root);
    }
}
