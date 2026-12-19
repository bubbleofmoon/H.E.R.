//! A separately selected Responses search provider receives one approved query only.
use super::{Activity, Protocol, Search};
use crate::harness::{
    budget, check_bound, check_time, frames, routes, tools, usage, wire, Failure, ModelRoute,
    TurnDelivery, TurnRequest,
};
use crate::runtime::RuntimeContext;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, StopReason, Tool};
use genai::{resolver::AuthData, Client, ModelSpec};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;

pub(in crate::harness) struct Managed<'a> {
    pub context: &'a RuntimeContext,
    pub client: &'a Client,
    pub request: &'a TurnRequest,
    pub delivery: &'a TurnDelivery,
    pub route: &'a routes::Route,
    pub deadline: Instant,
    pub cancelled: &'a watch::Receiver<bool>,
}

impl Managed<'_> {
    fn prepare_destination(&self) -> Result<(ModelRoute, Instant), String> {
        let admitted = self
            .request
            .tools
            .search
            .responses_model
            .as_ref()
            .ok_or("missing search model")?;
        let deadline = self.deadline.min(Instant::now() + admitted.timeout);
        let spec = &admitted.route;
        let target = ModelRoute::for_specs(self.context, vec![spec.clone()], vec![spec.clone()])?;
        let selected = &target.routes[0];
        if self.route.target.endpoint.base_url() != selected.target.endpoint.base_url()
            || !matches!((&self.route.target.auth, &selected.target.auth),
                (AuthData::Key(admitted), AuthData::Key(actual)) if admitted == actual)
        {
            return Err("search destination changed".into());
        }
        Ok((target, deadline))
    }

    fn payload(
        &self,
        selected: &routes::Route,
        args: &Value,
        deadline: Instant,
    ) -> Result<Value, String> {
        let admitted = self
            .request
            .tools
            .search
            .responses_model
            .as_ref()
            .ok_or("missing search model")?;
        let spec = &admitted.route;
        let context = self.context.without_read_retries();
        self.delivery
            .check_deadline(&context, &self.request.conversation)?;
        selected.validate_binding_with_deadline(&context, Some(deadline.into_std()))?;
        let cfg = self
            .request
            .tools
            .search_view(&context, deadline.into_std())?;
        if super::current_with_deadline(
            &context,
            &cfg,
            self.request,
            self.delivery,
            &self.route.spec,
            Some(deadline.into_std()),
        )? != Search::Managed
        {
            return Err("search permission changed".into());
        }
        let query = tools::sanitize_query_for_search(&context, &cfg, args)?;
        let request = ChatRequest::new(vec![ChatMessage::user(query)])
            .with_tools(vec![Tool::new_web_search()]);
        let output = spec.max_output_tokens;
        let payload = wire::payload(spec, &request, output, false)?;
        let capacity = selected
            .input_capacity(&cfg, spec, output)
            .min(budget::input_capacity(admitted.window, spec, output));
        if budget::measure(&payload).input > capacity {
            return Err(budget::overflow());
        }
        Ok(payload)
    }

    pub(in crate::harness) async fn execute(
        &self,
        args: &Value,
        run: &str,
    ) -> (Value, Option<Failure>) {
        let (target, deadline) = match self.prepare_destination() {
            Ok(prepared) => prepared,
            Err(reason) => return (refused(&reason), None),
        };
        let route = &target.routes[0];
        if let Err(reason) = check_bound(self.request, self.cancelled, deadline) {
            return (refused("search cancelled"), Some(reason));
        }
        let payload = match self.payload(route, args, deadline) {
            Ok(payload) => payload,
            Err(reason) => return (refused(&reason), None),
        };
        let prefix = route.prefix(&payload);
        if let Err(reason) = check_time(self.cancelled, deadline) {
            return (refused("search cancelled"), Some(reason));
        }
        let at = crate::parity_clock::now_ms();
        if let Err(reason) = usage::record_submission(self.context, route, usage::SEARCH, run, &prefix, at) {
            usage::withdraw_submission(self.context, run, at, usage::SEARCH);
            return (refused(&reason), None);
        }
        // Check the authorized request again after the ledger write, which can wait.
        match self.payload(route, args, deadline) {
            Ok(checked) if checked == payload => (),
            Ok(_) => {
                usage::withdraw_submission(self.context, run, at, usage::SEARCH);
                return (refused("search request changed"), None);
            }
            Err(reason) => {
                usage::withdraw_submission(self.context, run, at, usage::SEARCH);
                return (refused(&reason), None);
            }
        }
        if let Err(reason) = check_time(self.cancelled, deadline) {
            usage::withdraw_submission(self.context, run, at, usage::SEARCH);
            return (refused("search cancelled"), Some(reason));
        }
        let options = ChatOptions::default()
            .with_extra_body(payload)
            .with_capture_raw_body(true);
        let mut cancel = routes::Cancellation::from_watch(self.cancelled.clone());
        let call = self.client.exec_chat(
            ModelSpec::Target(route.target.clone()),
            ChatRequest::default(),
            Some(&options),
        );
        let reply = tokio::select! {
            biased;
            result = tokio::time::timeout_at(deadline, call) => result.ok(),
            _ = cancel.cancelled() => None,
        };
        let response = reply.as_ref().and_then(|result| result.as_ref().ok());
        let raw = response.and_then(|r| r.captured_raw_body.as_ref());
        let measured = raw.and_then(|raw| usage::parse(&raw["usage"]));
        usage::record_attempt(
            self.context,
            &usage::Place {
                key: self.request.conversation.clone(),
                turn: usage::next_number(),
                step: 0,
                retry: 0,
            },
            &route.id,
            &route.model,
            usage::SEARCH,
            measured.as_ref(),
            Some(run),
            Some((Protocol::Responses, &prefix)),
        );
        let mut activity = Activity::new(Search::Native);
        let mut outcome;
        let mut report = if let (Some(response), Some(raw)) = (response, raw) {
            let valid = activity.response(raw).is_ok()
                && matches!(response.stop_reason, Some(StopReason::Completed(_)))
                && raw["status"] == "completed"
                && raw["error"].is_null()
                && raw["output"].as_array().is_some_and(|items| {
                    items.iter().all(|item| match item["type"].as_str() {
                        Some("web_search_call" | "reasoning") => true,
                        Some("message") => frames::message_text(item).is_ok(),
                        _ => false,
                    })
                });
            let mut report = activity.report(None);
            if valid && matches!(report["status"].as_str(), Some("completed" | "no_sources")) {
                let urls = activity.urls();
                let results: Vec<_> = urls.into_iter().map(|url| json!({"url":url})).collect();
                outcome = tools::text(
                    &json!({"provider":"primary","results":results}).to_string(),
                    false,
                );
            } else {
                outcome = tools::error("Search provider returned no verified result.");
                report["status"] = if report["status"] == "unknown"
                    || raw["status"] == "incomplete"
                    || !raw["output"].is_array()
                {
                    report["possibleCharge"] = json!(true);
                    json!("unknown")
                } else if raw["output"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(frames::is_refusal))
                {
                    json!("refused")
                } else {
                    json!("failed")
                };
            }
            report
        } else {
            outcome = tools::error("Search provider did not return a usable response.");
            let rejected = reply
                .and_then(Result::err)
                .and_then(|error| routes::http_status(&error))
                .is_some_and(|status| matches!(status, 400 | 401 | 403 | 404 | 429));
            json!({"status":if rejected { "failed" } else { "unknown" },"possibleCharge":!rejected})
        };
        report["mode"] = json!("managed");
        report["provider"] = json!("responses");
        outcome["_meta"]["herSearch"] = report;
        (outcome, None)
    }
}

fn refused(message: &str) -> Value {
    let mut outcome = tools::error(message);
    outcome["_meta"]["herSearch"] =
        json!({"mode":"managed","status":"refused","possibleCharge":false});
    outcome
}

pub(in crate::harness) fn local_report(
    result: &Result<Value, crate::aux_search::SearchError>,
) -> Value {
    let (status, possible_charge) = match result {
        Ok(data) if data["results"].as_array().is_some_and(|r| !r.is_empty()) => {
            ("completed", true)
        }
        Ok(_) => ("no_sources", true),
        Err(error) if error.code == "UNKNOWN" => ("unknown", true),
        Err(error) if error.code == "REVOKED" => ("refused", false),
        Err(_) => ("failed", false),
    };
    let mut report = json!({"mode":"managed","status":status,"possibleCharge":possible_charge});
    if let Ok(data) = result {
        for key in ["provider", "fallbackFrom"] {
            if let Some(label) = data.get(key) {
                report[key] = label.clone();
            }
        }
    }
    report
}
