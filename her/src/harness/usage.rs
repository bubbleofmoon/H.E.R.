//! Usage facts (#173): one token-ledger sample (`ledger.rs`, the selected runtime's `data/token-usage-rust.jsonl`) for
//! each submission through the route module. Harness turns record each attempt with
//! its route and its place in the turn. One-shot jobs use the same submission guard.
//! The console's token views read these samples with every other sample and price
//! them by model at read time; `/api/usage/attribution` leaves them out of its comparison with DSH's own total, which
//! never saw these requests (`Ledger::dsh_comparable_samples`).
use crate::pricing::{self, Buckets, Cost, PriceTable, Rates};
use crate::run_record::{Component, Outcome, Trigger};
use crate::runtime::RuntimeContext;
use genai::chat::Usage;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// The `engine` and the `provider` of every sample written here.
pub(crate) const ENGINE: &str = "harness";
/// The `job` of a harness turn's samples.
pub(crate) const TURN: &str = "turn";
/// The `job` of the digest's samples.
pub(crate) const DIGEST: &str = "digest";
/// The `job` of a harness handover summary's samples.
pub(crate) const SUMMARY: &str = "summary";
/// One physical request with two independently authorized uses.
pub(crate) const EXTRACTION: &str = "extraction";
/// The `job` of a Managed Responses lookup.
pub(super) const SEARCH: &str = "search";

/// A single-attempt job may fail validation after the provider has already
/// reported usage. Expose its durable attempt identity and nullable charge
/// separately from the decoded answer.
pub(crate) struct ExtractionMeter {
    pub id: String,
    pub measured: std::sync::OnceLock<Option<i64>>,
    prepares: bool,
    pub submitted: OnceLock<()>,
    sent: OnceLock<()>,
}

impl ExtractionMeter {
    pub fn new(id: &str, prepares: bool) -> Self {
        Self {
            id: id.to_owned(),
            measured: OnceLock::new(),
            prepares,
            submitted: OnceLock::new(),
            sent: OnceLock::new(),
        }
    }

    pub(crate) fn submit(&self, context: &RuntimeContext) -> Result<(), String> {
        if self.prepares {
            super::store::preparation::submit(context, &self.id)?;
        }
        self.submitted.set(()).map_err(|_| "duplicate extraction submission".to_string())
    }

    pub(crate) fn mark_sent(&self) {
        self.sent.get_or_init(|| ());
    }

    pub(crate) fn was_sent(&self) -> bool {
        self.sent.get().is_some()
    }

    pub(super) fn observed(&self, usage: Option<&Usage>) {
        let measured = usage.map(Measurements::from).and_then(|counts| {
            if !counts.consistent() {
                return None;
            }
            i64::try_from(counts.input?.checked_add(counts.output?)?).ok()
        });
        self.measured.get_or_init(|| measured);
    }
}
/// The `job` of the slang learner's samples.
pub(crate) const SLANG: &str = "slang";
/// The `job` of the persona suggestion checker's samples.
pub(crate) const PERSONA_CHECKER: &str = "persona_checker";
/// The `job` of offline playbook evaluation samples.
pub(crate) const PLAYBOOK_OFFLINE: &str = "playbook_offline";
/// The `job` of decision-route samples (`harness::decision`).
pub(crate) const DECISION: &str = "decision";
/// The ledger key the digest's samples are filed under.
pub(crate) const DIGEST_KEY: &str = "internal:digest";
/// The ledger key the persona suggestion checker's samples are filed under.
pub(crate) const PERSONA_CHECKER_KEY: &str = "internal:persona-checker";
/// The ledger key offline playbook evaluation samples are filed under.
pub(crate) const PLAYBOOK_OFFLINE_KEY: &str = "internal:playbook-offline";

/// Where one request is filed in the token ledger.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Place {
    /// The conversation key, or a job's internal key (`DIGEST_KEY`).
    pub key: String,
    /// The turn number (`next_number`): one per harness turn, one per digest request.
    pub turn: i64,
    /// The request's step in its turn (0, 1, ...): every request of a turn, retries and failovers included, has its own.
    pub step: i64,
    /// Requests already sent for the same unchanged request (its retries and failovers); 0 for a fresh request.
    pub retry: i64,
}

/// The ledger session of `key` in this process: `<process id>/<key>`. The process id is minted once per process
/// (`turn_ledger::mint_id`), so the samples of two processes never share a session, and the turn numbers of one process
/// (`next_number`) never meet a number another process gave.
pub(crate) fn session(key: &str) -> String {
    static PROCESS: OnceLock<String> = OnceLock::new();
    format!("{}/{key}", PROCESS.get_or_init(|| crate::turn_ledger::mint_id("harness-")))
}

/// A turn number: the wall clock in milliseconds, strictly after every number this process gave before. The console
/// lists turns in time order, and no two turns of one process share a number, even within one millisecond, across
/// threads or after the clock is set back.
pub(crate) fn next_number() -> i64 {
    static LAST: AtomicI64 = AtomicI64::new(i64::MIN);
    let now = crate::parity_clock::now_ms();
    let mut last = LAST.load(Ordering::SeqCst);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST.compare_exchange(last, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

/// The SDK drops explicit zero details when deserializing. Read the provider's
/// counters at the wire boundary and again when reopening a saved response.
pub(crate) fn parse(value: &Value) -> Option<Usage> {
    let raw = value.get("captured_usage").unwrap_or(value);
    let mut fields = raw.as_object()?.clone();
    for (source, target) in [
        ("input_tokens", "prompt_tokens"),
        ("output_tokens", "completion_tokens"),
        ("input_tokens_details", "prompt_tokens_details"),
        ("output_tokens_details", "completion_tokens_details"),
    ] {
        if let Some(value) = fields.remove(source) {
            if fields.get(target).is_some_and(|other| *other != value) {
                return None;
            }
            fields.insert(target.into(), value);
        }
    }
    let raw = Value::Object(fields);
    let mut usage: Usage = serde_json::from_value(raw.clone()).ok()?;
    if let Some(details) = &mut usage.prompt_tokens_details {
        let input = &raw["prompt_tokens_details"];
        if input["cached_tokens"] == 0 {
            details.cached_tokens = Some(0);
        }
        if input["cache_creation_tokens"] == 0 || input["cache_write_tokens"] == 0 {
            details.cache_creation_tokens = Some(0);
        }
    }
    if let Some(details) = &mut usage.completion_tokens_details {
        if raw["completion_tokens_details"]["reasoning_tokens"] == 0 {
            details.reasoning_tokens = Some(0);
        }
    }
    Some(usage)
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Measurements {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) total: Option<u64>,
    pub(crate) cached_input: Option<u64>,
    pub(crate) cache_write: Option<u64>,
    pub(crate) reasoning: Option<u64>,
    #[serde(skip)]
    negative: bool,
}

impl From<&Usage> for Measurements {
    fn from(usage: &Usage) -> Self {
        let details = usage.prompt_tokens_details.as_ref();
        let reported = [
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens,
            details.and_then(|d| d.cached_tokens),
            details.and_then(|d| d.cache_creation_tokens),
            usage.completion_tokens_details.as_ref().and_then(|d| d.reasoning_tokens),
        ];
        let [input, output, total, cached_input, cache_write, reasoning] =
            reported.map(|count| count.and_then(|n| u64::try_from(n).ok()));
        Self {
            input,
            output,
            total,
            cached_input,
            cache_write,
            reasoning,
            negative: reported.into_iter().flatten().any(|n| n < 0),
        }
    }
}

impl Measurements {
    pub(crate) fn from_evidence(value: &Value) -> Option<Self> {
        if value["state"] == "contradictory" {
            return None;
        }
        let counts = serde_json::from_value::<Self>(value.clone()).ok()?;
        counts.consistent().then_some(counts)
    }

    pub(crate) fn consistent(&self) -> bool {
        let Some(classified) = self.cached_input.unwrap_or(0).checked_add(self.cache_write.unwrap_or(0)) else {
            return false;
        };
        let reasoning = self.reasoning.unwrap_or(0);
        let Some(minimum_total) = self.input.unwrap_or(classified).checked_add(self.output.unwrap_or(reasoning)) else {
            return false;
        };
        !self.negative
            && self.input.is_none_or(|input| input >= classified)
            && self.output.is_none_or(|output| output >= reasoning)
            && self.total.is_none_or(|total| {
                minimum_total <= total
                    && (self.input.is_none() || self.output.is_none() || minimum_total == total)
            })
    }

    fn state(&self) -> &'static str {
        let values = [self.input, self.output, self.total, self.cached_input, self.cache_write, self.reasoning];
        if !self.consistent() {
            "contradictory"
        } else if self.input.is_some() && self.output.is_some() {
            "reported"
        } else if values.iter().any(Option::is_some) {
            "partial"
        } else {
            "unavailable"
        }
    }

    pub(crate) fn price(&self, model: &str, at: i64, table: &PriceTable) -> Option<(Rates, Cost)> {
        let input = self.input?;
        let output = self.output?;
        if at <= 0 || !self.consistent() {
            return None;
        }
        let rates = pricing::rates_at(model, at, table);
        let hits = self.cached_input.unwrap_or(0);
        let writes = self.cache_write.unwrap_or(0);
        let remainder = input.checked_sub(hits)?.checked_sub(writes)?;
        // Unclassified input can be priced if its possible buckets have the same rate.
        if rates.estimated || (remainder > 0
            && ((self.cached_input.is_none() && rates.cache_hit != rates.cache_miss)
                || (self.cache_write.is_none() && rates.cache_write != rates.cache_miss)))
        {
            return None;
        }
        let cost = pricing::cost_of(&Buckets {
            cache_hit: hits as f64,
            cache_miss: remainder as f64,
            cache_write: writes as f64,
            output: output as f64,
            reasoning: 0.0,
        }, &rates);
        cost.total.is_finite().then_some((rates, cost))
    }

    fn buckets(&self) -> Option<Value> {
        if !self.consistent() || (self.input.is_none() && self.output.is_none()) {
            return None;
        }
        let hit = self.cached_input.unwrap_or(0);
        let write = self.cache_write.unwrap_or(0);
        Some(json!({
            "cacheMiss": self.input.map_or(0, |input| input - hit - write),
            "cacheHit": hit,
            "cacheWrite": write,
            "output": self.output.unwrap_or(0),
            "reasoning": self.reasoning.unwrap_or(0),
        }))
    }
}

const PREFIX_PRIOR_MARKS: usize = 8;

fn prefix_digest(digest: &hmac::Hmac<sha2::Sha256>) -> String {
    use base64::Engine as _;
    use hmac::Mac as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(digest.clone().finalize().into_bytes())
}

/// Keep a fixed number of recent user boundaries for comparing a request
/// against its predecessor. Each mark covers the endpoint, model, options,
/// tool menu and all preceding wire items. The newest user input is excluded.
pub(super) fn request_prefix(endpoint: &str, key: &str, body: &Value) -> String {
    use hmac::Mac as _;
    use std::fmt::Write as _;

    let items = body
        .get("input")
        .unwrap_or(&body["messages"])
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let through = items
        .iter()
        .rposition(|item| item["role"] == "user")
        .unwrap_or(items.len());
    let Ok(mut digest) = hmac::Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes()) else {
        crate::safe_eprintln!("[harness] request prefix unavailable");
        return String::new();
    };
    digest.update(b"her/request-prefix/v1\0");
    digest.update(endpoint.as_bytes());
    digest.update(&[0]);
    for key in ["model", "reasoning", "reasoning_effort", "tools", "store"] {
        digest.update(body[key].to_string().as_bytes());
        digest.update(&[0]);
    }
    let mut encoded = format!("v1,0:{}", prefix_digest(&digest));
    let mut marks = VecDeque::with_capacity(PREFIX_PRIOR_MARKS + 1);
    for (index, item) in items[..through].iter().enumerate() {
        if index != 0 && item["role"] == "user" {
            if marks.len() == PREFIX_PRIOR_MARKS {
                marks.pop_front();
            }
            marks.push_back((index, prefix_digest(&digest)));
        }
        digest.update(item.to_string().as_bytes());
        digest.update(&[0]);
    }
    if through != 0 {
        marks.push_back((through, prefix_digest(&digest)));
    }
    for (index, mark) in marks {
        let _ = write!(encoded, ",{index}:{mark}");
    }
    encoded
}

fn is_prefix_digest(value: &str) -> bool {
    value.len() == 43 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn prefix_marks(value: &str) -> Option<Vec<(usize, &str)>> {
    let mut marks = Vec::new();
    for point in value.strip_prefix("v1,")?.split(',') {
        let (length, digest) = point.split_once(':')?;
        let length: usize = length.parse().ok()?;
        if !is_prefix_digest(digest)
            || marks.len() >= PREFIX_PRIOR_MARKS + 2
            || marks.last().map_or(length != 0, |(prior, _)| length <= *prior)
        {
            return None;
        }
        marks.push((length, digest));
    }
    Some(marks)
}

pub(crate) fn is_request_prefix(value: &str) -> bool {
    value.is_empty() || is_prefix_digest(value) || prefix_marks(value).is_some()
}

pub(crate) fn request_prefix_modified(prior: &str, later: &str) -> Option<bool> {
    if prior.is_empty() || later.is_empty() {
        return None;
    }
    if prior == later {
        return Some(false);
    }
    let prior = prefix_marks(prior)?;
    let later = prefix_marks(later)?;
    let &(previous_length, previous_digest) = prior.last()?;
    let &(next_length, _) = later.last()?;
    if prior[0] != later[0] || next_length < previous_length {
        return Some(true);
    }
    later
        .iter()
        .find(|(length, _)| *length == previous_length)
        .map(|(_, digest)| *digest != previous_digest)
}

/// Nullable measurements preserve distinctions that the numeric ledger buckets
/// alone cannot represent, including absent cache details and a cold request.
pub(crate) fn evidence(usage: Option<&Usage>) -> Value {
    let counts = usage.map(Measurements::from).unwrap_or_default();
    let mut fields = json!(counts);
    fields["state"] = json!(counts.state());
    fields
}

/// Additive ledger buckets. Only consistent measurements contribute to totals.
/// Reasoning is already included in output. The unclassified remainder of a
/// prompt still consumes context, even when the cache detail is missing.
pub(crate) fn buckets(usage: &Usage) -> Option<Value> {
    Measurements::from(usage).buckets()
}

/// The ledger record of one request on route `route` (model `model`) of job `job`, at `at` ms.
/// Its `seq` is 0, so the ledger keeps the first record of a place and ignores a repeat
/// (`Ledger::apply`). A response without reported prompt or completion tokens is recorded as
/// evidence without billing (`b: null`). `attemptId` identifies the physical
/// request across submission, settlement and startup reconciliation.
pub(crate) fn row_for_attempt(
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: Option<&Usage>,
    at: i64,
    attempt_id: Option<&str>,
) -> Value {
    row_with_evidence(place, route, model, job, &evidence(usage), at, attempt_id)
}

fn row_with_evidence(
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: &Value,
    at: i64,
    attempt_id: Option<&str>,
) -> Value {
    let buckets = Measurements::from_evidence(usage).and_then(|counts| counts.buckets());
    let mut record = json!({
        "k": "turn",
        "t": at,
        "sid": session(&place.key),
        "seq": 0,
        "turn": place.turn,
        "step": place.step,
        "retry": place.retry,
        "key": place.key,
        "model": model,
        "provider": ENGINE,
        "engine": ENGINE,
        "route": route,
        "job": job,
        "usage": usage,
        "b": buckets,
    });
    if let (Some(id), Some(obj)) = (attempt_id, record.as_object_mut()) {
        obj.insert("attemptId".into(), json!(id));
    }
    record
}

pub(super) fn durable_one_shot(job: &str) -> bool {
    matches!(job, DIGEST | SUMMARY | EXTRACTION | SEARCH)
}

/// Publish nullable evidence before a paid one-shot request can leave. Only a
/// later usage fact can supply billing buckets for the same physical identity.
pub(super) fn record_submission(
    context: &RuntimeContext,
    route: &super::routes::Route,
    job: &str,
    id: &str,
    prefix: &str,
    at: i64,
) -> Result<(), String> {
    let row = json!({
        "k": "request",
        "t": at,
        "engine": ENGINE,
        "model": redact_field(context, &route.model),
        "route": redact_field(context, &route.id),
        "job": job,
        "attemptId": id,
        "protocol": route.spec.protocol,
        "prefix": prefix,
        "usage": evidence(None),
        "b": null,
    });
    crate::ledger::LedgerStorage::append_durable_for_runtime(context, &row)
        .map_err(|_| "one-shot submission receipt unavailable".into())
}

/// A known local refusal cancels its provisional marker. Use the original
/// timestamp so merged ledgers preserve write order even after a clock change.
pub(super) fn withdraw_submission(context: &RuntimeContext, id: &str, at: i64, job: &str) {
    let row = json!({"k":"request-withheld","engine":ENGINE,"attemptId":id,"t":at});
    if crate::ledger::LedgerStorage::append_durable_for_runtime(context, &row).is_err() {
        crate::recovery_log::record(
            context,
            usage_trigger(job),
            Component::ModelChain,
            "usage-unrecorded",
            Outcome::Failed,
            "one-shot withdrawal receipt unavailable",
        );
    }
}

fn usage_trigger(job: &str) -> Trigger {
    if job == DIGEST { Trigger::Digest } else { Trigger::Turn }
}

/// Redact any configured secrets in `route` or `model` before persisting a usage fact or failure.
fn redact_field(context: &RuntimeContext, text: &str) -> String {
    let Ok(mut keys) = crate::settings::stored_secrets(context) else {
        return "[REDACTED]".to_string();
    };
    keys.extend(crate::settings::harness_credential(context));
    keys.sort_unstable_by_key(|key| std::cmp::Reverse(key.len()));
    super::routes::redact_credentials(text, &keys)
}

/// Records one usage fact (`row_for_attempt`) in the selected runtime's token ledger. A runtime
/// that is not selected records nothing; a failed write goes to the run record (component
/// `model-chain`, event `usage-unrecorded`, tagged with `Trigger::Digest` for digest jobs and
/// `Trigger::Turn` otherwise) and never fails the request.
pub(crate) fn record_attempt(
    context: &RuntimeContext,
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: Option<&Usage>,
    attempt_id: Option<&str>,
    request: Option<(super::routes::Protocol, &str)>,
) {
    let safe_route = redact_field(context, route);
    let safe_model = redact_field(context, model);
    let mut row = row_for_attempt(
        place,
        &safe_route,
        &safe_model,
        job,
        usage,
        crate::parity_clock::now_ms(),
        attempt_id,
    );
    if let Some((protocol, prefix)) = request {
        row["protocol"] = json!(protocol);
        row["prefix"] = json!(prefix);
    }
    let write = if durable_one_shot(job) && attempt_id.is_some() {
        crate::ledger::LedgerStorage::append_durable_for_runtime(context, &row)
    } else {
        crate::ledger::append_record_for_runtime(context, &row)
    };
    if let Err(error) = write {
        crate::recovery_log::record(
            context,
            usage_trigger(job),
            Component::ModelChain,
            "usage-unrecorded",
            Outcome::Failed,
            &format!(
                "{}: route {safe_route} step {}: a usage fact was not written ({error})",
                place.key, place.step
            ),
        );
    }
}

/// Recover durable attempt evidence at startup, including usage measured before
/// a crash that prevented saving a response or appending its usage row.
pub(crate) fn reconcile_startup(context: &RuntimeContext) -> Result<usize, String> {
    let after_seq = crate::ledger::LedgerStorage::read_reconcile_seq(context)?;
    let attempts = super::store::attempt_usage_after(context, after_seq)?;
    if attempts.is_empty() {
        return Ok(0);
    }
    let existing = crate::ledger::Ledger::load_all_for_runtime(context)?;
    let candidates: Vec<crate::ledger::ReconcileCandidate> = attempts
        .iter()
        .map(|attempt| crate::ledger::ReconcileCandidate {
            attempt_id: attempt.attempt_id.clone(),
            key: attempt.conversation.clone(),
            model: redact_field(context, &attempt.model),
            ended_ms: attempt.ended_ms,
            buckets: Measurements::from_evidence(&attempt.usage)
                .and_then(|counts| counts.buckets())
                .as_ref()
                .map(|u| crate::pricing::normalize_usage(Some(u))),
        })
        .collect();
    let missing = crate::ledger::plan_harness_reconciliation(&existing, &candidates);
    for idx in &missing {
        let attempt = &attempts[*idx];
        let safe_route = redact_field(context, &attempt.route);
        let safe_model = redact_field(context, &attempt.model);
        let place = Place {
            key: attempt.conversation.clone(),
            turn: next_number(),
            step: 0,
            retry: 0,
        };
        let mut row = row_with_evidence(
            &place,
            &safe_route,
            &safe_model,
            TURN,
            &attempt.usage,
            attempt.ended_ms,
            Some(&attempt.attempt_id),
        );
        if let Some((protocol, prefix)) = &attempt.request {
            row["protocol"] = json!(protocol);
            row["prefix"] = json!(prefix);
        }
        crate::ledger::LedgerStorage::append_durable_for_runtime(context, &row)?;
    }
    if let Some(max_seq) = attempts.iter().map(|c| c.seq).max() {
        crate::ledger::LedgerStorage::advance_reconcile_seq(context, max_seq)?;
    }
    Ok(missing.len())
}

const MAX_DAILY_CACHE_RUNTIMES: usize = 16;
const DAILY_CACHE_PREFIX_BYTES: usize = 512;

#[derive(Clone, Default)]
struct EvictDayState {
    dropped: i64,
    max_seq: i64,
    tokens_for_day: u64,
}

#[derive(Clone, Default)]
struct BaseDayState {
    seq: i64,
    tokens_for_day: u64,
}

#[derive(Clone, Default)]
struct DailyUsageAccumulator {
    seen: HashMap<(String, i64, i64, i64), (i64, u64)>,
    evicts: HashMap<String, EvictDayState>,
    bases: HashMap<String, BaseDayState>,
    total_tokens: u64,
}

struct DailyUsageCacheEntry {
    zone: String,
    day: jiff::civil::Date,
    offset: u64,
    file_len: u64,
    modified: Option<SystemTime>,
    prefix: Vec<u8>,
    acc: DailyUsageAccumulator,
}

#[derive(Default)]
struct DailyUsageCache {
    entries: HashMap<PathBuf, DailyUsageCacheEntry>,
    order: VecDeque<PathBuf>,
}

impl DailyUsageCache {
    fn touch(&mut self, path: &PathBuf) {
        self.order.retain(|p| p != path);
        self.order.push_back(path.clone());
        while self.order.len() > MAX_DAILY_CACHE_RUNTIMES {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }
}

fn daily_usage_cache() -> &'static Mutex<DailyUsageCache> {
    static CACHE: OnceLock<Mutex<DailyUsageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(DailyUsageCache::default()))
}

/// Drop cached daily usage tail state for the selected runtime after ledger compaction or reset.
pub(crate) fn invalidate_daily_cache(context: &RuntimeContext) {
    let rust_path = context
        .resolve_path(
            crate::runtime::RuntimeArea::Data,
            "token-usage-rust.jsonl",
            crate::runtime::PathIntent::ReadFile,
        )
        .ok();
    let sidecar_path = context
        .resolve_path(
            crate::runtime::RuntimeArea::Data,
            "token-usage-rust.jsonl.compact",
            crate::runtime::PathIntent::ReadFile,
        )
        .ok();
    let mut cache = daily_usage_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    for p in [rust_path, sidecar_path].into_iter().flatten() {
        cache.entries.remove(&p);
        cache.order.retain(|item| item != &p);
    }
}

fn read_prefix_bytes(file: &mut std::fs::File, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; limit];
    let mut read_total = 0;
    while read_total < limit {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(read_total);
    Ok(buf)
}

fn bucket_tokens(b: Option<&Value>) -> u64 {
    crate::pricing::normalize_usage(b)
        .total()
        .round()
        .max(0.0) as u64
}

impl DailyUsageAccumulator {
    fn sid_contribution(&self, sid: &str) -> u64 {
        let base = self.bases.get(sid);
        let base_seq = base.map(|b| b.seq);
        let mut sum = base.map_or(0, |b| b.tokens_for_day);
        if let Some(ev) = self.evicts.get(sid) {
            let covered = base_seq.is_some_and(|b| ev.max_seq >= 0 && b >= ev.max_seq);
            if !covered {
                sum = sum.saturating_add(ev.tokens_for_day);
            }
        }
        for ((k_sid, _, _, _), &(t_seq, t_tokens)) in &self.seen {
            if k_sid == sid && base_seq.is_none_or(|b| t_seq > b) {
                sum = sum.saturating_add(t_tokens);
            }
        }
        sum
    }

    fn ingest_line(&mut self, line: &str, zone: &jiff::tz::TimeZone, day: jiff::civil::Date) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let Some(sid) = record
            .get("sid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let kind = record.get("k").and_then(Value::as_str).unwrap_or("");
        match kind {
            "turn" => {
                let Some(t) = record.get("t").and_then(Value::as_i64) else {
                    return;
                };
                if crate::local_time::at(t, zone).date() != day {
                    return;
                }
                let Some(turn) = record.get("turn").and_then(Value::as_i64) else {
                    return;
                };
                let Some(step) = record.get("step").and_then(Value::as_i64) else {
                    return;
                };
                if record.get("b").is_none_or(Value::is_null) {
                    return;
                }
                let retry = record.get("retry").and_then(Value::as_i64).unwrap_or(0);
                let seq = record.get("seq").and_then(Value::as_i64).unwrap_or(-1);
                let tokens = bucket_tokens(record.get("b"));
                let base_seq = self.bases.get(sid).map(|b| b.seq);
                let key = (sid.to_string(), turn, step, retry);
                match self.seen.get_mut(&key) {
                    Some((prev_seq, prev_tokens)) => {
                        if seq > *prev_seq {
                            let was_live = base_seq.is_none_or(|b| *prev_seq > b);
                            let is_live = base_seq.is_none_or(|b| seq > b);
                            if was_live {
                                self.total_tokens = self.total_tokens.saturating_sub(*prev_tokens);
                            }
                            if is_live {
                                self.total_tokens = self.total_tokens.saturating_add(tokens);
                            }
                            *prev_seq = seq;
                            *prev_tokens = tokens;
                        }
                    }
                    None => {
                        if base_seq.is_none_or(|b| seq > b) {
                            self.total_tokens = self.total_tokens.saturating_add(tokens);
                        }
                        self.seen.insert(key, (seq, tokens));
                    }
                }
            }
            "evict" => {
                let dropped = record.get("dropped").and_then(Value::as_i64).unwrap_or(0);
                if self
                    .evicts
                    .get(sid)
                    .is_some_and(|prev| prev.dropped >= dropped)
                {
                    return;
                }
                let max_seq = record.get("maxSeq").and_then(Value::as_i64).unwrap_or(-1);
                let tokens_for_day =
                    if let Some(slots) = crate::ledger::parse_evict_slots(record.get("slots")) {
                        slots
                            .into_iter()
                            .filter(|(slot, _)| {
                                let slot_ms = slot.saturating_mul(crate::ledger::DAILY_SLOT_MS);
                                crate::local_time::at(slot_ms, zone).date() == day
                            })
                            .fold(0u64, |acc, (_, tokens)| acc.saturating_add(tokens))
                    } else if let Some(t) = record.get("t").and_then(Value::as_i64) {
                        if t > 0 && crate::local_time::at(t, zone).date() == day {
                            bucket_tokens(record.get("b"))
                        } else {
                            0
                        }
                    } else {
                        0
                    };
                let base_seq = self.bases.get(sid).map(|b| b.seq);
                if let Some(prev) = self.evicts.get(sid) {
                    let prev_covered =
                        base_seq.is_some_and(|b| prev.max_seq >= 0 && b >= prev.max_seq);
                    if !prev_covered {
                        self.total_tokens = self.total_tokens.saturating_sub(prev.tokens_for_day);
                    }
                }
                let new_covered = base_seq.is_some_and(|b| max_seq >= 0 && b >= max_seq);
                if !new_covered {
                    self.total_tokens = self.total_tokens.saturating_add(tokens_for_day);
                }
                self.evicts.insert(
                    sid.to_string(),
                    EvictDayState {
                        dropped,
                        max_seq,
                        tokens_for_day,
                    },
                );
            }
            "base" => {
                let seq = record.get("seq").and_then(Value::as_i64).unwrap_or(-1);
                if self.bases.get(sid).is_some_and(|prev| prev.seq > seq) {
                    return;
                }
                let tokens_for_day = record
                    .get("t")
                    .and_then(Value::as_i64)
                    .filter(|&t| t > 0 && crate::local_time::at(t, zone).date() == day)
                    .map_or(0, |_| bucket_tokens(record.get("b")));
                let old_contrib = self.sid_contribution(sid);
                self.bases
                    .insert(sid.to_string(), BaseDayState { seq, tokens_for_day });
                let new_contrib = self.sid_contribution(sid);
                self.total_tokens = self
                    .total_tokens
                    .saturating_sub(old_contrib)
                    .saturating_add(new_contrib);
            }
            _ => {}
        }
    }
}

/// Aggregates total tokens (`cacheMiss + cacheHit + cacheWrite + output`) from
/// `data/token-usage-rust.jsonl` for the active `time.zone` calendar day containing `now_ms`,
/// distinguishing missing/empty ledgers (`Ok(0)`) from unreadable ledgers (`Err(...)`) so callers
/// with an active quota cap can fail closed.
pub(crate) fn daily_tokens_for_day_checked(
    context: &RuntimeContext,
    cfg: &Value,
    now_ms: i64,
) -> Result<u64, String> {
    let zone = crate::local_time::configured_zone(cfg);
    let zone_name = crate::local_time::stable_zone_name(&zone);
    let day = crate::local_time::at(now_ms, &zone).date();

    let rust_path = context
        .resolve_path(
            crate::runtime::RuntimeArea::Data,
            "token-usage-rust.jsonl",
            crate::runtime::PathIntent::ReadOptionalFile,
        )
        .map_err(|e| {
            invalidate_daily_cache(context);
            format!("token usage ledger path unavailable: {e}")
        })?;
    let path = match std::fs::symlink_metadata(&rust_path) {
        Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
            invalidate_daily_cache(context);
            return Err("token usage ledger path is not a regular file".to_string());
        }
        Ok(meta) if meta.len() > 0 => rust_path,
        Ok(_) => {
            let sidecar_path = context
                .resolve_path(
                    crate::runtime::RuntimeArea::Data,
                    "token-usage-rust.jsonl.compact",
                    crate::runtime::PathIntent::ReadOptionalFile,
                )
                .map_err(|e| {
                    invalidate_daily_cache(context);
                    format!("token usage sidecar path unavailable: {e}")
                })?;
            match std::fs::symlink_metadata(&sidecar_path) {
                Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
                    invalidate_daily_cache(context);
                    return Err("token usage sidecar path is not a regular file".to_string());
                }
                Ok(meta) if meta.len() > 0 => sidecar_path,
                Ok(_) => {
                    invalidate_daily_cache(context);
                    return Ok(0);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    invalidate_daily_cache(context);
                    return Ok(0);
                }
                Err(e) => {
                    invalidate_daily_cache(context);
                    return Err(format!("token usage sidecar unreadable: {e}"));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let sidecar_path = context
                .resolve_path(
                    crate::runtime::RuntimeArea::Data,
                    "token-usage-rust.jsonl.compact",
                    crate::runtime::PathIntent::ReadOptionalFile,
                )
                .map_err(|err| {
                    invalidate_daily_cache(context);
                    format!("token usage sidecar path unavailable: {err}")
                })?;
            match std::fs::symlink_metadata(&sidecar_path) {
                Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
                    invalidate_daily_cache(context);
                    return Err("token usage sidecar path is not a regular file".to_string());
                }
                Ok(meta) if meta.len() > 0 => sidecar_path,
                Ok(_) => {
                    invalidate_daily_cache(context);
                    return Ok(0);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    invalidate_daily_cache(context);
                    return Ok(0);
                }
                Err(err) => {
                    invalidate_daily_cache(context);
                    return Err(format!("token usage sidecar unreadable: {err}"));
                }
            }
        }
        Err(e) => {
            invalidate_daily_cache(context);
            return Err(format!("token usage ledger unreadable: {e}"));
        }
    };
    let mut file = std::fs::File::open(&path).map_err(|e| {
        invalidate_daily_cache(context);
        format!("token usage ledger open failed: {e}")
    })?;
    let meta = file.metadata().map_err(|e| {
        invalidate_daily_cache(context);
        format!("token usage ledger metadata failed: {e}")
    })?;
    let file_len = meta.len();
    let modified = meta.modified().ok();

    let candidate = {
        let mut cache = daily_usage_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.entries.get(&path) {
            if entry.zone == zone_name && entry.day == day {
                if entry.file_len == file_len && entry.modified == modified {
                    let out = entry.acc.total_tokens;
                    cache.touch(&path);
                    return Ok(out);
                }
                if file_len > entry.file_len
                    && entry.offset <= file_len
                    && !entry.prefix.is_empty()
                {
                    Some((
                        entry.offset,
                        entry.prefix.clone(),
                        entry.acc.clone(),
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };

    let prefix_bytes = read_prefix_bytes(&mut file, DAILY_CACHE_PREFIX_BYTES).map_err(|e| {
        invalidate_daily_cache(context);
        format!("token usage ledger prefix read failed: {e}")
    })?;
    let (start_offset, mut acc) = match candidate {
        Some((cand_offset, previous_prefix, cand_acc))
            if cand_offset > 0
                && prefix_bytes.starts_with(&previous_prefix)
                && file.seek(SeekFrom::Start(cand_offset)).is_ok() =>
        {
            (cand_offset, cand_acc)
        }
        _ => {
            file.seek(SeekFrom::Start(0)).map_err(|e| {
                invalidate_daily_cache(context);
                format!("token usage ledger seek failed: {e}")
            })?;
            (0, DailyUsageAccumulator::default())
        }
    };

    let mut reader = BufReader::new(file);
    let mut current_offset = start_offset;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read_bytes = reader.read_until(b'\n', &mut buf).map_err(|e| {
            invalidate_daily_cache(context);
            format!("token usage ledger read failed: {e}")
        })?;
        if read_bytes == 0 {
            break;
        }
        let has_newline = buf.ends_with(b"\n");
        if let Ok(line) = std::str::from_utf8(&buf) {
            acc.ingest_line(line, &zone, day);
        }
        if has_newline {
            current_offset = current_offset.saturating_add(read_bytes as u64);
        } else {
            break;
        }
    }

    let total_tokens = acc.total_tokens;
    let mut cache = daily_usage_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    cache.entries.insert(
        path.clone(),
        DailyUsageCacheEntry {
            zone: zone_name,
            day,
            offset: current_offset,
            file_len,
            modified,
            prefix: prefix_bytes,
            acc,
        },
    );
    cache.touch(&path);
    Ok(total_tokens)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn daily_tokens_for_day(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> u64 {
    daily_tokens_for_day_checked(context, cfg, now_ms).unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn row(
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: Option<&Usage>,
    at: i64,
) -> Value {
    row_for_attempt(place, route, model, job, usage, at, None)
}

#[cfg(test)]
pub(crate) fn record(
    context: &RuntimeContext,
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: Option<&Usage>,
) {
    record_attempt(context, place, route, model, job, usage, None, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;

    fn usage(value: Value) -> Usage {
        serde_json::from_value(value).unwrap()
    }

    fn place(key: &str, turn: i64, step: i64, retry: i64) -> Place {
        Place {
            key: key.into(),
            turn,
            step,
            retry,
        }
    }

    /// The ledger the console reads from these rows, as the Rust ledger file holds them.
    fn ledger(rows: &[Value]) -> Ledger {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        Ledger::load_all_from_sources(None, Some(text.as_str()), None)
    }

    struct Fixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
        cfg: Value,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        /// A selected runtime whose model relay listens on `model_port`.
        fn new(tag: &str, harness: Value, model_port: u16) -> Self {
            let root = crate::install_root::development_root(
                std::env::temp_dir().join(format!("her-173-{tag}-{}", crate::turn_ledger::mint_id(""))),
            );
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let cfg = json!({"ownerQQ": 8808, "consoleToken": "synthetic-console-token-173", "harness": harness});
            std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
            std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-173").unwrap();
            std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                json!({"dsh": "http://127.0.0.1:1", "model": format!("http://127.0.0.1:{model_port}"), "onebot": "http://127.0.0.1:1"})
                    .to_string(),
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context, cfg }
        }

        /// The rows of the selected runtime's Rust ledger, in order.
        fn rows(&self) -> Vec<Value> {
            std::fs::read_to_string(self.root.join("data/token-usage-rust.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|row| row["k"] == "turn")
                .collect()
        }
    }

    #[test]
    fn harness_usage_buckets_split_the_prompt_into_hits_writes_and_misses() {
        let full = usage(json!({"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
            "prompt_tokens_details": {"cached_tokens": 30, "cache_creation_tokens": 10},
            "completion_tokens_details": {"reasoning_tokens": 5}}));
        assert_eq!(
            buckets(&full),
            Some(json!({"cacheMiss": 60, "cacheHit": 30, "cacheWrite": 10, "output": 20, "reasoning": 5}))
        );
        let plain = usage(json!({"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}));
        assert_eq!(
            buckets(&plain),
            Some(json!({"cacheMiss": 12, "cacheHit": 0, "cacheWrite": 0, "output": 3, "reasoning": 0}))
        );
        let over = usage(json!({"prompt_tokens": 10, "completion_tokens": 1, "prompt_tokens_details": {"cached_tokens": 40}}));
        assert!(buckets(&over).is_none(), "contradictory counters cannot become charges");
        let output_only = usage(json!({"completion_tokens": 7}));
        assert_eq!(
            buckets(&output_only),
            Some(json!({"cacheMiss": 0, "cacheHit": 0, "cacheWrite": 0, "output": 7, "reasoning": 0}))
        );
        let negative = usage(json!({"prompt_tokens": -5, "completion_tokens": 4}));
        assert!(buckets(&negative).is_none(), "negative counts cannot become charges");
        assert_eq!(buckets(&usage(json!({"total_tokens": 15}))), None, "a total alone is no bucket");
        assert_eq!(buckets(&usage(json!({"prompt_tokens": 0, "completion_tokens": 0}))).unwrap()["output"], 0);
        assert_eq!(buckets(&Usage::default()), None);
        let huge = usage(json!({"prompt_tokens": i32::MAX, "completion_tokens": i32::MAX}));
        assert_eq!(buckets(&huge).unwrap()["output"], i64::from(i32::MAX), "the largest count stays exact");
    }

    #[test]
    fn harness_usage_h06_rejects_impossible_partial_counters() {
        for wire in [
            json!({"prompt_tokens": 8, "total_tokens": 10,
                "completion_tokens_details": {"reasoning_tokens": 4}}),
            json!({"completion_tokens": 3, "total_tokens": 10,
                "prompt_tokens_details": {"cached_tokens": 5, "cache_creation_tokens": 3}}),
        ] {
            let parsed = parse(&wire).unwrap();
            assert_eq!(evidence(Some(&parsed))["state"], "contradictory", "{wire}");
            assert_eq!(buckets(&parsed), None, "impossible counts cannot enter billing");
        }
        let valid = parse(&json!({"prompt_tokens": 8, "total_tokens": 12,
            "completion_tokens_details": {"reasoning_tokens": 4}})).unwrap();
        assert_eq!(evidence(Some(&valid))["state"], "partial");
        assert_eq!(buckets(&valid).unwrap()["cacheMiss"], 8);
    }

    #[test]
    fn harness_usage_rows_read_back_as_ledger_samples_once_per_place() {
        let reported = usage(json!({"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}));
        let first = row(&place("group:1", 1000, 0, 0), "a", "model-a", TURN, Some(&reported), 2000);
        let repeat = row(&place("group:1", 1000, 0, 0), "a", "model-a", TURN, Some(&reported), 2001);
        let retry = row(&place("group:1", 1000, 1, 1), "b", "model-b", TURN, Some(&reported), 2002);
        for field in ["k", "sid", "seq", "turn", "step", "retry", "key", "model", "provider", "engine", "route", "job", "b"] {
            assert!(first.get(field).is_some(), "{field}: {first}");
        }
        assert_eq!((first["seq"].as_i64(), first["engine"].as_str(), first["provider"].as_str()), (Some(0), Some("harness"), Some("harness")));
        let dsh = json!({"k": "turn", "t": 2003, "sid": "dsh-session-1", "seq": 4, "turn": 1, "step": 0, "retry": 0,
            "key": "group:1", "model": "model-d", "provider": "relay", "b": {"cacheMiss": 5, "output": 1}});
        let ledger = ledger(&[first, repeat, retry, dsh]);
        assert_eq!(ledger.samples.len(), 3, "a repeated place is ignored, as a replayed DSH sample is");
        let ours: Vec<&str> = ledger.dsh_comparable_samples().map(|sample| sample.session_id.as_str()).collect();
        assert_eq!(ours, ["dsh-session-1"], "only DSH's own samples are compared with its total");
        let sample = ledger.samples.values().find(|sample| sample.step == 1).unwrap();
        assert_eq!((sample.engine.as_str(), sample.model.as_str(), sample.retry), ("harness", "model-b", 1));
        let summary = ledger.summary(&crate::pricing::resolve(None), 50);
        assert_eq!(summary["conversations"].as_array().unwrap().len(), 1, "harness and DSH usage of one conversation share its row");
        assert_eq!(summary["totals"]["steps"], 3);
        assert_eq!(summary["totals"]["turns"], 2, "one harness turn and one DSH turn");
        assert_eq!(summary["totals"]["totalTokens"], 36.0);
    }

    #[test]
    fn harness_usage_a_response_without_reported_tokens_is_evidence_without_billing() {
        let unreported = row(&place("group:1", 1000, 0, 0), "a", "model-a", TURN, None, 2000);
        assert_eq!(unreported["b"], Value::Null);
        let total_only = row(&place("group:1", 1000, 1, 0), "a", "model-a", TURN, Some(&usage(json!({"total_tokens": 9}))), 2001);
        assert_eq!(total_only["b"], Value::Null);
        let ledger = ledger(&[unreported, total_only]);
        assert_eq!((ledger.samples.len(), ledger.journal_lines, ledger.dropped_lines), (0, 2, 0));
    }

    #[test]
    fn harness_usage_turn_numbers_strictly_increase_within_the_process() {
        let before = crate::parity_clock::now_ms();
        let mut numbers: Vec<i64> = (0..1000).map(|_| next_number()).collect();
        assert!(numbers[0] >= before, "a number is never before the wall clock");
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]), "a thousand numbers in one millisecond stay distinct and ordered");
        let threads: Vec<_> = (0..4).map(|_| std::thread::spawn(|| (0..500).map(|_| next_number()).collect::<Vec<i64>>())).collect();
        for thread in threads {
            numbers.extend(thread.join().unwrap());
        }
        let count = numbers.len();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), count, "concurrent turns never share a number");
    }

    #[test]
    fn harness_usage_each_process_files_a_key_under_its_own_session() {
        let group = session("group:1");
        assert_eq!(group, session("group:1"), "one session per key in a process");
        assert_ne!(group, session("group:2"));
        assert!(group.starts_with("harness-") && group.ends_with("/group:1"), "{group}");
        // Another process (a restart) mints another id: its numbers may repeat without meeting these.
        let other = format!("harness-other/{}", "group:1");
        let mut earlier = row(&place("group:1", 1000, 0, 0), "a", "model-a", TURN, Some(&usage(json!({"completion_tokens": 3}))), 2000);
        earlier["sid"] = json!(other);
        let later = row(&place("group:1", 1000, 0, 0), "a", "model-a", TURN, Some(&usage(json!({"completion_tokens": 3}))), 2001);
        let ledger = ledger(&[earlier, later]);
        assert_eq!(ledger.samples.len(), 2, "two processes never overwrite each other's samples");
        let summary = ledger.summary(&crate::pricing::resolve(None), 50);
        assert_eq!(summary["conversations"].as_array().unwrap().len(), 1, "both stay one conversation");
        assert_eq!(summary["conversations"][0]["turns"], 2);
    }

    #[test]
    fn harness_usage_many_sessions_of_one_conversation_stay_one_conversation_row() {
        let rows: Vec<Value> = (0..3000)
            .map(|n| {
                let mut row = row(&place("group:1", 1000 + n, 0, 0), "a", "model-a", TURN, Some(&usage(json!({"completion_tokens": 1}))), 2000 + n);
                row["sid"] = json!(format!("harness-process-{n}/group:1"));
                row
            })
            .collect();
        let ledger = ledger(&rows);
        let ids = ledger.all_session_ids();
        assert_eq!(ids.len(), 3000);
        assert_eq!((ids[0].as_str(), ids[2999].as_str()), ("harness-process-0/group:1", "harness-process-2999/group:1"), "ledger order is kept");
        let summary = ledger.summary(&crate::pricing::resolve(None), 50);
        assert_eq!(summary["conversations"].as_array().unwrap().len(), 1);
        assert_eq!((summary["conversations"][0]["sessions"].as_i64(), summary["totals"]["turns"].as_i64()), (Some(3000), Some(3000)));
        assert_eq!(ledger.dsh_comparable_samples().count(), 0);
    }

    #[test]
    fn harness_usage_record_appends_to_the_selected_ledger_and_a_failed_write_never_fails_the_request() {
        let fixture = Fixture::new("record", json!({"model": "model-a"}), 1);
        let reported = usage(json!({"prompt_tokens": 12, "completion_tokens": 3}));
        record(&fixture.context, &place("private:8808", 1000, 0, 0), "model-a", "model-a", TURN, Some(&reported));
        record(&fixture.context, &place("private:8808", 1000, 0, 0), "model-a", "model-a", TURN, Some(&reported));
        let rows = fixture.rows();
        assert_eq!(rows.len(), 2, "each call appends");
        assert_eq!(rows[0]["sid"], json!(session("private:8808")));
        let ledger = Ledger::load_all_for_runtime(&fixture.context).unwrap();
        assert_eq!(ledger.samples.len(), 1, "the repeat of one place is read once");
        let broken = Fixture::new("record-broken", json!({"model": "model-a"}), 1);
        std::fs::create_dir_all(broken.root.join("data/token-usage-rust.jsonl")).unwrap();
        record(&broken.context, &place("private:8808", 1000, 0, 0), "model-a", "model-a", TURN, Some(&reported));
        let unrecorded: Vec<String> = crate::recovery_log::page(&broken.context, &crate::run_record::Query::default())
            .unwrap()
            .records
            .into_iter()
            .filter(|record| record.event == "usage-unrecorded")
            .map(|record| record.reason)
            .collect();
        assert_eq!(unrecorded.len(), 1, "{unrecorded:?}");
        assert!(unrecorded[0].contains("private:8808") && unrecorded[0].contains("route model-a"), "{unrecorded:?}");
    }

    /// Reads one HTTP request from `socket` (headers and a `Content-Length` body).
    fn read_request(socket: &mut std::net::TcpStream) {
        use std::io::Read;
        let mut bytes = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let count = socket.read(&mut chunk).unwrap();
            assert_ne!(count, 0, "truncated fixture request");
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let length = String::from_utf8_lossy(&bytes[..split])
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                if bytes.len() >= split + 4 + length {
                    return;
                }
            }
        }
    }

    #[test]
    fn harness_usage_the_digest_records_each_request_under_its_internal_key() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                read_request(&mut socket);
                let body = json!({"id": "usage-173", "object": "chat.completion", "created": 1, "model": "digest-173",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "[]"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 40, "completion_tokens": 2, "total_tokens": 42, "prompt_tokens_details": {"cached_tokens": 10}}})
                .to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let chain = json!({"routes": [{"id": "first", "model": "digest-173"}, {"id": "second", "model": "other-173"}]});
        let fixture = Fixture::new("digest", chain, port);
        let model = crate::harness::one_shot::digest_model(&fixture.context, &fixture.cfg).unwrap();
        assert_eq!(model.complete("system", "input"), Ok("[]".to_string()));
        assert_eq!(model.complete("system", "input"), Ok("[]".to_string()));
        server.join().unwrap();
        let rows = fixture.rows();
        assert_eq!(rows.len(), 2, "one usage fact per digest request");
        for row in &rows {
            assert_eq!(
                (row["key"].as_str(), row["route"].as_str(), row["model"].as_str(), row["job"].as_str(), row["engine"].as_str()),
                (Some("internal:digest"), Some("first"), Some("digest-173"), Some("digest"), Some("harness"))
            );
            assert_eq!(row["b"], json!({"cacheMiss": 30, "cacheHit": 10, "cacheWrite": 0, "output": 2, "reasoning": 0}));
            assert_eq!(row["sid"], json!(session("internal:digest")));
        }
        assert!(rows[0]["turn"].as_i64() < rows[1]["turn"].as_i64(), "each request has its own, later turn number");
        let summary = Ledger::load_all_for_runtime(&fixture.context).unwrap().summary(&crate::pricing::resolve(None), 50);
        assert_eq!(summary["conversations"][0]["key"], "internal:digest");
        assert_eq!((summary["totals"]["turns"].as_i64(), summary["totals"]["totalTokens"].as_f64()), (Some(2), Some(84.0)));
    }

    #[test]
    fn harness_usage_the_digest_records_a_refused_answer_once() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            let body = json!({"id": "usage-173-refusal", "object": "chat.completion", "created": 1, "model": "digest-173",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": "content_filter"}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 2, "total_tokens": 42}})
            .to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let chain = json!({"routes": [{"id": "first", "model": "digest-173"}]});
        let fixture = Fixture::new("digest-refusal", chain, port);
        let model = crate::harness::one_shot::digest_model(&fixture.context, &fixture.cfg).unwrap();
        assert_eq!(
            model.complete("system", "input"),
            Err(crate::harness::one_shot::ModelError("refusal"))
        );
        server.join().unwrap();
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1, "a refused answer is paid for: exactly one usage fact, {rows:?}");
        assert_eq!(
            (rows[0]["key"].as_str(), rows[0]["route"].as_str(), rows[0]["model"].as_str(), rows[0]["job"].as_str()),
            (Some("internal:digest"), Some("first"), Some("digest-173"), Some("digest"))
        );
        assert_eq!(rows[0]["b"], json!({"cacheMiss": 40, "cacheHit": 0, "cacheWrite": 0, "output": 2, "reasoning": 0}));
    }

    #[test]
    fn harness_usage_digest_failure_uses_digest_trigger_and_redacts_route() {
        let fixture = Fixture::new("digest-trigger", json!({"model": "digest-173"}), 1);
        std::fs::create_dir(fixture.root.join("data/token-usage-rust.jsonl")).unwrap();
        record_attempt(
            &fixture.context,
            &place(DIGEST_KEY, 1000, 0, 0),
            "route-synthetic-model-key-173",
            "model-synthetic-model-key-173",
            DIGEST,
            Some(&usage(json!({"prompt_tokens": 5, "completion_tokens": 1}))),
            None,
            None,
        );
        let page = crate::recovery_log::page(&fixture.context, &crate::run_record::Query::default())
            .unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].trigger, Trigger::Digest);
        assert_eq!(page.records[0].event, "usage-unrecorded");
        assert!(page.records[0].reason.contains("route-[REDACTED]"));
        assert!(!page.records[0].reason.contains("synthetic-model-key-173"));
    }

    #[test]
    fn harness_usage_handover_summary_attributes_usage_to_conversation() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket);
            let body = json!({
                "id": "sum-259",
                "object": "chat.completion",
                "created": 1,
                "model": "sum-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "简短摘要"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 25, "completion_tokens": 5, "total_tokens": 30}
            })
            .to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let chain = json!({"routes": [{"id": "sum-route", "model": "sum-model"}]});
        let fixture = Fixture::new("handover-attr", chain, port);
        let port = crate::harness::one_shot::extraction_model(
            &fixture.context,
            &fixture.cfg,
            "group:101",
            SUMMARY,
            None,
        )
        .unwrap();
        assert_eq!(
            port.complete(crate::harness::handover::SUMMARY_PROMPT, "transcript"),
            Ok("简短摘要".to_string())
        );
        server.join().unwrap();
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["key"], "group:101");
        assert_eq!(rows[0]["job"], "summary");
        assert_eq!(rows[0]["route"], "sum-route");
    }

    #[test]
    fn harness_usage_reconcile_startup_captures_missing_attempts_without_double_counting() {
        let fixture = Fixture::new("reconcile", json!({"model": "rec-model"}), 1);
        let db_path = fixture.root.join("data/conversations.db");
        let _store = crate::harness::store::Store::open(&fixture.context).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO sessions(id,conversation,generation) VALUES('s1','group:200','g1')",
            [],
        )
        .unwrap();
        for (turn_id, state) in [
            ("t-recorded", "completed"),
            ("t-crashed", "completed"),
            ("t-legacy", "completed"),
            ("t-cancelled", "cancelled"),
        ] {
            conn.execute(
                "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms) \
                 VALUES(?1,'s1','group:200','chat',?2,1000)",
                rusqlite::params![turn_id, state],
            )
            .unwrap();
        }
        let resp_rec =
            json!({"captured_usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
        let resp_crash =
            json!({"captured_usage": {"prompt_tokens": 40, "completion_tokens": 8}}).to_string();
        let resp_legacy =
            json!({"captured_usage": {"prompt_tokens": 15, "completion_tokens": 3}}).to_string();
        for (aid, tid, state, ended, resp) in [
            ("att-recorded", "t-recorded", "completed", Some(2000i64), Some(resp_rec)),
            ("att-crashed", "t-crashed", "completed", Some(3000i64), Some(resp_crash)),
            ("att-legacy", "t-legacy", "completed", Some(4000i64), Some(resp_legacy)),
            ("att-cancelled", "t-cancelled", "cancelled", Some(5000i64), None),
        ] {
            conn.execute(
                "INSERT INTO model_attempts(\
                 id,turn_id,model,endpoint,state,begun_ms,ended_ms,response) \
                 VALUES(?1,?2,'rec-model','http://127.0.0.1:1',?3,1000,?4,?5)",
                rusqlite::params![aid, tid, state, ended, resp],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(session_id,turn_id,attempt_id,kind,payload,created_ms) \
                 VALUES('s1',?1,?2,'model_attempt_started',?3,1000)",
                rusqlite::params![
                    tid,
                    aid,
                    json!({"model": "rec-model", "route": "route-rec"}).to_string()
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(session_id,turn_id,attempt_id,kind,payload,created_ms) \
                 VALUES('s1',?1,?2,'model_attempt_ended',?3,?4)",
                rusqlite::params![
                    tid,
                    aid,
                    json!({"state": state}).to_string(),
                    ended.unwrap_or(1000)
                ],
            )
            .unwrap();
        }
        // Pre-record att-recorded by attemptId and att-legacy as pre-upgrade untagged row.
        record_attempt(
            &fixture.context,
            &place("group:200", 1, 0, 0),
            "route-rec",
            "rec-model",
            TURN,
            Some(&usage(json!({"prompt_tokens": 10, "completion_tokens": 2}))),
            Some("att-recorded"),
            None,
        );
        let legacy_row = row_for_attempt(
            &place("group:200", 2, 0, 0),
            "route-rec",
            "rec-model",
            TURN,
            Some(&usage(json!({"prompt_tokens": 15, "completion_tokens": 3}))),
            4000,
            None,
        );
        crate::ledger::append_record_for_runtime(&fixture.context, &legacy_row).unwrap();

        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 1, "only att-crashed added");
        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 0, "second startup adds nothing");
        let rows = fixture.rows();
        assert_eq!(rows.len(), 3);
        let crashed = rows.iter().find(|r| r["attemptId"] == "att-crashed").unwrap();
        assert_eq!(
            (crashed["key"].as_str(), crashed["route"].as_str()),
            (Some("group:200"), Some("route-rec"))
        );
        assert_eq!(crashed["b"]["cacheMiss"], 40);
        assert_eq!(crashed["b"]["output"], 8);

        // Compaction evicting older rows and reset keep watermark so old attempts stay omitted.
        let table = crate::pricing::PriceTable::default();
        assert!(crate::ledger::LedgerStorage::compact_for_runtime(&fixture.context, &table, 3, 1)
            .unwrap());
        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 0);
        crate::ledger::LedgerStorage::reset(&fixture.context).unwrap();
        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 0);
        assert_eq!(fixture.rows().len(), 0);
    }

    #[test]
    fn harness_usage_h06_reconciles_durable_receipts_without_a_saved_answer() {
        let fixture = Fixture::new("reconcile-receipts", json!({"model": "rec-model"}), 1);
        let store = crate::harness::store::Store::open(&fixture.context).unwrap();
        let conn = rusqlite::Connection::open(fixture.root.join("data/conversations.db")).unwrap();
        for (index, (turn, id, outcome, has_usage)) in [
            ("refused-turn", "refused-attempt", Some("refused"), true),
            ("cancelled-turn", "cancelled-attempt", Some("cancelled"), true),
            ("unknown-turn", "unknown-attempt", Some("unconfirmed"), false),
            ("withdrawn-turn", "withdrawn-attempt", None, false),
            ("native-turn", "native-attempt", None, false),
        ]
        .into_iter()
        .enumerate()
        {
            let conversation = format!("group:{index}");
            conn.execute(
                "INSERT INTO sessions(id,conversation,generation) VALUES(?1,?2,'g1')",
                rusqlite::params![id, conversation],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms)
                 VALUES(?1,?2,?3,'chat','running',1000)",
                rusqlite::params![turn, id, conversation],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO model_attempts(id,turn_id,model,endpoint,state,begun_ms)
                 VALUES(?1,?2,'rec-model','http://127.0.0.1:1','running',1000)",
                rusqlite::params![id, turn],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(session_id,turn_id,attempt_id,kind,payload,created_ms)
                 VALUES(?2,?1,?2,'model_attempt_started','{\"route\":\"route-rec\"}',1000)",
                rusqlite::params![turn, id],
            )
            .unwrap();
            if let Some(outcome) = outcome {
                let measured = has_usage.then(|| usage(json!({"prompt_tokens": 7, "completion_tokens": 3})));
                store.model_receipt(turn, id, outcome, measured.as_ref(), false).unwrap();
            }
            if id == "refused-attempt" {
                store.fail_attempt(turn).unwrap();
            }
            if matches!(id, "native-attempt" | "withdrawn-attempt") {
                conn.execute(
                    "INSERT INTO events(session_id,turn_id,attempt_id,kind,payload,created_ms)
                     VALUES(?2,?1,?2,'search_granted','null',1001)",
                    rusqlite::params![turn, id],
                )
                .unwrap();
            }
            if id == "withdrawn-attempt" {
                store.not_submitted(turn, id).unwrap();
            }
        }
        drop(conn);
        drop(store);

        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 4, "recover measured and unknown attempts");
        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 0, "reopen without repeating a charge");
        let rows = fixture.rows();
        assert_eq!(rows.len(), 4);
        for (row, id) in rows.iter().zip(["refused-attempt", "cancelled-attempt", "unknown-attempt", "native-attempt"]) {
            assert_eq!(row["route"], "route-rec");
            assert_eq!(row["attemptId"], id);
            if matches!(id, "unknown-attempt" | "native-attempt") {
                assert!(row["b"].is_null());
            } else {
                assert_eq!(row["b"]["cacheMiss"], 7);
                assert_eq!(row["b"]["output"], 3);
            }
        }
        let ledger = Ledger::load_all_for_runtime(&fixture.context).unwrap();
        let summary = ledger.request_summary(&fixture.context, &Default::default()).unwrap();
        assert_eq!(summary["hostedSearch"]["possibleCharge"], 1);
        crate::ledger::LedgerStorage::reset(&fixture.context).unwrap();
        assert_eq!(reconcile_startup(&fixture.context).unwrap(), 0, "reset keeps the cursor");
        assert!(fixture.rows().is_empty());
    }

    #[test]
    fn harness_usage_daily_tokens_aggregates_zone_day_including_decision_and_truncation() {
        let mut fixture = Fixture::new("daily-tokens", json!({"model": "m1"}), 1);
        fixture.cfg["time"] = json!({"zone": "Asia/Shanghai"});
        // 2026-12-06 10:00:00+08:00 = 2026-12-06 02:00:00Z
        let today_ms = "2026-12-06T02:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        // 2026-12-05 23:30:00+08:00 = 2026-12-05 15:30:00Z (yesterday in Shanghai, even if 15:30Z)
        let yesterday_ms = "2026-12-05T15:30:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();

        let r_yesterday = row(&place("group:1", 1, 0, 0), "a", "m1", TURN, Some(&usage(json!({"prompt_tokens": 500, "completion_tokens": 100}))), yesterday_ms);
        let r_turn = row(&place("group:1", 2, 0, 0), "a", "m1", TURN, Some(&usage(json!({"prompt_tokens": 80, "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 10}}))), today_ms);
        let r_turn_dup = row(&place("group:1", 2, 0, 0), "a", "m1", TURN, Some(&usage(json!({"prompt_tokens": 80, "completion_tokens": 20}))), today_ms + 1);
        let r_decision = row(&place("group:1", 3, 0, 0), "d", "m1", DECISION, Some(&usage(json!({"prompt_tokens": 30, "completion_tokens": 12}))), today_ms + 2);
        let r_null = row(&place("group:1", 4, 0, 0), "a", "m1", TURN, None, today_ms + 3);

        for rec in [&r_yesterday, &r_turn, &r_turn_dup, &r_decision, &r_null] {
            crate::ledger::append_record_for_runtime(&fixture.context, rec).unwrap();
        }
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, today_ms + 10), 142);

        // Incremental append adds to cached tail without re-reading earlier records.
        let r_more = row(&place("group:2", 5, 0, 0), "a", "m1", DIGEST, Some(&usage(json!({"prompt_tokens": 25, "completion_tokens": 5}))), today_ms + 20);
        crate::ledger::append_record_for_runtime(&fixture.context, &r_more).unwrap();
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, today_ms + 30), 172);

        // Ledger reset truncates file -> resets cache to 0.
        crate::ledger::LedgerStorage::reset(&fixture.context).unwrap();
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, today_ms + 40), 0);
    }

    #[test]
    fn harness_usage_daily_tokens_survive_20k_to_10k_compaction_recompaction_and_restart() {
        let mut fixture = Fixture::new("daily-compact-20k", json!({"model": "m1"}), 1);
        fixture.cfg["time"] = json!({"zone": "Asia/Shanghai"});
        fixture.cfg["socialV2"] = json!({"quotaBackoff": {"dailyTokensCap": 195_000}});

        // Yesterday in Asia/Shanghai: 2026-12-05 23:55:00+08:00 = 2026-12-05T15:55:00Z
        let yest_late_ms = "2026-12-05T15:55:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        // Today in Asia/Shanghai (yesterday in UTC!): 2026-12-06 00:05:00+08:00 = 2026-12-05T16:05:00Z
        let today_early_ms = "2026-12-05T16:05:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        // Today in Asia/Shanghai (00:30+08:00, and 22:15 on 2026-12-05 vs 22:20 on 2026-12-05 in Kathmandu +05:45!)
        // Wait: 2026-12-05T18:20:00Z = 2026-12-06 00:05:00+05:45 (Kathmandu Dec 6) and 2026-12-06 02:20+08:00 (Shanghai Dec 6).
        let today_ktm_ms = "2026-12-05T18:20:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let today_mid_ms = "2026-12-06T02:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();

        let make_line = |sid: &str, turn: i64, job: &str, t: i64, miss: i64, out: i64, aid: Option<&str>| {
            let mut v = json!({
                "k": "turn",
                "t": t,
                "sid": sid,
                "seq": 0,
                "turn": turn,
                "step": 0,
                "retry": 0,
                "key": "group:1",
                "model": "m1",
                "provider": ENGINE,
                "engine": ENGINE,
                "route": "r1",
                "job": job,
                "b": {"cacheMiss": miss, "cacheHit": 0, "cacheWrite": 0, "output": out, "reasoning": 0}
            });
            if let (Some(id), Some(obj)) = (aid, v.as_object_mut()) {
                obj.insert("attemptId".into(), json!(id));
            }
            format!("{v}\n")
        };

        let mut buf = String::with_capacity(4 * 1024 * 1024);
        let mut expected_yest_sh: u64 = 0;
        let mut expected_today_sh: u64 = 0;

        // 4,000 yesterday rows (each 10 tokens).
        for i in 0..4_000i64 {
            let sid = if i % 2 == 0 { "harness-p1/group:1" } else { "harness-p1/group:2" };
            buf.push_str(&make_line(sid, i + 1, TURN, yest_late_ms + (i % 60), 8, 2, None));
            expected_yest_sh += 10;
        }
        // 16,000 today rows across multiple timestamps and jobs (each 12 tokens), plus 1 duplicate & 1 null row.
        for i in 0..16_000i64 {
            let sid = if i % 3 == 0 { "harness-p1/group:1" } else { "harness-p1/group:2" };
            let t = if i < 2_000 {
                today_early_ms + (i % 100)
            } else if i < 4_000 {
                today_ktm_ms + (i % 100)
            } else {
                today_mid_ms + i
            };
            let job = if i % 5 == 0 { DECISION } else { TURN };
            buf.push_str(&make_line(sid, 10_000 + i, job, t, 9, 3, None));
            expected_today_sh += 12;
        }
        // Duplicate of turn 10_000 on harness-p1/group:1 (must not double count) and a b:null placeholder.
        buf.push_str(&make_line("harness-p1/group:1", 10_000, TURN, today_early_ms, 9, 3, None));
        let null_row = row(&place("group:1", 99_999, 0, 0), "r1", "m1", TURN, None, today_mid_ms);
        buf.push_str(&format!("{null_row}\n"));

        assert_eq!(expected_yest_sh, 40_000);
        assert_eq!(expected_today_sh, 192_000);

        let ledger_path = fixture.root.join("data/token-usage-rust.jsonl");
        std::fs::write(&ledger_path, &buf).unwrap();
        let initial_bytes = std::fs::metadata(&ledger_path).unwrap().len();

        // Before compaction: warm cache on today + check yesterday + check non-exceeded daily cap.
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &fixture.cfg, today_mid_ms),
            expected_today_sh
        );
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &fixture.cfg, yest_late_ms),
            expected_yest_sh
        );
        assert!(!crate::quota_backoff::is_daily_cap_exceeded(&fixture.context, &fixture.cfg, today_mid_ms).exceeded);

        let mut cfg_ktm = fixture.cfg.clone();
        cfg_ktm["time"] = json!({"zone": "Asia/Kathmandu"});
        let before_today_ktm = daily_tokens_for_day(&fixture.context, &cfg_ktm, today_mid_ms);
        // In Kathmandu (+05:45): yest_late (15:55Z = 21:40+05:45 Dec 5) and today_early (16:05Z = 21:50+05:45 Dec 5)
        // are both Dec 5; today_ktm (18:20Z = 00:05+05:45 Dec 6) + today_mid are Dec 6 (14,000 * 12 = 168,000).
        assert_eq!(before_today_ktm, 14_000 * 12);

        let mut cfg_ny = fixture.cfg.clone();
        cfg_ny["time"] = json!({"zone": "America/New_York"});
        let before_today_ny = daily_tokens_for_day(&fixture.context, &cfg_ny, today_mid_ms);

        // Compact 20k -> 10k (drops all 4k yesterday + 6k oldest same-day turns!).
        let table = crate::pricing::PriceTable::default();
        assert!(crate::ledger::LedgerStorage::compact_if_needed(&fixture.context, &table).unwrap());
        let compacted_raw = std::fs::read_to_string(&ledger_path).unwrap();
        let compacted_lines: Vec<&str> = compacted_raw.lines().collect();
        assert_eq!(compacted_lines.len(), 10_002, "2 evict rows + 10,000 kept turns");

        // After compaction (same process): today, yesterday, Kathmandu (+05:45), and New York stay exact.
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &fixture.cfg, today_mid_ms),
            expected_today_sh
        );
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &fixture.cfg, yest_late_ms),
            expected_yest_sh
        );
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &cfg_ktm, today_mid_ms),
            before_today_ktm
        );
        assert_eq!(
            daily_tokens_for_day(&fixture.context, &cfg_ny, today_mid_ms),
            before_today_ny
        );

        // Simulate process restart: clear cache, reopen RuntimeContext, run reconcile_startup.
        invalidate_daily_cache(&fixture.context);
        let reopened = RuntimeContext::from_root(&fixture.root).unwrap();
        assert_eq!(reconcile_startup(&reopened).unwrap(), 0);
        assert_eq!(
            daily_tokens_for_day(&reopened, &fixture.cfg, today_mid_ms),
            expected_today_sh
        );
        assert_eq!(
            daily_tokens_for_day(&reopened, &fixture.cfg, yest_late_ms),
            expected_yest_sh
        );

        // Append 12,000 more same-day turns under a new process sid so file exceeds initial_bytes
        // and triggers a second 20k -> 10k compaction; daily sum must exceed cap and stay exact.
        let mut append_buf = String::with_capacity(2 * 1024 * 1024);
        for i in 0..12_000i64 {
            append_buf.push_str(&make_line(
                "harness-p2/group:1",
                50_000 + i,
                TURN,
                today_mid_ms + 20_000 + i,
                8,
                2,
                None,
            ));
        }
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&ledger_path).unwrap();
            f.write_all(append_buf.as_bytes()).unwrap();
        }
        assert!(std::fs::metadata(&ledger_path).unwrap().len() > initial_bytes);

        let expected_after_append = expected_today_sh + 120_000;
        assert_eq!(
            daily_tokens_for_day(&reopened, &fixture.cfg, today_mid_ms + 40_000),
            expected_after_append
        );
        assert!(
            crate::quota_backoff::is_daily_cap_exceeded(&reopened, &fixture.cfg, today_mid_ms + 40_000)
                .exceeded
        );

        // Second compaction + simulated restart.
        assert!(crate::ledger::LedgerStorage::compact_if_needed(&reopened, &table).unwrap());
        let compacted_raw_2 = std::fs::read_to_string(&ledger_path).unwrap();
        assert!(compacted_raw_2.lines().count() <= 10_003);
        assert_eq!(
            daily_tokens_for_day(&reopened, &fixture.cfg, today_mid_ms + 40_000),
            expected_after_append
        );
        invalidate_daily_cache(&reopened);
        let reopened_2 = RuntimeContext::from_root(&fixture.root).unwrap();
        assert_eq!(
            daily_tokens_for_day(&reopened_2, &fixture.cfg, today_mid_ms + 40_000),
            expected_after_append
        );
        assert_eq!(
            daily_tokens_for_day(&reopened_2, &fixture.cfg, yest_late_ms),
            expected_yest_sh
        );
    }

    #[test]
    fn harness_usage_daily_tokens_handles_preexisting_evict_and_base_without_double_counting() {
        let mut fixture = Fixture::new("daily-preexisting-formats", json!({"model": "m1"}), 1);
        fixture.cfg["time"] = json!({"zone": "Asia/Shanghai"});
        let today_ms = "2026-12-06T02:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let yesterday_ms = "2026-12-05T15:30:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();

        // 1. Preexisting evict (no "slots") today: 150 tokens (included).
        // 2. Preexisting evict yesterday: 900 tokens (excluded).
        // 3. Slot-aware evict with empty "slots": [] and b: 777 (0 tokens; must NOT fall back to b).
        // 4. Duplicate evict for s-legacy with higher dropped=2 (200 tokens replaces 150).
        // 5. Base-covered evict (maxSeq 5 <= base.seq 10) + covered turn (seq 8 <= 10) + live turn (seq 11 > 10),
        //    with "base" appearing AFTER "evict" and covered "turn" just like compact_plan output!
        let rows = [
            json!({
                "k": "evict", "t": today_ms, "sid": "s-legacy",
                "b": {"cacheMiss": 100, "output": 50},
                "dropped": 1, "maxSeq": 1
            }),
            json!({
                "k": "evict", "t": yesterday_ms, "sid": "s-yest",
                "b": {"cacheMiss": 800, "output": 100},
                "dropped": 1, "maxSeq": 1
            }),
            json!({
                "k": "evict", "t": today_ms, "sid": "s-pruned",
                "b": {"cacheMiss": 700, "output": 77},
                "dropped": 1, "maxSeq": 1, "slots": []
            }),
            json!({
                "k": "evict", "t": today_ms + 1, "sid": "s-legacy",
                "b": {"cacheMiss": 140, "output": 60},
                "dropped": 2, "maxSeq": 2
            }),
            // Lower dropped replay must be ignored.
            json!({
                "k": "evict", "t": today_ms + 2, "sid": "s-legacy",
                "b": {"cacheMiss": 999, "output": 999},
                "dropped": 2, "maxSeq": 2
            }),
            json!({
                "k": "evict", "t": today_ms, "sid": "s-base",
                "b": {"cacheMiss": 300, "output": 20},
                "dropped": 1, "maxSeq": 5
            }),
            json!({
                "k": "turn", "t": today_ms + 10, "sid": "s-base",
                "seq": 8, "turn": 1, "step": 0, "retry": 0,
                "b": {"cacheMiss": 40, "output": 5}
            }),
            json!({
                "k": "base", "t": today_ms + 20, "sid": "s-base",
                "seq": 10, "b": {"cacheMiss": 500, "output": 100}
            }),
            json!({
                "k": "turn", "t": today_ms + 30, "sid": "s-base",
                "seq": 11, "turn": 2, "step": 0, "retry": 0,
                "b": {"cacheMiss": 25, "output": 5}
            }),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(fixture.root.join("data/token-usage-rust.jsonl"), text).unwrap();

        // Expected today: s-legacy (200) + s-base base (600) + s-base live turn seq 11 (30) = 830.
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, today_ms + 50), 830);
        // Expected yesterday: s-yest (900).
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, yesterday_ms), 900);

        // Compacting preserves preexisting evict + base + live turn without double counting.
        let table = crate::pricing::PriceTable::default();
        assert!(crate::ledger::LedgerStorage::compact_for_runtime(&fixture.context, &table, 5, 1).unwrap());
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, today_ms + 50), 830);
        assert_eq!(daily_tokens_for_day(&fixture.context, &fixture.cfg, yesterday_ms), 900);

        // Simulated restart reads migrated file cleanly.
        invalidate_daily_cache(&fixture.context);
        let reopened = RuntimeContext::from_root(&fixture.root).unwrap();
        assert_eq!(daily_tokens_for_day(&reopened, &fixture.cfg, today_ms + 50), 830);
        assert_eq!(daily_tokens_for_day(&reopened, &fixture.cfg, yesterday_ms), 900);
    }

    #[cfg(windows)]
    const SHARING_VIOLATION: i32 = windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32;

    #[cfg(windows)]
    fn exclusive_ledger(path: &std::path::Path, mut on_contention: impl FnMut()) -> std::io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            let error = match std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path) {
                Ok(file) => return Ok(file),
                Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => error,
                Err(error) => return Err(error),
            };
            on_contention();
            std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())));
            if Instant::now() >= deadline {
                return Err(error);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_usage_ledger_guard_reports_persistent_and_unrelated_errors() {
        let fixture = Fixture::new("ledger-guard", json!({}), 1);
        let path = fixture.root.join("data/guard");
        let missing = exclusive_ledger(&path, || panic!("retried missing file")).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
        std::fs::write(&path, b"").unwrap();
        let _reader = std::fs::File::open(&path).unwrap();
        let mut attempts = 0;
        let error = exclusive_ledger(&path, || attempts += 1).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(SHARING_VIOLATION));
        assert!(attempts > 0, "expected a retry before reporting persistent contention");
    }

    #[test]
    fn unreadable_usage_ledger_returns_err_while_missing_or_empty_returns_ok_zero() {
        let fixture = Fixture::new("unreadable", json!({}), 1);
        let now_ms = 1_765_000_000_000i64;
        assert_eq!(
            daily_tokens_for_day_checked(&fixture.context, &fixture.cfg, now_ms),
            Ok(0),
            "absent ledger must report Ok(0)"
        );
        let ledger_path = fixture.root.join("data/token-usage-rust.jsonl");
        std::fs::write(&ledger_path, b"").unwrap();
        assert_eq!(
            daily_tokens_for_day_checked(&fixture.context, &fixture.cfg, now_ms),
            Ok(0),
            "empty ledger file must report Ok(0)"
        );

        let capped_cfg = json!({
            "socialV2": { "quotaBackoff": { "dailyTokensCap": 500 } }
        });
        let row = json!({
            "k": "turn", "t": now_ms + 10, "sid": "s-warm",
            "seq": 1, "turn": 1, "step": 0, "retry": 0,
            "b": {"cacheMiss": 40, "output": 5}
        });
        std::fs::write(&ledger_path, format!("{row}\n")).unwrap();
        assert_eq!(
            daily_tokens_for_day_checked(&fixture.context, &capped_cfg, now_ms + 50),
            Ok(45),
            "valid non-empty ledger must warm the daily cache"
        );
        let meta_before = std::fs::symlink_metadata(&ledger_path).unwrap();

        #[cfg(windows)]
        {
            let mut reader = Some(std::fs::File::open(&ledger_path).unwrap());
            let exclusive = exclusive_ledger(&ledger_path, || drop(reader.take())).unwrap();
            assert!(reader.is_none(), "shared reader must block the first exclusive open");
            assert_eq!(
                std::fs::File::open(&ledger_path).unwrap_err().raw_os_error(),
                Some(SHARING_VIOLATION),
            );
            let meta_while_locked = std::fs::symlink_metadata(&ledger_path).unwrap();
            assert_eq!(meta_while_locked.len(), meta_before.len());
            assert_eq!(meta_while_locked.modified().ok(), meta_before.modified().ok());
            assert!(
                daily_tokens_for_day_checked(&fixture.context, &capped_cfg, now_ms + 50).is_err(),
                "warmed daily cache must not hide an unreadable ledger file"
            );
            assert!(
                crate::quota_backoff::is_daily_cap_exceeded(&fixture.context, &capped_cfg, now_ms + 50)
                    .exceeded,
                "warmed cache must fail closed under daily cap when ledger open fails"
            );
            drop(exclusive);
            assert_eq!(
                daily_tokens_for_day_checked(&fixture.context, &capped_cfg, now_ms + 50),
                Ok(45)
            );
            assert!(
                !crate::quota_backoff::is_daily_cap_exceeded(&fixture.context, &capped_cfg, now_ms + 50)
                    .exceeded
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ledger_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let meta_while_chmod = std::fs::symlink_metadata(&ledger_path).unwrap();
            assert_eq!(meta_while_chmod.len(), meta_before.len());
            if std::fs::File::open(&ledger_path).is_err() {
                assert!(
                    daily_tokens_for_day_checked(&fixture.context, &capped_cfg, now_ms + 50)
                        .is_err(),
                    "warmed daily cache must not hide a chmod 000 ledger file"
                );
                assert!(
                    crate::quota_backoff::is_daily_cap_exceeded(
                        &fixture.context,
                        &capped_cfg,
                        now_ms + 50
                    )
                    .exceeded
                );
            }
            std::fs::set_permissions(&ledger_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(
                daily_tokens_for_day_checked(&fixture.context, &capped_cfg, now_ms + 50),
                Ok(45)
            );
        }

        std::fs::remove_file(&ledger_path).unwrap();
        std::fs::create_dir_all(&ledger_path).unwrap();
        let err = daily_tokens_for_day_checked(&fixture.context, &fixture.cfg, now_ms)
            .expect_err("unreadable directory ledger must return Err rather than 0");
        assert!(
            err.contains("unavailable")
                || err.contains("not a regular file")
                || err.contains("directory")
                || err.contains("unreadable")
                || err.contains("open"),
            "unexpected error: {err}"
        );
    }
}
