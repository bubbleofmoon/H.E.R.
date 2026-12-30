//! Admission-scoped capabilities over HER's existing handlers, without ambient MCP sessions.
//! The turn's mode profile (`profile.rs`) decides which tools it may call.
use super::profile::Profile;
use crate::memory_actions::WriteLearning;
use crate::runtime::RuntimeContext;
use genai::chat::{Tool, ToolCall};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) const PERSONA_SUGGEST_EDIT: &str = "persona_suggest_edit";

/// Effects, including paid operations and sends, are protected by default.
pub(super) fn repeatable_read(name: &str) -> bool {
    name.starts_with("qq_get_") || name.starts_with("qq_list_") || matches!(name,
        "memory_search" | "history_lookup" | "settings_get" | "snowluma_status" |
        "qq_status" | "qq_social_state" | "qq_slang_query" | "qq_wait_for_messages" |
        super::reminders::LIST)
}

// Providers may reuse a call ID on the next turn within the same conversation generation.
fn persona_edit_request_key(
    generation: &str, conversation: &str, turn: &str, call: &str, args: &Value,
) -> String {
    use sha2::{Digest, Sha256};
    let identity = json!([generation, conversation, turn, call, args]);
    format!("{:x}", Sha256::digest(identity.to_string()))
}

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
    pub(super) search: super::search::Policy,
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
    write_learning: WriteLearning,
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
    pub(super) fn delivered_urgent(&self, cfg: &Value, turn: &str, timeout: std::time::Duration) -> Result<Vec<i64>, String> {
        let auth = self.authority.as_ref().ok_or("missing turn authority")?;
        crate::qq_tools::wake_delivered_urgent_within(
            &auth.context, cfg, &auth.conversation, &auth.token, turn, Some(timeout),
        )
    }

    /// Match console authority, including its mimic default for an absent mode.
    pub(crate) fn current_mode(context: &RuntimeContext) -> Result<crate::config::Mode, String> {
        crate::social_state::mode_checked(context).map_err(|e| e.to_string())
    }

    #[cfg(test)]
    pub(crate) fn capture(
        context: &RuntimeContext,
        cfg: &Value,
        mode: crate::config::Mode,
        conversation: &str,
        generation: &str,
    ) -> Result<Self, String> {
        Self::capture_with_learning(context, cfg, mode, conversation, generation, WriteLearning::Current)
    }

    /// Capture the tools of a turn the pipeline admitted under `mode`. Refused: a mode the harness
    /// does not run, a conversation no mode profile serves, and a current mode, owner or
    /// conversation authority other than the admitted one.
    pub(crate) fn capture_with_learning(
        context: &RuntimeContext,
        cfg: &Value,
        mode: crate::config::Mode,
        conversation: &str,
        generation: &str,
        write_learning: WriteLearning,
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
            write_learning,
        };
        authority.check().map_err(String::from)?;
        // #140: read from the settings store with this turn's configuration, so an edit is in
        // effect from the next turn under the prompt text and credential checks.
        let mode_prompt = profile
            .prompt_key()
            .map(|key| crate::prompt_text::model_text(context, cfg, key).trim().to_string())
            .unwrap_or_default();
        Ok(Self {
            search: super::search::Policy::read(context, cfg, conversation)?,
            definitions: authority.definitions(cfg),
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
            search: Default::default(),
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

    /// Capacity checks can cross a reset. Reuse the verified configuration
    /// and read the live mode and generation without waiting on a writer.
    pub(super) fn check_dispatch_authority(
        &self, context: &RuntimeContext, cfg: &Value,
    ) -> Result<(), CheckError> {
        let Some(authority) = &self.authority else { return Ok(()) };
        let context = context.without_read_retries();
        let mode = crate::social_state::mode_stamp_now(&context)
            .map_err(|_| CheckError::Unavailable("mode unavailable at dispatch".into()))?.mode;
        authority.check_with(&context, cfg, mode)
    }

    /// One final authority and policy snapshot. Waiting on a settings writer
    /// here could outlive the Material and Relationship checks just performed.
    pub(super) fn submission_view(
        &self,
        context: &RuntimeContext,
        offered: &[Tool],
        deadline: std::time::Instant,
    ) -> Result<Value, CheckError> {
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        let scope = crate::runtime::submission_trace::Scope::begin();
        let result = self.read_submission_view(context, offered, deadline);
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        if let Some(scope) = scope {
            let outcome = match &result {
                Ok(_) => "allowed",
                Err(CheckError::Unavailable(_)) => "unavailable",
                Err(CheckError::Revoked(_)) => "revoked",
            };
            let code = format!("{} {outcome}", scope.summary());
            #[cfg(test)]
            tests::LAST_SUBMISSION.set(Some(code));
            #[cfg(not(test))]
            eprintln!("visual_read {code}");
        }
        result
    }

    fn read_submission_view(
        &self,
        context: &RuntimeContext,
        offered: &[Tool],
        deadline: std::time::Instant,
    ) -> Result<Value, CheckError> {
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        use crate::runtime::submission_trace::{stage, Stage};
        let context = context.without_read_retries();
        let unavailable = |stage: &str| {
            CheckError::Unavailable(format!("model view unavailable at submission ({stage})"))
        };
        let voice_conversation = self
            .authority
            .as_ref()
            .filter(|authority| {
                matches!(
                    authority.profile,
                    Profile::Reserved2 | Profile::Reserved2Owner
                ) && offered
                    .iter()
                    .any(|tool| tool.name.as_str() == "qq_say_voice")
            })
            .map(|a| a.conversation.as_str());
        let learning_conversation = self.authority.as_ref()
            .filter(|_| offered.iter().any(|tool| tool.name.as_str() == "memory_write"))
            .map(|a| a.conversation.as_str());
        let (raw, learning) = context
            .load_config_document_now_with_menu(deadline, voice_conversation, learning_conversation)
            .map_err(|_| unavailable("settings"))?;
        #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
        stage(Stage::Ready);
        let mode = crate::social_state::mode_stamp_now(&context)
            .map_err(|_| unavailable("mode"))?
            .mode;
        let cfg = context
            .normalized_in_mode(&raw, Some(mode))
            .map_err(|_| unavailable("config"))?;
        if let Some(authority) = &self.authority {
            authority.check_with(&context, &cfg, mode)?;
            // Both scoped grants came from this snapshot. Keep the learning
            // override separate from the configuration used by the model view.
            let current = definitions_for_menu(None, &cfg, authority.profile, &authority.conversation, || {
                authority.write_learning.permits_revision(
                    learning.as_ref().and_then(|scope| scope.revision_if_allowed(&cfg)),
                )
            });
            // Never expand the fitted menu here. A withdrawn or changed
            // definition would require fitting a different request.
            if !offered.iter().all(|tool| {
                current.iter().any(|definition| {
                    definition["name"] == tool.name.as_str()
                        && definition["description"].as_str().unwrap_or_default()
                            == tool.description.as_deref().unwrap_or_default()
                        && tool.schema.as_ref() == Some(&definition["inputSchema"])
                })
            }) {
                return Err(CheckError::Revoked("harness tool permissions changed"));
            }
        }
        let view = crate::model_view::with_blacklist_checked(&context, &cfg)
            .map_err(|_| unavailable("filter"))?;
        if std::time::Instant::now() >= deadline {
            #[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
            stage(Stage::FinalDeadline);
            return Err(unavailable("deadline"));
        }
        Ok(view)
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
                Some(authority.definitions(&cfg))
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
        if !authority.definitions(&current)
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

    #[cfg(test)]
    pub(crate) fn dispatch_persona_edit(&self, args: Value) -> Value {
        let call = ToolCall {
            call_id: "persona-call".into(),
            fn_name: PERSONA_SUGGEST_EDIT.into(),
            fn_arguments: args,
            thought_signatures: None,
        };
        let args = self.prepare(&call).unwrap_or_else(|_| panic!("tool preparation failed"));
        self.dispatch_for_turn("fixture-turn", &call, &args)
    }

    #[cfg(test)]
    pub(super) fn dispatch(&self, call: &ToolCall, args: &Value) -> Value {
        self.dispatch_for_turn("fixture-turn", call, args)
    }

    /// Recheck after scheduling the blocking worker. QQ effects also reauthorize in the console.
    pub(super) fn dispatch_for_turn(&self, turn: &str, call: &ToolCall, args: &Value) -> Value {
        let Some(authority) = &self.authority else {
            return error("tool authority is unavailable");
        };
        if matches!(
            call.fn_name.as_str(),
            "memory_write" | "memory_search" | "memory_forget" | "memory_acl"
        ) {
            // Refuse calls outside the captured menu before inspecting arguments.
            // A later policy change may revoke a captured tool, never add one.
            if !self
                .definitions
                .iter()
                .any(|tool| tool["name"] == call.fn_name)
            {
                return error("tool is no longer enabled");
            }
            if args["key"] != authority.conversation || args["token"] != authority.token {
                return error("tool authority changed");
            }
            return crate::mcp::call_prepared_recorded_with_store(
                &call.fn_name,
                args,
                &authority.context,
                &self.memory_store,
                authority.write_learning,
                |context, cfg, mode| {
                    authority
                        .check_with(context, cfg, mode)
                        .map_err(|_| (403, "tool authority changed".into()))?;
                    if !authority.profile.allows_configured_tool(
                        None,
                        cfg,
                        Some(&authority.conversation),
                        &call.fn_name,
                    ) {
                        return Err((403, "tool is no longer enabled".into()));
                    }
                    Ok(())
                },
            );
        }
        // Use the same gate as mode, token and settings writers. Wait first, then recheck the turn.
        let reminder = super::reminders::NAMES.contains(&call.fn_name.as_str());
        if reminder {
            if !self.definitions.iter().any(|tool| tool["name"] == call.fn_name) {
                return error("tool is no longer enabled");
            }
            let Ok(gate) = crate::social_state::acquire_config_gate(&authority.context) else {
                return error("暂时无法处理提醒，请稍后再试");
            };
            let Ok(selection) = crate::social_state::mode_stamp_now(&authority.context) else {
                return error("tool authority changed");
            };
            let Ok(cfg) = crate::schedule::reminder_config(&authority.context, &selection) else {
                return error("tool authority changed");
            };
            if authority.check_with(&authority.context, &cfg, selection.mode).is_err() {
                return error("tool authority changed");
            }
            // Rebuilding the whole menu would consult unrelated voice and
            // learning settings while the social gate is held.
            if !authority.profile.allows_configured_tool(
                Some(&authority.context),
                &cfg,
                Some(&authority.conversation),
                &call.fn_name,
            ) {
                return error("tool is no longer enabled");
            }
            let (response, pending) = super::reminders::dispatch(
                &authority.context, &selection, &cfg, &authority.conversation, &call.fn_name, args,
            );
            drop(gate);
            if let Some(approval) = pending {
                super::reminders::notify_owner_group_approval(
                    &authority.context,
                    &selection,
                    &cfg,
                    &approval,
                );
            }
            return response;
        }
        if matches!(call.fn_name.as_str(), "history_lookup" | "qq_get_message_detail")
            && (args["key"] != authority.conversation || args["token"] != authority.token)
        {
            return error("tool authority changed");
        }
        if authority.check().is_err() {
            return error("tool authority changed");
        }
        let Ok(cfg) = authority.context.load_config() else {
            return error("tool authority changed");
        };
        if !authority.definitions(&cfg)
            .iter()
            .any(|d| d["name"] == call.fn_name)
        {
            return error("tool is no longer enabled");
        }
        if call.fn_name == PERSONA_SUGGEST_EDIT {
            let active = self.active_route();
            let request_key = persona_edit_request_key(
                &authority.generation, &authority.conversation, turn, &call.call_id, args,
            );
            return match crate::persona_suggestions::submit_from_tool_with_route(
                &authority.context,
                &cfg,
                &authority.conversation,
                args,
                active.as_ref().map(|(r, m)| (r.as_str(), m.as_str())),
                Some(&request_key),
                &|| authority.persona_permission(),
            ) {
                Ok(payload) => text(&payload.to_string(), false),
                Err(msg) => error(&msg),
            };
        }
        match call.fn_name.as_str() {
            "web_search" => error("search requires the submitted route and wake grant"),
            "web_fetch" | "snowluma_status" => {
                crate::aux_mcp::call_tool(&call.fn_name, args, &authority.context)
            }
            _ => crate::mcp::call_prepared_recorded(&call.fn_name, args, &authority.context),
        }
    }

    /// The local provider may wait for credentials, DNS or a prior attempt. The
    /// actual transfer still needs the original submitted route and query grant.
    pub(super) fn dispatch_search(
        &self,
        args: &Value,
        route: &super::routes::RouteSpec,
        wake_reason: Option<&str>,
        permitted: impl Fn() -> bool,
    ) -> Value {
        let Some(authority) = &self.authority else {
            return error("search authority is unavailable");
        };
        if self.search.responses_model.is_some() {
            return error("search permission changed");
        }
        let context = authority.context.without_read_retries();
        let live_policy = || -> Result<Value, String> {
            if !permitted() {
                return Err("search permission changed".into());
            }
            let cfg = self.search_view(
                &context,
                std::time::Instant::now() + crate::settings::WAL_SWITCH_WAIT,
            )?;
            let current = super::search::Policy::read(&context, &cfg, &authority.conversation)?;
            if current != self.search
                || self.search.permission_for(
                    &current,
                    &cfg,
                    (Some(authority.mode), wake_reason),
                    route,
                )? != super::routes::Search::Managed
            {
                return Err("search permission changed".into());
            }
            Ok(cfg)
        };
        let cfg = match live_policy() {
            Ok(cfg) => cfg,
            Err(_) => return error("search permission changed"),
        };
        let query = match sanitize_query_for_search(&context, &cfg, args) {
            Ok(query) => query,
            Err(reason) => return error(&reason),
        };
        let permit_transfer = || {
            live_policy().is_ok_and(|live| {
                sanitize_query_for_search(&context, &live, args)
                    .is_ok_and(|current| current == query)
            }) && permitted()
        };
        let mut result =
            crate::aux_search::web_search_system(&query, &cfg, &context, permit_transfer);
        if let Ok(Value::Object(data)) = &mut result {
            data.remove("query");
        }
        let report = super::search::local_report(&result);
        let mut outcome = crate::aux_mcp::format_search_outcome(
            &context,
            &cfg,
            result.map_err(|err| err.message),
        );
        outcome["_meta"]["herSearch"] = report;
        outcome
    }

    /// The query is an effect of the submitted tool grant, so recheck the
    /// conversation and the live menu in the same checked configuration view.
    pub(super) fn search_view(
        &self,
        context: &RuntimeContext,
        deadline: std::time::Instant,
    ) -> Result<Value, String> {
        let denied = "search permission changed";
        let authority = self.authority.as_ref().ok_or(denied)?;
        let raw = context
            .load_config_document_now(deadline, None)
            .map_err(|_| denied)?;
        let mode = crate::social_state::mode_stamp_now(context)
            .map_err(|_| denied)?
            .mode;
        let cfg = context.normalized_in_mode(&raw, Some(mode))?;
        authority
            .check_with(context, &cfg, mode)
            .map_err(String::from)?;
        if !self
            .definitions
            .iter()
            .any(|tool| tool["name"] == "web_search")
            || !authority.profile.allows_configured_tool(
                Some(context),
                &cfg,
                Some(&authority.conversation),
                "web_search",
            )
        {
            return Err(denied.into());
        }
        Ok(cfg)
    }
}

/// Reads served by both the turn and MCP must pass exactly the admission
/// checks of the selected companion profile, even after a blocking lookup.
pub(super) fn read_authority(
    context: &RuntimeContext,
    key: &str,
    token: &str,
    name: &str,
) -> Result<(Value, Profile), String> {
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let denied = "tool authority changed";
    if token.is_empty() || crate::social_state::canonical_key(key).as_deref() != Some(key) {
        return Err(denied.into());
    }
    let cfg = context.load_config()?;
    let mode = Tools::current_mode(context)?;
    let profile = Profile::of_conversation(&cfg, mode, key).ok_or(denied)?;
    if !profile.allows_tool_for_runtime(Some(context), &cfg, Some(key), name)
        || (name.starts_with("qq_") && !crate::qq_tools::registered(name, &cfg))
    {
        return Err(denied.into());
    }
    Authority {
        context: context.clone(),
        conversation: key.to_owned(),
        generation: crate::social_state::generation(token),
        token: token.to_owned(),
        mode,
        profile,
        write_learning: WriteLearning::Current,
    }
    .check_with(context, &cfg, mode)
    .map_err(String::from)?;
    Ok((cfg, profile))
}

impl Authority {
    fn persona_permission(&self) -> Result<Option<crate::conversation_state::Gate>, (u16, String)> {
        let context = self.context.without_read_retries();
        let gate = crate::conversation_state::acquire_config_gate(&context)?;
        let (cfg, mode) = crate::persona::authority_config_now(&context)?;
        self.check_with(&context, &cfg, mode).map_err(|error| match error {
            CheckError::Revoked(_) => (403, "tool authority changed".to_owned()),
            CheckError::Unavailable(_) => (503, "tool authority unavailable".to_owned()),
        })?;
        if !self.profile.allows_configured_tool(None, &cfg, Some(&self.conversation), PERSONA_SUGGEST_EDIT) {
            return Err((403, "tool is no longer enabled".to_owned()));
        }
        Ok(gate)
    }

    fn definitions(&self, cfg: &Value) -> Vec<Value> {
        definitions_for_menu(Some(&self.context), cfg, self.profile, &self.conversation, || {
            match self.write_learning {
                WriteLearning::Current => matches!(
                    crate::settings::learning_allowed(Some(&self.context), cfg, Some(&self.conversation)),
                    Ok(true),
                ),
                original => matches!(
                    original.allowed_within(
                        &self.context, cfg, &self.conversation,
                        std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT,
                    ),
                    Ok(true),
                ),
            }
        })
    }

    /// The current mode, permissions, service list, owner profile and token must still
    /// authorize this turn at each tool and model submission.
    fn check(&self) -> Result<(), CheckError> {
        if crate::restore::recovery_pending(&self.context) {
            return Err(CheckError::Unavailable(crate::restore::RECOVERY_REASON.into()));
        }
        let cfg = self
            .context
            .load_config()
            .map_err(|reason| CheckError::Unavailable(reason.into()))?;
        let mode = Tools::current_mode(&self.context).map_err(CheckError::Unavailable)?;
        self.check_with(&self.context, &cfg, mode)
    }

    fn check_with(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        mode: crate::config::Mode,
    ) -> Result<(), CheckError> {
        if crate::restore::recovery_pending(context) {
            return Err(CheckError::Unavailable(
                crate::restore::RECOVERY_REASON.into(),
            ));
        }
        let allowed = if mode == crate::config::Mode::Mimic {
            crate::social_state::mimic_admitted(cfg, &self.conversation)
                && crate::config::social_v2_enabled(cfg)
                && context
                    .read_social_state()
                    .map_err(CheckError::Unavailable)?["paused"]
                    != true
        } else {
            crate::chat::allowed_in_mode(cfg, mode, &self.conversation)
        };
        if mode != self.mode
            || !allowed
            || Profile::of_conversation(cfg, mode, &self.conversation) != Some(self.profile)
        {
            return Err(CheckError::Revoked(
                "harness conversation authority changed",
            ));
        }
        let token = crate::social_state::token(context, &self.conversation)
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
#[cfg(test)]
fn definitions(cfg: &Value, profile: Profile, conversation: &str) -> Vec<Value> {
    definitions_for_menu(None, cfg, profile, conversation, || {
        matches!(crate::settings::learning_allowed(None, cfg, Some(conversation)), Ok(true))
    })
}

fn definitions_for_menu(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    profile: Profile,
    conversation: &str,
    permit_write: impl Fn() -> bool,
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
                profile.allows_tool_with_learning(context, cfg, Some(conversation), name, &permit_write)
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

pub(super) fn sanitize_query_for_search(
    context: &RuntimeContext,
    cfg: &Value,
    args: &Value,
) -> Result<String, String> {
    let denied = || "未提供有效搜索词，请求已拒绝。".to_string();
    let raw = args["query"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(denied)?;
    let context = context.without_read_retries();
    let deadline = std::time::Instant::now() + crate::settings::WAL_SWITCH_WAIT;
    let snapshot = crate::settings::resolve_model_endpoint_and_key_now(&context, deadline)
        .map_err(|_| denied())?;
    let tokens = crate::conversation_state::read_active_tokens(&context).map_err(|_| denied())?;
    let mut secrets = crate::model_view::runtime_secrets(cfg, snapshot.all_secrets);
    let search_config = crate::aux_search::load_search_config(cfg);
    if let Ok(key) = std::env::var(&search_config.api_key_env) {
        let key = crate::aux_text::js_trim(&key);
        if !key.is_empty() {
            secrets.push(key.to_owned());
        }
    }
    let filtered =
        crate::model_view::with_blacklist_checked(&context, cfg).map_err(|_| denied())?;
    let forbidden = |text: &str| {
        secrets.iter().any(|secret| text.contains(secret.as_str()))
            || !crate::activity::session_token_ranges(text, &tokens).is_empty()
            || crate::model_view::blacklist_literals(&filtered)
                .any(|literal| text.contains(literal))
            || !super::routes::retired_credential_ranges(
                text,
                &snapshot.known_secret_hashes,
                Some(deadline),
            )
            .is_empty()
            || std::time::Instant::now() >= deadline
    };
    if forbidden(raw) {
        return Err(denied());
    }
    let normalized = crate::aux_text::normalize_query(raw);
    if forbidden(&normalized) {
        return Err(denied());
    }
    let query = crate::aux_text::slice_utf16(&normalized, 120);
    if query.is_empty() || forbidden(&query) {
        return Err(denied());
    }
    Ok(query)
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

    #[test]
    fn persona_edit_request_reuses_only_the_same_turn_and_call() {
        let args = json!({"part":"core","proposedText":"fixture"});
        let key = |turn, call| persona_edit_request_key("epoch", "private:fixture", turn, call, &args);
        let first = key("turn-a", "call-1");
        assert_eq!(first, key("turn-a", "call-1"));
        assert_ne!(first, key("turn-b", "call-1"));
        assert_ne!(first, key("turn-a", "call-2"));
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
    fn reminder_dispatch_checks_only_the_captured_and_current_tool() {
        use crate::config::Mode;
        use crate::settings::BEFORE_FRESH_SCHEMA_CHECK;

        let fixture = Fixture::new("reminder-dispatch", "mimic");
        fixture.edit_config(|cfg| cfg["socialV2"] = json!({"voice":{"enabled":true},"tools":{"sendVoice":true}}));
        let tools = fixture.capture(Mode::Mimic, OWNER_KEY).unwrap();
        let list = call("reminder_list", json!({}));
        let args = tools.prepare(&list).unwrap();
        // A version-zero SQLite header with an empty schema exercises the real
        // settings reader, including any extra voice or learning policy reads.
        rusqlite::Connection::open(fixture.context.data_dir().join("settings.db")).unwrap()
            .execute_batch("CREATE TABLE probe(n); DROP TABLE probe;").unwrap();
        struct Restore(Option<Box<dyn FnOnce()>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                BEFORE_FRESH_SCHEMA_CHECK.set(self.0.take());
            }
        }
        let restore = Restore(BEFORE_FRESH_SCHEMA_CHECK.take());
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = reads.clone();
        BEFORE_FRESH_SCHEMA_CHECK.set(Some(Box::new(move || {
            seen.set(1);
            BEFORE_FRESH_SCHEMA_CHECK.set(Some(Box::new(move || seen.set(2))));
        })));
        let listed = tools.dispatch(&list, &args);
        drop(restore);
        assert_eq!(reminder_payload(listed)["items"], json!([]));

        let mut omitted = tools.clone();
        omitted.definitions.retain(|d| d["name"] != list.fn_name);
        let refused = omitted.dispatch(&list, &args);
        fixture.set_mode("chatonly");
        assert_eq!(refusal_text(&tools.dispatch(&list, &args)), "tool authority changed");
        let mut chat = fixture.capture(Mode::ChatOnly, OWNER_KEY).unwrap();
        chat.definitions.clone_from(&tools.definitions);
        assert_eq!(refusal_text(&chat.dispatch(&list, &args)), "tool is no longer enabled");
        assert_eq!((reads.get(), refused["isError"] == true), (1, true));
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

    struct HeldNotice {
        social_free: bool,
        schedule_free: bool,
        saved_ids: Vec<String>,
        deliver: crate::admin_alert::HeldDelivery,
    }

    fn capture_notices(tools: &Tools, name: &str, args: Value) -> (Value, Vec<HeldNotice>) {
        use crate::admin_alert::{PrivateSubmission, CAPTURE_PRIVATE_SUBMISSION};
        struct Restore(Option<PrivateSubmission>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CAPTURE_PRIVATE_SUBMISSION.set(self.0.take());
            }
        }
        let _restore = Restore(CAPTURE_PRIVATE_SUBMISSION.take());
        let jobs = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let captured = jobs.clone();
        CAPTURE_PRIVATE_SUBMISSION.set(Some(Box::new(move |context, deliver| {
            let social_free = crate::conversation_state::try_acquire(context).is_ok();
            let schedule_free = context
                .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/schedule.lock")
                .is_ok();
            let saved_ids = crate::schedule::ScheduleStore::new(context)
                .pending_approvals()
                .unwrap()
                .into_iter()
                .map(|approval| approval.id)
                .collect();
            captured.borrow_mut().push(HeldNotice {
                social_free,
                schedule_free,
                saved_ids,
                deliver,
            });
        })));
        let outcome = reminder_call(tools, name, args);
        (outcome, jobs.take())
    }

    #[test]
    fn reminder_owner_notice_follows_persistence_outside_both_gates() {
        use crate::onebot::{MemoryOneBot, OneBot};
        let fixture = Fixture::new("approval-notice-gates", "mimic");
        let tools = fixture
            .capture(crate::config::Mode::Mimic, GROUP_KEY)
            .unwrap();
        let create = || {
            capture_notices(
                &tools,
                "reminder_create",
                json!({
                    "text":"fixture", "at":crate::parity_clock::now_ms() + 120_000
                }),
            )
        };
        let locked = fixture
            .context
            .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/schedule.lock")
            .unwrap();
        let (refused, none) = create();
        drop(locked);
        assert!(refused["isError"] == true && none.is_empty());
        let (reply, mut jobs) = create();
        let pending = reminder_payload(reply);
        assert_eq!(jobs.len(), 1);
        let notice = jobs.pop().unwrap();
        assert_eq!(notice.saved_ids.len(), 1);
        assert_eq!(pending["requestId"], notice.saved_ids[0]);
        let transport = MemoryOneBot::new();
        assert!((notice.deliver)(OneBot::in_memory(transport.clone())));
        assert_eq!(transport.calls_for("send_private_msg").len(), 1);
        assert!(
            notice.social_free && notice.schedule_free,
            "notice submitted under a writer gate"
        );
    }

    #[test]
    fn reminder_owner_notice_rechecks_recipient_and_approval_after_queueing() {
        use crate::onebot::{MemoryOneBot, OneBot};
        let mut unexpected = Vec::new();
        for transition in ["owner", "denied", "retired"] {
            let fixture = Fixture::new(transition, "mimic");
            let tools = fixture
                .capture(crate::config::Mode::Mimic, GROUP_KEY)
                .unwrap();
            let (reply, mut jobs) = capture_notices(
                &tools,
                "reminder_create",
                json!({
                    "text":"fixture", "at":crate::parity_clock::now_ms() + 120_000
                }),
            );
            let pending = reminder_payload(reply);
            let id = pending["requestId"].as_str().unwrap();
            assert_eq!(jobs.len(), 1);
            match transition {
                "owner" => fixture.edit_config(|cfg| cfg["ownerQQ"] = json!(7001)),
                "denied" => {
                    let (status, _) = crate::console::admin_request(
                        &fixture.context,
                        "POST",
                        &format!("/api/schedule/approval:{id}/deny"),
                        Some(&json!({})),
                    );
                    assert_eq!(status, 200);
                }
                _ => {
                    crate::social_state::set_mode(&fixture.context, "chatonly", None, None)
                        .unwrap();
                }
            }
            let transport = MemoryOneBot::new();
            let sent = (jobs.pop().unwrap().deliver)(OneBot::in_memory(transport.clone()));
            if sent || !transport.calls().is_empty() {
                unexpected.push(transition);
            }
        }
        assert!(unexpected.is_empty(), "stale notices after {unexpected:?}");
    }

    #[test]
    fn reminder_owner_notice_requires_the_same_complete_request() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use crate::schedule::{Creator, NewItem, Repeat, ScheduleStore};
        for corrupt in [false, true] {
            let fixture = Fixture::new("queued-reminder", "mimic");
            let tools = fixture
                .capture(crate::config::Mode::Mimic, GROUP_KEY)
                .unwrap();
            let now = crate::parity_clock::now_ms();
            let item = ScheduleStore::new(&fixture.context)
                .create(
                    NewItem {
                        creator: Creator::Her,
                        conversation: GROUP_KEY.into(),
                        text: "original".into(),
                        at: now + 120_000,
                        repeat: Repeat::Once,
                        target_user_id: None,
                        target_name: None,
                    },
                    now,
                )
                .unwrap();
            let (reply, mut jobs) = capture_notices(
                &tools,
                "reminder_change",
                json!({"id": item.id, "text":"requested"}),
            );
            let pending = reminder_payload(reply);
            assert_eq!(jobs.len(), 1);
            let path = fixture.context.data_dir().join(crate::schedule::STORE_FILE);
            let mut stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(stored["pendingApprovals"][0]["id"], pending["requestId"]);
            stored["pendingApprovals"][0]["text"] = json!("different");
            let replacement = if corrupt {
                "{broken".to_owned()
            } else {
                stored.to_string()
            };
            std::fs::write(&path, &replacement).unwrap();
            let transport = MemoryOneBot::new();
            assert!(!(jobs.pop().unwrap().deliver)(OneBot::in_memory(
                transport.clone()
            )));
            assert!(transport.calls().is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
        }
    }

    fn queued_reminder(fixture: &Fixture) -> (String, HeldNotice) {
        let tools = fixture
            .capture(crate::config::Mode::Mimic, GROUP_KEY)
            .unwrap();
        let (reply, mut jobs) = capture_notices(
            &tools,
            "reminder_create",
            json!({
                "text":"fixture", "at":crate::parity_clock::now_ms() + 120_000
            }),
        );
        let pending = reminder_payload(reply);
        assert_eq!(jobs.len(), 1);
        (
            pending["requestId"].as_str().unwrap().to_owned(),
            jobs.pop().unwrap(),
        )
    }

    #[test]
    fn reminder_worker_one_selection_excludes_a_competing_denial_but_releases_before_send() {
        use crate::onebot::{MemoryOneBot, OneBot};
        use crate::runtime::MODE_READ_TEST_HOOK;
        use crate::schedule::ScheduleStore;
        use std::time::Duration;

        struct Restore(Option<Box<dyn FnMut(Duration)>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MODE_READ_TEST_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }
        let fixture = Fixture::new("notice-selection", "mimic");
        let (id, notice) = queued_reminder(&fixture);
        let current = crate::social_state::mode_stamp_now(&fixture.context).unwrap();
        let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let waits = observed.clone();
        let ctx = fixture.context.clone();
        let denied = std::rc::Rc::new(std::cell::Cell::new(false));
        let raced = denied.clone();
        let restore = Restore(MODE_READ_TEST_HOOK.with(|slot| {
            slot.replace(Some(Box::new(move |wait| {
                waits.borrow_mut().push(wait);
                if !raced.get() {
                    if let Ok(_gate) = crate::conversation_state::try_acquire(&ctx) {
                        ScheduleStore::new(&ctx)
                            .deny_group_approval(&id, &current, crate::parity_clock::now_ms())
                            .unwrap();
                        raced.set(true);
                    }
                }
            })))
        }));
        let ctx = fixture.context.clone();
        let transport = MemoryOneBot::new();
        transport.set_hook(move |_, _| {
            let _gate = crate::conversation_state::try_acquire(&ctx).unwrap();
            let _schedule = ctx
                .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/schedule.lock")
                .unwrap();
            None
        });
        let sent = (notice.deliver)(OneBot::in_memory(transport.clone()));
        drop(restore);
        assert_eq!(
            (
                denied.get(),
                sent,
                transport.count("send_private_msg"),
                observed.take()
            ),
            (false, true, 1, vec![Duration::ZERO]),
        );
    }

    #[test]
    fn reminder_worker_refuses_contended_verification_without_changing_the_queue() {
        use crate::onebot::{MemoryOneBot, OneBot};
        for gate in ["locks/social-v2.lock", "locks/schedule.lock"] {
            let fixture = Fixture::new("notice-busy", "mimic");
            let (_, notice) = queued_reminder(&fixture);
            let path = fixture.context.data_dir().join(crate::schedule::STORE_FILE);
            let before = std::fs::read(&path).unwrap();
            let held = fixture
                .context
                .open_locked_file(crate::runtime::RuntimeArea::Data, gate)
                .unwrap();
            let transport = MemoryOneBot::new();
            let sent = (notice.deliver)(OneBot::in_memory(transport.clone()));
            drop(held);
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(
                !sent && transport.calls().is_empty(),
                "unverified delivery under {gate}"
            );
        }
    }

    #[test]
    fn reminder_worker_rejects_identical_request_from_a_new_queue_generation() {
        use crate::onebot::{MemoryOneBot, OneBot};
        let fixture = Fixture::new("notice-generation", "mimic");
        let (_, notice) = queued_reminder(&fixture);
        let path = fixture.context.data_dir().join(crate::schedule::STORE_FILE);
        let before: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        crate::social_state::set_mode(&fixture.context, "chatonly", None, None).unwrap();
        crate::social_state::set_mode(&fixture.context, "mimic", None, None).unwrap();
        let mut after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_ne!(after["reminderRetirement"], before["reminderRetirement"]);
        after["pendingApprovals"] = before["pendingApprovals"].clone();
        let restored = after.to_string();
        std::fs::write(&path, &restored).unwrap();
        let transport = MemoryOneBot::new();
        assert!(!(notice.deliver)(OneBot::in_memory(transport.clone())));
        assert!(transport.calls().is_empty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), restored);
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
                "history_lookup",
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
                "history_lookup",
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
                "history_lookup",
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
                "history_lookup",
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
                        ) && matches!(*name, PERSONA_SUGGEST_EDIT | "history_lookup"))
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
            tools.prepare(&call("qq_status", json!("{"))).is_err(),
            "unparseable Chat arguments must be refused even for a tool with no required fields"
        );
        assert!(
            tools.prepare(&call("qq_status", json!({}))).is_ok(),
            "the menu's own tools still pass"
        );
    }

    #[test]
    fn persona_publication_rechecks_the_admitted_profile_and_token() {
        use crate::config::Mode;
        let fixture = Fixture::new("persona-authority", "chat");
        let tools = fixture.capture(Mode::ChatOnly, OWNER_KEY).unwrap();
        let admitted = tools.authority.as_ref().unwrap();
        drop(admitted.persona_permission().unwrap());
        fixture.set_mode("closed-agent");
        assert!(matches!(admitted.persona_permission(), Err((403, _))));
        fixture.set_mode("chat");
        crate::social_state::ensure_or_rotate(&fixture.context, OWNER_KEY, true).unwrap();
        assert!(matches!(admitted.persona_permission(), Err((403, _))));
    }

    #[test]
    fn persona_publication_never_waits_for_a_busy_settings_snapshot() {
        let fixture = Fixture::new("persona-no-wait", "chat");
        let ctx = &fixture.context;
        crate::settings::apply_conversation(
            ctx, GROUP_KEY, "conversation.voiceTts", &json!(true), "fixture", "console",
        ).unwrap();
        let tools = fixture.capture(crate::config::Mode::ChatOnly, OWNER_KEY).unwrap();
        let reads = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = reads.clone();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |tx| {
                count.set(count.get() + 1);
                let wait: i64 = tx.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
                assert_eq!(wait, 0);
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None,
                ))
            }));
        });
        let result = tools.authority.as_ref().unwrap().persona_permission();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert!(matches!(result, Err((503, _))));
        assert!((1..=2).contains(&reads.get()));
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

    thread_local! {
        pub(super) static LAST_SUBMISSION: std::cell::Cell<Option<String>> = const { std::cell::Cell::new(None) };
    }

    fn expect_trace(expected: &str) {
        assert!(LAST_SUBMISSION.take().as_deref() == Some(expected), "unexpected final read classification");
    }

    #[test]
    fn menu_final_snapshot_distinguishes_expiry_admission_and_config() {
        let fixture = Fixture::new("snapshot-stages", "mimic");
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let menu = tools.model_tools().unwrap_or_else(|_| panic!("expected a live menu"));
        let refuse = |deadline, code| {
            assert!(matches!(tools.submission_view(&fixture.context, &menu, deadline), Err(CheckError::Unavailable(_))));
            expect_trace(code);
        };
        refuse(std::time::Instant::now(), "direct deadline unavailable");
        let bound = || std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET;
        std::fs::write(fixture.root.join("data/settings.db"), b"bad").unwrap();
        refuse(bound(), "direct admission unavailable");
        std::fs::write(fixture.root.join("config/config.json"), b"bad").unwrap();
        refuse(bound(), "direct config unavailable");
    }

    #[test]
    fn service_loss_rechecks_captured_authority_at_model_and_tool_submission() {
        use crate::config::Mode;

        for mode in [Mode::ClosedAgent, Mode::ChatOnly, Mode::Mimic] {
            let fixture = Fixture::new("service-submission", mode.as_str());
            fixture.edit_config(|cfg| cfg["rollout"] = json!({"rustGroups":[OWNER_KEY, GROUP_KEY]}));
            let context = &fixture.context;
            let tools = fixture.capture(mode, OWNER_KEY).unwrap();
            let menu = tools.model_tools().unwrap_or_else(|_| panic!("expected a live menu"));
            let submit = || tools.submission_view(
                context, &menu, std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET,
            );
            let before = submit().unwrap_or_else(|_| panic!("initial submission refused"));
            assert!(tools.check_dispatch_authority(context, &before).is_ok());
            let token = crate::social_state::token(context, OWNER_KEY).unwrap();
            // Direct policy publication leaves the admitted credential in place until repair.
            crate::settings::apply(context, "rollout.rustGroups", &json!([GROUP_KEY]), "administrator", "console").unwrap();
            let current = context.load_config().unwrap();
            assert_eq!(crate::social_state::token(context, OWNER_KEY).unwrap(), token);
            assert_eq!(current["allow"], before["allow"]);
            assert_eq!(current["rollout"]["rustGroups"], json!([GROUP_KEY]));
            let dispatch = tools.check_dispatch_authority(context, &current);
            let submission = submit();
            if mode == Mode::ClosedAgent {
                assert!(dispatch.is_ok() && submission.is_ok());
            } else {
                assert!(matches!(dispatch, Err(CheckError::Revoked(_))), "{mode} tool grant survived");
                assert!(matches!(submission, Err(CheckError::Revoked(_))), "{mode} model grant survived");
                assert!(fixture.capture(mode, GROUP_KEY).is_ok());
            }
        }
    }

    #[test]
    fn menu_final_snapshot_cannot_outlive_its_deadline_after_settings() {
        use std::sync::mpsc;
        use std::time::Instant;

        let fixture = Fixture::new("expired-menu", "mimic");
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let menu = tools.model_tools().unwrap_or_else(|_| panic!("expected a live menu"));
        let (_hold, held) = mpsc::channel::<()>();
        let (entered, observed) = mpsc::channel();
        let deadline = Instant::now() + crate::briefing::WAKE_RECALL_BUDGET;
        crate::runtime::MODE_READ_TEST_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |wait| {
                entered.send(wait).unwrap();
                assert_eq!(
                    held.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Err(mpsc::RecvTimeoutError::Timeout),
                );
            }));
        });
        let result = tools.submission_view(&fixture.context, &menu, deadline);
        crate::runtime::MODE_READ_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        expect_trace("direct deadline unavailable");
        assert_eq!(observed.try_recv().unwrap(), std::time::Duration::ZERO);
        assert!(Instant::now() >= deadline);
        assert!(matches!(result, Err(CheckError::Unavailable(_))),
            "an expired authority snapshot was accepted after the mode read");
    }

    struct OverlayHook;

    impl Drop for OverlayHook {
        fn drop(&mut self) {
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| slot.borrow_mut().take());
        }
    }

    #[derive(Default)]
    struct SubmissionTiming {
        started: std::cell::Cell<Option<std::time::Instant>>,
        first: std::cell::Cell<Option<std::time::Instant>>,
        write_start: std::cell::Cell<Option<std::time::Instant>>,
        write_return: std::cell::Cell<Option<std::time::Instant>>,
        second: std::cell::Cell<Option<std::time::Instant>>,
    }

    impl SubmissionTiming {
        fn phases(&self) -> String {
            let start = self.started.get().unwrap();
            let offset = |phase: &std::cell::Cell<Option<std::time::Instant>>| {
                phase.get().map(|at| format!("{:?}", at.duration_since(start)))
                    .unwrap_or_else(|| "missing".into())
            };
            format!(
                "first={} write_start={} write_return={} second={}",
                offset(&self.first), offset(&self.write_start),
                offset(&self.write_return), offset(&self.second),
            )
        }

        fn check(
            &self, bound: std::time::Instant,
            returned: std::time::Instant, failures: usize, code: i32, revoke: bool, reads: usize,
        ) {
            assert!(
                returned < bound,
                "submission took {:?} for {failures} failures (code {code}, revoke {revoke}, reads {reads}, final={} {})",
                returned.duration_since(self.started.get().unwrap()),
                LAST_SUBMISSION.take().as_deref().unwrap_or("unknown"),
                self.phases(),
            );
        }
    }

    #[test]
    fn menu_final_snapshot_timeout_preserves_the_read_trace() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let bound = started + crate::briefing::WAKE_RECALL_BUDGET;
        LAST_SUBMISSION.set(Some("direct deadline unavailable".into()));
        let failure = std::panic::catch_unwind(|| {
            let timing = SubmissionTiming::default();
            timing.started.set(Some(started));
            timing.first.set(Some(started + Duration::from_millis(1)));
            timing.write_start.set(Some(started + Duration::from_millis(2)));
            timing.write_return.set(Some(started + Duration::from_millis(3)));
            timing.check(bound, bound, 1, rusqlite::ffi::SQLITE_BUSY, true, 1);
        }).expect_err("deadline equality was accepted");
        let text = failure.downcast_ref::<String>().expect("missing timeout diagnostic");
        assert!(text.contains("submission took") && text.contains("reads 1"));
        assert!(text.contains("final=direct deadline unavailable"), "missing final read trace");
        assert!(text.contains("first=1ms write_start=2ms write_return=3ms second=missing"));
        assert!(LAST_SUBMISSION.take().is_none());
    }

    #[test]
    fn menu_final_snapshot_reopens_a_transient_settings_read_once_and_still_checks_permissions() {
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Instant;

        let fixture = Fixture::new("submission-settings", "mimic");
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({"enabled":true,"tools":{"sendVoice":true},
                "voice":{"enabled":true,"tts":{"enabled":true}}});
        });
        let context = &fixture.context;
        crate::settings::apply_conversation(
            context, GROUP_KEY, "conversation.voiceTts", &json!(true), "fixture", "console",
        ).unwrap();
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let menu = tools.model_tools().unwrap_or_else(|_| panic!("expected a live menu"));
        assert!(menu.iter().any(|tool| tool.name.as_str() == "qq_say_voice"));
        let submit = |failures: usize, code, revoke: bool| {
            let reads = Rc::new(Cell::new(0));
            let observed = reads.clone();
            // The writer is part of the stimulus. Open it before the read's
            // deadline, but revoke only inside the first live read snapshot.
            let writer = revoke.then(|| {
                let writer = rusqlite::Connection::open(context.data_dir().join("settings.db"))
                    .unwrap_or_else(|_| panic!("writer_open"));
                assert!(writer.busy_timeout(std::time::Duration::ZERO).is_ok(), "writer_timeout");
                writer
            });
            let phases = Rc::new(SubmissionTiming::default());
            let timing = phases.clone();
            let hook = OverlayHook;
            crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |tx| {
                    let current = observed.get() + 1;
                    observed.set(current);
                    if current == 1 {
                        timing.first.set(Some(Instant::now()));
                    } else if current == 2 {
                        timing.second.set(Some(Instant::now()));
                    }
                    let wait: i64 = tx.query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                        .unwrap_or_else(|_| panic!("reader_timeout"));
                    assert_eq!(wait, 0, "the final snapshot must not queue on a writer");
                    if let Some(other) = &writer {
                        let value: String = tx.query_row(
                            "SELECT value FROM conversation_settings WHERE conversation=?1 AND key='conversation.voiceTts'",
                            [GROUP_KEY], |row| row.get(0),
                        ).unwrap_or_else(|_| panic!("reader_permission"));
                        if current == 1 {
                            assert!(value == "true", "withdrawal visible before commit");
                            timing.write_start.set(Some(Instant::now()));
                            let changed = other.execute(
                                "UPDATE conversation_settings SET value='false' WHERE conversation=?1 AND key='conversation.voiceTts'",
                                [GROUP_KEY],
                            );
                            timing.write_return.set(Some(Instant::now()));
                            assert!(matches!(changed, Ok(1)), "writer_update final=unknown {}", timing.phases());
                        } else {
                            assert!(value == "false", "withdrawal missing after reopen");
                        }
                    }
                    if current > failures {
                        return Ok(());
                    }
                    Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None))
                }));
            });
            LAST_SUBMISSION.set(None);
            let started = Instant::now();
            phases.started.set(Some(started));
            let bound = started + crate::briefing::WAKE_RECALL_BUDGET;
            let result = tools.submission_view(context, &menu, bound);
            let returned = Instant::now();
            drop(hook);
            phases.check(bound, returned, failures, code, revoke, reads.get());
            (result, reads.get())
        };
        let (recovered, reads) = submit(1, rusqlite::ffi::SQLITE_BUSY, false);
        expect_trace("sql_retry ready allowed");
        assert!(recovered.is_ok(), "a brief settings transition lost an otherwise valid submission");
        assert_eq!(reads, 2);
        let (persistent, reads) = submit(3, rusqlite::ffi::SQLITE_BUSY, false);
        expect_trace("sql_retry sql_transient unavailable");
        assert!(matches!(persistent, Err(CheckError::Unavailable(_))));
        assert_eq!(reads, 2);
        let (invalid, reads) = submit(1, rusqlite::ffi::SQLITE_CORRUPT, false);
        expect_trace("direct sql unavailable");
        assert!(matches!(invalid, Err(CheckError::Unavailable(_))));
        assert_eq!(reads, 1);
        let (interrupted, reads) = submit(1, rusqlite::ffi::SQLITE_INTERRUPT, false);
        expect_trace("direct interrupted unavailable");
        assert!(matches!(interrupted, Err(CheckError::Unavailable(_))));
        assert_eq!(reads, 1);
        let (revoked, reads) = submit(1, rusqlite::ffi::SQLITE_BUSY, true);
        expect_trace("sql_retry ready revoked");
        assert!(matches!(revoked, Err(CheckError::Revoked(_))));
        assert_eq!(reads, 2);
    }

    #[test]
    fn menu_final_mimic_snapshot_requires_a_verified_conversation_voice_grant() {
        let fixture = Fixture::new("menu-voice-grant", "mimic");
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({"enabled":true,"tools":{"sendVoice":true},
                "voice":{"enabled":true,"tts":{"enabled":true}}});
        });
        let tools = fixture
            .capture(crate::config::Mode::Mimic, GROUP_KEY)
            .unwrap();
        let menu = tools
            .model_tools()
            .unwrap_or_else(|_| panic!("expected a live menu"));
        assert!(menu.iter().any(|tool| tool.name.as_str() == "qq_say_voice"));
        let final_check = || {
            tools.submission_view(
                &fixture.context,
                &menu,
                std::time::Instant::now() + std::time::Duration::from_millis(250),
            )
        };
        assert!(
            final_check().is_ok(),
            "an absent override should inherit the global grant"
        );
        let update = |value: bool| {
            crate::settings::apply_conversation(
                &fixture.context,
                GROUP_KEY,
                "conversation.voiceTts",
                &json!(value),
                "fixture",
                "console",
            )
            .unwrap()
        };
        update(false);
        assert!(
            final_check().is_err(),
            "a withdrawn override reached the model"
        );
        update(true);
        assert!(final_check().is_ok(), "a valid local override was lost");
        let db =
            rusqlite::Connection::open(fixture.context.data_dir().join("settings.db")).unwrap();
        assert_eq!(db.execute("UPDATE conversation_settings SET value='42' WHERE conversation=?1 AND key='conversation.voiceTts'", [GROUP_KEY]).unwrap(),1);
        assert!(
            final_check().is_err(),
            "unverifiable final override inherited the global voice grant"
        );
    }

    #[test]
    fn menu_final_snapshot_resolves_scoped_learning_without_changing_global_settings() {
        let fixture = Fixture::new("menu-learning-grant", "chat");
        let set_temporary = |value: bool| {
            crate::settings::apply_conversation(
                &fixture.context,
                GROUP_KEY,
                "conversation.temporary",
                &json!(value),
                "fixture",
                "console",
            )
            .unwrap();
        };
        fixture.edit_config(|cfg| cfg["memory"] = json!({"temporary": true}));
        set_temporary(false);
        let tools = fixture
            .capture(crate::config::Mode::ChatOnly, GROUP_KEY)
            .unwrap();
        let menu = tools
            .model_tools()
            .unwrap_or_else(|_| panic!("expected a live menu"));
        assert!(menu.iter().any(|tool| tool.name.as_str() == "memory_write"));
        let submit = || {
            tools.submission_view(
                &fixture.context,
                &menu,
                std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET,
            )
        };
        let view = submit().unwrap_or_else(|_| panic!("the final menu lost the scoped learning grant"));
        assert!(crate::settings::TEMPORARY.switch(&view), "the scoped grant changed global policy");
        fixture.edit_config(|cfg| cfg["memory"]["temporary"] = json!(false));
        set_temporary(true);
        assert!(
            matches!(submit(), Err(CheckError::Revoked(_))),
            "the final menu kept a withdrawn scoped learning grant"
        );
        let db =
            rusqlite::Connection::open(fixture.context.data_dir().join("settings.db")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE conversation_settings SET value='42' WHERE conversation=?1 AND key='conversation.temporary'",
                [GROUP_KEY],
            )
            .unwrap(),
            1
        );
        assert!(
            matches!(submit(), Err(CheckError::Unavailable(_))),
            "the final menu inherited learning permission from an unreadable scope"
        );
        let without_write = tools
            .model_tools()
            .unwrap_or_else(|_| panic!("expected ordinary conversation tools"));
        assert!(!without_write.iter().any(|tool| tool.name.as_str() == "memory_write"));
        assert!(tools
            .submission_view(
                &fixture.context,
                &without_write,
                std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET,
            )
            .is_ok(), "an unreadable learning scope blocked an ordinary request");
    }

    #[test]
    fn extraction_tool_grant_narrows_on_withdrawal_and_stays_narrow_after_reopening() {
        for policy in ["temporary", "disabled"] {
            let fixture = Fixture::new(policy, "closed-agent");
            let capture = || fixture.capture(crate::config::Mode::ClosedAgent, OWNER_KEY).unwrap();
            let active = capture();
            let write = call(
                "memory_write",
                json!({
                    "key":OWNER_KEY, "token":"", "kind":"event", "content":"temporary event"
                }),
            );
            let prepared = active.prepare(&write).unwrap();
            fixture.edit_config(|cfg| {
                cfg["memory"]["enabled"] = json!(false);
                if policy == "temporary" {
                    cfg["memory"]["temporary"] = json!(true);
                } else {
                    cfg["memory"]["learning"]["mode"] = json!("disabled");
                }
            });
            assert!(
                !offered(&active).iter().any(|name| name == "memory_write"),
                "the next request still offered a lasting write"
            );
            assert_eq!(active.dispatch(&write, &prepared)["isError"], true);
            let restricted = capture();
            assert!(restricted.prepare(&write).is_err());
            assert!(offered(&restricted)
                .iter()
                .any(|name| name == "memory_search"));
            let fresh = RuntimeContext::from_root(&fixture.root).unwrap();
            let cfg = fresh.load_config().unwrap();
            let menu = crate::mcp::discovered_tools_for_runtime(
                Some(&fresh),
                &cfg,
                Some(crate::config::Mode::ClosedAgent),
                Some(OWNER_KEY),
            );
            assert!(!names(&menu).contains(&"memory_write"));
            fixture.edit_config(|cfg| cfg["memory"] = json!({"enabled":false}));
            assert!(
                restricted.prepare(&write).is_err(),
                "no retroactive widening"
            );
            assert!(
                capture().prepare(&write).is_ok(),
                "recall is a separate permission"
            );
            let memory = crate::memory::open_store(&fresh, &cfg).unwrap();
            let owner = memory.for_reader(OWNER_KEY);
            assert!(owner.active_memories_for_hygiene().unwrap().is_empty());
            assert!(owner.dated_events(Some(OWNER_KEY), 10).unwrap().is_empty());
        }
    }

    #[test]
    fn extraction_prepared_memory_write_rechecks_the_original_learning_revision() {
        let fixture = Fixture::new("prepared-learning", "closed-agent");
        let generation = fixture.generation(OWNER_KEY);
        let context = &fixture.context;
        let cfg = context.load_config().unwrap();
        let admission = crate::social_state::capture_admission(context, OWNER_KEY).unwrap();
        assert!(admission.learning_revision.is_some());
        let tools = Tools::capture_with_learning(
            context,
            &cfg,
            crate::config::Mode::ClosedAgent,
            OWNER_KEY,
            &generation,
            WriteLearning::Original(admission.learning_revision),
        )
        .unwrap();
        let menu = tools.model_tools().unwrap_or_else(|_| panic!("expected a live menu"));
        let write = call(
            "memory_write",
            json!({"key":OWNER_KEY,"token":"","content":"a pending observation"}),
        );
        let arguments = tools.prepare(&write).unwrap();
        for temporary in [true, false] {
            crate::settings::apply_conversation(
                context, OWNER_KEY, "conversation.temporary", &json!(temporary), "fixture", "console",
            )
            .unwrap();
        }
        assert!(crate::settings::learning_allowed(
            Some(context), &context.load_config().unwrap(), Some(OWNER_KEY),
        ).unwrap());
        let outcome = tools.dispatch(&write, &arguments);
        assert_eq!(outcome["structuredContent"]["class"], "refusal", "{outcome}");
        assert!(!crate::memory::db_exists_for_runtime(context).unwrap());
        assert!(matches!(
            tools.submission_view(
                context, &menu, std::time::Instant::now() + crate::briefing::WAKE_RECALL_BUDGET,
            ),
            Err(CheckError::Revoked(_)),
        ));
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

    fn history_fixture(label: &str) -> Fixture {
        let fixture = Fixture::new(label, "mimic");
        fixture.edit_config(|cfg| {
            cfg["socialV2"] = json!({"context":{"stripFromModelText":["BLOCK"]}});
            cfg["time"] = json!({"zone":"UTC"});
        });
        drop(crate::harness::store::Store::open(&fixture.context).unwrap());
        fixture
    }

    fn history_row(f: &Fixture, key: &str, id: i64, sender: &str, day: i64, text: &str) {
        crate::social_state::record_reserved2_incoming(
            &f.context, &json!({}), key, &format!("receipt-{id}"),
            json!({"messageId":id.to_string(),"sender":sender,"userId":if sender=="Elm" {"101"} else {"102"},
                "text":text,"time":day*86_400_000}),
        ).unwrap();
    }

    fn history_call(tools: &Tools, selector: Value) -> Value {
        let request = call("history_lookup", selector);
        let result = tools.dispatch(&request, &tools.prepare(&request).unwrap());
        assert_ne!(result["isError"], true, "{result}");
        result
    }

    fn history_payload(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn history_lookup_filters_the_visible_conversation_before_taking_the_limit() {
        let f = history_fixture("history-visible");
        let tools = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        history_row(&f, GROUP_KEY, 90, "Elm", 1, "river BLOCK bend");
        history_row(&f, OWNER_KEY, 90, "Elm", 1, "river privateonly");
        for i in 1..=21 {
            history_row(&f, GROUP_KEY, 100 + i, "Elm", 2, "river later");
            history_row(&f, GROUP_KEY, 200 + i, "Pine", 1, "river same day");
            history_row(&f, GROUP_KEY, 300 + i, "BLOCK", 2, "BLOCK");
        }
        let query = |selector| {
            let result = history_call(&tools, selector);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(
                !text.contains("privateonly") && !text.contains("BLOCK"),
                "{text}"
            );
            history_payload(&result)
        };
        let first = query(
            json!({"keyword":"RIVER","speaker":"101","fromDate":"1970-01-02","toDate":"1970-01-02","limit":1}),
        );
        assert_eq!(first["messages"].as_array().unwrap().len(), 1);
        assert_eq!(first["messages"][0]["text"], "river 【已隐藏】 bend");
        assert_eq!(first["messages"][0]["seq"], 1);
        assert_eq!(first["messages"][0]["messageId"], "90");
        assert_eq!(query(json!({"keyword":"BLOCK"}))["messages"], json!([]));
        assert_eq!(query(json!({"speaker":"BLOCK"}))["messages"], json!([]));
        assert_eq!(query(json!({"speaker":"Elm","toDate":"1970-01-02"})), first);
        assert_eq!(
            query(json!({"fromDate":"1970-01-03","limit":1}))["messages"][0]["seq"],
            64
        );
        assert_eq!(
            query(json!({"speaker":"Pine"}))["messages"]
                .as_array()
                .unwrap()
                .len(),
            20
        );
        assert_eq!(
            query(json!({"fromSeq":2,"toSeq":3}))["messages"][1]["seq"],
            3
        );
        assert_eq!(
            query(json!({"aroundSeq":1,"radius":1}))["messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(query(json!({"aroundSeq":65}))["messages"], json!([]));

        let request = call("history_lookup", json!({"aroundSeq":1}));
        let args = tools.prepare(&request).unwrap();
        crate::social_state::ensure_or_rotate(&f.context, GROUP_KEY, true).unwrap();
        assert_eq!(tools.dispatch(&request, &args)["isError"], true);
        assert_eq!(
            crate::mcp::call_prepared("history_lookup", &args, &f.context)["isError"],
            true
        );
    }

    #[test]
    fn history_lookup_limits_the_serialized_packet_and_reports_pruned_gaps() {
        let f = history_fixture("history-budget");
        f.edit_config(|cfg| cfg["harness"] = json!({"toolResultChars":1_000}));
        let tools = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        history_row(&f, GROUP_KEY, 1, "Elm", 1, "prune");
        history_row(&f, GROUP_KEY, 2, "Elm", 1, "left");
        history_row(&f, GROUP_KEY, 3, "Elm", 1, &"A\\\"🎏BLOCK\n".repeat(1_000));
        history_row(&f, GROUP_KEY, 4, "Elm", 1, "right");
        let db =
            crate::harness::store::database_path(&f.context, crate::runtime::PathIntent::WriteFile)
                .unwrap();
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute(
            "DELETE FROM verbatim_messages WHERE conversation=?1 AND seq=1",
            [GROUP_KEY],
        )
        .unwrap();
        conn.execute(
            "UPDATE verbatim_state SET retained=3,pruned_through=1 WHERE conversation=?1",
            [GROUP_KEY],
        )
        .unwrap();
        for args in [json!({"aroundSeq":3}), json!({"keyword":"A"})] {
            let result = history_call(&tools, args);
            assert!(result.to_string().chars().count() <= 1_000);
            let packet = history_payload(&result);
            assert_eq!(packet["partial"], true);
            assert_eq!(packet["earliestSeq"], 2);
            assert_eq!(packet["messages"][0]["seq"], 3);
            let text = packet["messages"][0]["text"].as_str().unwrap();
            assert!(
                text.starts_with("A\\\"🎏【已隐藏】") && text.ends_with('…'),
                "{text}"
            );
        }
        let gap = history_payload(&history_call(&tools, json!({"fromSeq":1,"toSeq":2})));
        assert_eq!(gap["partial"], true);
        assert_eq!(gap["availability"]["pruned"], true);
        assert_eq!(gap["messages"][0]["seq"], 2);
        let gone = history_payload(&history_call(&tools, json!({"aroundSeq":1})));
        assert_eq!(gone["messages"], json!([]));
        assert_eq!(gone["unavailable"], true);
    }

    #[test]
    fn history_lookup_replay_rechecks_scope_generation_source_and_visibility() {
        let f = history_fixture("history-replay");
        let tools = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        history_row(&f, GROUP_KEY, 80, "Elm", 1, "slope");
        history_row(&f, GROUP_KEY, 81, "Pine", 1, "forest");
        history_row(&f, OWNER_KEY, 80, "Elm", 1, "privateonly");
        let render = |value: &Value| {
            crate::harness::filter_tool_outcome_for_model(&f.context, "history_lookup", value).unwrap()
        };
        let saved = history_call(&tools, json!({"fromSeq":1,"toSeq":2}));
        let first = render(&saved);
        assert!(first.get("_meta").is_none());
        assert_eq!(
            history_payload(&first)["messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // A receipt from another branch cannot identify a replacement at the same number.
        let db =
            crate::harness::store::database_path(&f.context, crate::runtime::PathIntent::WriteFile)
                .unwrap();
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute("UPDATE verbatim_messages SET source='replacement',text='forkonly' WHERE conversation=?1 AND seq=1", [GROUP_KEY]).unwrap();
        let partial = render(&saved);
        assert!(!partial.to_string().contains("slope") && !partial.to_string().contains("forkonly"));
        assert_eq!(history_payload(&partial)["partial"], true);
        assert_eq!(history_payload(&partial)["messages"][0]["seq"], 2);

        f.edit_config(|cfg| cfg["socialV2"]["context"]["stripFromModelText"] = json!(["forest"]));
        assert!(!render(&saved).to_string().contains("forest"));
        let mut legacy = saved.clone();
        legacy.as_object_mut().unwrap().remove("_meta");
        assert_eq!(render(&legacy)["isError"], true);
        let request = call("history_lookup", json!({"aroundSeq":1}));
        let mut prepared = tools.prepare(&request).unwrap();
        prepared["key"] = json!(OWNER_KEY);
        prepared["token"] =
            json!(crate::social_state::ensure_or_rotate(&f.context, OWNER_KEY, false).unwrap());
        assert_eq!(tools.dispatch(&request, &prepared)["isError"], true);
        crate::social_state::ensure_or_rotate(&f.context, GROUP_KEY, true).unwrap();
        assert_eq!(render(&saved)["isError"], true);
    }

    #[test]
    fn history_lookup_and_message_detail_verify_the_local_private_peer_before_masking() {
        let fixture = history_fixture("detail-peer");
        let tools = fixture
            .capture(crate::config::Mode::Mimic, OWNER_KEY)
            .unwrap();
        history_row(&fixture, OWNER_KEY, 79, "Elm", 1, "otherpeer");
        crate::social_state::record_reserved2_incoming(
            &fixture.context,
            &json!({}),
            OWNER_KEY,
            "peer-receipt",
            json!({"messageId":"80","sender":"Ash","userId":"8808","text":"goodpeer","time":3}),
        )
        .unwrap();
        fixture.edit_config(|cfg| {
            cfg["socialV2"]["context"]["stripFromModelText"] = json!(["101", "8808"])
        });
        let detail = |mut selector: Value| {
            selector["key"] = json!(OWNER_KEY);
            selector["token"] = json!("");
            let request = call("qq_get_message_detail", selector);
            let args = tools.prepare(&request).unwrap();
            history_payload(&tools.dispatch(&request, &args))
        };
        assert_eq!(detail(json!({"seq":2}))["info"]["text"], "goodpeer");
        assert_eq!(
            detail(json!({"messageId":"80"}))["info"]["text"],
            "goodpeer"
        );
        assert_eq!(detail(json!({"seq":1}))["info"], Value::Null);
        assert_eq!(detail(json!({"messageId":"79"}))["info"], Value::Null);
        let hits = history_payload(&history_call(&tools, json!({"fromSeq":1,"toSeq":2})));
        assert_eq!(hits["messages"].as_array().unwrap().len(), 1);
        assert_eq!(hits["messages"][0]["text"], "goodpeer");
        assert_eq!(hits["earliestSeq"], 2);
        assert!(
            history_payload(&history_call(&tools, json!({"keyword":"otherpeer"})))["messages"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn message_detail_replay_reauthorizes_the_original_record_without_remote_reads() {
        let f = history_fixture("detail-replay");
        let tools = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        history_row(&f, GROUP_KEY, 90, "Elm", 1, "cairn BLOCK");
        let request = call(
            "qq_get_message_detail",
            json!({"seq":1,"key":GROUP_KEY,"token":""}),
        );
        let args = tools.prepare(&request).unwrap();
        let saved = tools.dispatch(&request, &args);
        let render = || {
            crate::harness::filter_tool_outcome_for_model(&f.context, "qq_get_message_detail", &saved)
                .unwrap()
        };
        assert_ne!(saved["isError"], true, "{saved}");
        assert_eq!(
            history_payload(&render())["info"]["text"],
            "cairn 【已隐藏】"
        );
        assert!(render().get("_meta").is_none());
        let direct = crate::qq_tools::call_tool("qq_get_message_detail", &args, &f.context);
        assert!(!direct.is_error);
        assert_eq!(direct.content, *render()["content"].as_array().unwrap());
        f.edit_config(|cfg| cfg["socialV2"]["context"]["stripFromModelText"] = json!(["cairn"]));
        assert!(!render().to_string().contains("cairn"));
        f.edit_config(|cfg| cfg["socialV2"]["context"]["stripFromModelText"] = json!(["BLOCK"]));
        assert_eq!(
            history_payload(&render())["info"]["text"],
            "cairn 【已隐藏】"
        );
        crate::social_state::clear_history(&f.context, GROUP_KEY).unwrap();
        assert_eq!(render()["isError"], true);
        assert_eq!(tools.dispatch(&request, &args)["isError"], true);
    }

    #[test]
    fn history_lookup_requires_one_explicit_selector() {
        let fixture = Fixture::new("history-selector", "mimic");
        let group = fixture
            .capture(crate::config::Mode::Mimic, GROUP_KEY)
            .unwrap();
        for bad in [
            json!({}),
            json!({"limit":1}),
            json!({"radius":3}),
            json!({"aroundSeq":0}),
            json!({"aroundSeq":2,"radius":10}),
            json!({"aroundSeq":1,"scope":"*"}),
            json!({"aroundSeq":2,"keyword":"river"}),
            json!({"aroundSeq":2,"fromSeq":1,"toSeq":5}),
            json!({"fromSeq":2}),
            json!({"fromSeq":3,"toSeq":2}),
            json!({"fromSeq":-1,"toSeq":2}),
            json!({"fromSeq":1,"toSeq":2,"speaker":"member"}),
            json!({"keyword":"river","radius":1}),
            json!({"keyword":" "}),
            json!({"keyword":"!"}),
            json!({"speaker":"  "}),
            json!({"speaker":"member","limit":21}),
            json!({"speaker":"member","limit":0}),
            json!({"speaker":"member","limit":1.2}),
            json!({"fromDate":"2024-02-30"}),
            json!({"fromDate":"2024-02-29","toDate":"2024-02-28"}),
            json!({"toDate":"2024-02-29T00:00"}),
            json!({"aroundSeq":u64::MAX}),
            json!({"key":OWNER_KEY,"aroundSeq":1}),
            json!({"token":"stale","aroundSeq":1}),
        ] {
            assert!(
                group.prepare(&call("history_lookup", bad.clone())).is_err(),
                "{bad}"
            );
        }
        for valid in [
            json!({"aroundSeq":1,"radius":0}),
            json!({"fromSeq":2,"toSeq":2,"limit":1}),
            json!({"speaker":"member"}),
            json!({"fromDate":"2024-02-29"}),
            json!({"toDate":"2024-02-29"}),
            json!({"keyword":"river","speaker":"member","fromDate":"2024-02-29","toDate":"2024-02-29"}),
        ] {
            let args = group.prepare(&call("history_lookup", valid)).unwrap();
            assert_eq!(args["key"], GROUP_KEY);
            assert!(!args["token"].as_str().unwrap().is_empty());
        }
    }

    #[test]
    fn memory_tool_reads_settings_outside_social_and_restore_gates() {
        use std::{cell::Cell, rc::Rc};

        let fixture = Fixture::new("memory-gates", "mimic");
        let context = &fixture.context;
        crate::settings::apply(
            context, "memory.inject.relatedTopK", &json!(1), "fixture", "console",
        )
        .unwrap();
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let write = call("memory_write", json!({"key":GROUP_KEY, "token":"", "content":"pear"}));
        let args = tools.prepare(&write).unwrap();
        let probe = context.clone();
        let observed = Rc::new(Cell::new(0));
        let reads = observed.clone();
        let busy = Rc::new(Cell::new(false));
        let held = busy.clone();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_| {
                reads.set(reads.get() + 1);
                for path in ["locks/restore-writers.lock", "locks/social-v2.lock"] {
                    if probe.open_locked_file(crate::runtime::RuntimeArea::Data, path).is_err() {
                        held.set(true);
                    }
                }
                Ok(())
            }));
        });
        let result = tools.dispatch(&write, &args);
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_ne!(result["isError"], true);
        assert!(observed.get() > 0);
        assert!(!busy.get(), "memory action held a gate across the settings read");
    }

    #[test]
    fn memory_tool_rechecks_pause_after_social_contention() {
        let fixture = Fixture::new("memory-pause", "mimic");
        let tools = fixture
            .capture(crate::config::Mode::Mimic, GROUP_KEY)
            .unwrap();
        let write = call(
            "memory_write",
            json!({"key":GROUP_KEY, "token":"", "content":"pending"}),
        );
        let args = tools.prepare(&write).unwrap();
        let ctx = fixture.context.clone();
        let mut doc = ctx.read_social_state().unwrap();
        doc["paused"] = json!(true);
        let gate = crate::conversation_state::try_acquire(&ctx).unwrap();
        crate::conversation_state::on_gate_contention(move || {
            ctx.write_atomic(
                crate::runtime::RuntimeArea::Data,
                "social-v2.json",
                doc.to_string().as_bytes(),
            )
            .unwrap();
            drop(gate);
        });
        let result = tools.dispatch(&write, &args);
        assert_eq!(result["isError"], true);
        assert_eq!(fixture.context.read_social_state().unwrap()["paused"], true);
        assert!(!crate::memory::db_exists_for_runtime(&fixture.context).unwrap());
    }

    #[test]
    fn memory_search_directory_is_scoped_filtered_and_rechecks_generation() {
        let f = Fixture::new("memory-directory", "mimic");
        f.edit_config(|cfg| {
            cfg["socialV2"] = json!({"context":{"stripFromModelText":["BLOCK"]}});
        });
        let group = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let owner = f.capture(crate::config::Mode::Mimic, OWNER_KEY).unwrap();
        for (tools, key, subject) in [(&group, GROUP_KEY, "BLOCKtea"), (&owner, OWNER_KEY, "privateonly")] {
            let write = call("memory_write", json!({"key":key, "token":"", "subject":subject, "content":"bodyonly"}));
            let result = tools.dispatch(&write, &tools.prepare(&write).unwrap());
            assert_ne!(result["isError"], true, "{result}");
        }
        let directory = |key| call("memory_search", json!({"key":key, "token":"", "directory":true}));
        let request = directory(GROUP_KEY);
        let args = group.prepare(&request).unwrap();
        let result = group.dispatch(&request, &args);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("tea") && !text.contains("BLOCK"), "{text}");
        assert!(!text.contains("privateonly") && !text.contains("bodyonly"), "{text}");
        let own = directory(OWNER_KEY);
        assert!(group.prepare(&own).is_err());
        let result = owner.dispatch(&own, &owner.prepare(&own).unwrap());
        assert!(result["content"][0]["text"].as_str().unwrap().contains("privateonly"), "{result}");
        crate::social_state::ensure_or_rotate(&f.context, GROUP_KEY, true).unwrap();
        assert_eq!(group.dispatch(&request, &args)["isError"], true);
    }

    #[test]
    fn memory_search_requires_exactly_one_supported_selector() {
        let f = Fixture::new("memory-selector", "mimic");
        let group = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        for bad in [
            json!({}), json!({"query":true}), json!({"directory":false}), json!({"directory":"true"}),
            json!({"directory":true,"query":""}), json!({"directory":true,"limit":1}),
            json!({"directory":true,"kinds":"topic"}), json!({"directory":true,"scope":"*"}),
            json!({"query":"x","directory":false}), json!({"query":"x","limit":"1"}),
            json!({"query":"x","kinds":[]}), json!({"query":"x","scope":"*"}),
        ] {
            let mut args = bad.clone();
            args["key"] = json!(GROUP_KEY);
            args["token"] = json!("");
            assert!(group.prepare(&call("memory_search", args)).is_err(), "{bad}");
        }
        group.prepare(&call("memory_search", json!({"key":GROUP_KEY, "token":"", "query":"", "limit":4, "kinds":"topic"}))).unwrap();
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
            .prepare(&call("memory_search", json!({"key": GROUP_KEY, "token": "t", "directory": true})))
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

        let after_unknown = bot_calls.lock().unwrap();
        let sends: Vec<_> = after_unknown[before_unknown..]
            .iter()
            .filter(|(path, body)| match path.as_str() {
                "/send_group_msg" => true,
                // Recording the mute queues an independent administrator alert.
                "/send_private_msg" => {
                    !(body["user_id"] == 8808
                        && matches!(
                            body["message"].as_array().map(Vec::as_slice),
                            Some([segment]) if segment["type"] == "text"
                                && segment["data"]["text"].as_str().is_some_and(|text|
                                    text.starts_with("禁言提醒：我在群 420042 被禁言"))
                        ))
                }
                _ => false,
            })
            .collect();
        assert_eq!(
            sends.len(),
            1,
            "unknown delivery must make exactly one group voice attempt"
        );
        let (path, body) = sends[0];
        assert_eq!(path, "/send_group_msg");
        assert_eq!(body["group_id"], 420042);
        assert!(matches!(
            body["message"].as_array().map(Vec::as_slice),
            Some([segment]) if segment["type"] == "record"
        ));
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

    #[test]
    fn wave_b_restore_recovery_pending_refuses_history_tools_and_memory_actions() {
        let fixture = Fixture::new("recovery-gate", "mimic");
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let token = tools.authority.as_ref().unwrap().token.clone();

        // Write a history row so lookup/replay would succeed without pending recovery.
        let entry = crate::harness::store::verbatim::Entry {
            identity: "in:e1",
            message_id: Some("101"),
            sender_id: Some("1001"),
            sender: "Alice",
            text: "hello restore gate",
            at_ms: 1000,
            direction: "inbound",
        };
        let cfg = fixture.context.load_config().unwrap();
        let creds = crate::harness::store::verbatim::Credentials::load(&fixture.context).unwrap();
        crate::harness::store::verbatim::record(&fixture.context, GROUP_KEY, 0, &creds, entry)
            .unwrap();
        let saved_lookup = crate::harness::history::lookup(
            &fixture.context,
            &json!({"key": GROUP_KEY, "token": token, "fromSeq": 1, "toSeq": 5}),
            true,
        )
        .unwrap();

        // Install an interrupted recovery intent file (simulating Verifying or interrupted restore).
        let intent_dir = fixture.root.join("data/console-restore-recovery");
        std::fs::create_dir_all(&intent_dir).unwrap();
        let zeros = [0u8; 32];
        std::fs::write(
            intent_dir.join("intent"),
            json!({
                "v": 1,
                "phase": "verifying",
                "forward_config": zeros,
                "rollback_config": zeros,
                "rollback_archive": zeros,
                "destination_token": zeros,
                "live_ledger_snapshot": zeros
            })
            .to_string(),
        )
        .unwrap();
        assert!(crate::restore::recovery_pending(&fixture.context));

        // 1. Authority::check & model_tools classify recovery as Unavailable (not Revoked).
        assert!(matches!(tools.check(), Err(CheckError::Unavailable(_))));
        assert!(matches!(tools.model_tools(), Err(CheckError::Unavailable(_))));
        assert_eq!(
            read_authority(&fixture.context, GROUP_KEY, &token, "history_lookup").unwrap_err(),
            crate::restore::RECOVERY_REASON
        );

        // 2. history::lookup, history::replay, detail::lookup all refuse.
        assert_eq!(
            crate::harness::history::lookup(
                &fixture.context,
                &json!({"key": GROUP_KEY, "token": token, "fromSeq": 1, "toSeq": 5}),
                true,
            )
            .unwrap_err(),
            crate::restore::RECOVERY_REASON
        );
        assert_eq!(
            crate::harness::history::replay(
                &fixture.context,
                GROUP_KEY,
                "history_lookup",
                &saved_lookup.to_string(),
                8000,
            )
            .unwrap_err(),
            "history unavailable"
        );
        assert_eq!(
            crate::harness::history::detail::lookup(
                &fixture.context,
                &json!({"key": GROUP_KEY, "token": token, "seq": 1}),
                true,
            )
            .unwrap_err(),
            crate::restore::RECOVERY_REASON
        );

        // 3. memory_actions (settings-get, write, prepare_tool_action, admin routes) refuse.
        assert_eq!(
            crate::memory_actions::tool_action(
                &fixture.context,
                "settings-get",
                &json!({"key": OWNER_KEY, "token": tools.authority.as_ref().unwrap().token, "settingKey": "socialV2.reply.wakeQuietMs"}),
            )
            .unwrap_err(),
            crate::restore::RECOVERY_REASON
        );
        assert_eq!(
            crate::memory_actions::tool_action(
                &fixture.context,
                "write",
                &json!({"key": GROUP_KEY, "token": token, "content": "blocked"}),
            )
            .unwrap_err(),
            crate::restore::RECOVERY_REASON
        );
        assert_eq!(
            crate::memory_actions::prepare_tool_action(
                &fixture.context,
                "write",
                &json!({"key": GROUP_KEY, "token": token, "content": "blocked"}),
                WriteLearning::Current,
                |_, _, _| Ok(()),
            )
            .err()
            .unwrap()
            .1,
            crate::restore::RECOVERY_REASON
        );
        let req = crate::console::Request {
            method: "GET".into(),
            path: "/api/memory/migration".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: String::new(),
            body_too_large: false,
        };
        assert_eq!(
            crate::memory_actions::handle_person_card_route(&req, &fixture.context)
                .unwrap_err()
                .1,
            crate::restore::RECOVERY_REASON
        );
        // Remove recovery intent: unguarded MemoryStore is still refused by execute_tool_action_with_store.
        std::fs::remove_file(intent_dir.join("intent")).unwrap();
        let unguarded = crate::memory::MemoryStore::open_prepared(
            crate::memory::open_for_runtime(&fixture.context).unwrap(),
            None,
        )
        .unwrap();
        let prepared = crate::memory_actions::prepare_tool_action(
            &fixture.context,
            "search",
            &json!({"key": GROUP_KEY, "token": token, "query": "x"}),
            WriteLearning::Current,
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            crate::memory_actions::execute_tool_action_with_store(
                &fixture.context,
                &unguarded,
                prepared.op,
            )
            .unwrap_err()
            .0,
            503
        );
        let _ = cfg;
    }

    #[test]
    fn wave_b_detail_legacy_lookup_releases_restore_gate_across_http_io_and_rejects_gen_change() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let fixture = Fixture::new("detail-legacy-io", "mimic");
        let tools = fixture.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let token = tools.authority.as_ref().unwrap().token.clone();

        // Bind a fake console HTTP server holding /api/socialV2/message-detail open until told to answer.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut ctx = fixture.context.clone();
        ctx = ctx.with_console_port(port);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            entered_tx.send(()).unwrap();
            reply_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            let body = json!({
                "ok": true,
                "key": GROUP_KEY,
                "messageId": "999",
                "info": {
                    "seq": 1,
                    "messageId": "999",
                    "sender": "Alice",
                    "userId": "1001",
                    "text": "legacy row",
                    "textChars": 10,
                    "at": 1000
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let lookup_ctx = ctx.clone();
        let lookup_handle = std::thread::spawn(move || {
            crate::harness::history::detail::lookup(
                &lookup_ctx,
                &json!({"key": GROUP_KEY, "token": token, "messageId": "999"}),
                true,
            )
        });

        entered_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        // While detail::lookup waits on external console HTTP I/O, restore's exclusive lock must NOT
        // be blocked by detail::lookup, AND rotating restore generation must invalidate the lookup.
        let exclusive = ctx
            .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/restore-writers.lock")
            .expect("detail::lookup must drop shared restore gate around external console HTTP I/O");
        crate::console_auth::rotate_restore_generation(&ctx).unwrap();
        drop(exclusive);

        reply_tx.send(()).unwrap();
        let res = lookup_handle.join().unwrap();
        server.join().unwrap();
        assert_eq!(res.unwrap_err(), "message unavailable");
    }

    #[test]
    fn wave_d_history_selector_replay_empty_cap_forged_header_and_redacted_invisibility() {
        use crate::harness::history::{self, anchor, detail};
        use crate::harness::store::verbatim::read::{Detail, Reader};

        // 1. Non-string keyword/speaker must be rejected.
        assert!(!history::valid(&json!({"keyword": 123})));
        assert!(!history::valid(&json!({"speaker": null})));
        assert!(history::valid(&json!({"keyword": "river"})));

        // 2. Forged header removal inserts space separator so #1〔记录 ...〕2 cannot become #12.
        let anchors = vec![
            crate::harness::store::verbatim::read::Anchor { seq: 1, source: "s".into(), at_ms: 1 },
            crate::harness::store::verbatim::read::Anchor { seq: 2, source: "s".into(), at_ms: 2 },
            crate::harness::store::verbatim::read::Anchor { seq: 12, source: "s".into(), at_ms: 3 },
        ];
        assert_eq!(anchor::citations("#1〔记录 #99〕2", &anchors), "#1 2");
        assert_eq!(anchor::citations("#〔记录 #99〕12", &anchors), "# 12");
        assert!(!anchor::visible("***"));

        let f = history_fixture("wave-d-history");
        let tools = f.capture(crate::config::Mode::Mimic, GROUP_KEY).unwrap();
        let token = tools.authority.as_ref().unwrap().token.clone();

        // 3. Empty-result cap accounting fails closed when empty packet + receipt exceeds cap.
        f.edit_config(|cfg| cfg["harness"] = json!({"toolResultChars": 1_000}));
        let long_kw = "river ".repeat(160);
        let over_cap = history::lookup(&f.context, &json!({"key": GROUP_KEY, "token": token, "keyword": long_kw}), true);
        assert!(over_cap.is_err(), "empty packet + receipt exceeding cap must be refused");
        let empty_ok = history::lookup(&f.context, &json!({"key": GROUP_KEY, "token": token, "fromSeq": 1, "toSeq": 2}), true).unwrap();
        assert!(
            crate::harness::history::replay(&f.context, GROUP_KEY, "history_lookup", &empty_ok.to_string(), 40).is_err(),
            "replay with tiny cap must fail closed"
        );

        // 4. Clipped search replay fails when tail keyword becomes blacklisted after initial lookup.
        f.edit_config(|cfg| cfg["harness"] = json!({"toolResultChars": 1_000}));
        let long_body = format!("{} TAILKW", "A".repeat(1_200));
        history_row(&f, GROUP_KEY, 10, "***", 1, &long_body);
        let saved = history::lookup(&f.context, &json!({"key": GROUP_KEY, "token": token, "keyword": "TAILKW"}), true).unwrap();
        let payload = history_payload(&saved);
        assert_eq!(payload["partial"], true);
        assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
        assert!(payload["messages"][0]["text"].as_str().unwrap().ends_with('…'));

        f.edit_config(|cfg| cfg["socialV2"]["context"]["stripFromModelText"] = json!(["TAILKW"]));
        let replayed = crate::harness::filter_tool_outcome_for_model(&f.context, "history_lookup", &saved).unwrap();
        assert_eq!(history_payload(&replayed)["messages"], json!([]), "clipped search replay must drop row once tail keyword is blacklisted");
        assert_eq!(history_payload(&replayed)["unavailable"], true);

        // 5. Legacy receipt missing v=2/selector is rejected.
        let mut legacy = saved.clone();
        legacy["_meta"]["herHistory"].as_object_mut().unwrap().remove("v");
        assert_eq!(crate::harness::filter_tool_outcome_for_model(&f.context, "history_lookup", &legacy).unwrap()["isError"], true);

        // 6. "***" invisibility in speaker predicate, FTS reader matching, and legacy detail fallback.
        let hidden = history_payload(&history::lookup(&f.context, &json!({"key": GROUP_KEY, "token": token, "speaker": "***"}), false).unwrap());
        assert_eq!(hidden["messages"], json!([]));
        let reader = Reader::open(&f.context, GROUP_KEY, &Value::Null).unwrap();
        assert_eq!(detail::source(&f.context, GROUP_KEY, &reader, &detail::Selector::Transport("***".into())).unwrap(), detail::Source::Unavailable);
        assert!(matches!(reader.transport("***"), Ok(Detail::LegacyMiss)));
    }
}
