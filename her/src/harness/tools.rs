//! Admission-scoped capabilities over HER's existing handlers, without ambient MCP sessions.
//! The turn's mode profile (`profile.rs`) decides which tools it may call.
use super::profile::Profile;
use crate::runtime::RuntimeContext;
use genai::chat::{Tool, ToolCall};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) const PERSONA_SUGGEST_EDIT: &str = "persona_suggest_edit";

pub(crate) fn persona_suggest_edit_definition() -> Value {
    json!({
        "name": PERSONA_SUGGEST_EDIT,
        "description": "对当前人设的可演化部分提出微调建议，必须引用你自己在当前人设生效对话中的发言编号作为依据。不可修改人设名、基础核心设定、失败提示或规则开关。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "part": {
                    "type": "string",
                    "description": "拟修改的人设字段（notes、core 中的补充段落、compact、names 或 traits）。"
                },
                "proposedText": {
                    "type": "string",
                    "description": "建议的新内容或补充文本。"
                },
                "reason": {
                    "type": "string",
                    "minLength": 1,
                    "description": "提出本次微调的原因。"
                },
                "evidenceMessageIds": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 20,
                    "items": {
                        "anyOf": [
                            {"type": "string", "minLength": 1},
                            {"type": "integer"}
                        ]
                    },
                    "description": "引用的你自己的消息编号列表。"
                },
                "problemTag": {
                    "type": "string",
                    "description": "可选的问题归类标签，用于串联同主题历史演化记录。"
                },
                "predictedOutcome": {
                    "type": "string",
                    "description": "可选的预期改进效果说明。"
                }
            },
            "required": ["part", "proposedText", "reason", "evidenceMessageIds"]
        }
    })
}

#[derive(Clone)]
pub struct Tools {
    definitions: Vec<Value>,
    authority: Option<Authority>,
    pub(super) interactions: Option<Arc<super::interactions::Mailbox>>,
    memory_store: super::TurnMemoryStore,
    /// The profile's mode prompt (#140) as the configuration read at capture holds it, model-view
    /// stripped; empty when none is set.
    mode_prompt: String,
    /// Target member QQ ID for a group `reminder:<id>` turn, defaulted onto `atUserId` when omitted.
    reminder_at_user_id: Option<i64>,
    /// Active `(route_id, model_id)` for the current step of the turn (`TurnStep::step`).
    ///
    /// Leaf lock order: holds only a short in-memory copy; NEVER acquire `social-v2.lock`,
    /// `personas.lock`, `evolution.db`, `conversations.db`,
    /// or perform `.await` / I/O while holding `active_route`.
    active_route: Arc<std::sync::Mutex<Option<(String, String)>>>,
}

#[derive(Clone)]
struct Authority {
    context: RuntimeContext,
    conversation: String,
    generation: String,
    token: String,
    /// The participation mode the pipeline admitted the turn under.
    mode: crate::config::Mode,
    profile: Profile,
}

// Only confirmed revocation cancels a turn; unreadable authority state stays a failure.
pub(super) enum CheckError {
    Revoked(&'static str),
    Unavailable(String),
}

impl From<CheckError> for String {
    fn from(error: CheckError) -> Self {
        match error {
            CheckError::Revoked(reason) => reason.into(),
            CheckError::Unavailable(reason) => reason,
        }
    }
}

impl Tools {
    /// Match console authority, including its mimic default for an absent mode.
    pub(crate) fn current_mode(context: &RuntimeContext) -> Result<crate::config::Mode, String> {
        crate::social_state::mode_checked(context).map_err(|e| e.to_string())
    }

    /// Capture the tools of a turn the pipeline admitted under `mode`. Refused: a mode the harness
    /// does not run, a conversation no mode profile serves, and a current mode, owner or
    /// conversation authority other than the admitted one.
    pub fn capture(
        context: &RuntimeContext,
        cfg: &Value,
        mode: crate::config::Mode,
        conversation: &str,
        generation: &str,
    ) -> Result<Self, String> {
        if !crate::turn_engine::Adapter::Harness.supports(mode) {
            return Err(crate::turn_engine::UNSUPPORTED_MODE.into());
        }
        let profile = Profile::of_conversation(cfg, mode, conversation)
            .ok_or("harness has no tool menu for this conversation in this mode")?;
        let token = crate::social_state::token(context, conversation)?
            .ok_or("harness tool authority is unavailable")?;
        let authority = Authority {
            context: context.clone(),
            conversation: conversation.into(),
            generation: generation.into(),
            token,
            mode,
            profile,
        };
        authority.check().map_err(String::from)?;
        // #140: read from the settings store with this turn's configuration, so an edit is in
        // effect from the next turn under the prompt text and credential checks.
        let mode_prompt = profile
            .prompt_key()
            .map(|key| crate::prompt_text::model_text(context, cfg, key).trim().to_string())
            .unwrap_or_default();
        Ok(Self {
            definitions: definitions_for_context(Some(context), cfg, profile, conversation),
            authority: Some(authority),
            interactions: None,
            memory_store: super::TurnMemoryStore::new(),
            mode_prompt,
            reminder_at_user_id: None,
            active_route: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    pub(super) fn set_active_route(&self, route_id: &str, model_id: &str) {
        *self.active_route.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((route_id.to_string(), model_id.to_string()));
    }

    fn active_route(&self) -> Option<(String, String)> {
        self.active_route
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn with_interactions(mut self, mailbox: Option<Arc<super::interactions::Mailbox>>) -> Self {
        self.interactions = mailbox;
        self
    }

    pub(crate) fn with_memory_store(mut self, memory_store: super::TurnMemoryStore) -> Self {
        self.memory_store = memory_store;
        self
    }

    pub(crate) fn with_reminder_target(mut self, user_id: Option<i64>) -> Self {
        self.reminder_at_user_id = user_id;
        self
    }

    pub(super) fn memory_store(&self) -> super::TurnMemoryStore {
        self.memory_store.clone()
    }

    pub(super) fn handles_interaction(&self, name: &str) -> bool {
        matches!(name, super::interactions::ASK | super::interactions::GROUP_SEND)
            && self.authority.as_ref().is_some_and(|authority| authority.profile == Profile::ClosedAgent)
    }

    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            definitions: Vec::new(),
            authority: None,
            interactions: None,
            memory_store: super::TurnMemoryStore::new(),
            mode_prompt: String::new(),
            reminder_at_user_id: None,
            active_route: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub(super) fn definitions(&self) -> &[Value] {
        &self.definitions
    }

    pub(super) fn check(&self) -> Result<(), CheckError> {
        self.authority
            .as_ref()
            .map(Authority::check)
            .unwrap_or(Ok(()))
    }

    pub(super) fn revoke(&self) -> Result<Option<String>, String> {
        match &self.authority {
            Some(a) => crate::social_state::revoke(&a.context, &a.conversation, &a.token)
                .map_err(String::from),
            None => Ok(None),
        }
    }

    pub(super) fn pause(&self, turn: &str, reason: &str, detail: &str) -> Result<(), String> {
        let revoked = self.revoke();
        if let Some(a) = &self.authority {
            crate::turn_ledger::Recorder::attach(&a.context, turn, &a.conversation)
                .unknown(reason, detail)?;
        }
        revoked.map(|_| ())
    }

    /// The captured mode survives profile redaction and cannot be selected by a preset name.
    pub(super) fn admitted_mode(&self) -> Option<crate::config::Mode> {
        self.authority.as_ref().map(|a| a.mode)
    }

    pub(super) fn matches(&self, conversation: &str, generation: &str) -> bool {
        self.authority
            .as_ref()
            .is_none_or(|a| a.conversation == conversation && a.generation == generation)
    }

    /// The turn's system message: the profile's mode prompt, a blank line and the tool session
    /// line; the session line alone while no mode prompt is set.
    pub(super) fn instruction(&self) -> String {
        let Some(authority) = &self.authority else {
            return String::new();
        };
        let session = session_instruction(&authority.conversation);
        if self.mode_prompt.is_empty() {
            session
        } else {
            format!("{}\n\n{session}", self.mode_prompt)
        }
    }

    /// The tools offered to the next model request: the captured menu, narrowed by the current
    /// authority (mode, allow-list, owner, token) and tool switches. The harness asks before every
    /// model request, so a switch turned off mid-turn leaves the menu before the next request; a
    /// switch turned back on restores only a tool the turn captured.
    pub(super) fn model_tools(&self) -> Result<Vec<Tool>, CheckError> {
        let current = match &self.authority {
            Some(authority) => {
                authority.check()?;
                let cfg = authority
                    .context
                    .load_config()
                    .map_err(|reason| CheckError::Unavailable(reason.into()))?;
                Some(definitions_for_context(Some(&authority.context), &cfg, authority.profile, &authority.conversation))
            }
            None => None,
        };
        Ok(self
            .definitions
            .iter()
            .filter_map(|captured| match &current {
                Some(current) => current.iter().find(|tool| tool["name"] == captured["name"]),
                None => Some(captured),
            })
            .map(|d| {
                Tool::new(d["name"].as_str().unwrap_or_default())
                    .with_description(d["description"].as_str().unwrap_or_default())
                    .with_schema(d["inputSchema"].clone())
            })
            .collect())
    }

    /// Validate the captured schema and authority before recording the start intent.
    pub(super) fn prepare(&self, call: &ToolCall) -> Result<Value, Value> {
        let mut args = crate::mcp::prepare_call(
            &call.fn_name,
            Some(&call.fn_arguments),
            &self.definitions,
        )?;
        let Some(authority) = &self.authority else {
            return Err(error("tool authority is unavailable"));
        };
        let current = match authority.check() {
            Ok(()) => authority.context.load_config().map_err(|reason| {
                error(&format!("tool runtime state is unavailable: {reason}"))
            })?,
            Err(CheckError::Unavailable(reason)) => {
                return Err(error(&format!("tool runtime state is unavailable: {reason}")));
            }
            Err(CheckError::Revoked(_)) => return Err(error("tool authority changed")),
        };
        if !definitions_for_context(Some(&authority.context), &current, authority.profile, &authority.conversation)
            .iter()
            .any(|d| d["name"] == call.fn_name)
        {
            return Err(error("tool is no longer enabled"));
        }
        if self.handles_interaction(&call.fn_name) && call.fn_arguments.as_object().is_some_and(|provided| {
            provided.keys().any(|key| args.get(key).is_none())
        }) {
            return Err(error("Unsupported owner interaction argument."));
        }
        // Validate before applying defaults, as the MCP server does. Never consult QQ_SESSION_*.
        let definition = self
            .definitions
            .iter()
            .find(|d| d["name"] == call.fn_name)
            .unwrap();
        for (field, bound) in [
            ("key", &authority.conversation),
            ("token", &authority.token),
        ] {
            if definition["inputSchema"]["properties"].get(field).is_some() {
                if field == "token"
                    && authority.profile == Profile::ClosedAgent
                    && call.fn_name == "qq_get_message_images"
                    && !args
                        .get(field)
                        .is_some_and(|v| v.as_str().is_some_and(|v| !v.is_empty()))
                {
                    // Like the MCP route, omitted image tokens retain closed-agent access.
                    // The admitted generation is still checked before dispatch.
                    continue;
                }
                if args[field]
                    .as_str()
                    .is_some_and(|v| !v.is_empty() && v != bound)
                {
                    return Err(error(
                        "tool session does not match the admitted conversation",
                    ));
                }
                args[field] = json!(bound);
            }
        }
        if let Some(uid) = self.reminder_at_user_id {
            if matches!(
                call.fn_name.as_str(),
                "qq_send_message" | "qq_send_group_message" | "qq_reply" | "qq_send_sticker"
            ) && args.get("atUserId").is_none_or(Value::is_null)
            {
                args["atUserId"] = json!(uid);
            }
        }
        Ok(args)
    }

    /// Recheck after scheduling the blocking worker; QQ effects also reauthorize in the console.
    pub(super) fn dispatch(&self, call: &ToolCall, args: &Value) -> Value {
        let Some(authority) = &self.authority else {
            return error("tool authority is unavailable");
        };
        // Use the same gate as mode, token and settings writers. Wait first, then recheck the turn.
        let reminder = super::reminders::NAMES.contains(&call.fn_name.as_str());
        let _gate = if reminder {
            match crate::social_state::acquire_config_gate(&authority.context) {
                Ok(gate) => gate,
                Err(_) => return error("暂时无法处理提醒，请稍后再试"),
            }
        } else {
            None
        };
        if authority.check().is_err() {
            return error("tool authority changed");
        }
        let Ok(cfg) = authority.context.load_config() else {
            return error("tool authority changed");
        };
        if !definitions_for_context(Some(&authority.context), &cfg, authority.profile, &authority.conversation)
            .iter()
            .any(|d| d["name"] == call.fn_name)
        {
            return error("tool is no longer enabled");
        }
        if reminder {
            return super::reminders::dispatch(
                &authority.context,
                &cfg,
                &authority.conversation,
                &call.fn_name,
                args,
            );
        }
        if call.fn_name == PERSONA_SUGGEST_EDIT {
            let active = self.active_route();
            return match crate::persona_suggestions::submit_from_tool_with_route(
                &authority.context,
                &cfg,
                &authority.conversation,
                args,
                active.as_ref().map(|(r, m)| (r.as_str(), m.as_str())),
            ) {
                Ok(payload) => text(&payload.to_string(), false),
                Err(msg) => error(&msg),
            };
        }
        match call.fn_name.as_str() {
            "web_search" | "web_fetch" | "snowluma_status" => {
                crate::aux_mcp::call_tool(&call.fn_name, args, &authority.context)
            }
            "memory_write" | "memory_search" | "memory_index" | "memory_forget" | "memory_acl" => {
                crate::mcp::call_prepared_recorded_with_store(
                    &call.fn_name,
                    args,
                    &authority.context,
                    &cfg,
                    &self.memory_store,
                )
            }
            _ => crate::mcp::call_prepared_recorded(&call.fn_name, args, &authority.context),
        }
    }
}

impl Authority {
    /// The current mode, allow-list, owner (through the profile) and token must all still be the
    /// admitted ones.
    fn check(&self) -> Result<(), CheckError> {
        let cfg = self
            .context
            .load_config()
            .map_err(|reason| CheckError::Unavailable(reason.into()))?;
        let mode = Tools::current_mode(&self.context).map_err(CheckError::Unavailable)?;
        let allowed = if mode == crate::config::Mode::Mimic {
            crate::social_state::inbound_admitted(&cfg, &self.conversation)
                && crate::config::social_v2_enabled(&cfg)
                && self.context.read_social_state().map_err(CheckError::Unavailable)?["paused"] != true
        } else {
            crate::chat::allowed_in_mode(&cfg, mode, &self.conversation)
        };
        if mode != self.mode
            || !allowed
            || Profile::of_conversation(&cfg, mode, &self.conversation) != Some(self.profile)
        {
            return Err(CheckError::Revoked(
                "harness conversation authority changed",
            ));
        }
        let token = crate::social_state::token(&self.context, &self.conversation)
            .map_err(|e| CheckError::Unavailable(e.to_string()))?;
        if token.as_deref() != Some(&self.token)
            || crate::social_state::generation(&self.token) != self.generation
        {
            return Err(CheckError::Revoked(
                "harness conversation generation changed",
            ));
        }
        Ok(())
    }
}

/// The definitions of `profile`'s menu that `cfg` registers, in registration order: a tool the
/// configuration switches off (#153) drops out of every menu, the direct-send switches included.
#[cfg_attr(not(test), allow(dead_code))]
fn definitions(cfg: &Value, profile: Profile, conversation: &str) -> Vec<Value> {
    definitions_for_context(None, cfg, profile, conversation)
}

fn definitions_for_context(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    profile: Profile,
    conversation: &str,
) -> Vec<Value> {
    let mut tools = crate::mcp::tool_list(cfg)["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    tools.extend(crate::aux_mcp::tool_list());
    tools.push(super::interactions::question_definition());
    tools.extend(super::reminders::definitions());
    tools.push(persona_suggest_edit_definition());
    tools
        .into_iter()
        .filter(|d| {
            d["name"].as_str().is_some_and(|name| {
                profile.allows_tool_for_runtime(context, cfg, Some(conversation), name)
            })
        })
        .map(|mut definition| {
            if matches!(profile, Profile::Reserved2 | Profile::Reserved2Owner)
                && definition["inputSchema"]["properties"]["token"].is_object()
            {
                definition["inputSchema"]["properties"]["token"]["description"] =
                    json!("Use an empty string. The bridge binds the token to this turn.");
            }
            if profile == Profile::ClosedAgent && definition["name"] == super::interactions::GROUP_SEND {
                super::interactions::group_definition(definition)
            } else {
                definition
            }
        })
        .collect()
}

pub(super) fn error(reason: &str) -> Value {
    text(reason, true)
}

pub(super) fn text(reason: &str, is_error: bool) -> Value {
    json!({"content":[{"type":"text","text":reason}],"isError":is_error})
}

/// The system line of an admitted harness turn; the model reads it.
pub(crate) fn session_instruction(conversation: &str) -> String {
    format!("Tool session: {conversation}. For tools with key/token fields, use this key and an empty token string; the bridge binds it to this turn. A successful QQ send tool already delivers the reply.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER_KEY: &str = "private:8808";
    const GROUP_KEY: &str = "group:420042";

    /// A selected runtime: owner 8808, group 420042 and the owner's private chat allowed.
    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(label: &str, mode: &str) -> Self {
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-160-{label}-{}",
                crate::turn_ledger::mint_id("")
            )));
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let cfg = json!({
                "ownerQQ": 8808, "consoleToken": "synthetic-console-token-160",
                "allow": {"groups": [420042], "private": [8808]}
            });
            std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
            std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:43161","model":"http://127.0.0.1:43162","onebot":"http://127.0.0.1:43163"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let fixture = Self { root, context };
            fixture.set_mode(mode);
            fixture
        }

        fn set_mode(&self, mode: &str) {
            std::fs::write(
                self.root.join("data/mode.json"),
                json!({ "mode": mode }).to_string(),
            )
            .unwrap();
        }

        fn edit_config(&self, edit: impl FnOnce(&mut Value)) {
            let path = self.root.join("config/config.json");
            let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            edit(&mut cfg);
            std::fs::write(path, cfg.to_string()).unwrap();
        }

        /// The conversation's generation, minting its agent token when it has none.
        fn generation(&self, conversation: &str) -> String {
            let token =
                crate::social_state::ensure_or_rotate(&self.context, conversation, false)
                    .unwrap();
            crate::social_state::generation(&token)
        }

        fn capture(&self, mode: crate::config::Mode, conversation: &str) -> Result<Tools, String> {
            let generation = self.generation(conversation);
            let cfg = self.context.load_config().map_err(str::to_string)?;
            Tools::capture(&self.context, &cfg, mode, conversation, &generation)
        }
    }

    fn names(definitions: &[Value]) -> Vec<&str> {
        definitions
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect()
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            call_id: format!("call-{name}"),
            fn_name: name.into(),
            fn_arguments: arguments,
            thought_signatures: None,
        }
    }

    fn refusal_text(outcome: &Value) -> String {
        assert_eq!(outcome["isError"], true, "{outcome}");
        outcome["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn reminder_call(tools: &Tools, name: &str, args: Value) -> Value {
        let call = call(name, args);
        match tools.prepare(&call) {
            Ok(prepared) => tools.dispatch(&call, &prepared),
            Err(outcome) => outcome,
        }
    }

    fn reminder_payload(outcome: Value) -> Value {
        assert_eq!(outcome["isError"], false, "{outcome}");
        serde_json::from_str(outcome["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn reminder_tools_manage_the_admitted_private_conversation() {
        let fixture = Fixture::new("reminder-tools", "reserved2");
        fixture.edit_config(|cfg| cfg["time"] = json!({"zone": "Asia/Shanghai"}));
        let tools = fixture.capture(crate::config::Mode::Mimic, OWNER_KEY).unwrap();
        let next_day = crate::parity_clock::now_ms() + 86_400_000;
        let local =
            crate::local_time::at(next_day, &jiff::tz::TimeZone::get("Asia/Shanghai").unwrap());
        let wall = format!("{}", local.strftime("%Y-%m-%dT%H:%M"));
        let created = reminder_payload(reminder_call(
            &tools,
            "reminder_create",
            json!({
                "text": " 喝水 ", "localAt": wall, "conversation": GROUP_KEY
            }),
        ));
        let id = &created["item"]["id"];
        assert_eq!(created["item"]["conversation"], OWNER_KEY);
        assert_eq!(
            created["item"]["nextAt"],
            next_day.div_euclid(60_000) * 60_000
        );
        assert_eq!(created["item"]["text"], "喝水");

        let changed = reminder_payload(reminder_call(
            &tools,
            "reminder_change",
            json!({
                "id": id, "text": "喝茶", "repeat": {"kind": "every", "minutes": 60}
            }),
        ));
        let listed = reminder_payload(reminder_call(&tools, "reminder_list", json!({})));
        assert_eq!(listed["items"], json!([changed["item"]]));
        assert_eq!(listed["items"][0]["text"], "喝茶");

        let cancelled =
            reminder_payload(reminder_call(&tools, "reminder_cancel", json!({"id": id})));
        assert_eq!(cancelled["item"]["status"], "cancelled");
        let listed = reminder_payload(reminder_call(&tools, "reminder_list", json!({})));
        assert_eq!(listed["items"], json!([]));
    }

    #[test]
    fn reminder_tools_persist_and_render_target_member_fields() {
        let fixture = Fixture::new("reminder-target-member", "reserved2");
        let tools = fixture.capture(crate::config::Mode::Mimic, OWNER_KEY).unwrap();
        let at = crate::parity_clock::now_ms() + 3_600_000;
        let created = reminder_payload(reminder_call(
            &tools,
            "reminder_create",
            json!({
                "text": "记得交周报",
                "at": at,
                "targetName": "小张"
            }),
        ));
        assert_eq!(created["item"]["targetName"], "小张");
        let id = created["item"]["id"].as_str().unwrap();
        let rendered = crate::schedule::reminder_line(&fixture.context, &format!("reminder:{id}"));
        assert!(
            rendered.contains("小张") && rendered.contains("记得交周报"),
            "rendered reminder line must include target member info: {rendered}"
        );
    }

    #[test]
    fn group_reminder_writes_require_approval() {
        use crate::schedule::{Creator, NewItem, Repeat, ScheduleStore};

        let fixture = Fixture::new("group-reminders", "reserved2");
        fixture.edit_config(|cfg| cfg["reminders"] = json!({"maxPerConversation": 2}));
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let now = crate::parity_clock::now_ms();
        let at = now + 3_600_000;
        let existing = ScheduleStore::new(&fixture.context)
            .create(
                NewItem {
                    creator: Creator::Her,
                    conversation: GROUP_KEY.into(),
                    text: "喝茶".into(),
                    at,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();
        for (name, args) in [
            ("reminder_create", json!({"text": "喝水", "at": at, "targetUserId": "1001", "targetName": "小李"})),
            (
                "reminder_change",
                json!({"id": existing.id, "text": "换绿茶"}),
            ),
        ] {
            let outcome = reminder_call(&tools, name, args);
            assert_eq!(outcome["isError"], false, "expected pending approval, got: {outcome}");
            let payload = reminder_payload(outcome);
            assert_eq!(payload["pending"], true, "{payload}");
            assert!(payload["requestId"].as_str().is_some_and(|s| !s.is_empty()), "{payload}");
        }
        // Neither pending create nor pending change has activated/applied yet.
        let listed = reminder_payload(reminder_call(&tools, "reminder_list", json!({})));
        assert_eq!(listed["items"], json!([existing]));
        // Capacity counts existing + pending create (1 + 1 = 2), so a third create is refused.
        let over = reminder_call(&tools, "reminder_create", json!({"text": "超限", "at": at}));
        assert_eq!(over["isError"], true);
        assert_eq!(over["content"][0]["text"], "本会话的提醒已达上限（2 条）");
    }

    /// Check the profile table and the offered private-chat tools with and without an owner.
    fn assert_menu(profile: Profile, expected: &[&str]) {
        let mut cfg = json!({
            "socialV2": {
                "voice": {"enabled": true, "tts": {"enabled": true}},
                "tools": {"sendVoice": true, "setStickerRemark": true}
            }
        });
        assert_eq!(profile.menu(), expected, "{profile:?} table");
        let private_menu: Vec<_> = expected
            .iter()
            .copied()
            .filter(|name| {
                !matches!(profile, Profile::Reserved2 | Profile::Reserved2Owner)
                    || !matches!(*name, "qq_send_group_message" | "qq_reply" | "qq_send_burst")
            })
            .collect();
        let without_owner: Vec<_> = private_menu
            .iter()
            .copied()
            .filter(|name| !matches!(*name, "memory_acl" | "settings_get" | "settings_set"))
            .collect();
        assert_eq!(
            names(&definitions(&cfg, profile, OWNER_KEY)),
            without_owner,
            "{profile:?} offered without an owner"
        );
        cfg["ownerQQ"] = json!(8808);
        assert_eq!(
            names(&definitions(&cfg, profile, OWNER_KEY)),
            private_menu,
            "{profile:?} offered to the configured owner"
        );
    }

    #[test]
    fn menu_chat_lists_the_exact_tools_of_groups_and_other_private_chats() {
        assert_menu(
            Profile::Chat,
            &[
                "qq_status",
                "memory_write",
                "memory_search",
                "memory_index",
                "memory_forget",
                "web_search",
                "web_fetch",
                "snowluma_status",
                "persona_suggest_edit",
            ],
        );
    }

    #[test]
    fn menu_owner_private_lists_the_exact_tools_of_the_owner_chat_in_chat_mode() {
        assert_menu(
            Profile::OwnerPrivate,
            &[
                "qq_status",
                "memory_write",
                "memory_search",
                "memory_index",
                "memory_forget",
                "memory_acl",
                "settings_get",
                "settings_set",
                "web_search",
                "web_fetch",
                "snowluma_status",
                "persona_suggest_edit",
            ],
        );
    }

    #[test]
    fn menu_closed_agent_lists_the_exact_tools_of_the_admin_agent() {
        assert_menu(
            Profile::ClosedAgent,
            &[
                "qq_status",
                "qq_list_groups",
                "qq_get_group_members",
                "qq_get_group_history",
                "qq_send_group_message",
                "qq_send_private_message",
                "qq_get_message_images",
                "memory_write",
                "memory_search",
                "memory_index",
                "memory_forget",
                "memory_acl",
                "settings_get",
                "settings_set",
                "web_search",
                "web_fetch",
                "snowluma_status",
                "ask_owner",
            ],
        );
    }

    #[test]
    fn menu_reserved2_lists_the_exact_tools_of_groups_and_other_private_chats() {
        assert_menu(
            Profile::Reserved2,
            &[
                "qq_status",
                "qq_send_group_message",
                "qq_reply",
                "qq_send_private_message",
                "qq_get_prompt",
                "qq_get_unread_messages",
                "qq_get_recent_messages",
                "qq_social_state",
                "qq_mark_read",
                "qq_set_wake_config",
                "qq_send_burst",
                "qq_send_message",
                "qq_send_poke",
                "qq_wait_for_messages",
                "qq_report_feedback",
                "qq_get_my_recent_messages",
                "qq_get_message_detail",
                "qq_get_active_members",
                "qq_memory_append",
                "qq_memory_query",
                "qq_memory_remove",
                "qq_memory_clear",
                "qq_slang_query",
                "qq_slang_submit",
                "qq_get_message_images",
                "qq_list_stickers",
                "qq_get_sticker_image",
                "qq_send_sticker",
                "qq_collect_sticker",
                "qq_send_voice",
                "qq_list_voices",
                "qq_say_voice",
                "qq_get_self_image",
                "qq_sticker_note",
                "qq_set_sticker_remark",
                "qq_get_forward_msg",
                "memory_write",
                "memory_search",
                "memory_index",
                "memory_forget",
                "web_search",
                "web_fetch",
                "snowluma_status",
                "reminder_create",
                "reminder_list",
                "reminder_change",
                "reminder_cancel",
                "persona_suggest_edit",
            ],
        );
    }

    #[test]
    fn menu_reserved2_owner_lists_the_exact_tools_of_the_owner_chat_in_reserved2() {
        assert_menu(
            Profile::Reserved2Owner,
            &[
                "qq_status",
                "qq_send_group_message",
                "qq_reply",
                "qq_send_private_message",
                "qq_get_prompt",
                "qq_get_unread_messages",
                "qq_get_recent_messages",
                "qq_social_state",
                "qq_mark_read",
                "qq_set_wake_config",
                "qq_send_burst",
                "qq_send_message",
                "qq_send_poke",
                "qq_wait_for_messages",
                "qq_report_feedback",
                "qq_get_my_recent_messages",
                "qq_get_message_detail",
                "qq_get_active_members",
                "qq_memory_append",
                "qq_memory_query",
                "qq_memory_remove",
                "qq_memory_clear",
                "qq_slang_query",
                "qq_slang_submit",
                "qq_get_message_images",
                "qq_list_stickers",
                "qq_get_sticker_image",
                "qq_send_sticker",
                "qq_collect_sticker",
                "qq_send_voice",
                "qq_list_voices",
                "qq_say_voice",
                "qq_get_self_image",
                "qq_sticker_note",
                "qq_set_sticker_remark",
                "qq_get_forward_msg",
                "memory_write",
                "memory_search",
                "memory_index",
                "memory_forget",
                "memory_acl",
                "settings_get",
                "settings_set",
                "web_search",
                "web_fetch",
                "snowluma_status",
                "reminder_create",
                "reminder_list",
                "reminder_change",
                "reminder_cancel",
                "persona_suggest_edit",
            ],
        );
    }

    #[test]
    fn reserved2_menu_matches_console_targets_and_media_defaults() {
        for (profile, key) in [
            (Profile::Reserved2, GROUP_KEY),
            (Profile::Reserved2, "private:42"),
            (Profile::Reserved2Owner, OWNER_KEY),
        ] {
            let defaults = definitions(&json!({}), profile, key);
            let defaults = names(&defaults);
            assert_eq!(defaults.contains(&"qq_send_private_message"), key.starts_with("private:"), "private send must match the conversation kind");
            assert_eq!(defaults.contains(&"qq_send_group_message"), key.starts_with("group:"), "group send must match the conversation kind");
            assert_eq!(defaults.contains(&"qq_reply"), key.starts_with("group:"), "direct reply must match the conversation kind");
            for tool in ["qq_send_voice", "qq_list_voices", "qq_say_voice", "qq_set_sticker_remark"] {
                assert!(!defaults.contains(&tool), "{tool} must default off");
            }
            let enabled = definitions(&json!({"socialV2":{"voice":{"enabled":true},"tools":{"sendVoice":true,"setStickerRemark":true}}}), profile, key);
            for tool in ["qq_send_voice", "qq_list_voices", "qq_set_sticker_remark"] {
                assert!(names(&enabled).contains(&tool), "{tool} must be offered when enabled");
            }
            assert!(!names(&enabled).contains(&"qq_say_voice"), "qq_say_voice must stay off until TTS is opted in");
            let tts_enabled = definitions(&json!({"socialV2":{"voice":{"enabled":true,"tts":{"enabled":true}},"tools":{"sendVoice":true,"setStickerRemark":true}}}), profile, key);
            assert!(names(&tts_enabled).contains(&"qq_say_voice"), "qq_say_voice must be offered when TTS is enabled");
            let no_voice = definitions(&json!({"socialV2":{"tools":{"sendVoice":true},"voice":{"tts":{"enabled":true}}}}), profile, key);
            assert!(!names(&no_voice).contains(&"qq_send_voice"), "the voice channel also requires voice.enabled");
            assert!(!names(&no_voice).contains(&"qq_say_voice"), "qq_say_voice also requires voice.enabled");
        }
    }

    #[test]
    fn menu_digest_offers_no_tool() {
        assert_menu(Profile::Digest, &[]);
    }

    #[test]
    fn menu_slang_learner_offers_only_the_read_only_web_tools() {
        assert_menu(Profile::SlangLearner, &["web_search", "web_fetch"]);
    }

    #[test]
    fn menu_no_profile_offers_a_dsh_local_tool_and_only_owner_profiles_offer_acl_or_settings() {
        let all = [
            Profile::Chat,
            Profile::OwnerPrivate,
            Profile::ClosedAgent,
            Profile::Reserved2,
            Profile::Reserved2Owner,
            Profile::Digest,
            Profile::SlangLearner,
        ];
        for profile in all {
            for name in profile.menu() {
                assert!(
                    name.starts_with("qq_")
                        || name.starts_with("memory_")
                        || name.starts_with("settings_")
                        || (profile == Profile::ClosedAgent && *name == "ask_owner")
                        || (matches!(profile, Profile::Reserved2 | Profile::Reserved2Owner)
                            && super::super::reminders::NAMES.contains(name))
                        || (matches!(
                            profile,
                            Profile::Chat
                                | Profile::OwnerPrivate
                                | Profile::Reserved2
                                | Profile::Reserved2Owner
                        ) && *name == PERSONA_SUGGEST_EDIT)
                        || ["web_search", "web_fetch", "snowluma_status"].contains(name),
                    "{profile:?} offers {name}"
                );
            }
            for local in [
                "bash",
                "pwsh",
                "read",
                "read_image",
                "write",
                "edit",
                "str_replace_editor",
                "glob",
                "grep",
                "load_workspace_dependencies",
                "subagent",
                "subagent_codex",
                "plugin_manager",
                "read_mcp_resource",
                "schedule_create",
                "ask_user_question",
                "todo_write",
            ] {
                assert!(!profile.menu().contains(&local), "{profile:?} offers {local}");
            }
            let owner = matches!(
                profile,
                Profile::OwnerPrivate | Profile::ClosedAgent | Profile::Reserved2Owner
            );
            for owner_only in ["memory_acl", "settings_get", "settings_set"] {
                assert_eq!(
                    profile.menu().contains(&owner_only),
                    owner,
                    "{profile:?} and {owner_only}"
                );
            }
        }
    }

    #[test]
    fn menu_profile_follows_the_admitted_mode_and_the_configured_owner() {
        use crate::config::Mode;
        let cfg = json!({"ownerQQ": 8808});
        for (mode, conversation, expected) in [
            (Mode::ChatOnly, GROUP_KEY, Some(Profile::Chat)),
            (Mode::ChatOnly, "private:7707", Some(Profile::Chat)),
            (Mode::ChatOnly, OWNER_KEY, Some(Profile::OwnerPrivate)),
            (Mode::ClosedAgent, OWNER_KEY, Some(Profile::ClosedAgent)),
            (Mode::ClosedAgent, GROUP_KEY, None),
            (Mode::ClosedAgent, "private:7707", None),
            (Mode::Mimic, GROUP_KEY, Some(Profile::Reserved2)),
            (Mode::Mimic, OWNER_KEY, Some(Profile::Reserved2Owner)),
        ] {
            assert_eq!(
                Profile::of_conversation(&cfg, mode, conversation),
                expected,
                "{mode} {conversation}"
            );
        }
        assert_eq!(
            Profile::of_conversation(&json!({}), Mode::ChatOnly, OWNER_KEY),
            Some(Profile::Chat),
            "without a configured owner nobody gets an owner menu"
        );
    }

    #[test]
    fn menu_capture_refuses_another_mode_an_unserved_mode_or_conversation_and_an_unreadable_mode() {
        use crate::config::Mode;
        let fixture = Fixture::new("capture", "closed-agent");
        let refused = |mode: Mode, conversation: &str| {
            fixture
                .capture(mode, conversation)
                .err()
                .unwrap_or_else(|| panic!("{mode} {conversation} was captured"))
        };
        assert_eq!(
            refused(Mode::ChatOnly, OWNER_KEY),
            "harness conversation authority changed",
            "admitted as chat while the runtime is in closed-agent"
        );
        assert_eq!(
            refused(Mode::ClosedAgent, GROUP_KEY),
            "harness has no tool menu for this conversation in this mode"
        );
        fixture.set_mode("reserved2");
        assert!(fixture.capture(Mode::Mimic, GROUP_KEY).is_ok());
        std::fs::write(fixture.root.join("data/mode.json"), "not json").unwrap();
        assert_eq!(
            refused(Mode::ChatOnly, GROUP_KEY),
            "runtime mode is invalid",
            "an unreadable mode never widens the menu"
        );
        std::fs::remove_file(fixture.root.join("data/mode.json")).unwrap();
        assert_eq!(
            refused(Mode::ChatOnly, GROUP_KEY),
            "harness conversation authority changed",
            "the missing-file default does not admit a chat turn"
        );
        fixture.set_mode("chat");
        let chat = fixture.capture(Mode::ChatOnly, GROUP_KEY).unwrap();
        assert_eq!(names(chat.definitions()), Profile::Chat.menu());
    }

    #[test]
    fn ticket159_reserved2_harness_uses_the_console_missing_mode_default() {
        let fixture = Fixture::new("missing-mode", "chat");
        std::fs::remove_file(fixture.root.join("data/mode.json")).unwrap();
        assert!(fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).is_ok(),
            "harness tools must admit the console's mimic missing-mode default");
    }

    #[test]
    fn menu_off_menu_and_dsh_tool_names_are_refused_before_any_effect() {
        let fixture = Fixture::new("off-menu", "chat");
        let tools = fixture.capture(crate::config::Mode::ChatOnly, GROUP_KEY).unwrap();
        for name in [
            "qq_send_group_message",
            "qq_reply",
            "qq_send_private_message",
            "qq_get_group_history",
            "qq_send_message",
            "qq_get_message_images",
            "memory_acl",
            "settings_set",
            "bash",
            "read",
            "plugin_manager",
            "ask_user_question",
            "todo_write",
            "mcp__snowluma__qq_status",
            "QQ_STATUS",
            "qq_status ",
            "",
        ] {
            let refusal = tools.prepare(&call(name, json!({}))).unwrap_err();
            assert_eq!(
                refusal_text(&refusal),
                format!("MCP error -32602: Tool {name} not found")
            );
            // Dispatch rechecks the menu itself: a call that skipped `prepare` has no effect either.
            assert_eq!(
                refusal_text(&tools.dispatch(&call(name, json!({})), &json!({}))),
                "tool is no longer enabled"
            );
        }
        assert!(
            tools.prepare(&call("qq_status", json!({}))).is_ok(),
            "the menu's own tools still pass"
        );
    }

    #[test]
    fn menu_a_mode_transition_revokes_the_admitted_tools_and_the_next_turn_gets_the_new_menu() {
        use crate::config::Mode;
        let fixture = Fixture::new("transition", "chat");
        let chat = fixture.capture(Mode::ChatOnly, OWNER_KEY).unwrap();
        assert_eq!(names(chat.definitions()), Profile::OwnerPrivate.menu());
        // Written directly, without the console's token rotation: the mode check alone revokes.
        fixture.set_mode("closed-agent");
        assert!(matches!(chat.check(), Err(CheckError::Revoked(_))));
        let status = call("qq_status", json!({}));
        assert_eq!(
            refusal_text(&chat.prepare(&status).unwrap_err()),
            "tool authority changed"
        );
        assert_eq!(
            refusal_text(&chat.dispatch(&status, &json!({}))),
            "tool authority changed"
        );
        let admin = fixture.capture(Mode::ClosedAgent, OWNER_KEY).unwrap();
        assert_eq!(names(admin.definitions()), Profile::ClosedAgent.menu());
        fixture.set_mode("chat");
        let send = call(
            "qq_send_private_message",
            json!({"userId": 8808, "message": "must not send"}),
        );
        assert_eq!(
            refusal_text(&admin.prepare(&send).unwrap_err()),
            "tool authority changed"
        );
        let next = fixture.capture(Mode::ChatOnly, OWNER_KEY).unwrap();
        assert_eq!(names(next.definitions()), Profile::OwnerPrivate.menu());
    }

    #[test]
    fn menu_an_owner_change_mid_turn_revokes_the_owner_menu() {
        let fixture = Fixture::new("owner-change", "chat");
        let owner = fixture.capture(crate::config::Mode::ChatOnly, OWNER_KEY).unwrap();
        let settings = call("settings_get", json!({"key": OWNER_KEY, "token": ""}));
        assert!(owner.prepare(&settings).is_ok());
        fixture.edit_config(|cfg| cfg["ownerQQ"] = json!(7707));
        assert!(matches!(owner.check(), Err(CheckError::Revoked(_))));
        assert_eq!(
            refusal_text(&owner.prepare(&settings).unwrap_err()),
            "tool authority changed"
        );
        let demoted = fixture.capture(crate::config::Mode::ChatOnly, OWNER_KEY).unwrap();
        assert_eq!(names(demoted.definitions()), Profile::Chat.menu());
    }

    #[test]
    fn menu_a_switched_off_tool_leaves_the_menu_for_the_next_call_and_the_next_turn() {
        let fixture = Fixture::new("switch", "closed-agent");
        let admin = fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap();
        assert_eq!(names(admin.definitions()), Profile::ClosedAgent.menu());
        fixture.edit_config(|cfg| cfg["socialV2"] = json!({"tools": {"getImages": false}}));
        let images = call(
            "qq_get_message_images",
            json!({"key": OWNER_KEY, "messageId": "1"}),
        );
        assert_eq!(
            refusal_text(&admin.prepare(&images).unwrap_err()),
            "tool is no longer enabled"
        );
        let next = fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap();
        let offered = names(next.definitions());
        assert!(!offered.contains(&"qq_get_message_images"));
        assert_eq!(offered.len(), Profile::ClosedAgent.menu().len() - 1);
    }

    #[test]
    fn menu_concurrent_conversations_hold_their_own_menus() {
        let fixture = Fixture::new("concurrent", "chat");
        let cfg = fixture.context.load_config().unwrap();
        let generations =
            [GROUP_KEY, OWNER_KEY].map(|conversation| (conversation, fixture.generation(conversation)));
        let captures = generations.map(|(conversation, generation)| {
            let (context, cfg) = (fixture.context.clone(), cfg.clone());
            std::thread::spawn(move || Tools::capture(&context, &cfg, crate::config::Mode::ChatOnly, conversation, &generation))
        });
        let [group, owner] = captures.map(|capture| capture.join().unwrap().unwrap());
        assert_eq!(names(group.definitions()), Profile::Chat.menu());
        assert_eq!(names(owner.definitions()), Profile::OwnerPrivate.menu());
        let settings = |key: &str| call("settings_get", json!({"key": key, "token": ""}));
        assert!(refusal_text(&group.prepare(&settings(GROUP_KEY)).unwrap_err()).contains("not found"));
        assert!(owner.prepare(&settings(OWNER_KEY)).is_ok());
    }

    /// The names the next model request would offer; panics when authority refuses the menu.
    fn offered(tools: &Tools) -> Vec<String> {
        match tools.model_tools() {
            Ok(offered) => offered.iter().map(|t| t.name.as_str().to_string()).collect(),
            Err(_) => panic!("authority refused the menu"),
        }
    }

    #[test]
    fn menu_model_tools_narrow_before_each_request_and_refuse_after_a_mode_change() {
        let fixture = Fixture::new("model-tools", "closed-agent");
        let admin = fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap();
        assert_eq!(offered(&admin), Profile::ClosedAgent.menu());
        fixture.edit_config(|cfg| cfg["socialV2"] = json!({"tools": {"getImages": false}}));
        let narrowed = offered(&admin);
        assert!(
            !narrowed.iter().any(|name| name == "qq_get_message_images"),
            "a switch turned off mid-turn stayed on the menu: {narrowed:?}"
        );
        assert_eq!(narrowed.len(), Profile::ClosedAgent.menu().len() - 1);
        assert_eq!(
            names(admin.definitions()),
            Profile::ClosedAgent.menu(),
            "the admission record keeps the captured menu"
        );
        fixture.edit_config(|cfg| cfg["socialV2"] = json!({"tools": {"getImages": true}}));
        assert_eq!(
            offered(&admin),
            Profile::ClosedAgent.menu(),
            "a switch turned back on restores a captured tool"
        );
        fixture.set_mode("chat");
        assert!(matches!(admin.model_tools(), Err(CheckError::Revoked(_))));
    }

    #[test]
    fn menu_direct_send_switches_narrow_every_menu_like_the_console() {
        let fixture = Fixture::new("send-switches", "closed-agent");
        fixture.edit_config(|cfg| cfg["socialV2"] = json!({"tools": {"sendPrivate": false}}));
        let admin = fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap();
        assert!(!names(admin.definitions()).contains(&"qq_send_private_message"));
        let send = call(
            "qq_send_private_message",
            json!({"userId": 8808, "message": "hello"}),
        );
        assert!(refusal_text(&admin.prepare(&send).unwrap_err()).contains("not found"));
        for (flag, tool) in [
            ("sendPrivate", "qq_send_private_message"),
            ("sendGroup", "qq_send_group_message"),
            ("reply", "qq_reply"),
        ] {
            let listed = |value: Value| {
                let cfg = json!({"socialV2": {"tools": {flag: value}}});
                let key = if flag == "sendPrivate" { OWNER_KEY } else { GROUP_KEY };
                names(&definitions(&cfg, Profile::Reserved2, key)).contains(&tool)
            };
            assert!(!listed(json!(false)), "{flag} false");
            assert!(listed(json!(true)), "{flag} true");
            assert!(
                listed(json!("false")),
                "only an explicit false switches {flag} off, as the console reads it"
            );
        }
    }

    #[test]
    fn mode_prompt_keeps_its_validated_text_when_chat_redaction_changes() {
        let fixture = Fixture::new("mode-prompt-strip", "closed-agent");
        let save = |text: &str| {
            crate::settings::apply(&fixture.context, "prompt.mode.closedAgent", &json!(text), "administrator", "console")
        };
        save("封闭模式说明 140").unwrap();
        save("D鲸SH").unwrap();
        fixture.edit_config(|cfg| cfg["socialV2"]["context"] = json!({"stripFromModelText": ["鲸"]}));
        let instruction = fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap().instruction();
        assert_eq!(instruction, format!("D鲸SH\n\n{}", session_instruction(OWNER_KEY)));
        assert!(!instruction.contains("DSH"), "a denied term reached the model: {instruction}");
    }

    #[test]
    fn mode_prompt_comes_from_the_store_per_profile_and_opens_the_system_message() {
        use crate::config::Mode;
        let fixture = Fixture::new("mode-prompt", "chat");
        let instruction = |mode: Mode, conversation: &str| {
            fixture.capture(mode, conversation).unwrap().instruction()
        };
        let save = |key: &str, text: &str| {
            crate::settings::apply(&fixture.context, key, &json!(text), "administrator", "console")
        };
        assert_eq!(
            instruction(Mode::ChatOnly, GROUP_KEY),
            session_instruction(GROUP_KEY),
            "no saved mode prompt: the session line alone, as before"
        );
        save("prompt.mode.chat", "群聊模式说明 140").unwrap();
        save("prompt.mode.ownerPrivate", "这是你和管理员的私聊。140").unwrap();
        save("prompt.mode.closedAgent", "封闭模式说明 140").unwrap();
        assert_eq!(
            instruction(Mode::ChatOnly, GROUP_KEY),
            format!("群聊模式说明 140\n\n{}", session_instruction(GROUP_KEY))
        );
        assert_eq!(
            instruction(Mode::ChatOnly, OWNER_KEY),
            format!("这是你和管理员的私聊。140\n\n{}", session_instruction(OWNER_KEY))
        );
        fixture.set_mode("closed-agent");
        assert_eq!(
            instruction(Mode::ClosedAgent, OWNER_KEY),
            format!("封闭模式说明 140\n\n{}", session_instruction(OWNER_KEY))
        );
        // Guarded at save: a denied term is refused and the saved prompt stays in effect.
        assert_eq!(
            save("prompt.mode.closedAgent", "你是一个助手").err(),
            Some((400, "prompt.mode.closedAgent names a denied term: 助手".to_string()))
        );
        assert_eq!(
            save("prompt.mode.closedAgent", &"鲸".repeat(8001)).err(),
            Some((
                400,
                "prompt.mode.closedAgent must be text of at most 8000 characters, with no control character but line feed and tab"
                    .to_string()
            ))
        );
        assert!(instruction(Mode::ClosedAgent, OWNER_KEY).starts_with("封闭模式说明 140\n\n"));
        // The longest accepted prompt is sent whole.
        save("prompt.mode.closedAgent", &"鲸".repeat(8000)).unwrap();
        assert_eq!(
            instruction(Mode::ClosedAgent, OWNER_KEY),
            format!("{}\n\n{}", "鲸".repeat(8000), session_instruction(OWNER_KEY))
        );
        // Chat redaction leaves the saved mode prompt intact.
        save("prompt.mode.closedAgent", "封闭模式说明 140").unwrap();
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({"context": {"stripFromModelText": ["封闭"]}})
        });
        assert_eq!(
            instruction(Mode::ClosedAgent, OWNER_KEY),
            format!("封闭模式说明 140\n\n{}", session_instruction(OWNER_KEY))
        );
        // An emptied prompt sends the session line alone again.
        save("prompt.mode.closedAgent", "").unwrap();
        assert_eq!(instruction(Mode::ClosedAgent, OWNER_KEY), session_instruction(OWNER_KEY));
        assert_eq!(Profile::Reserved2.prompt_key(), Some("prompt.mode.reserved2"), "reserved2 uses its registered mode prompt");
        assert_eq!(Profile::Reserved2Owner.prompt_key(), Some("prompt.mode.reserved2Owner"), "reserved2 owner uses its registered mode prompt");
        for profile in [Profile::Digest, Profile::SlangLearner] {
            assert_eq!(profile.prompt_key(), None, "{profile:?}");
        }
    }

    #[test]
    fn unreadable_mode_returns_unavailable_instead_of_revoked() {
        let fixture = Fixture::new("mode-unavailable", "reserved2");
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        std::fs::write(fixture.root.join("data/mode.json"), "{corrupt").unwrap();
        assert!(
            matches!(tools.check(), Err(CheckError::Unavailable(_))),
            "corrupt mode.json must yield CheckError::Unavailable, not Revoked"
        );
        assert!(
            matches!(tools.model_tools(), Err(CheckError::Unavailable(_))),
            "model_tools must also surface CheckError::Unavailable on corrupt mode.json"
        );
        let prep_err = tools
            .prepare(&call("memory_index", json!({"key": GROUP_KEY, "token": "t"})))
            .unwrap_err();
        let prep_text = prep_err["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            prep_text.contains("unavailable"),
            "Tools::prepare must report unavailable instead of changed on corrupt mode.json: {prep_text}"
        );
    }

    #[test]
    fn harness_qq_say_voice_runs_in_process_without_console_http() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn pcm_wav() -> Vec<u8> {
            let data_bytes = 16_000usize;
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

        let bot_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bot_port = bot_listener.local_addr().unwrap().port();
        let bot_calls = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let bot_calls_bg = bot_calls.clone();
        let (bot_stop_tx, bot_stop_rx) = std::sync::mpsc::channel::<()>();
        bot_listener.set_nonblocking(true).unwrap();
        let bot_thread = std::thread::spawn(move || loop {
            if !matches!(bot_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = bot_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
            let body_val = req.split("\r\n\r\n").nth(1).and_then(|b| serde_json::from_str::<Value>(b).ok()).unwrap_or(Value::Null);
            bot_calls_bg.lock().unwrap().push((path, body_val));
            let resp = json!({"status":"ok","retcode":0,"data":{"message_id":4242}}).to_string();
            let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", resp.len(), resp);
            let _ = stream.write_all(wire.as_bytes());
        });

        let tts_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tts_port = tts_listener.local_addr().unwrap().port();
        let (tts_stop_tx, tts_stop_rx) = std::sync::mpsc::channel::<()>();
        tts_listener.set_nonblocking(true).unwrap();
        let wav = pcm_wav();
        let tts_thread = std::thread::spawn(move || loop {
            if !matches!(tts_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = tts_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", wav.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&wav);
            break;
        });

        let mut fixture = Fixture::new("say-voice-in-process", "reserved2");
        std::fs::create_dir_all(fixture.root.join("resources/audio")).unwrap();
        std::fs::write(fixture.root.join("resources/audio/ref.wav"), pcm_wav()).unwrap();
        std::fs::write(
            fixture.root.join("dependencies.json"),
            json!({
                "dsh": "http://127.0.0.1:43161",
                "model": "http://127.0.0.1:43162",
                "onebot": format!("http://127.0.0.1:{bot_port}")
            })
            .to_string(),
        )
        .unwrap();
        fixture.context = RuntimeContext::from_root(&fixture.root).unwrap();
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({
                "tools": { "sendMessage": true, "sendVoice": true },
                "voice": {
                    "enabled": true,
                    "dir": "audio",
                    "maxSeconds": 10,
                    "maxBytes": 262_144,
                    "tts": {
                        "enabled": true,
                        "endpoint": format!("http://127.0.0.1:{tts_port}"),
                        "refAudioPath": "ref.wav",
                        "maxChars": 100,
                        "timeoutMs": 5000
                    }
                }
            });
        });

        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let tool_call = call("qq_say_voice", json!({"key": GROUP_KEY, "text": "你好世界", "token": ""}));
        let prepared = tools.prepare(&tool_call).unwrap();
        let outcome = tools.dispatch(&tool_call, &prepared);
        let _ = bot_stop_tx.send(());
        let _ = tts_stop_tx.send(());
        let _ = bot_thread.join();
        let _ = tts_thread.join();
        assert_ne!(
            outcome["isError"], true,
            "Harness qq_say_voice must run in-process via voice_delivery without console HTTP: {outcome}"
        );
        let calls = bot_calls.lock().unwrap();
        assert!(
            calls.iter().any(|(p, b)| p == "/send_group_msg" && b["message"].as_array().is_some_and(|a| a.iter().any(|s| s["type"] == "record"))),
            "expected OneBot record delivery: {calls:?}"
        );
    }

    #[test]
    fn harness_qq_say_voice_enforces_confinement_mute_red_line_fallback_and_unknown_guard() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn pcm_wav() -> Vec<u8> {
            let data_bytes = 16_000usize;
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

        let bot_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bot_port = bot_listener.local_addr().unwrap().port();
        let bot_calls = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let bot_calls_bg = bot_calls.clone();
        let drop_next_send = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_flag = drop_next_send.clone();
        let (bot_stop_tx, bot_stop_rx) = std::sync::mpsc::channel::<()>();
        bot_listener.set_nonblocking(true).unwrap();
        let bot_thread = std::thread::spawn(move || loop {
            if !matches!(bot_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = bot_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..split]);
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + len {
                        break;
                    }
                }
            }
            let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
            let head = String::from_utf8_lossy(&raw[..split]);
            let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
            let body_val = raw
                .get(split + 4..)
                .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                .unwrap_or(Value::Null);
            bot_calls_bg.lock().unwrap().push((path.clone(), body_val));
            if path == "/send_group_msg" && drop_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                drop(stream);
                continue;
            }
            let resp = if path.contains("history") {
                json!({"status":"ok","retcode":0,"data":{"messages":[]}})
            } else {
                json!({"status":"ok","retcode":0,"data":{"message_id":4242}})
            }
            .to_string();
            let wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            let _ = stream.write_all(wire.as_bytes());
        });

        let tts_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tts_port = tts_listener.local_addr().unwrap().port();
        let tts_status = Arc::new(std::sync::atomic::AtomicU16::new(500));
        let tts_status_bg = tts_status.clone();
        let tts_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tts_calls_bg = tts_calls.clone();
        let (tts_stop_tx, tts_stop_rx) = std::sync::mpsc::channel::<()>();
        tts_listener.set_nonblocking(true).unwrap();
        let wav = pcm_wav();
        let tts_thread = std::thread::spawn(move || loop {
            if !matches!(tts_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = tts_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            tts_calls_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if tts_status_bg.load(std::sync::atomic::Ordering::SeqCst) == 200 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&wav);
            } else {
                let _ = stream.write_all(b"HTTP/1.1 500 Err\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno");
            }
        });

        let mut fixture = Fixture::new("say-voice-parity", "reserved2");
        std::fs::create_dir_all(fixture.root.join("resources/audio")).unwrap();
        std::fs::write(fixture.root.join("resources/audio/ref.wav"), pcm_wav()).unwrap();
        std::fs::write(
            fixture.root.join("dependencies.json"),
            json!({
                "dsh": "http://127.0.0.1:43161",
                "model": "http://127.0.0.1:43162",
                "onebot": format!("http://127.0.0.1:{bot_port}")
            })
            .to_string(),
        )
        .unwrap();
        fixture.context = RuntimeContext::from_root(&fixture.root).unwrap();
        fixture.edit_config(|cfg| {
            cfg["allow"] = json!({"groups": [420042], "private": [8808]});
            cfg["socialV2"] = json!({
                "tools": { "sendMessage": true, "sendVoice": true },
                "send": { "maxSendPerMinute": 0, "maxSendPerHour": 0, "firstGapEnabled": false, "duplicateWindowMs": 0 },
                "voice": {
                    "enabled": true,
                    "dir": "audio",
                    "maxSeconds": 10,
                    "maxBytes": 262_144,
                    "tts": {
                        "enabled": true,
                        "endpoint": format!("http://127.0.0.1:{tts_port}"),
                        "refAudioPath": "../outside.wav",
                        "maxChars": 100,
                        "timeoutMs": 5000
                    }
                }
            });
        });

        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let dispatch_say = |text: &str| {
            let c = call("qq_say_voice", json!({"key": GROUP_KEY, "text": text, "verify": false, "token": ""}));
            let prep = tools.prepare(&c).unwrap();
            tools.dispatch(&c, &prep)
        };

        // 1. Ref-audio traversal -> safe text fallback, zero TTS calls.
        let out = dispatch_say("越界回退文字");
        assert_ne!(out["isError"], true, "{out}");
        let parsed: Value = serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["fallback"], "text");
        assert_eq!(parsed["reason"], "ref_audio_invalid");
        assert_eq!(tts_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Red-line / secret leak guard -> 403 refusal, zero TTS calls, zero fallback.
        let token = crate::social_state::token(&fixture.context, GROUP_KEY).unwrap().unwrap();
        let out = dispatch_say(&format!("secret {token}"));
        assert_eq!(out["isError"], true, "{out}");
        assert!(out.get("_meta").is_none(), "{out}");
        assert_eq!(tts_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 3. Mute guard -> 403 refusal, zero TTS calls, zero fallback.
        let cfg_now = fixture.context.load_config().unwrap();
        crate::group_mute::record(
            &fixture.context,
            &cfg_now,
            GROUP_KEY,
            crate::group_mute::Change::Banned(crate::parity_clock::now_ms() + 60_000),
            None,
        );
        let out = dispatch_say("禁言不发");
        assert_eq!(out["isError"], true, "{out}");
        assert!(out.get("_meta").is_none(), "{out}");
        assert_eq!(tts_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        crate::group_mute::record(&fixture.context, &cfg_now, GROUP_KEY, crate::group_mute::Change::Lifted, None);

        // 4. Valid refAudioPath + TTS 500 -> safe text fallback.
        fixture.edit_config(|cfg| cfg["socialV2"]["voice"]["tts"]["refAudioPath"] = json!("ref.wav"));
        let out = dispatch_say("合成出错改发文字");
        assert_ne!(out["isError"], true, "{out}");
        let parsed: Value = serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["fallback"], "text");
        assert_eq!(parsed["reason"], "refused");

        // 5. TTS 200 + OneBot drop -> ItemState::Unknown -> _meta.herDelivery == "unknown", NEVER fallback text!
        tts_status.store(200, std::sync::atomic::Ordering::SeqCst);
        drop_next_send.store(true, std::sync::atomic::Ordering::SeqCst);
        let before_unknown = bot_calls.lock().unwrap().len();
        let out = dispatch_say("未知投递禁止回退");
        assert_eq!(out["isError"], true, "{out}");
        assert_eq!(out["_meta"]["herDelivery"], "unknown", "{out}");

        let _ = bot_stop_tx.send(());
        let _ = tts_stop_tx.send(());
        let _ = bot_thread.join();
        let _ = tts_thread.join();

        let after_unknown: Vec<_> = bot_calls.lock().unwrap().drain(before_unknown..).collect();
        assert!(
            !after_unknown.iter().any(|(_, b)| {
                b["message"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s["type"] == "text"))
            }),
            "unknown delivery must never double-send text: {after_unknown:?}"
        );
    }

    #[test]
    fn harness_qq_say_voice_supports_emotion_enum_refs_and_default_fallback() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn pcm_wav() -> Vec<u8> {
            let data_bytes = 16_000usize;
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

        let bot_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let bot_port = bot_listener.local_addr().unwrap().port();
        let bot_calls = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let bot_calls_bg = bot_calls.clone();
        let (bot_stop_tx, bot_stop_rx) = std::sync::mpsc::channel::<()>();
        bot_listener.set_nonblocking(true).unwrap();
        fn read_http_json_req(stream: &mut std::net::TcpStream) -> (String, Value) {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..split]);
                    content_len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + content_len {
                        break;
                    }
                }
            }
            let split = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .unwrap_or(raw.len());
            let head = String::from_utf8_lossy(&raw[..split]);
            let path = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("")
                .to_string();
            let body_end = (split + 4 + content_len).min(raw.len());
            let body_val = raw
                .get(split + 4..body_end)
                .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                .unwrap_or(Value::Null);
            (path, body_val)
        }

        let bot_thread = std::thread::spawn(move || loop {
            if !matches!(bot_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = bot_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let (path, body_val) = read_http_json_req(&mut stream);
            bot_calls_bg.lock().unwrap().push((path, body_val));
            let resp = json!({"status":"ok","retcode":0,"data":{"message_id":4243}}).to_string();
            let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", resp.len(), resp);
            let _ = stream.write_all(wire.as_bytes());
        });

        let tts_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let tts_port = tts_listener.local_addr().unwrap().port();
        let tts_reqs = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let tts_reqs_bg = tts_reqs.clone();
        let (tts_stop_tx, tts_stop_rx) = std::sync::mpsc::channel::<()>();
        tts_listener.set_nonblocking(true).unwrap();
        let wav = pcm_wav();
        let tts_thread = std::thread::spawn(move || loop {
            if !matches!(tts_stop_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                break;
            }
            let Ok((mut stream, _)) = tts_listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let (_, body_val) = read_http_json_req(&mut stream);
            tts_reqs_bg.lock().unwrap().push(body_val);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", wav.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&wav);
        });

        let mut fixture = Fixture::new("say-voice-emotion", "reserved2");
        std::fs::create_dir_all(fixture.root.join("resources/audio")).unwrap();
        std::fs::write(fixture.root.join("resources/audio/ref.wav"), pcm_wav()).unwrap();
        std::fs::write(fixture.root.join("resources/audio/happy.wav"), pcm_wav()).unwrap();
        std::fs::write(fixture.root.join("resources/audio/gentle.wav"), pcm_wav()).unwrap();
        std::fs::write(
            fixture.root.join("dependencies.json"),
            json!({
                "dsh": "http://127.0.0.1:43161",
                "model": "http://127.0.0.1:43162",
                "onebot": format!("http://127.0.0.1:{bot_port}")
            })
            .to_string(),
        )
        .unwrap();
        fixture.context = RuntimeContext::from_root(&fixture.root).unwrap();
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({
                "tools": { "sendMessage": true, "sendVoice": true },
                "voice": {
                    "enabled": true,
                    "dir": "audio",
                    "maxSeconds": 10,
                    "maxBytes": 262_144,
                    "maxPerMinute": 10,
                    "maxPerHour": 20,
                    "tts": {
                        "enabled": true,
                        "endpoint": format!("http://127.0.0.1:{tts_port}"),
                        "refAudioPath": "ref.wav",
                        "promptText": "默认提示",
                        "promptLang": "en",
                        "maxChars": 100,
                        "timeoutMs": 5000,
                        "emotionRefs": {
                            "happy": {
                                "refAudioPath": "happy.wav",
                                "promptText": "哈哈真开心",
                                "promptLang": "zh"
                            },
                            "gentle": {
                                "refAudioPath": "gentle.wav",
                                "promptText": "温柔地说"
                            },
                            "sad": {
                                "refAudioPath": "missing-sad.wav",
                                "promptText": "有点难过"
                            }
                        }
                    }
                }
            });
        });

        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let say_def = tools
            .definitions()
            .iter()
            .find(|d| d["name"] == "qq_say_voice")
            .expect("qq_say_voice definition must exist");
        assert_eq!(
            say_def["inputSchema"]["properties"]["emotion"]["enum"],
            json!(["neutral", "happy", "sad", "angry", "gentle", "playful"])
        );

        // Invalid enum value must be rejected by tool schema validation.
        let bad_call = call(
            "qq_say_voice",
            json!({"key": GROUP_KEY, "text": "hi", "emotion": "excited", "token": ""}),
        );
        assert!(tools.prepare(&bad_call).is_err(), "unknown emotion enum must be rejected");

        // 1. Mapped emotion uses emotionRefs entry.
        let happy_call = call(
            "qq_say_voice",
            json!({"key": GROUP_KEY, "text": "今天真开心", "emotion": "happy", "verify": false, "token": ""}),
        );
        let prepared = tools.prepare(&happy_call).unwrap();
        let out = tools.dispatch(&happy_call, &prepared);
        assert_ne!(out["isError"], true, "{out}");

        // 2. Mapped emotion omitting promptLang inherits default promptLang.
        let gentle_call = call(
            "qq_say_voice",
            json!({"key": GROUP_KEY, "text": "慢慢来", "emotion": "gentle", "verify": false, "token": ""}),
        );
        let prepared = tools.prepare(&gentle_call).unwrap();
        let out = tools.dispatch(&gentle_call, &prepared);
        assert_ne!(out["isError"], true, "{out}");

        // 3. Unmapped valid emotion silently falls back to default refAudioPath/promptText/promptLang.
        let playful_call = call(
            "qq_say_voice",
            json!({"key": GROUP_KEY, "text": "逗你玩", "emotion": "playful", "verify": false, "token": ""}),
        );
        let prepared = tools.prepare(&playful_call).unwrap();
        let out = tools.dispatch(&playful_call, &prepared);
        assert_ne!(out["isError"], true, "{out}");

        // 4. Missing mapped emotion refAudioPath falls back cleanly to text without leaking paths.
        let sad_call = call(
            "qq_say_voice",
            json!({"key": GROUP_KEY, "text": "有点难过改发文字", "emotion": "sad", "verify": false, "token": ""}),
        );
        let prepared = tools.prepare(&sad_call).unwrap();
        let out = tools.dispatch(&sad_call, &prepared);
        assert_ne!(out["isError"], true, "{out}");
        let parsed: Value = serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["fallback"], "text");
        assert!(!out.to_string().contains("missing-sad.wav"), "fallback must not leak paths: {out}");

        let _ = bot_stop_tx.send(());
        let _ = tts_stop_tx.send(());
        let _ = bot_thread.join();
        let _ = tts_thread.join();

        let sent_tts = tts_reqs.lock().unwrap();
        assert_eq!(sent_tts.len(), 3, "{sent_tts:?}");
        assert!(sent_tts[0]["ref_audio_path"].as_str().unwrap().ends_with("happy.wav"));
        assert_eq!(sent_tts[0]["prompt_text"], "哈哈真开心");
        assert_eq!(sent_tts[0]["prompt_lang"], "zh");
        assert!(sent_tts[1]["ref_audio_path"].as_str().unwrap().ends_with("gentle.wav"));
        assert_eq!(sent_tts[1]["prompt_text"], "温柔地说");
        assert_eq!(sent_tts[1]["prompt_lang"], "en");
        assert!(sent_tts[2]["ref_audio_path"].as_str().unwrap().ends_with("ref.wav"));
        assert_eq!(sent_tts[2]["prompt_text"], "默认提示");
        assert_eq!(sent_tts[2]["prompt_lang"], "en");
    }
}
