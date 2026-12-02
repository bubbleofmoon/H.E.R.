//! Auxiliary MCP servers launched beside the QQ tool server (`--mcp-serve`): search/fetch (`web_search`,
//! `web_fetch`) and host probe (`snowluma_status`), matching the definitions in `spec/aux-baseline.json`.
//!
//! External boundaries (not rewritten here): DeepSeek's Anthropic-compatible search endpoint, Bing, any public
//! web page, DSH's credential file and the SnowLuma OneBot HTTP gateway. Their failures become the documented
//! error texts below; the servers never start, stop or install SnowLuma.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::aux_fetch;
use crate::aux_search::{self, Network};
use crate::aux_text::{js_truthy, sanitize_query};
use crate::mcp::{prepare_call, serve_stdio, ToolDispatch};
use crate::runtime::RuntimeContext;

const BASELINE: &str = include_str!("../spec/aux-baseline.json");
const FETCH_CHARS: usize = 50_000;
const GATEWAY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn frozen_tools(server: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(BASELINE)
        .ok()
        .and_then(|v| v[server][1]["result"]["tools"].as_array().cloned())
        .unwrap_or_default()
}

/// The same frozen definitions used by the auxiliary stdio servers.
pub(crate) fn tool_list() -> Vec<Value> {
    let mut tools = frozen_tools("search");
    tools.extend(frozen_tools("host"));
    tools
}

/// In-process entry after the caller validates the captured schema and session authority.
pub(crate) fn call_tool(name: &str, args: &Value, context: &RuntimeContext) -> Value {
    match name {
        "web_search" => web_search_tool(args["query"].as_str().unwrap_or(""), context),
        "web_fetch" => web_fetch_tool(args["url"].as_str().unwrap_or("")),
        "snowluma_status" => outcome(pretty(&snowluma_status(context)), false),
        _ => outcome(format!("Tool {name} not found"), true),
    }
}

/// The selected config document from the loader (`{}` when unavailable, as JS `loadConfig`); an
/// invalid file is `{}` too.
pub(crate) fn read_config(context: &RuntimeContext) -> Value {
    context.load_config_document().unwrap_or_else(|_| json!({}))
}

fn outcome(text: String, is_error: bool) -> Value {
    if is_error {
        json!({"content": [{"type": "text", "text": text}], "isError": true})
    } else {
        json!({"content": [{"type": "text", "text": text}]})
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub fn serve_web_search(context: &RuntimeContext) -> std::io::Result<()> {
    let tools = Arc::new(frozen_tools("search"));
    let registered = Arc::clone(&tools);
    let context = context.clone();
    let dispatch: ToolDispatch = Arc::new(move |name, arguments| {
        let args = match prepare_call(name, arguments, &registered) {
            Ok(args) => args,
            Err(outcome) => return outcome,
        };
        match name {
            "web_search" => web_search_tool(args["query"].as_str().unwrap_or(""), &context),
            _ => web_fetch_tool(args["url"].as_str().unwrap_or("")),
        }
    });
    serve_stdio("web-search-safe", Arc::new(move || tools.as_ref().clone()), dispatch)
}

fn web_search_tool(query: &str, context: &RuntimeContext) -> Value {
    let clean = sanitize_query(query);
    if clean.is_empty() {
        return outcome("未提供有效搜索词，请求已拒绝。".to_string(), true);
    }
    let net = Network { resolver: &aux_fetch::system_resolver, transfer: &aux_fetch::curl_transfer };
    match aux_search::web_search(&clean, &read_config(context), context, &net) {
        Ok(result) => outcome(pretty(&result), false),
        Err(message) => outcome(format!("搜索失败：{message}"), true),
    }
}

fn web_fetch_tool(url: &str) -> Value {
    match aux_fetch::fetch_text(url, FETCH_CHARS) {
        Ok(result) => outcome(pretty(&result), false),
        Err(message) => outcome(format!("抓取失败：{message}"), true),
    }
}

// ----- snowluma-host ---------------------------------------------------------------------------------------------------

pub fn serve_host(context: &RuntimeContext) -> std::io::Result<()> {
    let tools = Arc::new(frozen_tools("host"));
    let registered = Arc::clone(&tools);
    let context = context.clone();
    let dispatch: ToolDispatch = Arc::new(move |name, arguments| {
        if let Err(outcome) = prepare_call(name, arguments, &registered) {
            return outcome;
        }
        outcome(pretty(&snowluma_status(&context)), false)
    });
    serve_stdio("snowluma-host", Arc::new(move || tools.as_ref().clone()), dispatch)
}

/// Where the gateway answers: the selected runtime uses only its OneBot dependency.
/// `Err`: not a plain-http target (reported as unreachable).
fn gateway_target(context: &RuntimeContext) -> Result<(String, String), String> {
    let url = context.dependency_url("onebot").unwrap_or("").to_string();
    let url = url.trim_end_matches('/');
    let rest = url.strip_prefix("http://").ok_or_else(|| "fetch failed".to_string())?;
    let (authority, prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err("fetch failed".to_string());
    }
    let host_port = if authority.rsplit_once(':').is_some_and(|(_, p)| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty()) {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    Ok((host_port, prefix))
}

fn v8_json_error(body: &[u8], error: &serde_json::Error) -> String {
    let text = crate::activity::redact_log_line(&String::from_utf8_lossy(body));
    if text.trim().is_empty() {
        return "Unexpected end of JSON input".to_string();
    }
    let ch = text.chars().nth(error.column().saturating_sub(1)).map(|c| c.to_string());
    match ch {
        Some(c) => format!("Unexpected token '{c}', \"{}\" is not valid JSON", crate::activity::preview_chars(&text, 40)),
        None => "Unexpected end of JSON input".to_string(),
    }
}

/// JS `gatewayInfo()`.
fn gateway_info(context: &RuntimeContext, cfg: &Value) -> Map<String, Value> {
    let mut info = Map::new();
    let token = if crate::onebot::GatewayKind::from_config(cfg).is_onebot11() {
        cfg.pointer("/gateway/accessToken")
            .filter(|v| js_truthy(v))
            .or_else(|| cfg.pointer("/snowluma/accessToken").filter(|v| js_truthy(v)))
    } else {
        cfg.pointer("/snowluma/accessToken").filter(|v| js_truthy(v))
    }
    .map(crate::aux_text::js_string)
    .unwrap_or_default();
    let reply = gateway_target(context).and_then(|(host_port, prefix)| {
        let ob = crate::onebot::OneBot::try_new_authority(&host_port, token.clone())
            .map_err(|_| "fetch failed".to_string())?;
        ob.get_raw_path(
            &format!("{prefix}/get_login_info"),
            GATEWAY_TIMEOUT,
            crate::loopback_http::DEFAULT_MAX_BODY_BYTES,
        )
        .map_err(|err| err.to_qq_tools_message())
    });
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            info.insert("reachable".into(), json!(false));
            info.insert("error".into(), json!(error));
            return info;
        }
    };
    if !(200..300).contains(&reply.status) {
        info.insert("reachable".into(), json!(false));
        info.insert("httpStatus".into(), json!(reply.status));
        if reply.status == 426 {
            info.insert("hint".into(), json!("（收到 HTTP 426：配置的网关地址似乎写成了长连接入口，请改成 OneBot HTTP 入口）"));
        }
        return info;
    }
    // `res.json()` decodes UTF-8 (lossily) first; a lone surrogate escape becomes U+FFFD (accepted deviation 18).
    let body: Value = match reply.parse_json_lossy::<Value>(crate::loopback_http::JsonSurrogates::ReplaceLoneWithFffd) {
        Ok((body, _)) => body,
        Err(error) => {
            info.insert("reachable".into(), json!(false));
            info.insert("error".into(), json!(v8_json_error(&reply.body, &error)));
            return info;
        }
    };
    let online = body.get("status").and_then(Value::as_str) == Some("ok") && body.get("retcode").and_then(Value::as_f64) == Some(0.0);
    info.insert("reachable".into(), json!(true));
    if online {
        info.insert("online".into(), json!(true));
        if let Some(v) = body.pointer("/data/user_id") {
            info.insert("user_id".into(), v.clone());
        }
        if let Some(v) = body.pointer("/data/nickname") {
            info.insert("nickname".into(), v.clone());
        }
    } else {
        info.insert("online".into(), json!(false));
        if let Some(v) = body.get("retcode") {
            info.insert("retcode".into(), v.clone());
        }
        if let Some(v) = body.get("wording") {
            info.insert("wording".into(), v.clone());
        }
    }
    info
}

fn snowluma_status(context: &RuntimeContext) -> Value {
    let cfg = read_config(context);
    let mut payload = gateway_info(context, &cfg);
    if payload.get("reachable") == Some(&json!(false)) {
        if crate::onebot::GatewayKind::from_config(&cfg).is_onebot11() {
            payload.insert(
                "hint".into(),
                json!("目前连不上 OneBot v11 网关，请手动检查所配置的网关程序（如 NapCat / LLOneBot）是否已启动，并核实网关 HTTP 入口与访问令牌配置。"),
            );
        } else {
            let home_configured = match cfg.pointer("/snowluma/homeDir") {
                Some(Value::Null) | None => cfg.pointer("/snowluma/launcherPath").is_some_and(js_truthy),
                Some(v) => js_truthy(v),
            };
            let mut hint = "目前连不上 SnowLuma 网关，请手动检查网关程序是否已跑起（依使用约定本工具不代为下载或拉起进程）。".to_string();
            if !home_configured {
                hint.push_str(" 并且核实一下配置文件里的网关 HTTP 入口与实际监听端口是不是一致。");
            }
            payload.insert("hint".into(), json!(hint));
        }
    }
    Value::Object(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snowluma_status_onebot11_unreachable_uses_generic_hint() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-aux-ob11-{}", crate::turn_ledger::mint_id(""))),
        );
        let cfg = json!({
            "consoleToken": "fixture-console",
            "gateway": {"kind": "onebot11", "accessToken": "ob11-tok"},
            "snowluma": {"homeDir": "C:/decoy-snowluma", "accessToken": "sl-tok"}
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            root,
            &cfg,
            &json!({"onebot":"http://127.0.0.1:1","dsh":"http://127.0.0.1:2","model":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let result = snowluma_status(&context);
        assert_eq!(result["reachable"], false);
        let hint = result["hint"].as_str().unwrap();
        assert!(hint.contains("OneBot v11"), "{hint}");
        assert!(!hint.contains("SnowLuma"), "{hint}");
    }
}
