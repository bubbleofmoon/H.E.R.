//! Provider search facts, isolated from assistant text and local function execution.
use super::Search;
use crate::guarded_fetch::{validate_url_syntax, FetchPolicy};
use crate::harness::{store, ModelFailure};
use crate::model_failure::Failure;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(in crate::harness) struct Activity {
    mode: Search,
    calls: BTreeMap<u64, Action>,
    other_items: BTreeMap<u64, String>,
    citations: BTreeSet<String>,
    pending: Vec<Value>,
    unexpected: bool,
}

struct Action {
    id: String,
    status: &'static str,
    sources: BTreeSet<String>,
}

fn invalid() -> Failure {
    Failure::new("backend", "INVALID_SEARCH_EVENT")
}

/// Syntax and static address checks only. Never resolve or fetch a citation. Discard
/// URL parameters and credentials by rejecting such URLs, not by inventing a new URL.
fn source(item: &Value) -> Option<String> {
    let raw = item["url"].as_str()?;
    let url = validate_url_syntax(raw, FetchPolicy::PublicHttpOrHttps).ok()?;
    (url.query().is_none() && url.fragment().is_none() && !raw.chars().any(char::is_control))
        .then(|| url.into())
}

impl Activity {
    pub(in crate::harness) fn new(mode: Search) -> Self {
        Self {
            mode,
            ..Default::default()
        }
    }

    pub(in crate::harness) fn observe(&mut self, frame: &Value) -> Result<(), Failure> {
        let result = self.frame(frame);
        if result
            .as_ref()
            .is_err_and(|error| error.code == "INVALID_SEARCH_EVENT")
        {
            self.unexpected = true;
        }
        result
    }

    fn frame(&mut self, frame: &Value) -> Result<(), Failure> {
        let kind = frame["type"].as_str().unwrap_or_default();
        let index = || frame["output_index"].as_u64().ok_or_else(invalid);
        match kind {
            "response.web_search_call.in_progress"
            | "response.web_search_call.searching"
            | "response.web_search_call.completed"
            | "response.web_search_call.failed" => {
                let status = match kind {
                    "response.web_search_call.completed" => "completed",
                    "response.web_search_call.failed" => "failed",
                    _ => "in_progress",
                };
                self.update(index()?, &frame["item_id"], status, &Value::Null)?;
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = &frame["item"];
                if item["type"] == "web_search_call" || frame["output_index"].is_u64() {
                    self.item(index()?, item)?;
                }
            }
            "response.output_text.annotation.added" => self.annotation(&frame["annotation"]),
            "response.completed" | "response.failed" | "response.incomplete" => {
                self.response(&frame["response"])?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn response(&mut self, response: &Value) -> Result<(), Failure> {
        if let Some(items) = response["output"].as_array() {
            for (i, item) in items.iter().enumerate() {
                if let Err(error) = self.item(i as u64, item) {
                    self.unexpected = true;
                    return Err(error);
                }
            }
        }
        if response["status"] == "completed" {
            if self.calls.values().any(|c| c.status == "unknown") {
                return Err(invalid());
            }
            if self.calls.values().any(|c| c.status == "failed") {
                return Err(Failure::new("backend", "HOSTED_SEARCH_FAILED"));
            }
        }
        Ok(())
    }

    fn item(&mut self, index: u64, item: &Value) -> Result<(), Failure> {
        if item["type"] != "web_search_call" {
            if self.mode == Search::Native {
                let id = store::opaque_label(item["id"].as_str().unwrap_or(""), "search_");
                if self.calls.contains_key(&index) || self.calls.values().any(|c| c.id == id) {
                    return Err(invalid());
                }
                self.other_items.insert(index, id);
                if item["type"] == "message" {
                    self.annotations(item);
                }
            }
            return Ok(());
        }
        self.update(
            index,
            &item["id"],
            item["status"].as_str().ok_or_else(invalid)?,
            &item["action"],
        )
    }

    fn update(
        &mut self,
        index: u64,
        id: &Value,
        status: &str,
        action: &Value,
    ) -> Result<(), Failure> {
        if self.mode != Search::Native {
            self.unexpected = true;
            return Err(Failure::new("backend", "UNEXPECTED_HOSTED_SEARCH"));
        }
        let id = id
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid)?;
        let id = store::opaque_label(id, "search_");
        if self.other_items.contains_key(&index)
            || self.other_items.values().any(|other| other == &id)
        {
            return Err(invalid());
        }
        if self
            .calls
            .iter()
            .any(|(i, call)| *i != index && call.id == id)
        {
            return Err(invalid());
        }
        let call = self.calls.entry(index).or_insert_with(|| Action {
            id: id.clone(),
            status: "unknown",
            sources: BTreeSet::new(),
        });
        let status = match status {
            "in_progress" | "searching" => "unknown",
            "completed" => "completed",
            "failed" => "failed",
            _ => return Err(invalid()),
        };
        if call.id != id || (call.status != "unknown" && call.status != status) {
            return Err(invalid());
        }
        let newly_completed = call.status != "completed" && status == "completed";
        call.status = status;
        if let Some(sources) = action["sources"].as_array() {
            call.sources.extend(
                sources
                    .iter()
                    .filter(|s| s["type"] == "url")
                    .filter_map(source),
            );
        }
        if newly_completed {
            self.pending
                .push(json!({"id":call.id,"sources":call.sources}));
        }
        Ok(())
    }

    pub(in crate::harness) fn observations(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.pending)
    }

    pub(in crate::harness) fn prevent_replay(&self, failure: Option<&ModelFailure>) -> bool {
        self.unexpected
            || (self.mode == Search::Native
                && !(self.calls.is_empty()
                    && matches!(
                        failure,
                        Some(
                            ModelFailure::InputLength(_)
                                | ModelFailure::RateLimited { rejected: true, .. }
                        )
                    )))
    }

    fn annotations(&mut self, message: &Value) {
        for part in message["content"].as_array().into_iter().flatten() {
            if part["type"] == "output_text" {
                for annotation in part["annotations"].as_array().into_iter().flatten() {
                    self.annotation(annotation);
                }
            }
        }
    }

    fn annotation(&mut self, annotation: &Value) {
        if annotation["type"] == "url_citation" {
            if let Some(url) = source(annotation) {
                self.citations.insert(url);
            }
        }
    }

    pub(super) fn urls(&self) -> BTreeSet<&String> {
        self.calls
            .values()
            .filter(|c| c.status == "completed")
            .flat_map(|c| c.sources.iter())
            .chain(&self.citations)
            .collect()
    }

    pub(in crate::harness) fn report(&self, failure: Option<&ModelFailure>) -> Value {
        let actions: Vec<_> = self
            .calls
            .values()
            .map(|call| {
                let status = match call.status {
                    "completed" if call.sources.is_empty() => "no_sources",
                    status => status,
                };
                let sources: Vec<_> = call
                    .sources
                    .iter()
                    .filter(|_| call.status == "completed")
                    .collect();
                json!({"id": call.id, "status": status, "sources": sources})
            })
            .collect();
        let completed = self.calls.values().any(|c| c.status == "completed");
        let citations: Vec<_> = self.citations.iter().filter(|_| completed).collect();
        let status = match self.mode {
            _ if self.unexpected => "unknown",
            Search::Off => "disabled",
            Search::Managed => "unused",
            Search::Native if self.calls.values().any(|c| c.status == "unknown") => "unknown",
            Search::Native if self.calls.values().any(|c| c.status == "failed") => "failed",
            Search::Native if completed => {
                if citations.is_empty() && self.calls.values().all(|c| c.sources.is_empty()) {
                    "no_sources"
                } else {
                    "completed"
                }
            }
            Search::Native => match failure {
                None => "unused",
                Some(ModelFailure::Stopped { reason, .. })
                    if Failure::classify("", reason).class == "refusal" =>
                {
                    "refused"
                }
                Some(
                    ModelFailure::InputLength(_)
                    | ModelFailure::RateLimited { rejected: true, .. }
                    | ModelFailure::Stopped { .. },
                ) => "failed",
                _ => "unknown",
            },
        };
        let possible_charge = self.prevent_replay(failure) && status != "unused";
        json!({"mode":self.mode,"status":status,"possibleCharge":possible_charge,
               "actions":actions,"citations":citations})
    }
}
