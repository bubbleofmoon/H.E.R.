//! Nullable measurements for retained physical requests. They never change legacy billing samples.

use crate::harness::store::{request_evidence_links, unadopted_preparations, RequestEvidenceLink};
use crate::pricing::{cost_of, rates_at, Buckets, PriceTable};
use crate::runtime::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{hash_map::Entry, HashMap};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Measurements {
    input: Option<u64>,
    output: Option<u64>,
    total: Option<u64>,
    cached_input: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
}

impl Measurements {
    fn consistent(&self) -> bool {
        let Some(classified) = self
            .cached_input
            .unwrap_or(0)
            .checked_add(self.cache_write.unwrap_or(0))
        else {
            return false;
        };
        let Some(total_known) = self
            .input
            .unwrap_or(0)
            .checked_add(self.output.unwrap_or(0))
        else {
            return false;
        };
        !self.input.is_some_and(|n| classified > n)
            && !self.output.is_some_and(|n| self.reasoning.unwrap_or(0) > n)
            && !self.total.is_some_and(|n| {
                total_known > n
                    || (self.input.is_some() && self.output.is_some() && total_known != n)
            })
    }

    fn merge(&mut self, next: Self) -> bool {
        fn unite<T: Eq>(a: &mut Option<T>, b: Option<T>) -> bool {
            if a.is_none() {
                *a = b;
                true
            } else {
                b.is_none() || *a == b
            }
        }
        unite(&mut self.input, next.input)
            && unite(&mut self.output, next.output)
            && unite(&mut self.total, next.total)
            && unite(&mut self.cached_input, next.cached_input)
            && unite(&mut self.cache_write, next.cache_write)
            && unite(&mut self.reasoning, next.reasoning)
            && self.consistent()
    }

    fn price(&self, model: &str, at: i64, table: &PriceTable) -> Option<f64> {
        let input = self.input?;
        let output = self.output?;
        if at <= 0 {
            return None;
        }
        let rates = rates_at(model, at, table);
        if rates.estimated {
            return None;
        }
        // An unspecified bucket can be priced when it cannot change the total.
        let hits = match self.cached_input {
            Some(count) => count,
            None if input == self.cache_write.unwrap_or(0)
                || (rates.cache_hit == rates.cache_miss
                    && (self.cache_write.is_some() || rates.cache_hit == rates.cache_write)) =>
            {
                0
            }
            None => return None,
        };
        let writes = match self.cache_write {
            Some(count) => count,
            None if input == hits || rates.cache_write == rates.cache_miss => 0,
            None => return None,
        };
        let miss = input.checked_sub(hits)?.checked_sub(writes)?;
        let price = cost_of(
            &Buckets {
                cache_hit: hits as f64,
                cache_miss: miss as f64,
                cache_write: writes as f64,
                output: output as f64,
                reasoning: 0.0,
            },
            &rates,
        )
        .total;
        price.is_finite().then_some(price)
    }
}

struct Receipt {
    at: i64,
    model: String,
    job: String,
    protocol: Option<String>,
    prefix: Option<String>,
    counts: Measurements,
    contradictory: bool,
    // True if a billing sample is eligible for the normal ledger compactor.
    paid: bool,
}

impl Receipt {
    fn read(row: &Value) -> Option<Self> {
        let usage = row.get("usage")?.as_object()?;
        if row["engine"] != crate::harness::usage::ENGINE {
            return None;
        }
        let decoded = serde_json::from_value::<Measurements>(row["usage"].clone()).ok();
        let contradictory = usage.get("state").and_then(Value::as_str) == Some("contradictory")
            || !decoded.as_ref().is_some_and(Measurements::consistent);
        Some(Self {
            at: row
                .pointer("/requestMeta/at")
                .or_else(|| row.get("t"))
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            model: row
                .pointer("/requestMeta/model")
                .or_else(|| row.get("model"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            job: row
                .pointer("/requestMeta/job")
                .or_else(|| row.get("job"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            protocol: row["protocol"]
                .as_str()
                .filter(|protocol| matches!(*protocol, "" | "chat_completions" | "responses"))
                .map(str::to_owned),
            prefix: row["prefix"]
                .as_str()
                .filter(|p| crate::harness::usage::is_request_prefix(p))
                .map(str::to_owned),
            counts: if contradictory {
                Measurements::default()
            } else {
                decoded.unwrap_or_default()
            },
            contradictory,
            paid: row["k"] == "turn" && row["b"].is_object(),
        })
    }

    fn merge(&mut self, later: Self) {
        if self.at <= 0 || (later.at > 0 && later.at < self.at) {
            self.at = later.at;
        }
        self.paid |= later.paid;
        if !self.contradictory {
            self.contradictory = later.contradictory || !self.counts.merge(later.counts);
        }
        if self.model != later.model {
            self.model.clear();
        }
        if self.job != later.job {
            self.job.clear();
        }
        merge_label(&mut self.protocol, later.protocol);
        merge_label(&mut self.prefix, later.prefix);
    }

    fn write(&self, row: &mut Value) {
        row["requestMeta"] = json!({"at": self.at, "model": self.model, "job": self.job});
        row["usage"] = if self.contradictory {
            json!({"state": "contradictory"})
        } else {
            json!(self.counts)
        };
        row["protocol"] = json!(self.protocol);
        row["prefix"] = json!(self.prefix);
    }
}

fn merge_label(target: &mut Option<String>, incoming: Option<String>) {
    if let Some(label) = incoming {
        match target {
            None => *target = Some(label),
            Some(previous) if previous != &label => previous.clear(),
            _ => (),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Requests {
    receipts: HashMap<String, Receipt>,
}

impl std::fmt::Debug for Receipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receipt")
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

impl Requests {
    pub(super) fn ingest(&mut self, row: &Value) -> bool {
        let Some(id) = row["attemptId"].as_str().filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(receipt) = Receipt::read(row) else {
            return false;
        };
        match self.receipts.entry(id.to_owned()) {
            Entry::Occupied(mut entry) => entry.get_mut().merge(receipt),
            Entry::Vacant(entry) => {
                entry.insert(receipt);
            }
        }
        true
    }

    pub(super) fn withdraw(&mut self, id: &str) -> bool {
        match self.receipts.entry(id.to_owned()) {
            Entry::Occupied(entry) if !entry.get().paid => {
                entry.remove();
                true
            }
            _ => false,
        }
    }

    pub(super) fn attach(&self, id: &str, row: &mut Value) {
        if let Some(receipt) = self.receipts.get(id) {
            receipt.write(row);
        }
    }

    pub(super) fn unbilled_tail(&self, keep: usize) -> (Vec<Value>, Vec<String>) {
        let mut rows: Vec<_> = self
            .receipts
            .iter()
            .filter(|(_, receipt)| !receipt.paid)
            .collect();
        rows.sort_unstable_by_key(|(id, receipt)| (receipt.at, *id));
        let (evicted, kept) = rows.split_at(rows.len().saturating_sub(keep));
        let records = kept
            .iter()
            .map(|(id, receipt)| {
                let mut row = json!({
                    "k":"request","engine":crate::harness::usage::ENGINE,
                    "attemptId":id,"t":receipt.at,"model":receipt.model,"job":receipt.job,
                });
                receipt.write(&mut row);
                row
            })
            .collect();
        (
            records,
            evicted.iter().map(|(id, _)| (*id).clone()).collect(),
        )
    }

    pub(super) fn summary(&self, context: &RuntimeContext, table: &PriceTable) -> Option<Value> {
        if self.receipts.is_empty() {
            return None;
        }
        let mut input = None;
        let mut output = None;
        let mut reasoning = None;
        let mut known_input = None;
        let mut known_cache = None;
        let mut cold = None;
        let mut missing_cache = 0u64;
        let mut unknown_usage = 0u64;
        let mut contradictory = 0u64;
        let mut estimated_cost = Some(0.0f64);
        let mut requests: Vec<_> = self.receipts.iter().collect();
        requests.sort_unstable_by_key(|(id, receipt)| (receipt.at, *id));
        let preparations: Vec<_> = requests
            .iter()
            .filter(|(_, receipt)| {
                matches!(
                    receipt.job.as_str(),
                    crate::harness::usage::SUMMARY | crate::harness::usage::EXTRACTION
                )
            })
            .map(|(id, _)| id.as_str())
            .collect();
        let unused = if preparations.is_empty() {
            None
        } else {
            unadopted_preparations(context, &preparations).ok()
        };
        let mut unused_cost = unused.as_ref().map(|_| 0.0);
        for (id, r) in requests {
            let u = &r.counts;
            let cost = (!r.contradictory)
                .then(|| u.price(&r.model, r.at, table))
                .flatten();
            let accumulate = |total: Option<f64>| {
                total
                    .zip(cost)
                    .map(|(a, b)| a + b)
                    .filter(|n| n.is_finite())
            };
            if unused.as_ref().is_some_and(|ids| ids.contains(id)) {
                unused_cost = accumulate(unused_cost);
            }
            estimated_cost = accumulate(estimated_cost);
            if r.contradictory {
                contradictory += 1;
                unknown_usage += 1;
                missing_cache += 1;
                continue;
            }
            if u.input.is_none() || u.output.is_none() {
                unknown_usage += 1;
            }
            add(&mut input, u.input);
            add(&mut output, u.output);
            add(&mut reasoning, u.output.and(u.reasoning));
            if let Some((i, c)) = u.input.zip(u.cached_input) {
                add(&mut known_input, Some(i));
                add(&mut known_cache, Some(c));
                add(&mut cold, Some(u64::from(i > 0 && c == 0)));
            } else {
                missing_cache += 1;
            }
        }
        let turn_ids: Vec<_> = self
            .receipts
            .iter()
            .filter(|(_, r)| r.job == crate::harness::usage::TURN)
            .map(|(id, _)| id.as_str())
            .collect();
        let links = request_evidence_links(context, &turn_ids).ok();
        let (protocol_changes, modified_prefixes, hosted_search) = links
            .as_deref()
            .map_or((None, None, None), |links| self.transitions(links));
        let mut summary = json!({
            "scope":"retained", "count":self.receipts.len(),
            "input":input,"output":output,"includedReasoning":reasoning,
            "knownInput":known_input,"knownCachedInput":known_cache,
            "coldStarts":cold,"missingCache":missing_cache,
            "protocolChanges":protocol_changes,"modifiedPrefixes":modified_prefixes,
            "unknownUsage":unknown_usage,"contradictoryUsage":contradictory,
            "estimatedCost":estimated_cost,
        });
        if let Some(search) = hosted_search {
            summary["hostedSearch"] = search;
        }
        if !preparations.is_empty() {
            summary["unadoptedPreparation"] = json!({
                "count":unused.as_ref().map(|ids| ids.len()), "estimatedCost":unused_cost,
            });
        }
        Some(summary)
    }

    fn transitions(
        &self,
        links: &[RequestEvidenceLink],
    ) -> (Option<u64>, Option<u64>, Option<Value>) {
        let mut protocol_changes = None;
        let mut modified_prefixes = None;
        let mut previous = HashMap::new();
        let mut countable_search = false;
        let mut observed = Some(0usize);
        let mut possible_charge = 0;
        for link in links {
            let Some(receipt) = self.receipts.get(&link.attempt_id) else {
                continue;
            };
            if let Some(prior) = previous.insert(link.session_id.as_str(), receipt) {
                if let Some((a, b)) = prior
                    .protocol
                    .as_deref()
                    .zip(receipt.protocol.as_deref())
                    .filter(|(a, b)| !a.is_empty() && !b.is_empty())
                {
                    add(&mut protocol_changes, Some(u64::from(a != b)));
                    if a == b {
                        let modified = prior
                            .prefix
                            .as_deref()
                            .zip(receipt.prefix.as_deref())
                            .and_then(|(prior, later)| {
                                crate::harness::usage::request_prefix_modified(prior, later)
                            });
                        add(&mut modified_prefixes, modified.map(u64::from));
                    }
                }
            }
            if link.hosted {
                countable_search = true;
                observed = if link.unknown_observation {
                    None
                } else {
                    observed.map(|n| n + link.observed.len())
                };
                possible_charge += usize::from(link.possible_charge);
            }
        }
        (
            protocol_changes,
            modified_prefixes,
            countable_search.then(|| json!({"observed":observed,"possibleCharge":possible_charge})),
        )
    }
}

fn add(sum: &mut Option<u64>, value: Option<u64>) {
    if let Some(n) = value {
        *sum = Some(sum.unwrap_or(0).saturating_add(n));
    }
}
