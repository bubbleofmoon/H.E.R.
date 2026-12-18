//! Search is a request capability. A hosted operation never becomes a local tool call.
use super::budget;
use super::routes::{self, Protocol, RouteSpec, Search};
use super::{TurnDelivery, TurnRequest};
use crate::config::Mode;
use crate::runtime::RuntimeContext;
use crate::settings;
use genai::chat::{StreamEnd, Tool, ToolCall};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

mod activity;
pub(super) use activity::Activity;
mod managed;
pub(super) use managed::{local_report, Managed};

#[derive(Clone, Default, PartialEq)]
pub(super) struct Policy {
    interactive: Search,
    automation: Search,
    pub(super) responses_model: Option<ResponsesModel>,
    provider_binding: [u8; 32],
}

#[derive(Clone, PartialEq)]
pub(super) struct ResponsesModel {
    route: RouteSpec,
    window: u64,
    timeout: Duration,
}

fn restriction(value: &Value) -> Result<Search, String> {
    match value.as_str() {
        Some("off") => Ok(Search::Off),
        Some("managed") => Ok(Search::Managed),
        Some("route") => Ok(Search::Native),
        _ => Err("invalid search permission".into()),
    }
}

fn configured_limit(cfg: &Value, setting: settings::Setting) -> Result<Search, String> {
    restriction(setting.found_in(cfg).unwrap_or(&setting.default_value()))
}

fn restricted_endpoint(raw: &Value) -> bool {
    !raw["baseURL"].is_null() || !raw["tavilyBaseURL"].is_null()
}

/// Expose checked choices and presence flags for the settings editors.
pub(crate) fn search_policy_preview(cfg: &Value) -> Value {
    let raw = &cfg["webSearch"];
    if !raw.is_null() && !raw.is_object() {
        return Value::Null;
    }
    let limit = |setting: settings::Setting| {
        configured_limit(cfg, setting)
            .ok()
            .map(|limit| match limit {
                Search::Off => "off",
                Search::Managed => "managed",
                Search::Native => "route",
            })
    };
    let provider = if raw["provider"].is_null() {
        settings::WEB_SEARCH_PROVIDER.default_value()
    } else {
        settings::WEB_SEARCH_PROVIDER
            .normalize(&raw["provider"])
            .unwrap_or(Value::Null)
    };
    let order = if raw["providerOrder"].is_null() {
        "default"
    } else if settings::WEB_SEARCH_PROVIDER_ORDER
        .normalize(&raw["providerOrder"])
        .is_some()
    {
        "explicit"
    } else {
        "invalid"
    };
    serde_json::json!({
        "mode": limit(settings::WEB_SEARCH_MODE),
        "automation": limit(settings::WEB_SEARCH_AUTOMATION),
        "provider": provider,
        "providerOrder": order,
        "explicitModel": settings::WEB_SEARCH_MODEL.normalize(&raw["model"]).is_some(),
        "endpointRestricted": restricted_endpoint(raw),
        "maxUsesConfigured": !raw["maxUses"].is_null(),
    })
}

impl Policy {
    pub(super) fn read(context: &RuntimeContext, cfg: &Value, key: &str) -> Result<Self, String> {
        Self::read_inner(context, cfg, key, None)
    }

    fn read_inner(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        deadline: Option<std::time::Instant>,
    ) -> Result<Self, String> {
        let raw = &cfg["webSearch"];
        if !raw.is_null() && !raw.is_object() {
            return Err("invalid search policy".into());
        }
        let mut interactive = configured_limit(cfg, settings::WEB_SEARCH_MODE)?;
        let setting = settings::CONVERSATION_SEARCH.key;
        let scoped = match deadline {
            Some(deadline) => {
                settings::conversation_value_checked_now(context, key, setting, deadline)
            }
            None => settings::conversation_value_checked(context, key, setting),
        }?;
        if let Some(scoped) = scoped {
            interactive = interactive.min(restriction(&scoped)?);
        }
        // Hosting cannot enforce a local operation cap or a restricted destination.
        if !raw["maxUses"].is_null()
            || !raw["providerOrder"].is_null()
            || (!raw["provider"].is_null() && raw["provider"] != "auto")
            || restricted_endpoint(raw)
        {
            interactive = interactive.min(Search::Managed);
        }
        let automation = interactive.min(configured_limit(cfg, settings::WEB_SEARCH_AUTOMATION)?);
        let provider = &raw["provider"];
        if !provider.is_null() && settings::WEB_SEARCH_PROVIDER.normalize(provider).is_none() {
            return Err("unsupported Managed search provider".into());
        }
        if !raw["providerOrder"].is_null()
            && settings::WEB_SEARCH_PROVIDER_ORDER
                .normalize(&raw["providerOrder"])
                .is_none()
        {
            return Err("invalid webSearch.providerOrder".into());
        }
        let responses_model = if provider == "responses" {
            if !raw["maxUses"].is_null() {
                return Err("Responses search cannot enforce webSearch.maxUses".into());
            }
            let model = settings::WEB_SEARCH_MODEL
                .normalize(&raw["model"])
                .and_then(|v| v.as_str().map(str::to_owned))
                .ok_or("Responses search requires an explicit webSearch.model")?;
            let config = crate::aux_search::load_search_config(cfg);
            let mut route = RouteSpec::implicit(model);
            route.protocol = Protocol::Responses;
            route.max_output_tokens = config.max_tokens as u32;
            Some(ResponsesModel {
                window: budget::window(cfg, &route.id),
                route,
                timeout: Duration::from_millis(config.timeout_ms as u64),
            })
        } else {
            None
        };
        // Bind provider selection, endpoints and limits without retaining another credential copy.
        use sha2::{Digest, Sha256};
        let provider_binding = Sha256::digest(raw.to_string()).into();
        Ok(Self {
            interactive,
            automation,
            responses_model,
            provider_binding,
        })
    }

    fn permitted(&self, mode: Option<Mode>, reason: Option<&str>) -> Search {
        match (mode, reason) {
            (Some(Mode::ChatOnly | Mode::ClosedAgent), None) => self.interactive,
            (
                Some(Mode::Mimic),
                Some("private" | "atMention" | "nameMention" | "question" | "poke"),
            ) => self.interactive,
            (Some(Mode::Mimic), Some(wake))
                if wake.split_once(':').is_some_and(|(kind, value)| {
                    matches!(kind, "keyword" | "speaker") && !value.is_empty()
                }) =>
            {
                self.interactive
            }
            (Some(Mode::Mimic), Some(wake))
                if crate::wake::is_timer_reason(wake) || wake == "wakeReminder" =>
            {
                self.automation
            }
            _ => Search::Off,
        }
    }
}

fn selected(route: &RouteSpec) -> Search {
    route.search.unwrap_or_else(|| {
        if route.protocol == Protocol::Responses
            && route.id == "1214"
            && route.model == "deepseek-v4.1-flash-1214"
        {
            Search::Native
        } else {
            Search::Managed
        }
    })
}

/// Only restore the same authority captured by this turn. A policy edit cannot switch
/// a submitted request to a different provider or expand a previously absent grant.
pub(super) fn current(
    context: &RuntimeContext,
    cfg: &Value,
    request: &TurnRequest,
    delivery: &TurnDelivery,
    route: &RouteSpec,
) -> Result<Search, String> {
    current_with_deadline(context, cfg, request, delivery, route, None)
}

pub(super) fn current_with_deadline(
    context: &RuntimeContext,
    cfg: &Value,
    request: &TurnRequest,
    delivery: &TurnDelivery,
    route: &RouteSpec,
    deadline: Option<std::time::Instant>,
) -> Result<Search, String> {
    request.tools.search.current_for(
        context,
        cfg,
        &request.conversation,
        (
            request.tools.admitted_mode(),
            delivery.wake_reason.as_deref(),
        ),
        route,
        deadline,
    )
}

impl Policy {
    /// Recheck the exact route and origin that authorized a proposed search.
    pub(super) fn current_for(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        conversation: &str,
        scope: (Option<Mode>, Option<&str>),
        route: &RouteSpec,
        deadline: Option<std::time::Instant>,
    ) -> Result<Search, String> {
        let (mode, origin) = scope;
        let admitted = selected(route).min(self.permitted(mode, origin));
        if admitted == Search::Off {
            return Ok(Search::Off);
        }
        let live = Policy::read_inner(context, cfg, conversation, deadline)?;
        self.permission_for(&live, cfg, scope, route)
    }

    pub(super) fn permission_for(
        &self,
        live: &Self,
        cfg: &Value,
        scope: (Option<Mode>, Option<&str>),
        route: &RouteSpec,
    ) -> Result<Search, String> {
        let (mode, origin) = scope;
        let admitted = selected(route).min(self.permitted(mode, origin));
        let same_route = routes::chain(cfg)?.iter().any(|r| {
            r.id == route.id
                && r.model == route.model
                && r.protocol == route.protocol
                && r.search == route.search
        });
        let same_provider =
            admitted != Search::Managed || self.provider_binding == live.provider_binding;
        Ok(
            if same_route
                && same_provider
                && selected(route).min(live.permitted(mode, origin)) == admitted
            {
                admitted
            } else {
                Search::Off
            },
        )
    }
}

pub(super) fn menu(offered: &mut Vec<Tool>, permission: Search) -> Search {
    let Some(index) = offered
        .iter()
        .position(|tool| tool.name.as_str() == "web_search")
    else {
        return Search::Off;
    };
    match permission {
        Search::Off => {
            offered.remove(index);
        }
        Search::Native => offered[index] = Tool::new_web_search(),
        Search::Managed => {}
    }
    permission
}

/// The shared model response redactor runs before tool dispatch. Remember
/// which original proposals it will change so a masked credential cannot
/// become an apparently valid search query.
pub(super) fn credential_redacted_calls(
    end: &StreamEnd,
    credentials: &[String],
) -> HashSet<String> {
    end.captured_content
        .as_ref()
        .into_iter()
        .flat_map(|content| content.tool_calls())
        .filter_map(|call| {
            if call.fn_name != "web_search" {
                return None;
            }
            let mut masked = call.fn_arguments.clone();
            routes::redact(&mut masked, credentials);
            (masked != call.fn_arguments)
                .then(|| routes::redact_credentials(&call.call_id, credentials))
        })
        .collect()
}

/// Only the dispatch copy loses its query. Keep the canonical masked call and
/// its original identity so the refused result remains paired with it.
pub(super) fn refuse_redacted_calls(calls: &mut [ToolCall], masked: &HashSet<String>) {
    for call in calls
        .iter_mut()
        .filter(|call| call.fn_name == "web_search" && masked.contains(&call.call_id))
    {
        call.fn_arguments = serde_json::json!({});
    }
}

/// An armed request capture may show the paired tool structure. Keep the
/// original query only in the canonical exchange, including when replayed.
pub(super) fn diagnostic_request(request: &genai::chat::ChatRequest) -> Value {
    use genai::chat::ContentPart;
    let mut request = request.clone();
    let mut private = std::collections::HashSet::new();
    for message in &mut request.messages {
        for part in message.content.iter_mut() {
            match part {
                ContentPart::ToolCall(call)
                    if call.fn_name == "web_search"
                        && !call
                            .fn_arguments
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty) =>
                {
                    private.insert(call.call_id.clone());
                    call.fn_arguments = serde_json::json!({});
                }
                ContentPart::ToolResponse(result) if private.remove(&result.call_id) => {
                    result.content.clear();
                }
                _ => {}
            }
        }
    }
    serde_json::to_value(request).unwrap_or(Value::Null)
}
