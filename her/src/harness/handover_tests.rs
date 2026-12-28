//! #6: the history budget, summaries and idle rotation of harness turns, on scripted loopback model fixtures and a
//! scripted summariser (the digest's model port); no real model service is contacted.
use super::*;
use crate::harness::budget::{text_tokens, MESSAGE_TOKENS};
use crate::harness::handover::{
    CHAT_LABEL, HANDOVER_TOKENS, PREVIOUS_LABEL, SUMMARY_INPUT_TOKENS, SUMMARY_LABEL,
    SUMMARY_PROMPT,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[path = "extraction_tests.rs"]
mod extraction_tests;
#[path = "idle_tests.rs"]
mod idle_tests;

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
                return serde_json::from_slice(&bytes[split + 4..split + 4 + length])
                    .unwrap_or(Value::Null);
            }
        }
    }
}

/// Answers one request per connection with `responses`, in order, and returns each request body.
fn serve(
    listener: Arc<TcpListener>,
    responses: Vec<String>,
) -> tokio::task::JoinHandle<Vec<Value>> {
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
    hold: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    started: tokio::sync::Notify,
}

impl OneShot for Summariser {
    fn complete_with_usage(&self, system: &str, input: &str) -> Result<(String, u64), ModelError> {
        self.complete(system, input).map(|answer| (answer, 92))
    }

    fn complete(&self, system: &str, input: &str) -> Result<String, ModelError> {
        let count = {
            let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            seen.push((system.to_string(), input.to_string()));
            seen.len()
        };
        self.started.notify_one();
        let held = self.hold.lock().unwrap().take();
        if let Some(release) = held {
            release
                .recv_timeout(Duration::from_secs(15))
                .expect("scripted worker not released");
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
    alerts: tokio::task::JoinHandle<()>,
    summariser: Arc<Summariser>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.alerts.abort();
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
    // Owner alerts can arrive after assembly. Keep them off the scripted
    // model stream even when a control deliberately withholds a section.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let onebot = format!("http://{}", listener.local_addr().unwrap());
    let alerts = tokio::spawn(async move {
        let body = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _request = read_body(&mut socket).await;
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let cfg =
        json!({"ownerQQ":8808, "consoleToken":"synthetic-console-token-6", "harness":harness});
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("config/harness-api-key"), "synthetic-model-key-6").unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({"dsh":endpoint,"model":endpoint,"onebot":onebot}).to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap_or_else(|_| panic!("fixture context"));
    let summariser = Arc::new(Summariser {
        seen: std::sync::Mutex::new(Vec::new()),
        answer: Box::new(answer),
        hold: std::sync::Mutex::new(None),
        started: tokio::sync::Notify::new(),
    });
    install_test_model(&context, Job::Digest, summariser.clone());
    let token = crate::social_state::ensure_or_rotate(&context, OWNER, false)
        .unwrap_or_else(|_| panic!("fixture authority"));
    let generation = crate::send_outbox::token_epoch(&token);
    Rig {
        root,
        context,
        generation,
        cfg,
        deadline: Duration::from_secs(20),
        model,
        alerts,
        summariser,
    }
}

impl Rig {
    /// Re-reads the conversation's generation after a stopped turn: a stop revokes the admitted token
    /// (`harness.rs`, the cancel path calls `Tools::revoke`), and the generation is that token's epoch.
    fn renew_generation(&mut self) {
        let token = crate::social_state::token(&self.context, OWNER)
            .unwrap()
            .unwrap();
        self.generation = crate::send_outbox::token_epoch(&token);
    }

    fn request(&self, id: &str, prompt: &str) -> TurnRequest {
        let mode = Tools::current_mode(&self.context).unwrap_or_else(|_| panic!("fixture request"));
        TurnRequest {
            id: id.into(),
            conversation: OWNER.into(),
            generation: self.generation.clone(),
            prompt: prompt.into(),
            media: Vec::new(),
            profile: if mode == crate::config::Mode::Mimic {
                MIMIC_PROFILE
            } else {
                "closed-agent"
            }
            .into(),
            route: ModelRoute::from_runtime(&self.context, &self.cfg)
                .unwrap_or_else(|_| panic!("fixture request")),
            deadline: self.deadline,
            tools: Tools::capture(&self.context, &self.cfg, mode, OWNER, &self.generation)
                .unwrap_or_else(|_| panic!("fixture request")),
            limits: Limits::from_config(&self.cfg).with_retry_unit(Duration::from_millis(1)),
        }
    }

    async fn stall(
        &self,
        cancel: Arc<AtomicBool>,
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::task::JoinHandle<Result<bool, crate::digest::DigestError>>,
    ) {
        let (release, rx) = std::sync::mpsc::channel();
        *self.summariser.hold.lock().unwrap() = Some(rx);
        let context = self.context.clone();
        let worker = tokio::task::spawn_blocking(move || {
            crate::digest::prepare_checkpoint(&context, OWNER, &cancel)
        });
        tokio::time::timeout(Duration::from_secs(15), self.summariser.started.notified())
            .await
            .unwrap();
        (release, worker)
    }

    fn prepare(&self) -> Result<bool, crate::digest::DigestError> {
        crate::digest::prepare_checkpoint(&self.context, OWNER, &AtomicBool::new(false))
    }

    fn admit(&self, id: &str, prompt: &str) -> Turn {
        Harness::open(&self.context)
            .unwrap_or_else(|_| panic!("fixture turn"))
            .admit(self.request(id, prompt))
            .unwrap_or_else(|_| panic!("fixture turn"))
    }

    /// One turn that the model answers with `reply`; returns the request the model received.
    async fn turn(&self, id: &str, prompt: &str, reply: String) -> Value {
        let server = serve(self.model.clone(), vec![reply]);
        let mut turn = self.admit(id, prompt);
        let result = tokio::time::timeout(Duration::from_secs(15), turn.wait())
            .await
            .expect("the turn did not end");
        assert!(result.is_ok(), "fixture turn failed");
        server
            .await
            .unwrap_or_else(|_| panic!("fixture turn"))
            .remove(0)
    }

    /// Completed past turns written straight to storage: prompt `prompt(i)`, answer `好的{i}`, and `raw` as each
    /// answer's provider record.
    fn seed(
        &self,
        rounds: std::ops::RangeInclusive<usize>,
        prompt: impl Fn(usize) -> String,
        raw: Value,
    ) {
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
            store
                .finish(&request.id, &Status::Completed(text), Some(&event))
                .unwrap();
        }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("data/conversations.db"))
            .unwrap_or_else(|_| panic!("fixture store"))
    }

    /// The payload of each event of `kind`, in order.
    fn events(&self, kind: &str) -> Vec<Value> {
        let db = self.db();
        let mut statement = db
            .prepare("SELECT payload FROM events WHERE kind = ?1 ORDER BY seq")
            .unwrap_or_else(|_| panic!("fixture store"));
        let rows = statement
            .query_map([kind], |r| r.get::<_, String>(0))
            .unwrap_or_else(|_| panic!("fixture store"))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|_| panic!("fixture store"));
        rows.iter()
            .map(|payload| {
                serde_json::from_str(payload).unwrap_or_else(|_| panic!("fixture store"))
            })
            .collect()
    }

    /// A failed attempt cannot be repeated on an unchanged conversation.
    /// Simulate a later completed round after the worker has relinquished it.
    fn resume_after_failed_reading(&self) {
        assert_eq!(self.prepare(), Ok(false), "a quiet session must not resubmit");
        self.history_seed("later-activity", json!({"messages":[]}));
        self.sleep(10);
    }

    /// Advance the simulated idle interval for completed turns and preparation receipts.
    fn sleep(&self, minutes: i64) {
        let db = self.db();
        let elapsed = minutes * 60_000;
        db.execute(
            "UPDATE turns SET ended_ms = ended_ms - ?1 WHERE ended_ms IS NOT NULL",
            [elapsed],
        )
        .unwrap();
        if db.table_exists(None, "checkpoint_attempts").unwrap() {
            db.execute("UPDATE checkpoint_attempts SET at_ms=at_ms-?1", [elapsed]).unwrap();
        }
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
        self.summariser
            .seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_an_admission_without_a_candidate_never_starts_inference_or_advances_coverage() {
    let rig = rig("absent", window_40k(), |_| Ok("must not be called".into())).await;
    rig.seed(1..=19, long_prompt, json!({}));
    let body = rig
        .turn("cold", "latest correction", answer("done", 12))
        .await;
    assert!(
        rig.summaries().is_empty(),
        "a foreground turn ran the summariser"
    );
    assert!(rig.events("checkpoint").is_empty());
    assert!(contains(&texts(&body), "第19轮"));
    assert_eq!(texts(&body).last().unwrap(), "latest correction");
    let reopened = store::Store::open(&rig.context).unwrap();
    let history = reopened.admit(&rig.request("next", "again")).unwrap();
    assert_eq!(history.rounds.len(), 20);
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
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        })
        .collect()
}

/// The estimated tokens of a delivered text-only request (`budget::estimate` of its messages).
fn request_tokens(body: &Value) -> u64 {
    texts(body)
        .iter()
        .map(|text| MESSAGE_TOKENS + text_tokens(text))
        .sum()
}

fn contains(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|text| text.contains(needle))
}

/// A window of 40000 on the one `harness.model` route: a budget of 32800, 6000 kept verbatim by a budget checkpoint.
fn window_40k() -> Value {
    json!({"model":"fake-chat","contextTokens":{"fake-chat":40_000}})
}

// Leave 11,904 tokens for the Mimic prompt and tool menu after reserving output.
// The seeded round fits the 15,200-token soft threshold but not the shared window.
fn projection_window() -> Value {
    json!({
        "model":"fake-chat",
        "contextTokens":{"fake-chat":16_000},
        "historyShare":0.95,
        "summaries":false
    })
}

const PROJECTION_HISTORY_TOKENS: usize = 12_500;

#[tokio::test(flavor = "current_thread")]
async fn capacity_pressure_rounds_share_before_testing_the_exact_boundary() {
    // The implicit 64k route with 400 thousandths has 25,600 tokens.
    // Three messages use 12 framing tokens, "好的1" uses 3 and "now!" uses 1.
    // The remaining 25,584 tokens hold exactly 102,336 ASCII characters.
    for (share, chars, expected) in [
        (0.40049, 102_336, false),
        (0.40049, 102_337, true),
        (0.40051, 102_337, false),
    ] {
        let cfg = json!({"model":"fake-chat","historyShare":share,"maxSteps":8,"maxTokens":20_000});
        let rig = rig("pressure-edge", cfg, |_| Ok("accepted handover".into())).await;
        rig.seed(1..=1, |_| "x".repeat(chars), json!({}));
        let mut request = rig.request("edge", "now!");
        request.tools = Tools::empty();
        let server = serve(rig.model.clone(), vec![answer("done", 12)]);
        let mut turn = Harness::open(&rig.context).unwrap().admit(request).unwrap();
        assert_eq!(turn.wait().await, Ok("done".into()));
        let body = server.await.unwrap().remove(0);
        assert_eq!(
            rig.events("model_attempt_started").last().unwrap()["omittedRounds"],
            usize::from(expected),
            "{share} at {chars}"
        );
        assert!(rig.events("checkpoint").is_empty());
        assert!(rig.summaries().is_empty());
        assert_eq!(contains(&texts(&body), &"x".repeat(80)), !expected);
        assert_eq!(texts(&body).last().map(String::as_str), Some("now!"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_history_over_the_budget_is_summarised_and_its_newest_rounds_kept_verbatim(
) {
    let mut harness = window_40k();
    // Exercise pressure at 32,800 while allowing room for the tool menu.
    harness["routes"] = json!([{"id":"fake-chat","model":"fake-chat","maxInputTokens":40_000}]);
    let rig = rig("budget", harness, |_| {
        Ok("甲和乙约好周六一起爬山。".to_string())
    })
    .await;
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
    assert_eq!(rig.prepare(), Ok(true));
    assert!(
        rig.events("checkpoint").is_empty(),
        "preparation is not adoption"
    );
    assert_eq!(
        rig.prepare(),
        Ok(false),
        "a ready candidate coalesces further work"
    );
    let body = rig.turn("budget-21", "再回复", answer("好的", 12)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(
        checkpoints.len(),
        1,
        "one budget checkpoint: {checkpoints:?}"
    );
    assert_eq!(checkpoints[0]["purpose"], "budget");
    assert_eq!(checkpoints[0]["summary"], "甲和乙约好周六一起爬山。");
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, SUMMARY_PROMPT);
    let input = &seen[0].1;
    assert!(input.starts_with(CHAT_LABEL), "no earlier summary");
    assert!(
        input.contains("第1轮 "),
        "summary omitted the earliest uncovered round"
    );
    assert!(input.contains("第13轮 ") && !input.contains("第14轮 "));
    let covered: i64 = rig
        .db()
        .query_row(
            "SELECT seq FROM events WHERE turn_id='seed-13' AND kind='assistant'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        checkpoints[0]["through"], covered,
        "coverage stops at the last complete input"
    );
    assert!(
        text_tokens(input) <= SUMMARY_INPUT_TOKENS,
        "the summary request is bounded: {}",
        text_tokens(input)
    );
    assert!(
        !input.contains("Tool session"),
        "the system instruction is never summarised"
    );
    let texts = texts(&body);
    assert_eq!(
        body["messages"][0]["role"], "system",
        "the system instruction stays first"
    );
    assert!(
        texts[1].starts_with(SUMMARY_LABEL) && texts[1].contains("甲和乙约好周六一起爬山。"),
        "{}",
        texts[1]
    );
    for kept in ["第17轮", "第18轮", "现在回复", "第20轮"] {
        assert!(contains(&texts, kept), "{kept} is kept verbatim");
    }
    assert!(
        !contains(&texts, "第13轮"),
        "a summarised round is not replayed"
    );
    assert!(contains(&texts, "第14轮") && contains(&texts, "第16轮"));
    assert_eq!(
        texts.last().map(String::as_str),
        Some("再回复"),
        "the owner's latest message stays last"
    );
    assert!(request_tokens(&body) <= 32_800, "{}", request_tokens(&body));
    assert_eq!(rig.records("history-checkpoint").len(), 1);
    // The next turn replays the summary and every round after the checkpoint, without asking again.
    let next = rig.turn("budget-22", "又回复", answer("好", 12)).await;
    assert_eq!(
        rig.summaries().len(),
        1,
        "a history within the budget is not summarised again"
    );
    let texts = self::texts(&next);
    assert!(texts[1].starts_with(SUMMARY_LABEL));
    assert!(
        contains(&texts, "第17轮") && contains(&texts, "再回复"),
        "the rounds after the checkpoint are replayed"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_summary_with_new_ai_wording_never_advances_coverage() {
    let rig = rig("wording", window_40k(), |_| {
        Ok("作为AI，我记得周六爬山。".to_string())
    })
    .await;
    rig.seed(1..=19, long_prompt, json!({}));
    assert_eq!(
        rig.prepare(),
        Err(crate::digest::DigestError::Output("wording"))
    );
    let body = rig.turn("wording-20", "现在回复", answer("好的", 12)).await;
    assert!(rig.events("checkpoint").is_empty());
    let lines = texts(&body);
    assert!(
        !contains(&lines, "作为AI") && !lines.iter().any(|text| text.starts_with(SUMMARY_LABEL))
    );
    assert!(contains(&lines, "第19轮"));
    assert_eq!(rig.records("summary-failed").len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_stopped_preparation_has_no_late_checkpoint_or_turn_effects() {
    let rig = rig("mid-summary", window_40k(), |n| {
        Ok(format!("第{n}次摘要：周六爬山。"))
    })
    .await;
    rig.seed(1..=19, long_prompt, json!({}));
    let users = rig.events("user").len();
    let cancel = Arc::new(AtomicBool::new(false));
    let (release, worker) = rig.stall(cancel.clone()).await;
    assert_eq!(
        rig.prepare(),
        Ok(false),
        "a second producer must not submit a second reading"
    );
    cancel.store(true, Ordering::SeqCst);
    release.send(()).unwrap();
    assert_eq!(
        worker.await.unwrap(),
        Err(crate::digest::DigestError::CancelledAt("cancelled:hold"))
    );
    let body = rig.turn("mid-summary-21", "再回复", answer("好", 12)).await;
    assert!(rig.events("checkpoint").is_empty());
    assert_eq!(rig.summaries().len(), 1);
    assert_eq!(rig.events("user").len(), users + 1);
    assert!(texts(&body)
        .iter()
        .all(|text| !text.starts_with(SUMMARY_LABEL)));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_turn_left_running_by_a_crash_is_resolved_and_the_next_turn_in_its_generation_summarises(
) {
    let rig = rig("crash-mid-summary", window_40k(), |n| {
        Ok(format!("第{n}次摘要：周六爬山。"))
    })
    .await;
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
    assert!(
        rig.events("checkpoint").is_empty(),
        "a crash mid-summary writes no checkpoint"
    );
    crate::harness::resolve_interrupted(&rig.context, "crash-20").unwrap();
    assert_eq!(rig.prepare(), Ok(true));
    let body = rig.turn("crash-next", "再回复", answer("好", 12)).await;
    assert_eq!(
        rig.summaries().len(),
        1,
        "the worker can resume once the interrupted turn has settled"
    );
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0]["summary"], "第1次摘要：周六爬山。");
    assert!(texts(&body)
        .iter()
        .any(|text| text.starts_with(SUMMARY_LABEL)));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_slow_preparation_never_uses_the_turn_deadline_and_preserves_appends() {
    let mut rig = rig(
        "summary-deadline",
        window_40k(),
        |_| Ok("继续爬山。".into()),
    )
    .await;
    rig.seed(1..=19, long_prompt, json!({}));
    let token = crate::social_state::token(&rig.context, OWNER).unwrap();
    let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
    rig.deadline = Duration::from_secs(4);
    let body = rig
        .turn("held-arrival", "latest correction", answer("settled", 12))
        .await;
    assert_eq!(
        crate::social_state::token(&rig.context, OWNER).unwrap(),
        token
    );
    assert!(rig.events("checkpoint").is_empty() && rig.summaries().len() == 1);
    assert!(!contains(&texts(&body), SUMMARY_LABEL));
    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap(), Ok(true));
    let next = rig.turn("after-release", "now", answer("done", 12)).await;
    let lines = texts(&next);
    assert!(contains(&lines, "latest correction") && contains(&lines, "settled"));
    assert!(contains(&lines, "继续爬山。"));
    assert_eq!(rig.events("checkpoint").len(), 1);
    assert_eq!(rig.events("model_attempt_started").len(), 21);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_a_short_turn_deadline_does_not_start_a_replacement_summary() {
    let mut rig = rig("summary-passed-bound", window_40k(), |_| {
        panic!("foreground extraction")
    })
    .await;
    rig.seed(1..=19, long_prompt, json!({}));
    rig.deadline = Duration::from_secs(4);
    let body = rig
        .turn("summary-passed-20", "现在回复", answer("好", 12))
        .await;
    assert!(rig.summaries().is_empty());
    assert!(rig.events("checkpoint").is_empty() && rig.events("checkpoint_failed").is_empty());
    assert!(!contains(&texts(&body), SUMMARY_LABEL));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_summary_text_only_facts_from_before_tools_are_summarised_on_an_unchanged_schema() {
    let rig = rig(
        "v1",
        json!({"model":"fake-chat","contextTokens":{"fake-chat":16_000},"historyShare":0.1}),
        |_| Ok("旧的约定还在。".to_string()),
    )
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
    for (kind, payload) in [
        ("user", json!({"text":"旧的消息"})),
        ("assistant", json!({"text":"旧的回答","raw":{}})),
    ] {
        db.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('v1-session','v1-turn',?1,?2,1)",
            rusqlite::params![kind, payload.to_string()],
        )
        .unwrap();
    }
    rig.seed(
        1..=1,
        |i| format!("第{i}轮 {}", "y".repeat(12_000)),
        json!({}),
    );
    assert_eq!(rig.prepare(), Ok(true));
    let body = rig.turn("v1-next", "现在回复", answer("好的", 12)).await;
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1, "the history over the budget is summarised");
    assert!(
        seen[0].1.contains("〔对方〕旧的消息") && seen[0].1.contains("〔我〕旧的回答"),
        "old text-only facts are summarised"
    );
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        version,
        store::SCHEMA_VERSION,
        "checkpoints need no schema change"
    );
    assert!(texts(&body)[1].starts_with(SUMMARY_LABEL));
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_refits_history_for_shared_and_independent_fallback_limits() {
    // All three rounds fit both soft thresholds. The second route has 16k
    // available for input under either contract, even with a larger output cap.
    for (input, output) in [(None, 16_000), (Some(16_000), 32_000)] {
        let harness = json!({"routes":[{"id":"a","model":"model-a"},
            {"id":"b","model":"model-b","maxInputTokens":input,"maxOutputTokens":output}],
            "contextTokens":{"a":64_000,"b":32_000}});
        let rig = rig("failover", harness, |_| Ok("unexpected summary".into())).await;
        rig.seed(
            1..=3,
            |i| {
                format!(
                    "第{i}轮 {}",
                    "y".repeat(if i == 3 { 4_000 } else { 40_000 })
                )
            },
            json!({}),
        );
        let server = serve(rig.model.clone(), vec![status(500), answer("from b", 12)]);
        let mut turn = rig.admit("failover-4", "改用中文");
        let result = tokio::time::timeout(Duration::from_secs(15), turn.wait())
            .await
            .unwrap();
        assert_eq!(
            result,
            Ok("from b".to_string()),
            "independent limit {input:?}"
        );
        let requests = server.await.unwrap();
        assert!(contains(&texts(&requests[0]), "第1轮"));
        let to_b = texts(&requests[1]);
        assert!(!contains(&to_b, "第1轮"));
        assert!(contains(&to_b, "第3轮") && contains(&to_b, "好的3"));
        assert_eq!(to_b.last().map(String::as_str), Some("改用中文"));
        assert_eq!(requests[1]["max_tokens"], output);
        assert!(
            requests[1].to_string().len() < 64_000,
            "entire body must fit, including tools"
        );
        assert!(
            rig.events("checkpoint").is_empty(),
            "request fitting must not advance the checkpoint"
        );
        assert!(rig.summaries().is_empty());
        assert!(rig.events("user")[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("第1轮"));
    }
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
async fn harness_idle_rotation_a_long_conversation_stays_inside_its_budget_and_rotates_once_after_idle(
) {
    let harness = rotating(json!({"contextTokens":{"fake-chat":40_000}}));
    let rig = rig("long", harness, |n| {
        Ok(format!("第{n}份摘要：甲和乙约好周六爬山。"))
    })
    .await;
    let mut bodies = Vec::new();
    for n in 1..=24 {
        if n == 20 {
            assert_eq!(rig.prepare(), Ok(true));
        }
        // Every answer reports 30000 input tokens, over the cap: only the idle time decides.
        let body = rig
            .turn(
                &format!("long-{n}"),
                &long_prompt(n),
                answer(&format!("好的{n}"), 30_000),
            )
            .await;
        assert!(
            request_tokens(&body) <= 32_800,
            "request {n} stays inside the budget: {}",
            request_tokens(&body)
        );
        bodies.push(body);
    }
    let checkpoints = rig.events("checkpoint");
    assert_eq!(
        checkpoints.len(),
        1,
        "one budget checkpoint in 24 back-to-back turns: {checkpoints:?}"
    );
    assert_eq!(
        checkpoints[0]["purpose"], "budget",
        "turns in quick succession never rotate"
    );
    assert!(
        texts(&bodies[19])[1].starts_with(SUMMARY_LABEL),
        "turn 20 adopts the prepared summary"
    );
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    let rotated = rig
        .turn("long-25", &long_prompt(25), answer("好的25", 30_000))
        .await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 2, "{checkpoints:?}");
    assert_eq!(checkpoints[1]["purpose"], "rotation");
    assert_eq!(checkpoints[1]["summary"], "第2份摘要：甲和乙约好周六爬山。");
    let texts = texts(&rotated);
    assert!(
        texts[1].starts_with(SUMMARY_LABEL) && texts[1].contains("第2份摘要"),
        "{}",
        texts[1]
    );
    let handover = &texts[2..texts.len() - 1];
    assert!(
        contains(handover, "第23轮") && contains(handover, "第24轮"),
        "the newest rounds are handed over verbatim"
    );
    assert!(
        !contains(&texts, "第22轮"),
        "older rounds are in the summary"
    );
    let handover_tokens: u64 = handover
        .iter()
        .map(|text| MESSAGE_TOKENS + text_tokens(text))
        .sum();
    assert!(handover_tokens <= HANDOVER_TOKENS, "{handover_tokens}");
    let seen = rig.summaries();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].1.starts_with(PREVIOUS_LABEL) && seen[1].1.contains("第1份摘要"),
        "the rotation's summary folds in the earlier one"
    );
    assert_eq!(rig.records("history-checkpoint").len(), 2);
    // The next turn comes soon after: the session does not rotate again.
    let after = rig
        .turn("long-26", &long_prompt(26), answer("好的26", 30_000))
        .await;
    assert_eq!(
        rig.events("checkpoint").len(),
        2,
        "the session rotates once"
    );
    assert_eq!(rig.summaries().len(), 2);
    assert!(contains(&self::texts(&after), "第25轮"));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_idle_rotation_a_failed_summary_leaves_the_session_unrotated_and_is_recorded() {
    let rig = rig("rotation-failed", rotating(json!({})), |_| {
        Err(ModelError("timeout"))
    })
    .await;
    rig.seed(
        1..=5,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":30_000}}),
    );
    rig.sleep(10);
    assert_eq!(
        rig.prepare(),
        Err(crate::digest::DigestError::Model("timeout"))
    );
    let body = rig
        .turn("rotation-failed-6", "现在回复", answer("好的", 30_000))
        .await;
    assert_eq!(
        rig.summaries().len(),
        1,
        "the rotation asked for one summary"
    );
    assert!(
        rig.events("checkpoint_failed").is_empty(),
        "a background failure is not a turn event"
    );
    assert!(
        rig.events("checkpoint").is_empty(),
        "a failed summary never rotates the session"
    );
    let texts = texts(&body);
    for n in 1..=5 {
        assert!(
            contains(&texts, &format!("第{n}轮")),
            "round {n} is still replayed"
        );
    }
    assert_eq!(rig.records("summary-failed").len(), 1);
    rig.turn("rotation-failed-7", "再回复", answer("好", 30_000))
        .await;
    assert_eq!(
        rig.summaries().len(),
        1,
        "a turn soon after does not try again"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn harness_idle_rotation_without_summaries_preserves_coverage_and_relies_on_request_fitting()
{
    let rig = rig(
        "rotation-plain",
        rotating(json!({"summaries":false})),
        |_| Ok("never asked".to_string()),
    )
    .await;
    rig.seed(
        1..=5,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":30_000}}),
    );
    // Due one minute before the 5-minute cache life runs out: 3 minutes asleep is not yet due.
    rig.sleep(3);
    let early = rig
        .turn("rotation-plain-6", "现在回复", answer("好的", 30_000))
        .await;
    assert!(
        rig.events("checkpoint").is_empty(),
        "three minutes asleep does not rotate"
    );
    assert!(contains(&texts(&early), "第1轮 "));
    rig.sleep(4);
    assert_eq!(rig.prepare(), Ok(false));
    let body = rig
        .turn("rotation-plain-7", "再回复", answer("好", 30_000))
        .await;
    assert!(rig.events("checkpoint").is_empty());
    assert!(rig.summaries().is_empty());
    let lines = texts(&body);
    assert!(!contains(&lines, SUMMARY_LABEL));
    assert!(contains(&lines, "第1轮") && contains(&lines, "第5轮"));
}

#[tokio::test(flavor = "current_thread")]
async fn transcript_filters_owned_content_before_blacklisting_and_preserves_quoted_headings() {
    let mut rig = rig(
        "protected-summary",
        json!({"model":"fake-chat","contextTokens":{"fake-chat":16_000},"historyShare":0.1}),
        |_| Ok("周末去爬山".into()),
    )
    .await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["简报节"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let store = store::Store::open(&rig.context).unwrap();
    let quoted = "普通原文\n【人设】只是引文\n山顶留影";
    let chat = crate::chat::build_prompt("private instructions", false, None, quoted, "");
    let rule = crate::rules::ADMIT_AI_INSTRUCTION;
    let row = rig.history_row(OWNER, 1, "周末去爬山");
    let packet = json!({"messages":[row]});
    let rendered = format!("【替换简报节 impressions】\nPRIVATE_IMPRESSION\n\n【简报节 rules】\nPRIVATE_POLICY\n\n【此刻状态】\n{rule}\n\n【本次消息快照】\n{packet}\nPRIVATE_GUIDANCE");
    let pos = rendered.find(rule).unwrap();
    let messages = [
        ("ordinary-chat", quoted, PromptSource::Chat(chat)),
        (
            "projected-wake",
            &rendered,
            PromptSource::Rendered {
                briefing: true,
                snapshot: true,
                history_slot: None,
                material_tracked: true,
                material_span: None,
                instruction_spans: vec![(pos, pos + rule.len())],
            },
        ),
    ];
    for (id, raw, source) in messages {
        let request = rig.request(id, raw);
        let mut user = bridge_user_message(request.user_message(), &source);
        store
            .admit_with_briefing(&request, &mut user, None, None)
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        let reply = "山".repeat(3000);
        let event = Event::Assistant {
            text: reply.clone(),
            raw: json!({}),
            message: ChatMessage::assistant(reply),
        };
        store
            .finish(id, &Status::Completed("ok".into()), Some(&event))
            .unwrap();
    }
    assert_eq!(rig.prepare(), Ok(true));
    rig.turn("after-protected", "继续", answer("好", 12)).await;
    let summaries = rig.summaries();
    assert_eq!(summaries.len(), 1);
    let text = &summaries[0].1;
    for protected in [
        "PRIVATE_IMPRESSION",
        "PRIVATE_POLICY",
        "PRIVATE_GUIDANCE",
        rule,
        "private instructions",
    ] {
        assert!(
            !text.contains(protected),
            "protected field reached the summarizer: {protected}"
        );
    }
    assert!(text.contains(quoted) && text.contains("周末去爬山"));
}

#[tokio::test]
async fn w2_material_masks_multiline_cards_before_formatting_for_owner_and_group_replay() {
    for (key, person) in [(OWNER, "8808"), ("group:401", "42")] {
        let mut rig = rig("card-lines", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["orchard\nnectar"]);
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        if key != OWNER {
            crate::social_state::ensure_or_rotate(&rig.context, key, false).unwrap();
            crate::conversation_state::update_raw(&rig.context,|doc| {
                doc["conversations"][key]["unread"]=json!([{"seq":1,"sender":"Elm","userId":person,"text":"tea","time":1,"isSelf":false}]);
                Ok(())
            }).unwrap();
        }
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        for line in ["visible orchard", "nectar preserved"] {
            store
                .correct_card_line(person, key, None, line, Some("owner:console"))
                .unwrap();
        }
        assert!(store
            .for_reader(key)
            .visible_card_for_person(person, Some(key))
            .unwrap()
            .unwrap()
            .version
            .summary
            .contains("orchard\nnectar"));
        drop(store);
        for _ in 0..2 {
            let body = rig.model_wake(key).await.join("\n");
            assert!(body.contains("visible") && body.contains("preserved"));
            assert!(
                !body.contains("orchard") && !body.contains("nectar"),
                "formatted card bypassed a multiline literal"
            );
        }
    }
}

#[tokio::test]
async fn w2_material_relationship_boundary_mask_cannot_replay_a_corrected_card() {
    let mut rig = rig("crossing-card", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let prior = format!("old orchard {}", "long card ".repeat(12));
    let corrected = "new garden";
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line("8808", OWNER, None, prior.trim(), Some("owner:console"))
        .unwrap();
    let mut wake = rig.wake(OWNER, "crossing-card");
    assert!(wake.full && wake.material_span.is_none());
    assert_eq!(wake.relationships.len(), 1);
    let start = wake.relationships[0].start;
    let heading = "【简报节 impressions】";
    assert!(wake.text[start..].starts_with(heading));
    let prefix = format!("{}\n\n", "ordinary words ".repeat(5));
    wake.text.insert_str(start, &prefix);
    for (s, e) in &mut wake.instruction_spans {
        if *s >= start {
            *s += prefix.len();
            *e += prefix.len();
        }
    }
    wake.relationships[0].start += prefix.len();
    wake.relationships[0].end += prefix.len();
    rig.cfg["gateway"]["accessToken"] = json!(format!("{prefix}{heading}"));
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let request = rig.request("crossing-card", &wake.text);
    assert_ne!(request.route.redact(&wake.text), wake.text);
    let mut full =
        RenderedProjection::tracked(wake.text.clone(), wake.instruction_spans.clone(), None);
    full.relationships.clone_from(&wake.relationships);
    let delivery = TurnDelivery {
        briefing: Some(wake.record),
        prompt: Some(PromptSource::Rendered {
            snapshot: wake.has_snapshot,
            briefing: true,
            history_slot: Some(wake.history_slot),
            material_span: None,
            material_tracked: true,
            instruction_spans: wake.instruction_spans,
        }),
        material_fit: Some(wake.material_fit),
        relationships: wake.relationships,
        ..Default::default()
    };
    let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    turn.wait().await.unwrap();
    let submitted = texts(&server.await.unwrap()[0]).join("\n");
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line(
            "8808",
            OWNER,
            Some(prior.trim()),
            corrected,
            Some("owner:console"),
        )
        .unwrap();
    let replay = rig.model_wake(OWNER).await.join("\n");
    assert!(replay.contains(corrected));
    assert!(
        !replay.contains("old orchard"),
        "part of the superseded card survived replay"
    );
    assert!(submitted.contains(LEGACY_MATERIAL_GAP));
    let route = rig.request("check", "").route;
    assert!(full.transformed(|s| route.redact(s)).is_none());
    assert_eq!(rig.events("wake_briefing_confirmed").len(), 1);
}

#[tokio::test]
async fn w2_material_relationship_end_prefix_collision_and_in_section_masking() {
    // 1) End-boundary crossing must withhold the projection.
    {
        let mut rig = rig("crossing-card-end", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        let prior = "end boundary orchard card";
        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line("8808", OWNER, None, prior, Some("owner:console"))
            .unwrap();
        let wake = rig.wake(OWNER, "crossing-card-end");
        assert!(wake.full && wake.material_span.is_none());
        assert_eq!(wake.relationships.len(), 1);
        let rel_end = wake.relationships[0].end;
        let tail_start = wake.text[..rel_end]
            .rfind(prior)
            .expect("prior card inside relationship span");
        let after_end = wake.text[rel_end..].lines().next().unwrap_or("");
        assert!(!after_end.is_empty());
        let crossing = format!("{}{}", &wake.text[tail_start..rel_end], after_end);
        rig.cfg["gateway"]["accessToken"] = json!(crossing);
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        let request = rig.request("crossing-card-end", &wake.text);
        assert_ne!(request.route.redact(&wake.text), wake.text);
        let mut full =
            RenderedProjection::tracked(wake.text.clone(), wake.instruction_spans.clone(), None);
        full.relationships.clone_from(&wake.relationships);
        let route = rig.request("check-end", "").route;
        assert!(
            full.transformed(|s| route.redact(s)).is_none(),
            "end-boundary crossing must fail closed"
        );
    }

    // 2) Replacement-prefix collision (`[` before `section.start` with `[REDACTED]`).
    {
        let mut rig = rig("prefix-collision", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line("8808", OWNER, None, "collision card", Some("owner:console"))
            .unwrap();
        let mut wake = rig.wake(OWNER, "prefix-collision");
        assert_eq!(wake.relationships.len(), 1);
        let start = wake.relationships[0].start;
        let heading = "【简报节 impressions】";
        assert!(wake.text[start..].starts_with(heading));
        wake.text.insert(start, '[');
        for (s, e) in &mut wake.instruction_spans {
            if *s >= start {
                *s += 1;
                *e += 1;
            }
        }
        wake.relationships[0].start += 1;
        wake.relationships[0].end += 1;
        rig.cfg["gateway"]["accessToken"] = json!(format!("[{heading}"));
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        let mut full =
            RenderedProjection::tracked(wake.text.clone(), wake.instruction_spans.clone(), None);
        full.relationships.clone_from(&wake.relationships);
        let route = rig.request("check-prefix", "").route;
        assert!(
            full.transformed(|s| route.redact(s)).is_none(),
            "replacement prefix collision must not pass boundary check"
        );
    }

    // 3) Valid strictly-in-section masking remaps offsets and replays cleanly after correction.
    {
        let mut rig = rig("in-section-mask", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        let secret = "in-section-cred-alpha-999";
        let prior = format!("old orchard {secret} tail");
        let corrected = "new garden";
        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line("8808", OWNER, None, &prior, Some("owner:console"))
            .unwrap();
        let wake = rig.wake(OWNER, "in-section-mask");
        assert!(wake.full && wake.material_span.is_none());
        assert_eq!(wake.relationships.len(), 1);
        let mut request = rig.request("in-section-mask", &wake.text);
        request.route.credentials.push(secret.to_string());
        let mut full =
            RenderedProjection::tracked(wake.text.clone(), wake.instruction_spans.clone(), None);
        full.relationships.clone_from(&wake.relationships);
        let transformed = full
            .transformed(|s| request.route.redact(s))
            .expect("strictly interior mask must succeed");
        assert_eq!(transformed.relationships.len(), 1);
        let rel = &transformed.relationships[0];
        assert!(transformed.text[rel.start..rel.end].contains("[REDACTED]"));
        assert!(!transformed.text[rel.start..rel.end].contains(secret));

        let delivery = TurnDelivery {
            briefing: Some(wake.record),
            prompt: Some(PromptSource::Rendered {
                snapshot: wake.has_snapshot,
                briefing: true,
                history_slot: Some(wake.history_slot),
                material_span: None,
                material_tracked: true,
                instruction_spans: wake.instruction_spans,
            }),
            material_fit: Some(wake.material_fit),
            relationships: wake.relationships,
            ..Default::default()
        };
        let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
        let mut turn = Harness::open(&rig.context)
            .unwrap()
            .admit_with_delivery(request, delivery)
            .unwrap();
        turn.wait().await.unwrap();
        let submitted = texts(&server.await.unwrap()[0]).join("\n");
        assert!(!submitted.contains(LEGACY_MATERIAL_GAP));
        assert!(submitted.contains("[REDACTED]"));

        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line(
                "8808",
                OWNER,
                Some(&prior),
                corrected,
                Some("owner:console"),
            )
            .unwrap();
        let replay = rig.model_wake(OWNER).await.join("\n");
        assert!(replay.contains(corrected));
        assert!(!replay.contains("old orchard"));
        assert!(!replay.contains(secret));
    }
}

#[tokio::test]
async fn w2_material_ambiguous_mask_drops_the_dependent_directory_and_relationships() {
    use crate::briefing_delivery as receipt;
    use sha2::{Digest, Sha256};
    // A relationship revision can independently fail verification. Include a
    // plain identity section so that check cannot hide a false installation.
    for section in ["identity", "impressions"] {
        let mut rig = rig("crossing-header", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        let edge = "preSleepWaitRemainingMs=0\n\n";
        rig.cfg["gateway"]["accessToken"] = json!(format!("{edge}【记忆】"));
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        let card_hash = format!("{:x}", Sha256::digest(b"old relationship"));
        let sections = std::collections::BTreeMap::from([(section, card_hash.clone())]);
        let revision = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&sections).unwrap())
        );
        let directory = format!("【当前时间】08:00\n\n〔记录 #1–#1｜2026-12-15〕\n\n【简报 revision={revision} generation=0】\n");
        let card = format!("【简报节 {section}】\nold relationship\n\n");
        let start = directory.len() + card.len() + edge.len();
        let block = format!("{}\nold private fact\n\n", crate::prompt::RECALL_HEADER);
        let text = format!("{directory}{card}{edge}{block}【本次消息快照】\n{{\"messages\":[]}}");
        let request = rig.request("crossing", &text);
        assert_ne!(request.route.redact(&text), text);
        let mut record = receipt::fresh(OWNER, &rig.generation);
        let plan = receipt::plan(&record);
        assert!(plan.full);
        assert!(receipt::hold(
            &mut record,
            &plan,
            &request.id,
            &revision,
            &sections,
            &[1]
        ));
        receipt::note_admit_ai_seq(&mut record, 15);
        receipt::note_crisis_seq(&mut record, 19);
        record["pending"]["memoryIncarnation"] = json!("missing");
        let delivery = TurnDelivery {
            briefing: Some(record),
            prompt: Some(PromptSource::Rendered {
                snapshot: true,
                briefing: true,
                history_slot: Some(history::index::Slot {
                    capacity: 100,
                    present: true,
                }),
                material_span: Some((start, start + block.len())),
                material_tracked: true,
                instruction_spans: Vec::new(),
            }),
            material_fit: Some(MaterialFit::default()),
            relationships: if section == "impressions" {
                vec![RelationshipSpan {
                    name: "impressions".into(),
                    revision: card_hash,
                    start: directory.len(),
                    end: directory.len() + card.len(),
                }]
            } else {
                Vec::new()
            },
            recalled: vec![1],
            memory_incarnation: Some("missing".into()),
            ..Default::default()
        };
        let mut full = RenderedProjection::tracked(
            text.clone(),
            vec![(0, directory.len())],
            Some((start, start + block.len())),
        );
        full.relationships.clone_from(&delivery.relationships);
        // A valid delta must not authorize a withheld full alternative on refit.
        let mut alternate = TurnDelivery {
            full_prompt: Some(full),
            briefing: delivery.briefing.clone(),
            recalled: delivery.recalled.clone(),
            memory_incarnation: delivery.memory_incarnation.clone(),
            ..Default::default()
        };
        assert_eq!(
            alternate.transform_prompt("valid delta", |text| request.route.redact(text)),
            LEGACY_MATERIAL_GAP,
        );
        assert!(alternate.missing_wake_plan());
        assert!(alternate.full_prompt.is_none() && alternate.recalled.is_empty());
        assert!(alternate.memory_incarnation.is_none());
        let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
        let mut turn = Harness::open(&rig.context)
            .unwrap()
            .admit_with_delivery(request, delivery)
            .unwrap();
        let result = turn.wait().await;
        assert!(
            result.is_ok(),
            "the invalidated projection retained a live slot: {result:?}"
        );
        let first = texts(&server.await.unwrap()[0]).join("\n");
        let replay = texts(
            &rig.turn("after-crossing", "continue", answer("ok", 40))
                .await,
        )
        .join("\n");
        for text in [first, replay] {
            assert!(text.contains(LEGACY_MATERIAL_GAP));
            assert!(!text.contains("old private fact") && !text.contains("old relationship"));
        }
        let user: ChatMessage =
            serde_json::from_value(rig.events("user")[0]["message"].clone()).unwrap();
        let Some(ContentPart::Custom(meta)) = user.content.iter().last() else {
            panic!("missing metadata")
        };
        assert_eq!(meta.data["relationships"], json!([]));
        let source: PromptSource = serde_json::from_value(meta.data["source"].clone()).unwrap();
        assert!(matches!(
            source,
            PromptSource::Rendered {
                snapshot: false,
                history_slot: None,
                material_span: None,
                ..
            }
        ));
        let next = Harness::open(&rig.context)
            .unwrap()
            .wake_briefing(OWNER, &rig.generation)
            .unwrap();
        let next_plan = receipt::plan(&next);
        assert_eq!(
            next_plan, plan,
            "the withheld full briefing must not advance sections or instruction watermarks"
        );
        assert!(next["installed"].is_null());
        assert!(rig.events("wake_briefing_submitted").is_empty());
        assert!(rig.events("wake_briefing_confirmed").is_empty());
        let sent = rig.model_wake(OWNER).await.join("\n");
        assert!(sent.contains("【简报 revision="));
        let installed = Harness::open(&rig.context)
            .unwrap()
            .wake_briefing(OWNER, &rig.generation)
            .unwrap();
        assert_eq!(installed["installed"]["full"], true);
        assert!(!receipt::plan(&installed).full);
        assert_eq!(rig.events("wake_briefing_confirmed").len(), 1);
    }
}

#[tokio::test]
async fn w2_material_masked_header_cannot_orphan_a_tracked_block_on_current_full_or_replay() {
    for full in [false, true] {
        let mut rig = rig("masked-header", projection_window(), |_| unreachable!()).await;
        rig.mimic();
        let hidden = "源于本地记忆库";
        rig.cfg["gateway"]["accessToken"] = json!(hidden);
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        assert!(!rig
            .request("check", "check")
            .route
            .redact(crate::prompt::RECALL_HEADER)
            .contains(hidden));
        let (id, inc) = {
            let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
            let id = store
                .for_reader(OWNER)
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: None,
                    content: "withdrawn orchard",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                })
                .unwrap()
                .id;
            assert_eq!(
                store
                    .conn()
                    .execute("UPDATE memory SET archived=1 WHERE id=?1", [id])
                    .unwrap(),
                1
            );
            (id, store.incarnation().unwrap())
        };
        let projection = |head: &str| {
            let block = format!("{}\nwithdrawn orchard\n\n", crate::prompt::RECALL_HEADER);
            RenderedProjection::tracked(
                format!("{head}{block}visible tail"),
                vec![],
                Some((head.len(), head.len() + block.len())),
            )
        };
        if full {
            rig.seed(1..=1, |_| "山".repeat(PROJECTION_HISTORY_TOKENS), json!({}));
        }
        let head = if full { "full head" } else { "short head" };
        let current = rig
            .deliver_projection(
                "masked-first",
                projection("short head"),
                full.then(|| projection("full head")),
                &[id],
                &inc,
            )
            .await;
        assert_eq!(
            rig.events("model_attempt_started").last().unwrap()["omittedRounds"],
            usize::from(full)
        );
        let replay = texts(&rig.turn("masked-next", "continue", answer("ok", 40)).await).join("\n");
        for text in [current, replay] {
            assert!(
                !text.contains("withdrawn orchard"),
                "a hidden Material header lost its owning extent"
            );
            assert!(!text.contains(hidden));
            assert!(text.contains(head) && text.contains("visible tail"));
        }
        assert_eq!(
            rig.events("wake_briefing_submitted").last().unwrap()["recalled"],
            json!([])
        );
        assert_eq!(
            rig.events("wake_briefing_confirmed").last().unwrap()["recalled"],
            json!([])
        );
    }
}

#[tokio::test]
async fn w2_material_owner_card_masks_overlapping_credentials_without_losing_other_words() {
    for hidden in ["orchardsecret mango", "forestsecret mango"] {
        let mut rig = rig("overlap-owner", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        rig.cfg["socialV2"]["context"]["stripFromModelText"] =
            json!(["orchardsecret mango", "forestsecret mango"]);
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line(
                "8808",
                OWNER,
                None,
                &format!("before {hidden} after"),
                Some("owner:console"),
            )
            .unwrap();
        for _ in 0..2 {
            let shown = rig.model_wake(OWNER).await.join("\n");
            assert!(shown.contains("before") && shown.contains("after"));
            assert!(
                !["orchard", "forest", "mango"]
                    .iter()
                    .any(|part| shown.contains(part)),
                "an overlapping protected value reached the owner request"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn w2_delivery_withdraws_the_admin_menu_if_a_tool_is_disabled_at_submission() {
    let rig = rig("late-menu", window_40k(), |_| unreachable!()).await;
    let request = rig.request("image-switch", "continue");
    let offered = request
        .tools
        .model_tools()
        .unwrap_or_else(|_| panic!("expected an admitted turn"));
    assert!(offered
        .iter()
        .any(|tool| tool.name.as_str() == "qq_get_message_images"));
    let mut cfg = rig.cfg.clone();
    cfg["socialV2"]["tools"]["getImages"] = json!(false);
    let path = rig.root.join("config/config.json");
    BEFORE_MODEL_SUBMISSION.set(Some(Box::new(move || {
        std::fs::write(path, cfg.to_string()).unwrap()
    })));
    let mut turn = Harness::open(&rig.context).unwrap().admit(request).unwrap();
    tokio::select! {
        conn = rig.model.accept() => {
            let (mut socket, _) = conn.unwrap();
            let sent = read_body(&mut socket).await;
            assert!(!sent["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "qq_get_message_images"),
                "provider received the withdrawn image tool");
            socket.write_all(answer("ok",40).as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
            turn.wait().await.unwrap();
        }
        result = turn.wait() => assert!(result.is_err()),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("the switch check did not finish"),
    }
    assert!(BEFORE_MODEL_SUBMISSION.take().is_none());
}

#[tokio::test]
async fn owner_card_requires_the_owner_identity_as_well_as_private_scope() {
    let mut rig = rig("wrong-owner-card", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    // Keep the Relationship nonempty without supplying an owner card.
    seed_shared_event(&rig, "shared orchard", &[]);
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line(
            "42",
            OWNER,
            None,
            "other person marker",
            Some("owner:console"),
        )
        .unwrap();
    let first = rig.model_wake(OWNER).await.join("\n");
    assert!(first.contains("shared orchard"));
    assert!(
        !first.contains("other person marker") && !first.contains("【对管理员的印象】"),
        "assigned another person's card to the owner"
    );
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line(
            "8808",
            OWNER,
            None,
            "actual owner marker",
            Some("owner:console"),
        )
        .unwrap();
    let second = rig.model_wake(OWNER).await.join("\n");
    assert!(second.contains("actual owner marker") && !second.contains("other person marker"));
}

#[tokio::test]
async fn handover_prepare_filters_literals_formed_by_the_final_transcript_labels() {
    let mut rig = rig(
        "summary-joined",
        json!({"model":"fake-chat","contextTokens":{"fake-chat":16_000},"historyShare":0.1}),
        |_| Ok("周末去公园。".into()),
    )
    .await;
    rig.cfg["socialV2"]["context"]["stripFromModelText"] =
        json!(["〔对方〕orchard", "end\n〔我〕好的"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    rig.seed(
        1..=5,
        |_| format!("orchard visible {}end", "p".repeat(2_400)),
        json!({}),
    );
    assert_eq!(rig.prepare(), Ok(true));
    rig.turn("after-join", "继续", answer("好", 12)).await;
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    let transcript = &seen[0].1;
    assert!(transcript.contains("visible"));
    assert!(!transcript.contains("orchard"));
    assert!(!transcript.contains("end\n〔我〕好的"));
}

#[tokio::test(flavor = "current_thread")]
async fn handover_prepare_excludes_system_instructions_and_protected_briefing_sections_from_summary_transcript(
) {
    let rig = rig(
        "no-protected-summary",
        json!({"model":"fake-chat","contextTokens":{"fake-chat":16_000},"historyShare":0.1}),
        |_| Ok("摘要：聊了周六去爬山。".to_string()),
    )
    .await;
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
        let reply = format!("好的{id} {}", "p".repeat(12_000));
        let event = Event::Assistant {
            text: reply.clone(),
            raw: json!({}),
            message: ChatMessage::assistant(reply),
        };
        store
            .finish(&request.id, &Status::Completed("ok".into()), Some(&event))
            .unwrap();
    }
    assert_eq!(rig.prepare(), Ok(true));
    let _body = rig.turn("prot-3", "现在回复", answer("好", 12)).await;
    let seen = rig.summaries();
    assert_eq!(
        seen.len(),
        1,
        "budget checkpoint should trigger one summary"
    );
    let transcript = &seen[0].1;
    for secret in [
        "Tool session",
        "回忆：上次聊到",
        "回忆：继续聊计划",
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
    let mut rig = rig("chatonly-profile", rotating(json!({})), |_| {
        Ok("聊天摘要".into())
    })
    .await;
    rig.seed(
        1..=5,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":30_000}}),
    );
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    rig.turn("checkpoint", "现在回复", answer("好的", 30_000))
        .await;
    assert_eq!(rig.events("checkpoint").len(), 1);
    let mut request = rig.request("chat-only", "普通聊天");
    rig.cfg["allow"] = json!({"private":[8808]});
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    // A wake identity audit would detect a damaged library and try to rebuild the briefing.
    std::fs::write(rig.root.join("data/personas.json"), "{bad").unwrap();
    request.profile = "mimic".into();
    request.tools = Tools::capture(
        &rig.context,
        &rig.cfg,
        crate::config::Mode::ChatOnly,
        OWNER,
        &rig.generation,
    )
    .unwrap();
    let server = serve(rig.model.clone(), vec![answer("收到", 100)]);
    let mut turn = Harness::open(&rig.context).unwrap().admit(request).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait())
        .await
        .unwrap();
    assert!(
        rig.events("wake_briefing").is_empty(),
        "a chat preset cannot select wake behavior"
    );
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
        .unwrap_or_else(|_| panic!("fixture social write"));
        let state = self
            .context
            .read_social_state()
            .unwrap_or_else(|_| panic!("fixture social read"));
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
        let mut user = bridge_user_message(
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
        let store = store::Store::open(&self.context).unwrap_or_else(|_| panic!("fixture seed"));
        store
            .admit_with_briefing(&request, &mut user, None, None)
            .unwrap_or_else(|_| panic!("fixture seed"));
        store
            .start_test_attempt(&request)
            .unwrap_or_else(|_| panic!("fixture seed"));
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
            .unwrap_or_else(|_| panic!("fixture seed"));
        self.db()
            .query_row(
                "SELECT max(seq) FROM events WHERE turn_id=?1 AND kind='assistant'",
                [id],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| panic!("fixture seed"))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_an_oversized_first_round_never_covers_a_tail_or_later_round() {
    let rig = rig("oversize", window_40k(), |_| {
        panic!("a clipped round must not be summarized")
    })
    .await;
    rig.seed(
        1..=2,
        |i| {
            format!(
                "early-{i} {} end-{i}",
                "土".repeat(SUMMARY_INPUT_TOKENS as usize + 1)
            )
        },
        json!({}),
    );
    assert_eq!(rig.prepare(), Ok(false));
    let body = rig.turn("after-oversize", "latest", answer("ok", 2)).await;
    assert!(rig.summaries().is_empty() && rig.events("checkpoint").is_empty());
    assert_eq!(rig.records("summary-failed").len(), 1);
    assert_eq!(texts(&body).last().unwrap(), "latest");
    let history = store::Store::open(&rig.context)
        .unwrap()
        .admit(&rig.request("open-again", "later"))
        .unwrap();
    assert_eq!(history.through, 0);
    assert_eq!(history.rounds.len(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn history_anchors_come_only_from_visible_supplied_pieces_of_a_complete_round() {
    let mut rig = rig("sources", rotating(json!({})), |_| {
        Ok("〔记录 #92–#93｜2099-01-01〕\n可见 #3 和 #5；缺口 #1 #2 #4 #6 #82 #86 #92。".into())
    })
    .await;
    rig.mimic();
    rig.history_row(OWNER, 1, "absentfirst");
    rig.history_row(OWNER, 2, "absentsecond");
    let third = rig.history_row(OWNER, 3, "hill #92");
    let hidden = rig.history_row(OWNER, 4, "HIDDEN");
    let fifth = rig.history_row(OWNER, 5, "grove");
    rig.history_row(OWNER, 6, "not included");
    let mut wrong = rig.history_row("group:401", 6, "different receipt");
    wrong["seq"] = json!(6);
    let cursor = rig.history_seed(
        "earlier",
        json!({"padding":"木".repeat(5_000),"messages":[third,hidden,fifth,wrong],
        "recent":[{"seq":86,"text":"legacy"}]}),
    );
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    let body = rig.turn("later", "now", answer("yes", 30_000)).await;
    let input = &rig.summaries()[0].1;
    assert!(input.contains("hill #92") && input.contains("grove") && input.contains("【已隐藏】"));
    assert!(
        !input.contains("absentfirst")
            && !input.contains("absentsecond")
            && !input.contains("HIDDEN")
    );
    assert!(
        !input.contains("different receipt"),
        "foreign projection leaked into the transcript"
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
}

#[tokio::test(flavor = "current_thread")]
async fn history_anchors_reuse_only_the_prior_receipts_and_invalidate_a_restored_source() {
    let mut rig = rig(
        "sources-reuse",
        rotating(json!({"contextTokens":{"fake-chat":16_000},"historyShare":0.1})),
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
    assert_eq!(rig.prepare(), Ok(true));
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
    rig.sleep(2);
    assert_eq!(
        rig.prepare(),
        Err(crate::digest::DigestError::Output("wording"))
    );
    rig.turn("second", "continue", answer("yes", 30_000)).await;
    assert_eq!(
        rig.events("checkpoint").as_slice(),
        std::slice::from_ref(first)
    );
    assert_eq!(rig.records("summary-failed").len(), 1);

    let conn = rig.db();
    conn.execute("UPDATE verbatim_messages SET source='fork',text='replacement' WHERE conversation=?1 AND seq=1",[OWNER]).unwrap();
    // The failed reading did not hide the second large round. Give the
    // unchanged checkpoint room to replay alongside that round.
    rig.cfg["harness"]["historyShare"] = json!(0.95);
    rig.cfg["harness"]["contextTokens"]["fake-chat"] = json!(64_000);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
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
    assert_eq!(rig.prepare(), Ok(true));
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
        assert_eq!(self.prepare(), Ok(true));
    }
}

fn history_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("〔记录 #"))
        .collect()
}

impl Rig {
    async fn model_wake(&self, key: &str) -> Vec<String> {
        let server = serve(self.model.clone(), vec![answer("[SILENT]", 40)]);
        let out = self.run_wake(key).await;
        assert!(out.is_completed(), "{out:?}");
        texts(&server.await.unwrap()[0])
    }

    async fn run_wake(&self, key: &str) -> crate::turn_engine::TurnOutcome {
        use crate::turn_engine::{TurnControl, TurnEngine, TurnPayload};
        let token = crate::social_state::ensure_or_rotate(&self.context, key, false).unwrap();
        TurnEngine::new(&self.context, &self.cfg, true)
            .unwrap()
            .with_preview_wake_snapshot()
            .run(crate::turn_engine::TurnRequest {
                key: key.into(),
                reason: if key == OWNER { "private" } else { "atMention" }.into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: self.cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "【你的身份】云".into(),
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await
    }

    async fn deliver_projection(
        &self,
        id: &str,
        current: RenderedProjection,
        full: Option<RenderedProjection>,
        ids: &[i64],
        incarnation: &str,
    ) -> String {
        let request = self.request(id, &current.text);
        let route = &request.route.routes[request.route.start];
        let window = budget::window(&self.cfg, &route.id);
        let capacity = budget::input_capacity(window, &route.spec, route.spec.max_output_tokens);
        let delivery = TurnDelivery {
            briefing: Some(json!({
                "generation": 0,
                "pending": {"rpcId": id, "generation": 0, "recalled": ids, "memoryIncarnation": incarnation}
            })),
            prompt: Some(PromptSource::Rendered {
                snapshot: false,
                briefing: true,
                history_slot: None,
                material_span: current.material.span(),
                material_tracked: current.material.is_tracked(),
                instruction_spans: current.instruction_spans,
            }),
            full_prompt: full,
            recalled: ids.to_vec(),
            memory_incarnation: Some(incarnation.to_owned()),
            ..Default::default()
        };
        let server = serve(self.model.clone(), vec![answer("ok", 40)]);
        let mut turn = Harness::open(&self.context)
            .unwrap()
            .admit_with_delivery(request, delivery)
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(15), turn.wait())
            .await
            .unwrap();
        assert!(result.is_ok(), "{id}: {result:?}");
        let body = server.await.unwrap().remove(0);
        let size = budget::measure(&body);
        let attempt = self.events("model_attempt_started").pop().unwrap();
        assert_eq!(attempt["requestBytes"], size.bytes);
        assert_eq!(attempt["estimatedInputTokens"], size.input);
        assert!(size.input <= capacity, "{id}: input exceeds {capacity}");
        texts(&body).pop().unwrap()
    }
}

#[tokio::test]
async fn w2_delivery_reopens_the_submitted_full_projection_after_budget_clipping() {
    use crate::prompt::BRIEFING_RETRIEVAL_TEXT as rule;
    let mut rig = rig("full-after-clip", projection_window(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let old = "山".repeat(PROJECTION_HISTORY_TOKENS);
    let short = "【唤醒增量】\n引用不能丢";
    let request = rig.request("clipped", short);
    let route = &request.route.routes[request.route.start];
    let history_and_current = [
        ChatMessage::system(request.tools.instruction()),
        ChatMessage::user(old.clone()),
        ChatMessage::assistant("好的1"),
        request.user_message(),
    ];
    assert!(
        budget::estimate(&history_and_current, request.limits.image_input)
            <= budget::limit(&rig.cfg, &route.id),
        "the soft threshold must leave the old round eligible"
    );
    rig.seed(1..=1, |_| old.clone(), json!({}));
    let prefix = "【简报 revision=fixture generation=0】\n";
    let full = RenderedProjection::tracked(
        format!("{prefix}{rule}引用不能丢"),
        vec![(prefix.len(), prefix.len() + rule.len())],
        None,
    );
    let sent = rig
        .deliver_projection(
            "clipped",
            RenderedProjection::tracked(short.into(), vec![], None),
            Some(full),
            &[],
            "fixture",
        )
        .await;
    assert_eq!(sent, format!("{prefix}{rule}引用【已隐藏】丢"));
    assert_eq!(
        rig.events("model_attempt_started").last().unwrap()["omittedRounds"],
        1
    );
    assert!(rig.events("checkpoint").is_empty());
    let replay = texts(&rig.turn("after-clip", "继续", answer("ok", 40)).await);
    assert!(
        replay.contains(&sent),
        "reopening lost the full-only instruction the model received"
    );
    assert_eq!(rig.events("user")[1]["text"], short);
    assert_eq!(rig.events("user_reassembled").len(), 1);
    let installed = rig.events("wake_briefing").pop().unwrap();
    assert_eq!(installed["installed"]["full"], true);
    assert_eq!(installed["generation"], 0);
    assert_eq!(
        rig.events("wake_briefing_submitted")[0]["recalled"],
        json!([])
    );
}

#[tokio::test]
async fn w2_delivery_recovery_does_not_create_a_missing_store() {
    recover_stale_receipt("missing-hits", |_| {}).await;
}

#[tokio::test]
async fn w2_delivery_recovery_does_not_upgrade_an_untagged_replacement() {
    recover_stale_receipt("untagged-hits", |context| {
        seed_legacy_replacement(context);
    })
    .await;
}

#[tokio::test]
async fn w2_delivery_recovery_does_not_upgrade_a_different_tagged_replacement() {
    recover_stale_receipt("replaced-hits", |context| {
        her_memory::db_incarnation(&seed_legacy_replacement(context)).unwrap();
    })
    .await;
}

fn seed_legacy_replacement(context: &RuntimeContext) -> rusqlite::Connection {
    let db = crate::memory::open_for_runtime(context).unwrap();
    db.execute_batch(include_str!("../../../her-memory/spec/memory-schema.sql"))
        .unwrap();
    db.pragma_update(None, "user_version", 1).unwrap();
    db.execute(
        "INSERT INTO memory(id, owner_type, owner_id, scope, kind, content, source, created_at)
         VALUES (1,'session',?1,'private','fact','替换后的条目','fixture',1)",
        [OWNER],
    )
    .unwrap();
    db
}

async fn recover_stale_receipt(tag: &str, replace: impl FnOnce(&RuntimeContext)) {
    let mut rig = rig(tag, window_40k(), |_| unreachable!()).await;
    rig.mimic();
    // A previous process confirmed delivery, then exited before applying hits.
    {
        let store = store::Store::open(&rig.context).unwrap();
        let request = rig.request("before", "已处理");
        let record = json!({"generation":0,"pending":{
            "rpcId":request.id,"generation":0,"full":true,"recalled":[1],"memoryIncarnation":"original",
        }});
        store
            .admit_with_briefing(&request, &mut request.user_message(), Some(record), None)
            .unwrap();
        let attempt = store.start_test_attempt(&request).unwrap();
        store
            .record_wake_briefing_submitted(&request.id, &attempt, &[1], Some("original"))
            .unwrap();
        store
            .finish_confirming_briefing(
                &request.id,
                &Status::Completed("ok".into()),
                Some(&Event::Assistant {
                    text: "ok".into(),
                    raw: Value::Null,
                    message: ChatMessage::assistant("ok"),
                }),
                None,
                Some(&[1]),
                Some("original"),
            )
            .unwrap();
    }
    assert!(rig.events("wake_briefing_hits_applied").is_empty());
    replace(&rig.context);
    let path = crate::memory::db_path_for_runtime(&rig.context).unwrap();
    let files = || {
        [
            "memory.db",
            "memory.db-wal",
            "memory.db-shm",
            "memory.db-journal",
        ]
        .map(|name| {
            let file = path.with_file_name(name);
            file.try_exists()
                .unwrap()
                .then(|| std::fs::read(file).unwrap())
        })
    };
    let before = files();
    // Suppress companion replay so only the recovery writer can open memory.
    std::fs::write(
        rig.root.join("data/mode.json"),
        r#"{"mode":"closed-agent"}"#,
    )
    .unwrap();
    rig.turn("after", "继续", answer("ok", 40)).await;
    assert!(
        files() == before,
        "{tag}: stale hit recovery created or migrated a different database"
    );
    assert_eq!(
        rig.events("wake_briefing_hits_applied"),
        vec![json!({"recalled":[1],"applied":false})]
    );
    assert_eq!(
        rig.events("wake_briefing_confirmed")[0]["memoryIncarnation"],
        "original"
    );
}

#[tokio::test]
async fn w2_material_legacy_owner_receipt_cannot_replay_an_unauthorized_section() {
    use crate::prompt::BRIEFING_RETRIEVAL_TEXT as rule;
    use sha2::{Digest, Sha256};
    let mut rig = rig("legacy-owner", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let section = "【对管理员的印象】\n- 曾经的私有卡片\n\n";
    let digest = format!("{:x}", Sha256::digest(section.as_bytes()));
    let prefix =
        format!("【简报 revision=old generation=0】\n\n【简报节 impressions】\n{section}\n\n");
    let text = format!("{prefix}{rule}");
    let request = rig.request("legacy-owner", &text);
    let mut user = bridge_user_message(
        request.user_message(),
        &PromptSource::Rendered {
            snapshot: false,
            briefing: true,
            history_slot: None,
            material_span: None,
            material_tracked: true,
            instruction_spans: vec![(prefix.len(), text.len())],
        },
    );
    {
        let store = store::Store::open(&rig.context).unwrap();
        let record = json!({"generation":0,"pending":{
            "rpcId":request.id,"generation":0,"full":true,"recalled":[],
            "sections":{"impressions":digest}
        }});
        store
            .admit_with_briefing(&request, &mut user, Some(record), None)
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        store
            .finish_confirming_briefing(
                &request.id,
                &Status::Completed("ok".into()),
                Some(&Event::Assistant {
                    text: "ok".into(),
                    raw: Value::Null,
                    message: ChatMessage::assistant("ok"),
                }),
                None,
                Some(&[]),
                None,
            )
            .unwrap();
    }
    rig.cfg["ownerQQ"] = json!(8809);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let replay = texts(
        &rig.turn("without-authority", "继续", answer("ok", 40))
            .await,
    );
    assert!(
        !contains(&replay, "曾经的私有卡片"),
        "unverified legacy card followed the old receipt into a request without authorization"
    );
    assert!(contains(&replay, rule));
    assert!(contains(&replay, LEGACY_MATERIAL_GAP));
    assert_eq!(rig.events("user")[0]["text"], text);
}

#[derive(Clone, Copy)]
enum SubmissionChange {
    Policy,
    Archive,
    Revoke,
    Expire,
}

async fn verify_submission_change(change: SubmissionChange) {
    let during_reader_open = matches!(change, SubmissionChange::Policy);
    let revoke = matches!(change, SubmissionChange::Revoke);
    let expire = matches!(change, SubmissionChange::Expire);
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut rig = rig("last-delivery", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let writer = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let id = writer
        .for_reader(OWNER)
        .write(&crate::memory::NewMemory {
            owner_type: "session",
            scope: Some("private"),
            kind: "fact",
            subject: Some("orchard"),
            content: "orchard private fruit",
            tags: None,
            source: "fixture",
            importance: 0.9,
        })
        .unwrap()
        .id;
    let initial = crate::briefing::build_chatonly_material(
        &rig.context,
        &rig.cfg,
        OWNER,
        &rig.generation,
        &crate::conversation_state::Conversation::default(),
        &crate::chat::Prompt::from("orchard"),
        std::time::Instant::now(),
    );
    assert_eq!(initial.recalled, [id]);
    let mut prompt = crate::chat::Prompt::from("orchard");
    prompt.material = initial.recall_block;
    let request = rig.request("late-check", "orchard");
    let delivery = TurnDelivery {
        briefing: Some(json!({
            "generation": 0, "chatOnly": true,
            "pending":{"rpcId":"late-check","generation":0,"recalled":[id],"memoryIncarnation":initial.memory_incarnation},
        })),
        prompt: Some(PromptSource::Chat(prompt)),
        recalled: vec![id],
        material_fit: Some(initial.material_fit),
        memory_incarnation: initial.memory_incarnation,
        ..Default::default()
    };
    let changed = Arc::new(AtomicBool::new(false));
    let fired = Arc::clone(&changed);
    let root = rig.root.clone();
    let change = move || {
        if during_reader_open {
            std::fs::write(
                root.join("config/model-text-blacklist.json"),
                r#"{"strip":["private fruit"]}"#,
            )
            .unwrap();
        } else if expire {
            // Only the last reader sees the transition. Advance through the
            // actual stored expiry before it may begin the visibility query.
            let expires = crate::prompt::now_ms() + 1;
            writer
                .conn()
                .execute("UPDATE memory SET expires_at=?1 WHERE id=?2", [expires, id])
                .unwrap();
            let wait = std::time::Instant::now();
            while crate::prompt::now_ms() < expires {
                assert!(wait.elapsed() < Duration::from_millis(100));
                std::thread::yield_now();
            }
        } else if revoke {
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        } else {
            assert_eq!(
                writer
                    .conn()
                    .execute("UPDATE memory SET archived=1 WHERE id=?1", [id])
                    .unwrap(),
                1
            );
        }
        fired.store(true, Ordering::Release);
    };
    let after_open = |change: Box<dyn FnOnce()>| {
        let mut once = Some(change);
        crate::memory::AFTER_WAKE_OPEN.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_, _| {
                if let Some(change) = once.take() {
                    change();
                }
            }));
        });
    };
    if during_reader_open {
        after_open(Box::new(change));
    } else if expire {
        BEFORE_MODEL_SUBMISSION.set(Some(Box::new(move || after_open(Box::new(change)))));
    } else {
        BEFORE_MODEL_SUBMISSION.set(Some(Box::new(change)));
    }
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    tokio::select! {
        conn = rig.model.accept() => {
            let (mut socket, _) = conn.unwrap();
            let sent = texts(&read_body(&mut socket).await).join("\n");
            assert!(!sent.contains("private fruit"), "stale Material reached the model");
            assert!(!revoke,"a revoked request was sent");
            socket.write_all(answer("ok", 40).as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
            let _ = turn.wait().await;
        }
        result = turn.wait() => assert!(result.is_err()),
        _ = tokio::time::sleep(Duration::from_secs(6)) => panic!("the delivery check did not finish"),
    }
    crate::memory::AFTER_WAKE_OPEN.with(|slot| drop(slot.borrow_mut().take()));
    drop(BEFORE_MODEL_SUBMISSION.take());
    assert!(changed.load(Ordering::Acquire));
    assert!(rig
        .events("wake_briefing_confirmed")
        .iter()
        .all(|r| r["recalled"] == json!([])));
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_refits_material_changed_after_reservation_without_counting_a_send() {
    let mut rig = rig("after-reservation", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let writer = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let reader = writer.for_reader(OWNER);
    let id = reader
        .write(&crate::memory::NewMemory {
            owner_type: "session",
            scope: Some("private"),
            kind: "fact",
            subject: None,
            content: "withdrawn orchard",
            tags: None,
            source: "fixture",
            importance: 0.8,
        })
        .unwrap()
        .id;
    let rows = reader
        .visible_hits_by_ids(&[id], crate::prompt::now_ms())
        .unwrap();
    let items = crate::prompt::format_recall_items(&rows, &rig.cfg);
    let (block, ids) =
        crate::prompt::render_recall_block(&rows, &items, 1, 1_000, (1, &[]), false, &rig.cfg);
    let incarnation = writer.incarnation().unwrap();
    assert_eq!(ids, [id]);
    assert!(block.contains("withdrawn orchard"));
    AFTER_ATTEMPT_RESERVED.set(Some(Box::new(move || {
        assert_eq!(
            writer
                .conn()
                .execute("UPDATE memory SET archived=1 WHERE id=?1", [id])
                .unwrap(),
            1
        );
    })));
    let prefix = "current instruction\n";
    let projection = RenderedProjection::tracked(
        format!("{prefix}{block}latest owner correction"),
        vec![(0, prefix.len())],
        Some((prefix.len(), prefix.len() + block.len())),
    );
    let sent = rig
        .deliver_projection("after-reservation", projection, None, &ids, &incarnation)
        .await;
    assert_eq!(sent, format!("{prefix}latest owner correction"));
    assert!(rig.model.accept().now_or_never().is_none());

    let (events, _) = store::inspect_events(
        &rig.context,
        "after-reservation",
        OWNER,
        0,
        &crate::pricing::resolve(None),
    )
    .unwrap();
    let of_kind = |kind: &str| {
        events
            .iter()
            .filter(|event| event["kind"] == kind)
            .collect::<Vec<_>>()
    };
    let starts = of_kind("model_attempt_started");
    assert_eq!(
        starts.len(),
        2,
        "the changed wire needs one new reservation"
    );
    let withdrawn = of_kind("model_not_submitted");
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(withdrawn[0]["attemptId"], starts[0]["attemptId"]);
    assert_ne!(starts[0]["attemptId"], starts[1]["attemptId"]);
    assert!(
        starts[0]["payload"]["requestBytes"].as_u64().unwrap()
            > starts[1]["payload"]["requestBytes"].as_u64().unwrap()
    );
    let receipts = of_kind("model_receipt");
    assert_eq!(receipts.len(), 1);
    assert_eq!(of_kind("assistant")[0]["attemptId"], starts[1]["attemptId"]);
    assert_eq!(receipts[0]["attemptId"], starts[1]["attemptId"]);
    assert_eq!(receipts[0]["payload"]["usage"]["state"], "reported");
    assert_eq!(receipts[0]["payload"]["usage"]["input"], 40);
    for kind in ["wake_briefing_submitted", "wake_briefing_confirmed"] {
        let facts = of_kind(kind);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["payload"]["recalled"], json!([]));
    }
    let terminal = &of_kind("turn_ended")[0]["payload"];
    assert_eq!(terminal["requests"], 1);
    assert_eq!(terminal["unknownUsage"], 0);
    assert_eq!(terminal["lastAttemptId"], starts[1]["attemptId"]);
}

#[tokio::test(flavor = "current_thread")]
async fn w2_delivery_rechecks_policy_after_the_last_material_read() {
    verify_submission_change(SubmissionChange::Policy).await;
}

#[tokio::test(flavor = "current_thread")]
async fn w2_delivery_rechecks_source_at_final_handoff() {
    verify_submission_change(SubmissionChange::Archive).await;
}

#[tokio::test(flavor = "current_thread")]
async fn w2_delivery_rechecks_authority_at_final_handoff() {
    verify_submission_change(SubmissionChange::Revoke).await;
}

#[tokio::test(flavor = "current_thread")]
async fn w2_delivery_rechecks_expiry_inside_the_final_read() {
    verify_submission_change(SubmissionChange::Expire).await;
}

#[tokio::test]
async fn w2_material_invalid_file_policy_cannot_reveal_a_confirmed_chatonly_row() {
    let mut rig = rig("policy-replay", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let policy = rig.root.join("config/model-text-blacklist.json");
    assert!(!policy.exists());
    rig.turn("no-list", "ordinary", answer("ok", 40)).await;
    let (id, inc) = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let id = store
            .for_reader(OWNER)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: None,
                content: "orchard note OPAQUE",
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap()
            .id;
        (id, store.incarnation().unwrap())
    };
    std::fs::write(&policy, r#"{"strip":["OPAQUE","Aster：orchard"]}"#).unwrap();
    let mut prompt = crate::chat::build_prompt("", false, Some("Aster"), "orchard", "");
    prompt.material = format!("{}\norchard note OPAQUE\n\n", crate::prompt::RECALL_HEADER);
    let request = rig.request("delivered", "orchard");
    let delivery = TurnDelivery {
        briefing: Some(json!({
            "generation": 0, "chatOnly": true,
            "pending": {"rpcId":"delivered", "generation":0, "recalled":[id], "memoryIncarnation":inc},
        })),
        prompt: Some(PromptSource::Chat(prompt)),
        recalled: vec![id],
        memory_incarnation: Some(inc),
        ..Default::default()
    };
    let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
    let mut first = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    assert!(first.wait().await.is_ok());
    let sent = texts(&server.await.unwrap()[0]).join("\n");
    let replay = texts(&rig.turn("intact-list", "continue", answer("ok", 40)).await).join("\n");
    for shown in [sent, replay] {
        assert!(shown.contains("orchard note") && !shown.contains("OPAQUE"));
        assert!(!shown.contains("Aster：orchard") && shown.contains(crate::model_view::REDACTION));
    }
    let confirmed = rig.events("wake_briefing_confirmed");
    assert_eq!(confirmed.last().unwrap()["recalled"], json!([id]));
    std::fs::write(&policy, "{").unwrap();
    let mut next = rig.admit("invalid-list", "continue");
    tokio::select! {
        conn = rig.model.accept() => {
            let (mut socket, _) = conn.unwrap();
            let delivered = texts(&read_body(&mut socket).await).join("\n");
            assert!(!delivered.contains("OPAQUE"), "invalid policy disclosed confirmed Material");
            panic!("unverified model view reached the provider");
        }
        result = next.wait() => assert!(result.is_err(), "unverified projection should fail before submission"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("verification did not settle"),
    }
    assert_eq!(rig.events("wake_briefing_confirmed"), confirmed);
}

#[tokio::test]
async fn w2_delivery_failed_renewal_preserves_the_confirmed_tool_receipt_after_reopen() {
    let mut rig = rig("tool-reopen", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    for (generation, persona, memory) in [(0, "first", 8), (1, "second", 9)] {
        let store = store::Store::open(&rig.context).unwrap();
        let request = rig.request(persona, "继续");
        let record = json!({
            "generation":generation, "persona":persona,
            "pending":{"generation":generation,"rpcId":persona,"full":true,"recalled":[memory]}
        });
        store
            .admit_with_briefing(&request, &mut request.user_message(), Some(record), None)
            .unwrap();
        let attempt = store.start_test_attempt(&request).unwrap();
        store
            .record_wake_briefing_submitted(persona, &attempt, &[memory], Some("store"))
            .unwrap();
        if generation == 0 {
            store
                .finish_confirming_briefing(
                    persona,
                    &Status::Completed("ok".into()),
                    Some(&Event::Assistant {
                        text: "ok".into(),
                        raw: Value::Null,
                        message: ChatMessage::assistant("ok"),
                    }),
                    None,
                    Some(&[memory]),
                    Some("store"),
                )
                .unwrap();
        } else {
            let call = ToolCall {
                call_id: "fixture-lookup".into(),
                fn_name: "memory_search".into(),
                fn_arguments: json!({"query":"pear"}),
                thought_signatures: None,
            };
            let run = store
                .tool_start_confirming_briefing(
                    persona,
                    &attempt,
                    &call,
                    Some(&[memory]),
                    Some("store"),
                )
                .unwrap();
            let result = json!({"content":[]});
            store
                .tool_result(persona, &run, &tool_message(&call, &result), &result)
                .unwrap();
            store
                .finish(persona, &Status::Failed("provider".into()), None)
                .unwrap();
        }
    }
    let store = store::Store::open(&rig.context).unwrap();
    let record = store.wake_briefing(OWNER, &rig.generation).unwrap();
    let plan = crate::briefing_delivery::plan(&record);
    assert_eq!(record["persona"], "second");
    assert_eq!(plan.generation, 1);
    assert!(plan.full);
    assert_eq!(plan.held, [9]);
    assert_eq!(record["confirmedIncarnations"], json!({"store":[9]}));
}

#[tokio::test]
async fn w2_material_quoted_copy_cannot_confirm_a_filtered_owned_block() {
    let mut rig = rig("quoted-material", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let writer = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    let id = writer
        .for_reader(OWNER)
        .write(&crate::memory::NewMemory {
            owner_type: "session",
            scope: Some("private"),
            kind: "fact",
            subject: Some("orchard"),
            content: "orchard private fruit",
            tags: None,
            source: "fixture",
            importance: 0.9,
        })
        .unwrap()
        .id;
    let initial = crate::briefing::build_chatonly_material(
        &rig.context,
        &rig.cfg,
        OWNER,
        &rig.generation,
        &crate::conversation_state::Conversation::default(),
        &crate::chat::Prompt::from("orchard"),
        std::time::Instant::now(),
    );
    assert_eq!(initial.recalled, [id]);
    let quote = format!("plum quoted {}tail", initial.recall_block);
    let mut prompt = crate::chat::Prompt::from(quote.as_str());
    prompt.material = initial.recall_block.clone();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["\n\nplum"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let delivery = TurnDelivery {
        briefing: Some(json!({
            "generation":0, "chatOnly":true,
            "pending":{"rpcId":"quoted","generation":0,"recalled":[id],"memoryIncarnation":initial.memory_incarnation}
        })),
        prompt: Some(PromptSource::Chat(prompt)),
        recalled: vec![id],
        material_fit: Some(initial.material_fit),
        memory_incarnation: initial.memory_incarnation,
        ..Default::default()
    };
    let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(rig.request("quoted", &quote), delivery)
        .unwrap();
    assert!(turn.wait().await.is_ok());
    let sent = texts(&server.await.unwrap()[0]);
    assert!(sent.last().unwrap().contains(&initial.recall_block));
    assert_eq!(
        rig.events("wake_briefing_submitted")[0]["recalled"],
        json!([])
    );
    assert_eq!(
        rig.events("wake_briefing_confirmed")[0]["recalled"],
        json!([])
    );
}

#[tokio::test]
async fn w2_delivery_cancelled_while_waiting_for_headers_keeps_only_the_submission() {
    let mut rig = rig("cancel-dispatched", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let wake = rig.wake(OWNER, "held");
    let request = rig.request("held", &wake.text);
    let delivery = TurnDelivery {
        full_prompt: wake.full_projection(),
        briefing: Some(wake.record),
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
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(8), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    let body = read_body(&mut socket).await;
    assert!(contains(&texts(&body), "【简报"));
    let before_cancel = rig.events("wake_briefing_submitted").len();
    turn.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .unwrap()
        .is_err());
    drop(socket);
    assert_eq!(before_cancel, 1, "the model already received its request");
    assert_eq!(rig.events("wake_briefing_submitted").len(), 1);
    assert!(rig.events("wake_briefing_confirmed").is_empty());
    assert!(rig.events("wake_briefing_hits_applied").is_empty());
}

#[tokio::test]
async fn w2_material_first_mimic_after_upgrade_rebuilds_its_base_once_and_keeps_exclusions() {
    for replace_delta in [false, true] {
        let mut rig = rig("old-base", window_40k(), |_| unreachable!()).await;
        rig.mimic();
        let (memory, inc) = {
            let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
            store
                .correct_card_line(
                    "8808",
                    OWNER,
                    None,
                    "permitted cedar card",
                    Some("owner:console"),
                )
                .unwrap();
            let memory = store
                .for_reader(OWNER)
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: Some("pear"),
                    content: "pear already delivered",
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id;
            (memory, store.incarnation().unwrap())
        };
        if replace_delta {
            rig.model_wake(OWNER).await;
            crate::memory::open_store(&rig.context, &rig.cfg)
                .unwrap()
                .correct_card_line(
                    "8808",
                    OWNER,
                    Some("permitted cedar card"),
                    "updated cedar card",
                    Some("owner:console"),
                )
                .unwrap();
        }
        let wake = rig.wake(OWNER, "prior");
        assert_eq!(wake.full, !replace_delta);
        let expected_card = if replace_delta {
            "updated cedar card"
        } else {
            "permitted cedar card"
        };
        let text = format!("{}\n旧版索引 maple_subject", wake.text);
        let request = rig.request("prior", &text);
        let mut user = bridge_user_message(
            request.user_message(),
            &PromptSource::Rendered {
                snapshot: wake.has_snapshot,
                briefing: true,
                history_slot: Some(wake.history_slot),
                material_span: None,
                material_tracked: false,
                instruction_spans: wake.instruction_spans,
            },
        );
        let before = {
            let store = store::Store::open(&rig.context).unwrap();
            store
                .admit_with_briefing(&request, &mut user, Some(wake.record), None)
                .unwrap();
            store.start_test_attempt(&request).unwrap();
            store
                .finish_confirming_briefing(
                    &request.id,
                    &Status::Completed("ok".into()),
                    Some(&Event::Assistant {
                        text: "ok".into(),
                        raw: Value::Null,
                        message: ChatMessage::assistant("ok"),
                    }),
                    None,
                    Some(&[memory]),
                    Some(&inc),
                )
                .unwrap();
            assert!(!store
                .has_compaction_checkpoint(OWNER, &rig.generation)
                .unwrap());
            store.wake_briefing(OWNER, &rig.generation).unwrap()
        };
        let first = rig.model_wake(OWNER).await;
        assert!(
            contains(&first, expected_card),
            "an authorized section vanished with the old body"
        );
        let current = first.last().unwrap();
        assert!(current.contains("【简报 revision=") && current.contains("【你的身份】"));
        assert!(!contains(&first, "maple_subject"));
        let after = Harness::open(&rig.context)
            .unwrap()
            .wake_briefing(OWNER, &rig.generation)
            .unwrap();
        assert_eq!(after["generation"], before["generation"]);
        assert!(after["fullSeq"].as_i64().unwrap() > before["fullSeq"].as_i64().unwrap());
        assert!(crate::briefing_delivery::plan(&after)
            .held
            .contains(&memory));
        let second = rig.model_wake(OWNER).await;
        assert!(second.last().unwrap().contains("【唤醒增量】"));
        assert!(contains(&second, expected_card) && !contains(&second, "maple_subject"));
        let final_state = Harness::open(&rig.context)
            .unwrap()
            .wake_briefing(OWNER, &rig.generation)
            .unwrap();
        assert_eq!(final_state["fullSeq"], after["fullSeq"]);
        assert_eq!(final_state["generation"], before["generation"]);
        assert!(crate::briefing_delivery::plan(&final_state)
            .held
            .contains(&memory));
    }
}

#[tokio::test]
async fn w2_material_legacy_index_only_briefing_drops_subjects_without_a_recall_header() {
    let mut rig = rig("legacy-index", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let rule = crate::prompt::BRIEFING_RETRIEVAL_TEXT;
    let text = format!("【简报节 memory】\n还有 1 条记忆：maple_subject\n\n{rule}");
    assert!(!text.contains(crate::prompt::RECALL_HEADER));
    let request = rig.request("old-index", &text);
    let mut user = bridge_user_message(
        request.user_message(),
        &PromptSource::Rendered {
            snapshot: false,
            briefing: true,
            history_slot: None,
            material_span: None,
            material_tracked: false,
            instruction_spans: vec![(text.len() - rule.len(), text.len())],
        },
    );
    {
        let store = store::Store::open(&rig.context).unwrap();
        store
            .admit_with_briefing(
                &request,
                &mut user,
                Some(json!({
                    "generation":0,"pending":{"rpcId":request.id,"generation":0,"full":true,
                        "recalled":[],"sections":{}}
                })),
                None,
            )
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        store
            .finish_confirming_briefing(
                &request.id,
                &Status::Completed("ok".into()),
                Some(&Event::Assistant {
                    text: "ok".into(),
                    raw: Value::Null,
                    message: ChatMessage::assistant("ok"),
                }),
                None,
                Some(&[]),
                None,
            )
            .unwrap();
    }
    rig.cfg["memory"]["enabled"] = json!(false);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let replay = texts(&rig.turn("after-disable", "继续", answer("ok", 22)).await);
    assert!(!contains(&replay, "maple_subject"));
    assert!(contains(&replay, rule) && contains(&replay, LEGACY_MATERIAL_GAP));
    assert_eq!(rig.events("user")[0]["text"], text);
}

#[tokio::test]
async fn w2_delivery_local_refusal_records_no_submission_or_confirmation() {
    verify_failed_dispatch(true).await;
    verify_failed_dispatch(false).await;
}

async fn verify_failed_dispatch(local: bool) {
    let mut rig = rig("local-refusal", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let wake = rig.wake(OWNER, "refused");
    let mut request = rig.request("refused", &wake.text);
    let server = if local {
        request.route.routes[0].target.endpoint =
            genai::resolver::Endpoint::from_static("https://fixture.invalid/v1/");
        assert!(routes::ensure_endpoint_allowed(
            request.route.routes[0].target.endpoint.base_url()
        )
        .is_err());
        None
    } else {
        Some(serve(rig.model.clone(), vec![status(400)]))
    };
    let delivery = TurnDelivery {
        full_prompt: wake.full_projection(),
        briefing: Some(wake.record),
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
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    assert!(turn.wait().await.is_err());
    assert!(!rig.events("wake_briefing").is_empty());
    if let Some(server) = server {
        assert_eq!(server.await.unwrap().len(), 1);
    }
    assert_eq!(
        rig.events("wake_briefing_submitted").len(),
        usize::from(!local)
    );
    assert!(rig.events("wake_briefing_confirmed").is_empty());
}

#[tokio::test]
async fn w2_material_chatonly_delivery_cannot_recreate_an_absent_reader() {
    let mut rig = rig("missing-reader", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let mut prompt = crate::chat::Prompt::from("请继续");
    prompt.material = format!("{}\n原库记录\n\n", crate::prompt::RECALL_HEADER);
    let request = rig.request("missing", "请继续");
    let delivery = TurnDelivery {
        briefing: Some(json!({
            "generation": 0, "chatOnly": true,
            "pending": {"rpcId":"missing", "generation":0, "recalled":[4], "memoryIncarnation":"old"},
        })),
        prompt: Some(PromptSource::Chat(prompt)),
        recalled: vec![4],
        memory_incarnation: Some("old".into()),
        ..Default::default()
    };
    // The disposable runtime now represents a vanished store between selection and submission.
    let path = rig.root.join("data/memory.db");
    assert!(!path.try_exists().unwrap());
    let server = serve(rig.model.clone(), vec![answer("ok", 40)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    assert!(turn.wait().await.is_ok());
    let sent = texts(&server.await.unwrap()[0]);
    assert!(sent.last().unwrap().contains("请继续") && !sent.join("\n").contains("原库记录"));
    assert_eq!(
        rig.events("wake_briefing_submitted")[0]["recalled"],
        json!([])
    );
    assert!(
        !path.try_exists().unwrap(),
        "ChatOnly delivery initialized an absent memory database"
    );
}

async fn compacted_owner_with_card(label: &str) -> Rig {
    let mut rig = rig(label, window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let store = store::Store::open(&rig.context).unwrap();
    let seed = rig.request("before-rotation", "original");
    store.admit(&seed).unwrap();
    store
        .checkpoint(
            &seed.id,
            None,
            Some(json!({
                "through": 1, "purpose": "rotation", "summary": "prior context"
            })),
        )
        .unwrap();
    store
        .finish(&seed.id, &Status::Completed("ok".into()), None)
        .unwrap();
    assert!(store
        .has_compaction_checkpoint(OWNER, &rig.generation)
        .unwrap());
    drop(store);
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line(
            "8808",
            OWNER,
            None,
            "unverified orchard",
            Some("owner:console"),
        )
        .unwrap();

    rig
}

#[tokio::test]
async fn missing_plan_after_compaction_cannot_create_a_new_receipt_or_restore_a_card() {
    let rig = compacted_owner_with_card("missing-plan-rotation").await;
    let delivery = TurnDelivery {
        wake_reason: Some("private".into()),
        prompt: Some(PromptSource::Rendered {
            snapshot: false,
            briefing: true,
            history_slot: None,
            material_span: None,
            material_tracked: true,
            instruction_spans: Vec::new(),
        }),
        ..Default::default()
    };
    let server = serve(rig.model.clone(), vec![answer("ok", 20)]);
    let request = rig.request("missing-plan", "mandatory body");
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait())
        .await
        .unwrap();
    assert!(result.is_ok(), "{result:?}");
    let sent = texts(&server.await.unwrap()[0]).join("\n");
    assert!(sent.contains("mandatory body") && !sent.contains("unverified orchard"));
    for kind in [
        "user_reassembled",
        "wake_briefing",
        "wake_briefing_submitted",
        "wake_briefing_confirmed",
    ] {
        assert!(
            rig.events(kind).is_empty(),
            "invented {kind} without a verified plan"
        );
    }
}

fn seed_shared_event(rig: &Rig, summary: &str, participants: &[String]) -> i64 {
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    store
        .for_reader(OWNER)
        .write_dated_event(&crate::memory::NewDatedEvent {
            occurred_at: "2026-01-01",
            saved_at: Some(1),
            participants,
            summary,
            sources: &[],
            provenance: "inference",
            source_kind: "live_note",
        })
        .unwrap()
}

#[tokio::test]
async fn relationship_masks_shared_event_before_clipping_without_material() {
    let mut rig = rig("event-mask", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["memory"] = json!({"enabled": false});
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let generated = "fixture-event-console-proof";
    std::fs::write(rig.root.join("data/console-token"), generated).unwrap();
    let summary = format!("{}{}", "谷".repeat(100), "ae".repeat(24));
    seed_shared_event(&rig, &summary, &[generated.into()]);
    for _ in 0..2 {
        let delivered = rig.model_wake(OWNER).await.join("\n");
        assert!(delivered.contains("谷谷谷") && delivered.contains("【共同经历】"));
        assert!(
            !delivered.contains(&"ae".repeat(8)),
            "partial token in a shared event"
        );
        assert!(!delivered.contains(generated), "unmasked participant");
    }
}

#[tokio::test]
async fn rebuilt_reminder_rechecks_shared_event_after_tool_step() {
    let rig = compacted_owner_with_card("rebuilt-reminder").await;
    let id = seed_shared_event(&rig, "removed orchard", &[]);
    let delivery = TurnDelivery {
        wake_reason: Some("wakeReminder".into()),
        prompt: Some(PromptSource::Rendered {
            snapshot: false,
            briefing: false,
            history_slot: None,
            material_span: None,
            material_tracked: true,
            instruction_spans: Vec::new(),
        }),
        ..Default::default()
    };
    let request = rig.request("reminder", "【提醒】fixture");
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    let (mut first, _) = tokio::time::timeout(Duration::from_secs(10), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    let body = read_body(&mut first).await;
    assert!(texts(&body).join("\n").contains("removed orchard"));
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .for_reader(OWNER)
        .supersede_dated_event(id, 999)
        .unwrap();
    let call = json!({"key":OWNER, "token":"", "query":"weather"});
    let response = sse(&[
        json!({"id":"test-reminder","object":CHUNK,"model":"fake","choices":[{"index":0,
            "delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-test","type":"function",
                "function":{"name":"memory_search","arguments":call.to_string()}}]},"finish_reason":null}]}),
        json!({"id":"test-reminder","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}}),
    ]);
    first.write_all(response.as_bytes()).await.unwrap();
    drop(first);
    let server = serve(rig.model.clone(), vec![answer("ok", 20)]);
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait())
        .await
        .unwrap();
    assert!(
        !rig.events("tool_started").is_empty(),
        "the intervening tool must execute"
    );
    if result.is_ok() {
        let second = texts(&server.await.unwrap()[0]).join("\n");
        assert!(
            !second.contains("removed orchard"),
            "reused stale shared history after the tool"
        );
    } else if let Err(reason) = result {
        assert!(
            reason.contains(crate::briefing::WAKE_BRIEFING_CHANGED),
            "{reason}"
        );
        assert!(!server.is_finished(), "a stale reminder reached the model");
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn w2_delivery_disabled_material_still_verifies_the_owner_card() {
    let mut rig = rig("disabled-card", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let summary = "approved orchard";
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line("8808", OWNER, None, summary, Some("owner:console"))
        .unwrap();
    rig.cfg["memory"] = json!({"enabled": false});
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let sent = rig.model_wake(OWNER).await.join("\n");
    assert!(sent.contains(summary));
    assert!(!sent.contains(crate::prompt::RECALL_HEADER));
}

#[tokio::test]
async fn reassembly_cannot_authorize_a_corrected_card_in_an_earlier_round() {
    let rig = compacted_owner_with_card("changed-replay-card").await;
    assert!(rig
        .model_wake(OWNER)
        .await
        .join("\n")
        .contains("unverified orchard"));
    let wake = rig.wake(OWNER, "late-replay-card");
    let full = wake
        .full_projection()
        .expect("second wake should have a full alternative");
    assert!(full.text.contains("unverified orchard"));
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line(
            "8808",
            OWNER,
            Some("unverified orchard"),
            "verified garden",
            Some("owner:console"),
        )
        .unwrap();

    // The full alternative is already in use, as after clipping the delta base.
    let delivery = TurnDelivery {
        briefing: Some(wake.record),
        prompt: Some(PromptSource::Rendered {
            snapshot: wake.has_snapshot,
            briefing: true,
            history_slot: Some(wake.history_slot),
            material_span: full.material.span(),
            material_tracked: true,
            instruction_spans: full.instruction_spans,
        }),
        relationships: full.relationships,
        recalled: wake.recalled,
        memory_incarnation: wake.memory_incarnation,
        ..Default::default()
    };
    let request = rig.request("late-replay-card", &full.text);
    let server = serve(rig.model.clone(), vec![answer("ok", 20)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait())
        .await
        .unwrap();
    if result.is_ok() {
        let sent = texts(&server.await.unwrap()[0]).join("\n");
        assert!(
            !sent.contains("unverified orchard"),
            "reassembled prompt retained the earlier corrected card"
        );
        assert!(sent.contains("verified garden"));
    } else if let Err(reason) = result {
        assert!(
            reason.contains(crate::briefing::WAKE_BRIEFING_CHANGED),
            "{reason}"
        );
        assert!(!server.is_finished(), "a stale request reached the model");
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn w2_delivery_rechecks_owner_correction_after_wake_assembly() {
    let mut rig = rig("late-owner-card", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let write = |previous, next| {
        crate::memory::open_store(&rig.context, &rig.cfg)
            .unwrap()
            .correct_card_line("8808", OWNER, previous, next, Some("owner:console"))
            .unwrap();
    };
    write(None, "first orchard");
    let wake = rig.wake(OWNER, "late-card");
    assert!(wake.text.contains("first orchard"));
    write(Some("first orchard"), "second orchard");
    let delivery = TurnDelivery {
        full_prompt: wake.full_projection(),
        briefing: Some(wake.record),
        prompt: Some(PromptSource::Rendered {
            snapshot: wake.has_snapshot,
            briefing: true,
            history_slot: Some(wake.history_slot),
            material_span: wake.material_span,
            material_tracked: true,
            instruction_spans: wake.instruction_spans,
        }),
        relationships: wake.relationships,
        recalled: wake.recalled,
        memory_incarnation: wake.memory_incarnation,
        ..Default::default()
    };
    let request = rig.request("late-card", &wake.text);
    let server = serve(rig.model.clone(), vec![answer("ok", 20)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), turn.wait())
        .await
        .unwrap();
    if result.is_ok() {
        let sent = texts(&server.await.unwrap()[0]).join("\n");
        assert!(
            !sent.contains("first orchard"),
            "submitted a corrected owner card"
        );
    } else if let Err(reason) = result {
        assert!(
            reason.contains(crate::briefing::WAKE_BRIEFING_CHANGED),
            "{reason}"
        );
        assert!(
            !server.is_finished(),
            "the request already reached the model"
        );
        server.abort();
        let _ = server.await;
    }
    let fresh = rig.model_wake(OWNER).await.join("\n");
    assert!(!fresh.contains("first orchard") && fresh.contains("second orchard"));
}

#[tokio::test]
async fn w2_material_b23_owner_correction_retires_only_the_superseded_section_on_replay() {
    use crate::prompt::BRIEFING_RETRIEVAL_TEXT;
    let mut rig = rig("current-owner", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let prior = "青瓷杯不能换";
    let current = "改用玻璃杯不能加冰";
    let quote = "引文【简报节 impressions】不能调整 orchardmarker";
    rig.history_row(OWNER, 1, quote);
    let id = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        store
            .correct_card_line("8808", OWNER, None, prior, Some("owner:console"))
            .unwrap();
        store
            .for_reader(OWNER)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: None,
                content: "orchardmarker 山路通向茶室",
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap()
            .id
    };
    let first = rig.model_wake(OWNER).await;
    let original = rig.events("user");
    let unchanged = rig.model_wake(OWNER).await;
    for copy in [&first, &unchanged] {
        let body = copy.join("\n");
        assert!(body.contains("青瓷杯【已隐藏】换"));
        assert!(body.contains(BRIEFING_RETRIEVAL_TEXT));
        assert!(body.contains("引文【简报节 impressions】【已隐藏】调整"));
        assert!(body.contains("山路通向茶室"));
    }
    crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .correct_card_line("8808", OWNER, Some(prior), current, Some("owner:console"))
        .unwrap();
    let corrected = rig.model_wake(OWNER).await.join("\n");
    assert!(corrected.contains("改用玻璃杯【已隐藏】加冰"));
    assert!(
        !corrected.contains("青瓷杯"),
        "the final request still replays a superseded owner impression"
    );
    assert!(corrected.contains("引文【简报节 impressions】【已隐藏】调整"));
    assert!(corrected.contains(BRIEFING_RETRIEVAL_TEXT));
    assert!(corrected.contains("山路通向茶室"));
    assert_eq!(rig.events("user")[0], original[0]);
    let receipts = rig.events("wake_briefing_submitted");
    assert_eq!(receipts[0]["recalled"], json!([id]));
    assert_eq!(receipts[1]["recalled"], json!([]));
    assert_eq!(receipts[2]["recalled"], json!([]));
    rig.history_row("group:401", 2, quote);
    for _ in 0..2 {
        let group = rig.model_wake("group:401").await.join("\n");
        assert!(group.contains("引文【简报节 impressions】【已隐藏】调整"));
        assert!(group.contains(BRIEFING_RETRIEVAL_TEXT));
        assert!(
            !group.contains("青瓷杯")
                && !group.contains("玻璃杯")
                && !group.contains("山路通向茶室")
        );
    }
}

#[tokio::test]
async fn w2_material_b23_masking_keeps_live_and_replayed_instruction_ownership_identical() {
    use crate::prompt::BRIEFING_RETRIEVAL_TEXT as rule;
    let mut rig = rig("masked-live", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let prefix = format!("普通引文 \"{}\\u0061\" 不能删。\n", "a".repeat(47));
    let current = RenderedProjection::tracked(
        format!("{prefix}{rule}尾部"),
        vec![(prefix.len(), prefix.len() + rule.len())],
        None,
    );
    let expected = format!("普通引文 \"***\" 【已隐藏】删。\n{rule}尾部");
    let first = rig
        .deliver_projection("live", current, None, &[], "fixture")
        .await;
    assert!(
        first == expected,
        "live masked user text and rule must match the stored projection"
    );
    let replay = texts(&rig.turn("reopen-live", "继续", answer("ok", 40)).await);
    assert!(replay.contains(&expected));
}

#[tokio::test]
async fn w2_material_empty_submission_keeps_verified_prior_installation_separate() {
    let mut rig = rig("empty-held", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let store = store::Store::open(&rig.context).unwrap();
    // Simulate an installation predating per-turn confirmations. A temporarily
    // unavailable reader makes no claim about the incarnation of an empty submission.
    for (turn, seen, prior) in [
        ("offline", None, true),
        ("unchanged", Some("original"), true),
        ("restored", Some("replacement"), false),
    ] {
        let request = rig.request(turn, "继续");
        let record = json!({
            "generation": 3,
            "installed": {"generation": 3, "recalled": [8, 4], "memoryIncarnation": "original"},
            "pending": {"generation": 3, "rpcId": turn, "full": false, "recalled": [], "memoryIncarnation": seen},
        });
        store
            .admit_with_briefing(&request, &mut request.user_message(), Some(record), None)
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        store
            .finish_confirming_briefing(
                turn,
                &Status::Completed("ok".into()),
                Some(&Event::Assistant {
                    text: "ok".into(),
                    raw: Value::Null,
                    message: ChatMessage::assistant("ok"),
                }),
                None,
                Some(&[]),
                seen,
            )
            .unwrap();
        let installed = store.wake_briefing(OWNER, &rig.generation).unwrap();
        let ids = if prior { vec![8, 4] } else { Vec::new() };
        assert_eq!(
            installed["installed"]["recalled"],
            json!(ids),
            "an empty submission must preserve the last verified installation until replacement"
        );
        let mut held = crate::briefing_delivery::plan(&installed).held;
        crate::briefing_delivery::filter_held_for_incarnation(
            &installed,
            &mut held,
            Some("original"),
        );
        assert_eq!(held, ids);
        let confirmed = rig.events("wake_briefing_confirmed").pop().unwrap();
        assert_eq!(confirmed["recalled"], json!([]));
        assert_eq!(confirmed["memoryIncarnation"], json!(seen));
    }
}

#[tokio::test]
async fn w2_material_persisted_mask_remaps_rule_and_optional_block() {
    use crate::prompt::{BRIEFING_RETRIEVAL_TEXT as rule, RECALL_HEADER};
    let mut rig = rig("persisted-mask", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    // The record masker recognizes this synthetic shape only after decoding the quoted string.
    let prefix = format!("普通引文 \"{}\\u0061\" 不能删。\n", "a".repeat(47));
    let block = format!("{RECALL_HEADER}\n不应重放的旧块\n\n");
    let end = prefix.len() + block.len();
    let current = RenderedProjection::tracked(
        format!("{prefix}{block}{rule}尾部"),
        vec![(end, end + rule.len())],
        Some((prefix.len(), end)),
    );
    let first = rig
        .deliver_projection("masked", current, None, &[], "fixture")
        .await;
    assert!(first.contains(rule) && !first.contains("旧块"));
    let stored = rig.events("user");
    let canonical: ChatMessage = serde_json::from_value(stored[0]["message"].clone()).unwrap();
    assert!(canonical.content.first_text().unwrap().contains("\"***\""));
    let replay = texts(&rig.turn("reopen-masked", "继续", answer("ok", 40)).await);
    assert!(
        replay.contains(&format!("普通引文 \"***\" 【已隐藏】删。\n{rule}尾部")),
        "record masking displaced the Material boundary or retrieval instruction on replay"
    );
    assert_eq!(stored[0]["text"], canonical.content.first_text().unwrap());
    assert_eq!(rig.events("user")[0], stored[0]);
}

#[tokio::test]
async fn w2_material_persisted_residual_budget_survives_replay_filter_growth() {
    use crate::briefing::estimate_tokens;
    use crate::turn_engine::{TurnControl, TurnEngine, TurnPayload};
    let mut rig = rig("residual", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    crate::initial_prompts::set(&rig.context, &rig.cfg, OWNER, &"林".repeat(140), 1).unwrap();
    let protected = crate::initial_prompts::format_injection(&rig.context, &rig.cfg, OWNER);
    let available = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let reader = store.for_reader(OWNER);
        let ids = ["甲", "乙"].map(|label| {
            reader
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: None,
                    content: &format!("orchardguide 庄园标牌{label}{}", "白".repeat(20)),
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id
        });
        let rows = reader
            .visible_hits_by_ids(&ids, crate::prompt::now_ms())
            .unwrap();
        let items = crate::prompt::format_recall_items(&rows, &rig.cfg);
        let (block, _) =
            crate::prompt::render_recall_block(&rows, &items, 2, 1_000, (2, &[]), false, &rig.cfg);
        estimate_tokens(&block) + 75
    };
    rig.cfg["memory"] = json!({"enabled": true, "layers": {
        "relationshipTokens": 1, "materialTokens": estimate_tokens(&protected) - 1 + available
    }});
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    crate::conversation_state::update_raw(&rig.context, |state| {
        state["conversations"][OWNER]["unread"] = json!([{"text":"orchardguide", "isSelf":false}]);
        Ok(())
    })
    .unwrap();
    let token = crate::social_state::token(&rig.context, OWNER).unwrap();
    let server = serve(rig.model.clone(), vec![answer("[SILENT]", 40)]);
    let out = TurnEngine::new(&rig.context, &rig.cfg, true)
        .unwrap()
        .with_preview_wake_snapshot()
        .run(crate::turn_engine::TurnRequest {
            key: OWNER.into(),
            reason: "private".into(),
            inbound: vec![],
            prompt_refs: vec![],
            cfg: rig.cfg.clone(),
            control: TurnControl::default_harness(),
            payload: TurnPayload::Reserved2 {
                harness_prompt: "【你的身份】云".into(),
                self_identity: None,
                dispatch_token: token,
                dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                dispatch_wake: None,
                retries_remaining: Some(false),
            },
        })
        .await;
    assert!(out.is_completed(), "{out:?}");
    let first = texts(&server.await.unwrap()[0]).pop().unwrap();
    assert!(first.contains(&protected));
    assert_eq!(first.matches("庄园标牌").count(), 2);
    let confirmed = rig.events("wake_briefing_confirmed");
    assert_eq!(confirmed[0]["recalled"].as_array().unwrap().len(), 2);
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["白"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let replay = texts(&rig.turn("reopen-residual", "继续", answer("ok", 40)).await);
    let text = replay.iter().find(|t| t.contains(&protected)).unwrap();
    let start = text.find(crate::prompt::RECALL_HEADER).unwrap();
    let end = text[start..].find("\n\n").unwrap() + start + 2;
    assert!(
        estimate_tokens(&text[start..end]) <= available,
        "replay consumed the Relationship reservation after model filtering"
    );
    assert_eq!(text.matches("庄园标牌").count(), 1);
    assert!(text.contains("【已隐藏】"));
    assert_eq!(rig.events("wake_briefing_confirmed"), confirmed);
}

#[tokio::test]
async fn w2_material_masks_whole_fields_before_clipping_and_filtering() {
    let mut rig = rig("material-mask-before-cut", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let generated = "fixture-ephemeral-console-proof";
    std::fs::write(rig.root.join("data/console-token"), generated).unwrap();
    let clipped = "ab".repeat(24);
    let split = format!("{}cdef{}", "af".repeat(10), "bf".repeat(12));
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["cdef"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let (id, inc) = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let reader = store.for_reader(OWNER);
        let write = |subject: &str, content: &str| {
            reader
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("private"),
                    kind: "fact",
                    subject: Some(subject),
                    content,
                    tags: None,
                    source: "fixture",
                    importance: 0.9,
                })
                .unwrap()
                .id
        };
        let id = write(
            &format!("topic {split} {generated}"),
            &format!("{}{clipped}", "羊".repeat(100)),
        );
        write(&format!("hint {split}"), "other");
        (id, store.incarnation().unwrap())
    };
    let block = crate::prompt::RECALL_HEADER;
    let projection = RenderedProjection::tracked(
        format!("prefix{block}suffix"),
        Vec::new(),
        Some((6, 6 + block.len())),
    );
    let first = rig
        .deliver_projection("mask-clip", projection, None, &[id], &inc)
        .await;
    let check = |text: &str| {
        assert!(
            text.contains("羊羊羊"),
            "the selected row did not reach the model"
        );
        assert!(
            !text.contains(&"ab".repeat(8)),
            "excerpt exposed a token prefix"
        );
        assert!(
            !text.contains(&"af".repeat(8)),
            "term filtering split a token"
        );
        assert!(
            !text.contains(generated),
            "a file-only credential reached the model"
        );
        assert!(text.contains("topic"), "selected subject missing");
        assert!(text.contains("hint"), "masked index hint missing");
    };
    check(&first);
    let replay = texts(&rig.turn("mask-clip-replay", "继续", answer("ok", 40)).await);
    assert!(replay.iter().any(|text| text.contains("羊羊羊")));
    check(replay.iter().find(|text| text.contains("羊羊羊")).unwrap());
}

#[tokio::test]
async fn w2_material_masked_budget_preserves_instructions_and_order_on_reopened_replay() {
    use crate::briefing::estimate_tokens;
    use crate::prompt::{BRIEFING_RETRIEVAL_TEXT as rule, RECALL_HEADER};
    for reconstruct in [false, true] {
        let mut rig = rig("material-budget", projection_window(), |_| unreachable!()).await;
        rig.mimic();
        let (ids, inc, block) = {
            let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
            let reader = store.for_reader(OWNER);
            let insert = |content| {
                reader
                    .write(&crate::memory::NewMemory {
                        owner_type: "session",
                        scope: Some("private"),
                        kind: "fact",
                        subject: None,
                        content,
                        tags: None,
                        source: "fixture",
                        importance: 0.9,
                    })
                    .unwrap()
                    .id
            };
            let b = insert("乙在山谷等候");
            let a = insert("甲在山顶等候");
            let c = insert("丙在河边的旧木桥旁等候");
            let rows = reader
                .visible_hits_by_ids(&[a, b, c], crate::prompt::now_ms())
                .unwrap();
            let items = crate::prompt::format_recall_items(&rows, &rig.cfg);
            let (block, ids) = crate::prompt::render_recall_block(
                &rows,
                &items,
                3,
                1_000,
                (3, &[]),
                false,
                &rig.cfg,
            );
            assert_eq!(ids, [a, b, c]);
            (ids, store.incarnation().unwrap(), block)
        };
        let limit = estimate_tokens(&block);
        rig.cfg["memory"] = json!({"enabled": true, "layers": {"materialTokens": limit}});
        rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能", "fact"]);
        assert!(
            estimate_tokens(&crate::model_view::strip_from_model_text(&block, &rig.cfg)) > limit
        );
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        if reconstruct {
            rig.seed(1..=1, |_| "山".repeat(PROJECTION_HISTORY_TOKENS), json!({}));
        }
        let project = |prefix: &str| {
            let start = prefix.len();
            let end = start + block.len();
            RenderedProjection::tracked(
                format!("{prefix}{block}{rule}普通正文不能删去。"),
                vec![(end, end + rule.len())],
                Some((start, end)),
            )
        };
        let sent = rig
            .deliver_projection(
                "bounded",
                project("增量🌳\n"),
                Some(project("完整🌳\n")),
                &ids,
                &inc,
            )
            .await;
        assert_eq!(
            rig.events("model_attempt_started").last().unwrap()["omittedRounds"],
            usize::from(reconstruct)
        );
        assert!(sent.starts_with(if reconstruct {
            "完整🌳"
        } else {
            "增量🌳"
        }));
        let check = |text: &str| {
            let start = text.find(RECALL_HEADER).unwrap();
            let end = text
                .find(rule)
                .expect("bridge instruction was filtered or displaced");
            assert!(text.ends_with("普通正文【已隐藏】删去。"));
            assert!(!text.contains("fact"));
            let material = &text[start..end];
            let actual = estimate_tokens(material);
            assert!(
                actual <= limit,
                "final masked Material used {actual} tokens, budget {limit}"
            );
            assert!(material.find("甲在山顶").unwrap() < material.find("乙在山谷").unwrap());
            assert!(!material.contains("丙在河边"));
        };
        check(&sent);
        for kind in ["wake_briefing_submitted", "wake_briefing_confirmed"] {
            let receipts = rig.events(kind);
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0]["recalled"], json!(&ids[..2]), "{kind}");
        }
        let original = rig.events("user");
        let replay = texts(&rig.turn("reopen", "继续", answer("ok", 40)).await);
        check(replay.iter().find(|s| s.contains(rule)).unwrap());
        assert_eq!(&rig.events("user")[..original.len()], original.as_slice());
        assert_eq!(
            rig.events("wake_briefing_confirmed")[0]["recalled"],
            json!(&ids[..2])
        );
    }
}

#[tokio::test]
async fn w2_material_empty_and_legacy_never_submit_unprojected_ids() {
    use crate::prompt::{BRIEFING_RETRIEVAL_TEXT as rule, RECALL_HEADER};
    let mut rig = rig("material-empty", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let (id, inc) = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let id = store
            .for_reader(OWNER)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: None,
                content: "从未进入正文的候选",
                tags: None,
                source: "fixture",
                importance: 0.9,
            })
            .unwrap()
            .id;
        (id, store.incarnation().unwrap())
    };
    let mut ordinary = bridge_user_message(
        ChatMessage::user("旧版正文不能删。"),
        &PromptSource::Rendered {
            snapshot: false,
            briefing: false,
            history_slot: None,
            material_span: None,
            material_tracked: false,
            instruction_spans: Vec::new(),
        },
    );
    assert!(!replace_material_in_message(&mut ordinary, ""));
    assert_eq!(ordinary.content.first_text(), Some("旧版正文不能删。"));
    let known = format!("用户引用{RECALL_HEADER}，不能删。");
    let legacy = "旧版正文不能删。".to_owned();
    let lost = format!("边界不明{RECALL_HEADER}过时秘密");
    for (name, body, tracked, selection) in [
        ("known", known, true, vec![id]),
        ("legacy", legacy, false, vec![id]),
        ("gap", lost, false, vec![]),
    ] {
        let projection = RenderedProjection {
            text: format!("{body}{rule}"),
            instruction_spans: vec![(body.len(), body.len() + rule.len())],
            material: MaterialOwnership::from_rendered(None, tracked),
            relationships: Vec::new(),
        };
        let sent = rig
            .deliver_projection(name, projection, None, &selection, &inc)
            .await;
        // A legacy Briefing with no owned span can still contain an
        // index-only hint. No candidate or guessed body may survive.
        let expected = if !tracked {
            format!("{LEGACY_MATERIAL_GAP}\n\n{rule}")
        } else {
            format!("{}{rule}", body.replace("不能", "【已隐藏】"))
        };
        assert_eq!(sent, expected);
        let replay = texts(
            &rig.turn(&format!("reopen-{name}"), "继续", answer("ok", 40))
                .await,
        );
        assert!(
            replay.contains(&expected),
            "reopened projection lost instruction or body"
        );
        for kind in ["wake_briefing_submitted", "wake_briefing_confirmed"] {
            assert_eq!(
                rig.events(kind).last().unwrap()["recalled"],
                json!([]),
                "{name} {kind} claimed an ID absent from the model request"
            );
        }
    }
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
        let full_prompt = wake.full_projection();
        let delivery = TurnDelivery {
            briefing: Some(wake.record),
            full_prompt,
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
    // Install the initial prompt and memory store before preparing the first job.
    let _ = rig.wake(OWNER, "prime");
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
async fn extraction_a_summary_cannot_create_an_unattributed_dated_event() {
    let rig = rig("compaction-events", rotating(json!({})), |_| {
        Ok("摘要：去了海边。\nEVENTS_JSON:[{\"occurredAt\":\"2025-09-15\",\"summary\":\"去海边\"}]".into())
    }).await;
    rig.seed(
        1..=5,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":30_000}}),
    );
    rig.sleep(10);
    assert_eq!(
        rig.prepare(),
        Err(crate::digest::DigestError::Output("malformed-summary"))
    );
    rig.turn("compaction-ev-6", "现在回复", answer("好的", 30_000))
        .await;
    assert!(rig.events("checkpoint").is_empty());
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    assert!(store
        .for_reader(OWNER)
        .dated_events(Some(OWNER), 10)
        .unwrap()
        .is_empty());
    assert!(store
        .for_reader(OWNER)
        .digest_cursor("inbound")
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn harness_history_pressure_ignores_retired_turn_limits() {
    let rig = rig(
        "cap-by-max-tokens",
        json!({
            "model": "fake-chat",
            "contextTokens": {"fake-chat": 1_000_000},
            "maxTokens": 20_000,
            "maxSteps": 8,
        }),
        |_| Ok("unexpected summary".to_string()),
    )
    .await;
    // Even the full retired allowance would have triggered a checkpoint at 16,400.
    rig.seed(1..=11, long_prompt, json!({}));
    let body = rig.turn("cap-12", "现在回复", answer("好的", 12)).await;
    assert!(
        rig.summaries().is_empty(),
        "a retired setting triggered a paid summary"
    );
    assert!(rig.events("checkpoint").is_empty());
    assert!(contains(&texts(&body), "第1轮"));
    assert!((16_401..=820_000).contains(&request_tokens(&body)));
}

#[tokio::test(flavor = "current_thread")]
async fn harness_history_pressure_still_checkpoints_on_a_smaller_route() {
    let rig = rig(
        "checkpoint-by-route",
        json!({"model":"fake-chat","contextTokens":{"fake-chat":20_000}}),
        |_| Ok("摘要：较早的记录。".to_string()),
    )
    .await;
    rig.seed(1..=11, long_prompt, json!({}));
    assert_eq!(rig.prepare(), Ok(true));
    let body = rig.turn("cap-12", "现在回复", answer("好的", 12)).await;
    let checkpoints = rig.events("checkpoint");
    assert_eq!(
        checkpoints.len(),
        1,
        "expected budget checkpoint: {checkpoints:?}"
    );
    assert_eq!(checkpoints[0]["purpose"], "budget");
    assert!(request_tokens(&body) <= 16_400, "{}", request_tokens(&body));
}

/// The simulation projection and admitted Harness packet share real receipts.
/// Equal wording alone is never sufficient to connect them.
#[tokio::test(flavor = "current_thread")]
async fn extraction_one_reading_persists_the_candidate_and_digest_without_covering_the_missing_row()
{
    let mut rig=rig("extraction",rotating(json!({})),|n| {
        Ok(match n {
            1=>json!({"summary":"接着处理更正 #1 #3。","memory":{
                "complete":true,"sources":[1,3],
                "memories":[
                    {"seq":1,"quote":"以后请用中文","content":"以后请用中文"},
                    {"seq":1,"quote":"喜欢骑车","content":"喜欢骑车"}
                ],
                "cards":[{"personId":"8808","summary":"喜欢骑车","evidence":[{"seq":1,"quote":"喜欢骑车"}]}],
                "events":[{"occurredAt":"2025-09-15","participants":["8808"],
                "summary":"去了海边","sourceSeqs":[3],"quote":"2025-09-15 去了海边"}]
            }}),
            2=>json!({"memory":{"complete":true,"sources":[2],"memories":[],"cards":[],"events":[]}}),
            _ => panic!("a receipted reading was repeated")
        }.to_string())
    }).await;
    rig.mimic();
    rig.cfg["memory"]["learning"]["mode"] = json!("shared");
    rig.cfg["memory"]["autoFlush"]["minIntervalMinutes"] = json!(0);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
    let one = rig.history_row(OWNER, 1, "这次先用英文。以后请用中文。我喜欢骑车");
    rig.history_row(OWNER, 2, "not seen by the Harness");
    let three = rig.history_row(OWNER, 3, "改用中文。2025-09-15 去了海边");
    let covered = rig.history_seed(
        "seen",
        json!({"padding":"木".repeat(5_000),"messages":[one,three]}),
    );
    rig.sleep(10);
    assert_eq!(
        rig.prepare(),
        Ok(true),
        "the continuation survives an independent memory commit"
    );
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].1.contains("not seen by the Harness"));
    let cursor = || {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let reader = store.for_reader(OWNER);
        assert_eq!(
            reader.active_memories_for_hygiene().unwrap().len(),
            2,
            "two distinct claims from one source"
        );
        assert_eq!(reader.visible_cards().unwrap().len(), 1);
        let events = reader.dated_events(Some(OWNER), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sources[0].message_seq, Some(3));
        reader.digest_cursor("msg").unwrap().unwrap().through
    };
    assert_eq!(cursor(), 1, "a later anchor cannot cover a missing row");
    let response = rig.wake_turn("adopt").await;
    assert!(contains(&texts(&response), "接着处理更正"));
    assert_eq!(rig.events("checkpoint")[0]["through"], covered);
    assert_eq!(rig.summaries().len(), 1);
    assert_eq!(cursor(), 1, "adoption earns no Digest coverage");
    rig.digest();
    assert_eq!(cursor(), 3);
    let seen = rig.summaries();
    assert!(seen[1].1.contains("not seen by the Harness"));
    assert!(!seen[1].1.contains("骑车") && !seen[1].1.contains("海边"));
    rig.digest();
    assert_eq!(rig.summaries().len(), 2);
}

impl Rig {
    fn digest(&self) {
        assert_eq!(self.run_digest(), crate::task_runs::Finish::Succeeded);
    }

    fn run_digest(&self) -> crate::task_runs::Finish {
        let tasks = crate::task_runs::TaskStore::open(
            self.context.data_dir().join("tasks"),
            crate::task_runs::StoreLimits::default(),
            crate::task_runs::credential_redactor(Vec::new()),
        )
        .unwrap_or_else(|_| panic!("fixture digest"));
        let crate::task_runs::Claim::Started(mut log) = tasks.claim(
            "memory-digest",
            crate::task_runs::RunSource::Manual,
            None,
            None,
            "test",
            crate::parity_clock::now_ms(),
        ) else {
            panic!("claim")
        };
        let status = crate::digest::run(
            &self.context,
            crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
            &mut log,
            &AtomicBool::new(false),
        );
        log.finish(status.clone(), crate::parity_clock::now_ms())
            .unwrap_or_else(|_| panic!("fixture digest"));
        status
    }
}

#[tokio::test]
async fn capacity_revalidates_stale_material_before_refusing_the_required_prompt() {
    fit_after_withdrawal(false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn capacity_live_shrink_rechecks_withdrawn_material_before_refusal() {
    fit_after_withdrawal(true).await;
}

async fn fit_after_withdrawal(shrink_after_fit: bool) {
    use crate::prompt::BRIEFING_RETRIEVAL_TEXT as rule;

    let mut rig = rig(
        "stale-material-capacity",
        projection_window(),
        |_| unreachable!(),
    )
    .await;
    rig.mimic();
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["不能"]);
    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();

    let prefix = "【简报 revision=fixture generation=0】\n";
    let tail = "普通正文不能删去。";
    let project = |material: &str| {
        let start = prefix.len();
        let end = start + material.len();
        RenderedProjection::tracked(
            format!("{prefix}{material}{rule}{tail}"),
            vec![(end, end + rule.len())],
            (start != end).then_some((start, end)),
        )
    };

    let expected = rig
        .deliver_projection("required-only", project(""), None, &[], "fixture")
        .await;
    assert_eq!(expected, format!("{prefix}{rule}普通正文【已隐藏】删去。"));
    let required_input = rig.events("model_attempt_started")[0]["estimatedInputTokens"]
        .as_u64()
        .unwrap();
    rig.reset(false);
    // Set the shared limit to exactly what the unchanged required body needs.
    // The same request with the recalled block intact cannot fit this route.
    let mut narrow = rig.cfg.clone();
    narrow["harness"]["contextTokens"]["fake-chat"] =
        json!(required_input + u64::from(routes::DEFAULT_MAX_OUTPUT_TOKENS));
    let file = rig.root.join("config/config.json");
    if shrink_after_fit {
        BEFORE_MODEL_SUBMISSION.set(Some(Box::new(move || {
            std::fs::write(file, narrow.to_string()).unwrap();
        })));
    } else {
        rig.cfg = narrow;
        std::fs::write(file, rig.cfg.to_string()).unwrap();
    }

    let (material, ids, incarnation) = {
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        let reader = store.for_reader(OWNER);
        let id = reader
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: None,
                content: "withdrawn ridge",
                tags: None,
                source: "fixture",
                importance: 0.8,
            })
            .unwrap()
            .id;
        let rows = reader
            .visible_hits_by_ids(&[id], crate::prompt::now_ms())
            .unwrap();
        let items = crate::prompt::format_recall_items(&rows, &rig.cfg);
        let (block, ids) =
            crate::prompt::render_recall_block(&rows, &items, 1, 1_000, (1, &[]), false, &rig.cfg);
        assert_eq!(ids, [id]);
        assert!(block.contains("withdrawn ridge"));
        assert_eq!(
            store
                .conn()
                .execute("UPDATE memory SET archived=1 WHERE id=?1", [id])
                .unwrap(),
            1
        );
        (block, ids, store.incarnation().unwrap())
    };

    let sent = rig
        .deliver_projection("withdrawn", project(&material), None, &ids, &incarnation)
        .await;
    assert_eq!(sent, expected);
    assert_eq!(
        rig.events("model_attempt_started").last().unwrap()["estimatedInputTokens"],
        required_input
    );
    for kind in ["wake_briefing_submitted", "wake_briefing_confirmed"] {
        let receipts = rig.events(kind);
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts.last().unwrap()["recalled"], json!([]), "{kind}");
    }
}

/// Use the same model as the default Chat fixture through an explicit Responses route.
fn responses_rotation() -> Value {
    rotating(json!({"routes":[{"id":"fake-chat","model":"fake-chat","protocol":"responses"}]}))
}

/// Both the one-shot JSON and foreground stream carry the same usage receipt.
fn responses_fixture(text: &str, streaming: bool) -> String {
    let response = json!({"id":"fixture-response","object":"response","model":"fake-chat",
        "status":"completed","output":[{"id":"result","type":"message","role":"assistant",
        "status":"completed","content":[{"type":"output_text","text":text}]}],
        "usage":{"input_tokens":80,"output_tokens":12,"total_tokens":92,
            "input_tokens_details":{"cached_tokens":70},"output_tokens_details":{"reasoning_tokens":4}}});
    if streaming {
        sse(&[
            json!({"type":"response.output_text.delta","delta":text,"output_index":0,"item_id":"result"}),
            json!({"type":"response.completed","response":response}),
        ])
    } else {
        let body = response.to_string();
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }
}

fn responses_texts(wire: &Value) -> Vec<String> {
    wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect()
}

#[derive(Clone, Copy)]
enum GroupChange {
    Reorder,
    Rename,
    Join,
    Eviction,
    Correction,
    Revocation,
    Rebuild,
    RebuildCorrection,
    MaskName,
    AffinityScore,
    AffinityPin,
    PrivateEvidence,
    SentThenCorrected,
}

const WAKE_GROUP: &str = "group:401";
const CARD_SOURCE: &str = "group:402";

impl GroupChange {
    fn rebuilds(self) -> bool {
        matches!(self, Self::Rebuild | Self::RebuildCorrection)
    }

    fn apply(
        self,
        root: &std::path::Path,
        store: &crate::memory::MemoryStore,
        incoming: impl Fn(u32, u32, &str),
    ) {
        match self {
            Self::MaskName => {
                std::fs::write(
                    root.join("config/model-text-blacklist.json"),
                    r#"{"strip":["Elm 42"]}"#,
                )
                .unwrap();
            }
            Self::AffinityScore | Self::AffinityPin => {
                use crate::memory::AffinityAdminAction;
                incoming(41, 3, "Elm");
                let action = if matches!(self, Self::AffinityPin) {
                    AffinityAdminAction::Pin(true)
                } else {
                    AffinityAdminAction::Set(75)
                };
                store
                    .admin()
                    .mutate_affinity("42", WAKE_GROUP, action, Some(0))
                    .unwrap()
                    .unwrap();
            }
            Self::PrivateEvidence => {
                // Keep the summary identical. Its new evidence alone hides it from this group.
                store
                    .for_reader(CARD_SOURCE)
                    .save_card_version(&crate::memory::DigestCardWrite {
                        person_id: "42",
                        scope: CARD_SOURCE,
                        summary: "orchard 42",
                        provenance: "inference",
                        pending: false,
                        source_run: None,
                        evidence: &[crate::memory::CardEvidenceInput {
                            conversation: OWNER.into(),
                            scope: "private".into(),
                            message_seq: Some(1),
                            quote: "orchard 42".into(),
                            owner_fact: false,
                        }],
                        superseded_evidence_ids: &[],
                        clear_active: false,
                    })
                    .unwrap();
            }
            Self::Reorder => incoming(41, 3, "Elm"),
            Self::Rename => incoming(42, 3, "Ash"),
            Self::Join => {
                incoming(43, 3, "Elm");
                store
                    .correct_card_line(
                        "43",
                        CARD_SOURCE,
                        Some("orchard 43"),
                        "new orchard",
                        Some("owner:console"),
                    )
                    .unwrap();
            }
            Self::Eviction | Self::Correction | Self::Revocation => {
                for seq in 3..=15 {
                    incoming(seq + 40, seq, "Elm");
                }
                if matches!(self, Self::Revocation) {
                    assert!(store
                        .admin()
                        .revoke("session", WAKE_GROUP, "session", CARD_SOURCE, "fixture")
                        .unwrap());
                }
            }
            Self::Rebuild | Self::RebuildCorrection => {
                incoming(42, 3, "Ash");
                incoming(41, 4, "Elm");
            }
            Self::SentThenCorrected => {
                confirmed_group_batch(root);
            }
        }
        if matches!(
            self,
            Self::Correction | Self::RebuildCorrection | Self::SentThenCorrected
        ) {
            store
                .correct_card_line(
                    "41",
                    CARD_SOURCE,
                    Some("orchard 41"),
                    "corrected orchard",
                    Some("owner:console"),
                )
                .unwrap();
        }
    }
}

fn confirmed_group_batch(root: &std::path::Path) -> Value {
    let context = RuntimeContext::from_root(root).unwrap();
    let (status, outbox) = crate::console::admin_request(
        &context,
        "GET",
        "/api/socialV2/send-outbox?key=group:401",
        None,
    );
    assert_eq!(status, 200);
    let batches = outbox["batches"].as_array().unwrap();
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch["total"], 1);
    assert_eq!(batch["items"][0]["text"], "one reply");
    assert_eq!(batch["items"][0]["state"], "confirmed");
    batch["batchId"].clone()
}

async fn group_wake_after_tool(change: GroupChange) {
    use crate::turn_engine::{FailureAttribution, TurnDisposition};
    let mut rig = rig("group-wake-tool", window_40k(), |_| unreachable!()).await;
    rig.mimic();
    let console = matches!(change, GroupChange::SentThenCorrected).then(|| {
        rig.cfg["socialV2"]["send"]["firstGapEnabled"] = json!(false);
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        let (port, server) = crate::console::tests::start_bounded_http_fixture(rig.context.clone());
        rig.context = rig.context.clone().with_console_port(port);
        server
    });
    crate::social_state::ensure_or_rotate(&rig.context, WAKE_GROUP, false).unwrap();
    let context = rig.context.clone();
    let cfg = rig.cfg.clone();
    let incoming = move |id: u32, seq: u32, name: &str| {
        let message = json!({
            "messageId": seq.to_string(), "userId": id.to_string(), "sender": format!("{name} {id}"),
            "text": "tea", "time": seq, "isSelf": false,
        });
        crate::social_state::record_reserved2_incoming(
            &context,
            &cfg,
            WAKE_GROUP,
            &format!("in-{seq}"),
            message,
        )
        .unwrap();
    };
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    store
        .admin()
        .grant(
            "session",
            WAKE_GROUP,
            "session",
            CARD_SOURCE,
            "read",
            "fixture",
        )
        .unwrap();
    for id in 41..=43 {
        store
            .correct_card_line(
                &id.to_string(),
                CARD_SOURCE,
                None,
                &format!("orchard {id}"),
                Some("owner:console"),
            )
            .unwrap();
    }
    incoming(41, 1, "Elm");
    incoming(42, 2, "Elm");
    let rebuild = change.rebuilds();
    if rebuild {
        // The next Wake can start as a delta. This round alone exceeds the
        // smaller history budget that will apply after its tool call.
        let seed = serve(rig.model.clone(), vec![answer(&"山".repeat(4_500), 40)]);
        assert!(rig.run_wake(WAKE_GROUP).await.is_completed());
        assert!(texts(&seed.await.unwrap()[0])
            .last()
            .unwrap()
            .contains("【简报 revision="));
    }
    let assert_card_name = |body: &str, name: &str| {
        let mut cards = body.lines().filter(|line| line.ends_with("：orchard 42"));
        let card = cards.next().expect("speaker 42's card");
        assert!(card.starts_with(&format!("- {name}（")), "{card}");
        assert!(card.contains("50/100"), "{card}");
        assert!(cards.next().is_none(), "duplicate card for speaker 42");
    };
    let mut followup = None;
    let first = async {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(8), rig.model.accept())
            .await
            .unwrap()
            .unwrap();
        let messages = texts(&read_body(&mut socket).await);
        let body = messages.join("\n");
        assert!(body.find("orchard 42").unwrap() < body.find("orchard 41").unwrap());
        assert!(!body.contains("orchard 43"));
        if rebuild {
            assert_card_name(&body, "Elm 42");
            let delta = messages.last().unwrap();
            assert!(delta.contains("【唤醒增量】") && !delta.contains("orchard"));
            let mut cfg = rig.cfg.clone();
            cfg["harness"]["historyShare"] = json!(0.1);
            std::fs::write(rig.root.join("config/config.json"), cfg.to_string()).unwrap();
        } else {
            assert_card_name(messages.last().unwrap(), "Elm 42");
        }
        let root = rig.root.clone();
        let update = move || change.apply(&root, &store, incoming);
        if rebuild || matches!(change, GroupChange::MaskName) {
            // Apply before fitting so the follow-up uses the new budget or masking policy.
            update();
        } else {
            BEFORE_MODEL_SUBMISSION.set(Some(Box::new(update)));
        }
        let (tool, call) = if console.is_some() {
            (
                "qq_send_message",
                json!({"key":WAKE_GROUP,"token":"","messages":["one reply"]}),
            )
        } else {
            (
                "memory_search",
                json!({"key":WAKE_GROUP,"token":"","query":"weather"}),
            )
        };
        let response = sse(&[
            json!({"id":"test-wake","object":CHUNK,"model":"fake","choices":[{"index":0,
                "delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-test","type":"function",
                    "function":{"name":tool,"arguments":call.to_string()}}]},"finish_reason":null}]}),
            json!({"id":"test-wake","object":CHUNK,"model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}}),
        ]);
        socket.write_all(response.as_bytes()).await.unwrap();
        followup = Some(serve(rig.model.clone(), vec![answer("[SILENT]", 40)]));
    };
    let (out, ()) = tokio::join!(rig.run_wake(WAKE_GROUP), first);
    let server = followup.expect("first request received");
    assert_eq!(rig.events("tool_result")[0]["state"], "completed");
    assert_eq!(
        rig.events("wake_briefing_confirmed").len(),
        1 + usize::from(rebuild)
    );
    if rebuild {
        let attempts = rig.events("model_attempt_started");
        assert_eq!(attempts[1]["omittedRounds"], 0);
        assert_eq!(attempts[2]["omittedRounds"], 1);
    }
    match change {
        GroupChange::Reorder
        | GroupChange::Rename
        | GroupChange::Join
        | GroupChange::Eviction
        | GroupChange::Rebuild
        | GroupChange::AffinityPin => {
            if let TurnDisposition::Failed {
                attribution: FailureAttribution::BridgeFailure { message },
                ..
            } = &out.disposition
            {
                panic!("{message}");
            }
            assert!(out.is_completed());
            let requests = server.await.unwrap();
            let request = &requests[0];
            let current = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rposition(|message| message["role"] == "user")
                .unwrap();
            let messages = texts(request);
            let sent = messages.join("\n");
            assert!(sent.find("orchard 42").unwrap() < sent.find("orchard 41").unwrap());
            assert_card_name(&messages[current], "Elm 42");
            if rebuild {
                assert!(messages[current].contains("【简报 revision="));
                assert!(!sent.contains("【唤醒增量】"));
            }
            assert!(!sent.contains("orchard 43") && !sent.contains("new orchard"));
            if matches!(change, GroupChange::Rename) {
                assert_card_name(rig.model_wake(WAKE_GROUP).await.last().unwrap(), "Ash 42");
            } else if matches!(change, GroupChange::Join) {
                assert!(rig
                    .model_wake(WAKE_GROUP)
                    .await
                    .join("\n")
                    .contains("new orchard"));
            }
        }
        GroupChange::Correction
        | GroupChange::Revocation
        | GroupChange::RebuildCorrection
        | GroupChange::MaskName
        | GroupChange::AffinityScore
        | GroupChange::PrivateEvidence
        | GroupChange::SentThenCorrected => {
            assert!(
                !server.is_finished(),
                "a stale group card reached the model"
            );
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert!(matches!(out.disposition, TurnDisposition::Failed {
                attribution: FailureAttribution::BridgeFailure { message }, unsubmitted:false, ..
            } if message.contains(crate::briefing::WAKE_BRIEFING_CHANGED)));
            assert_eq!(rig.events("model_not_submitted").len(), 1);
            if let Some(console) = console {
                console.join().unwrap().unwrap();
                assert_eq!(rig.events("tool_result").len(), 1);
                let confirmed = confirmed_group_batch(&rig.root);
                rig.model_wake(WAKE_GROUP).await;
                assert_eq!(confirmed_group_batch(&rig.root), confirmed);
            }
        }
    }
}

#[tokio::test]
async fn mimic_group_wake_continues_across_tool_steps() {
    group_wake_after_tool(GroupChange::Reorder).await;
    group_wake_after_tool(GroupChange::Join).await;
}

#[tokio::test]
async fn mimic_group_wake_adopts_a_speaker_rename_only_on_the_next_wake() {
    group_wake_after_tool(GroupChange::Rename).await;
}

#[tokio::test]
async fn mimic_group_wake_rechecks_cards_even_after_speakers_leave_the_recent_window() {
    group_wake_after_tool(GroupChange::Eviction).await;
    group_wake_after_tool(GroupChange::Correction).await;
    group_wake_after_tool(GroupChange::Revocation).await;
}

#[tokio::test]
async fn mimic_group_wake_rebuilds_a_clipped_delta_with_the_original_speakers_and_current_authority(
) {
    group_wake_after_tool(GroupChange::Rebuild).await;
    group_wake_after_tool(GroupChange::RebuildCorrection).await;
}

#[tokio::test]
async fn mimic_group_wake_rechecks_the_pinned_name_under_current_masking() {
    group_wake_after_tool(GroupChange::MaskName).await;
}

#[tokio::test]
async fn mimic_group_wake_rechecks_rendered_affinity_but_allows_pinning_the_same_score() {
    group_wake_after_tool(GroupChange::AffinityPin).await;
    group_wake_after_tool(GroupChange::AffinityScore).await;
}

#[tokio::test]
async fn mimic_group_wake_withholds_a_card_that_gained_private_evidence() {
    group_wake_after_tool(GroupChange::PrivateEvidence).await;
}

#[tokio::test]
async fn mimic_group_wake_preserves_a_confirmed_send_when_a_later_step_is_refused() {
    group_wake_after_tool(GroupChange::SentThenCorrected).await;
}
