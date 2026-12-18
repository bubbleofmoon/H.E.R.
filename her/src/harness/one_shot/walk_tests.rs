//! #238: the digest's route walk (`RouteWalk`) on a scripted loopback relay; no real model service is contacted.
use super::*;
use crate::harness::{route_health, usage};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Instant;

/// The harness credential of every fixture; one test puts it into a route id and a model.
const SECRET: &str = "synthetic-model-key-238";

/// What a scripted reply sends: a completion with `content` (`Answer`), a content-filter stop (`Refusal`) or an HTTP
/// failure with extra header lines, each ending in CRLF (`Status`).
#[derive(Clone)]
enum Kind {
    Answer(&'static str),
    AnswerWithHeaders(&'static str, &'static str),
    Refusal,
    Status(u16, &'static str),
}

/// One scripted reply, sent after `delay`.
#[derive(Clone)]
struct Reply {
    delay: Duration,
    kind: Kind,
}

fn at_once(kind: Kind) -> Reply {
    Reply { delay: Duration::ZERO, kind }
}

fn after(millis: u64, kind: Kind) -> Reply {
    Reply { delay: Duration::from_millis(millis), kind }
}

type Queues = Mutex<HashMap<String, VecDeque<Reply>>>;

/// A relay on a loopback port. Each request is answered on its own thread by the next reply scripted for the model it
/// asks (an unscripted request gets a 500), and the models asked are kept in arrival order. It accepts for 20 s.
struct Relay {
    port: u16,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Relay {
    fn start(script: Vec<(&str, Reply)>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut queues: HashMap<String, VecDeque<Reply>> = HashMap::new();
        for (model, reply) in script {
            queues.entry(model.to_string()).or_default().push_back(reply);
        }
        let queues = Arc::new(Mutex::new(queues));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(20);
            while Instant::now() < end {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (queues, log) = (queues.clone(), log.clone());
                        std::thread::spawn(move || answer(stream, &queues, &log));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
        });
        Self { port, asked }
    }

    /// The models asked so far, in arrival order.
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

/// Reads one request, notes the model it asks and writes the reply scripted for that model.
fn answer(mut stream: std::net::TcpStream, queues: &Queues, log: &Mutex<Vec<String>>) {
    // An accepted socket may inherit the listener's non-blocking mode: restore blocking before the read timeout.
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let body = loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&chunk[..n]);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
            .unwrap_or(0);
        if bytes.len() >= end + 4 + length {
            break serde_json::from_slice::<Value>(&bytes[end + 4..end + 4 + length]).unwrap_or(Value::Null);
        }
    };
    let model = body["model"].as_str().unwrap_or("").to_string();
    let reply = queues
        .lock()
        .unwrap()
        .get_mut(&model)
        .and_then(VecDeque::pop_front)
        .unwrap_or(at_once(Kind::Status(500, "")));
    log.lock().unwrap().push(model);
    std::thread::sleep(reply.delay);
    let completion = |content: &str, finish: &str| {
        json!({"id": "fixture-238", "object": "chat.completion", "created": 1, "model": "fixture",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": finish}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}})
        .to_string()
    };
    let (status, headers, text) = match reply.kind {
        Kind::Answer(content) => (200, "", completion(content, "stop")),
        Kind::AnswerWithHeaders(content, headers) => (200, headers, completion(content, "stop")),
        Kind::Refusal => (200, "", completion("", "content_filter")),
        Kind::Status(code, headers) => {
            (code, headers, json!({"error": {"message": "fixture failure", "type": "fixture"}}).to_string())
        }
    };
    // The walk may have given up on this request already (its timeout): a failed write is fine.
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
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
    /// A selected runtime whose model relay is `relay`, with the members of `extra` in its configuration.
    fn new(tag: &str, relay: &Relay, extra: Value) -> Self {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-238-{tag}-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let mut cfg = json!({"consoleToken": "synthetic-console-token-238"});
        cfg.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), SECRET).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        let dependencies = json!({"dsh": "http://127.0.0.1:1", "model": format!("http://127.0.0.1:{}", relay.port),
            "onebot": "http://127.0.0.1:1"});
        std::fs::write(root.join("dependencies.json"), dependencies.to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        Self { root, context, cfg }
    }

    /// The digest's walk over the configured chain, bounded by `timeout`, with retries waiting a millisecond.
    fn walk(&self, timeout: Duration) -> RouteWalk {
        let walk = Walk { routes: routes::chain(&self.cfg).unwrap(), chain: true };
        RouteWalk::new(&self.context, Job::Digest, usage::DIGEST_KEY, walk, timeout, 64)
            .unwrap()
            .with_unit(Duration::from_millis(1))
    }

    /// Each usage fact as (route, retry, turn), in ledger order.
    fn usage(&self) -> Vec<(String, i64, i64)> {
        std::fs::read_to_string(self.root.join("data/token-usage-rust.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["k"] == "turn")
            .map(|row| {
                let route = row["route"].as_str().unwrap_or("").to_string();
                (route, row["retry"].as_i64().unwrap_or(-1), row["turn"].as_i64().unwrap_or(-1))
            })
            .collect()
    }

    /// Each route of the configured chain as `<id>=<state>` (`route_health::report`).
    fn health(&self) -> Vec<String> {
        let report = route_health::report(&self.context, &self.cfg).unwrap();
        report["routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|route| format!("{}={}", route["id"].as_str().unwrap(), route["state"].as_str().unwrap()))
            .collect()
    }

    /// The reasons of the run-record entries named `event`.
    fn records(&self, event: &str) -> Vec<String> {
        crate::recovery_log::page(&self.context, &crate::run_record::Query::default())
            .unwrap()
            .records
            .into_iter()
            .filter(|record| record.event == event)
            .map(|record| record.reason)
            .collect()
    }
}

/// A configuration whose chain is one route per id, each asking `model-<id>`.
fn chain_of(ids: &[&str]) -> Value {
    let routes: Vec<Value> = ids.iter().map(|id| json!({"id": id, "model": format!("model-{id}")})).collect();
    json!({"harness": {"routes": routes}})
}

/// (route, retry) of each usage fact.
fn places(usage: &[(String, i64, i64)]) -> Vec<(&str, i64)> {
    usage.iter().map(|(route, retry, _)| (route.as_str(), *retry)).collect()
}

#[test]
fn digest_walk_moves_to_the_next_route_after_an_explicit_error() {
    let relay = Relay::start(vec![("model-a", at_once(Kind::Status(500, ""))), ("model-b", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("explicit", &relay, chain_of(&["a", "b"]));
    let model = digest_model(&fixture.context, &fixture.cfg).unwrap();
    assert_eq!(model.complete("system", "input"), Ok("[]".to_string()), "the digest's model port walks the chain");
    assert_eq!(relay.asked(), ["model-a", "model-b"], "the next route after a 500, and nothing after the answer");
    assert_eq!(places(&fixture.usage()), [("a", 0), ("b", 1)], "the 500 and the answer are separate submissions");
    assert_eq!(fixture.health(), ["a=failed", "b=ok"]);
    let failovers = fixture.records("failover-step");
    assert!(
        failovers.len() == 1 && failovers[0].contains("internal:digest: route a (backend)") && failovers[0].contains("next route b"),
        "{failovers:?}"
    );
}

#[test]
fn digest_walk_a_refusal_moves_on_and_each_response_end_is_a_usage_fact() {
    let relay = Relay::start(vec![("model-a", at_once(Kind::Refusal)), ("model-b", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("refusal", &relay, chain_of(&["a", "b"]));
    assert_eq!(fixture.walk(Duration::from_secs(10)).complete("system", "input"), Ok("[]".to_string()));
    assert_eq!(relay.asked(), ["model-a", "model-b"]);
    let usage = fixture.usage();
    assert_eq!(places(&usage), [("a", 0), ("b", 1)], "each response end is a usage fact on its route with its retry count");
    assert_eq!(usage[0].2, usage[1].2, "one turn number per walk");
    assert_eq!(fixture.health(), ["a=unknown", "b=ok"], "a refusal is no route failure");
}

#[test]
fn digest_walk_a_first_429_waits_its_hint_on_the_same_route_and_a_repeat_429_moves_on() {
    let limited = || at_once(Kind::Status(429, "retry-after-ms: 1\r\n"));
    let relay = Relay::start(vec![("model-a", limited()), ("model-a", limited()), ("model-b", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("rate-limit", &relay, chain_of(&["a", "b"]));
    assert_eq!(fixture.walk(Duration::from_secs(10)).complete("system", "input"), Ok("[]".to_string()));
    assert_eq!(relay.asked(), ["model-a", "model-a", "model-b"], "a first 429 is retried on the same route, a repeat moves on");
    let retries = fixture.records("route-retry");
    assert!(retries.len() == 1 && retries[0].contains("route a (quota)") && retries[0].contains("after 1 ms"), "{retries:?}");
    assert_eq!(fixture.health(), ["a=failed", "b=ok"]);
}

#[test]
fn digest_walk_empty_answers_retry_three_times_on_the_same_route_then_move_on() {
    let empty = || at_once(Kind::Answer(""));
    let relay = Relay::start(vec![
        ("model-a", empty()),
        ("model-a", empty()),
        ("model-a", empty()),
        ("model-a", empty()),
        ("model-b", at_once(Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("empty", &relay, chain_of(&["a", "b"]));
    assert_eq!(fixture.walk(Duration::from_secs(10)).complete("system", "input"), Ok("[]".to_string()));
    assert_eq!(
        relay.asked(),
        ["model-a", "model-a", "model-a", "model-a", "model-b"],
        "three retries of an empty answer, then the next route"
    );
    assert_eq!(fixture.usage().iter().map(|(_, retry, _)| *retry).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    assert_eq!(fixture.health(), ["a=failed", "b=ok"]);
    // With no route left, the empty answers end the walk with their class.
    let relay = Relay::start(vec![("model-a", empty()), ("model-a", empty()), ("model-a", empty()), ("model-a", empty())]);
    let fixture = Fixture::new("empty-last", &relay, chain_of(&["a"]));
    assert_eq!(fixture.walk(Duration::from_secs(10)).complete("system", "input"), Err(ModelError("empty-response")));
    assert_eq!(relay.asked().len(), 4);
}

#[test]
fn digest_walk_stays_within_the_digest_timeout() {
    // Observe the actual request budgets. Recording the first failure also consumes the walk's time.
    let relay = Relay::start(vec![
        ("model-a", at_once(Kind::Status(500, ""))),
        ("model-b", after(5000, Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("timeout", &relay, chain_of(&["a", "b"]));
    let limit = Duration::from_secs(1);
    let begun = Instant::now();
    let timeouts = routes::ONE_SHOT_TIMEOUTS.sync_scope(Default::default(), || {
        assert_eq!(
            fixture.walk(limit).complete("system", "input"),
            Err(ModelError("timeout"))
        );
        routes::ONE_SHOT_TIMEOUTS.with(std::cell::RefCell::take)
    });
    let took = begun.elapsed();
    assert!(took < Duration::from_millis(2500), "the walk took {took:?}, past its 2500 ms wall bound");
    assert_eq!(relay.asked(), ["model-a", "model-b"]);
    assert!(
        matches!(timeouts.as_slice(), [(0, a), (1, b)] if !b.is_zero() && b < a && *a <= limit),
        "the second route must use only the remaining walk budget: {timeouts:?}"
    );
    // The second request had only the time left: the walk's bound cut it, which is no route failure.
    assert_eq!(fixture.health(), ["a=failed", "b=unknown"]);
    // A route that never answers spends the whole bound: no later route is asked.
    let relay = Relay::start(vec![("model-a", after(5000, Kind::Answer("[]"))), ("model-b", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("timeout-first", &relay, chain_of(&["a", "b"]));
    assert_eq!(fixture.walk(Duration::from_millis(500)).complete("system", "input"), Err(ModelError("timeout")));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(relay.asked(), ["model-a"], "nothing is sent once the bound has passed");
    // The first request had the full bound: a route that hangs past its own timeout is a route failure.
    assert_eq!(fixture.health(), ["a=failed", "b=unknown"], "a first request that times out is a route failure");
}

#[test]
fn digest_walk_an_abandoned_walk_writes_no_failover_step() {
    // Route a answers an error 300 ms late; the caller abandons the walk 100 ms in, while that request is in flight.
    let relay = Relay::start(vec![("model-a", after(300, Kind::Status(500, ""))), ("model-b", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("abandoned-failover", &relay, chain_of(&["a", "b"]));
    let walk = fixture.walk(Duration::from_secs(10));
    let abandoned = Arc::new(AtomicBool::new(false));
    let setter = abandoned.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        setter.store(true, Ordering::SeqCst);
    });
    assert_eq!(walk.complete_within("system", "input", Duration::from_secs(10), &abandoned), Err(ModelError("cancelled")));
    assert_eq!(relay.asked(), ["model-a"], "an abandoned walk asks no next route");
    assert!(fixture.records("failover-step").is_empty(), "no failover step names a route that is never asked");
}

#[test]
fn digest_walk_a_request_cut_by_the_walk_bound_is_no_route_health() {
    // The bound (400 ms) is less than the route's own timeout (1 s): the request it cuts is no route failure.
    let relay = Relay::start(vec![("model-a", after(5000, Kind::Answer("[]")))]);
    let fixture = Fixture::new("cut", &relay, chain_of(&["a"]));
    let abandoned = Arc::new(AtomicBool::new(false));
    let walk = fixture.walk(Duration::from_secs(1));
    assert_eq!(
        walk.complete_within("system", "input", Duration::from_millis(400), &abandoned),
        Err(ModelError("timeout"))
    );
    assert_eq!(fixture.health(), ["a=unknown"], "a request the walk's bound cut is no route failure");
}

#[test]
fn digest_walk_applies_live_input_limit_when_its_plan_predates_binding() {
    let relay = Relay::start(vec![("model-a", at_once(Kind::Answer("[]")))]);
    let fixture = Fixture::new("live-cap", &relay, chain_of(&["a"]));
    let mut live = fixture.cfg.clone();
    live["harness"]["routes"][0]["maxInputTokens"] = json!(1);
    std::fs::write(
        fixture.root.join("config/config.json"),
        live.to_string(),
    )
    .unwrap();

    let walk = fixture.walk(Duration::from_secs(5));
    assert_eq!(walk.complete("system", "input"), Err(ModelError("capacity")));
    assert!(relay.asked().is_empty());
    assert!(fixture.usage().is_empty());
}

#[test]
fn extraction_never_enters_the_turn_retry_or_failover_path_after_rate_limiting() {
    let relay = Relay::start(vec![(
        "model-a",
        at_once(Kind::Status(429, "retry-after-ms: 400\r\n")),
    )]);
    let fixture = Fixture::new("summary-rate", &relay, chain_of(&["a", "b"]));
    let port = extraction_model(
        &fixture.context,
        &fixture.cfg,
        "group:1",
        usage::SUMMARY,
        None,
    )
    .unwrap();
    assert_eq!(
        port.complete("system", "transcript"),
        Err(ModelError("quota"))
    );
    assert_eq!(relay.asked(), ["model-a"]);
    assert!(fixture.records("failover-step").is_empty());
}

#[test]
fn digest_walk_ends_after_two_failovers_with_the_last_failure() {
    let failing = || at_once(Kind::Status(500, ""));
    let relay = Relay::start(vec![
        ("model-a", failing()),
        ("model-b", failing()),
        ("model-c", failing()),
        ("model-d", at_once(Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("cap", &relay, chain_of(&["a", "b", "c", "d"]));
    assert_eq!(
        fixture.walk(Duration::from_secs(10)).complete("system", "input"),
        Err(ModelError("backend")),
        "two failovers until a route answers (`routes::RETRY_CAP`)"
    );
    assert_eq!(relay.asked(), ["model-a", "model-b", "model-c"]);
    assert_eq!(fixture.records("failover-step").len(), 2);
    let failed = fixture.records("route-failed");
    assert!(failed.len() == 1 && failed[0].contains("route c (backend)"), "{failed:?}");
}

#[test]
fn digest_walk_a_degraded_route_starts_the_next_walk() {
    let relay = Relay::start(vec![
        ("model-a", at_once(Kind::Status(500, ""))),
        ("model-b", at_once(Kind::Answer("[]"))),
        ("model-b", at_once(Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("sticky", &relay, chain_of(&["a", "b"]));
    let walk = fixture.walk(Duration::from_secs(10));
    assert_eq!(walk.complete("system", "first"), Ok("[]".to_string()));
    assert_eq!(walk.complete("system", "second"), Ok("[]".to_string()));
    assert_eq!(
        relay.asked(),
        ["model-a", "model-b", "model-b"],
        "the degraded route starts the next walk, as for a conversation's turns"
    );
}

#[test]
fn digest_walk_a_failure_shaped_answer_moves_on() {
    let relay = Relay::start(vec![
        ("model-a", at_once(Kind::Answer("Error: upstream failed"))),
        ("model-b", at_once(Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("failure-text", &relay, chain_of(&["a", "b"]));
    assert_eq!(
        fixture.walk(Duration::from_secs(10)).complete("system", "input"),
        Ok("[]".to_string()),
        "an error printed as an answer is no answer"
    );
    assert_eq!(relay.asked(), ["model-a", "model-b"]);
    assert_eq!(fixture.health(), ["a=failed", "b=ok"]);
}

#[test]
fn digest_walk_the_digest_model_setting_is_one_route_without_failover_or_route_health() {
    let relay = Relay::start(vec![("own-model", at_once(Kind::Status(500, ""))), ("model-a", at_once(Kind::Answer("[]")))]);
    let mut extra = chain_of(&["a", "b"]);
    extra["memory"] = json!({"digest": {"model": "own-model"}});
    let fixture = Fixture::new("own-model", &relay, extra);
    let model = digest_model(&fixture.context, &fixture.cfg).unwrap();
    assert_eq!(model.complete("system", "input"), Err(ModelError("backend")));
    assert_eq!(relay.asked(), ["own-model"], "the digest's own model has no other route");
    assert!(
        !fixture.root.join("data").join(route_health::FILE).exists(),
        "the digest's own model is no route of the chain: its failure is no route health"
    );
}

#[test]
fn digest_walk_records_name_routes_without_the_credential() {
    let relay = Relay::start(vec![("model-a", at_once(Kind::Status(500, ""))), ("model-b", at_once(Kind::Answer("[]")))]);
    let extra = json!({"harness": {"routes": [{"id": format!("r-{SECRET}"), "model": "model-a"}, {"id": "b", "model": "model-b"}]}});
    let fixture = Fixture::new("credential", &relay, extra);
    assert_eq!(fixture.walk(Duration::from_secs(10)).complete("system", "input"), Ok("[]".to_string()));
    let failovers = fixture.records("failover-step");
    assert!(failovers.len() == 1 && failovers[0].contains("route r-[REDACTED] (backend)"), "{failovers:?}");
    let page =
        crate::recovery_log::page(&fixture.context, &crate::run_record::Query::default()).unwrap();
    assert_eq!(page.records[0].trigger, crate::run_record::Trigger::Digest);
    let ledger = std::fs::read_to_string(fixture.root.join("data/token-usage-rust.jsonl"))
        .unwrap_or_default();
    assert!(!ledger.is_empty() && !ledger.contains(SECRET), "the ledger never keeps the credential");

    // Also verify answering digest route itself redacts route id in the ledger row,
    // while refusing any route whose model carries the credential.
    let bad_cfg = json!({"harness": {"routes": [{"id": "bad", "model": format!("c-{SECRET}")}]}});
    let bad_walk = Walk { routes: routes::chain(&bad_cfg).unwrap(), chain: true };
    assert!(
        RouteWalk::new(&fixture.context, Job::Digest, usage::DIGEST_KEY, bad_walk, Duration::from_secs(10), 64)
            .is_err(),
        "digest walk must refuse a route whose model contains a credential"
    );

    let relay_ans = Relay::start(vec![("model-c", at_once(Kind::Answer("[]")))]);
    let extra_ans = json!({
        "harness": {"routes": [{"id": format!("id-{SECRET}"), "model": "model-c"}]}
    });
    let fixture_ans = Fixture::new("credential-ans", &relay_ans, extra_ans);
    assert_eq!(
        fixture_ans.walk(Duration::from_secs(10)).complete("system", "input"),
        Ok("[]".to_string())
    );
    let ans_ledger =
        std::fs::read_to_string(fixture_ans.root.join("data/token-usage-rust.jsonl")).unwrap();
    let rows: Vec<Value> = ans_ledger.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["k"], "request");
    assert_eq!(rows[1]["k"], "turn");
    assert_eq!(rows[0]["attemptId"], rows[1]["attemptId"]);
    for row in rows {
        assert_eq!(row["route"], "id-[REDACTED]");
        assert_eq!(row["model"], "model-c");
    }
}

#[test]
fn digest_walk_concurrent_walks_both_answer_and_mark_their_routes() {
    let relay = Relay::start(vec![
        ("model-a", at_once(Kind::Status(500, ""))),
        ("model-a", at_once(Kind::Status(500, ""))),
        ("model-b", at_once(Kind::Answer("[]"))),
        ("model-b", at_once(Kind::Answer("[]"))),
    ]);
    let fixture = Fixture::new("concurrent", &relay, chain_of(&["a", "b"]));
    let walk = Arc::new(fixture.walk(Duration::from_secs(10)));
    let threads: Vec<_> = (0..2)
        .map(|n| {
            let walk = walk.clone();
            std::thread::spawn(move || walk.complete("system", &format!("input {n}")))
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), Ok("[]".to_string()));
    }
    assert_eq!(fixture.health(), ["a=failed", "b=ok"], "both walks' routes are marked in route health");
    assert!(fixture.records("route-failed").is_empty());
}

#[test]
fn one_shot_success_headers_preserve_extend_and_reset_only_own_pool_without_leaking_headers() {
    let relay = Relay::start(vec![
        (
            "openai/gpt-4o",
            at_once(Kind::AnswerWithHeaders(
                "one-shot-exhausted-ok",
                "x-ratelimit-remaining: 0\r\nRetry-After: 900\r\nX-Raw-OneShot-Header: secret-oneshot-15\r\n",
            )),
        ),
        (
            "openai/gpt-4o",
            at_once(Kind::AnswerWithHeaders(
                "one-shot-extend-ok",
                "Retry-After: 1800\r\n",
            )),
        ),
        (
            "openai/gpt-4o",
            at_once(Kind::AnswerWithHeaders(
                "one-shot-healthy-ok",
                "x-ratelimit-remaining: 9\r\n",
            )),
        ),
    ]);
    let cfg_routes = json!({
        "harness": {
            "routes": [
                { "id": "a", "model": "openai/gpt-4o" },
                { "id": "b", "model": "anthropic/claude-3-5-sonnet" }
            ]
        }
    });
    let fixture = Fixture::new("oneshot-qb-headers", &relay, cfg_routes);
    let route = routes::ModelRoute::from_runtime(&fixture.context, &fixture.cfg).unwrap();
    let pool_a = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
    let pool_b = crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);
    assert_ne!(pool_a, pool_b);

    let seed_ms = crate::parity_clock::now_ms() as i64;
    crate::quota_backoff::record_quota_signal(
        &fixture.context,
        &fixture.cfg,
        &pool_b,
        crate::quota_backoff::QuotaSignal {
            reason: "429",
            retry_after_ms: None,
        },
        seed_ms,
    )
    .unwrap();

    // 1. Exhausted success returns its answer and sets backoff on pool_a only.
    assert_eq!(
        fixture.walk(Duration::from_secs(10)).complete("system", "input-1"),
        Ok("one-shot-exhausted-ok".to_string())
    );
    let now_ms = crate::parity_clock::now_ms() as i64;
    let backed_a1 = crate::quota_backoff::is_backed_off(&fixture.context, &fixture.cfg, &pool_a, now_ms)
        .expect("x-ratelimit-remaining: 0 on HTTP 200 one-shot must back off pool_a");
    assert_eq!(backed_a1.hits, 1);
    assert_eq!(backed_a1.reason, "x-ratelimit-remaining:0");
    assert!(backed_a1.remaining_ms >= 800_000, "{backed_a1:?}");
    let backed_b1 = crate::quota_backoff::is_backed_off(&fixture.context, &fixture.cfg, &pool_b, now_ms)
        .expect("separate pool_b must remain backed off");
    assert_eq!(backed_b1.hits, 1);

    // 2. Subsequent successful one-shot with Retry-After preserves and extends pool_a backoff.
    assert_eq!(
        fixture.walk(Duration::from_secs(10)).complete("system", "input-2"),
        Ok("one-shot-extend-ok".to_string())
    );
    let now_ms2 = crate::parity_clock::now_ms() as i64;
    let backed_a2 = crate::quota_backoff::is_backed_off(&fixture.context, &fixture.cfg, &pool_a, now_ms2)
        .expect("Retry-After on HTTP 200 one-shot must extend pool_a backoff");
    assert_eq!(backed_a2.hits, 2);
    assert_eq!(backed_a2.reason, "retry-after");
    assert!(backed_a2.until_ms > backed_a1.until_ms && backed_a2.remaining_ms >= 1_700_000, "{backed_a2:?}");

    // 3. Healthy one-shot completion clears only pool_a, leaving pool_b intact.
    assert_eq!(
        fixture.walk(Duration::from_secs(10)).complete("system", "input-3"),
        Ok("one-shot-healthy-ok".to_string())
    );
    let now_ms3 = crate::parity_clock::now_ms() as i64;
    assert!(
        crate::quota_backoff::is_backed_off(&fixture.context, &fixture.cfg, &pool_a, now_ms3).is_none(),
        "healthy completion on pool_a must clear pool_a backoff"
    );
    let backed_b3 = crate::quota_backoff::is_backed_off(&fixture.context, &fixture.cfg, &pool_b, now_ms3)
        .expect("healthy completion on pool_a must leave separate pool_b backed off");
    assert_eq!(backed_b3.hits, 1);
    assert_eq!(relay.asked(), ["openai/gpt-4o", "openai/gpt-4o", "openai/gpt-4o"]);

    for path in ["data/quota-backoff.json", "data/run-record.jsonl", "data/token-usage-rust.jsonl"] {
        let content = std::fs::read_to_string(fixture.root.join(path)).unwrap_or_default();
        assert!(!content.contains("X-Raw-OneShot-Header"), "raw header leaked to {path}");
        assert!(!content.contains("secret-oneshot-15"), "raw header value leaked to {path}");
    }
}
