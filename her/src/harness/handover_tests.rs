//! #6: the history budget, summaries and idle rotation of harness turns, on scripted loopback model fixtures and a
//! scripted summariser (the digest's model port); no real model service is contacted.
use super::*;
use crate::harness::budget::{text_tokens, MESSAGE_TOKENS};
use crate::harness::handover::{CHAT_LABEL, HANDOVER_TOKENS, PREVIOUS_LABEL, SUMMARY_INPUT_TOKENS, SUMMARY_LABEL, SUMMARY_PROMPT};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const CHUNK: &str = "chat.completion.chunk";
const OWNER: &str = "private:8808";

/// An HTTP 200 server-sent event stream of `chunks`.
fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A text answer whose provider reports `prompt_tokens` of input.
fn answer(text: &str, prompt_tokens: u64) -> String {
    sse(&[
        json!({"id":"fake-6","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]}),
        json!({"id":"fake-6","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":prompt_tokens,"completion_tokens":3,"total_tokens":prompt_tokens + 3}}),
    ])
}

/// A failed response.
fn status(code: u16) -> String {
    let body = json!({"error":{"message":"fixture failure","type":"fixture"}}).to_string();
    format!(
        "HTTP/1.1 {code} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn read_body(socket: &mut tokio::net::TcpStream) -> Value {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        assert_ne!(count, 0, "truncated fixture request");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let length = String::from_utf8_lossy(&bytes[..split])
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if bytes.len() >= split + 4 + length {
                return serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap_or(Value::Null);
            }
        }
    }
}

/// Answers one request per connection with `responses`, in order, and returns each request body.
fn serve(listener: Arc<TcpListener>, responses: Vec<String>) -> tokio::task::JoinHandle<Vec<Value>> {
    tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .expect("the fixture received no request")
                .unwrap();
            requests.push(read_body(&mut socket).await);
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
        requests
    })
}

use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};

type Answer = Box<dyn Fn(usize) -> Result<String, ModelError> + Send + Sync>;

/// The digest's model port, scripted: each request is recorded as (system, input) and `answer`
/// replies from the request's number (1 for the first). While `hold` is set a request waits, up to
/// 10 s.
struct Summariser {
    seen: std::sync::Mutex<Vec<(String, String)>>,
    answer: Answer,
    hold: AtomicBool,
}

impl OneShot for Summariser {
    fn complete(&self, system: &str, input: &str) -> Result<String, ModelError> {
        let count = {
            let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            seen.push((system.to_string(), input.to_string()));
            seen.len()
        };
        let begun = std::time::Instant::now();
        while self.hold.load(Ordering::SeqCst) && begun.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        (self.answer)(count)
    }
}

struct Rig {
    root: std::path::PathBuf,
    context: RuntimeContext,
    generation: String,
    cfg: Value,
    deadline: Duration,
    model: Arc<TcpListener>,
    summariser: Arc<Summariser>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Test fixture whose owner conversation uses closed-agent mode with `harness` settings and `answer`.
async fn rig(
    tag: &str,
    harness: Value,
    answer: impl Fn(usize) -> Result<String, ModelError> + Send + Sync + 'static,
) -> Rig {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-6-{tag}-{}", crate::turn_ledger::mint_id(""))),
    );
    for dir in ["config", "data", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let model = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg = json!({"ownerQQ":8808, "consoleToken":"synthetic-console-token-6", "harness":harness});
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-6").unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh":endpoint,"model":endpoint,"onebot":endpoint}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let summariser = Arc::new(Summariser {
        seen: std::sync::Mutex::new(Vec::new()),
        answer: Box::new(answer),
        hold: AtomicBool::new(false),
    });
    install_test_model(&context, Job::Digest, summariser.clone());
    let token = crate::social_state::ensure_or_rotate(&context, OWNER, false).unwrap();
    let generation = crate::send_outbox::token_epoch(&token);
    Rig {
        root,
        context,
        generation,
        cfg,
        deadline: Duration::from_secs(20),
        model,
        summariser,
    }
}

impl Rig {
    /// Re-reads the conversation's generation after a stopped turn: a stop revokes the admitted token
    /// (`harness.rs`, the cancel path calls `Tools::revoke`), and the generation is that token's epoch.
    fn renew_generation(&mut self) {
        let token = crate::social_state::token(&self.context, OWNER).unwrap().unwrap();
        self.generation = crate::send_outbox::token_epoch(&token);
    }

    fn request(&self, id: &str, prompt: &str) -> TurnRequest {
        let mode = Tools::current_mode(&self.context).unwrap();
        TurnRequest {
            id: id.into(),
            conversation: OWNER.into(),
            generation: self.generation.clone(),
            prompt: prompt.into(),
            media: Vec::new(),
            profile: if mode == crate::config::Mode::Mimic { MIMIC_PROFILE } else { "closed-agent" }.into(),
            route: ModelRoute::from_runtime(&self.context, &self.cfg).unwrap(),
            deadline: self.deadline,
            tools: Tools::capture(&self.context, &self.cfg, mode, OWNER, &self.generation).unwrap(),
            limits: Limits::from_config(&self.cfg).with_retry_unit(Duration::from_millis(1)),
        }
    }

    fn admit(&self, id: &str, prompt: &str) -> Turn {
        Harness::open(&self.context).unwrap().admit(self.request(id, prompt)).unwrap()
    }

    /// One turn that the model answers with `reply`; returns the request the model received.
    async fn turn(&self, id: &str, prompt: &str, reply: String) -> Value {
        let server = serve(self.model.clone(), vec![reply]);
        let mut turn = self.admit(id, prompt);
        let result = tokio::time::timeout(Duration::from_secs(15), turn.wait())
            .await
            .expect("the turn did not end");
        assert!(result.is_ok(), "{id}: {result:?}");
        server.await.unwrap().remove(0)
    }

    /// Completed past turns written straight to storage: prompt `prompt(i)`, answer `好的{i}`, and `raw` as each
    /// answer's provider record.
    fn seed(&self, rounds: std::ops::RangeInclusive<usize>, prompt: impl Fn(usize) -> String, raw: Value) {
        let store = store::Store::open(&self.context).unwrap();
        for i in rounds {
            let request = self.request(&format!("seed-{i}"), &prompt(i));
            store.admit(&request).unwrap();
            let text = format!("好的{i}");
            let event = Event::Assistant {
                text: text.clone(),
                raw: raw.clone(),
                message: ChatMessage::assistant(text.clone()),
            };
            store.finish(&request.id, &Status::Completed(text), Some(&event)).unwrap();
        }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("data/conversations.db")).unwrap()
    }

    /// The payload of each event of `kind`, in order.
    fn events(&self, kind: &str) -> Vec<Value> {
        let db = self.db();
        let mut statement = db.prepare("SELECT payload FROM events WHERE kind = ?1 ORDER BY seq").unwrap();
        let rows = statement
            .query_map([kind], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows.iter().map(|payload| serde_json::from_str(payload).unwrap()).collect()
    }

    /// The session slept: every ended turn ended `minutes` earlier.
    fn sleep(&self, minutes: i64) {
        self.db()
            .execute(
                "UPDATE turns SET ended_ms = ended_ms - ?1 WHERE ended_ms IS NOT NULL",
                [minutes * 60_000],
            )
            .unwrap();
    }

    /// The reasons of the run-record entries named `event`, newest first.
    fn records(&self, event: &str) -> Vec<String> {
        crate::recovery_log::page(&self.context, &crate::run_record::Query::default())
            .unwrap()
            .records
            .into_iter()
            .filter(|record| record.event == event)
            .map(|record| record.reason)
            .collect()
    }

    /// Each summary request so far: (system, input).
    fn summaries(&self) -> Vec<(String, String)> {
        self.summariser.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// A long round's prompt: about 1750 estimated tokens.
fn long_prompt(i: usize) -> String {
    format!("第{i}轮 {}", "y".repeat(7_000))
}

/// The text of each message of a delivered request, in order.
fn texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            Value::Array(parts) => parts.iter().filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join(""),
            _ => String::new(),
        })
        .collect()
}

/// The estimated tokens of a delivered text-only request (`budget::estimate` of its messages).
fn request_tokens(body: &Value) -> u64 {
    texts(body).iter().map(|text| MESSAGE_TOKENS + text_tokens(text)).sum()
}

fn contains(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|text| text.contains(needle))
}

/// A window of 40000 on the one `harness.model` route: a budget of 32800, 6000 kept verbatim by a budget checkpoint.
fn window_40k() -> Value {
    json!({"model":"fake-chat","contextTokens":{"fake-chat":40_000}})
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_history_over_the_budget_is_summarised_and_its_newest_rounds_kept_verbatim() {
    let rig = rig("budget", window_40k(), |_| Ok("甲和乙约好周六一起爬山。".to_string())).await;
    // 18 rounds of about 1764 tokens each and a short request stay within the budget of 32800.
    rig.seed(1..=18, long_prompt, json!({}));
    let within = rig.turn("budget-19", "现在回复", answer("好的", 12)).await;
    assert!(
        rig.events("checkpoint").is_empty() && rig.summaries().is_empty(),
        "no checkpoint within the budget"
    );
    assert!(
        contains(&texts(&within), "第1轮 ") && contains(&texts(&within), "第18轮"),
        "a history within the budget is replayed whole"
    );
    // One more long round puts the history over the budget.
    rig.seed(20..=20, long_prompt, json!({}));
    let body = rig.turn("budget-21", "再回复", answer("好的", 12)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "one budget checkpoint: {checkpoints:?}");
    assert_eq!(checkpoints[0]["purpose"], "budget");
    assert_eq!(checkpoints[0]["summary"], "甲和乙约好周六一起爬山。");
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, SUMMARY_PROMPT);
    let input = &seen[0].1;
    assert!(input.starts_with(CHAT_LABEL), "no earlier summary");
    assert!(
        input.contains("第16轮") && !input.contains("第17轮"),
        "the newest covered round is summarised; the three rounds kept verbatim are not"
    );
    assert!(!input.contains("第1轮 "), "the oldest covered rounds past the summary input bound are left out");
    assert!(
        text_tokens(input) <= SUMMARY_INPUT_TOKENS + 16,
        "the summary request is bounded: {}",
        text_tokens(input)
    );
    assert!(!input.contains("Tool session"), "the system instruction is never summarised");
    let texts = texts(&body);
    assert_eq!(body["messages"][0]["role"], "system", "the system instruction stays first");
    assert!(texts[1].starts_with(SUMMARY_LABEL) && texts[1].contains("甲和乙约好周六一起爬山。"), "{}", texts[1]);
    for kept in ["第17轮", "第18轮", "现在回复", "第20轮"] {
        assert!(contains(&texts, kept), "{kept} is kept verbatim");
    }
    assert!(!contains(&texts, "第16轮"), "a summarised round is not replayed");
    assert_eq!(texts.last().map(String::as_str), Some("再回复"), "the owner's latest message stays last");
    assert!(request_tokens(&body) <= 32_800, "{}", request_tokens(&body));
    assert_eq!(rig.records("history-checkpoint").len(), 1);
    // The next turn replays the summary and every round after the checkpoint, without asking again.
    let next = rig.turn("budget-22", "又回复", answer("好", 12)).await;
    assert_eq!(rig.summaries().len(), 1, "a history within the budget is not summarised again");
    let texts = self::texts(&next);
    assert!(texts[1].starts_with(SUMMARY_LABEL));
    assert!(contains(&texts, "第17轮") && contains(&texts, "再回复"), "the rounds after the checkpoint are replayed");
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_summary_with_new_ai_wording_is_refused_and_the_oldest_rounds_leave_without_one() {
    let rig = rig("wording", window_40k(), |_| Ok("作为AI，我记得周六爬山。".to_string())).await;
    rig.seed(1..=19, long_prompt, json!({}));
    let body = rig.turn("wording-20", "现在回复", answer("好的", 12)).await;
    assert_eq!(rig.events("checkpoint_failed"), [json!({"purpose":"budget","class":"wording"})]);
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "the older rounds still leave: {checkpoints:?}");
    assert!(checkpoints[0]["summary"].is_null(), "without a summary");
    let texts = texts(&body);
    assert!(
        !contains(&texts, "作为AI") && !texts.iter().any(|text| text.starts_with(SUMMARY_LABEL)),
        "the refused summary never reaches the model"
    );
    assert!(contains(&texts, "第19轮") && !contains(&texts, "第16轮"));
    assert_eq!(rig.records("summary-failed").len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_stopped_mid_summary_turn_writes_nothing_keeps_every_fact_and_its_late_answer_writes_nothing() {
    let mut rig = rig("mid-summary", window_40k(), |n| Ok(format!("第{n}次摘要：周六爬山。"))).await;
    rig.seed(1..=19, long_prompt, json!({}));
    let users = rig.events("user").len();
    rig.summariser.hold.store(true, Ordering::SeqCst);
    let mut turn = rig.admit("mid-summary-20", "现在回复");
    let begun = std::time::Instant::now();
    while rig.summaries().is_empty() {
        assert!(begun.elapsed() < Duration::from_secs(10), "the summary was never asked for");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    turn.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("the stopped turn did not end");
    assert!(result.is_err(), "{result:?}");
    assert!(
        rig.events("checkpoint").is_empty() && rig.events("checkpoint_failed").is_empty(),
        "a summary that never finished leaves no checkpoint"
    );
    rig.summariser.hold.store(false, Ordering::SeqCst);
    // The stop rotated the conversation's generation, so the next turn is admitted in a new session with no
    // completed history: it is under the budget and asks for no summary. The released first summary writes nothing.
    rig.renew_generation();
    let body = rig.turn("mid-summary-21", "再回复", answer("好", 12)).await;
    assert!(rig.events("checkpoint").is_empty(), "the released summary writes no checkpoint");
    assert_eq!(rig.summaries().len(), 1, "only the stopped turn asked for a summary");
    assert_eq!(rig.events("user").len(), users + 2, "every stored fact stays");
    assert!(texts(&body).iter().all(|text| !text.starts_with(SUMMARY_LABEL)));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_turn_left_running_by_a_crash_is_resolved_and_the_next_turn_in_its_generation_summarises() {
    let rig = rig("crash-mid-summary", window_40k(), |n| Ok(format!("第{n}次摘要：周六爬山。"))).await;
    rig.seed(1..=19, long_prompt, json!({}));
    // The crash: turn 20 was admitted and left `running` in storage, mid-summary, with no live owner. It wrote no
    // checkpoint, and its generation is not revoked.
    let session: String = rig
        .db()
        .query_row(
            "SELECT id FROM sessions WHERE conversation = ?1 AND generation = ?2",
            rusqlite::params![OWNER, rig.generation],
            |r| r.get(0),
        )
        .unwrap();
    rig.db()
        .execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms) VALUES('crash-20',?1,?2,'closed-agent','running',1)",
            rusqlite::params![session, OWNER],
        )
        .unwrap();
    rig.db()
        .execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES(?1,'crash-20','user',?2,1)",
            rusqlite::params![session, json!({"text": "现在回复"}).to_string()],
        )
        .unwrap();
    assert!(rig.events("checkpoint").is_empty(), "a crash mid-summary writes no checkpoint");
    crate::harness::resolve_interrupted(&rig.context, "crash-20").unwrap();
    let body = rig.turn("crash-next", "再回复", answer("好", 12)).await;
    assert_eq!(rig.summaries().len(), 1, "the next turn in the same generation asks for the summary");
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0]["summary"], "第1次摘要：周六爬山。");
    assert!(texts(&body).iter().any(|text| text.starts_with(SUMMARY_LABEL)));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_summary_still_running_at_the_turn_deadline_fails_as_a_timeout_and_the_turn_answers() {
    let mut rig = rig("summary-deadline", window_40k(), |n| Ok(format!("第{n}次摘要：周六爬山。"))).await;
    rig.seed(1..=19, long_prompt, json!({}));
    let users = rig.events("user").len();
    let token = crate::social_state::token(&rig.context, OWNER).unwrap();
    // The summariser holds past the turn's 8 s deadline; `SUMMARY_RESERVE` (5 s) bounds the summary to 3 s of it.
    rig.deadline = Duration::from_secs(8);
    rig.summariser.hold.store(true, Ordering::SeqCst);
    let body = rig.turn("summary-deadline-20", "现在回复", answer("好", 12)).await;
    rig.summariser.hold.store(false, Ordering::SeqCst);
    assert_eq!(
        crate::social_state::token(&rig.context, OWNER).unwrap(),
        token,
        "no revoke: the token stands"
    );
    assert_eq!(rig.summaries().len(), 1, "the summary was asked for");
    let failed = rig.events("checkpoint_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["class"], "timeout");
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "the budget checkpoint still covers the older rounds");
    assert!(checkpoints[0]["summary"].is_null(), "with no earlier summary");
    assert_eq!(rig.events("user").len(), users + 1, "every stored fact stays");
    assert!(!texts(&body).iter().any(|text| text.starts_with(SUMMARY_LABEL)), "no summary reaches the model");
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_summary_whose_bound_has_already_passed_is_not_sent_and_fails_as_a_timeout() {
    let mut rig = rig("summary-passed-bound", window_40k(), |n| Ok(format!("第{n}次摘要：周六爬山。"))).await;
    rig.seed(1..=19, long_prompt, json!({}));
    // A 4 s deadline is already past its summary bound (the deadline less `SUMMARY_RESERVE`, 5 s) when the summary is
    // about to be asked for: no provider call is made, and the summary fails as `timeout` like one that outlives it.
    rig.deadline = Duration::from_secs(4);
    let body = rig.turn("summary-passed-20", "现在回复", answer("好", 12)).await;
    assert_eq!(rig.summaries().len(), 0, "a summary past its bound is never sent to the provider");
    let failed = rig.events("checkpoint_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["class"], "timeout");
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "the budget checkpoint still covers the older rounds");
    assert!(checkpoints[0]["summary"].is_null(), "with no earlier summary");
    assert!(!texts(&body).iter().any(|text| text.starts_with(SUMMARY_LABEL)), "no summary reaches the model");
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_text_only_facts_from_before_tools_are_summarised_on_an_unchanged_schema() {
    let rig = rig("v1", json!({"model":"fake-chat","contextTokens":{"fake-chat":1_000}}), |_| {
        Ok("旧的约定还在。".to_string())
    })
    .await;
    drop(store::Store::open(&rig.context).unwrap());
    let db = rig.db();
    db.execute(
        "INSERT INTO sessions(id,conversation,generation) VALUES('v1-session',?1,?2)",
        rusqlite::params![OWNER, rig.generation],
    )
    .unwrap();
    db.execute(
        "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms,result)
         VALUES('v1-turn','v1-session',?1,'closed-agent','completed',1,2,'旧的回答')",
        [OWNER],
    )
    .unwrap();
    for (kind, payload) in [("user", json!({"text":"旧的消息"})), ("assistant", json!({"text":"旧的回答","raw":{}}))] {
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('v1-session','v1-turn',?1,?2,1)",
            rusqlite::params![kind, payload.to_string()],
        )
        .unwrap();
    }
    rig.seed(1..=1, |i| format!("第{i}轮 {}", "y".repeat(4_000)), json!({}));
    let body = rig.turn("v1-next", "现在回复", answer("好的", 12)).await;
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1, "the history over the budget is summarised");
    assert!(
        seen[0].1.contains("〔对方〕旧的消息") && seen[0].1.contains("〔我〕旧的回答"),
        "old text-only facts are summarised"
    );
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, store::SCHEMA_VERSION, "checkpoints need no schema change");
    assert!(texts(&body)[1].starts_with(SUMMARY_LABEL));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_history_budget_a_failover_to_a_smaller_window_leaves_out_the_oldest_rounds() {
    let harness = json!({"routes":[{"id":"a","model":"model-a"},{"id":"b","model":"model-b"}],
        "contextTokens":{"a":40_000,"b":1_000}});
    let rig = rig("failover", harness, |_| Ok("never asked".to_string())).await;
    // Three rounds of about 370 tokens: within route a's budget, over route b's 820.
    rig.seed(1..=3, |i| format!("第{i}轮 {}", "y".repeat(1_400)), json!({}));
    let server = serve(rig.model.clone(), vec![status(500), answer("from b", 12)]);
    let mut turn = rig.admit("failover-4", "现在回复");
    let result = tokio::time::timeout(Duration::from_secs(15), turn.wait())
        .await
        .expect("the turn did not end");
    assert_eq!(result, Ok("from b".to_string()));
    let requests = server.await.unwrap();
    assert!(contains(&texts(&requests[0]), "第1轮"), "route a's budget holds the whole history");
    let to_b = texts(&requests[1]);
    assert!(!contains(&to_b, "第1轮"), "route b's budget leaves out the oldest round");
    assert_eq!(to_b.last().map(String::as_str), Some("现在回复"), "the owner's latest message stays");
    assert!(request_tokens(&requests[1]) <= 820, "{}", request_tokens(&requests[1]));
    assert!(rig.events("checkpoint").is_empty(), "a request's own budget writes no checkpoint");
    assert!(rig.summaries().is_empty());
}

/// Rotation settings: a cache life of 5 minutes and a cap of 20000 input tokens on the `harness.model` route.
fn rotating(extra: Value) -> Value {
    let mut harness = json!({"model":"fake-chat","cacheTtlMinutes":{"fake-chat":5},"rotation":{"caps":{"fake-chat":20_000}}});
    for (key, value) in extra.as_object().unwrap() {
        harness[key] = value.clone();
    }
    harness
}

#[tokio::test(flavor = "current_thread")]
async fn harness_idle_rotation_a_long_conversation_stays_inside_its_budget_and_rotates_once_after_idle() {
    let harness = rotating(json!({"contextTokens":{"fake-chat":40_000}}));
    let rig = rig("long", harness, |n| Ok(format!("第{n}份摘要：甲和乙约好周六爬山。"))).await;
    let mut bodies = Vec::new();
    for n in 1..=24 {
        // Every answer reports 30000 input tokens, over the cap: only the idle time decides.
        let body = rig.turn(&format!("long-{n}"), &long_prompt(n), answer(&format!("好的{n}"), 30_000)).await;
        assert!(request_tokens(&body) <= 32_800, "request {n} stays inside the budget: {}", request_tokens(&body));
        bodies.push(body);
    }
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "one budget checkpoint in 24 back-to-back turns: {checkpoints:?}");
    assert_eq!(checkpoints[0]["purpose"], "budget", "turns in quick succession never rotate");
    assert!(texts(&bodies[18])[1].starts_with(SUMMARY_LABEL), "turn 19 replays the summary");
    rig.sleep(10);
    let rotated = rig.turn("long-25", &long_prompt(25), answer("好的25", 30_000)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 2, "{checkpoints:?}");
    assert_eq!(checkpoints[1]["purpose"], "rotation");
    assert_eq!(checkpoints[1]["summary"], "第2份摘要：甲和乙约好周六爬山。");
    let texts = texts(&rotated);
    assert!(texts[1].starts_with(SUMMARY_LABEL) && texts[1].contains("第2份摘要"), "{}", texts[1]);
    let handover = &texts[2..texts.len() - 1];
    assert!(contains(handover, "第23轮") && contains(handover, "第24轮"), "the newest rounds are handed over verbatim");
    assert!(!contains(&texts, "第22轮"), "older rounds are in the summary");
    let handover_tokens: u64 = handover.iter().map(|text| MESSAGE_TOKENS + text_tokens(text)).sum();
    assert!(handover_tokens <= HANDOVER_TOKENS, "{handover_tokens}");
    let seen = rig.summaries();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].1.starts_with(PREVIOUS_LABEL) && seen[1].1.contains("第1份摘要"),
        "the rotation's summary folds in the earlier one"
    );
    assert_eq!(rig.records("history-checkpoint").len(), 2);
    // The next turn comes soon after: the session does not rotate again.
    let after = rig.turn("long-26", &long_prompt(26), answer("好的26", 30_000)).await;
    assert_eq!(rig.events("checkpoint").len(), 2, "the session rotates once");
    assert_eq!(rig.summaries().len(), 2);
    assert!(contains(&self::texts(&after), "第25轮"));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_idle_rotation_a_failed_summary_leaves_the_session_unrotated_and_is_recorded() {
    let rig = rig("rotation-failed", rotating(json!({})), |_| Err(ModelError("timeout"))).await;
    rig.seed(1..=5, long_prompt, json!({"captured_usage":{"prompt_tokens":30_000}}));
    rig.sleep(10);
    let body = rig.turn("rotation-failed-6", "现在回复", answer("好的", 30_000)).await;
    assert_eq!(rig.summaries().len(), 1, "the rotation asked for one summary");
    assert_eq!(rig.events("checkpoint_failed"), [json!({"purpose":"rotation","class":"timeout"})]);
    assert!(rig.events("checkpoint").is_empty(), "a failed summary never rotates the session");
    let texts = texts(&body);
    for n in 1..=5 {
        assert!(contains(&texts, &format!("第{n}轮")), "round {n} is still replayed");
    }
    assert_eq!(rig.records("summary-failed").len(), 1);
    rig.turn("rotation-failed-7", "再回复", answer("好", 30_000)).await;
    assert_eq!(rig.summaries().len(), 1, "a turn soon after does not try again");
}

#[tokio::test(flavor = "current_thread")]
async fn harness_idle_rotation_without_summaries_hands_over_the_newest_rounds_only() {
    let rig = rig("rotation-plain", rotating(json!({"summaries":false})), |_| Ok("never asked".to_string())).await;
    rig.seed(1..=5, long_prompt, json!({"captured_usage":{"prompt_tokens":30_000}}));
    // Due one minute before the 5-minute cache life runs out: 3 minutes asleep is not yet due.
    rig.sleep(3);
    let early = rig.turn("rotation-plain-6", "现在回复", answer("好的", 30_000)).await;
    assert!(rig.events("checkpoint").is_empty(), "three minutes asleep does not rotate");
    assert!(contains(&texts(&early), "第1轮 "));
    rig.sleep(4);
    let body = rig.turn("rotation-plain-7", "再回复", answer("好", 30_000)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "four minutes asleep rotates: {checkpoints:?}");
    assert_eq!(checkpoints[0]["purpose"], "rotation");
    assert!(checkpoints[0]["summary"].is_null(), "no summary without summaries");
    assert!(rig.summaries().is_empty(), "no summary is asked for");
    let texts = texts(&body);
    assert!(!texts.iter().any(|text| text.starts_with(SUMMARY_LABEL)));
    assert!(contains(&texts, "第4轮") && contains(&texts, "第5轮") && contains(&texts, "现在回复"));
    assert!(!contains(&texts, "第3轮"), "rounds past the 4000-token handover leave");
}

#[tokio::test(flavor = "current_thread")]
async fn handover_prepare_excludes_system_instructions_and_protected_briefing_sections_from_summary_transcript() {
    let rig = rig("no-protected-summary", json!({"model":"fake-chat","contextTokens":{"fake-chat":1_500}}), |_| {
        Ok("摘要：聊了周六去爬山。".to_string())
    }).await;
    let briefing_prompt = concat!(
        "【当前时间】2026/12/2 14:00:00（UTC）\n\n",
        "【简报 revision=abc generation=0】\n以下各节是本代会话的当前完整简报。\n\n",
        "【简报节 memory】\n回忆：上次聊到周末计划。\n\n",
        "【简报节 rules】\n【边界原则】\nPROTECTED_RULES_SECTION\n\n",
        "【简报节 behaviour】\n【在群里怎么说话】\nPROTECTED_BEHAVIOUR_RULE\n\n",
        "【简报节 identity】\n【人设】小鲸鱼\nPROTECTED_PERSONA_PARA_1\n\nPROTECTED_PERSONA_PARA_2\n\n",
        "【你的身份】你当前 QQ 昵称为「小鲸鱼」（QQ 9001）。PROTECTED_SELF_IDENTITY\n\n",
        "【简报节 impressions】\n【对群友的印象】\n- 甲：PROTECTED_IMPRESSION_CARD\n\n",
        "【简报节 operator】\n【群聊环境】\nPROTECTED_OPERATOR_BACKGROUND\n\n",
        "【简报节 retrieval】\nPROTECTED_RETRIEVAL_TEXT\n\n",
        "【此刻状态】未读 1 条；lastReplyAt=null\n\n",
        "【本次消息快照】\n{\"messages\":[{\"seq\":1,\"sender\":\"甲\",\"text\":\"周六去爬山吧\"}]}\n"
    );
    let delta_prompt = concat!(
        "【唤醒增量】沿用简报；当前 revision=def generation=0。仅下列替换/删除改变旧简报。\n\n",
        "【替换简报节 memory】完整替换旧节：\n回忆：继续聊计划。\n\n",
        "【替换简报节 rules】完整替换旧节：\n【边界原则】\nPROTECTED_REPLACED_RULES\n\n",
        "【替换简报节 identity】完整替换旧节：\n【人设】小鲸鱼\nPROTECTED_REPLACED_CORE\n\n",
        "【替换简报节 operator】完整替换旧节：\nPROTECTED_REPLACED_OPERATOR\n\n",
        "【本轮发送】文本输出不会发送到 QQ。\n\n",
        "【本次消息快照】\n{\"messages\":[{\"seq\":2,\"sender\":\"乙\",\"text\":\"好呀一起去\"}]}\n"
    );
    let store = store::Store::open(&rig.context).unwrap();
    for (id, prompt) in [("prot-1", briefing_prompt), ("prot-2", delta_prompt)] {
        let request = rig.request(id, prompt);
        store.admit(&request).unwrap();
        let reply = format!("好的{id} {}", "p".repeat(1_800));
        let event = Event::Assistant {
            text: reply.clone(),
            raw: json!({}),
            message: ChatMessage::assistant(reply),
        };
        store.finish(&request.id, &Status::Completed("ok".into()), Some(&event)).unwrap();
    }
    let _body = rig.turn("prot-3", "现在回复", answer("好", 12)).await;
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1, "budget checkpoint should trigger one summary");
    let transcript = &seen[0].1;
    for secret in [
        "Tool session",
        "PROTECTED_BEHAVIOUR_RULE",
        "PROTECTED_PERSONA_PARA_1",
        "PROTECTED_PERSONA_PARA_2",
        "PROTECTED_SELF_IDENTITY",
        "PROTECTED_IMPRESSION_CARD",
        "PROTECTED_RULES_SECTION",
        "PROTECTED_OPERATOR_BACKGROUND",
        "PROTECTED_RETRIEVAL_TEXT",
        "PROTECTED_REPLACED_CORE",
        "PROTECTED_REPLACED_RULES",
        "PROTECTED_REPLACED_OPERATOR",
    ] {
        assert!(
            !transcript.contains(secret),
            "protected content `{secret}` leaked into summarization transcript:\n{transcript}"
        );
    }
    assert!(
        transcript.contains("周六去爬山吧") && transcript.contains("好呀一起去"),
        "ordinary chat facts must remain in transcript:\n{transcript}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn chatonly_preset_named_mimic_does_not_start_a_wake_after_compaction() {
    let mut rig = rig("chatonly-profile", rotating(json!({})), |_| Ok("聊天摘要".into())).await;
    rig.seed(1..=5, long_prompt, json!({"captured_usage":{"prompt_tokens":30_000}}));
    rig.sleep(10);
    rig.turn("checkpoint", "现在回复", answer("好的", 30_000)).await;
    assert_eq!(rig.events("checkpoint").len(), 1);
    let mut request = rig.request("chat-only", "普通聊天");
    rig.cfg["allow"] = json!({"private":[8808]});
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    // A wake identity audit would detect a damaged library and try to rebuild the briefing.
    std::fs::write(rig.root.join("data/personas.json"), "{bad").unwrap();
    request.profile = "mimic".into();
    request.tools = Tools::capture(&rig.context, &rig.cfg, crate::config::Mode::ChatOnly, OWNER, &rig.generation).unwrap();
    let server = serve(rig.model.clone(), vec![answer("收到", 100)]);
    let mut turn = Harness::open(&rig.context).unwrap().admit(request).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait()).await.unwrap();
    assert!(rig.events("wake_briefing").is_empty(), "a chat preset cannot select wake behavior");
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(server.await.unwrap().len(), 1);
}

impl Rig {
    fn mimic(&mut self) {
        self.cfg["socialV2"] = json!({"context":{"stripFromModelText":["HIDDEN"]}});
        self.cfg["allow"] = json!({"groups":[401],"private":[8808]});
        self.cfg["time"] = json!({"zone":"UTC"});
        std::fs::write(self.root.join("config/config.json"), self.cfg.to_string()).unwrap();
        std::fs::write(self.root.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
    }

    fn history_row(&self, key: &str, number: i64, text: &str) -> Value {
        let receipt = format!("in-{key}-{number}");
        crate::social_state::record_reserved2_incoming(
            &self.context,
            &self.cfg,
            key,
            &receipt,
            json!({"messageId":number.to_string(),"userId":"8808","sender":"Elm","text":text,
                "time":number*86_400_000,"isSelf":false}),
        )
        .unwrap();
        let state = self.context.read_social_state().unwrap();
        state["conversations"][key]["recentMessages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["inboundKey"] == receipt)
            .unwrap()
            .clone()
    }

    fn history_seed(&self, id: &str, packet: Value) -> i64 {
        let prompt = format!("【本次消息快照】\n{packet}");
        let request = self.request(id, &prompt);
        let user = bridge_user_message(
            request.user_message(),
            &PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: None,
                material_span: None,
                material_tracked: true,
                instruction_spans: Vec::new(),
            },
        );
        let store = store::Store::open(&self.context).unwrap();
        store.admit_with_briefing(&request, &user, None).unwrap();
        let event = Event::Assistant {
            text: "thought #82".into(),
            message: ChatMessage::assistant("thought #82"),
            raw: json!({"captured_usage":{"prompt_tokens":30_000}}),
        };
        store
            .finish(
                &request.id,
                &Status::Completed("thought #82".into()),
                Some(&event),
            )
            .unwrap();
        self.db()
            .query_row(
                "SELECT max(seq) FROM events WHERE turn_id=?1 AND kind='assistant'",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn history_anchors_come_only_from_visible_supplied_pieces_of_the_clipped_round() {
    let mut rig=rig("sources",rotating(json!({})), |_|Ok(concat!(
        "〔记录 #92–#93｜2099-01-01〕\n可见 #3 和 #5；缺口 #1 #2 #4 #6 #82 #86 #92。\n",
        "EVENTS_JSON:[{\"occurredAt\":\"1970-01-04\",\"summary\":\"路标 #3 #2 #92\",\"sourceSeqs\":[2,3,4,5,6,82,92]}]"
    ).to_string())).await;
    rig.mimic();
    let first = rig.history_row(OWNER, 1, "absentfirst");
    let mut clipped = rig.history_row(OWNER, 2, "absentsecond");
    clipped["padding"] = json!("层".repeat(SUMMARY_INPUT_TOKENS as usize + 100));
    let third = rig.history_row(OWNER, 3, "hill #92");
    let hidden = rig.history_row(OWNER, 4, "HIDDEN");
    let fifth = rig.history_row(OWNER, 5, "grove");
    rig.history_row(OWNER, 6, "not included");
    let mut wrong = rig.history_row("group:401", 6, "different receipt");
    wrong["seq"] = json!(6);
    let cursor = rig.history_seed(
        "earlier",
        json!({"messages":[first,clipped,third,hidden,fifth,wrong],
        "recent":[{"seq":86,"text":"legacy"}]}),
    );
    rig.sleep(10);
    let body = rig.turn("later", "now", answer("yes", 30_000)).await;
    let input = &rig.summaries()[0].1;
    assert!(input.contains("hill #92") && input.contains("grove") && input.contains("【已隐藏】"));
    assert!(
        !input.contains("absentfirst")
            && !input.contains("absentsecond")
            && !input.contains("HIDDEN")
    );
    let checkpoint = &rig.events("checkpoint")[0];
    assert_eq!(checkpoint["through"], cursor);
    let summary = checkpoint["summary"].as_str().unwrap();
    for header in ["〔记录 #3–#3｜1970-01-04〕", "〔记录 #5–#5｜1970-01-06〕"] {
        assert!(
            summary.contains(header) && contains(&texts(&body), header),
            "{summary}"
        );
    }
    for invalid in [
        "#1",
        "#2",
        "#4",
        "#6",
        "#82",
        "#86",
        "#92",
        "#93",
        "2099-01-01",
    ] {
        assert!(!summary.contains(invalid), "{summary}");
    }
    assert!(summary.contains("可见 #3 和 #5"));
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let events = store
        .for_reader(OWNER)
        .dated_events(Some(OWNER), 10)
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]
            .sources
            .iter()
            .filter_map(|s| s.message_seq)
            .collect::<Vec<_>>(),
        [3, 5]
    );
    assert_eq!(events[0].occurred_at, "1970-01-04");
    assert!(!events[0].summary.contains("#92") && !events[0].summary.contains("#2"));
}

#[tokio::test(flavor = "current_thread")]
async fn history_anchors_reuse_only_the_prior_receipts_and_invalidate_a_restored_source() {
    let mut rig = rig(
        "sources-reuse",
        rotating(json!({"contextTokens":{"fake-chat":3_000}})),
        |n| {
            if n == 1 {
                Ok("原路 #1 #3；错误范围 #1–#3。".to_string())
            } else {
                Ok("作为AI，我记得路口 #4。".to_string())
            }
        },
    )
    .await;
    rig.mimic();
    let one = rig.history_row(OWNER, 1, "bridge");
    rig.history_row(OWNER, 2, "not supplied");
    let three = rig.history_row(OWNER, 3, "orchard");
    rig.history_seed(
        "roots",
        json!({"padding":"山".repeat(6_000),"messages":[one,three]}),
    );
    rig.turn("first", "now", answer("yes", 30_000)).await;
    let first = &rig.events("checkpoint")[0];
    let initial = first["summary"].as_str().unwrap();
    assert!(
        initial.contains("〔记录 #1–#1｜") && initial.contains("〔记录 #3–#3｜"),
        "{initial}"
    );
    assert!(!initial.contains("#1–#3"), "{initial}");
    let four = rig.history_row(OWNER, 4, "another");
    rig.history_seed(
        "more",
        json!({"padding":"山".repeat(6_000),"messages":[four]}),
    );
    rig.turn("second", "continue", answer("yes", 30_000)).await;
    let later = &rig.events("checkpoint")[1];
    assert!(later["through"].as_i64().unwrap() > first["through"].as_i64().unwrap());
    assert_eq!(later["summary"], initial);
    assert_eq!(later["anchors"], first["anchors"]);
    assert_eq!(rig.events("checkpoint_failed")[0]["class"], "wording");

    let conn = rig.db();
    conn.execute("UPDATE verbatim_messages SET source='fork',text='replacement' WHERE conversation=?1 AND seq=1",[OWNER]).unwrap();
    let partial = rig.turn("after-fork", "again", answer("yes", 30_000)).await;
    let partial = texts(&partial)
        .into_iter()
        .find(|s| s.starts_with(SUMMARY_LABEL))
        .unwrap();
    assert!(
        !partial.contains("#1") && !partial.contains("replacement"),
        "{partial}"
    );
    assert!(
        partial.contains("#3") && partial.contains("部分原文不可用"),
        "{partial}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn history_anchors_are_rechecked_on_a_prepared_delivery_after_prune_or_clear() {
    let mut rig = rig("delivery-sources", rotating(json!({})), |_| {
        Ok("树下 #1 #2".to_owned())
    })
    .await;
    rig.mimic();
    let one = rig.history_row(OWNER, 1, "bridge");
    let two = rig.history_row(OWNER, 2, "orchard");
    rig.history_seed(
        "base",
        json!({"padding":"路".repeat(6_000),"messages":[one,two]}),
    );
    rig.sleep(10);
    rig.turn("fresh", "now", answer("yes", 30_000)).await;
    let request = rig.request("prepared", "pending");
    let store = store::Store::open(&rig.context).unwrap();
    let history = store.admit(&request).unwrap();
    let (buffered, _) = handover::assemble(history, vec![request.user_message()]);
    store.finish(&request.id, &Status::Cancelled, None).unwrap();
    let render = || {
        filter_model_messages_for(&rig.context, OWNER, 8_000, None, buffered.clone())
            .unwrap()
            .into_iter()
            .find_map(|m| {
                m.content
                    .first_text()
                    .filter(|s| s.starts_with(SUMMARY_LABEL))
                    .map(String::from)
            })
            .unwrap()
    };
    assert!(render().contains("〔记录 #1–#2｜"));
    let conn = rig.db();
    conn.execute(
        "DELETE FROM verbatim_messages WHERE conversation=?1 AND seq=1",
        [OWNER],
    )
    .unwrap();
    conn.execute(
        "UPDATE verbatim_state SET retained=1,pruned_through=1 WHERE conversation=?1",
        [OWNER],
    )
    .unwrap();
    let clipped = render();
    assert!(
        clipped.contains("#2–#2") && !clipped.contains("#1") && clipped.contains("部分原文不可用"),
        "{clipped}"
    );
    crate::social_state::clear_history(&rig.context, OWNER).unwrap();
    let cleared = render();
    assert!(
        !cleared.contains('#') && cleared.contains("原文不可用"),
        "{cleared}"
    );
}

impl Rig {
    fn reset(&mut self, clear: bool) {
        if clear {
            crate::social_state::clear_history(&self.context, OWNER).unwrap();
        } else {
            crate::social_state::reset_conversation(&self.context, OWNER).unwrap();
        }
        crate::social_state::ensure_or_rotate(&self.context, OWNER, false).unwrap();
        self.renew_generation();
    }

    fn wake(&self, key: &str, id: &str) -> crate::briefing::AssembledWake {
        let token = crate::social_state::ensure_or_rotate(&self.context, key, false).unwrap();
        let epoch = crate::social_state::generation(&token);
        crate::initial_prompts::set(&self.context, &self.cfg, key, "Trail", 1).unwrap();
        let snapshot = crate::briefing::InMemoryWakeSnapshot::empty();
        crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
            context: &self.context,
            cfg: &self.cfg,
            key,
            sid: &epoch,
            alert_epoch: &epoch,
            token: &token,
            turn_id: id,
            receipt_id: id,
            reason: "atMention",
            prebuilt: "【你的身份】云\n\n",
            include_token: false,
            snapshot: &snapshot,
            memory_store: None,
        })
        .unwrap()
    }

    fn seed_index_record(&self, number: i64) {
        let row = self.history_row(OWNER, number, &format!("location-{number}"));
        let mut messages = vec![row];
        if number == 5 {
            messages.push(self.history_row(OWNER, 6, "lower trail"));
        }
        self.history_seed(
            &format!("source-{number}"),
            json!({"padding":"树".repeat(6_000),"messages":messages}),
        );
        self.sleep(10);
    }
}

fn history_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("〔记录 #"))
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn history_index_keeps_five_distinct_scoped_checkpoints_through_reset_but_not_clear() {
    let mut rig = rig("history-index", rotating(json!({})), |n| {
        Ok(format!("checkpoint-{n}"))
    })
    .await;
    rig.mimic();
    for number in [1, 2, 3, 4, 5, 7] {
        rig.seed_index_record(number);
        rig.turn(&format!("answer-{number}"), "next", answer("yes", 30_000))
            .await;
    }
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 6);
    assert!(checkpoints.iter().all(|c| c["purpose"] == "rotation"));
    rig.reset(false);
    let wake = rig.wake(OWNER, "reset");
    assert!(wake.full);
    let lines = history_rows(&wake.text);
    assert_eq!(
        lines,
        [
            "〔记录 #7–#7｜1970-01-08〕",
            "〔记录 #5–#6｜1970-01-06–1970-01-07〕",
            "〔记录 #4–#4｜1970-01-05〕",
            "〔记录 #3–#3｜1970-01-04〕",
            "〔记录 #2–#2｜1970-01-03〕",
        ]
    );
    assert!(!wake.text.contains("checkpoint-"));
    assert!(history_rows(&rig.wake("group:401", "other").text).is_empty());
    let conn = rig.db();
    conn.execute("UPDATE verbatim_messages SET source='different',text='newbody' WHERE conversation=?1 AND seq=5",[OWNER]).unwrap();
    let partial = rig.wake(OWNER, "partial");
    assert!(partial.text.contains("#6–#6") && partial.text.contains("部分原文不可用"));
    assert!(!partial.text.contains("#5") && !partial.text.contains("newbody"));
    rig.reset(true);
    assert!(history_rows(&rig.wake(OWNER, "cleared").text).is_empty());
}

impl Rig {
    async fn wake_turn(&self, id: &str) -> Value {
        let wake = self.wake(OWNER, id);
        let request = self.request(id, &wake.text);
        let delivery = TurnDelivery {
            briefing: Some(wake.record),
            full_prompt: wake.full_text,
            full_instruction_spans: wake.full_instruction_spans,
            full_material_span: wake.full_material_span,
            prompt: Some(PromptSource::Rendered {
                snapshot: wake.has_snapshot,
                briefing: true,
                history_slot: Some(wake.history_slot),
                material_span: wake.material_span,
                material_tracked: true,
                instruction_spans: wake.instruction_spans,
            }),
            wake_reason: Some("atMention".into()),
            ..Default::default()
        };
        let server = serve(self.model.clone(), vec![answer("yes", 30_000)]);
        let mut turn = Harness::open(&self.context)
            .unwrap()
            .admit_with_delivery(request, delivery)
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(25), turn.wait())
            .await
            .unwrap();
        assert!(result.is_ok(), "{id}: {result:?}");
        server.await.unwrap().remove(0)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn history_index_is_current_on_the_first_request_after_idle_rotation_and_reset() {
    let mut rig = rig("history-index-request", rotating(json!({})), |n| {
        Ok(format!("checkpoint-{n}"))
    })
    .await;
    rig.mimic();
    let mut sent = Vec::new();
    for number in [1, 2, 3, 4, 5, 7] {
        rig.seed_index_record(number);
        sent = texts(&rig.wake_turn(&format!("answer-{number}")).await);
    }
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 6);
    assert!(checkpoints.iter().all(|c| c["purpose"] == "rotation"));
    let expected = [
        "〔记录 #7–#7｜1970-01-08〕",
        "〔记录 #5–#6｜1970-01-06–1970-01-07〕",
        "〔记录 #4–#4｜1970-01-05〕",
        "〔记录 #3–#3｜1970-01-04〕",
        "〔记录 #2–#2｜1970-01-03〕",
    ];
    assert_eq!(history_rows(sent.last().unwrap()), expected);
    assert_eq!(sent.join("\n").matches("【简报节 history】").count(), 1);
    assert!(rig
        .summaries()
        .iter()
        .all(|(_, p)| !p.contains("【简报节 history】")));
    rig.reset(false);
    let sent = texts(&rig.wake_turn("first-after-reset").await);
    assert_eq!(history_rows(sent.last().unwrap()), expected);
    rig.reset(true);
    let sent = texts(&rig.wake_turn("first-after-clear").await);
    assert!(history_rows(&sent.join("\n")).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn history_lookup_wake_distinguishes_exact_messages_from_distilled_memory() {
    let mut rig = rig("history-wake-rule", rotating(json!({})), |_| {
        Ok("ridge".into())
    })
    .await;
    rig.mimic();
    let wake = texts(&rig.wake_turn("first-wake").await).pop().unwrap();
    let rule = wake
        .lines()
        .find(|line| line.starts_with("【记忆检索】"))
        .unwrap();
    for term in [
        "memory_search",
        "directory=true",
        "history_lookup",
        "aroundSeq",
        "qq_get_message_detail",
        "seq",
        "messageId",
    ] {
        assert!(rule.contains(term), "missing retrieval guidance: {term}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn history_index_replay_never_widens_its_budget_or_keeps_hidden_or_cleared_references() {
    let mut rig = rig("history-index-replay", rotating(json!({})), |_| {
        Ok("ridge".into())
    })
    .await;
    rig.mimic();
    rig.seed_index_record(5);
    rig.turn("rotation", "next", answer("yes", 30_000)).await;
    let wake = rig.wake(OWNER, "turn");
    assert!(wake.text.contains("#1–#2"));
    let render = |current, slot: history::index::Slot| {
        let msg = bridge_user_message(
            ChatMessage::user(wake.text.clone()),
            &PromptSource::Rendered {
                snapshot: wake.has_snapshot,
                briefing: true,
                history_slot: Some(slot),
                material_span: wake.material_span,
                material_tracked: true,
                instruction_spans: wake.instruction_spans.clone(),
            },
        );
        filter_model_messages_for(&rig.context, OWNER, 8_000, current, vec![msg]).unwrap()[0]
            .content
            .joined_texts()
            .unwrap()
    };
    let slot = wake.history_slot;
    assert!(history_rows(&render(None, slot)).is_empty());
    assert!(history_rows(&render(
        Some(0),
        history::index::Slot {
            capacity: 1,
            ..slot
        }
    ))
    .is_empty());
    let mut cfg = rig.cfg.clone();
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["location-5"]);
    std::fs::write(rig.root.join("config/config.json"), cfg.to_string()).unwrap();
    let partial = render(Some(0), slot);
    assert!(partial.contains("#2–#2") && partial.contains("部分原文不可用"));
    assert!(!partial.contains("#1"));
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["#1"]);
    std::fs::write(rig.root.join("config/config.json"), cfg.to_string()).unwrap();
    assert!(history_rows(&render(Some(0), slot)).is_empty());
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    crate::social_state::clear_history(&rig.context, OWNER).unwrap();
    assert!(history_rows(&render(Some(0), slot)).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn seam2_compaction_and_idle_rotation_record_dated_events() {
    let rig = rig("compaction-events", rotating(json!({})), |_| {
        Ok(concat!(
            "摘要：管理员和小鲸鱼去海边放了烟花。\n",
            "EVENTS_JSON:[{\"occurredAt\":\"2025-09-15\",\"participants\":[\"8808\",\"小鲸鱼\"],\"summary\":\"去海边放烟花\",\"quote\":\"海边烟花真好看\"}]"
        ).to_string())
    })
    .await;
    rig.seed(1..=5, long_prompt, json!({"captured_usage":{"prompt_tokens":30_000}}));
    rig.sleep(10);
    let _body = rig.turn("compaction-ev-6", "现在回复", answer("好的", 30_000)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "rotation checkpoint expected: {checkpoints:?}");
    assert_eq!(checkpoints[0]["purpose"], "rotation");
    assert_eq!(
        checkpoints[0]["summary"],
        "摘要：管理员和小鲸鱼去海边放了烟花。",
        "EVENTS_JSON metadata must not leak into prose summary"
    );

    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let events = store.for_reader(OWNER).dated_events(Some(OWNER), 10).unwrap();
    assert_eq!(events.len(), 1, "rotation compaction must record dated event: {events:?}");
    assert_eq!(events[0].occurred_at, "2025-09-15");
    assert!(events[0].saved_at > 0);
    assert_eq!(events[0].source_kind, "compaction");
    assert_eq!(events[0].provenance, "inference");
    assert_eq!(events[0].participants, vec!["8808".to_string(), "小鲸鱼".to_string()]);
    assert!(events[0].summary.contains("去海边放烟花"));
    assert!(
        events[0].sources.iter().any(|s| s.conversation == OWNER && s.message_seq.is_none()),
        "compaction event must carry bridge source link: {:?}",
        events[0].sources
    );
}

#[tokio::test(flavor = "current_thread")]
async fn harness_large_context_window_still_checkpoints_before_max_tokens_per_step() {
    let rig = rig(
        "cap-by-max-tokens",
        json!({
            "model": "fake-chat",
            "contextTokens": {"fake-chat": 1_000_000},
            "maxTokens": 160_000,
            "maxSteps": 8,
        }),
        |_| Ok("摘要：已按单步预算触发检查点。".to_string()),
    )
    .await;
    // turn_window = min(1_000_000, 160_000 / 8) = 20_000; turn_limit = 16_400; turn_recent = 3_000.
    // 11 rounds (~1,764 tokens each) exceed 16_400, forcing a budget checkpoint despite 1M contextTokens.
    rig.seed(1..=11, long_prompt, json!({}));
    let body = rig.turn("cap-12", "现在回复", answer("好的", 12)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1, "expected budget checkpoint: {checkpoints:?}");
    assert_eq!(checkpoints[0]["purpose"], "budget");
    assert!(request_tokens(&body) <= 16_400, "{}", request_tokens(&body));
}
