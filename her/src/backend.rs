//! R4：后端抽象层。
//!
//! 目标：把「谁来跑这一轮对话」从 Pipeline 里抽出来，做成可切换的 `Backend`。
//! 现在只有 DSH 一个实现，另外三种 CLI（opencode / claude / codex）用同一个
//! 通用 `CliBackend` 覆盖 —— 它们的差别只是命令行和参数。
//!
//! 不在这一层做的事（先划清楚，免得半成品看起来很能打）：
//!   * 不做 opencode 的 serve + session 协议（那是 HTTP 长连接，和一次性 CLI 调用是两码事）；
//!   * 不做流式事件（DSH 以外都是"一次性拿完整输出"）。
//!
//! 所以 `stream_events` 在 trait 里**故意不存在**：现在没有实现需要它，
//! 摆一个空抽象比没有更糟 —— 会让人以为已经支持了。

// 抽象层接口允许保留未接进主链路的辅助方法（见 `#![allow(dead_code)]`）。
#![allow(dead_code)]

use serde_json::{json, Value};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

/// 一次请求。
#[derive(Debug, Clone)]
pub struct BackendRequest {
    /// 会话 key（group:xxx / private:xxx），CLI 后端会把它作为会话标识传下去。
    pub key: String,
    pub prompt: String,
    /// 超时秒数。
    pub timeout_s: u64,
}

/// 一次成功的回复。
#[derive(Debug, Clone)]
pub struct BackendReply {
    pub text: String,
    /// 实际用的后端 id（failover 之后可能和请求的不一样）。
    pub backend: String,
}

#[derive(Debug)]
pub enum BackendError {
    /// 后端不可用（命令不存在 / 未安装）——可以换下一个候选。
    Unavailable(String),
    /// 跑了但失败（非零退出 / 超时）——可以换下一个候选。
    Failed(String),
    /// 配置错（写错了 backend id）——不该换，直接报。
    Config(String),
    /// 回合被取消或超时截停（进程树已清理）。
    Cancelled(String),
    /// 取消/截停时进程树未能确认已停止，必须按未决暂停处理。
    StopUnconfirmed(String),
}

impl BackendError {
    pub fn message(&self) -> &str {
        match self {
            BackendError::Unavailable(m)
            | BackendError::Failed(m)
            | BackendError::Config(m)
            | BackendError::Cancelled(m)
            | BackendError::StopUnconfirmed(m) => m,
        }
    }
    /// 是否值得尝试下一个候选。
    pub fn retryable(&self) -> bool {
        !matches!(
            self,
            BackendError::Config(_) | BackendError::Cancelled(_) | BackendError::StopUnconfirmed(_)
        )
    }
}

pub trait Backend {
    fn id(&self) -> &str;
    fn kind(&self) -> &'static str;
    /// 后端当前是否可用（命令在 PATH 里 / 服务可达）。只做轻量检查，不真的跑一轮。
    fn available(&self) -> bool;
    fn describe(&self) -> Value;
    fn ask(&self, req: &BackendRequest) -> Result<BackendReply, BackendError>;
}

/// 通用 CLI 后端：把 prompt 从 stdin 喂给命令，读 stdout。
///
/// 为什么用 stdin 而不是命令行参数：提示词动辄几千字，走 argv 会撞命令行长度上限，
/// 而且会被进程列表看到（群里聊的内容不该出现在 `ps` 里）。
pub struct CliBackend {
    pub id: String,
    pub cmd: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    context: RuntimeContext,
}

impl CliBackend {
    pub fn from_config_with_runtime(
        context: &RuntimeContext,
        id: &str,
        v: &Value,
    ) -> Result<Self, BackendError> {
        let model_snapshot = crate::settings::resolve_model_endpoint_and_key(context);
        Self::from_config_with_snapshot(context, model_snapshot.as_ref().ok(), id, v)
    }

    fn from_config_with_snapshot(
        context: &RuntimeContext,
        model_snapshot: Option<&crate::settings::ModelEndpointSnapshot>,
        id: &str,
        v: &Value,
    ) -> Result<Self, BackendError> {
        let cmd = v
            .get("cmd")
            .and_then(|c| c.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| BackendError::Config(format!("后端 {id} 缺少 cmd")))?;
        let mut args: Vec<String> = v
            .get("args")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        if is_agy(id, cmd) {
            // Agy can report a provider failure on stdout with exit 0. Never request prose.
            let mut i = 0;
            while i < args.len() {
                if args[i] == "--output-format" {
                    args.remove(i);
                    if i < args.len() { args.remove(i); }
                } else if args[i].starts_with("--output-format=") { args.remove(i); }
                else { i += 1; }
            }
            args.extend(["--output-format".into(), "json".into()]);
        }
        let env: Vec<(String, String)> = v
            .get("env")
            .and_then(|e| e.as_object())
            .map(|o| {
                o.iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        validate_isolated_cli_settings_with_snapshot(context, model_snapshot, &args, &env)
            .map_err(BackendError::Config)?;
        Ok(Self {
            id: id.to_string(),
            cmd: cmd.to_string(),
            args,
            env,
            context: context.clone(),
        })
    }
}

impl Backend for CliBackend {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "cli"
    }
    fn available(&self) -> bool {
        command_in_path(&self.cmd)
    }
    fn describe(&self) -> Value {
        json!({
            "id": self.id,
            "kind": "cli",
            "cmd": self.cmd,
            "args": self.args,
            "available": self.available(),
        })
    }
    fn ask(&self, req: &BackendRequest) -> Result<BackendReply, BackendError> {
        self.ask_with_cancel(req, None)
    }
}

impl CliBackend {
    pub(crate) fn ask_with_cancel(
        &self,
        req: &BackendRequest,
        cancel: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<BackendReply, BackendError> {
        if cancel.is_some_and(|c| *c.borrow()) {
            return Err(BackendError::Cancelled(format!("{} 已取消", self.cmd)));
        }
        let exe = resolve_command(&self.cmd).ok_or_else(|| {
            BackendError::Unavailable(format!("命令 {} 不在 PATH 里", self.cmd))
        })?;
        let model_snapshot = crate::settings::resolve_model_endpoint_and_key(&self.context);
        validate_isolated_cli_settings_with_snapshot(
            &self.context,
            model_snapshot.as_ref().ok(),
            &self.args,
            &self.env,
        )
        .map_err(BackendError::Config)?;
        // 输出走**临时文件**而不是管道：管道有两个坑 ——
        // ① 缓冲区写满会阻塞子进程；② `wait_with_output` 没有超时，
        //    CLI 后端是 agent（会自己跑工具循环），实测长提示词下能跑 19 分钟。
        // 文件 + try_wait 轮询能同时解决这两件事。
        static CLI_STAMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = CLI_STAMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = format!(
            "{}-{}-{seq}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let out_path = self
            .context
            .resolve_path(RuntimeArea::Logs, &format!("logs/cli-{stamp}.out"), PathIntent::WriteFile)
            .map_err(|e| BackendError::Failed(e.into()))?;
        let err_path = self
            .context
            .resolve_path(RuntimeArea::Logs, &format!("logs/cli-{stamp}.err"), PathIntent::WriteFile)
            .map_err(|e| BackendError::Failed(e.into()))?;
        let mut output_files = CliOutputFiles::new(&self.context, out_path, err_path)?;
        let out_file = output_files.open_stdout()?;
        let err_file = output_files.open_stderr()?;
        let mut cmd = crate::subprocess::command_without_console(crate::subprocess::external_path(&exe).map_err(BackendError::Config)?);
        cmd.args(self.args.iter().map(crate::subprocess::external_path).collect::<Result<Vec<_>, _>>().map_err(BackendError::Config)?)
            .stdin(std::process::Stdio::piped())
            .stdout(out_file)
            .stderr(err_file);
        configure_isolated_cli_environment(&mut cmd, &self.context)?;
        // Pass session key and token via environment so CLI backends need not guess them.
        for (k, v) in session_env_for_runtime(&self.context, &req.key) {
            cmd.env(k, v);
        }
        // 关掉自动更新：这几个 CLI 默认会自己升级，升级后命令行/输出格式都可能变，
        // 而我们对拍依赖它们的行为稳定。
        cmd.env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CODEX_DISABLE_UPDATE_CHECK", "1")
            .env("NO_COLOR", "1")
            .env("CI", "1");
        for (k, v) in &self.env {
            if isolated_environment_key(k) {
                return Err(BackendError::Config(format!(
                    "isolated backend {} cannot override selected runtime environment variable {k}",
                    self.id
                )));
            }
            cmd.env(k, v);
        }
        let credentials = configure_cli_model_with_snapshot(&mut cmd, &self.cmd, &self.args, model_snapshot)?;
        let status = run_isolated_cli_with_cancel(cmd, &req.prompt, req.timeout_s, &self.cmd, cancel)?;
        // 进程已退出，从临时文件读结果
        let (stdout_text, stderr_text) = output_files.read_texts()?;
        let clean = |text: &str| {
            if credentials.is_empty() {
                text.to_string()
            } else {
                crate::activity::mask_log_text(text, &credentials)
            }
        };
        let text = decode_cli_exit(
            &clean(&stdout_text), &clean(&stderr_text), is_agy(&self.id, &self.cmd), &self.id, status.code(),
        )?;
        let text = clean(&text);
        Ok(BackendReply {
            text,
            backend: self.id.clone(),
        })
    }
}

/// Process completion is decoded before any answer or failure leaves the CLI boundary.
pub(crate) fn decode_cli_exit(
    stdout_text: &str,
    stderr_text: &str,
    structured: bool,
    id: &str,
    code: Option<i32>,
) -> Result<String, BackendError> {
    let result = decode_cli_output(stdout_text, structured, code == Some(0), stderr_text);
    result.map_err(|failure| {
        BackendError::Failed(format!(
            "{} command={id} exit_code={code:?}",
            failure.summary()
        ))
    })
}

fn is_agy(id: &str, cmd: &str) -> bool {
    let name = cmd.replace('\\', "/").rsplit('/').next().unwrap_or(cmd).to_ascii_lowercase();
    matches!(name.as_str(), "agy" | "agy.exe" | "agy.cmd" | "agy.bat")
        || id == "agy" || id.starts_with("agy-")
}

/// Decode the process envelope before extracting text. Only failed exits may
/// carry legacy diagnostics on stderr.
fn decode_cli_output(
    stdout: &str,
    structured: bool,
    success: bool,
    stderr: &str,
) -> Result<String, crate::model_failure::Failure> {
    use crate::model_failure::Failure;

    let parsed = serde_json::from_str::<Value>(stdout).ok();
    let events = if parsed.is_none() {
        cli_events(stdout)
    } else {
        None
    };
    if let Some(failure) = parsed.as_ref().and_then(json_output_failure).or_else(|| {
        events
            .as_ref()
            .and_then(|events| events.iter().find_map(json_output_failure))
    }) {
        return Err(failure);
    }
    if !success {
        let stderr_failure = Failure::classify("", stderr);
        if stderr.trim().is_empty() {
            return Err(Failure::classify("", stdout));
        }
        if stderr_failure.class == "backend" && stderr_failure.code == "BACKEND_ERROR" {
            let stdout_failure = Failure::classify("", stdout);
            if stdout_failure.class == "refusal" {
                return Err(stdout_failure);
            }
        }
        return Err(stderr_failure);
    }
    if stdout.trim().is_empty() {
        return Err(Failure::new("empty-response", "EMPTY_ANSWER"));
    }
    let answer = match parsed.as_ref() {
        Some(value) if value.is_object() => cli_json_answer(value, structured)
            .ok_or_else(|| Failure::new("backend", "INVALID_RESULT"))?,
        _ if structured => {
            return Err(Failure::new("backend", "INVALID_RESULT"));
        }
        _ => match events.as_ref() {
            Some(events) => cli_events_answer(events, structured)
                .ok_or_else(|| Failure::new("backend", "INVALID_RESULT"))?,
            None => stdout.to_owned(),
        },
    };
    if answer.trim().is_empty() {
        return Err(Failure::new("empty-response", "EMPTY_ANSWER"));
    }
    Ok(answer)
}

fn cli_json_answer(value: &Value, agy: bool) -> Option<String> {
    if agy {
        return value["response"].as_str().map(str::to_owned);
    }
    ["response", "result", "text"]
        .into_iter()
        .find_map(|key| value[key].as_str())
        .or_else(|| {
            value
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .or_else(|| {
            let parts = value.pointer("/candidates/0/content/parts")?.as_array()?;
            Some(
                parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
            )
        })
}

/// A JSON-lines stream must consist entirely of typed CLI events. A JSON
/// example within a prose answer does not establish a protocol.
fn cli_events(stdout: &str) -> Option<Vec<Value>> {
    let events: Vec<Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line).ok().filter(|value| {
                matches!(
                    value["type"].as_str(),
                    Some(
                        "start"
                            | "result"
                            | "error"
                            | "refusal"
                            | "system"
                            | "assistant"
                            | "user"
                            | "stream_event"
                            | "step_start"
                            | "step_finish"
                            | "text"
                            | "tool_use"
                            | "reasoning"
                    )
                )
            })
        })
        .collect::<Option<_>>()?;
    (events.len() > 1).then_some(events)
}

fn cli_events_answer(events: &[Value], structured: bool) -> Option<String> {
    if let Some(result_text) = events
        .iter()
        .rev()
        .filter(|event| event["type"] == "result")
        .find_map(|event| cli_json_answer(event, structured))
        .filter(|text| !text.trim().is_empty())
    {
        return Some(result_text);
    }
    let mut collected = String::new();
    let mut saw_text_field = false;
    let mut push_text = |text: &str| {
        saw_text_field = true;
        collected.push_str(text);
    };
    for event in events {
        match event["type"].as_str() {
            Some("assistant") => {
                if let Some(content) = event.pointer("/message/content") {
                    match content {
                        Value::String(text) => push_text(text),
                        Value::Array(parts) => {
                            for part in parts {
                                let part_type = part["type"].as_str();
                                if matches!(part_type, None | Some("text")) {
                                    if let Some(text) = part["text"].as_str() {
                                        push_text(text);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                } else if let Some(text) = cli_json_answer(event, structured)
                    .or_else(|| event["content"].as_str().map(str::to_owned))
                {
                    push_text(&text);
                }
            }
            Some("text") => {
                if let Some(text) = event
                    .pointer("/part/text")
                    .and_then(Value::as_str)
                    .or_else(|| event["text"].as_str())
                    .or_else(|| event.pointer("/delta/text").and_then(Value::as_str))
                {
                    push_text(text);
                }
            }
            Some("stream_event") => {
                let delta_type = event.pointer("/event/delta/type").and_then(Value::as_str);
                if matches!(delta_type, None | Some("text_delta")) {
                    if let Some(text) = event.pointer("/event/delta/text").and_then(Value::as_str) {
                        push_text(text);
                    }
                }
                if event.pointer("/event/content_block/type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = event
                        .pointer("/event/content_block/text")
                        .and_then(Value::as_str)
                    {
                        push_text(text);
                    }
                }
            }
            Some("result") => {
                if let Some(text) = cli_json_answer(event, structured) {
                    push_text(&text);
                }
            }
            _ => {}
        }
    }
    saw_text_field.then_some(collected)
}

pub(crate) fn json_output_failure(value: &Value) -> Option<crate::model_failure::Failure> {
    use crate::model_failure::Failure;

    let error = value
        .get("error")
        .filter(|v| !v.is_null() && **v != Value::Bool(false));
    let status = value["status"]
        .as_u64()
        .filter(|status| (400..600).contains(status));
    if let Some(status @ (408 | 429 | 500..=599)) = status {
        return Some(classify_cli_error(&status.to_string(), ""));
    }
    if value["type"] == "refusal" {
        return Some(Failure::new("refusal", "MODEL_REFUSAL"));
    }
    let error_result = status.is_some()
        || error.is_some()
        || value["is_error"] == true
        || value["isError"] == true
        || value["type"] == "error"
        || value["status"] == "error"
        || value["ok"] == false
        || value["success"] == false
        || value["errorMessage"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        || value["subtype"]
            .as_str()
            .is_some_and(|s| s.starts_with("error"));
    if error_result {
        let code = error
            .and_then(|error| {
                ["code", "type", "status"]
                    .into_iter()
                    .find_map(|name| error_code(&error[name]))
            })
            .or_else(|| error_code(&value["code"]))
            .or_else(|| status.map(|status| status.to_string()))
            .unwrap_or_default();
        let message = error
            .and_then(|error| error["message"].as_str().or_else(|| error.as_str()))
            .or_else(|| value["errorMessage"].as_str())
            .or_else(|| value["message"].as_str())
            .unwrap_or_default();
        return Some(classify_cli_error(&code, message));
    }
    let choice = &value["choices"][0];
    let candidates = value["candidates"].as_array();
    if value["stop_reason"] == "refusal"
        || is_refusal_field(&value["refusal"])
        || is_refusal_field(&choice["message"]["refusal"])
        || choice["finish_reason"] == "content_filter"
        || value
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !matches!(reason, "" | "BLOCK_REASON_UNSPECIFIED"))
        || candidates.is_some_and(Vec::is_empty)
        || matches!(
            value["candidates"][0]["finishReason"].as_str(),
            Some("SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "RECITATION")
        )
    {
        return Some(Failure::new("refusal", "MODEL_REFUSAL"));
    }
    None
}

fn error_code(value: &Value) -> Option<String> {
    match value {
        Value::String(code) if !code.is_empty() => Some(code.clone()),
        Value::Number(code) => Some(code.to_string()),
        _ => None,
    }
}

fn is_refusal_field(value: &Value) -> bool {
    *value == true || value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn classify_cli_error(code: &str, message: &str) -> crate::model_failure::Failure {
    use crate::model_failure::Failure;

    match code.parse::<u16>() {
        Ok(408) => Failure::new("timeout", code),
        Ok(500..=599) => Failure::new("backend", code),
        _ => Failure::classify(code, message),
    }
}

pub fn plain_output_failure(answer: &str) -> Option<crate::model_failure::Failure> {
    use crate::model_failure::Failure;
    if answer.trim().is_empty() { return Some(Failure::new("empty-response", "EMPTY_ANSWER")); }
    static DIAGNOSTIC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let diagnostic = DIAGNOSTIC.get_or_init(|| regex::Regex::new(
        r"(?im)^\s*(?:traceback \(most recent call last\):|[a-z_][a-z0-9_.]*(?:error|exception):|exception:|error:|api error:|fatal:|\[error\]|http(?:/\d(?:\.\d)?)?\s+[45]\d{2}\b|(?:<!doctype html|<html|<head|<body)\b|thread '[^']*' panicked|the prompt could not be submitted|the prompt was blocked|i cannot assist with|i can't assist with)"
    ).unwrap());
    diagnostic.is_match(answer).then(|| Failure::classify("", answer))
}

const ISOLATED_CLI_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

fn join_cli_writer<'scope>(
    writer: std::thread::ScopedJoinHandle<'scope, Result<(), String>>,
) -> Result<(), String> {
    writer
        .join()
        .map_err(|_| "stdin writer thread panicked".to_string())?
}

fn abort_and_join_cli<'scope>(
    tree: &mut crate::process_tree::ProcessTree,
    writer: Option<std::thread::ScopedJoinHandle<'scope, Result<(), String>>>,
    reason: String,
) -> BackendError {
    let cleanup_error = tree.terminate_and_reap().err();
    let force_close_error = cleanup_error
        .as_ref()
        .and_then(|_| tree.force_close().err());
    let stop_unconfirmed = cleanup_error.is_some() && force_close_error.is_some();
    let writer_error = writer.and_then(|writer| join_cli_writer(writer).err());
    let details = cleanup_error
        .into_iter()
        .map(|error| format!("process-tree cleanup failed: {error}"))
        .chain(force_close_error.map(|error| format!("force-close cleanup failed: {error}")))
        .chain(writer_error.map(|error| format!("stdin writer cleanup failed: {error}")))
        .collect::<Vec<_>>();
    if details.is_empty() {
        BackendError::Failed(reason)
    } else if stop_unconfirmed {
        BackendError::StopUnconfirmed(format!("{reason}; cleanup detail: {}", details.join("; ")))
    } else {
        BackendError::Failed(format!("{reason}; cleanup detail: {}", details.join("; ")))
    }
}

fn finish_cli_root_exit(
    tree: &mut crate::process_tree::ProcessTree,
    status: ExitStatus,
) -> Result<ExitStatus, BackendError> {
    match tree.terminate_and_reap() {
        Ok(()) => Ok(status),
        Err(error) => {
            let force_close = tree.force_close().err();
            let stop_unconfirmed = force_close.is_some();
            let details = force_close
                .map(|detail| format!("; force-close cleanup was not confirmed: {detail}"))
                .unwrap_or_default();
            let msg = format!(
                "CLI root exited but the contained process tree could not be confirmed stopped: {error}{details}"
            );
            if stop_unconfirmed {
                Err(BackendError::StopUnconfirmed(msg))
            } else {
                Err(BackendError::Failed(msg))
            }
        }
    }
}

#[cfg(test)]
fn run_isolated_cli(
    command: Command,
    prompt: &str,
    timeout_s: u64,
    command_name: &str,
) -> Result<ExitStatus, BackendError> {
    run_isolated_cli_with_cancel(command, prompt, timeout_s, command_name, None)
}

fn run_isolated_cli_with_cancel(
    command: Command,
    prompt: &str,
    timeout_s: u64,
    command_name: &str,
    cancel: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<ExitStatus, BackendError> {
    use crate::process_tree::{ProcessTree, SpawnError};
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    if cancel.is_some_and(|c| *c.borrow()) {
        return Err(BackendError::Cancelled(format!("{command_name} 已取消")));
    }
    let timeout = Duration::from_secs(timeout_s.clamp(5, 3600));
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| BackendError::Failed("isolated CLI timeout is out of range".into()))?;
    std::thread::scope(|scope| {
        let mut tree = ProcessTree::spawn_with_deadline(command, deadline).map_err(|failure| match failure {
            SpawnError::Deadline(detail) => {
                BackendError::Failed(format!("{command_name} 超时（{timeout_s}s）：{detail}"))
            }
            SpawnError::Failed(error) => {
                BackendError::Failed(format!("启动隔离 {command_name} 失败：{error}"))
            }
        })?;
        if cancel.is_some_and(|c| *c.borrow()) {
            return Err(match abort_and_join_cli(&mut tree, None, format!("{command_name} 已取消")) {
                stop @ BackendError::StopUnconfirmed(_) => stop,
                other => BackendError::Cancelled(other.message().to_string()),
            });
        }
        if Instant::now() >= deadline {
            return Err(abort_and_join_cli(
                &mut tree,
                None,
                format!("{command_name} 超时（{timeout_s}s）"),
            ));
        }
        let Some(mut stdin) = tree.take_stdin() else {
            return Err(abort_and_join_cli(
                &mut tree,
                None,
                format!("{command_name} 没有可用的标准输入管道"),
            ));
        };
        let writer = std::thread::Builder::new()
            .name("isolated-cli-stdin".into())
            .spawn_scoped(scope, move || {
                let result = stdin
                    .write_all(prompt.as_bytes())
                    .map_err(|error| error.to_string());
                drop(stdin);
                result
            });
        let mut writer = match writer {
            Ok(writer) => Some(writer),
            Err(error) => {
                return Err(abort_and_join_cli(
                    &mut tree,
                    None,
                    format!("启动 {command_name} 标准输入写入线程失败：{error}"),
                ))
            }
        };

        loop {
            if cancel.is_some_and(|c| *c.borrow()) {
                return Err(match abort_and_join_cli(
                    &mut tree,
                    writer.take(),
                    format!("{command_name} 已取消"),
                ) {
                    stop @ BackendError::StopUnconfirmed(_) => stop,
                    other => BackendError::Cancelled(other.message().to_string()),
                });
            }
            if Instant::now() >= deadline {
                return Err(abort_and_join_cli(
                    &mut tree,
                    writer.take(),
                    format!("{command_name} 超时（{timeout_s}s）"),
                ));
            }
            if writer.as_ref().is_some_and(|writer| writer.is_finished()) {
                let result = join_cli_writer(writer.take().expect("finished writer handle"));
                if let Err(error) = result {
                    return Err(abort_and_join_cli(
                        &mut tree,
                        None,
                        format!("写入 {command_name} 标准输入失败：{error}"),
                    ));
                }
            }
            match tree.try_wait_root() {
                Ok(Some(status)) => {
                    if writer.is_some() {
                        let cleanup_error = tree.terminate_and_reap().err();
                        let force_close_error = cleanup_error
                            .as_ref()
                            .and_then(|_| tree.force_close().err());
                        let writer_error = writer.take().and_then(|writer| join_cli_writer(writer).err());
                        let mut details = Vec::new();
                        if let Some(error) = cleanup_error {
                            details.push(format!("process-tree cleanup failed: {error}"));
                        }
                        if let Some(error) = force_close_error {
                            details.push(format!("force-close cleanup failed: {error}"));
                        }
                        if let Some(error) = writer_error {
                            details.push(format!("prompt input was incomplete: {error}"));
                        }
                        if !details.is_empty() {
                            return Err(BackendError::Failed(format!(
                                "{command_name} exited before isolated stdin delivery completed; {}",
                                details.join("; ")
                            )));
                        }
                    }
                    return finish_cli_root_exit(&mut tree, status);
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(abort_and_join_cli(
                        &mut tree,
                        writer.take(),
                        format!("等待 {command_name} 根进程失败：{error}"),
                    ))
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(ISOLATED_CLI_POLL_INTERVAL));
        }
    })
}

/// Output captures are unique candidate-root files and are removed on every exit path, including
/// spawn errors, stdin failures, wait failures, and timeout. This also prevents stale plaintext
/// prompts or model output from surviving a failed CLI attempt.
struct CliOutputFiles {
    context: RuntimeContext,
    stdout: PathBuf,
    stderr: PathBuf,
    stdout_created: bool,
    stderr_created: bool,
}

impl CliOutputFiles {
    fn new(context: &RuntimeContext, stdout: PathBuf, stderr: PathBuf) -> Result<Self, BackendError> {
        Ok(Self {
            context: context.clone(),
            stdout,
            stderr,
            stdout_created: false,
            stderr_created: false,
        })
    }

    fn open_stdout(&mut self) -> Result<Stdio, BackendError> {
        let capture = self.open_capture(&self.stdout)?;
        self.stdout_created = true;
        Ok(capture)
    }

    fn open_stderr(&mut self) -> Result<Stdio, BackendError> {
        let capture = self.open_capture(&self.stderr)?;
        self.stderr_created = true;
        Ok(capture)
    }

    fn open_capture(&self, path: &std::path::Path) -> Result<Stdio, BackendError> {
        let relative = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
            BackendError::Failed("runtime CLI capture path is unavailable".into())
        })?;
        let relative = format!("logs/{relative}");
        let checked = self
            .context
            .resolve_path(RuntimeArea::Logs, &relative, PathIntent::WriteFile)
            .map_err(|error| BackendError::Failed(error.into()))?;
        if checked != path {
            return Err(BackendError::Failed("runtime CLI capture path is unavailable".into()));
        }
        crate::guarded_fs::create_protected_file(path, crate::guarded_fs::AclPolicy::OwnerOnly)
            .map(Stdio::from)
            .map_err(|error| BackendError::Failed(format!("创建候选 CLI 输出文件失败：{error}")))
    }

    fn read_texts(&self) -> Result<(String, String), BackendError> {
        let read = |path: &PathBuf| {
            let relative = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
                BackendError::Failed("runtime CLI capture path is unavailable".into())
            })?;
            self.context
                .read_text(RuntimeArea::Logs, &format!("logs/{relative}"))
                .map_err(|error| BackendError::Failed(error.into()))
        };
        Ok((read(&self.stdout)?, read(&self.stderr)?))
    }
}

impl Drop for CliOutputFiles {
    fn drop(&mut self) {
        for (path, created) in [
            (&self.stdout, self.stdout_created),
            (&self.stderr, self.stderr_created),
        ] {
            if !created {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                let _ = self.context.remove_file(RuntimeArea::Logs, &format!("logs/{name}"));
            }
        }
    }
}

/// Variables that name a user profile, credential source, or model gateway are owned by the
/// selected runtime in isolated mode. Candidate `backends[].env` remains available for explicit
/// tool-specific settings, including an explicitly selected API key, but cannot redirect those
/// protected paths or replace the fake model endpoint.
fn isolated_environment_key(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "HOME"
            | "USERPROFILE"
            | "DSH_HOME"
            | "DSH_CREDENTIALS"
            | "APPDATA"
            | "LOCALAPPDATA"
            | "XDG_CONFIG_HOME"
            | "XDG_CACHE_HOME"
            | "XDG_DATA_HOME"
            | "TEMP"
            | "TMP"
            | "ANTHROPIC_BASE_URL"
            | "OPENAI_BASE_URL"
            | "HER_RUNTIME_ROOT"
            | "PATH"
            | "PATHEXT"
            | "SYSTEMROOT"
            | "WINDIR"
            | "COMSPEC"
            | "SYSTEMDRIVE"
    )
}

fn selected_dependency_url_with_snapshot(
    context: &RuntimeContext,
    snapshot: Option<&crate::settings::ModelEndpointSnapshot>,
    value: &str,
) -> bool {
    let is_stale_default = snapshot.is_some_and(|snap| !snap.matches_default())
        && context.dependency_url("model").is_some_and(|d| {
            let canonical_d = crate::runtime::canonical_model_endpoint(d);
            let canonical_v = crate::runtime::canonical_model_endpoint(value);
            canonical_v == canonical_d
                || canonical_v == crate::runtime::model_openai_base_url(&canonical_d)
        });
    if !is_stale_default
        && ["onebot", "onebot_ws", "relay"]
            .iter()
            .filter_map(|name| context.dependency_url(name))
            .any(|selected| value == selected)
    {
        return true;
    }
    let Some(effective) = snapshot.and_then(|snap| snap.effective_endpoint.as_deref()) else {
        return false;
    };
    let canonical = crate::runtime::canonical_model_endpoint(value);
    canonical == effective || canonical == crate::runtime::model_openai_base_url(effective)
}

#[cfg(test)]
fn selected_dependency_url(context: &RuntimeContext, value: &str) -> bool {
    let snapshot = crate::settings::resolve_model_endpoint_and_key(context).ok();
    selected_dependency_url_with_snapshot(context, snapshot.as_ref(), value)
}

fn path_is_within_runtime(context: &RuntimeContext, value: &str) -> bool {
    let root = context.runtime_root();
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return false;
    }
    let root = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(_) => return false,
    };
    let candidate = match std::fs::canonicalize(&path) {
        Ok(path) => path,
        Err(_) => {
            let Some(file_name) = path.file_name() else { return false };
            let Some(parent) = path.parent().and_then(|parent| std::fs::canonicalize(parent).ok()) else {
                return false;
            };
            parent.join(file_name)
        }
    };
    candidate.starts_with(root)
}

fn argument_path(value: &str) -> Option<&str> {
    let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
    if let Some((_, assigned)) = value.split_once('=') {
        let assigned = assigned.trim().trim_matches(|ch| ch == '"' || ch == '\'');
        if !assigned.is_empty() {
            return Some(assigned);
        }
    }
    Some(value)
}

fn is_windows_command_switch(value: &str) -> bool {
    // `cmd.exe /C <script>` is a supported legacy CLI invocation. Its slash-prefixed switches
    // are not filesystem paths and must not be canonicalized as drive-root paths on Windows.
    cfg!(windows)
        && ["/c", "/d", "/k", "/s"]
            .iter()
            .any(|switch| value.eq_ignore_ascii_case(switch))
}

fn contains_parent_component(value: &str) -> bool {
    value
        .split(['/', '\\'])
        .any(|component| component == "..")
}

fn validate_isolated_cli_settings_with_snapshot(
    context: &RuntimeContext,
    snapshot: Option<&crate::settings::ModelEndpointSnapshot>,
    args: &[String],
    env: &[(String, String)],
) -> Result<(), String> {
    for value in args {
        let value = argument_path(value).unwrap_or_default();
        if is_windows_command_switch(value) {
            continue;
        }
        if value.contains("://") && !selected_dependency_url_with_snapshot(context, snapshot, value) {
            return Err("isolated CLI arguments may only use selected runtime dependency URLs".into());
        }
        if contains_parent_component(value) {
            return Err("isolated CLI arguments cannot traverse outside the selected runtime".into());
        }
        if PathBuf::from(value).is_absolute() && !path_is_within_runtime(context, value) {
            return Err("isolated CLI arguments cannot reference paths outside the selected runtime".into());
        }
    }
    for (key, value) in env {
        if isolated_environment_key(key) {
            return Err(format!("isolated backend cannot override selected runtime environment variable {key}"));
        }
        if value.contains("://") && !selected_dependency_url_with_snapshot(context, snapshot, value) {
            return Err(format!("isolated backend environment variable {key} must use a selected runtime dependency"));
        }
        let key_upper = key.to_ascii_uppercase();
        if (key_upper.contains("PATH") || key_upper.contains("FILE") || key_upper.contains("DIR"))
            && PathBuf::from(value).is_absolute()
            && !path_is_within_runtime(context, value)
        {
            return Err(format!("isolated backend environment variable {key} cannot reference paths outside the selected runtime"));
        }
        if contains_parent_component(value) && (key_upper.contains("PATH") || key_upper.contains("FILE") || key_upper.contains("DIR")) {
            return Err(format!("isolated backend environment variable {key} cannot traverse outside the selected runtime"));
        }
    }
    Ok(())
}

#[cfg(test)]
fn validate_isolated_cli_settings(
    context: &RuntimeContext,
    args: &[String],
    env: &[(String, String)],
) -> Result<(), String> {
    let snapshot = crate::settings::resolve_model_endpoint_and_key(context).ok();
    validate_isolated_cli_settings_with_snapshot(context, snapshot.as_ref(), args, env)
}

fn configure_isolated_cli_environment(
    command: &mut Command,
    context: &RuntimeContext,
) -> Result<(), BackendError> {
    command.env_clear();
    let profile = context
        .resolve_path(RuntimeArea::Data, "cli-profile", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let appdata = context
        .resolve_path(RuntimeArea::Data, "cli-profile/AppData/Roaming", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let local_appdata = context
        .resolve_path(RuntimeArea::Data, "cli-profile/AppData/Local", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let xdg_config = context
        .resolve_path(RuntimeArea::Data, "cli-profile/.config", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let xdg_cache = context
        .resolve_path(RuntimeArea::Data, "cli-profile/.cache", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let xdg_data = context
        .resolve_path(RuntimeArea::Data, "cli-profile/.local/share", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let temp = context
        .resolve_path(RuntimeArea::Data, "tmp", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;
    let cwd = context
        .resolve_path(RuntimeArea::Resources, "", PathIntent::CreateDirectory)
        .map_err(|error| BackendError::Failed(error.into()))?;

    // Keep only host execution primitives. User profiles, app-data directories, credentials,
    // shell startup files, and model URLs are never inherited from the parent process.
    for key in ["PATH", "PATHEXT", "SystemRoot", "WINDIR", "COMSPEC", "SystemDrive"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let ordinary = |path: &PathBuf| crate::subprocess::external_path(path).map_err(BackendError::Config);
    command
        .env("HOME", ordinary(&profile)?)
        .env("USERPROFILE", ordinary(&profile)?)
        .env("APPDATA", ordinary(&appdata)?)
        .env("LOCALAPPDATA", ordinary(&local_appdata)?)
        .env("XDG_CONFIG_HOME", ordinary(&xdg_config)?)
        .env("XDG_CACHE_HOME", ordinary(&xdg_cache)?)
        .env("XDG_DATA_HOME", ordinary(&xdg_data)?)
        .env("TEMP", ordinary(&temp)?)
        .env("TMP", ordinary(&temp)?)
        .current_dir(ordinary(&cwd)?)
        .env("HER_RUNTIME_ROOT", crate::subprocess::external_path(context.runtime_root()).map_err(BackendError::Config)?);
    Ok(())
}

const BASE_URL_BOUND_CLI_KEY_ALIASES: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
];
const OPENCODE_CLI_KEY_ALIASES: [&str; 2] = [
    "OPENCODE_GO_API_KEY", "OPENCODE_API_KEY",
];
const CLI_MODEL_KEY_ALIASES: [&str; 5] = [
    "OPENCODE_GO_API_KEY", "OPENCODE_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
];
const CLI_MODEL_KEY_MISSING: &str = "Set cliModel.apiKey in Settings before using the CLI model.";
const OPENCODE_ENDPOINT_MISMATCH: &str = "OpenCode CLI backends require the default model endpoint because OpenCode uses its local provider profile instead of ANTHROPIC_BASE_URL/OPENAI_BASE_URL.";

fn is_opencode_command(cmd: &str) -> bool {
    let leaf = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd);
    std::path::Path::new(leaf)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("opencode"))
}

fn is_opencode_invocation(cmd: &str, args: &[String]) -> bool {
    if is_opencode_command(cmd) {
        return true;
    }
    args.iter().any(|arg| {
        arg.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '\'' | '"' | '`' | '&' | '|' | ';' | '(' | ')' | '{' | '}' | '<' | '>' | '$' | '!'
                )
        })
        .filter(|token| !token.is_empty())
        .any(is_opencode_command)
    })
}

fn is_cli_model_key(name: &str) -> bool {
    CLI_MODEL_KEY_ALIASES.iter().any(|alias| {
        if cfg!(windows) { alias.eq_ignore_ascii_case(name) } else { *alias == name }
    })
}

fn explicit_cli_model_key(name: &str, value: &str) -> bool {
    is_cli_model_key(name) && !value.trim().is_empty()
}

fn configured_backends(cfg: &Value) -> &[Value] {
    let section = &cfg["backends"];
    section.as_array().or_else(|| section["list"].as_array()).map_or(&[], Vec::as_slice)
}

/// A presence-only health advisory for configured CLI candidates without a usable model key.
pub(crate) fn cli_model_notice(context: &RuntimeContext, cfg: &Value) -> Option<&'static str> {
    let cli_candidates: Vec<_> = configured_backends(cfg)
        .iter()
        .filter(|item| item["kind"].as_str().unwrap_or("cli") == "cli")
        .collect();
    if cli_candidates.is_empty() {
        return None;
    }
    let Ok(snapshot) = crate::settings::resolve_model_endpoint_and_key(context) else {
        return Some("Settings could not read cliModel.apiKey.");
    };
    let allow_explicit = snapshot.matches_default();
    if !allow_explicit
        && cli_candidates.iter().any(|item| {
            let Some(cmd) = item["cmd"].as_str() else { return false };
            let args: Vec<String> = item["args"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            is_opencode_invocation(cmd, &args)
        })
    {
        return Some(OPENCODE_ENDPOINT_MISMATCH);
    }
    let needs_key = cli_candidates.iter().any(|item| {
        !(allow_explicit
            && item["env"].as_object().is_some_and(|env| {
                env.iter().any(|(name, value)| value.as_str().is_some_and(|value| explicit_cli_model_key(name, value)))
            }))
    });
    if !needs_key {
        return None;
    }
    if snapshot.effective_endpoint.is_none() || snapshot.cli_model_key.is_none() {
        Some(CLI_MODEL_KEY_MISSING)
    } else {
        None
    }
}

fn configure_cli_model_with_snapshot(
    command: &mut Command,
    cmd_name: &str,
    args: &[String],
    snapshot: Result<crate::settings::ModelEndpointSnapshot, String>,
) -> Result<Vec<String>, BackendError> {
    let snapshot = snapshot
        .map_err(|_| BackendError::Config("Settings could not read cliModel.apiKey.".into()))?;
    let matches_default = snapshot.matches_default();
    if !matches_default {
        let strip_keys: Vec<std::ffi::OsString> = command
            .get_envs()
            .filter_map(|(name, value)| {
                value?;
                let key = name.to_str()?;
                let is_opencode_key = OPENCODE_CLI_KEY_ALIASES.iter().any(|alias| {
                    if cfg!(windows) {
                        alias.eq_ignore_ascii_case(key)
                    } else {
                        *alias == key
                    }
                });
                is_opencode_key.then(|| name.to_os_string())
            })
            .collect();
        for name in strip_keys {
            command.env_remove(name);
        }
        if is_opencode_invocation(cmd_name, args) {
            return Err(BackendError::Config(OPENCODE_ENDPOINT_MISMATCH.into()));
        }
    }
    let model_url = snapshot
        .effective_endpoint
        .as_deref()
        .ok_or_else(|| BackendError::Failed("runtime model dependency is unavailable".into()))?;
    command.env("ANTHROPIC_BASE_URL", model_url)
        .env("OPENAI_BASE_URL", crate::runtime::model_openai_base_url(model_url));
    if let Some(key) = snapshot.cli_model_key {
        let extra = if matches_default { OPENCODE_CLI_KEY_ALIASES.as_slice() } else { &[] };
        for name in BASE_URL_BOUND_CLI_KEY_ALIASES.iter().chain(extra.iter()) {
            command.env(name, &key);
        }
        return Ok(vec![key]);
    }
    if !matches_default {
        return Err(BackendError::Config(CLI_MODEL_KEY_MISSING.into()));
    }
    let mut explicit: Vec<_> = command.get_envs()
        .filter_map(|(name, value)| Some((name.to_str()?, value?.to_str()?)))
        .filter(|(name, value)| explicit_cli_model_key(name, value))
        .map(|(_, value)| value.to_string())
        .collect();
    if explicit.is_empty() {
        return Err(BackendError::Config(CLI_MODEL_KEY_MISSING.into()));
    }
    explicit.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    Ok(explicit)
}

#[cfg(test)]
fn configure_cli_model(command: &mut Command, context: &RuntimeContext) -> Result<Vec<String>, BackendError> {
    let cmd_name = command.get_program().to_string_lossy().into_owned();
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    configure_cli_model_with_snapshot(
        command,
        &cmd_name,
        &args,
        crate::settings::resolve_model_endpoint_and_key(context),
    )
}

/// Run the configured CLI backend `id` with optional cancellation signal.
pub(crate) fn run_cli_by_id_with_cancel(
    context: &RuntimeContext,
    cfg: &Value,
    id: &str,
    key: &str,
    prompt: &str,
    timeout_s: u64,
    cancel: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<(String, String), BackendError> {
    if cancel.is_some_and(|c| *c.borrow()) {
        return Err(BackendError::Cancelled(format!("后端 {id} 已取消")));
    }
    let entries = build_backend_entries(context, cfg)?;
    let target = entries
        .into_iter()
        .find(|entry| entry.id() == id)
        .ok_or_else(|| BackendError::Config(format!("backends 里没有 id={id} 的后端")))?;
    let target = match target {
        BackendEntry::Ready(b) => b,
        BackendEntry::InvalidCli { error, .. } => return Err(error),
    };
    if !target.available() {
        return Err(BackendError::Unavailable(format!("后端 {id} 不可用")));
    }
    let req = BackendRequest {
        key: key.to_string(),
        prompt: prompt.to_string(),
        timeout_s,
    };
    target
        .ask_with_cancel(&req, cancel)
        .map(|r| (id.to_string(), r.text))
}

/// 按 id 跑指定的 CLI 后端（会话级后端覆盖用）。
pub fn cli_fallback_by_id_with_runtime(
    context: &RuntimeContext,
    cfg: &Value,
    id: &str,
    key: &str,
    prompt: &str,
    timeout_s: u64,
) -> Result<(String, String), String> {
    run_cli_by_id_with_cancel(context, cfg, id, key, prompt, timeout_s, None)
        .map_err(|e| e.message().to_string())
}

/// 该会话的 agentToken，展开成 MCP 服务器认的环境变量。
///
/// 为什么要从文件读而不是让模型传：CLI 后端的模型不知道会话身份（它没有桥接的上下文），
/// 实测让它传 token 会得到「未授权」。这里从 social-v2.json 取，随调用注入。
/// 读不到就返回空表 —— 不报错：没有会话的后端（如 probe）本来就不需要。
pub fn session_env_for_runtime(context: &RuntimeContext, key: &str) -> Vec<(String, String)> {
    if key.trim().is_empty() {
        return Vec::new();
    }
    let Ok(Some(conv)) = crate::conversation_state::ConversationState::for_runtime(context).read(key) else {
        return Vec::new();
    };
    let token = conv.token().unwrap_or("").trim();
    if token.is_empty() {
        return Vec::new();
    }
    vec![
        ("QQ_SESSION_KEY".to_string(), key.to_string()),
        ("QQ_SESSION_TOKEN".to_string(), token.to_string()),
    ]
}

/// 找到命令的真实路径（Windows 上 `opencode` 实际是 `opencode.cmd`）。
///
/// 为什么必须自己解析：`std::process::Command::new("opencode")` 在 Windows 上
/// **不会**按 PATHEXT 去找 .cmd/.ps1 —— 它只认 .exe，于是 npm 装的 CLI 一律
/// 报 `program not found`。实测就是这么翻车的：配置检查通过，实际拉起子进程
/// 却报启动失败。**"在不在 PATH 里"和"能不能启动"是两回事。**
pub fn resolve_command(cmd: &str) -> Option<std::path::PathBuf> {
    if cmd.contains('/') || cmd.contains('\\') {
        let p = std::path::Path::new(cmd);
        return if p.is_file() { Some(p.to_path_buf()) } else { None };
    }
    let path = std::env::var_os("PATH")?;
    let explicit_extension = std::path::Path::new(cmd).extension().is_some();
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .map(|s| s.to_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        if explicit_extension {
            let candidate = dir.join(cmd);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for ext in &exts {
            let candidate = dir.join(format!("{cmd}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 命令是否在 PATH 上（Windows 上还要认 .cmd/.bat/.exe）。
pub fn command_in_path(cmd: &str) -> bool {
    resolve_command(cmd).is_some()
}

enum BackendEntry {
    Ready(Box<CliBackend>),
    InvalidCli { id: String, error: BackendError },
}

impl BackendEntry {
    fn id(&self) -> &str {
        match self {
            Self::Ready(b) => b.id(),
            Self::InvalidCli { id, .. } => id,
        }
    }
}

fn build_backend_entries(
    context: &RuntimeContext,
    cfg: &Value,
) -> Result<Vec<BackendEntry>, BackendError> {
    let list = configured_backends(cfg);
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let has_cli = list
        .iter()
        .any(|item| item.get("kind").and_then(|v| v.as_str()).unwrap_or("cli") == "cli");
    let model_snapshot = has_cli
        .then(|| crate::settings::resolve_model_endpoint_and_key(context).ok())
        .flatten();
    let mut entries = Vec::with_capacity(list.len());
    for item in list {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return Err(BackendError::Config("backends 里有条目缺少 id".into()));
        }
        let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("cli");
        match kind {
            "cli" => match CliBackend::from_config_with_snapshot(
                context,
                model_snapshot.as_ref(),
                &id,
                item,
            ) {
                Ok(b) => entries.push(BackendEntry::Ready(Box::new(b))),
                Err(error) => entries.push(BackendEntry::InvalidCli { id, error }),
            },
            other => {
                return Err(BackendError::Config(format!(
                    "后端 {id} 的 kind={other} 不支持（只认 cli）"
                )))
            }
        }
    }
    Ok(entries)
}
#[cfg(test)]
mod tests {
    #[test]
    fn ticket219_cli_upgrade_requires_a_stored_or_explicit_key() {
        let (_root, context) = cli_credential_fixture();
        let mut child = std::process::Command::new("fixture-cli");
        super::configure_isolated_cli_environment(&mut child, &context).unwrap();
        child.env("OPENAI_API_KEY", "  ");
        let result = super::configure_cli_model(&mut child, &context);
        assert!(
            matches!(result, Err(super::BackendError::Config(ref text)) if text.contains("cliModel.apiKey") && text.contains("Settings")),
            "selected CLI did not require a credential from Settings"
        );
        child.env("OPENAI_API_KEY", "fixture-explicit-key");
        assert_eq!(super::configure_cli_model(&mut child, &context).unwrap(), ["fixture-explicit-key"]);
    }

    #[test]
    fn ticket219_cli_aliases_use_the_selected_base_urls() {
        use std::ffi::OsStr;
        let (_root, context) = cli_credential_fixture();
        for alias in super::CLI_MODEL_KEY_ALIASES {
            let mut child = std::process::Command::new("fixture-cli");
            child.env(alias, "fixture-explicit-key");
            super::configure_cli_model(&mut child, &context).unwrap();
            let env = child.get_envs().collect::<std::collections::HashMap<_, _>>();
            assert_eq!(env[OsStr::new(alias)], Some(OsStr::new("fixture-explicit-key")));
            assert!(
                env.get(OsStr::new("ANTHROPIC_BASE_URL")).copied().flatten() == Some(OsStr::new("http://127.0.0.1:1"))
                    && env.get(OsStr::new("OPENAI_BASE_URL")).copied().flatten() == Some(OsStr::new("http://127.0.0.1:1/v1")),
                "CLI aliases lost the selected relay base URLs"
            );
        }
    }

    struct CliCredentialFixture(std::path::PathBuf);
    impl Drop for CliCredentialFixture {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn cli_credential_fixture() -> (CliCredentialFixture, crate::runtime::RuntimeContext) {
        let fixture = CliCredentialFixture(crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-cli-secret-{}", crate::turn_ledger::mint_id("")
        ))));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(fixture.0.join(dir)).unwrap();
        }
        std::fs::write(fixture.0.join("config/config.json"), r#"{"consoleToken":"fixture-cli-token"}"#).unwrap();
        std::fs::write(fixture.0.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(fixture.0.join("user/dsh/.credentials.yaml"), "OPENCODE_GO_API_KEY: fixture-dsh-legacy").unwrap();
        std::fs::write(fixture.0.join("dependencies.json"), r#"{"model":"http://127.0.0.1:1","dsh":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}"#).unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&fixture.0).unwrap();
        (fixture, context)
    }

    #[test]
    fn ticket219_cli_injects_only_the_selected_model_credential() {
        let (fixture, context) = cli_credential_fixture();
        let root = &fixture.0;
        let dependencies = |model| {
            let value = serde_json::json!({"model": model, "dsh": "http://127.0.0.1:2", "onebot": "http://127.0.0.1:3"});
            std::fs::write(root.join("dependencies.json"), value.to_string()).unwrap();
            crate::runtime::RuntimeContext::from_root(root).unwrap()
        };
        let inspect = |context: &crate::runtime::RuntimeContext, expected: Option<&str>| {
            let mut child = std::process::Command::new("fixture-cli");
            super::configure_isolated_cli_environment(&mut child, context).unwrap();
            let key = super::configure_cli_model(&mut child, context).unwrap();
            assert_eq!(key.first().map(String::as_str), expected, "CLI selected the wrong credential");
            for name in ["OPENCODE_GO_API_KEY", "OPENCODE_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
                let actual = child.get_envs().find(|(key, _)| *key == std::ffi::OsStr::new(name)).and_then(|(_, value)| value);
                assert_eq!(actual, expected.map(std::ffi::OsStr::new), "CLI credential environment is missing or stale");
            }
            for name in ["DSH_HOME", "DSH_CREDENTIALS"] {
                assert!(!child.get_envs().any(|(key, _)| key == std::ffi::OsStr::new(name)));
            }
        };
        let setting = crate::settings::CLI_MODEL_API_KEY;
        for key in ["fixture-cli-original", "fixture-cli-rotation"] {
            crate::settings::apply(&context, setting.key, &serde_json::json!(key), "fixture", "console").unwrap();
            inspect(&context, Some(key));
        }
        let changed = dependencies("http://127.0.0.1:4");
        let mut child = std::process::Command::new("fixture-cli");
        let _ = super::configure_cli_model(&mut child, &changed);
        assert!(
            !child.get_envs().any(|(name, value)| value.is_some() && name.to_str().is_some_and(super::is_cli_model_key)),
            "CLI accepted a credential after its endpoint changed"
        );
    }

    #[test]
    fn cli_model_preserves_explicit_path_prefix_on_https_model_endpoint() {
        let (fixture, _) = cli_credential_fixture();
        let prefixed = "https://api.example.com/compatible-mode/v1";
        let root = fixture.0.as_path();
        let write_and_bind = |model_url: &str, expected_openai: &str, key: &str| {
            std::fs::write(
                root.join("dependencies.json"),
                serde_json::json!({
                    "model": model_url,
                    "dsh": "http://127.0.0.1:2",
                    "onebot": "http://127.0.0.1:3",
                })
                .to_string(),
            )
            .unwrap();
            let ctx = crate::runtime::RuntimeContext::from_root(root).unwrap();
            crate::settings::apply(
                &ctx,
                crate::settings::CLI_MODEL_API_KEY.key,
                &serde_json::json!(key),
                "fixture",
                "console",
            )
            .unwrap();
            let mut child = std::process::Command::new("fixture-cli");
            super::configure_isolated_cli_environment(&mut child, &ctx).unwrap();
            let keys = super::configure_cli_model(&mut child, &ctx).unwrap();
            assert_eq!(keys, vec![key.to_string()]);
            let openai_base = child
                .get_envs()
                .find(|(name, _)| *name == std::ffi::OsStr::new("OPENAI_BASE_URL"))
                .and_then(|(_, val)| val);
            assert_eq!(openai_base, Some(std::ffi::OsStr::new(expected_openai)));
            assert!(super::selected_dependency_url(&ctx, expected_openai));
            ctx
        };

        let prefixed_ctx = write_and_bind(prefixed, prefixed, "fixture-https-cli-key");
        assert!(!super::selected_dependency_url(
            &prefixed_ctx,
            "https://api.example.com/compatible-mode/v1/v1"
        ));

        let bare = "https://api.example.com";
        let bare_ctx = write_and_bind(bare, "https://api.example.com/v1", "fixture-https-bare-key");
        assert!(super::selected_dependency_url(&bare_ctx, "https://api.example.com/v1"));
        assert!(!super::selected_dependency_url(&bare_ctx, "https://api.example.com/v2"));

        std::fs::write(
            root.join("dependencies.json"),
            serde_json::json!({
                "model": "https://api.example.com/other/v1",
                "dsh": "http://127.0.0.1:2",
                "onebot": "http://127.0.0.1:3",
            })
            .to_string(),
        )
        .unwrap();
        let changed = crate::runtime::RuntimeContext::from_root(root).unwrap();
        let mut child_changed = std::process::Command::new("fixture-cli");
        assert!(super::configure_cli_model(&mut child_changed, &changed).is_err());
    }

    #[test]
    fn ticket443_cli_model_tracks_harness_api_base_url_and_gates_explicit_env_keys() {
        use std::ffi::OsStr;
        let (fixture, context) = cli_credential_fixture();
        let override_ep = "https://cli-override.example.test/compatible-mode/v1";
        std::fs::write(
            fixture.0.join("config/config.json"),
            serde_json::json!({
                "consoleToken": "fixture-cli-token",
                "harness": { "apiBaseUrl": override_ep }
            })
            .to_string(),
        )
        .unwrap();
        assert!(super::selected_dependency_url(&context, override_ep));
        assert!(!super::selected_dependency_url(&context, "http://127.0.0.1:1"));

        let mut child = std::process::Command::new("fixture-cli");
        super::configure_isolated_cli_environment(&mut child, &context).unwrap();
        child.env("OPENAI_API_KEY", "fixture-explicit-legacy-key");
        let err = super::configure_cli_model(&mut child, &context).unwrap_err();
        assert!(
            err.message().contains("cliModel.apiKey"),
            "explicit env key must be refused when effective endpoint overrides dependencies.json: {}",
            err.message()
        );
        let cfg_with_explicit = serde_json::json!({
            "backends": [{"id": "c1", "kind": "cli", "cmd": "fixture", "env": {"OPENAI_API_KEY": "fixture-explicit-legacy-key"}}]
        });
        assert!(
            super::cli_model_notice(&context, &cfg_with_explicit).is_some(),
            "cli_model_notice must warn when E != D even if candidate has explicit env key"
        );

        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-bound-override-key"),
            "administrator",
            "console",
        )
        .unwrap();
        let mut child_ok = std::process::Command::new("fixture-cli");
        super::configure_isolated_cli_environment(&mut child_ok, &context).unwrap();
        let keys = super::configure_cli_model(&mut child_ok, &context).unwrap();
        assert_eq!(keys, vec!["fixture-bound-override-key".to_string()]);
        let envs: std::collections::HashMap<_, _> = child_ok.get_envs().collect();
        assert_eq!(envs.get(OsStr::new("ANTHROPIC_BASE_URL")).copied().flatten(), Some(OsStr::new(override_ep)));
        assert_eq!(envs.get(OsStr::new("OPENAI_BASE_URL")).copied().flatten(), Some(OsStr::new(override_ep)));
        assert_eq!(super::cli_model_notice(&context, &cfg_with_explicit), None);
    }

    #[test]
    fn ticket443_r5_cli_backend_construction_validates_against_effective_endpoint() {
        let (_fixture, context) = cli_credential_fixture();
        let override_ep = "https://cli-r5.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(override_ep),
            "administrator",
            "console",
        )
        .unwrap();
        let stale_d = context.dependency_url("model").unwrap();
        let stale_cfg = serde_json::json!({
            "cmd": "fixture-cli",
            "args": [format!("--endpoint={stale_d}")]
        });
        assert!(
            CliBackend::from_config_with_runtime(&context, "c1", &stale_cfg).is_err(),
            "construction must reject stale D url when effective endpoint overrides dependencies.json"
        );
        let ok_cfg = serde_json::json!({
            "cmd": "fixture-cli",
            "args": [format!("--endpoint={override_ep}")]
        });
        assert!(CliBackend::from_config_with_runtime(&context, "c1", &ok_cfg).is_ok());
    }

    #[test]
    fn retired_dsh_dependency_url_is_not_in_cli_allowlist() {
        let (_fixture, context) = cli_credential_fixture();
        assert!(
            !super::selected_dependency_url(&context, "http://127.0.0.1:2"),
            "legacy dsh URL must not be accepted in CLI URL allowlist"
        );
    }

    #[test]
    fn ticket443_r6_relay_collision_does_not_bypass_model_env_and_healthy_candidate_survives_stale_peer() {
        let (fixture, context) = cli_credential_fixture();
        let d_url = context.dependency_url("model").unwrap().to_string();
        let onebot_url = context.dependency_url("onebot").unwrap().to_string();
        // Set relay URL equal to baseline model D, then override harness.apiBaseUrl to E != D.
        std::fs::write(
            fixture.0.join("dependencies.json"),
            serde_json::json!({
                "model": d_url,
                "onebot": onebot_url,
                "relay": d_url,
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&fixture.0).unwrap();
        let override_ep = "https://cli-r6.example.test/v1";
        crate::settings::apply(
            &ctx,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(override_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &ctx,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r6-cli-key"),
            "administrator",
            "console",
        )
        .unwrap();

        for env_key in ["OPENAI_BASE_URL", "ANTHROPIC_BASE_URL"] {
            assert!(
                validate_isolated_cli_settings(&ctx, &[], &[(env_key.into(), override_ep.into())]).is_err(),
                "{env_key} must remain blocked by isolated_environment_key"
            );
        }
        assert!(
            validate_isolated_cli_settings(
                &ctx,
                &[format!("--endpoint={d_url}")],
                &[],
            )
            .is_err(),
            "arg equal to stale D must be refused even when relay shares D"
        );
        assert!(
            validate_isolated_cli_settings(
                &ctx,
                &[],
                &[("CUSTOM_MODEL_URL".into(), d_url.clone())],
            )
            .is_err(),
            "env var equal to stale D must be refused even when relay shares D"
        );
        assert!(
            validate_isolated_cli_settings(
                &ctx,
                &[format!("--endpoint={override_ep}")],
                &[("CUSTOM_MODEL_URL".into(), override_ep.into())],
            )
            .is_ok(),
            "args/env equal to effective E must be accepted"
        );

        let (cmd, args) = if cfg!(windows) {
            ("cmd", vec!["/C", "echo", "healthy-r6-ok"])
        } else {
            ("sh", vec!["-c", "echo healthy-r6-ok"])
        };
        let cfg = serde_json::json!({
            "backends": {
                "failoverFallback": true,
                "list": [
                    { "id": "stale-cli", "kind": "cli", "cmd": cmd, "args": [format!("--endpoint={d_url}")] },
                    { "id": "good-cli", "kind": "cli", "cmd": cmd, "args": args }
                ]
            }
        });
        let by_id_good = cli_fallback_by_id_with_runtime(&ctx, &cfg, "good-cli", "group:1", "hi", 5);
        assert_eq!(
            by_id_good.as_ref().map(|(id, text)| (id.as_str(), text.trim())),
            Ok(("good-cli", "healthy-r6-ok")),
            "selecting healthy candidate by id must succeed even with stale peer: {by_id_good:?}"
        );
        assert!(
            cli_fallback_by_id_with_runtime(&ctx, &cfg, "stale-cli", "group:1", "hi", 5).is_err(),
            "explicitly selecting stale candidate by id must still be rejected"
        );
    }

    #[test]
    fn ticket443_r10_opencode_endpoint_mismatch_and_base_url_key_filtering() {
        use std::ffi::OsStr;
        let (_fixture, context) = cli_credential_fixture();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r10-cli-key"),
            "administrator",
            "console",
        )
        .unwrap();

        // (c) Default E == D with opencode still injects OPENCODE_GO_API_KEY and OPENCODE_API_KEY.
        let mut default_oc = std::process::Command::new("opencode");
        super::configure_isolated_cli_environment(&mut default_oc, &context).unwrap();
        super::configure_cli_model(&mut default_oc, &context).unwrap();
        let default_envs: std::collections::HashMap<_, _> = default_oc.get_envs().collect();
        assert_eq!(
            default_envs.get(OsStr::new("OPENCODE_GO_API_KEY")).copied().flatten(),
            Some(OsStr::new("fixture-r10-cli-key"))
        );
        assert_eq!(
            default_envs.get(OsStr::new("OPENCODE_API_KEY")).copied().flatten(),
            Some(OsStr::new("fixture-r10-cli-key"))
        );

        // Switch effective endpoint E != D and bind cliModel.apiKey to E.
        let custom_ep = "https://cli-r10.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(custom_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r10-custom-key"),
            "administrator",
            "console",
        )
        .unwrap();

        // (a) Non-OpenCode CLI gets ANTHROPIC_* / OPENAI_* only, never OPENCODE_*.
        let mut claude_cmd = std::process::Command::new("claude");
        super::configure_isolated_cli_environment(&mut claude_cmd, &context).unwrap();
        super::configure_cli_model(&mut claude_cmd, &context).unwrap();
        let claude_envs: std::collections::HashMap<_, _> = claude_cmd.get_envs().collect();
        assert_eq!(
            claude_envs.get(OsStr::new("ANTHROPIC_AUTH_TOKEN")).copied().flatten(),
            Some(OsStr::new("fixture-r10-custom-key"))
        );
        assert_eq!(
            claude_envs.get(OsStr::new("ANTHROPIC_API_KEY")).copied().flatten(),
            Some(OsStr::new("fixture-r10-custom-key"))
        );
        assert_eq!(
            claude_envs.get(OsStr::new("OPENAI_API_KEY")).copied().flatten(),
            Some(OsStr::new("fixture-r10-custom-key"))
        );
        assert!(!claude_envs.contains_key(OsStr::new("OPENCODE_GO_API_KEY")));
        assert!(!claude_envs.contains_key(OsStr::new("OPENCODE_API_KEY")));

        // (b) OpenCode commands fail closed on E != D, and cli_model_notice reports an advisory.
        for oc in ["opencode", "opencode.cmd", "/usr/local/bin/opencode", r"C:\tools\opencode.exe"] {
            let mut oc_cmd = std::process::Command::new(oc);
            super::configure_isolated_cli_environment(&mut oc_cmd, &context).unwrap();
            let err = super::configure_cli_model(&mut oc_cmd, &context).unwrap_err();
            assert!(
                matches!(err, BackendError::Config(ref msg) if msg.contains("OpenCode")),
                "{oc} must fail closed with OpenCode BackendError::Config on E != D: {err:?}"
            );
        }
        let cfg_oc = serde_json::json!({
            "backends": [{ "id": "oc", "kind": "cli", "cmd": "opencode.cmd" }]
        });
        assert!(
            super::cli_model_notice(&context, &cfg_oc).is_some(),
            "cli_model_notice must warn for OpenCode when E != D"
        );
    }

    #[test]
    fn ticket443_r11_strips_opencode_env_vars_on_custom_endpoint() {
        use std::ffi::OsStr;
        let (_fixture, context) = cli_credential_fixture();
        let custom_ep = "https://cli-r11.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(custom_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r11-custom-tok"),
            "administrator",
            "console",
        )
        .unwrap();

        let mut cmd = std::process::Command::new("claude");
        super::configure_isolated_cli_environment(&mut cmd, &context).unwrap();
        cmd.env("OPENCODE_GO_API_KEY", "stale-opencode-go-tok");
        cmd.env("OPENCODE_API_KEY", "stale-opencode-tok");
        super::configure_cli_model(&mut cmd, &context).unwrap();
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(envs.get(OsStr::new("OPENCODE_GO_API_KEY")).copied().flatten(), None);
        assert_eq!(envs.get(OsStr::new("OPENCODE_API_KEY")).copied().flatten(), None);
        assert_eq!(
            envs.get(OsStr::new("ANTHROPIC_AUTH_TOKEN")).copied().flatten(),
            Some(OsStr::new("fixture-r11-custom-tok"))
        );
        assert_eq!(
            envs.get(OsStr::new("OPENAI_API_KEY")).copied().flatten(),
            Some(OsStr::new("fixture-r11-custom-tok"))
        );
    }

    #[test]
    fn ticket443_r13_wrapped_opencode_invocation_fails_and_notices() {
        let (_fixture, context) = cli_credential_fixture();
        let custom_ep = "https://cli-r13-wrap.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(custom_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r13-wrap-tok"),
            "administrator",
            "console",
        )
        .unwrap();

        for (prog, args) in [
            ("cmd.exe", vec!["/C", "opencode", "run"]),
            ("cmd", vec!["/C", r"C:\tools\opencode.cmd run"]),
            ("bash", vec!["-c", "opencode"]),
        ] {
            let mut cmd = std::process::Command::new(prog);
            cmd.args(&args);
            super::configure_isolated_cli_environment(&mut cmd, &context).unwrap();
            let err = super::configure_cli_model(&mut cmd, &context).unwrap_err();
            assert!(
                matches!(err, BackendError::Config(ref msg) if msg.contains("OpenCode")),
                "wrapped {prog} {args:?} must fail closed on E != D: {err:?}"
            );
        }

        let cfg_wrapped = serde_json::json!({
            "backends": [{ "id": "oc-wrap", "kind": "cli", "cmd": "cmd.exe", "args": ["/C", "opencode", "run"] }]
        });
        assert!(
            super::cli_model_notice(&context, &cfg_wrapped).is_some(),
            "cli_model_notice must warn for wrapped OpenCode args when E != D"
        );
    }

    #[test]
    fn ticket443_r13_opencode_rejection_strips_preset_keys_before_err() {
        use std::ffi::OsStr;
        let (_fixture, context) = cli_credential_fixture();
        let custom_ep = "https://cli-r13-strip.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(custom_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r13-strip-tok"),
            "administrator",
            "console",
        )
        .unwrap();

        let mut cmd = std::process::Command::new("opencode");
        super::configure_isolated_cli_environment(&mut cmd, &context).unwrap();
        cmd.env("OPENCODE_GO_API_KEY", "stale-opencode-go-tok");
        cmd.env("OPENCODE_API_KEY", "stale-opencode-tok");
        let err = super::configure_cli_model(&mut cmd, &context).unwrap_err();
        assert!(matches!(err, BackendError::Config(ref msg) if msg.contains("OpenCode")));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(envs.get(OsStr::new("OPENCODE_GO_API_KEY")).copied().flatten(), None);
        assert_eq!(envs.get(OsStr::new("OPENCODE_API_KEY")).copied().flatten(), None);
    }

    #[test]
    fn ticket443_r14_grouped_shell_opencode_invocation_fails_and_notices() {
        let (_fixture, context) = cli_credential_fixture();
        let custom_ep = "https://cli-r14-grp.example.test/v1";
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_BASE_URL.key,
            &serde_json::json!(custom_ep),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::CLI_MODEL_API_KEY.key,
            &serde_json::json!("fixture-r14-grp-tok"),
            "administrator",
            "console",
        )
        .unwrap();

        for (prog, args) in [
            ("bash", vec!["-c", "(opencode run)"]),
            ("sh", vec!["-c", "{opencode;}"]),
            ("sh", vec!["-c", "$(opencode run)"]),
            ("sh", vec!["-c", "`opencode run`"]),
            ("cmd", vec!["/C", r"(C:\tools\opencode.cmd run)"]),
        ] {
            let mut cmd = std::process::Command::new(prog);
            cmd.args(&args);
            super::configure_isolated_cli_environment(&mut cmd, &context).unwrap();
            let err = super::configure_cli_model(&mut cmd, &context).unwrap_err();
            assert!(
                matches!(err, BackendError::Config(ref msg) if msg.contains("OpenCode")),
                "grouped shell {prog} {args:?} must fail closed on E != D: {err:?}"
            );
            let cfg = serde_json::json!({
                "backends": [{ "id": "oc-grp", "kind": "cli", "cmd": prog, "args": args }]
            });
            assert!(
                super::cli_model_notice(&context, &cfg)
                    .is_some_and(|msg| msg.contains("OpenCode")),
                "cli_model_notice must warn for grouped shell {prog} {args:?} on E != D"
            );
        }
    }

    #[test]
    fn nonzero_cli_exit_keeps_sensitive_stdout_and_stderr_out_of_errors() {
        let mut command =
            crate::subprocess::command_without_console(if cfg!(windows) { "cmd" } else { "sh" });
        if cfg!(windows) {
            command.args(["/C", "echo CHAT_SECRET synthetic-nickname token-fixture & echo CHAT_SECRET synthetic-nickname token-fixture 1>&2 & exit /b 7"]);
        } else {
            command.args(["-c", "printf 'CHAT_SECRET synthetic-nickname token-fixture'; printf 'CHAT_SECRET synthetic-nickname token-fixture' >&2; exit 7"]);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(7));
        let error = decode_cli_exit(
            &String::from_utf8(output.stdout).unwrap(),
            &String::from_utf8(output.stderr).unwrap(),
            false,
            "fixture-cli",
            output.status.code(),
        )
        .unwrap_err();
        for private in ["CHAT_SECRET", "synthetic-nickname", "token-fixture"] {
            assert!(
                !error.message().contains(private),
                "CLI error leaked {private}: {}",
                error.message()
            );
        }
        assert!(error.message().contains("backend"));
        assert!(error.message().contains("fixture-cli"));
        assert!(error.message().contains('7'));
    }

    #[test]
    fn cli_success_preserves_prose_and_ignores_nested_answer_metadata() {
        for (stdout, structured, answer) in [
            ("Error: quota exhausted\nThis is an example.", false, "Error: quota exhausted\nThis is an example."),
            ("Fatal: a label\nI cannot assist with is the phrase to translate.", false, "Fatal: a label\nI cannot assist with is the phrase to translate."),
            ("  HTTP 503 Service Unavailable\n<html>example</html>\n", false, "  HTTP 503 Service Unavailable\n<html>example</html>\n"),
            ("A JSON example follows:\n{\"type\":\"error\"}", false, "A JSON example follows:\n{\"type\":\"error\"}"),
            (r#"{"response":"<html>example</html>","data":{"error":{"code":"SAFETY"}}}"#, true, "<html>example</html>"),
            (r#"{"result":"I can't assist with is the phrase to translate.","data":[{"refusal":"sample"}]}"#, false, "I can't assist with is the phrase to translate."),
            (r#"{"text":"plain client answer"}"#, false, "plain client answer"),
            (r#"{"status":399,"text":"below the error range"}"#, false, "below the error range"),
            (r#"{"status":600,"text":"above the error range"}"#, false, "above the error range"),
            (r#"{"choices":[{"finish_reason":"stop","message":{"content":"Error: quoted","annotations":[{"error":"example"}]}}]}"#, false, "Error: quoted"),
            (r#"{"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"a "},{"text":"b"}]}}]}"#, false, "a b"),
        ] {
            let result = decode_cli_exit(stdout, "Error: quota warning on stderr", structured, "fixture-cli", Some(0));
            assert_eq!(result.as_deref().map_err(BackendError::message), Ok(answer), "successful CLI answer must be preserved");
        }
    }

    #[test]
    fn cli_output_contract_keeps_answers_and_classifies_content_free_failures() {
        for (stdout, stderr, structured, exit, class, code) in [
            ("", "The prompt could not be submitted: Prohibited Use Policy CHAT_SECRET", false, 7, "refusal", "MODEL_REFUSAL"),
            ("Error: quota exhausted in an answer example", "upstream disconnected CHAT_SECRET", false, 7, "backend", "BACKEND_ERROR"),
            ("", "Error: timed out CHAT_SECRET", false, 7, "timeout", "TIMEOUT"),
            ("", "Error: quota exhausted CHAT_SECRET", false, 7, "quota", "QUOTA_EXCEEDED"),
            ("   ", "", false, 0, "empty-response", "EMPTY_ANSWER"),
            (r#"{"response":" "}"#, "", true, 0, "empty-response", "EMPTY_ANSWER"),
            (r#"{"error":{"code":"SAFETY","message":"CHAT_SECRET"}}"#, "", true, 0, "refusal", "SAFETY"),
            (r#"{"type":"error","code":"TIMEOUT","message":"CHAT_SECRET"}"#, "", false, 0, "timeout", "TIMEOUT"),
            (r#"{"candidates":[]}"#, "", false, 0, "refusal", "MODEL_REFUSAL"),
            (r#"{"candidates":[{"finishReason":"SAFETY"}]}"#, "", false, 0, "refusal", "MODEL_REFUSAL"),
            (r#"{"choices":[{"finish_reason":"content_filter","message":{"content":"discard"}}]}"#, "", false, 0, "refusal", "MODEL_REFUSAL"),
            (r#"{"choices":[{"finish_reason":"stop","message":{"refusal":"CHAT_SECRET"}}]}"#, "", false, 0, "refusal", "MODEL_REFUSAL"),
            (r#"{"status":400,"text":"discard"}"#, "", false, 0, "backend", "400"),
            (r#"{"status":408,"text":"discard"}"#, "", false, 0, "timeout", "408"),
            (r#"{"status":429,"response":"discard"}"#, "", false, 0, "quota", "429"),
            (r#"{"status":599,"text":"discard"}"#, "", false, 0, "backend", "599"),
            (r#"{"error":{"code":503,"message":"quota status could not be read CHAT_SECRET"}}"#, "", false, 0, "backend", "503"),
            (r#"{"error":{"code":"ECONNRESET","message":"CHAT_SECRET"}}"#, "", false, 0, "network", "ECONNRESET"),
            ("{\"type\":\"start\"}\n{\"type\":\"error\",\"error\":{\"code\":\"SAFETY\",\"message\":\"CHAT_SECRET\"}}", "", false, 0, "refusal", "SAFETY"),
            (r#"{"ok":false,"message":"CHAT_SECRET","result":"Error: quota exhausted"}"#, "", false, 0, "backend", "BACKEND_ERROR"),
            (r#"{"unknown":{"error":{"code":"SAFETY","message":"CHAT_SECRET"}}}"#, "", false, 0, "backend", "INVALID_RESULT"),
            ("unstructured agy prose CHAT_SECRET", "", true, 0, "backend", "INVALID_RESULT"),
        ] {
            let error = decode_cli_exit(stdout, stderr, structured, "fixture-cli", Some(exit)).unwrap_err();
            let failure = crate::model_failure::Failure::classify("", error.message());
            assert_eq!((failure.class, failure.code.as_str()), (class, code), "{stdout}");
            assert!(!error.message().contains("CHAT_SECRET"));
        }
    }

    fn backend_test_context(tag: &str) -> (crate::runtime::tests::FixtureRoot, RuntimeContext) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-backend-{tag}-{}-{id}", std::process::id())),
            &json!({"consoleToken": "fixture-backend-console-token"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        (root, context)
    }

    #[test]
    fn agy_configuration_requests_json_without_changing_other_clients() {
        let (_root, context) = backend_test_context("agy");
        for args in [json!([]), json!(["--output-format","text"]), json!(["--output-format=stream-json","--model","fixture"])] {
            let value = json!({"cmd":"agy","args":args});
            let backend = CliBackend::from_config_with_runtime(&context, "agy-test", &value).unwrap();
            assert_eq!(&backend.args[backend.args.len()-2..], &["--output-format", "json"]);
            assert_eq!(backend.args.iter().filter(|a| a.starts_with("--output-format")).count(), 1);
        }
        let value = json!({"cmd":"other","args":["--output-format","text"]});
        let backend = CliBackend::from_config_with_runtime(&context, "other", &value).unwrap();
        assert_eq!(backend.args, vec!["--output-format", "text"]);
    }

    use super::*;

    #[test]
    fn backend_entries_default_to_empty_when_unconfigured() {
        let (_root, context) = backend_test_context("default-empty");
        let cfg = json!({});
        let entries = build_backend_entries(&context, &cfg).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn backend_entries_parse_object_and_array_forms() {
        let (_root, context) = backend_test_context("obj-arr");
        let obj = json!({"backends": {"default": "oc", "list": [
            {"id": "oc", "kind": "cli", "cmd": "opencode", "args": ["run"]}
        ]}});
        let ids: Vec<_> = build_backend_entries(&context, &obj)
            .unwrap()
            .into_iter()
            .map(|e| e.id().to_string())
            .collect();
        assert_eq!(ids, vec!["oc".to_string()]);

        let arr = json!({"backends": [{"id": "a", "kind": "cli", "cmd": "x"}]});
        let arr_ids: Vec<_> = build_backend_entries(&context, &arr)
            .unwrap()
            .into_iter()
            .map(|e| e.id().to_string())
            .collect();
        assert_eq!(arr_ids, vec!["a".to_string()]);
    }

    #[test]
    fn unknown_kind_is_config_error_and_not_retryable() {
        let (_root, context) = backend_test_context("unknown-kind");
        let cfg = json!({"backends": [{"id": "x", "kind": "quantum"}]});
        let err = build_backend_entries(&context, &cfg)
            .err()
            .expect("应该报配置错");
        assert!(!err.retryable(), "配置错不该被 failover 吞掉");
    }

    #[test]
    fn cli_backend_requires_cmd() {
        let (_root, context) = backend_test_context("requires-cmd");
        let cfg = json!({"backends": [{"id": "x", "kind": "cli"}]});
        let entries = build_backend_entries(&context, &cfg).unwrap();
        match &entries[0] {
            BackendEntry::InvalidCli { error, .. } => {
                assert!(error.message().contains("缺少 cmd"));
            }
            BackendEntry::Ready(_) => panic!("应该报缺少 cmd"),
        }
    }

    #[test]
    fn missing_command_is_unavailable_but_retryable() {
        let (_root, context) = backend_test_context("missing-cmd");
        let b = CliBackend {
            id: "nope".into(),
            cmd: "definitely-not-a-real-command-xyz".into(),
            args: vec![],
            env: vec![],
            context,
        };
        assert!(!b.available());
        let err = b.ask(&BackendRequest { key: "k".into(), prompt: "hi".into(), timeout_s: 5 }).unwrap_err();
        assert!(matches!(err, BackendError::Unavailable(_)));
        assert!(err.retryable());
    }

    #[test]
    fn pinned_cli_by_id_rejects_unconfigured_or_missing_backend() {
        let (_root, context) = backend_test_context("pinned-by-id");
        let cfg = json!({"backends": {"list": [{"id": "oc", "kind": "cli", "cmd": "definitely-not-a-real-command-xyz"}]}});
        let missing = cli_fallback_by_id_with_runtime(&context, &cfg, "missing", "group:1", "hi", 10).unwrap_err();
        assert!(missing.contains("没有 id=missing"));
        let unavailable = cli_fallback_by_id_with_runtime(&context, &cfg, "oc", "group:1", "hi", 10).unwrap_err();
        assert!(unavailable.contains("不可用"));
    }

    #[test]
    fn command_in_path_finds_known_binary() {
        // Windows 上一定有 cmd.exe；类 Unix 上一定有 sh。
        let probe = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(command_in_path(probe), "{probe} 应该在 PATH 里");
        if cfg!(windows) {
            assert!(command_in_path("cmd.exe"), "cmd.exe 应该在 PATH 里");
            assert!(
                command_in_path("powershell.exe"),
                "powershell.exe 应该在 PATH 里"
            );
        }
        assert!(!command_in_path("definitely-not-a-real-command-xyz"));
    }

    #[cfg(windows)]
    #[test]
    fn isolated_cli_uses_selected_environment_and_cleans_timeout_captures() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        const PARENT_ONLY: &str = "QQBOT_TICKET04_PARENT_ONLY";

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct EnvRestore(Option<std::ffi::OsString>);
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                if let Some(value) = self.0.take() {
                    std::env::set_var(PARENT_ONLY, value);
                } else {
                    std::env::remove_var(PARENT_ONLY);
                }
            }
        }

        let worktree_root = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = worktree_root
            .parent()
            .expect("manifest is inside the ticket worktree")
            .join("backups/ticket 04 CLI fixture 中文")
            .join(format!("fake-child-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let root = crate::install_root::development_root(root);
        let _fixture = Fixture(root.clone());
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("resources")).unwrap();
        std::fs::create_dir_all(root.join("user/dsh")).unwrap();
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("user/dsh/.credentials.yaml"),
            "OPENCODE_GO_API_KEY: fixture-selected-api-key\n",
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let selected_root = context.runtime_root().to_path_buf();
        crate::settings::apply(
            &context, crate::settings::CLI_MODEL_API_KEY.key, &serde_json::json!("fixture-selected-api-key"),
            "administrator", "console",
        ).unwrap();
        let selected_profile = context
            .resolve_path(RuntimeArea::Data, "cli-profile", PathIntent::CreateDirectory)
            .unwrap();
        let selected_roaming = context
            .resolve_path(RuntimeArea::Data, "cli-profile/AppData/Roaming", PathIntent::CreateDirectory)
            .unwrap();
        let selected_local = context
            .resolve_path(RuntimeArea::Data, "cli-profile/AppData/Local", PathIntent::CreateDirectory)
            .unwrap();
        let selected_xdg = context
            .resolve_path(RuntimeArea::Data, "cli-profile/.config", PathIntent::CreateDirectory)
            .unwrap();
        let selected_xdg_cache = context
            .resolve_path(RuntimeArea::Data, "cli-profile/.cache", PathIntent::CreateDirectory)
            .unwrap();
        let selected_xdg_data = context
            .resolve_path(RuntimeArea::Data, "cli-profile/.local/share", PathIntent::CreateDirectory)
            .unwrap();
        let selected_temp = context
            .resolve_path(RuntimeArea::Data, "tmp", PathIntent::CreateDirectory)
            .unwrap();
        let selected_resources = context
            .resolve_path(RuntimeArea::Resources, "", PathIntent::ReadDirectory)
            .unwrap();
        // The child must see ordinary spellings; the context above remains canonical.
        let ordinary = |path: PathBuf| PathBuf::from(crate::subprocess::external_path(path).unwrap());
        let selected_root = ordinary(selected_root);
        let selected_profile = ordinary(selected_profile);
        let selected_roaming = ordinary(selected_roaming);
        let selected_local = ordinary(selected_local);
        let selected_xdg = ordinary(selected_xdg);
        let selected_xdg_cache = ordinary(selected_xdg_cache);
        let selected_xdg_data = ordinary(selected_xdg_data);
        let selected_temp = ordinary(selected_temp);
        let selected_resources = ordinary(selected_resources);
        let selected_resources_text = selected_resources.to_string_lossy();
        let selected_resources_without_extended_prefix = selected_resources_text
            .strip_prefix(r"\\?\")
            .unwrap_or(&selected_resources_text);
        let expected_reply = format!(
            concat!(
                "stdin=fixture stdin marker\r\n",
                "home={}\r\nprofile={}\r\nappdata={}\r\nlocalappdata={}\r\n",
                "xdg={}\r\nxdg_cache={}\r\nxdg_data={}\r\ntemp={}\r\ntmp={}\r\n",
                "inherited=\r\nexplicit=candidate-config-value\r\n",
                "credential=selected\r\ndshcredential=selected\r\n",
                "model=http://127.0.0.1:43102/v1\r\nruntime_root={}\r\ncwd={}\r\n",
            ),
            selected_profile.display(),
            selected_profile.display(),
            selected_roaming.display(),
            selected_local.display(),
            selected_xdg.display(),
            selected_xdg_cache.display(),
            selected_xdg_data.display(),
            selected_temp.display(),
            selected_temp.display(),
            selected_root.display(),
            selected_resources_without_extended_prefix,
        );
        std::fs::write(root.join("resources/inspect-child.out"), expected_reply.as_bytes()).unwrap();
        let shell = std::env::var_os("ComSpec")
            .or_else(|| std::env::var_os("COMSPEC"))
            .expect("Windows command processor is available");
        let shell = PathBuf::from(shell);
        assert!(shell.is_file(), "the selected test child executable exists");

        let script = root.join("resources").join("inspect-child.cmd");
        std::fs::write(
            &script,
            concat!(
                "@echo off\r\n",
                "set /p input=\r\n",
                "if not \"%input%\"==\"fixture stdin marker\" exit /b 30\r\n",
                "if \"%HER_RUNTIME_ROOT:~0,4%\"==\"\\\\?\\\" exit /b 49\r\n",
                "if /I not \"%HOME%\"==\"%HER_RUNTIME_ROOT%\\data\\cli-profile\" exit /b 31\r\n",
                "if /I not \"%USERPROFILE%\"==\"%HOME%\" exit /b 32\r\n",
                "if defined DSH_HOME exit /b 33\r\n",
                "if defined DSH_CREDENTIALS exit /b 34\r\n",
                "if /I not \"%APPDATA%\"==\"%HOME%\\AppData\\Roaming\" exit /b 35\r\n",
                "if /I not \"%LOCALAPPDATA%\"==\"%HOME%\\AppData\\Local\" exit /b 36\r\n",
                "if /I not \"%XDG_CONFIG_HOME%\"==\"%HOME%\\.config\" exit /b 37\r\n",
                "if /I not \"%XDG_CACHE_HOME%\"==\"%HOME%\\.cache\" exit /b 45\r\n",
                "if /I not \"%XDG_DATA_HOME%\"==\"%HOME%\\.local\\share\" exit /b 46\r\n",
                "if /I not \"%TEMP%\"==\"%HER_RUNTIME_ROOT%\\data\\tmp\" exit /b 47\r\n",
                "if /I not \"%TMP%\"==\"%TEMP%\" exit /b 48\r\n",
                "if defined QQBOT_TICKET04_PARENT_ONLY exit /b 38\r\n",
                "if not \"%QQBOT_TICKET04_EXPLICIT%\"==\"candidate-config-value\" exit /b 39\r\n",
                "if not \"%OPENAI_API_KEY%\"==\"fixture-selected-api-key\" exit /b 40\r\n",
                "if not \"%OPENCODE_GO_API_KEY%\"==\"fixture-selected-api-key\" exit /b 41\r\n",
                "if not \"%OPENAI_BASE_URL%\"==\"http://127.0.0.1:43102/v1\" exit /b 42\r\n",
                "if not \"%HER_RUNTIME_ROOT%\"==\"%QQBOT_TICKET04_EXPECTED_ROOT%\" exit /b 43\r\n",
                "if /I not \"%CD%\"==\"%QQBOT_TICKET04_EXPECTED_CWD%\" exit /b 44\r\n",
                "type inspect-child.out\r\n",
            ),
        )
        .unwrap();

        let old_parent = std::env::var_os(PARENT_ONLY);
        let _restore = EnvRestore(old_parent);
        std::env::set_var(PARENT_ONLY, "ambient-parent-value");
        let backend = CliBackend {
            id: "fixture-cli".into(),
            cmd: shell.to_string_lossy().into_owned(),
            args: vec!["/C".into(), "call inspect-child.cmd".into()],
            env: vec![
                ("QQBOT_TICKET04_EXPLICIT".into(), "candidate-config-value".into()),
                ("OPENAI_API_KEY".into(), "candidate-config-api-key".into()),
                ("QQBOT_TICKET04_EXPECTED_ROOT".into(), selected_root.to_string_lossy().into_owned()),
                ("QQBOT_TICKET04_EXPECTED_CWD".into(), selected_resources_without_extended_prefix.into()),
            ],
            context: context.clone(),
        };

        // Capture the fake cmd.exe child's exact output bytes before CliOutputFiles' Drop
        // cleanup, so an invalid-UTF-8 failure can be attributed to this fixture or its
        // environment without weakening RuntimeContext's strict text contract.
        let mut raw_probe = crate::subprocess::command_without_console(&shell);
        raw_probe
            .args(&backend.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for key in [
            "DSH_HOME", "DSH_CREDENTIALS", "USERPROFILE", "HOME", "OPENCODE_GO_API_KEY",
            "OPENCODE_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
            "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
        ] {
            raw_probe.env_remove(key);
        }
        configure_isolated_cli_environment(&mut raw_probe, &context).unwrap();
        for (key, value) in session_env_for_runtime(&context, "group:123") {
            raw_probe.env(key, value);
        }
        raw_probe
            .env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CODEX_DISABLE_UPDATE_CHECK", "1")
            .env("NO_COLOR", "1")
            .env("CI", "1");
        for (key, value) in &backend.env {
            raw_probe.env(key, value);
        }
        configure_cli_model(&mut raw_probe, &context).unwrap();
        let mut raw_child = raw_probe.spawn().expect("raw fake child starts");
        use std::io::{Read as _, Write as _};
        let mut raw_stdin = raw_child.stdin.take().unwrap();
        raw_stdin.write_all(b"fixture stdin marker").unwrap();
        drop(raw_stdin);
        let mut raw_stdout_reader = raw_child.stdout.take().unwrap();
        let mut raw_stderr_reader = raw_child.stderr.take().unwrap();
        let raw_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let raw_status = loop {
            match raw_child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < raw_deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                other => {
                    let _ = raw_child.kill();
                    let _ = raw_child.wait();
                    panic!("raw fake child did not finish within 5s: {other:?}");
                }
            }
        };
        let mut raw_stdout = Vec::new();
        let mut raw_stderr = Vec::new();
        raw_stdout_reader.read_to_end(&mut raw_stdout).unwrap();
        raw_stderr_reader.read_to_end(&mut raw_stderr).unwrap();
        assert!(raw_status.success(), "raw fake child status: {raw_status:?}; stderr bytes: {raw_stderr:?}");
        assert_eq!(raw_stdout, expected_reply.as_bytes());
        assert!(raw_stderr.is_empty(), "raw fake child stderr: {raw_stderr:?}");
        let bytes_hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        eprintln!(
            "fake_cmd_raw_probe status={raw_status:?} stdout_hex={} stdout_utf8={:?} stderr_hex={} stderr_utf8={:?}",
            bytes_hex(&raw_stdout),
            std::str::from_utf8(&raw_stdout),
            bytes_hex(&raw_stderr),
            std::str::from_utf8(&raw_stderr),
        );

        let reply = backend
            .ask(&BackendRequest {
                key: "group:123".into(),
                prompt: "fixture stdin marker".into(),
                timeout_s: 5,
            })
            .expect("the fake child exits successfully");
        assert!(reply.text.contains("stdin=fixture stdin marker"));
        assert!(reply.text.contains(&format!("home={}", selected_profile.display())));
        assert!(reply.text.contains(&format!("profile={}", selected_profile.display())));
        assert!(reply.text.contains(&format!("appdata={}", selected_roaming.display())));
        assert!(reply.text.contains(&format!("localappdata={}", selected_local.display())));
        assert!(reply.text.contains(&format!("xdg={}", selected_xdg.display())));
        assert!(reply.text.contains(&format!("xdg_cache={}", selected_xdg_cache.display())));
        assert!(reply.text.contains(&format!("xdg_data={}", selected_xdg_data.display())));
        assert!(reply.text.contains(&format!("temp={}", selected_temp.display())));
        assert!(reply.text.contains(&format!("tmp={}", selected_temp.display())));
        assert!(reply.text.contains("inherited=\r\n") || reply.text.contains("inherited=\n"));
        assert!(reply.text.contains("explicit=candidate-config-value"));
        assert!(reply.text.contains("credential=selected"));
        assert!(reply.text.contains("dshcredential=selected"));
        assert!(reply.text.contains("model=http://127.0.0.1:43102/v1"));
        assert!(reply.text.contains(&format!("runtime_root={}", selected_root.display())));
        assert!(reply.text.contains(selected_resources_without_extended_prefix));
        let logs = root.join("data/logs");
        assert!(
            std::fs::read_dir(&logs).unwrap().next().is_none(),
            "successful child captures are removed"
        );

        assert!(validate_isolated_cli_settings(
            &context,
            &[format!("--endpoint={}", context.dependency_url("model").unwrap())],
            &[("OPENAI_API_KEY".into(), "selected-candidate-key".into())],
        )
        .is_ok(), "selected endpoint and candidate-config credentials are explicit inputs");
        assert!(validate_isolated_cli_settings(&context, &["/C".into()], &[]).is_ok());
        assert!(validate_isolated_cli_settings(
            &context,
            &["--endpoint=https://api.example.invalid".into()],
            &[],
        )
        .is_err(), "external model endpoints are not accepted from candidate args");
        assert!(validate_isolated_cli_settings(
            &context,
            &["--config=../outside.json".into()],
            &[],
        )
        .is_err(), "parent traversal in candidate args is rejected");
        assert!(validate_isolated_cli_settings(
            &context,
            &[],
            &[("OPENAI_BASE_URL".into(), "https://api.example.invalid".into())],
        )
        .is_err(), "candidate env cannot override the selected fake model URL");

        std::fs::write(&script, "@echo off\r\necho stdout-marker\r\necho stderr-marker 1>&2\r\nexit /b 7\r\n").unwrap();
        let error_backend = CliBackend { args: backend.args.clone(), ..backend };
        let error = error_backend
            .ask(&BackendRequest {
                key: "group:123".into(),
                prompt: "stderr marker".into(),
                timeout_s: 5,
            })
            .expect_err("the fake child exits unsuccessfully");
        assert_eq!(
            error.message(),
            "model/backend backend (BACKEND_ERROR) command=fixture-cli exit_code=Some(7)"
        );
        for captured in ["stdout-marker", "stderr-marker"] {
            assert!(
                !error.message().contains(captured),
                "CLI error leaked captured output: {}",
                error.message()
            );
        }
        assert!(
            std::fs::read_dir(&logs).unwrap().next().is_none(),
            "failed child captures are removed"
        );

        std::fs::write(
            &script,
            "@echo off\r\necho unused\r\n",
        )
        .unwrap();
        let powershell = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .map(PathBuf::from)
            .expect("Windows system root is available")
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        assert!(powershell.is_file(), "the fake timeout child is installed");
        let timed = CliBackend {
            cmd: powershell.to_string_lossy().into_owned(),
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 30".into(),
            ],
            ..error_backend
        };
        let timeout_started = std::time::Instant::now();
        let error = timed
            .ask(&BackendRequest {
                key: "group:123".into(),
                prompt: "timeout marker".into(),
                timeout_s: 5,
            })
            .expect_err("the fake child exceeds the bounded timeout");
        assert!(error.message().contains("超时"));
        assert!(timeout_started.elapsed() >= std::time::Duration::from_secs(5));
        assert!(
            std::fs::read_dir(&logs).unwrap().next().is_none(),
            "timeout capture files are removed"
        );
    }

    #[cfg(windows)]
    #[test]
    fn isolated_cli_deadline_covers_blocked_stdin_and_reaps_descendant() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        const MODE_ENV: &str = "QQBOT_TICKET04_TREE_MODE";
        const ROOT_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_ROOT_PID_FILE";
        const CHILD_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_CHILD_PID_FILE";
        const READY_FILE_ENV: &str = "QQBOT_TICKET04_TREE_READY_FILE";
        const FAILURE_FILE_ENV: &str = "QQBOT_TICKET04_TREE_FAILURE_FILE";
        const MONITOR_ACK_FILE_ENV: &str = "QQBOT_TICKET04_TREE_MONITOR_ACK_FILE";

        struct FixtureRoot {
            path: PathBuf,
            parent: PathBuf,
        }

        impl Drop for FixtureRoot {
            fn drop(&mut self) {
                let Ok(path) = std::fs::canonicalize(&self.path) else {
                    return;
                };
                let Ok(parent) = std::fs::canonicalize(&self.parent) else {
                    return;
                };
                let has_test_prefix = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("ticket04 CLI tree 中文-"));
                if path.parent() == Some(parent.as_path()) && has_test_prefix {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }

        let temp_parent = crate::install_root::development_root(std::env::temp_dir().join("her-ticket04-backend-lifecycle"));
        std::fs::create_dir_all(&temp_parent).unwrap();
        let temp_parent = std::fs::canonicalize(temp_parent).unwrap();
        let fixture_path = temp_parent.join(format!(
            "ticket04 CLI tree 中文-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&fixture_path).unwrap();
        let _fixture = FixtureRoot {
            path: fixture_path.clone(),
            parent: temp_parent,
        };

        for directory in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(fixture_path.join(directory)).unwrap();
        }
        std::fs::write(
            fixture_path.join("config/config.json"),
            r#"{"consoleToken":"ticket04-synthetic"}"#,
        )
        .unwrap();
        std::fs::write(
            fixture_path.join("data/social-v2.json"),
            r#"{"conversations":{}}"#,
        )
        .unwrap();
        std::fs::write(
            fixture_path.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        std::fs::write(
            fixture_path.join("user/dsh/.credentials.yaml"),
            "OPENCODE_GO_API_KEY: fixture-aaaaaaaaaaaaaaaaaa\n",
        )
        .unwrap();

        let context = RuntimeContext::from_root(&fixture_path).unwrap();
        let data = fixture_path.join("data");
        let root_pid_file = data.join("cli-root.pid");
        let child_pid_file = data.join("cli-descendant.pid");
        let ready_file = data.join("cli-descendant.ready");
        let failure_file = data.join("cli-child.failure");
        let monitor_ack_file = data.join("cli-processes-observed.ready");
        let logs = data.join("logs");
        std::fs::create_dir_all(&logs).unwrap();

        let test_executable = std::env::current_exe().unwrap();
        let backend = CliBackend {
            id: "ticket04-lifecycle-fixture".into(),
            cmd: test_executable.to_string_lossy().into_owned(),
            args: vec![
                "--ignored".into(),
                "--exact".into(),
                "backend::tests::isolated_cli_lifecycle_probe".into(),
                "--nocapture".into(),
            ],
            env: vec![
                ("OPENAI_API_KEY".into(), "fixture-cli-process-key".into()),
                (MODE_ENV.into(), "root".into()),
                (
                    ROOT_PID_FILE_ENV.into(),
                    root_pid_file.to_string_lossy().into_owned(),
                ),
                (
                    CHILD_PID_FILE_ENV.into(),
                    child_pid_file.to_string_lossy().into_owned(),
                ),
                (
                    READY_FILE_ENV.into(),
                    ready_file.to_string_lossy().into_owned(),
                ),
                (
                    FAILURE_FILE_ENV.into(),
                    failure_file.to_string_lossy().into_owned(),
                ),
                (
                    MONITOR_ACK_FILE_ENV.into(),
                    monitor_ack_file.to_string_lossy().into_owned(),
                ),
            ],
            context,
        };

        let monitor_root = root_pid_file.clone();
        let monitor_child = child_pid_file.clone();
        let monitor_failure = failure_file.clone();
        let monitor_ack = monitor_ack_file.clone();
        let (process_probe_sender, process_probe_receiver) = std::sync::mpsc::sync_channel(1);
        let process_monitor = std::thread::spawn(move || {
            let result = wait_for_cli_probe_processes(
                &monitor_root,
                &monitor_child,
                &monitor_failure,
                Duration::from_secs(8),
            );
            let acknowledge = result.is_ok();
            // Publish the pinned handles before letting the fixture finish its setup.
            let sent = process_probe_sender.send(result).is_ok();
            if acknowledge && sent {
                if let Err(error) = write_cli_probe_marker(&monitor_ack, "recorded process handles are open\n") {
                    let _ = write_cli_probe_marker(
                        &monitor_failure,
                        &format!("parent could not acknowledge observed process handles: {error}"),
                    );
                }
            }
        });

        let timeout = Duration::from_secs(5);
        // The fake CLI never reads stdin. Eight MiB is intentionally much larger than a
        // Windows anonymous-pipe buffer, so this exercises a blocked write, not a fast error.
        let prompt = "x".repeat(8 * 1024 * 1024);
        let started = Instant::now();
        let outcome = backend.ask(&BackendRequest {
            key: "group:ticket04-synthetic".into(),
            prompt,
            timeout_s: timeout.as_secs(),
        });
        let elapsed = started.elapsed();
        // Probe the observer's pinned handles immediately after ask returns. Joining first can
        // hide a live descendant that exits during a delayed setup/observer wait.
        let process_probe_at_return = process_probe_receiver.try_recv().ok();
        let observer_handles_pinned_at_return = matches!(&process_probe_at_return, Some(Ok(_)));
        let (root_alive_at_return, child_alive_at_return) = process_probe_at_return
            .as_ref()
            .and_then(|probe| probe.as_ref().ok())
            .map(|(_, _, root_handle, child_handle, _)| {
                (Some(root_handle.is_running()), Some(child_handle.is_running()))
            })
            .unwrap_or((None, None));
        let outcome_summary = match &outcome {
            Ok(reply) => format!("success:{} bytes", reply.text.len()),
            Err(error) => format!("error:{}", error.message()),
        };
        let timeout_classified = matches!(&outcome, Err(error) if error.message().contains("超时"));
        let ready_pid = std::fs::read_to_string(&ready_file)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok());
        let ready_seen = ready_pid.is_some();
        let captures_removed = std::fs::read_dir(&logs)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        let observer_joined = process_monitor.join().is_ok();
        let process_probe = match process_probe_at_return {
            Some(result) => result,
            None => process_probe_receiver
                .recv()
                .unwrap_or_else(|_| Err(format!("process monitor ended without a result; joined={observer_joined}"))),
        };
        let (root_pid, child_pid, root_handle, child_handle, mut setup_failure) = match process_probe {
            Ok(processes) => processes,
            Err(error) => {
                eprintln!(
                    "ticket04_cli_lifecycle outcome={outcome_summary:?} elapsed_ms={} ready_seen={ready_seen} observer_handles_pinned_at_return={observer_handles_pinned_at_return} observer_joined={observer_joined} captures_removed={captures_removed} process_probe_error={error:?}",
                    elapsed.as_millis()
                );
                panic!("the synthetic CLI process tree was not observed");
            }
        };
        if setup_failure.is_none() {
            setup_failure = std::fs::read_to_string(&failure_file).ok();
        }
        // The fake processes self-terminate even when this regression test is red. Wait for
        // those exact observed handles; never search for or signal unrelated process IDs.
        let root_stopped_within_bound = root_handle.wait_for_exit(Duration::from_secs(2));
        let child_stopped_within_bound = child_handle.wait_for_exit(Duration::from_secs(13));
        eprintln!(
            "ticket04_cli_lifecycle outcome={outcome_summary:?} elapsed_ms={} root_pid={root_pid} descendant_pid={child_pid} ready_pid={ready_pid:?} setup_failure={setup_failure:?} observer_handles_pinned_at_return={observer_handles_pinned_at_return} observer_joined={observer_joined} root_alive_at_return={root_alive_at_return:?} descendant_alive_at_return={child_alive_at_return:?} root_stopped_within_bound={root_stopped_within_bound:?} descendant_stopped_within_bound={child_stopped_within_bound:?} captures_removed={captures_removed}",
            elapsed.as_millis()
        );

        assert!(
            setup_failure.is_none(),
            "synthetic subprocess setup must reach its ready state: {setup_failure:?}"
        );
        assert!(
            timeout_classified,
            "the shared absolute deadline must cover stdin writes and report timeout: {outcome_summary}"
        );
        assert!(
            elapsed <= timeout + Duration::from_secs(2),
            "spawn, stdin write, and wait must share one bounded lifetime; elapsed={elapsed:?}"
        );
        assert!(ready_seen, "the recorded fake descendant reached its ready state");
        assert_eq!(ready_pid, Some(child_pid), "the ready marker belongs to the recorded descendant PID");
        assert!(observer_handles_pinned_at_return, "both exact PID handles were ready when ask returned");
        assert_eq!(root_alive_at_return, Some(Ok(false)), "the owned CLI child has exited at ask return");
        assert_eq!(
            child_alive_at_return,
            Some(Ok(false)),
            "the owned descendant is gone when ask returns"
        );
        assert_eq!(root_stopped_within_bound, Ok(true));
        assert_eq!(child_stopped_within_bound, Ok(true));
        assert!(captures_removed, "timeout capture files are removed");
    }

    #[cfg(windows)]
    #[test]
    fn isolated_cli_preserves_success_and_reaps_descendant_after_root_exit() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        const MODE_ENV: &str = "QQBOT_TICKET04_TREE_MODE";
        const ROOT_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_ROOT_PID_FILE";
        const CHILD_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_CHILD_PID_FILE";
        const READY_FILE_ENV: &str = "QQBOT_TICKET04_TREE_READY_FILE";
        const FAILURE_FILE_ENV: &str = "QQBOT_TICKET04_TREE_FAILURE_FILE";
        const MONITOR_ACK_FILE_ENV: &str = "QQBOT_TICKET04_TREE_MONITOR_ACK_FILE";

        struct FixtureRoot {
            path: PathBuf,
            parent: PathBuf,
        }

        impl Drop for FixtureRoot {
            fn drop(&mut self) {
                let Ok(path) = std::fs::canonicalize(&self.path) else {
                    return;
                };
                let Ok(parent) = std::fs::canonicalize(&self.parent) else {
                    return;
                };
                let valid_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("ticket04 CLI root exit 中文-"));
                if path.parent() == Some(parent.as_path()) && valid_name {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }

        let temp_parent = crate::install_root::development_root(std::env::temp_dir().join("her-ticket04-backend-root-exit"));
        std::fs::create_dir_all(&temp_parent).unwrap();
        let temp_parent = std::fs::canonicalize(temp_parent).unwrap();
        let fixture_path = temp_parent.join(format!(
            "ticket04 CLI root exit 中文-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&fixture_path).unwrap();
        let _fixture = FixtureRoot {
            path: fixture_path.clone(),
            parent: temp_parent,
        };

        for directory in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(fixture_path.join(directory)).unwrap();
        }
        std::fs::write(
            fixture_path.join("config/config.json"),
            r#"{"consoleToken":"ticket04-synthetic"}"#,
        )
        .unwrap();
        std::fs::write(fixture_path.join("data/social-v2.json"), r#"{"conversations":{}}"#)
            .unwrap();
        std::fs::write(
            fixture_path.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        std::fs::write(
            fixture_path.join("user/dsh/.credentials.yaml"),
            "OPENCODE_GO_API_KEY: fixture-aaaaaaaaaaaaaaaaaa\n",
        )
        .unwrap();

        let context = RuntimeContext::from_root(&fixture_path).unwrap();
        let data = fixture_path.join("data");
        let root_pid_file = data.join("root.pid");
        let child_pid_file = data.join("descendant.pid");
        let ready_file = data.join("descendant.ready");
        let failure_file = data.join("child.failure");
        let monitor_ack_file = data.join("processes-observed.ready");
        let logs = data.join("logs");
        std::fs::create_dir_all(&logs).unwrap();

        let test_executable = std::env::current_exe().unwrap();
        let backend = CliBackend {
            id: "ticket04-root-exit-fixture".into(),
            cmd: test_executable.to_string_lossy().into_owned(),
            args: vec![
                "--ignored".into(),
                "--exact".into(),
                "backend::tests::isolated_cli_lifecycle_probe".into(),
                "--nocapture".into(),
            ],
            env: vec![
                ("OPENAI_API_KEY".into(), "fixture-cli-process-key".into()),
                (MODE_ENV.into(), "normal-exit".into()),
                (ROOT_PID_FILE_ENV.into(), root_pid_file.to_string_lossy().into_owned()),
                (CHILD_PID_FILE_ENV.into(), child_pid_file.to_string_lossy().into_owned()),
                (READY_FILE_ENV.into(), ready_file.to_string_lossy().into_owned()),
                (FAILURE_FILE_ENV.into(), failure_file.to_string_lossy().into_owned()),
                (MONITOR_ACK_FILE_ENV.into(), monitor_ack_file.to_string_lossy().into_owned()),
            ],
            context,
        };

        let monitor_root = root_pid_file.clone();
        let monitor_child = child_pid_file.clone();
        let monitor_failure = failure_file.clone();
        let monitor_ack = monitor_ack_file.clone();
        let (probe_sender, probe_receiver) = std::sync::mpsc::sync_channel(1);
        let process_monitor = std::thread::spawn(move || {
            let result = wait_for_cli_probe_handles(
                &monitor_root,
                &monitor_child,
                &monitor_failure,
                Duration::from_secs(8),
            );
            let acknowledged = result.is_ok();
            let _ = probe_sender.send(result);
            if acknowledged {
                let _ = write_cli_probe_marker(&monitor_ack, "recorded process handles are open\n");
            }
        });

        let timeout = Duration::from_secs(10);
        let prompt = "normal-root-exit prompt";
        let started = Instant::now();
        let outcome = backend.ask(&BackendRequest {
            key: "group:ticket04-synthetic".into(),
            prompt: prompt.into(),
            timeout_s: timeout.as_secs(),
        });
        let elapsed = started.elapsed();
        let probe_at_return = probe_receiver.try_recv().ok();
        let observer_handles_pinned_at_return = matches!(&probe_at_return, Some(Ok(_)));
        let (root_alive_at_return, child_alive_at_return) = probe_at_return
            .as_ref()
            .and_then(|probe| probe.as_ref().ok())
            .map(|(_, _, root_handle, child_handle, _)| {
                (Some(root_handle.is_running()), Some(child_handle.is_running()))
            })
            .unwrap_or((None, None));
        let outcome_summary = match &outcome {
            Ok(reply) => format!("success:{} bytes", reply.text.len()),
            Err(error) => format!("error:{}", error.message()),
        };
        let captures_removed = std::fs::read_dir(&logs)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        let observer_joined = process_monitor.join().is_ok();
        let probe = match probe_at_return {
            Some(result) => result,
            None => probe_receiver
                .recv()
                .unwrap_or_else(|_| Err(format!("process monitor ended without a result; joined={observer_joined}"))),
        };
        let (root_pid, child_pid, root_handle, child_handle, setup_failure) = match probe {
            Ok(processes) => processes,
            Err(error) => {
                eprintln!(
                    "ticket04_cli_root_exit outcome={outcome_summary:?} elapsed_ms={} observer_handles_pinned_at_return={observer_handles_pinned_at_return} observer_joined={observer_joined} captures_removed={captures_removed} process_probe_error={error:?}",
                    elapsed.as_millis()
                );
                panic!("the synthetic CLI process tree was not observed");
            }
        };
        let root_stopped_within_bound = root_handle.wait_for_exit(Duration::from_secs(2));
        let child_stopped_within_bound = child_handle.wait_for_exit(Duration::from_secs(13));
        eprintln!(
            "ticket04_cli_root_exit outcome={outcome_summary:?} elapsed_ms={} root_pid={root_pid} descendant_pid={child_pid} setup_failure={setup_failure:?} observer_handles_pinned_at_return={observer_handles_pinned_at_return} observer_joined={observer_joined} root_alive_at_return={root_alive_at_return:?} descendant_alive_at_return={child_alive_at_return:?} root_stopped_within_bound={root_stopped_within_bound:?} descendant_stopped_within_bound={child_stopped_within_bound:?} captures_removed={captures_removed}",
            elapsed.as_millis()
        );

        let reply = outcome.expect("the root CLI process returns a successful exit code");
        assert!(setup_failure.is_none(), "the descendant setup completed: {setup_failure:?}");
        assert!(elapsed < timeout - Duration::from_secs(2), "root exit should not wait for the full CLI deadline: {elapsed:?}");
        assert!(observer_handles_pinned_at_return, "the exact root and descendant handles were ready before root exit");
        assert_eq!(root_alive_at_return, Some(Ok(false)), "the CLI root exited before ask returned");
        assert_eq!(child_alive_at_return, Some(Ok(false)), "the contained descendant is gone when ask returns");
        assert_eq!(root_stopped_within_bound, Ok(true));
        assert_eq!(child_stopped_within_bound, Ok(true));
        assert!(reply.text.contains("stdin=normal-root-exit prompt"), "the root consumed the complete prompt before exiting");
        assert!(reply.text.contains("root-success-capture-marker"), "successful stdout capture is returned");
        assert!(captures_removed, "successful output capture files are removed");
    }

    #[cfg(windows)]
    fn cleanup_unassigned_after_wait_error_for_test(force_close: bool) -> Result<(String, bool), String> {
        let executable = std::env::current_exe()
            .map_err(|error| format!("could not locate the test executable: {error}"))?;
        let mut command = crate::subprocess::command_without_console(executable);
        command
            .args([
                "--ignored",
                "--exact",
                "backend::tests::isolated_cli_lifecycle_probe",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut tree = crate::process_tree::ProcessTree::spawn_unassigned_for_test(command)?;
        if !matches!(tree.child_mut().try_wait(), Ok(None)) {
            return Err("test-owned suspended process was not alive before cleanup".into());
        }
        tree.inject_wait_observation_error_for_test();
        let cleanup = if force_close {
            tree.force_close()
        } else {
            tree.terminate_and_reap()
        };
        let diagnostic = cleanup
            .err()
            .ok_or_else(|| "injected wait error was not preserved by cleanup".to_string())?;
        let reaped = matches!(tree.child_mut().try_wait(), Ok(Some(_)));
        Ok((diagnostic, reaped))
    }

    #[cfg(windows)]
    #[test]
    fn isolated_cli_cleanup_kills_unassigned_child_after_wait_observation_error() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        for force_close in [false, true] {
            let (diagnostic, reaped) =
                cleanup_unassigned_after_wait_error_for_test(force_close)
                    .expect("cleanup should confirm termination of its own suspended child");
            assert!(
                diagnostic.contains("injected one-shot root wait observation error"),
                "wait failure must remain visible in cleanup diagnostics: {diagnostic}"
            );
            assert!(
                diagnostic.contains("terminated and reaped"),
                "cleanup should report successful termination despite preserving the observation error: {diagnostic}"
            );
            assert!(reaped, "the exact owned suspended child handle reports process exit");
        }
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn isolated_cli_ask_executes_and_cleans_captures() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-ticket76-cli-cross-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        for sub in ["config", "data/logs", "resources", "user/dsh"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("config/config.json"), r#"{"consoleToken":"ticket76-synthetic"}"#).unwrap();
        std::fs::write(dir.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            dir.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        ).unwrap();
        std::fs::write(
            dir.join("user/dsh/.credentials.yaml"),
            "OPENCODE_GO_API_KEY: fixture-aaaaaaaaaaaaaaaaaa\n",
        ).unwrap();
        let context = RuntimeContext::from_root(&dir).unwrap();
        let backend = CliBackend {
            id: "ticket76-cross-platform-cli".into(),
            cmd: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
            args: vec![
                "--ignored".into(),
                "--exact".into(),
                "backend::tests::isolated_cli_lifecycle_probe".into(),
                "--nocapture".into(),
            ],
            env: vec![
                ("OPENAI_API_KEY".into(), "fixture-cli-process-key".into()),
                ("QQBOT_TICKET04_TREE_MODE".into(), "echo-stdin-success".into()),
            ],
            context,
        };
        let reply = backend.ask(&BackendRequest {
            key: "group:ticket76-synthetic".into(),
            prompt: "hello-process-tree".into(),
            timeout_s: 10,
        }).unwrap();
        assert!(reply.text.contains("isolated-cli-cross-platform-ok; stdin=hello-process-tree"), "{reply:?}");
        assert!(std::fs::read_dir(dir.join("data/logs")).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "spawned as a bounded synthetic CLI subprocess by its parent lifecycle test"]
    fn isolated_cli_lifecycle_probe() {
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        const MODE_ENV: &str = "QQBOT_TICKET04_TREE_MODE";
        const ROOT_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_ROOT_PID_FILE";
        const CHILD_PID_FILE_ENV: &str = "QQBOT_TICKET04_TREE_CHILD_PID_FILE";
        const READY_FILE_ENV: &str = "QQBOT_TICKET04_TREE_READY_FILE";
        const FAILURE_FILE_ENV: &str = "QQBOT_TICKET04_TREE_FAILURE_FILE";
        const MONITOR_ACK_FILE_ENV: &str = "QQBOT_TICKET04_TREE_MONITOR_ACK_FILE";

        match std::env::var(MODE_ENV).as_deref() {
            Ok("echo-stdin-success") => {
                use std::io::Read as _;
                let mut prompt = String::new();
                std::io::stdin().read_to_string(&mut prompt).unwrap();
                println!("isolated-cli-cross-platform-ok; stdin={prompt}");
            }
            Ok("normal-exit") => {
                use std::io::Read as _;

                let root_pid_file = PathBuf::from(
                    std::env::var_os(ROOT_PID_FILE_ENV).expect("selected root PID marker path"),
                );
                let child_pid_file = PathBuf::from(
                    std::env::var_os(CHILD_PID_FILE_ENV).expect("selected descendant PID marker path"),
                );
                let ready_file = PathBuf::from(
                    std::env::var_os(READY_FILE_ENV).expect("selected descendant ready marker path"),
                );
                let failure_file = PathBuf::from(
                    std::env::var_os(FAILURE_FILE_ENV).expect("selected failure marker path"),
                );
                let monitor_ack_file = PathBuf::from(
                    std::env::var_os(MONITOR_ACK_FILE_ENV).expect("selected monitor acknowledgement path"),
                );
                write_cli_probe_marker(&root_pid_file, &format!("{}\n", std::process::id()))
                    .expect("record the exact fake CLI root PID");

                let mut prompt = String::new();
                std::io::stdin()
                    .read_to_string(&mut prompt)
                    .expect("read the complete synthetic prompt to EOF");

                let executable = std::env::current_exe().expect("test executable path");
                let mut descendant = crate::subprocess::command_without_console(executable);
                descendant
                    .args([
                        "--ignored",
                        "--exact",
                        "backend::tests::isolated_cli_lifecycle_probe",
                        "--nocapture",
                    ])
                    .env(MODE_ENV, "descendant")
                    .env(CHILD_PID_FILE_ENV, &child_pid_file)
                    .env(READY_FILE_ENV, &ready_file)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut descendant = descendant.spawn().expect("start the fake descendant holding stdin");
                let child_pid = descendant.id();
                if let Err(error) = write_cli_probe_marker(&child_pid_file, &format!("{child_pid}\n")) {
                    let _ = write_cli_probe_marker(&failure_file, &format!("could not record descendant PID: {error}"));
                    let _ = descendant.wait();
                    return;
                }

                let ready_deadline = Instant::now() + Duration::from_secs(3);
                while !ready_file.is_file() && Instant::now() < ready_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !ready_file.is_file() {
                    write_cli_probe_marker(&failure_file, "normal-exit descendant did not become ready")
                        .expect("record synthetic helper failure");
                    let _ = descendant.wait();
                    return;
                }
                let monitor_deadline = Instant::now() + Duration::from_secs(3);
                while !monitor_ack_file.is_file() && Instant::now() < monitor_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !monitor_ack_file.is_file() {
                    write_cli_probe_marker(&failure_file, "parent did not pin normal-exit process handles")
                        .expect("record synthetic monitor failure");
                    let _ = descendant.wait();
                    return;
                }
                drop(descendant);
                println!("root-success-capture-marker; stdin={prompt}");
            }
            Ok("root") => {
                let root_pid_file = PathBuf::from(
                    std::env::var_os(ROOT_PID_FILE_ENV).expect("selected root PID marker path"),
                );
                let child_pid_file = PathBuf::from(
                    std::env::var_os(CHILD_PID_FILE_ENV).expect("selected descendant PID marker path"),
                );
                let ready_file = PathBuf::from(
                    std::env::var_os(READY_FILE_ENV).expect("selected descendant ready marker path"),
                );
                let failure_file = PathBuf::from(
                    std::env::var_os(FAILURE_FILE_ENV).expect("selected failure marker path"),
                );
                let monitor_ack_file = PathBuf::from(
                    std::env::var_os(MONITOR_ACK_FILE_ENV).expect("selected process monitor acknowledgement path"),
                );
                write_cli_probe_marker(&root_pid_file, &format!("{}\n", std::process::id()))
                    .expect("record the exact fake CLI child PID");

                let executable = std::env::current_exe().expect("test executable path");
                let mut child = crate::subprocess::command_without_console(executable);
                child
                    .args([
                        "--ignored",
                        "--exact",
                        "backend::tests::isolated_cli_lifecycle_probe",
                        "--nocapture",
                    ])
                    .env(MODE_ENV, "descendant")
                    .env(CHILD_PID_FILE_ENV, &child_pid_file)
                    .env(READY_FILE_ENV, &ready_file)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let mut descendant = child.spawn().expect("start the owned fake descendant");
                let child_pid = descendant.id();
                if let Err(error) = write_cli_probe_marker(&child_pid_file, &format!("{child_pid}\n")) {
                    let _ = write_cli_probe_marker(
                        &failure_file,
                        &format!("could not record descendant PID: {error}"),
                    );
                    let _ = descendant.wait();
                    return;
                }

                let ready_deadline = Instant::now() + Duration::from_secs(2);
                while !ready_file.is_file() && Instant::now() < ready_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !ready_file.is_file() {
                    write_cli_probe_marker(&failure_file, "descendant did not reach ready state")
                        .expect("record synthetic helper failure");
                    let _ = descendant.wait();
                    return;
                }
                let monitor_deadline = Instant::now() + Duration::from_secs(2);
                while !monitor_ack_file.is_file() && Instant::now() < monitor_deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !monitor_ack_file.is_file() {
                    write_cli_probe_marker(&failure_file, "parent test did not pin recorded process handles")
                        .expect("record synthetic monitor failure");
                    let _ = descendant.wait();
                    return;
                }
                drop(descendant);

                // No reads from stdin: the CliBackend writer must block on the full pipe until
                // its deadline kills this process tree. This self-termination bounds the red run.
                std::thread::sleep(Duration::from_secs(7));
            }
            Ok("descendant") => {
                let ready_file = PathBuf::from(
                    std::env::var_os(READY_FILE_ENV).expect("selected descendant ready marker path"),
                );
                write_cli_probe_marker(&ready_file, &format!("{}\n", std::process::id()))
                    .expect("record the descendant ready state");
                std::thread::sleep(Duration::from_secs(12));
            }
            _ => {}
        }
    }

    fn write_cli_probe_marker(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
        use std::io::Write as _;

        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(format!(".{}.tmp", std::process::id()));
        let temporary = PathBuf::from(temporary);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(temporary, path)
    }

    #[cfg(windows)]
    struct ProcessWaitHandle(usize);

    #[cfg(windows)]
    impl ProcessWaitHandle {
        fn open(pid: u32) -> Result<Self, String> {
            const SYNCHRONIZE: u32 = 0x0010_0000;
            let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                return Err(format!(
                    "OpenProcess({pid}) failed with Win32 error {}",
                    unsafe { GetLastError() }
                ));
            }
            Ok(Self(handle as usize))
        }

        fn is_running(&self) -> Result<bool, String> {
            self.wait_for_exit(std::time::Duration::ZERO)
                .map(|exited| !exited)
        }

        fn wait_for_exit(&self, timeout: std::time::Duration) -> Result<bool, String> {
            const WAIT_OBJECT_0: u32 = 0;
            const WAIT_TIMEOUT: u32 = 258;
            const WAIT_FAILED: u32 = u32::MAX;
            let milliseconds = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
            let result = unsafe { WaitForSingleObject(self.0 as *mut std::ffi::c_void, milliseconds) };
            match result {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                WAIT_FAILED => Err(format!("WaitForSingleObject failed with Win32 error {}", unsafe {
                    GetLastError()
                })),
                other => Err(format!("unexpected process wait status {other}")),
            }
        }
    }

    #[cfg(windows)]
    impl Drop for ProcessWaitHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0 as *mut std::ffi::c_void);
            }
        }
    }

    #[cfg(windows)]
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }

    #[cfg(windows)]
    fn wait_for_cli_probe_processes(
        root_pid_file: &std::path::Path,
        child_pid_file: &std::path::Path,
        failure_file: &std::path::Path,
        timeout: std::time::Duration,
    ) -> Result<(u32, u32, ProcessWaitHandle, ProcessWaitHandle, Option<String>), String> {
        use std::time::Instant;

        let deadline = Instant::now() + timeout;
        loop {
            let root_pid = std::fs::read_to_string(root_pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok());
            let child_pid = std::fs::read_to_string(child_pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok());
            if let (Some(root_pid), Some(child_pid)) = (root_pid, child_pid) {
                let root_handle = ProcessWaitHandle::open(root_pid)?;
                let child_handle = ProcessWaitHandle::open(child_pid)?;
                let setup_failure = std::fs::read_to_string(failure_file).ok();
                return Ok((root_pid, child_pid, root_handle, child_handle, setup_failure));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for this test's child PID markers; root_exists={} descendant_exists={} setup_failure={:?}",
                    root_pid_file.is_file(),
                    child_pid_file.is_file(),
                    std::fs::read_to_string(failure_file).ok()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    fn wait_for_cli_probe_handles(
        root_pid_file: &std::path::Path,
        child_pid_file: &std::path::Path,
        failure_file: &std::path::Path,
        timeout: std::time::Duration,
    ) -> Result<(u32, u32, ProcessWaitHandle, ProcessWaitHandle, Option<String>), String> {
        use std::time::Instant;

        let deadline = Instant::now() + timeout;
        loop {
            let root_pid = std::fs::read_to_string(root_pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok());
            let child_pid = std::fs::read_to_string(child_pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok());
            if let (Some(root_pid), Some(child_pid)) = (root_pid, child_pid) {
                let root_handle = ProcessWaitHandle::open(root_pid)?;
                let child_handle = ProcessWaitHandle::open(child_pid)?;
                let setup_failure = std::fs::read_to_string(failure_file).ok();
                return Ok((root_pid, child_pid, root_handle, child_handle, setup_failure));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for this test's child PID markers; root_exists={} descendant_exists={} setup_failure={:?}",
                    root_pid_file.is_file(),
                    child_pid_file.is_file(),
                    std::fs::read_to_string(failure_file).ok()
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn item10_decode_cli_exit_rejects_empty_stdout_and_preserves_exit0_prose() {
        let empty = decode_cli_exit("   \n", "", false, "fixture-cli", Some(0)).unwrap_err();
        assert!(
            matches!(empty, BackendError::Failed(ref msg) if msg.contains("EMPTY_ANSWER")),
            "empty stdout must return EMPTY_ANSWER failure, got {empty:?}"
        );
        let prose = decode_cli_exit("Error: quota exceeded\nThis is an example.", "", false, "fixture-cli", Some(0))
            .expect("unstructured exit-0 prose quoting diagnostics must be preserved");
        assert_eq!(prose, "Error: quota exceeded\nThis is an example.");
        let typed = decode_cli_exit(
            r#"{"type":"error","code":"QUOTA_EXCEEDED","message":"quota"}"#,
            "",
            false,
            "fixture-cli",
            Some(0),
        )
        .expect_err("exit-0 typed error payload must fail closed");
        assert!(matches!(typed, BackendError::Failed(_)), "{typed:?}");
    }

    #[test]
    fn cli_nonzero_stdout_classifies_refusal_and_empty_stderr_while_preserving_upstream_disconnected() {
        for (stdout, stderr, expected_class, expected_code) in [
            ("The prompt could not be submitted: Prohibited Use Policy CHAT_SECRET", "", "refusal", "MODEL_REFUSAL"),
            ("I cannot assist with that request CHAT_SECRET", "process exited with status 1", "refusal", "MODEL_REFUSAL"),
            ("Error: quota exhausted CHAT_SECRET", "   ", "quota", "QUOTA_EXCEEDED"),
            ("Error: quota exhausted in an answer example", "upstream disconnected CHAT_SECRET", "backend", "BACKEND_ERROR"),
        ] {
            let err = decode_cli_exit(stdout, stderr, false, "fixture-cli", Some(1)).unwrap_err();
            let failure = crate::model_failure::Failure::classify("", err.message());
            assert_eq!(
                (failure.class, failure.code.as_str()),
                (expected_class, expected_code),
                "stdout={stdout:?} stderr={stderr:?} -> {}",
                err.message()
            );
            assert!(!err.message().contains("CHAT_SECRET"));
        }
    }

    #[test]
    fn cli_events_stream_extracts_assistant_answer_and_rejects_empty_streams() {
        let claude_stream = concat!(
            r#"{"type":"system","subtype":"init"}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","text":"internal"},{"type":"text","text":"hello "}]}}"#, "\n",
            r#"{"type":"result","result":"hello world"}"#, "\n"
        );
        assert_eq!(
            decode_cli_exit(claude_stream, "", false, "fixture-cli", Some(0)).unwrap(),
            "hello world"
        );

        let opencode_stream = concat!(
            r#"{"type":"step_start"}"#, "\n",
            r#"{"type":"reasoning","text":"skip me"}"#, "\n",
            r#"{"type":"text","part":{"text":"part one "}}"#, "\n",
            r#"{"type":"text","part":{"text":"part two"}}"#, "\n",
            r#"{"type":"step_finish"}"#, "\n"
        );
        assert_eq!(
            decode_cli_exit(opencode_stream, "", false, "fixture-cli", Some(0)).unwrap(),
            "part one part two"
        );

        let delta_stream = concat!(
            r#"{"type":"start"}"#, "\n",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","text":"hidden"}}}"#, "\n",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"streamed reply"}}}"#, "\n"
        );
        assert_eq!(
            decode_cli_exit(delta_stream, "", false, "fixture-cli", Some(0)).unwrap(),
            "streamed reply"
        );

        let no_answer_stream = "{\"type\":\"start\"}\n{\"type\":\"step_finish\"}\n";
        let invalid = decode_cli_exit(no_answer_stream, "", false, "fixture-cli", Some(0)).unwrap_err();
        assert!(invalid.message().contains("INVALID_RESULT"), "{invalid:?}");

        let empty_answer_stream = "{\"type\":\"start\"}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"   \"}]}}\n";
        let empty = decode_cli_exit(empty_answer_stream, "", false, "fixture-cli", Some(0)).unwrap_err();
        assert!(empty.message().contains("EMPTY_ANSWER"), "{empty:?}");
    }

    #[test]
    fn cli_concurrent_same_ms_invocations_do_not_collide_on_output_files() {
        let (root, context) = backend_test_context("concurrent-stamp");
        std::fs::create_dir_all(root.0.join("data/logs")).unwrap();
        std::fs::create_dir_all(root.0.join("user/dsh")).unwrap();
        std::fs::write(
            root.0.join("user/dsh/.credentials.yaml"),
            "OPENCODE_GO_API_KEY: fixture-aaaaaaaaaaaaaaaaaa\n",
        )
        .unwrap();
        let (cmd, args) = if cfg!(windows) {
            ("cmd".to_string(), vec!["/C".into(), "findstr . >nul & echo ok".into()])
        } else {
            ("sh".to_string(), vec!["-c".into(), "cat >/dev/null && printf ok".into()])
        };
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let barrier = barrier.clone();
                let backend = CliBackend {
                    id: "concurrent-cli".into(),
                    cmd: cmd.clone(),
                    args: args.clone(),
                    env: vec![("OPENAI_API_KEY".into(), "fixture-cli-process-key".into())],
                    context: context.clone(),
                };
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    backend.ask_with_cancel(
                        &BackendRequest {
                            key: "group:1".into(),
                            prompt: "hi".into(),
                            timeout_s: 15,
                        },
                        None,
                    )
                }));
            }
            for handle in handles {
                let reply = handle.join().unwrap().expect("concurrent same-ms CLI invocations must not collide");
                assert_eq!(reply.text.trim(), "ok");
            }
        });
    }
}
