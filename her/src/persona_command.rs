//! The administrator's private `/persona` command; groups and other users get a fixed refusal.
//! Intercepted before participation-mode dispatch like `/update` (`docs/agents/prompts-modes.md`).

use crate::runtime::RuntimeContext;
use serde_json::{json, Value};

pub const REFUSAL: &str = "人设只能由管理员在私聊或控制台切换。";
pub const ROLE_RETIRED: &str = "角色卡已停用：请用 /persona 或控制台的人设页切换人设。";
pub const NOT_APPLICABLE: &str = "closed-agent 模式不使用人设，人设未改变。";

/// Whole-message forms: `/persona`, `/persona <name>`, `/persona <name|off> <conversation>`,
/// and `/persona undo <suggestion-id>:<application-id>`.
pub fn is_persona_command(plain: &str) -> bool {
    let words: Vec<&str> = plain.split_whitespace().collect();
    words.first().is_some_and(|w| w.eq_ignore_ascii_case("/persona")) && words.len() <= 3
}

pub(crate) fn is_persona_command_authorized(cfg: &Value, key: &str, sender: &str) -> bool {
    crate::config::owner_id(cfg)
        .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender))
}

fn private_authority(
    context: &RuntimeContext, key: &str, sender: &str,
) -> Result<Option<crate::conversation_state::Gate>, (u16, String)> {
    let scoped = context.without_read_retries();
    let gate = crate::conversation_state::acquire(&scoped)?;
    let (latest, mode) = crate::persona::authority_config_now(&scoped)?;
    if !is_persona_command_authorized(&latest, key, sender) {
        return Err((403, "administrator changed".to_string()));
    }
    if !mode.is_companion() {
        return Err((403, NOT_APPLICABLE.to_owned()));
    }
    Ok(Some(gate))
}

pub fn handle(context: &RuntimeContext, key: &str, sender: &str, plain: &str) -> Result<(), String> {
    let cfg = context.load_config().map_err(str::to_string)?;
    let administrator = is_persona_command_authorized(&cfg, key, sender);
    // A change commits only while the sender is still the administrator, checked again under the
    // configuration gate (the reply guard below protects only the reply).
    let authority = || private_authority(context, key, sender);
    let reply = if administrator { execute(context, plain, &authority) } else { REFUSAL.to_string() };
    let ob = crate::chat::onebot_of(context, &cfg)?;
    let guard = || -> Result<(), String> {
        let latest = context.load_config().map_err(str::to_string)?;
        if administrator {
            if !is_persona_command_authorized(&latest, key, sender) {
                return Err("administrator changed".into());
            }
        } else if !crate::chat::allowed_key(&latest, key) {
            return Err("conversation is not allowed".into());
        }
        Ok(())
    };
    let report = crate::chat::send_recorded(context, &ob, key, "chat", "persona-command", &reply, 0, &guard);
    if report.error.is_some() || report.parts == 0 || report.confirmed != report.parts {
        return Err("persona reply was not confirmed".into());
    }
    Ok(())
}

/// Runs an administrator's command and returns the reply text.
pub(crate) fn execute(context: &RuntimeContext, plain: &str, authority: crate::persona::Authority<'_>) -> String {
    if !crate::persona::applies(context) {
        return NOT_APPLICABLE.to_string();
    }
    let words: Vec<&str> = plain.split_whitespace().collect();
    if let [_, cmd, id] = words.as_slice() {
        if cmd.eq_ignore_ascii_case("undo") {
            return match crate::persona_suggestions::undo(context, id, authority) {
                Ok(res) => {
                    let restored = &res["restoredVersion"];
                    let current = match res["activeVersion"].as_u64() {
                        Some(v) if *restored == v => String::new(),
                        Some(v) => format!("当前启用 v{v}。"),
                        None => "当前版本不可用。".to_owned(),
                    };
                    let name = res["personaName"].as_str().unwrap_or("");
                    format!("已撤销人设自改建议 {}，人设「{name}」撤销时恢复至 v{restored}。{current}", res["id"].as_str().unwrap_or(""))
                }
                Err((403, error)) if error == NOT_APPLICABLE => error,
                Err((503, _)) => "暂时无法确认撤销结果，请刷新建议列表后重试。".to_owned(),
                Err((_, error)) => format!("撤销人设自改建议失败：{error}"),
            };
        }
    }
    let listing = match crate::persona::list(context) {
        Ok(listing) => listing,
        Err((_, error)) => return format!("人设库不可用：{error}"),
    };
    let all = listing["personas"].as_array().cloned().unwrap_or_default();
    let id_of = |name: &str| all.iter().find(|p| p["name"] == name).and_then(|p| p["id"].as_str()).map(str::to_string);
    let body = match words.as_slice() {
        [_] => {
            let default = all.iter().find(|p| p["id"] == listing["default"]).and_then(|p| p["name"].as_str()).unwrap_or("无");
            let names: Vec<&str> = all.iter().filter_map(|p| p["name"].as_str()).collect();
            let due: Vec<&str> = listing["rebriefDue"].as_array().map(|d| d.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let waiting = if due.is_empty() { String::new() } else { format!("；待重新简报：{}（再执行一次切换命令可重试）", due.join("、")) };
            return format!("默认人设：{default}；可用人设：{}{waiting}", if names.is_empty() { "无".to_string() } else { names.join("、") });
        }
        [_, name] => match id_of(name) {
            Some(id) => json!({"default": id}),
            None => return format!("人设「{name}」不存在。"),
        },
        [_, "off", key] => json!({"conversation": key, "persona": null}),
        [_, name, key] => match id_of(name) {
            Some(id) => json!({"conversation": key, "persona": id}),
            None => return format!("人设「{name}」不存在。"),
        },
        _ => return "用法：/persona、/persona <人设名>、/persona <人设名|off> <group:群号|private:QQ号>、/persona undo <建议编号>:<应用编号>".to_string(),
    };
    let result = match crate::persona::assign(context, &body, authority) {
        Ok(result) => result,
        Err((403, error)) if error == NOT_APPLICABLE => return error,
        Err((_, error)) => return format!("人设切换失败：{error}"),
    };
    let done = if body.get("default").is_some() {
        format!("默认人设已切换为「{}」。", words[1])
    } else if body["persona"].is_null() {
        format!("已清除 {} 的人设覆盖。", words[2])
    } else {
        format!("{} 的人设已切换为「{}」。", words[2], words[1])
    };
    let failed: Vec<&str> = result["rebriefFailed"].as_array().map(|f| f.iter().filter_map(|x| x["conversation"].as_str()).collect()).unwrap_or_default();
    if failed.is_empty() { done } else { format!("{done}但 {} 的重新简报失败，再执行一次这条命令可重试。", failed.join("、")) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn persona_commands_are_the_whole_message_forms_only() {
        for command in ["/persona", "/PERSONA", " /persona 小鲸鱼", "/persona 会计 group:1", "/persona off group:1"] {
            assert!(super::is_persona_command(command), "{command:?}");
        }
        for ordinary in ["/personas", "persona 小鲸鱼", "/persona a b c", "请 /persona", ""] {
            assert!(!super::is_persona_command(ordinary), "{ordinary:?}");
        }
    }

    #[test]
    fn an_administrator_command_lists_and_switches_the_default_persona() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../backups/ticket 19 persona fixtures")
            .join(format!("command-{}-{}", std::process::id(), crate::parity_clock::now_ms()));
        let root = crate::install_root::development_root(root);
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token","ownerQQ":1,"socialV2":{"wake":{}}}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#).unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let created = crate::persona::create(&context, &serde_json::json!({"name": "会计", "core": "你是会计助手。"}), open).unwrap();
        crate::persona::approve(&context, &serde_json::json!({"id": created["id"], "version": 1}), open).unwrap();
        assert_eq!(super::execute(&context, "/persona", open), "默认人设：无；可用人设：会计");
        assert_eq!(super::execute(&context, "/persona 会计", open), "默认人设已切换为「会计」。");
        assert_eq!(crate::persona::load(&context).unwrap()["default"], "p1");
        assert_eq!(super::execute(&context, "/persona 不存在", open), "人设「不存在」不存在。");
        // The owner is re-checked before the change, not only before the reply.
        let moved = || Err((403, "administrator changed".to_string()));
        let before = std::fs::read(root.join("data/personas.json")).unwrap();
        assert_eq!(super::execute(&context, "/persona off group:1", &moved), "人设切换失败：administrator changed");
        assert_eq!(std::fs::read(root.join("data/personas.json")).unwrap(), before);
        let closing = || {
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
            super::private_authority(&context, "private:1", "1")
        };
        assert_eq!(super::execute(&context, "/persona off group:1", &closing), super::NOT_APPLICABLE);
        assert_eq!(std::fs::read(root.join("data/personas.json")).unwrap(), before);
        let before = std::fs::read(root.join("data/personas.json")).unwrap();
        assert_eq!(super::execute(&context, "/persona", open), super::NOT_APPLICABLE);
        assert_eq!(super::execute(&context, "/persona 会计", open), super::NOT_APPLICABLE);
        assert_eq!(std::fs::read(root.join("data/personas.json")).unwrap(), before, "closed-agent changes nothing");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persona_undo_command_refuses_a_status_without_acceptance() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../backups/ticket 19 persona fixtures")
            .join(format!("command-undo-{}-{}", std::process::id(), crate::parity_clock::now_ms()));
        let root = crate::install_root::development_root(root);
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token","ownerQQ":1,"socialV2":{"wake":{}}}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#).unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
        let created = crate::persona::create(&context, &serde_json::json!({"name": "小鲸鱼", "core": "你是小鲸鱼。", "notes": "原笔记。"}), open).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        crate::persona::approve(&context, &serde_json::json!({"id": pid, "version": 1}), open).unwrap();
        crate::persona::update(&context, &serde_json::json!({"id": pid, "notes": "自动笔记。"}), open).unwrap();
        crate::persona_suggestions::mutate_persona_suggestions(&context, |tx| {
            crate::evolution_store::insert_new_suggestion_tx(
                tx,
                serde_json::json!({
                    "personaId": pid,
                    "personaName": "小鲸鱼",
                    "conversation": "group:1",
                    "baseVersion": 1,
                    "part": "notes",
                    "proposedText": "自动笔记。",
                    "reason": "test",
                    "evidenceMessageIds": ["m1"],
                    "status": "applied",
                    "mode": "auto",
                    "appliedVersion": 2,
                    "previousActiveVersion": 1,
                    "createdAt": 1000
                }),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(super::is_persona_command("/persona undo ps1:activation-other"));
        let reply = super::execute(&context, "/persona undo ps1:activation-other", open);
        assert!(reply.contains("撤销人设自改建议失败"), "{reply}");
        assert_eq!(crate::persona::load(&context).unwrap()["personas"][&pid]["activeVersion"], 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persona_command_stays_private_only_even_when_group_rewrite_red_line_is_off() {
        let cfg = serde_json::json!({
            "ownerQQ": 7001,
            "rules": {
                "redLines": {
                    "noGroupRewriteOwnerOrPersona": false
                }
            }
        });
        assert!(super::is_persona_command_authorized(&cfg, "private:7001", "7001"));
        assert!(
            !super::is_persona_command_authorized(&cfg, "group:101", "7001"),
            "/persona must stay private-only regardless of noGroupRewriteOwnerOrPersona"
        );
    }
}
