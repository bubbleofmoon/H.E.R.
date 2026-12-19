//! Auxiliary MCP servers launched beside the QQ tool server (`--mcp-serve`): search/fetch (`web_search`,
//! `web_fetch`) and host probe (`snowluma_status`), matching the definitions in `spec/aux-baseline.json`.
//!
//! External boundaries (not rewritten here): DeepSeek's Anthropic-compatible search endpoint, Bing, any public
//! web page, DSH's credential file and the SnowLuma OneBot HTTP gateway. Their failures become the documented
//! error texts below; the servers never start, stop or install SnowLuma.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::aux_fetch;
use crate::aux_search;
#[cfg(test)]
use crate::aux_search::Network;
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

fn scrub_search_value(value: Value, secrets: &[String], redacted_cfg: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(crate::model_view::scrub_console_text(
            &text,
            secrets,
            redacted_cfg,
        )),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| scrub_search_value(item, secrets, redacted_cfg))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, scrub_search_value(v, secrets, redacted_cfg)))
                .collect(),
        ),
        other => other,
    }
}

fn search_scrubbing_material(context: &RuntimeContext, cfg: &Value) -> (Vec<String>, Value) {
    let mut secrets = crate::model_view::collect_secrets(context, cfg);
    let search_cfg = aux_search::load_search_config(cfg);
    if let Ok(env_key) = std::env::var(&search_cfg.api_key_env) {
        let trimmed = env_key.trim();
        if trimmed.len() >= 4 {
            secrets.push(trimmed.to_string());
        }
    }
    secrets.retain(|s| !s.is_empty());
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    let redacted_cfg = crate::model_view::with_blacklist(context, cfg);
    (secrets, redacted_cfg)
}

pub(crate) fn format_search_outcome(
    context: &RuntimeContext,
    cfg: &Value,
    result: Result<Value, String>,
) -> Value {
    let (secrets, redacted_cfg) = search_scrubbing_material(context, cfg);
    match result {
        Ok(value) => outcome(
            pretty(&scrub_search_value(value, &secrets, &redacted_cfg)),
            false,
        ),
        Err(message) => {
            let safe_message =
                crate::model_view::scrub_console_text(&message, &secrets, &redacted_cfg);
            outcome(format!("搜索失败：{safe_message}"), true)
        }
    }
}

fn run_web_search_tool(
    query: &str,
    context: &RuntimeContext,
    run: impl FnOnce(&str, &Value) -> Result<Value, String>,
) -> Value {
    let clean = sanitize_query(query);
    if clean.is_empty() {
        return outcome("未提供有效搜索词，请求已拒绝。".to_string(), true);
    }
    let cfg = read_config(context);
    let result = run(&clean, &cfg);
    format_search_outcome(context, &cfg, result)
}

#[cfg(test)]
fn web_search_tool_with(query: &str, context: &RuntimeContext, net: &Network) -> Value {
    run_web_search_tool(query, context, |clean, cfg| {
        aux_search::web_search(clean, cfg, context, net)
    })
}

fn web_search_tool(query: &str, context: &RuntimeContext) -> Value {
    run_web_search_tool(query, context, |clean, cfg| {
        aux_search::web_search_system(clean, cfg, context, || true).map_err(|error| error.message)
    })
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
    let token = crate::onebot::access_token_from_config(cfg);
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

    #[test]
    fn web_search_tool_scrubs_cross_provider_pool_keys_and_blacklist_across_providers_and_cache() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-aux-ws-scrub-{}", crate::turn_ledger::mint_id(""))),
        );
        let ds_pool = ["sk-ds-pool-alpha-1111", "sk-ds-pool-beta-2222"];
        let tv_pool = ["tvly-pool-alpha-1111", "tvly-pool-beta-2222"];
        let legacy_lit = "sk-ds-legacy-lit-9999";
        let cfg = json!({
            "consoleToken": "fixture-console",
            "socialV2": {"context": {"stripFromModelText": ["CFG_STRIP_WORD"]}},
            "webSearch": {
                "apiKey": legacy_lit
            }
        });
        let fixture = crate::runtime::tests::runtime_fixture(
            root,
            &cfg,
            &json!({"onebot":"http://127.0.0.1:1","dsh":"http://127.0.0.1:2","model":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        std::fs::write(
            fixture.0.join("config/model-text-blacklist.json"),
            r#"{"strip":["FILE_STRIP_WORD"]}"#,
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_DEEPSEEK.key,
            &json!(ds_pool),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_API_KEYS_TAVILY.key,
            &json!(tv_pool),
            "administrator",
            "console",
        )
        .unwrap();
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily"]),
            "administrator",
            "console",
        )
        .unwrap();

        let public_dns = |host: &str| -> Result<Vec<std::net::IpAddr>, String> {
            match host {
                "api.tavily.com" => Ok(vec!["93.184.216.40".parse().unwrap()]),
                "api.deepseek.com" => Ok(vec!["93.184.216.34".parse().unwrap()]),
                "cn.bing.com" => Ok(vec!["93.184.216.50".parse().unwrap()]),
                _ => Err("ENOTFOUND".to_string()),
            }
        };

        // 1) Tavily result containing cross-provider DeepSeek pool key #2, legacy literal,
        //    Tavily pool key #2, and both config + file blacklist terms.
        let tavily_transfer: &aux_fetch::TransferFn<'_> = &|_req, on_head, on_body| {
            let head = aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let body = json!({
                "results": [{
                    "title": format!("Title {} CFG_STRIP_WORD", ds_pool[1]),
                    "url": format!("https://example.org/{}", legacy_lit),
                    "content": format!(
                        "Snippet {} {} FILE_STRIP_WORD CACHED_LATE_WORD",
                        ds_pool[0], tv_pool[1]
                    )
                }]
            })
            .to_string();
            let _ = on_body(body.as_bytes());
            Ok((head, true))
        };
        let net_tavily = Network { resolver: &public_dns, transfer: tavily_transfer };
        let out_tavily = web_search_tool_with("cross provider tavily", &context, &net_tavily);
        assert!(out_tavily.get("isError").is_none(), "{out_tavily}");
        let text_tavily = out_tavily["content"][0]["text"].as_str().unwrap();
        for forbidden in [
            ds_pool[0],
            ds_pool[1],
            tv_pool[0],
            tv_pool[1],
            legacy_lit,
            "CFG_STRIP_WORD",
            "FILE_STRIP_WORD",
        ] {
            assert!(!text_tavily.contains(forbidden), "leaked {forbidden}: {text_tavily}");
        }
        let parsed_tavily: Value = serde_json::from_str(text_tavily).unwrap();
        assert_eq!(parsed_tavily["results"][0]["title"], "Title 【已隐藏】 【已隐藏】");
        assert!(parsed_tavily["results"][0]["snippet"].as_str().unwrap().contains("CACHED_LATE_WORD"));

        // 2) Second identical query hits aux_search cache after blacklist update -> still scrubbed!
        std::fs::write(
            fixture.0.join("config/model-text-blacklist.json"),
            r#"{"strip":["FILE_STRIP_WORD","CACHED_LATE_WORD"]}"#,
        )
        .unwrap();
        let never_transfer: &aux_fetch::TransferFn<'_> =
            &|_, _, _| panic!("cached result must not invoke network transfer");
        let net_cached = Network { resolver: &public_dns, transfer: never_transfer };
        let out_cached = web_search_tool_with("cross provider tavily", &context, &net_cached);
        let text_cached = out_cached["content"][0]["text"].as_str().unwrap();
        assert!(!text_cached.contains("CACHED_LATE_WORD"), "cached result leaked blacklist: {text_cached}");

        // 3) Bing provider result containing cross-provider pool keys + blacklist terms.
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["bing"]),
            "administrator",
            "console",
        )
        .unwrap();
        let bing_transfer: &aux_fetch::TransferFn<'_> = &|_req, on_head, on_body| {
            let head = aux_fetch::Head { status: 200, location: None };
            let _ = on_head(&head);
            let rss = format!(
                "<rss><channel><item><title>Bing {}</title><link>https://example.org/b</link><description>{} {} CFG_STRIP_WORD FILE_STRIP_WORD</description></item></channel></rss>",
                tv_pool[0], ds_pool[1], legacy_lit
            );
            let _ = on_body(rss.as_bytes());
            Ok((head, true))
        };
        let net_bing = Network { resolver: &public_dns, transfer: bing_transfer };
        let out_bing = web_search_tool_with("bing cross provider", &context, &net_bing);
        let text_bing = out_bing["content"][0]["text"].as_str().unwrap();
        for forbidden in [ds_pool[1], tv_pool[0], legacy_lit, "CFG_STRIP_WORD", "FILE_STRIP_WORD"] {
            assert!(!text_bing.contains(forbidden), "bing leaked {forbidden}: {text_bing}");
        }

        // 4) Error outcome scrubbing covers pool keys and model blacklist.
        let live_cfg = read_config(&context);
        let err_outcome = format_search_outcome(
            &context,
            &live_cfg,
            Err(format!("detail {} {} CFG_STRIP_WORD FILE_STRIP_WORD", ds_pool[1], tv_pool[1])),
        );
        assert_eq!(err_outcome["isError"], true);
        let err_text = err_outcome["content"][0]["text"].as_str().unwrap();
        for forbidden in [ds_pool[1], tv_pool[1], "CFG_STRIP_WORD", "FILE_STRIP_WORD"] {
            assert!(!err_text.contains(forbidden), "error leaked {forbidden}: {err_text}");
        }

        // 5) In-process call_tool shares the same scrubbing path on failure outcomes.
        crate::settings::apply(
            &context,
            crate::settings::WEB_SEARCH_PROVIDER_ORDER.key,
            &json!(["tavily"]),
            "administrator",
            "console",
        )
        .unwrap();
        let in_process_empty = call_tool("web_search", &json!({"query": "[CQ:at,qq=123]"}), &context);
        assert_eq!(in_process_empty["isError"], true);
    }
}
