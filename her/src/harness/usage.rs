//! Usage facts (#173): one token-ledger sample (`ledger.rs`, the selected runtime's `data/token-usage-rust.jsonl`) for
//! each model request through the route module that returned a response end. Harness turns record each attempt with
//! its route and its place in the turn (`harness.rs`, `ChainState::record_usage`); one-shot jobs record each request
//! (`harness/one_shot.rs`: the digest and slang learning). The console's token views read these samples with every other sample and price
//! them by model at read time; `/api/usage/attribution` leaves them out of its comparison with DSH's own total, which
//! never saw these requests (`Ledger::dsh_comparable_samples`).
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
/// The `job` of the slang learner's samples.
pub(crate) const SLANG: &str = "slang";
/// The `job` of the persona suggestion checker's samples.
pub(crate) const PERSONA_CHECKER: &str = "persona_checker";
/// The `job` of offline playbook evaluation samples.
pub(crate) const PLAYBOOK_OFFLINE: &str = "playbook_offline";
/// The `job` of decision-route samples (`harness::decision`).
#[allow(dead_code)]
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

/// A response's reported usage as ledger buckets (`pricing::normalize_usage` reads them back): cache hits are the
/// prompt's cached tokens, cache writes its cache-creation tokens, misses the rest of the prompt (never below zero),
/// output the completion tokens (reasoning included) and reasoning the completion's reasoning tokens (shown, never
/// priced). A count that is absent, zero or negative counts as zero. `None` when the response reported neither prompt
/// nor completion tokens.
pub(crate) fn buckets(usage: &Usage) -> Option<Value> {
    let positive = |count: Option<i32>| count.filter(|count| *count > 0).map(i64::from);
    let prompt = positive(usage.prompt_tokens);
    let output = positive(usage.completion_tokens);
    if prompt.is_none() && output.is_none() {
        return None;
    }
    let details = usage.prompt_tokens_details.as_ref();
    let hit = positive(details.and_then(|details| details.cached_tokens)).unwrap_or(0);
    let write = positive(details.and_then(|details| details.cache_creation_tokens)).unwrap_or(0);
    let miss = (prompt.unwrap_or(0) - hit - write).max(0);
    let reasoning = positive(
        usage
            .completion_tokens_details
            .as_ref()
            .and_then(|details| details.reasoning_tokens),
    )
    .unwrap_or(0);
    Some(json!({
        "cacheMiss": miss,
        "cacheHit": hit,
        "cacheWrite": write,
        "output": output.unwrap_or(0),
        "reasoning": reasoning,
    }))
}

/// The ledger record of one request on route `route` (model `model`) of job `job`, at `at` ms.
/// Its `seq` is 0, so the ledger keeps the first record of a place and ignores a repeat
/// (`Ledger::apply`). A response without reported prompt or completion tokens is recorded as
/// evidence without billing (`b: null`). When `attempt_id` is `Some`, `"attemptId"` links the
/// row to `conversations.db`'s `model_attempts.id` for startup crash reconciliation.
pub(crate) fn row_for_attempt(
    place: &Place,
    route: &str,
    model: &str,
    job: &str,
    usage: Option<&Usage>,
    at: i64,
    attempt_id: Option<&str>,
) -> Value {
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
        "b": usage.and_then(buckets).unwrap_or(Value::Null),
    });
    if let (Some(id), Some(obj)) = (attempt_id, record.as_object_mut()) {
        obj.insert("attemptId".into(), json!(id));
    }
    record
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
) {
    let safe_route = redact_field(context, route);
    let safe_model = redact_field(context, model);
    let row = row_for_attempt(
        place,
        &safe_route,
        &safe_model,
        job,
        usage,
        crate::parity_clock::now_ms(),
        attempt_id,
    );
    if let Err(error) = crate::ledger::append_record_for_runtime(context, &row) {
        let trigger = if job == DIGEST { Trigger::Digest } else { Trigger::Turn };
        crate::recovery_log::record(
            context,
            trigger,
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

/// Reconcile completed model attempts from `conversations.db` into `token-usage-rust.jsonl`
/// at startup so usage from a response that ended just before a crash is captured once without
/// double-counting already-recorded facts (even across ledger compaction or reset).
pub(crate) fn reconcile_startup(context: &RuntimeContext) -> Result<usize, String> {
    let after_seq = crate::ledger::LedgerStorage::read_reconcile_seq(context)?;
    let completed = super::store::completed_attempts_after(context, after_seq)?;
    if completed.is_empty() {
        return Ok(0);
    }
    let existing = crate::ledger::Ledger::load_all_for_runtime(context)?;
    let candidates: Vec<crate::ledger::ReconcileCandidate> = completed
        .iter()
        .map(|attempt| crate::ledger::ReconcileCandidate {
            attempt_id: attempt.attempt_id.clone(),
            key: attempt.conversation.clone(),
            model: redact_field(context, &attempt.model),
            ended_ms: attempt.ended_ms,
            buckets: attempt
                .usage
                .as_ref()
                .and_then(buckets)
                .as_ref()
                .map(|u| crate::pricing::normalize_usage(Some(u))),
        })
        .collect();
    let missing = crate::ledger::plan_harness_reconciliation(&existing, &candidates);
    for idx in &missing {
        let attempt = &completed[*idx];
        let safe_route = redact_field(context, &attempt.route);
        let safe_model = redact_field(context, &attempt.model);
        let place = Place {
            key: attempt.conversation.clone(),
            turn: next_number(),
            step: 0,
            retry: 0,
        };
        let row = row_for_attempt(
            &place,
            &safe_route,
            &safe_model,
            TURN,
            attempt.usage.as_ref(),
            attempt.ended_ms,
            Some(&attempt.attempt_id),
        );
        crate::ledger::append_record_for_runtime(context, &row)?;
    }
    if let Some(max_seq) = completed.iter().map(|c| c.seq).max() {
        crate::ledger::LedgerStorage::advance_reconcile_seq(context, max_seq)?;
    }
    Ok(missing.len())
}

const MAX_DAILY_CACHE_RUNTIMES: usize = 16;

struct DailyUsageCacheEntry {
    zone: String,
    day: jiff::civil::Date,
    offset: u64,
    file_len: u64,
    modified: Option<SystemTime>,
    seen: HashMap<(String, i64, i64, i64), (i64, u64)>,
    total_tokens: u64,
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

fn ingest_daily_line(
    line: &str,
    zone: &jiff::tz::TimeZone,
    day: jiff::civil::Date,
    seen: &mut HashMap<(String, i64, i64, i64), (i64, u64)>,
    total_tokens: &mut u64,
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    if record.get("k").and_then(Value::as_str) != Some("turn") {
        return;
    }
    let Some(t) = record.get("t").and_then(Value::as_i64) else {
        return;
    };
    if crate::local_time::at(t, zone).date() != day {
        return;
    }
    let Some(sid) = record
        .get("sid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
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
    let tokens = crate::pricing::normalize_usage(record.get("b"))
        .total()
        .round()
        .max(0.0) as u64;
    let key = (sid.to_string(), turn, step, retry);
    match seen.get_mut(&key) {
        Some((prev_seq, prev_tokens)) => {
            if seq > *prev_seq {
                *total_tokens = total_tokens
                    .saturating_sub(*prev_tokens)
                    .saturating_add(tokens);
                *prev_seq = seq;
                *prev_tokens = tokens;
            }
        }
        None => {
            *total_tokens = total_tokens.saturating_add(tokens);
            seen.insert(key, (seq, tokens));
        }
    }
}

/// Aggregates total tokens (`cacheMiss + cacheHit + cacheWrite + output`) from
/// `data/token-usage-rust.jsonl` for the active `time.zone` calendar day containing `now_ms`,
/// including `job: "decision"` and deduplicating repeated `(sid, turn, step, retry)` places.
pub(crate) fn daily_tokens_for_day(context: &RuntimeContext, cfg: &Value, now_ms: i64) -> u64 {
    let zone = crate::local_time::configured_zone(cfg);
    let zone_name = crate::local_time::stable_zone_name(&zone);
    let day = crate::local_time::at(now_ms, &zone).date();

    let Ok(rust_path) = context.resolve_path(
        crate::runtime::RuntimeArea::Data,
        "token-usage-rust.jsonl",
        crate::runtime::PathIntent::ReadFile,
    ) else {
        return 0;
    };
    let path = match std::fs::metadata(&rust_path) {
        Ok(meta) if meta.len() > 0 => rust_path,
        _ => match context.resolve_path(
            crate::runtime::RuntimeArea::Data,
            "token-usage-rust.jsonl.compact",
            crate::runtime::PathIntent::ReadFile,
        ) {
            Ok(sidecar) if std::fs::metadata(&sidecar).is_ok_and(|m| m.len() > 0) => sidecar,
            _ => {
                let mut cache = daily_usage_cache()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                cache.entries.remove(&rust_path);
                return 0;
            }
        },
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return 0;
    };
    let file_len = meta.len();
    let modified = meta.modified().ok();

    let (start_offset, mut seen, mut total_tokens) = {
        let mut cache = daily_usage_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.entries.get(&path) {
            if entry.zone == zone_name && entry.day == day {
                if entry.file_len == file_len && entry.modified == modified {
                    let out = entry.total_tokens;
                    cache.touch(&path);
                    return out;
                }
                if file_len > entry.file_len && entry.offset <= file_len {
                    (entry.offset, entry.seen.clone(), entry.total_tokens)
                } else {
                    (0, HashMap::new(), 0)
                }
            } else {
                (0, HashMap::new(), 0)
            }
        } else {
            (0, HashMap::new(), 0)
        }
    };

    let Ok(mut file) = std::fs::File::open(&path) else {
        return 0;
    };
    if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
        return 0;
    }
    let mut reader = BufReader::new(file);
    let mut current_offset = start_offset;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let Ok(read_bytes) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read_bytes == 0 {
            break;
        }
        let has_newline = buf.ends_with(b"\n");
        if let Ok(line) = std::str::from_utf8(&buf) {
            ingest_daily_line(line, &zone, day, &mut seen, &mut total_tokens);
        }
        if has_newline {
            current_offset = current_offset.saturating_add(read_bytes as u64);
        } else {
            break;
        }
    }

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
            seen,
            total_tokens,
        },
    );
    cache.touch(&path);
    total_tokens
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
    record_attempt(context, place, route, model, job, usage, None);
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
                .map(|line| serde_json::from_str(line).unwrap())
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
        assert_eq!(buckets(&over).unwrap()["cacheMiss"], 0, "more cached than prompt tokens never makes a negative miss");
        let output_only = usage(json!({"completion_tokens": 7}));
        assert_eq!(
            buckets(&output_only),
            Some(json!({"cacheMiss": 0, "cacheHit": 0, "cacheWrite": 0, "output": 7, "reasoning": 0}))
        );
        let negative = usage(json!({"prompt_tokens": -5, "completion_tokens": 4}));
        assert_eq!(buckets(&negative).unwrap()["cacheMiss"], 0, "a negative count counts as zero");
        assert_eq!(buckets(&usage(json!({"total_tokens": 15}))), None, "a total alone is no bucket");
        assert_eq!(buckets(&usage(json!({"prompt_tokens": 0, "completion_tokens": 0}))), None);
        assert_eq!(buckets(&Usage::default()), None);
        let huge = usage(json!({"prompt_tokens": i32::MAX, "completion_tokens": i32::MAX}));
        assert_eq!(buckets(&huge).unwrap()["output"], i64::from(i32::MAX), "the largest count stays exact");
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
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let deadline = tokio::time::Instant::now()
            + crate::harness::handover::SUMMARY_RESERVE
            + std::time::Duration::from_secs(10);
        let res = rt
            .block_on(crate::harness::handover::summarise_text_for(
                &fixture.context,
                &fixture.cfg,
                "group:101",
                SUMMARY,
                "transcript",
                &mut rx,
                deadline,
            ))
            .ok()
            .expect("summary call should not fail or cancel");
        assert_eq!(res, Ok("简短摘要".to_string()));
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
}
