use super::conversation::PROMPT;
use super::*;
use crate::harness::one_shot::{digest_relay_model, ModelError, OneShot};
use crate::memory::open_store;
use crate::runtime::RuntimeContext;
use serde_json::{json, Value};
use std::{collections::VecDeque, path::PathBuf, sync::{atomic::AtomicBool, Arc, Mutex}};

struct Root(PathBuf);
impl Drop for Root { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

fn fixture(mode: Option<&str>, mut cfg: Value, model_url: &str) -> (Root, RuntimeContext) {
    if cfg.get("allow").is_none() {
        cfg["allow"] = json!({"groups":[1,2,42,77,5101],"private":[3,9001]});
    }
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!("her-digest-unit-{}-{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    for d in ["config", "data", "resources"] { std::fs::create_dir_all(root.join(d)).unwrap(); }
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    std::fs::write(root.join("dependencies.json"), json!({"dsh":"http://127.0.0.1:1","model":model_url,"onebot":"http://127.0.0.1:1"}).to_string()).unwrap();
    std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
    if let Some(mode) = mode { std::fs::write(root.join("data/mode.json"), json!({"mode":mode}).to_string()).unwrap(); }
    let context = RuntimeContext::from_root(&root).unwrap();
    (Root(root), context)
}

struct Fake { replies: Mutex<VecDeque<Result<String, &'static str>>>, inputs: Mutex<Vec<String>> }
impl Fake {
    fn new(replies: Vec<Result<&str, &'static str>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into_iter().map(|r| r.map(str::to_string)).collect()), inputs: Mutex::new(Vec::new()) })
    }
    fn inputs(&self) -> Vec<String> { self.inputs.lock().unwrap().clone() }
}
impl OneShot for Fake {
    fn complete(&self, system: &str, input: &str) -> Result<String, ModelError> {
        assert_eq!(system, PROMPT);
        self.inputs.lock().unwrap().push(input.to_string());
        self.replies.lock().unwrap().pop_front().unwrap_or(Ok("[]".into())).map_err(ModelError)
    }
}

const ANY: Limits = Limits { min_messages: 1, min_interval_ms: 0 };

fn run(context: &RuntimeContext, model: &Fake, key: &str, limits: &Limits) -> Result<Outcome, DigestError> {
    let cfg = context.load_config().unwrap();
    let store = open_store(context, &cfg).unwrap();
    Digest::new(context, &cfg, model, &store).run_conversation(key, limits, &AtomicBool::new(false))
}

fn rows(root: &Root) -> Vec<(String, String, String, String)> {
    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    let mut stmt = conn.prepare("SELECT owner_id, kind, source, content FROM memory WHERE source LIKE 'digest:%' ORDER BY id").unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().map(Result::unwrap).collect()
}

fn social(root: &Root, key: &str, messages: Value) {
    std::fs::write(root.0.join("data/social-v2.json"), json!({"conversations":{key:{"agentToken":"t","recentMessages":messages}}}).to_string()).unwrap();
}

fn journal_message(context: &RuntimeContext, key: &str, n: i64, event: Value) {
    journal_message_at(context, key, n, event, crate::parity_clock::now_ms());
}

fn journal_message_at(context: &RuntimeContext, key: &str, n: i64, event: Value, at: i64) {
    let journal = crate::inbound::Journal::open(context).unwrap();
    let event_key = format!("{key}|message:{n}");
    let admission = crate::social_state::capture_admission(context, key).unwrap();
    journal
        .record_received_with_admission_sync(&event_key, key, &event.to_string(), at, Some(&admission))
        .unwrap();
    journal.mark_handled(&[event_key], at).unwrap();
}

/// A persisted pre-upgrade row has neither a mode admission nor a learning revision.
fn legacy_journal_message(context: &RuntimeContext, key: &str, n: i64, event: Value) {
    drop(crate::inbound::Journal::open(context).unwrap());
    let db = rusqlite::Connection::open(context.data_dir().join("inbound.db")).unwrap();
    db.execute(
        "INSERT INTO inbound_events(event_key,conversation,origin,stage,received_ms,updated_ms,raw)
         VALUES (?1,?2,'live','handled',?3,?3,?4)",
        rusqlite::params![format!("{key}|message:{n}"), key, crate::parity_clock::now_ms(), event.to_string()],
    )
    .unwrap();
}

fn private_text(user: i64, text: &str) -> Value {
    json!({"post_type":"message","message_type":"private","self_id":1000,"user_id":user,
        "message":[{"type":"text","data":{"text":text}}],"sender":{"nickname":"主人"}})
}

fn group_text(user: i64, text: &str) -> Value {
    json!({"post_type":"message","message_type":"group","group_id":77,"self_id":1000,"user_id":user,
        "message":[{"type":"text","data":{"text":text}}],"sender":{"card":"乙"}})
}

/// HER's completed harness replies in `key` at the given times, in one completed turn.
fn harness_replies(root: &Root, context: &RuntimeContext, key: &str, replies: &[(i64, &str)]) {
    drop(crate::harness::store::Store::open(context).unwrap());
    let conn = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    conn.execute("INSERT INTO sessions(id,conversation,generation) VALUES('s1',?1,'g1')", [key]).unwrap();
    conn.execute("INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES('t1','s1',?1,'chat','completed',?2,?2)",
        rusqlite::params![key, replies[0].0]).unwrap();
    for (at, text) in replies {
        conn.execute("INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('s1','t1','assistant',?1,?2)",
            rusqlite::params![json!({"text":text}).to_string(), at]).unwrap();
    }
}

/// The stored cursor sequence, read straight from the database.
fn cursor(root: &Root, key: &str, space: &str) -> Option<i64> {
    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    conn.query_row("SELECT through_seq FROM digest_cursor WHERE conversation=?1 AND space=?2", [key, space], |r| r.get(0)).ok()
}

const CFG: fn() -> Value = || json!({"consoleToken":"digest-unit","ownerQQ":9001});
const CAPPED: fn() -> Value = || json!({"consoleToken":"digest-unit","ownerQQ":9001,"memory":{"digest":{"maxInputChars":1000}}});

#[test]
fn reserved2_digest_writes_inferences_with_bridge_provenance_from_a_fake_model() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"周六去爬山","isSelf":false},
        {"sender":"我","text":"好呀一起","isSelf":true},
        {"seq":2,"sender":"管理员","userId":"9001","isOwner":true,"text":"/reset","isSelf":false},
        {"seq":3,"sender":"乙","userId":"5002","text":"我下周搬家","isSelf":false}
    ]));
    let model = Fake::new(vec![Ok(r#"[{"subject":"爬山","content":"甲周六去爬山","seq":1,"quote":"周六去爬山","source":"model-claimed","kind":"fact"},{"subject":"x","content":"  ","seq":1,"quote":"周六去爬山"}]"#)]);
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 3, memories: 1 }));
    assert_eq!(rows(&root), vec![("group:42".to_string(), "inference".to_string(), "digest:group:42:msg:1-3".to_string(), "甲周六去爬山".to_string())]);
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].contains("#1 甲：周六去爬山"), "{}", inputs[0]);
    assert!(inputs[0].contains("我：好呀一起"), "{}", inputs[0]);
    assert!(inputs[0].contains("#3 乙：我下周搬家"), "{}", inputs[0]);
    assert!(!inputs[0].contains("/reset"), "{}", inputs[0]);
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Quiet));
    assert_eq!(model.inputs().len(), 1);
}

#[test]
fn commands_and_her_own_notices_never_reach_the_digest_input() {
    let (root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    journal_message(&context, "private:9001", 1, private_text(9001, "放弃 0a1b2c3d"));
    journal_message(&context, "private:9001", 2, private_text(9001, "/new"));
    journal_message(&context, "private:9001", 3, private_text(1000, "会话已暂停，回复 重试 0a1b2c3d"));
    let mut echo = private_text(1000, "会话已暂停，回复 重试 0a1b2c3d");
    echo["post_type"] = json!("message_sent");
    journal_message(&context, "private:9001", 4, echo);
    journal_message(&context, "private:9001", 5, private_text(9001, "明天提醒我交房租"));
    let model = Fake::new(vec![Ok(r#"[{"subject":"房租","content":"主人明天要交房租","seq":5,"quote":"明天提醒我交房租"}]"#)]);
    assert_eq!(run(&context, &model, "private:9001", &ANY), Ok(Outcome::Written { through: 5, memories: 1 }));
    assert_eq!(rows(&root)[0].2, "digest:private:9001:inbound:1-5");
    let inputs = model.inputs();
    assert!(inputs[0].contains("#5 管理员：明天提醒我交房租"), "{}", inputs[0]);
    for hidden in ["放弃", "/new", "会话已暂停"] {
        assert!(!inputs[0].contains(hidden), "{hidden} reached the input: {}", inputs[0]);
    }
}

#[test]
fn her_own_journal_frames_are_filtered_for_onebot_account_id_variants() {
    let (_root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    let mut string_self = group_text(1000, "synthetic string self notice");
    string_self["self_id"] = json!("1000");
    journal_message(&context, key, 1, string_self);

    let mut string_user = group_text(1000, "synthetic string user notice");
    string_user["user_id"] = json!("1000");
    journal_message(&context, key, 2, string_user);

    let mut nested_self = group_text(5002, "synthetic nested sender notice");
    nested_self["sender"]["user_id"] = json!("1000");
    journal_message(&context, key, 3, nested_self);

    let mut peer = group_text(5002, "synthetic peer message");
    peer["self_id"] = json!("1000");
    peer["user_id"] = json!("5002");
    peer["sender"]["user_id"] = json!("5002");
    journal_message(&context, key, 4, peer);

    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, key, &ANY), Ok(Outcome::Written { through: 4, memories: 0 }));
    let inputs = model.inputs();
    assert!(inputs[0].contains("synthetic peer message"));
    assert!(!inputs[0].contains("synthetic string self notice"), "string self ID let an own frame reach the digest");
    assert!(
        !inputs[0].contains("synthetic string user notice"),
        "string user ID equal to self_id let an own frame reach the digest"
    );
    assert!(!inputs[0].contains("synthetic nested sender notice"), "nested sender ID let an own frame reach the digest");
}

#[test]
fn her_own_frames_pass_without_positive_self_id_unless_message_sent() {
    let (_root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    let mut missing_self = group_text(1000, "missing self id frame");
    missing_self.as_object_mut().unwrap().remove("self_id");
    journal_message(&context, key, 1, missing_self);

    let mut zero_self = group_text(1000, "zero self id frame");
    zero_self["self_id"] = json!(0);
    journal_message(&context, key, 2, zero_self);

    let mut negative_self = group_text(1000, "negative self id frame");
    negative_self["self_id"] = json!(-1);
    journal_message(&context, key, 3, negative_self);

    let mut echo = group_text(1000, "message sent without self id");
    echo.as_object_mut().unwrap().remove("self_id");
    echo["post_type"] = json!("message_sent");
    journal_message(&context, key, 4, echo);

    let model = Fake::new(vec![]);
    let out = run(&context, &model, key, &ANY);
    assert_eq!(out, Ok(Outcome::Written { through: 4, memories: 0 }));
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].contains("#1 乙：missing self id frame"), "{}", inputs[0]);
    assert!(inputs[0].contains("#2 乙：zero self id frame"), "{}", inputs[0]);
    assert!(inputs[0].contains("#3 乙：negative self id frame"), "{}", inputs[0]);
    assert!(!inputs[0].contains("message sent without self id"), "{}", inputs[0]);
}

#[test]
fn harness_conversation_is_digested_with_her_replies_from_conversation_storage() {
    let (root, context) = fixture(Some("chat"), json!({"consoleToken":"digest-unit","ownerQQ":9001,"conversationEngines":{"group:77":"harness"}}), "http://127.0.0.1:1");
    journal_message(&context, "group:77", 1, json!({"post_type":"message","message_type":"group","group_id":77,"self_id":1000,"user_id":5002,
        "message":[{"type":"text","data":{"text":"周末一起打球吗"}}],"sender":{"card":"乙"}}));
    drop(crate::harness::store::Store::open(&context).unwrap());
    let now = crate::parity_clock::now_ms();
    let conn = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
    conn.execute("INSERT INTO sessions(id,conversation,generation) VALUES('s1','group:77','g1')", []).unwrap();
    conn.execute("INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) VALUES('t1','s1','group:77','chat','completed',?1,?1)", [now]).unwrap();
    conn.execute("INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('s1','t1','user',?1,?2)",
        rusqlite::params![json!({"text":"【角色卡】小鲸鱼的设定\n\n乙：周末一起打球吗"}).to_string(), now]).unwrap();
    conn.execute("INSERT INTO events(session_id,turn_id,kind,payload,created_ms) VALUES('s1','t1','assistant',?1,?2)",
        rusqlite::params![json!({"text":"好啊周六下午"}).to_string(), now + 1000]).unwrap();
    drop(conn);
    let model = Fake::new(vec![Ok(r#"[{"subject":"打球","content":"乙约周六下午打球","seq":1,"quote":"周末一起打球吗"}]"#)]);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 1, memories: 1 }));
    let inputs = model.inputs();
    assert!(inputs[0].contains("#1 乙：周末一起打球吗"), "{}", inputs[0]);
    assert!(inputs[0].contains("我：好啊周六下午"), "{}", inputs[0]);
    assert!(!inputs[0].contains("角色卡"), "{}", inputs[0]);
    assert!(rows(&root).iter().any(|r| r.2 == "digest:group:77:inbound:1-1"));
}

#[test]
fn model_failure_and_unusable_output_write_nothing_and_keep_the_cursor() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"第二句","isSelf":false},
        {"seq":3,"sender":"甲","userId":"5001","text":"第三句","isSelf":false}
    ]));
    let model = Fake::new(vec![Err("quota"), Ok("content_filter"), Ok("好的"), Ok(""), Ok("[]")]);
    let cfg = context.load_config().unwrap();
    let expected = [Err(DigestError::Model("quota")), Err(DigestError::Output("refusal-or-error")),
        Err(DigestError::Output("unparseable")), Err(DigestError::Output("empty"))];
    for want in expected {
        assert_eq!(run(&context, &model, "group:42", &ANY), want);
        assert!(rows(&root).is_empty());
        assert_eq!(open_store(&context, &cfg).unwrap().for_reader("group:42").digest_cursor("msg").unwrap().map_or(0, |c| c.through), 0);
    }
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 3, memories: 0 }));
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 5);
    assert!(inputs.windows(2).all(|w| w[0] == w[1]), "every attempt reads the same messages");
    assert_eq!(DigestError::Output("unparseable").step(), "digest-result");
}

#[test]
fn quiet_young_and_cancelled_runs_never_ask_the_model() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"第二句","isSelf":false}
    ]));
    let model = Fake::new(vec![Ok("[]"), Ok("[]")]);
    let young = Limits { min_messages: 3, min_interval_ms: 0 };
    assert_eq!(run(&context, &model, "group:42", &young), Ok(Outcome::Quiet));
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    assert_eq!(Digest::new(&context, &cfg, &*model, &store).run_conversation("group:42", &ANY, &AtomicBool::new(true)), Err(DigestError::Cancelled));
    assert!(model.inputs().is_empty());
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 2, memories: 0 }));
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"第二句","isSelf":false},
        {"seq":3,"sender":"甲","userId":"5001","text":"第三句","isSelf":false}
    ]));
    let spaced = Limits { min_messages: 1, min_interval_ms: 3_600_000 };
    assert_eq!(run(&context, &model, "group:42", &spaced), Ok(Outcome::Quiet));
    assert_eq!(model.inputs().len(), 1);
}

#[test]
fn a_restarted_sequence_is_read_from_the_start() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    open_store(&context, &cfg).unwrap().for_reader("group:42").write_digest("msg", 0, 50, (0, 0), &[]).unwrap();
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"第二句","isSelf":false}
    ]));
    let model = Fake::new(vec![Ok(r#"[{"subject":"甲","content":"甲说了两句","seq":1,"quote":"第一句"}]"#)]);
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 2, memories: 1 }));
    assert!(rows(&root)[0].2.ends_with(":msg:1-2"), "{:?}", rows(&root));
}

#[test]
fn input_is_capped_and_the_rest_waits_for_the_next_run() {
    let (root, context) = fixture(None, json!({"consoleToken":"digest-unit","ownerQQ":9001,"memory":{"digest":{"maxInputChars":1000}}}), "http://127.0.0.1:1");
    let long = "字".repeat(400);
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":long,"isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":long,"isSelf":false},
        {"seq":3,"sender":"甲","userId":"5001","text":long,"isSelf":false},
        {"seq":4,"sender":"甲","userId":"5001","text":long,"isSelf":false}
    ]));
    let model = Fake::new(vec![Ok("[]"), Ok("[]")]);
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 2, memories: 0 }));
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 4, memories: 0 }));
}

fn read_http(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 { break; }
        bytes.extend_from_slice(&chunk[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            let len = head.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
            if bytes.len() >= end + 4 + len { break; }
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Answers successive requests with (status, body, delay ms); records each raw request.
fn relay(replies: Vec<(u16, String, u64)>) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || for (status, body, delay) in replies {
        let Ok((mut stream, _)) = listener.accept() else { return };
        log.lock().unwrap().push(read_http(&mut stream));
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    });
    (url, seen)
}

fn completion(content: &str, finish: &str) -> String {
    json!({"id":"fixture","object":"chat.completion","created":1,"model":"synthetic-recall-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":finish}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string()
}

#[test]
fn relay_model_answers_and_classifies_failures_without_provider_text() {
    let (url, seen) = relay(vec![
        (200, completion("[]", "stop"), 0),
        (429, r#"{"error":{"message":"private-provider-text"}}"#.to_string(), 0),
        (500, "{}".to_string(), 0),
        (200, completion("", "content_filter"), 0),
        (200, completion("[]", "stop"), 3000),
    ]);
    let (root, context) = fixture(None, json!({"consoleToken":"digest-unit","harness":{"model":"synthetic-recall-model"},"memory":{"digest":{"timeoutSecs":1}}}), &url);
    std::fs::write(root.0.join("config/harness-api-key"), "digest-unit-key").unwrap();
    let cfg = context.load_config().unwrap();
    let model = digest_relay_model(&context, &cfg).unwrap();
    assert_eq!(model.complete("system", "input"), Ok("[]".to_string()));
    assert_eq!(model.complete("system", "input"), Err(ModelError("quota")));
    assert_eq!(model.complete("system", "input"), Err(ModelError("backend")));
    assert_eq!(model.complete("system", "input"), Err(ModelError("refusal")));
    assert_eq!(model.complete("system", "input"), Err(ModelError("timeout")));
    let seen = seen.lock().unwrap();
    assert!(seen[0].starts_with("POST /v1/chat/completions"), "{}", seen[0]);
    assert!(seen[0].to_ascii_lowercase().contains("authorization: bearer digest-unit-key"));
    assert!(seen[0].contains("input"));
    let unconfigured = json!({"consoleToken":"digest-unit"});
    assert!(matches!(
        digest_relay_model(&context, &unconfigured),
        Err(ModelError("unconfigured"))
    ));
}

#[test]
fn a_command_sent_as_a_quoted_reply_never_reaches_the_digest_input() {
    let (_root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let quoted = |text: &str| json!({"post_type":"message","message_type":"private","self_id":1000,"user_id":9001,
        "message":[{"type":"reply","data":{"id":"77"}},{"type":"text","data":{"text":text}}],"sender":{"nickname":"主人"}});
    journal_message(&context, "private:9001", 1, quoted("/reset"));
    journal_message(&context, "private:9001", 2, quoted("重试 0a1b2c3d"));
    journal_message(&context, "private:9001", 3, private_text(9001, "周末去看展"));
    let model = Fake::new(vec![Ok("[]"), Ok("[]")]);
    assert_eq!(run(&context, &model, "private:9001", &ANY), Ok(Outcome::Written { through: 3, memories: 0 }));
    let journal_input = model.inputs()[0].clone();
    for hidden in ["/reset", "重试", "引用消息"] {
        assert!(!journal_input.contains(hidden), "a quoted command reached the input: {journal_input}");
    }
    assert!(journal_input.contains("#3 管理员：周末去看展"), "{journal_input}");
    let (social_root, social_context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(&social_root, "group:42", json!([
        {"seq":1,"sender":"管理员","userId":"9001","isOwner":true,"text":"[引用消息]/reset","plain":"/reset","isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"[引用消息]/status","plain":"/status","isSelf":false},
        {"seq":3,"sender":"甲","userId":"5001","text":"周末去看展","isSelf":false}
    ]));
    assert_eq!(run(&social_context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 3, memories: 0 }));
    let social_input = model.inputs()[1].clone();
    assert!(!social_input.contains("/reset") && !social_input.contains("/status"), "a quoted command reached the input: {social_input}");
}

#[test]
fn a_batch_of_only_commands_moves_the_cursor_without_the_model_and_reaches_later_messages() {
    let (root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let journal = crate::inbound::Journal::open(&context).unwrap();
    let now = crate::parity_clock::now_ms();
    let keys: Vec<String> = (1..=2001).map(|n| format!("private:9001|message:{n}")).collect();
    let admission = crate::social_state::capture_admission(&context, "private:9001").unwrap();
    for key in &keys {
        journal.record_received_with_admission_sync(
            key, "private:9001", &private_text(9001, "/status").to_string(), now, Some(&admission),
        ).unwrap();
    }
    journal.mark_handled(&keys, now).unwrap();
    drop(journal);
    journal_message(&context, "private:9001", 2002, private_text(9001, "明天提醒我交房租"));
    let model = Fake::new(vec![Ok(r#"[{"subject":"房租","content":"主人明天要交房租","seq":2002,"quote":"明天提醒我交房租"}]"#)]);
    assert_eq!(run(&context, &model, "private:9001", &ANY), Ok(Outcome::Written { through: 2002, memories: 1 }));
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 1, "command-only batches reached the model");
    assert!(inputs[0].contains("#2002 管理员：明天提醒我交房租") && !inputs[0].contains("/status"), "{}", inputs[0]);
    journal_message(&context, "private:9001", 2003, private_text(9001, "/status"));
    assert_eq!(run(&context, &model, "private:9001", &ANY), Ok(Outcome::Quiet));
    assert_eq!(model.inputs().len(), 1);
    assert_eq!(cursor(&root, "private:9001", "inbound"), Some(2003), "a command-only batch must move the cursor");
}

#[test]
fn the_input_cap_counts_the_whole_input_and_refuses_a_partial_original() {
    let capped = json!({"consoleToken":"digest-unit","ownerQQ":9001,"memory":{"digest":{"maxInputChars":1000}}});
    let (root, context) = fixture(None, capped.clone(), "http://127.0.0.1:1");
    social(&root, "group:42", json!([
        {"seq":1,"sender":"甲","userId":"5001","text":"长".repeat(20000),"isSelf":false},
        {"seq":2,"sender":"甲","userId":"5001","text":"第二句","isSelf":false}
    ]));
    let model = Fake::new(vec![]);
    assert_eq!(
        run(&context, &model, "group:42", &ANY),
        Err(DigestError::Evidence),
        "the clipped first message must stay unexamined"
    );
    assert!(model.inputs().is_empty());
    assert!(cursor(&root, "group:42", "msg").is_none());
    let (journal_root, journal_context) = fixture(Some("chat"), capped, "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    for (n, at, text) in [(1, t0, "第一句"), (2, t0 + 10, "第二句"), (3, t0 + 20, "第三句")] {
        journal_message_at(&journal_context, "group:77", n, group_text(5002, text), at);
    }
    let (long_a, long_b) = ("回".repeat(900), "复".repeat(900));
    harness_replies(&journal_root, &journal_context, "group:77", &[(t0 + 5, long_a.as_str()), (t0 + 15, long_b.as_str())]);
    for _ in 0..4 { let _ = run(&journal_context, &model, "group:77", &ANY); }
    let inputs = model.inputs();
    for input in &inputs {
        assert!(input.chars().count() <= 1000, "input of {} chars exceeds maxInputChars", input.chars().count());
    }
    let journal_inputs = inputs.join("\n");
    for message in ["#1 乙：第一句", "#2 乙：第二句", "#3 乙：第三句"] {
        assert!(journal_inputs.contains(message), "{message} was never digested");
    }
}

#[test]
fn the_backlog_check_counts_messages_past_the_input_cap() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let messages: Vec<Value> = (1..=100).map(|n| json!({"seq":n,"sender":"甲","userId":"5001","text":"话".repeat(200),"isSelf":false})).collect();
    social(&root, "group:42", Value::Array(messages));
    let model = Fake::new(vec![]);
    let outcome = run(&context, &model, "group:42", &Limits { min_messages: 70, min_interval_ms: 0 });
    assert!(matches!(outcome, Ok(Outcome::Written { through, .. }) if through < 100), "a 100-message backlog was judged quiet: {outcome:?}");
    assert_eq!(model.inputs().len(), 1);
}

#[test]
fn her_replies_deferred_by_the_cap_reach_a_later_digest() {
    let (root, context) = fixture(Some("chat"), json!({"consoleToken":"digest-unit","ownerQQ":9001,"memory":{"digest":{"maxInputChars":1000}}}), "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    let long = "字".repeat(400);
    for (n, at) in [(1, t0), (2, t0 + 10), (3, t0 + 20)] {
        journal_message_at(&context, "group:77", n, group_text(5002, &long), at);
    }
    harness_replies(&root, &context, "group:77", &[(t0 + 5, "回复一"), (t0 + 15, "回复二"), (t0 + 25, "回复三")]);
    let model = Fake::new(vec![]);
    assert!(matches!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 2, .. })));
    assert!(matches!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 3, .. })));
    let inputs = model.inputs();
    for reply in ["回复一", "回复二", "回复三"] {
        assert_eq!(inputs.iter().filter(|input| input.contains(reply)).count(), 1, "{reply} must reach exactly one digest");
    }
}

#[test]
fn filtered_rows_never_consume_her_replies() {
    let (root, context) = fixture(Some("chat"), CAPPED(), "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    journal_message_at(&context, "group:77", 1, group_text(5002, "第一句"), t0);
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    let replies: Vec<String> = (1..=3).map(|n| format!("回复{n}{}", "啊".repeat(296))).collect();
    let timed: Vec<(i64, &str)> = replies.iter().map(|r| (t0 + 5, r.as_str())).collect();
    harness_replies(&root, &context, "group:77", &timed);
    journal_message_at(&context, "group:77", 2, group_text(5002, "/status"), t0 + 10);
    journal_message_at(&context, "group:77", 3, group_text(5002, &"字".repeat(400)), t0 + 20);
    let mut reached = false;
    for _ in 0..4 {
        if matches!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 3, .. })) {
            reached = true;
            break;
        }
    }
    assert!(reached, "the message after the filtered row was never digested");
    // Replies the cap defers wait for the next message: the seq 4 message takes them in a later digest.
    journal_message_at(&context, "group:77", 4, group_text(5002, "第四句"), t0 + 30);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 4, memories: 0 }));
    let inputs = model.inputs();
    assert!(!inputs.is_empty(), "no model call");
    for n in 1..=3 {
        let marker = format!("回复{n}");
        assert_eq!(inputs.iter().filter(|input| input.contains(&marker)).count(), 1, "{marker} must reach exactly one digest");
    }
    let last = inputs.last().expect("a model input");
    assert!(last.contains("回复2") && last.contains("回复3"), "the deferred replies must be in the last input: {last}");
}

#[test]
fn a_first_digest_skip_keeps_her_earlier_replies() {
    let (root, context) = fixture(Some("chat"), CAPPED(), "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    journal_message_at(&context, "group:77", 1, group_text(5002, "/status"), t0);
    let replies: Vec<String> = (1..=3).map(|n| format!("回复{n}{}", "啊".repeat(296))).collect();
    let timed: Vec<(i64, &str)> = replies.iter().map(|r| (t0 + 5, r.as_str())).collect();
    harness_replies(&root, &context, "group:77", &timed);
    journal_message_at(&context, "group:77", 2, group_text(5002, "/status"), t0 + 10);
    journal_message_at(&context, "group:77", 3, group_text(5002, &"字".repeat(400)), t0 + 20);
    let model = Fake::new(vec![]);
    let mut reached = false;
    for _ in 0..4 {
        if matches!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 3, .. })) {
            reached = true;
            break;
        }
    }
    assert!(reached, "the message after the filtered rows was never digested");
    journal_message_at(&context, "group:77", 4, group_text(5002, "第四句"), t0 + 30);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 4, memories: 0 }));
    let inputs = model.inputs();
    for n in 1..=3 {
        let marker = format!("回复{n}");
        assert_eq!(inputs.iter().filter(|input| input.contains(&marker)).count(), 1, "{marker} must reach exactly one digest");
    }
}

#[test]
fn conversations_are_digested_oldest_cursor_first() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let message = json!([{"seq":1,"sender":"甲","userId":"5001","text":"在吗","isSelf":false}]);
    std::fs::write(root.0.join("data/social-v2.json"), json!({"conversations":{
        "group:1":{"agentToken":"a","recentMessages":message},"group:2":{"agentToken":"b","recentMessages":message},
        "private:3":{"agentToken":"c","recentMessages":message}}}).to_string()).unwrap();
    let cfg = context.load_config().unwrap();
    drop(open_store(&context, &cfg).unwrap());
    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    conn.execute_batch("INSERT INTO digest_cursor(conversation,space,through_seq,updated_at) VALUES('group:1','msg',1,2000),('private:3','msg',1,1000);").unwrap();
    drop(conn);
    let model = Fake::new(vec![]);
    let store = open_store(&context, &cfg).unwrap();
    assert_eq!(Digest::new(&context, &cfg, &*model, &store).conversations(),
        Ok(vec!["group:2".to_string(), "private:3".to_string(), "group:1".to_string()]));
}

#[test]
fn a_failed_batch_waits_the_minimum_interval_before_it_is_retried() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(&root, "group:42", json!([{"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false}]));
    let model = Fake::new(vec![Err("quota")]);
    let spaced = Limits { min_messages: 1, min_interval_ms: 3_600_000 };
    assert_eq!(run(&context, &model, "group:42", &spaced), Err(DigestError::Model("quota")));
    assert_eq!(run(&context, &model, "group:42", &spaced), Ok(Outcome::Quiet), "a failed batch was retried at once");
    assert_eq!(model.inputs().len(), 1);
    assert!(rows(&root).is_empty());
}

#[test]
fn her_own_lines_never_take_the_room_of_the_next_message() {
    let (root, context) = fixture(None, CAPPED(), "http://127.0.0.1:1");
    let mut messages: Vec<Value> = (0..5).map(|_| json!({"sender":"我","text":"答".repeat(200),"isSelf":true})).collect();
    messages.push(json!({"seq":1,"sender":"甲","userId":"5001","text":"第一句","isSelf":false}));
    social(&root, "group:42", Value::Array(messages));
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "group:42", &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    let inputs = model.inputs();
    assert!(inputs[0].contains("#1 甲：第一句") && inputs[0].chars().count() <= 1000, "{}", inputs[0]);
}

#[test]
fn her_replies_before_the_next_message_never_take_its_room() {
    let (root, context) = fixture(Some("chat"), CAPPED(), "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    journal_message_at(&context, "group:77", 1, group_text(5002, "第一句"), t0);
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    let replies: Vec<String> = (1..=4).map(|n| format!("回复{n}{}", "啊".repeat(296))).collect();
    let timed: Vec<(i64, &str)> = replies.iter().map(|r| (t0 + 5, r.as_str())).collect();
    harness_replies(&root, &context, "group:77", &timed);
    journal_message_at(&context, "group:77", 2, group_text(5002, "第二句"), t0 + 10);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 2, memories: 0 }));
    journal_message_at(&context, "group:77", 3, group_text(5002, "第三句"), t0 + 20);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 3, memories: 0 }));
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 3, "a replies-only batch skipped the model");
    assert!(inputs[1].contains("#2 乙：第二句"), "{}", inputs[1]);
    for n in 1..=4 {
        let marker = format!("回复{n}");
        assert_eq!(inputs.iter().filter(|i| i.contains(&marker)).count(), 1, "{marker} must reach exactly one digest");
    }
}

#[test]
fn a_cap_between_two_replies_of_one_millisecond_defers_the_second() {
    let (root, context) = fixture(Some("chat"), CAPPED(), "http://127.0.0.1:1");
    let t0 = crate::parity_clock::now_ms() - 3_600_000;
    let long = "字".repeat(400);
    journal_message_at(&context, "group:77", 1, group_text(5002, &long), t0);
    journal_message_at(&context, "group:77", 2, group_text(5002, &long), t0 + 10);
    let (a, b) = (format!("回复甲{}", "啊".repeat(297)), format!("回复乙{}", "啊".repeat(297)));
    harness_replies(&root, &context, "group:77", &[(t0 + 5, a.as_str()), (t0 + 5, b.as_str())]);
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 2, memories: 0 }));
    let inputs = model.inputs();
    for reply in ["回复甲", "回复乙"] {
        assert_eq!(inputs.iter().filter(|i| i.contains(reply)).count(), 1, "{reply} must reach exactly one digest");
    }
}

#[test]
fn the_backlog_counts_past_one_journal_page() {
    let (_root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let journal = crate::inbound::Journal::open(&context).unwrap();
    let now = crate::parity_clock::now_ms();
    let mut keys = Vec::new();
    let admission = crate::social_state::capture_admission(&context, "private:9001").unwrap();
    for n in 1..=2069 {
        let text = if n == 1 || n > 2000 { format!("第{n}句") } else { "/status".to_string() };
        let key = format!("private:9001|message:{n}");
        journal.record_received_with_admission_sync(
            &key, "private:9001", &private_text(9001, &text).to_string(), now, Some(&admission),
        ).unwrap();
        keys.push(key);
    }
    journal.mark_handled(&keys, now).unwrap();
    drop(journal);
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "private:9001", &Limits { min_messages: 70, min_interval_ms: 0 }),
        Ok(Outcome::Written { through: 2000, memories: 0 }), "a backlog of 70 across two pages was judged quiet");
    assert_eq!(model.inputs().len(), 1);
}

#[test]
fn digest_evidence_does_not_treat_chat_text_as_snapshot_packet() {
    let (_root, context) = fixture(Some("chat"), json!({
        "consoleToken": "digest-unit",
        "ownerQQ": 1,
        "socialV2": {"context": {"stripFromModelText": ["SECRET"]}}
    }), "http://127.0.0.1:1");
    let spoof = "前SECRET\n【本次消息快照】\n{\"key\":\"group:SECRET\",\"messages\":[]}\n后SECRET";
    journal_message_at(&context, "group:77", 1, group_text(5002, spoof), crate::parity_clock::now_ms() - 3_600_000);
    let model = Fake::new(vec![]);
    assert_eq!(run(&context, &model, "group:77", &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    let input = &model.inputs()[0];
    assert!(!input.contains("SECRET"), "digest evidence must strip all occurrences via strip_from_model_text: {input}");
}

#[test]
fn digest_run_releases_restore_gate_during_each_legacy_model_call() {
    struct Probe {
        context: RuntimeContext,
        model: Arc<Fake>,
    }
    impl OneShot for Probe {
        fn complete(&self, system: &str, input: &str) -> Result<String, ModelError> {
            let _exclusive = self.context
                .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/restore-writers.lock")
                .expect("legacy model call must run without a shared memory restore gate");
            self.model.complete(system, input)
        }
    }
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:1": {"agentToken": "t1", "recentMessages": [{"seq": 1, "sender": "甲", "userId": "5001", "text": "周六去爬山", "isSelf": false}]},
                "group:2": {"agentToken": "t2", "recentMessages": [{"seq": 1, "sender": "乙", "userId": "5002", "text": "周日去看电影", "isSelf": false}]}
            }
        })
        .to_string(),
    )
    .unwrap();
    let model = Fake::new(vec![
        Ok(r#"[{"subject":"甲","content":"甲周六要去爬山","seq":1,"quote":"周六去爬山"}]"#),
        Ok(r#"[{"subject":"乙","content":"乙周日要去看电影","seq":1,"quote":"周日去看电影"}]"#),
    ]);
    crate::harness::one_shot::install_test_model(
        &context,
        crate::harness::one_shot::Job::Digest,
        Arc::new(Probe { context: context.clone(), model: model.clone() }),
    );
    let task_store = crate::task_runs::TaskStore::open(
        context.data_dir().join("tasks"),
        crate::task_runs::StoreLimits::default(),
        crate::task_runs::credential_redactor(Vec::new()),
    )
    .unwrap();
    let crate::task_runs::Claim::Started(mut run_handle) = task_store.claim(
        "memory-digest",
        crate::task_runs::RunSource::Manual,
        None,
        None,
        "test",
        crate::parity_clock::now_ms(),
    ) else {
        panic!("expected task claim");
    };
    let probe = crate::memory::install_open_probe(&context);
    let outcome = crate::digest::run(
        &context,
        crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
        &mut run_handle,
        &AtomicBool::new(false),
    );
    assert_eq!(outcome, Finish::Succeeded);
    assert_eq!(rows(&root).len(), 2);
    assert_eq!(cursor(&root, "group:1", "msg"), Some(1));
    assert_eq!(cursor(&root, "group:2", "msg"), Some(1));
    assert_eq!(model.inputs().len(), 2);
    assert!(
        probe.opens() <= 7,
        "one ordering read and at most three short store scopes per conversation"
    );
}

fn completion_with_usage(content: &str, prompt_tokens: u32, completion_tokens: u32) -> String {
    json!({
        "id": "fixture",
        "object": "chat.completion",
        "created": 1,
        "model": "synthetic-recall-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    })
    .to_string()
}

fn claim_digest_task(context: &RuntimeContext) -> crate::task_runs::RunHandle {
    let task_store = crate::task_runs::TaskStore::open(
        context.data_dir().join("tasks"),
        crate::task_runs::StoreLimits::default(),
        crate::task_runs::credential_redactor(Vec::new()),
    )
    .unwrap();
    let crate::task_runs::Claim::Started(run_handle) = task_store.claim(
        "memory-digest",
        crate::task_runs::RunSource::Manual,
        None,
        None,
        "test",
        crate::social_state::now_ms(),
    ) else {
        panic!("expected task claim");
    };
    run_handle
}

#[test]
fn seam2_digest_with_fake_relay_writes_inference_cards_with_verbatim_evidence_and_overflow_notes() {
    let long_detail = format!("最近在学摄影准备买新镜头并且整理了{}", "很多笔记".repeat(12));
    let card_reply = json!({
        "memories": [{"subject": "茶饮", "content": "甲每天早上喝乌龙茶", "seq": 1, "quote": "每天早上都要泡乌龙茶"}],
        "cards": [{
            "personId": "5001",
            "summary": format!("每天早上喝乌龙茶\n周末常去西山爬山看风景\n{long_detail}"),
            "evidence": [
                {"seq": 1, "quote": "我每天早上都要泡乌龙茶"},
                {"seq": 2, "quote": "周末一般去西山爬山"}
            ]
        }]
    })
    .to_string();
    let (url, seen) = relay(vec![(200, completion_with_usage(&card_reply, 120, 80), 0)]);
    let (root, context) = fixture(
        None,
        json!({
            "consoleToken": "digest-unit",
            "ownerQQ": 9001,
            "harness": {"model": "synthetic-recall-model"},
            "memory": {"cards": {"maxTokens": 50}}
        }),
        &url,
    );
    std::fs::write(root.0.join("config/harness-api-key"), "digest-unit-key").unwrap();
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我每天早上都要泡乌龙茶", "isSelf": false},
            {"seq": 2, "sender": "甲", "userId": "5001", "text": "周末一般去西山爬山，最近在看镜头", "isSelf": false}
        ]),
    );
    let mut handle = claim_digest_task(&context);
    let outcome = crate::digest::run(
        &context,
        crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
        &mut handle,
        &AtomicBool::new(false),
    );
    assert_eq!(outcome, Finish::Succeeded);
    assert_eq!(seen.lock().unwrap().len(), 1);

    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    let card = store
        .for_reader("group:42")
        .visible_card_for_person("5001", Some("group:42"))
        .unwrap()
        .expect("digest must write visible impression card for speaker 5001");
    assert_eq!(card.version.provenance, "inference");
    assert_eq!(card.version.status, "active");
    assert!(
        crate::briefing::estimate_tokens(&card.version.summary) <= 50,
        "card summary must respect memory.cards.maxTokens=50: {}",
        card.version.summary
    );
    assert!(
        card.evidence
            .iter()
            .any(|e| e.message_seq == Some(1) && e.quote.contains("乌龙茶") && !e.owner_fact),
        "card must link verbatim evidence quote and message_seq: {:?}",
        card.evidence
    );
    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    let overflow_notes: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory WHERE kind='impression' AND source LIKE 'digest:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        overflow_notes >= 1,
        "excess card detail over maxTokens must move into linked notes"
    );
}

#[test]
fn seam2_digest_daily_token_cap_stops_mid_batch_and_resumes_next_day() {
    let day1_ms = 1_760_000_000_000_i64; // 2025-10-09 UTC
    let day2_ms = day1_ms + 86_400_000;
    struct ClockCleanup;
    impl Drop for ClockCleanup {
        fn drop(&mut self) {
            crate::console::test_clock::uninstall();
        }
    }
    let _clock = ClockCleanup;
    crate::console::test_clock::install(day1_ms, |_| {});

    let reply_a = json!({"memories": [{"subject": "甲", "content": "甲第一天记录", "seq": 1, "quote": "第一天话题"}], "cards": []}).to_string();
    let reply_b = json!({"memories": [{"subject": "乙", "content": "乙第二天记录", "seq": 1, "quote": "第二天话题"}], "cards": []}).to_string();
    let (url, seen) = relay(vec![
        (200, completion_with_usage(&reply_a, 70, 40), 0), // 110 tokens >= cap 100
        (200, completion_with_usage(&reply_b, 50, 30), 0),
    ]);
    let (root, context) = fixture(
        None,
        json!({
            "consoleToken": "digest-unit",
            "ownerQQ": 9001,
            "time": {"zone": "UTC"},
            "harness": {"model": "synthetic-recall-model"},
            "memory": {"digest": {"dailyTokenCap": 100}}
        }),
        &url,
    );
    std::fs::write(root.0.join("config/harness-api-key"), "digest-unit-key").unwrap();
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:1": {"agentToken": "t1", "recentMessages": [{"seq": 1, "sender": "甲", "userId": "5001", "text": "第一天话题", "isSelf": false}]},
                "group:2": {"agentToken": "t2", "recentMessages": [{"seq": 1, "sender": "乙", "userId": "5002", "text": "第二天话题", "isSelf": false}]}
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut handle1 = claim_digest_task(&context);
    let out1 = crate::digest::run(
        &context,
        crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
        &mut handle1,
        &AtomicBool::new(false),
    );
    let _ = handle1.finish(out1.clone(), day1_ms);
    assert_eq!(out1, Finish::Succeeded);
    assert_eq!(seen.lock().unwrap().len(), 1, "cap hit after group:1 must stop before calling model for group:2");
    assert_eq!(cursor(&root, "group:1", "msg"), Some(1));
    assert_eq!(cursor(&root, "group:2", "msg"), None, "group:2 cursor must remain unadvanced on cap stop");

    // Advance clock to next day: group:2 resumes and finishes!
    crate::console::test_clock::set(day2_ms);
    let mut handle2 = claim_digest_task(&context);
    let out2 = crate::digest::run(
        &context,
        crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
        &mut handle2,
        &AtomicBool::new(false),
    );
    let _ = handle2.finish(out2.clone(), day2_ms);
    assert_eq!(out2, Finish::Succeeded);
    assert_eq!(seen.lock().unwrap().len(), 2, "next day must resume remaining conversation");
    assert_eq!(cursor(&root, "group:2", "msg"), Some(1));
}

#[test]
fn seam2_digest_verifies_evidence_and_supersedes_unsupported_inference_preserving_owner_facts() {
    let (root, context) = fixture(
        None,
        json!({"consoleToken": "digest-unit", "ownerQQ": 9001}),
        "http://127.0.0.1:1",
    );
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    // Seed a card with one unsupported inference evidence (seq 1 quote doesn't match seq 1 message)
    // and one owner_fact line.
    store
        .for_reader("group:42")
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "5001",
            scope: "group:42",
            summary: "编造的旧推断",
            provenance: "inference",
            pending: false,
            source_run: Some("digest:old"),
            evidence: &[crate::memory::CardEvidenceInput {
                conversation: "group:42".into(),
                scope: "group".into(),
                message_seq: Some(1),
                quote: "根本没说过这句话".into(),
                owner_fact: false,
            }],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();
    store
        .correct_card_line("5001", "group:42", None, "对海鲜过敏", Some("owner:console"))
        .unwrap();

    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "今天天气真好", "isSelf": false},
            {"seq": 2, "sender": "甲", "userId": "5001", "text": "周末去图书馆", "isSelf": false}
        ]),
    );
    let reply = json!({
        "memories": [],
        "cards": [{
            "personId": "5001",
            "summary": "尝试篡改\n周末去图书馆",
            "evidence": [{"seq": 2, "quote": "周末去图书馆"}]
        }]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&reply)]);
    let res = Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false));
    assert!(res.is_ok(), "{res:?}");

    let detail = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap();
    let active = detail.active.unwrap();
    assert!(
        active.version.summary.contains("对海鲜过敏"),
        "owner_fact must survive digest rebuild verbatim: {}",
        active.version.summary
    );
    assert!(
        !active.version.summary.contains("编造的旧推断"),
        "unsupported inference must be superseded: {}",
        active.version.summary
    );
    assert!(
        active.evidence.iter().any(|e| e.owner_fact && e.quote == "对海鲜过敏"),
        "owner_fact evidence must remain intact: {:?}",
        active.evidence
    );
    assert!(
        !active.evidence.iter().any(|e| e.quote == "根本没说过这句话"),
        "unsupported inference evidence must not remain active: {:?}",
        active.evidence
    );
}

#[test]
fn seam2_digest_private_approval_manual_queues_pending_owner_card() {
    let (root, context) = fixture(
        None,
        json!({
            "consoleToken": "digest-unit",
            "ownerQQ": 9001,
            "memory": {"cards": {"privateApproval": "manual"}}
        }),
        "http://127.0.0.1:1",
    );
    social(
        &root,
        "private:9001",
        json!([
            {"seq": 1, "sender": "管理员", "userId": "9001", "isOwner": true, "text": "最近很喜欢喝手冲咖啡", "isSelf": false}
        ]),
    );
    let reply = json!({
        "memories": [],
        "cards": [{
            "personId": "9001",
            "summary": "最近喜欢喝手冲咖啡",
            "evidence": [{"seq": 1, "quote": "最近很喜欢喝手冲咖啡"}]
        }]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&reply)]);
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    assert!(matches!(
        Digest::new(&context, &cfg, &*model, &store).run_conversation("private:9001", &ANY, &AtomicBool::new(false)),
        Ok(Outcome::Written { .. })
    ));

    let detail = store
        .admin()
        .person_card_detail("9001", "private:9001")
        .unwrap()
        .expect("pending owner private card must be created");
    assert_eq!(detail.card.active_version, None, "manual mode must not activate immediately");
    assert_eq!(detail.card.pending_version, Some(1));
    assert_eq!(detail.pending.unwrap().version.status, "pending");
}

#[test]
fn seam2_digest_writes_dated_events_with_occurred_at_participants_and_source_links() {
    let event_reply = json!({
        "memories": [],
        "cards": [],
        "events": [{
            "occurredAt": "2025-10-08",
            "participants": ["5001", "5002"],
            "summary": "甲和乙约在西山门口看日出",
            "sourceSeqs": [1, 2],
            "quote": "10月8号那天我们在西山门口集合看日出"
        }]
    })
    .to_string();
    let (url, seen) = relay(vec![(200, completion_with_usage(&event_reply, 100, 60), 0)]);
    let (root, context) = fixture(
        None,
        json!({
            "consoleToken": "digest-unit",
            "ownerQQ": 9001,
            "harness": {"model": "synthetic-recall-model"}
        }),
        &url,
    );
    std::fs::write(root.0.join("config/harness-api-key"), "digest-unit-key").unwrap();
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "10月8号那天我们在西山门口集合看日出", "isSelf": false, "time": 1_760_000_000_000_i64},
            {"seq": 2, "sender": "乙", "userId": "5002", "text": "记得带热水壶", "isSelf": false, "time": 1_760_000_005_000_i64}
        ]),
    );
    let mut handle = claim_digest_task(&context);
    let outcome = crate::digest::run(
        &context,
        crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest),
        &mut handle,
        &AtomicBool::new(false),
    );
    assert_eq!(outcome, Finish::Succeeded);
    assert_eq!(seen.lock().unwrap().len(), 1);

    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    let events = store.for_reader("group:42").dated_events(None, 10).unwrap();
    assert_eq!(events.len(), 1, "digest must persist dated event: {events:?}");
    let ev = &events[0];
    assert_eq!(ev.occurred_at, "2025-10-08");
    assert_ne!(ev.occurred_at, ev.saved_at.to_string());
    assert!(ev.saved_at > 0);
    assert_eq!(ev.source_kind, "digest");
    assert_eq!(ev.provenance, "inference");
    assert_eq!(ev.participants, vec!["5001".to_string(), "5002".to_string()]);
    assert!(ev.summary.contains("西山门口看日出"));
    assert!(
        ev.sources
            .iter()
            .any(|s| s.conversation == "group:42" && s.message_seq == Some(1)),
        "bridge must attach source links: {:?}",
        ev.sources
    );
}

#[test]
fn group_digest_excludes_group_card_with_private_evidence_from_prompt() {
    let (root, context) = fixture(
        None,
        json!({"consoleToken": "digest-unit", "ownerQQ": 9001}),
        "http://127.0.0.1:1",
    );
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();

    // Group-scoped card for 5001 in group:42 that includes private evidence.
    store
        .for_reader("private:9001")
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "5001",
            scope: "group:42",
            summary: "SECRET_PRIVATE_MEDICAL_DETAIL\n群里经常加班",
            provenance: "inference",
            pending: false,
            source_run: Some("digest:mixed"),
            evidence: &[
                crate::memory::CardEvidenceInput {
                    conversation: "group:42".into(),
                    scope: "group".into(),
                    message_seq: Some(1),
                    quote: "昨晚又加班了".into(),
                    owner_fact: false,
                },
                crate::memory::CardEvidenceInput {
                    conversation: "private:9001".into(),
                    scope: "private".into(),
                    message_seq: Some(9),
                    quote: "SECRET_PRIVATE_MEDICAL_DETAIL".into(),
                    owner_fact: false,
                },
            ],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();

    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "昨晚又加班了", "isSelf": false},
            {"seq": 2, "sender": "乙", "userId": "5002", "text": "今天一起吃午饭", "isSelf": false}
        ]),
    );

    let model = Fake::new(vec![Ok(r#"{"memories":[],"cards":[],"events":[]}"#)]);
    let res = Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false));
    assert!(res.is_ok(), "{res:?}");

    let inputs = model.inputs();
    let prompt_seen = inputs.first().expect("model should have been called");
    assert!(
        !prompt_seen.contains("SECRET_PRIVATE_MEDICAL_DETAIL"),
        "group digest must never leak private-evidence card into prompt:\n{prompt_seen}"
    );
    assert!(
        !prompt_seen.contains("群里经常加班"),
        "group digest must exclude the entire hidden mixed-evidence card:\n{prompt_seen}"
    );
}

#[test]
fn hygiene_criterion1_filters_ungrounded_memories_and_events_without_unquoted_fallback() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    store
        .correct_card_line("5001", "group:42", None, "对海鲜过敏", Some("owner:console"))
        .unwrap();
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我每天早上喝手冲咖啡", "isSelf": false, "time": 1_760_000_000_000_i64},
            {"seq": 2, "sender": "乙", "userId": "5002", "text": "下周六一起去西山看红叶", "isSelf": false, "time": 1_760_000_005_000_i64}
        ]),
    );
    let reply = json!({
        "memories": [
            {"subject": "编造1", "content": "甲喜欢滑雪"},
            {"subject": "编造2", "content": "甲去过南极", "seq": 1, "quote": "我去过南极"},
            {"subject": "咖啡", "content": "甲每天早上喝手冲咖啡", "seq": 1, "quote": "每天早上喝手冲咖啡"}
        ],
        "cards": [{
            "personId": "5001",
            "summary": "编造的新印象",
            "evidence": [{"seq": 1, "quote": "根本没说过这句话"}]
        }],
        "events": [
            {"occurredAt": "2025-11-01", "participants": ["5001"], "summary": "编造事件", "sourceSeqs": [99], "quote": "不存在的话"},
            {"occurredAt": "2025-11-02", "participants": ["5002"], "summary": "无引用事件", "sourceSeqs": [2]},
            {"occurredAt": "2025-11-08", "participants": ["5002"], "summary": "乙约下周六去西山看红叶", "sourceSeqs": [2], "quote": "下周六一起去西山看红叶"}
        ]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&reply)]);
    let outcome = Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(outcome, Outcome::Written { through: 2, memories: 1 });

    let written = rows(&root);
    assert_eq!(written.len(), 1, "ungrounded general memories must be filtered out: {written:?}");
    assert_eq!(written[0].3, "甲每天早上喝手冲咖啡");

    let card = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    assert!(
        !card.version.summary.contains("编造的新印象"),
        "ungrounded card update must not overwrite or pollute owner_fact card: {}",
        card.version.summary
    );
    assert!(card.version.summary.contains("对海鲜过敏"));

    let events = store.for_reader("group:42").dated_events(None, 10).unwrap();
    assert_eq!(events.len(), 1, "ungrounded/unquoted events must be rejected: {events:?}");
    assert_eq!(events[0].summary, "乙约下周六去西山看红叶");
    assert!(
        events[0].sources.iter().all(|s| s.quote.as_deref().is_some_and(|q| !q.is_empty())),
        "no unquoted fallback EventSourceLink {{ quote: None }} may be stored: {:?}",
        events[0].sources
    );
}

#[test]
fn hygiene_criterion2_preserves_fact_and_owner_fact_and_marks_digest_as_inference() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    let fact = store
        .for_reader("private:9001")
        .write_message(
            crate::memory::VerifiedMessage {
                id: "msg-fact-1",
                author_id: "9001",
                position: (1000, 1),
                text: "主人对青霉素过敏",
            },
            None,
        )
        .unwrap()
        .unwrap();
    store
        .correct_card_line("5001", "group:42", None, "对花生过敏", Some("owner:console"))
        .unwrap();
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:42": {
                    "agentToken": "t",
                    "recentMessages": [
                        {"seq": 1, "sender": "甲", "userId": "5001", "text": "我喜欢吃火锅", "isSelf": false},
                        {"seq": 2, "sender": "甲", "userId": "5001", "text": "其实青霉素不过敏吧，花生也不过敏", "isSelf": false}
                    ]
                },
                "private:9001": {
                    "agentToken": "tp",
                    "recentMessages": [
                        {"seq": 1, "sender": "管理员", "userId": "9001", "isOwner": true, "text": "今天随便聊聊", "isSelf": false},
                        {"seq": 2, "sender": "管理员", "userId": "9001", "isOwner": true, "text": "测试青霉素不过敏", "isSelf": false}
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let priv_reply = json!({
        "memories": [
            {"subject": "过敏", "content": "主人不过敏青霉素", "seq": 2, "quote": "测试青霉素不过敏", "kind": "fact", "provenance": "fact", "supersedes": "主人对青霉素过敏"},
            {"subject": "聊天", "content": "主人今天随便聊聊", "seq": 1, "quote": "今天随便聊聊", "kind": "fact", "provenance": "fact", "ownerFact": true}
        ]
    })
    .to_string();
    let group_reply = json!({
        "memories": [
            {"subject": "饮食", "content": "甲喜欢吃火锅", "seq": 1, "quote": "我喜欢吃火锅", "kind": "fact", "provenance": "fact", "ownerFact": true}
        ],
        "cards": [{
            "personId": "5001",
            "summary": "对花生不过敏\n喜欢吃火锅",
            "ownerFact": true,
            "evidence": [
                {"seq": 1, "quote": "我喜欢吃火锅"},
                {"seq": 2, "quote": "花生也不过敏"}
            ]
        }]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&priv_reply), Ok(&group_reply)]);
    Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("private:9001", &ANY, &AtomicBool::new(false))
        .unwrap();
    Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    let (archived, superseded_by): (i64, Option<i64>) = conn
        .query_row(
            "SELECT m.archived, p.superseded_by FROM memory m LEFT JOIN memory_provenance p ON p.memory_id=m.id WHERE m.id=?1",
            [fact.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(archived, 0, "verified Fact must never be archived by digest");
    assert_eq!(superseded_by, None, "verified Fact must never be superseded by digest");

    let digest_written = rows(&root);
    assert!(
        digest_written.iter().all(|r| r.1 == "inference"),
        "all digest-derived memories must be marked inference: {digest_written:?}"
    );
    assert!(
        !digest_written.iter().any(|r| r.3.contains("不过敏青霉素")),
        "contradicting digest inference attempting to supersede a Fact must be blocked: {digest_written:?}"
    );

    let card = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    assert_eq!(card.version.provenance, "inference");
    assert!(card.version.summary.contains("对花生过敏"));
    assert!(
        !card.version.summary.contains("对花生不过敏"),
        "contradicting inference must not sit alongside owner_fact: {}",
        card.version.summary
    );
    assert!(card.version.summary.contains("喜欢吃火锅"));
    assert!(card.evidence.iter().any(|e| e.owner_fact && e.quote == "对花生过敏"));
    assert!(!card.evidence.iter().any(|e| e.owner_fact && e.quote == "我喜欢吃火锅"));
}

#[test]
fn hygiene_criterion3_rejects_cross_conversation_leaks_and_preserves_iff_scopes() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "工作日每天喝黑咖啡", "isSelf": false},
            {"seq": 2, "sender": "乙", "userId": "5002", "text": "私下听说管理员喜欢蓝山", "isSelf": false}
        ]),
    );
    let reply = json!({
        "memories": [
            {"subject": "秘密1", "content": "管理员喜欢蓝山", "seq": 2, "quote": "管理员喜欢蓝山", "scope": "private:9001"},
            {"subject": "秘密2", "content": "[iff private:9001] 管理员喜欢蓝山", "seq": 2, "quote": "管理员喜欢蓝山"},
            {"subject": "秘密3", "content": "[iff 私聊] 管理员喜欢蓝山", "seq": 2, "quote": "管理员喜欢蓝山"},
            {"subject": "咖啡1", "content": "[iff 工作日] 甲每天喝黑咖啡", "seq": 1, "quote": "工作日每天喝黑咖啡", "scope": "group:42"},
            {"subject": "咖啡2", "content": "甲喝黑咖啡", "seq": 1, "quote": "工作日每天喝黑咖啡", "scope": "[iff 群内闲聊]"}
        ],
        "cards": [{
            "personId": "5001",
            "summary": "[iff private:9001] 秘密偏好\n[iff 工作日] 每天喝黑咖啡",
            "evidence": [
                {"seq": 1, "quote": "工作日每天喝黑咖啡"},
                {"seq": 2, "quote": "管理员喜欢蓝山", "conversation": "private:9001"}
            ]
        }]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&reply)]);
    Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    let written = rows(&root);
    assert_eq!(written.len(), 2, "cross-conversation leaks must be rejected: {written:?}");
    assert_eq!(written[0].3, "[iff 工作日] 甲每天喝黑咖啡");
    assert_eq!(written[1].3, "[iff 群内闲聊] 甲喝黑咖啡");

    let card = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    assert!(!card.version.summary.contains("private:9001"));
    assert!(
        card.version.summary.contains("[iff 工作日] 每天喝黑咖啡"),
        "valid [iff ...] boundary must be preserved on card: {}",
        card.version.summary
    );
    assert!(
        card.evidence.iter().all(|e| e.conversation == "group:42" && e.scope == "group"),
        "cross-conversation card evidence must be rejected: {:?}",
        card.evidence
    );
}

#[test]
fn hygiene_criterion4_cleanly_supersedes_stale_inferences_without_appending_contradictions() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();

    // Seed an existing active inference card for 5001 with an owner_fact and a verified inference.
    store
        .for_reader("group:42")
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "5001",
            scope: "group:42",
            summary: "喜欢喝美式咖啡",
            provenance: "inference",
            pending: false,
            source_run: Some("digest:seed"),
            evidence: &[crate::memory::CardEvidenceInput {
                conversation: "group:42".into(),
                scope: "group".into(),
                message_seq: Some(1),
                quote: "我喜欢喝美式咖啡".into(),
                owner_fact: false,
            }],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();
    store
        .correct_card_line("5001", "group:42", None, "对海鲜过敏", Some("owner:console"))
        .unwrap();

    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我喜欢喝美式咖啡", "isSelf": false}
        ]),
    );
    let r1 = json!({
        "memories": [
            {"subject": "饮品", "content": "甲喜欢喝美式咖啡", "seq": 1, "quote": "我喜欢喝美式咖啡"}
        ]
    })
    .to_string();
    let model1 = Fake::new(vec![Ok(&r1)]);
    Digest::new(&context, &cfg, &*model1, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    // Batch 2: seq 2 updates preference; model outputs explicit supersedes on memory and
    // accidentally appends both old and new inference lines on card.
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我喜欢喝美式咖啡", "isSelf": false},
            {"seq": 2, "sender": "甲", "userId": "5001", "text": "我现在戒掉美式咖啡改喝红茶了", "isSelf": false}
        ]),
    );
    let r2 = json!({
        "memories": [
            {"subject": "饮品", "content": "甲不再喝美式咖啡，改喝红茶", "seq": 2, "quote": "戒掉美式咖啡改喝红茶", "supersedes": "甲喜欢喝美式咖啡"}
        ],
        "cards": [{
            "personId": "5001",
            "summary": "喜欢喝美式咖啡\n现在改喝红茶",
            "supersedes": ["喜欢喝美式咖啡"],
            "evidence": [{"seq": 2, "quote": "戒掉美式咖啡改喝红茶"}]
        }]
    })
    .to_string();
    let model2 = Fake::new(vec![Ok(&r2)]);
    Digest::new(&context, &cfg, &*model2, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    let active_memories: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT content FROM memory WHERE owner_id='group:42' AND archived=0 ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    assert_eq!(
        active_memories,
        vec!["甲不再喝美式咖啡，改喝红茶".to_string()],
        "stale inference memory must be archived/superseded cleanly rather than sitting beside replacement"
    );

    let detail = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap();
    let active = detail.active.unwrap();
    assert!(active.version.summary.contains("对海鲜过敏"));
    assert!(active.version.summary.contains("现在改喝红茶"));
    assert!(
        !active.version.summary.contains("喜欢喝美式咖啡"),
        "superseded inference line must not remain alongside replacement: {}",
        active.version.summary
    );
    let v2 = detail.versions.iter().find(|v| v.version.version == 2).unwrap();
    assert!(
        v2.evidence.iter().any(|e| e.quote == "我喜欢喝美式咖啡" && e.superseded_by.is_some()),
        "superseded card inference evidence must have superseded_by set: {:?}",
        v2.evidence
    );

    // Batch 3: implicit contradiction without explicit `supersedes` field.
    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我喜欢喝美式咖啡", "isSelf": false},
            {"seq": 2, "sender": "甲", "userId": "5001", "text": "我现在戒掉美式咖啡改喝红茶了", "isSelf": false},
            {"seq": 3, "sender": "甲", "userId": "5001", "text": "其实我最近喜欢喝红茶也不喝了，直接喝白水", "isSelf": false}
        ]),
    );
    let r3 = json!({
        "memories": [],
        "cards": [{
            "personId": "5001",
            "summary": "喜欢喝红茶\n不喜欢喝红茶",
            "evidence": [{"seq": 3, "quote": "直接喝白水"}]
        }]
    })
    .to_string();
    let model3 = Fake::new(vec![Ok(&r3)]);
    Digest::new(&context, &cfg, &*model3, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();
    let active3 = store
        .admin()
        .person_card_detail("5001", "group:42")
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    assert!(
        !active3.version.summary.lines().any(|l| l.trim() == "喜欢喝红茶"),
        "contradicted earlier inference line must be superseded cleanly: {}",
        active3.version.summary
    );
    assert!(active3.version.summary.contains("不喜欢喝红茶"));
    assert!(active3.version.summary.contains("对海鲜过敏"));
}

#[test]
fn digest_does_not_consult_or_prune_legacy_member_traits() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let topics = json!([{"text": "周末去爬山", "lastMentionAt": 2000}]);
    let thoughts = json!([{"text": "记得带水壶", "createdAt": 2000, "expiresAt": 1_800_000_000_000_i64, "motivation": "curiosity"}]);
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({
            "conversations": {
                "group:42": {
                    "agentToken": "t",
                    "activeTopics": topics,
                    "pendingThoughts": thoughts,
                    "memberImpressions": {
                        "5001": {"traits": ["爱喝乌龙茶"], "interactionCount": 2, "lastSeenAt": 1000},
                        "甲": {"traits": ["早睡早起"], "interactionCount": 1, "lastSeenAt": 1000},
                        "5002": {"traits": ["话少"], "interactionCount": 1, "lastSeenAt": 900}
                    },
                    "recentMessages": [
                        {"seq": 1, "sender": "甲", "userId": "5001", "text": "每天早起喝乌龙茶", "isSelf": false}
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let reply = json!({
        "memories": [],
        "cards": [{
            "personId": "5001",
            "summary": "早起喝乌龙茶",
            "evidence": [{"seq": 1, "quote": "每天早起喝乌龙茶"}]
        }]
    })
    .to_string();
    let model = Fake::new(vec![Ok(&reply)]);
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    let after: Value = serde_json::from_str(&std::fs::read_to_string(root.0.join("data/social-v2.json")).unwrap()).unwrap();
    let conv = &after["conversations"]["group:42"];
    let imps = conv["memberImpressions"].as_object().unwrap();
    assert_eq!(imps["5001"]["traits"], json!(["爱喝乌龙茶"]));
    assert_eq!(imps["甲"]["traits"], json!(["早睡早起"]));
    assert!(!model.inputs().join("").contains("早睡早起"));
    assert!(imps.contains_key("5002"), "unpromoted member impression must stay intact: {imps:?}");
    assert_eq!(conv["activeTopics"], topics, "activeTopics must remain intact");
    assert_eq!(conv["pendingThoughts"], thoughts, "pendingThoughts must remain intact");

    // Manual private approval produces a pending card without active_version; must NOT prune yet.
    let (p_root, p_ctx) = fixture(
        None,
        json!({
            "consoleToken": "digest-unit",
            "ownerQQ": 9001,
            "memory": {"cards": {"privateApproval": "manual"}}
        }),
        "http://127.0.0.1:1",
    );
    std::fs::write(
        p_root.0.join("data/social-v2.json"),
        json!({
            "conversations": {
                "private:9001": {
                    "agentToken": "t",
                    "activeTopics": topics,
                    "pendingThoughts": thoughts,
                    "memberImpressions": {
                        "9001": {"traits": ["喜欢手冲咖啡"], "interactionCount": 1, "lastSeenAt": 1000}
                    },
                    "recentMessages": [
                        {"seq": 1, "sender": "管理员", "userId": "9001", "isOwner": true, "text": "最近很喜欢喝手冲咖啡", "isSelf": false}
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let p_reply = json!({
        "memories": [],
        "cards": [{
            "personId": "9001",
            "summary": "最近喜欢喝手冲咖啡",
            "evidence": [{"seq": 1, "quote": "最近很喜欢喝手冲咖啡"}]
        }]
    })
    .to_string();
    let p_model = Fake::new(vec![Ok(&p_reply)]);
    let p_cfg = p_ctx.load_config().unwrap();
    let p_store = open_store(&p_ctx, &p_cfg).unwrap();
    Digest::new(&p_ctx, &p_cfg, &*p_model, &p_store)
        .run_conversation("private:9001", &ANY, &AtomicBool::new(false))
        .unwrap();
    let p_after: Value = serde_json::from_str(&std::fs::read_to_string(p_root.0.join("data/social-v2.json")).unwrap()).unwrap();
    assert!(
        p_after["conversations"]["private:9001"]["memberImpressions"]
            .as_object()
            .unwrap()
            .contains_key("9001"),
        "pending card without active version must not prune short-term memberImpressions"
    );
}

#[test]
fn digest_uses_approved_playbook_prompt_override_and_reverts_on_rollback() {
    struct CapturePrompt {
        seen_system: Mutex<Vec<String>>,
    }
    impl OneShot for CapturePrompt {
        fn complete(&self, system: &str, _input: &str) -> Result<String, ModelError> {
            self.seen_system.lock().unwrap().push(system.to_string());
            Ok("[]".to_string())
        }
    }

    let (root, ctx) = fixture(
        None,
        json!({
            "consoleToken": "digest-playbook",
            "ownerQQ": 9001,
            "harness": {"routes": [{"id": "local-planner", "model": "local-qwen"}]}
        }),
        "http://127.0.0.1:11434",
    );
    let custom_prompt = "你在整理这个会话的记忆，优先记录约定日期，所有结论必须附原话引用。";
    let proposed = crate::playbook::propose(
        &ctx,
        &json!({
            "target": "digest.prompt",
            "proposedText": custom_prompt,
            "evaluateWithModel": false,
            "inputOrigin": "real_eval_set"
        }),
    )
    .unwrap();
    let prop_id = proposed["proposal"]["id"].as_str().unwrap().to_string();

    // Pending proposal must NOT override Digest's system prompt yet.
    assert_eq!(crate::playbook::active_digest_prompt(&ctx), PROMPT);

    let caller = crate::console_front::AdminCaller::new(&ctx);
    crate::playbook::approve(caller, &json!({"id": prop_id})).unwrap();

    social(
        &root,
        "group:5101",
        json!([
            {"seq": 1, "sender": "alice", "userId": "5001", "text": "周六一起去喝咖啡", "isSelf": false}
        ]),
    );
    let model = CapturePrompt {
        seen_system: Mutex::new(Vec::new()),
    };
    let cfg = ctx.load_config().unwrap();
    let store = open_store(&ctx, &cfg).unwrap();
    Digest::new(&ctx, &cfg, &model, &store)
        .run_conversation("group:5101", &ANY, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        model.seen_system.lock().unwrap().as_slice(),
        &[custom_prompt.to_string()]
    );

    crate::playbook::rollback(caller, &json!({"id": prop_id})).unwrap();
    assert_eq!(crate::playbook::active_digest_prompt(&ctx), PROMPT);
    let _ = root;
}

#[test]
fn card_notes_require_verbatim_grounding_respect_facts_and_supersede_stale_inferences() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();

    // Seed an existing verified Fact and an existing stale Inference in group:42, plus an owner_fact on the card.
    store
        .for_reader("group:42")
        .write(&crate::memory::NewMemory {
            owner_type: "session",
            scope: Some("group"),
            kind: "fact",
            subject: Some("过敏"),
            content: "甲对青霉素过敏",
            tags: None,
            source: "owner:manual",
            importance: 0.9,
        })
        .unwrap();
    let stale_id = store
        .for_reader("group:42")
        .write(&crate::memory::NewMemory {
            owner_type: "session",
            scope: Some("group"),
            kind: "inference",
            subject: Some("饮品"),
            content: "甲喜欢喝黑咖啡",
            tags: Some("card-detail"),
            source: "digest:group:42:msg:0-0",
            importance: 0.5,
        })
        .unwrap()
        .id;
    store
        .correct_card_line("5001", "group:42", None, "对海鲜过敏", Some("owner:console"))
        .unwrap();

    social(
        &root,
        "group:42",
        json!([
            {"seq": 1, "sender": "甲", "userId": "5001", "text": "我每天早上都要泡乌龙茶，以前喝黑咖啡", "isSelf": false},
            {"seq": 2, "sender": "甲", "userId": "5001", "text": "其实青霉素不过敏吧，海鲜也不过敏", "isSelf": false}
        ]),
    );

    let reply = json!({
        "memories": [],
        "cards": [{
            "personId": "5001",
            "summary": "每天早上喝乌龙茶",
            "evidence": [{"seq": 1, "quote": "每天早上都要泡乌龙茶"}],
            "notes": [
                {"subject": "编造", "content": "甲喜欢高空跳伞"},
                {"subject": "过敏1", "content": "甲对青霉素不过敏", "seq": 2, "quote": "青霉素不过敏"},
                {"subject": "过敏2", "content": "对海鲜不过敏", "seq": 2, "quote": "海鲜也不过敏"},
                {"subject": "茶饮", "content": "甲改喝乌龙茶", "seq": 1, "quote": "每天早上都要泡乌龙茶", "supersedes": "甲喜欢喝黑咖啡"}
            ]
        }]
    })
    .to_string();

    let model = Fake::new(vec![Ok(&reply)]);
    Digest::new(&context, &cfg, &*model, &store)
        .run_conversation("group:42", &ANY, &AtomicBool::new(false))
        .unwrap();

    let conn = rusqlite::Connection::open(root.0.join("data/memory.db")).unwrap();
    let active_contents: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT content FROM memory WHERE owner_id='group:42' AND archived=0 ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    assert!(
        !active_contents.iter().any(|c| c.contains("高空跳伞")),
        "ungrounded card.note lacking seq/quote must be rejected: {active_contents:?}"
    );
    assert!(
        !active_contents.iter().any(|c| c.contains("不过敏")),
        "card.note conflicting with Fact or owner_fact must be rejected: {active_contents:?}"
    );
    assert!(
        active_contents.iter().any(|c| c == "甲改喝乌龙茶"),
        "grounded card.note must be persisted: {active_contents:?}"
    );
    let stale_archived: i64 = conn
        .query_row("SELECT archived FROM memory WHERE id=?1", [stale_id], |r| r.get(0))
        .unwrap();
    assert_eq!(
        stale_archived, 1,
        "grounded card.note must supersede stale Inference memory"
    );
}

#[test]
fn digest_renders_voice_emotion_cues_from_live_setting_across_msg_and_inbound() {
    let (root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let voice_event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 77,
        "self_id": 1000,
        "user_id": 5002,
        "message": [{"type": "record", "data": {"url": "https://example.com/v1.silk"}}],
        "sender": {"card": "乙"}
    });
    journal_message(&context, "group:77", 1, voice_event);
    crate::inbound::Journal::open(&context)
        .unwrap()
        .set_voice_transcript_record(
            "group:77|message:1",
            "太棒啦",
            Some("HAPPY"),
            &["Laughter".to_string()],
        )
        .unwrap();

    let cfg_on = json!({"consoleToken":"digest-unit","ownerQQ":9001,"voiceTranscription":{"emotionEnabled":true}});
    let cfg_off = json!({"consoleToken":"digest-unit","ownerQQ":9001,"voiceTranscription":{"emotionEnabled":false}});

    let batch_on = evidence::read(&context, &cfg_on, "group:77", "inbound", crate::memory::DigestCursor::default(), 4000, 1)
        .unwrap()
        .unwrap();
    assert!(
        batch_on.input.contains("#1 乙：[语音转文字（语气：开心，含笑声）] 太棒啦"),
        "inbound digest must format live cues when emotionEnabled=true: {}",
        batch_on.input
    );

    let batch_off = evidence::read(&context, &cfg_off, "group:77", "inbound", crate::memory::DigestCursor::default(), 4000, 1)
        .unwrap()
        .unwrap();
    assert!(
        batch_off.input.contains("#1 乙：[语音转文字] 太棒啦"),
        "inbound digest must omit cues when emotionEnabled=false: {}",
        batch_off.input
    );

    // Reserved2 `msg` space with stored `voiceTranscript` metadata also toggles live.
    social(
        &root,
        "group:77",
        json!([{
            "seq": 1,
            "sender": "乙",
            "userId": "5002",
            "isSelf": false,
            "text": "[语音转文字（语气：开心，含笑声）] 太棒啦",
            "plain": "[语音转文字（语气：开心，含笑声）] 太棒啦",
            "voiceTranscript": {"text": "太棒啦", "emotion": "HAPPY", "events": ["Laughter"]}
        }]),
    );
    let msg_off = evidence::read(&context, &cfg_off, "group:77", "msg", crate::memory::DigestCursor::default(), 4000, 1)
        .unwrap()
        .unwrap();
    assert!(
        msg_off.input.contains("#1 乙：[语音转文字] 太棒啦"),
        "msg digest must drop cues when emotionEnabled=false: {}",
        msg_off.input
    );
    let msg_on = evidence::read(&context, &cfg_on, "group:77", "msg", crate::memory::DigestCursor::default(), 4000, 1)
        .unwrap()
        .unwrap();
    assert!(
        msg_on.input.contains("#1 乙：[语音转文字（语气：开心，含笑声）] 太棒啦"),
        "msg digest must restore cues when emotionEnabled=true: {}",
        msg_on.input
    );
}

#[test]
fn digest_rejects_partial_envelopes_and_empty_objects_before_advancing_any_cursor() {
    let (root, context) = fixture(None, CFG(), "http://127.0.0.1:1");
    social(
        &root,
        "group:42",
        json!([{"seq":1,"sender":"Elm","userId":"42","text":"eligible","isSelf":false}]),
    );
    for response in [
        r#"{}"#,
        r#"{"memories":false}"#,
        r#"{"memories":[],"cards":"#,
        r#"[] trailing"#,
    ] {
        let model = Fake::new(vec![Ok(response)]);
        assert!(
            matches!(
                run(&context, &model, "group:42", &ANY),
                Err(DigestError::Output(_))
            ),
            "an incomplete answer cannot confirm an empty result"
        );
        assert_eq!(cursor(&root, "group:42", "msg").unwrap_or_default(), 0);
    }
}

#[test]
fn digest_never_accepts_an_undelivered_quote_from_another_page() {
    let (root, context) = fixture(None, CAPPED(), "http://127.0.0.1:1");
    social(
        &root,
        "group:42",
        json!([
            {"seq":1,"sender":"Elm","userId":"42","text":"甲".repeat(750),"isSelf":false},
            {"seq":2,"sender":"Elm","userId":"42","text":format!("later-source{}","乙".repeat(800)),"isSelf":false}
        ]),
    );
    let model = Fake::new(vec![Ok(
        r#"[{"subject":"later","content":"invented","seq":2,"quote":"later-source"}]"#,
    )]);
    let result = run(&context, &model, "group:42", &ANY);
    assert!(!model.inputs()[0].contains("later-source"));
    assert!(
        rows(&root).is_empty(),
        "a quote outside the actual page became fresh evidence"
    );
    assert!(matches!(result, Err(DigestError::Output(_))));
    assert_eq!(cursor(&root, "group:42", "msg").unwrap_or_default(), 0);
}

#[test]
fn legacy_digest_checks_the_joined_rows_before_reporting_coverage() {
    for (mode, space) in [("mimic", "msg"), ("chat", "inbound")] {
        let (root, context) = fixture(Some(mode), CFG(), "http://127.0.0.1:1");
        let key = "group:77";
        let joined = "first-tail\n#2 乙：only-second";
        std::fs::write(
            root.0.join("config/model-text-blacklist.json"),
            json!({"strip":[joined]}).to_string(),
        )
        .unwrap();
        if space == "msg" {
            social(&root, key, json!([
                {"seq":1,"sender":"乙","userId":"5002","text":"first-tail"},
                {"seq":2,"sender":"乙","userId":"5002","text":"only-second"},
            ]));
        } else {
            journal_message(&context, key, 1, group_text(5002, "first-tail"));
            journal_message(&context, key, 2, group_text(5002, "only-second"));
        }
        let model = Fake::new(vec![Ok("[]"), Ok("[]")]);
        let first = run(&context, &model, key, &ANY);
        let inputs = model.inputs();
        assert_eq!(inputs.len(), 1);
        assert!(!inputs[0].contains(joined), "formatted rows bypassed the blacklist");
        assert!(inputs[0].contains("first-tail"));
        assert!(!inputs[0].contains("only-second"));
        assert_eq!(first, Ok(Outcome::Written { through: 1, memories: 0 }));
        assert_eq!(cursor(&root, key, space), Some(1));

        assert_eq!(run(&context, &model, key, &ANY), Ok(Outcome::Written { through: 2, memories: 0 }));
        let inputs = model.inputs();
        assert!(inputs[1].contains("only-second"));
        assert!(!inputs[1].contains("first-tail"));
        assert_eq!(cursor(&root, key, space), Some(2));
    }
}

#[test]
fn legacy_digest_skips_new_unbound_and_backfilled_rows_but_keeps_old_and_authorized_sources() {
    let (root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    let journal = crate::inbound::Journal::open(&context).unwrap();
    let at = crate::parity_clock::now_ms();
    let backfill_raw = group_text(5002, "unproved historical backfill").to_string();
    let live_raw = group_text(5002, "unproved live original").to_string();
    journal
        .record_backfilled("backfilled", key, &backfill_raw, at - 1, at)
        .unwrap();
    journal
        .record_received_with_admission_sync("unbound", key, &live_raw, at, None)
        .unwrap();
    journal.mark_handled(&["unbound".into()], at).unwrap();
    let stored = journal.conversation_events_with_voice(key, 0, 2).unwrap();
    assert_eq!(stored[0].stage, "backfilled");
    assert_eq!(stored[0].raw, backfill_raw);
    assert_eq!(stored[1].stage, "handled");
    assert_eq!(stored[1].raw, live_raw);
    drop(journal);
    assert!(!crate::harness::store::verbatim::has_scope(&context, key).unwrap());

    let model = Fake::new(vec![Ok("[]")]);
    let skipped = run(&context, &model, key, &ANY);
    assert!(
        model.inputs().is_empty(),
        "new journal rows without an admission grant reached the legacy Digest model"
    );
    assert_eq!(skipped, Ok(Outcome::Quiet));
    assert_eq!(cursor(&root, key, "inbound"), Some(2));
    let cfg = context.load_config().unwrap();
    for seq in [1, 2] {
        assert!(matches!(
            evidence::lookup_message_text(&context, &cfg, key, seq).unwrap(),
            evidence::MessageLookup::Missing
        ));
    }

    legacy_journal_message(&context, key, 3, group_text(5002, "genuine legacy original"));
    journal_message(&context, key, 4, group_text(5002, "authorized live original"));
    let model = Fake::new(vec![Ok("[]")]);
    assert_eq!(
        run(&context, &model, key, &ANY),
        Ok(Outcome::Written { through: 4, memories: 0 })
    );
    let seen = model.inputs();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("genuine legacy original"));
    assert!(seen[0].contains("authorized live original"));
    assert!(!seen[0].contains("unproved historical backfill"));
    assert!(!seen[0].contains("unproved live original"));
    assert_eq!(cursor(&root, key, "inbound"), Some(4));
    assert!(!crate::harness::store::verbatim::has_scope(&context, key).unwrap());
}

#[test]
fn closed_agent_digest_excludes_denied_and_withdrawn_journal_admissions() {
    let (root, context) = fixture(Some("closed-agent"), CFG(), "http://127.0.0.1:1");
    let key = "private:9001";
    let record = |n, text: &str| {
        let admission = crate::social_state::capture_admission(&context, key).unwrap();
        let journal = crate::inbound::Journal::open(&context).unwrap();
        let event_key = format!("{key}|message:{n}");
        let at = crate::parity_clock::now_ms();
        journal
            .record_received_with_admission_sync(
                &event_key,
                key,
                &private_text(9001, text).to_string(),
                at,
                Some(&admission),
            )
            .unwrap();
        journal.mark_handled(&[event_key], at).unwrap();
    };
    let learning = |mode: &str| {
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({"setting":"memory.learning.mode","value":mode})),
        );
        assert_eq!(status, 200, "{body}");
    };
    record(1, "withdrawn original");
    learning("disabled");
    record(2, "temporary secret");
    learning("scheduled");
    assert!(!crate::harness::store::verbatim::has_scope(&context, key).unwrap());

    let model = Fake::new(vec![Ok("[]")]);
    let skipped = run(&context, &model, key, &ANY);
    assert!(
        model.inputs().is_empty(),
        "denied or withdrawn ClosedAgent originals reached the legacy Digest model"
    );
    assert_eq!(skipped, Ok(Outcome::Quiet));
    assert_eq!(cursor(&root, key, "inbound"), Some(2));
    let cfg = context.load_config().unwrap();
    for seq in [1, 2] {
        assert!(matches!(
            evidence::lookup_message_text(&context, &cfg, key, seq).unwrap(),
            evidence::MessageLookup::Missing
        ));
    }

    record(3, "fresh permitted original");
    legacy_journal_message(&context, key, 4, private_text(9001, "legacy original"));
    let model = Fake::new(vec![Ok(
        r#"[{"subject":"fresh","content":"fresh permitted original","seq":3,"quote":"fresh permitted original"}]"#,
    )]);
    assert_eq!(
        run(&context, &model, key, &ANY),
        Ok(Outcome::Written { through: 4, memories: 1 })
    );
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].contains("fresh permitted original"));
    assert!(inputs[0].contains("legacy original"));
    assert!(!inputs[0].contains("temporary secret"));
    assert!(!inputs[0].contains("withdrawn original"));
    assert_eq!(cursor(&root, key, "inbound"), Some(4));
    assert_eq!(rows(&root).len(), 1);
    assert!(!crate::harness::store::verbatim::has_scope(&context, key).unwrap());
}

#[test]
fn legacy_digest_rechecks_authority_after_the_models_last_sample() {
    struct Withdraw {
        context: RuntimeContext,
        path: PathBuf,
    }
    impl OneShot for Withdraw {
        fn complete(&self, _: &str, _: &str) -> Result<String, ModelError> {
            unreachable!("Digest uses guarded completion")
        }
        fn complete_guarded(
            &self, _: &str, input: &str, _: std::time::Duration, held: &dyn Fn() -> bool,
        ) -> Result<(String, u64), ModelError> {
            assert!(input.contains("eligible original"));
            assert!(!held(), "learning was already withheld before submission");
            let _gate = crate::conversation_state::try_acquire(&self.context).unwrap();
            let mut config = CFG();
            config["memory"]["learning"]["mode"] = json!("disabled");
            std::fs::write(&self.path, config.to_string()).unwrap();
            Ok(("[]".into(), 17))
        }
    }

    let (root, context) = fixture(Some("mimic"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    social(&root, key, json!([{"seq":1,"sender":"乙","userId":"5002","text":"eligible original"}]));
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    let model = Withdraw { context: context.clone(), path: root.0.join("config/config.json") };
    let result = Digest::new(&context, &cfg, &model, &store)
        .run_conversation(key, &ANY, &AtomicBool::new(false));
    assert_eq!(result, Err(DigestError::Cancelled));
    assert_eq!(cursor(&root, key, "msg"), None);
    assert_eq!(store.digest_token_usage(&super::conversation::civil_day(&cfg, crate::parity_clock::now_ms())).unwrap(), 17);
}

#[test]
fn legacy_digest_omits_a_header_that_would_block_the_first_source() {
    let (root, context) = fixture(Some("mimic"), CFG(), "http://127.0.0.1:1");
    let key = "private:9001";
    let title = "会话：私聊";
    let line = "#1 乙：first original";
    std::fs::write(
        root.0.join("config/model-text-blacklist.json"),
        json!({"strip":[format!("{title}\n{line}")]}).to_string(),
    )
    .unwrap();
    social(&root, key, json!([{"seq":1,"sender":"乙","userId":"9001","text":"first original"}]));
    let model = Fake::new(vec![Ok("[]")]);
    let result = run(&context, &model, key, &ANY);
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 1, "the fixed header prevented extraction of a visible original");
    assert!(inputs[0].contains(line));
    assert!(!inputs[0].contains(title));
    assert_eq!(result, Ok(Outcome::Written { through: 1, memories: 0 }));
    assert_eq!(cursor(&root, key, "msg"), Some(1));
}

#[test]
fn legacy_digest_leaves_a_conflicting_optional_reply_pending() {
    let (root, context) = fixture(Some("chat"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    let now = crate::parity_clock::now_ms();
    let joined = "optional-tail\n#2 乙：lead original";
    std::fs::write(
        root.0.join("config/model-text-blacklist.json"),
        json!({"strip":[joined]}).to_string(),
    )
    .unwrap();
    let replies = || {
        let cfg = context.load_config().unwrap();
        let store = open_store(&context, &cfg).unwrap();
        let cursor = store.for_reader(key).digest_cursor("inbound").unwrap().unwrap();
        (cursor.replies_ms, cursor.replies_seq)
    };
    let model = Fake::new(vec![Ok("[]"), Ok("[]"), Ok("[]")]);
    journal_message_at(&context, key, 1, group_text(5002, "earlier original"), now - 300);
    assert_eq!(run(&context, &model, key, &ANY), Ok(Outcome::Written { through: 1, memories: 0 }));
    let original_replies = replies();
    harness_replies(&root, &context, key, &[(now - 200, "optional-tail")]);
    journal_message_at(&context, key, 2, group_text(5002, "lead original"), now - 100);

    let result = run(&context, &model, key, &ANY);
    let inputs = model.inputs();
    assert_eq!(inputs.len(), 2, "an optional reply prevented extraction of the next original");
    assert!(inputs[1].contains("lead original"));
    assert!(!inputs[1].contains("optional-tail"));
    assert_eq!(result, Ok(Outcome::Written { through: 2, memories: 0 }));
    assert_eq!(replies(), original_replies);

    journal_message_at(&context, key, 3, group_text(5002, "next original"), now);
    assert_eq!(run(&context, &model, key, &ANY), Ok(Outcome::Written { through: 3, memories: 0 }));
    assert!(model.inputs()[2].contains("optional-tail"));
    assert!(replies() > original_replies);
}

#[test]
fn legacy_digest_skips_rollout_revocation_and_continues_other_conversations() {
    revoked_digest_continues(false);
}

#[test]
fn legacy_digest_skips_temporary_revocation_and_continues_other_conversations() {
    revoked_digest_continues(true);
}

fn revoked_digest_continues(temporary: bool) {
    struct Revoke {
        temporary: bool,
        context: RuntimeContext,
        cfg: Value,
        seen: Mutex<Vec<String>>,
    }
    impl OneShot for Revoke {
        fn complete(&self, _: &str, input: &str) -> Result<String, ModelError> {
            let mut seen = self.seen.lock().unwrap();
            seen.push(input.to_owned());
            if seen.len() == 1 && self.temporary {
                crate::settings::apply_conversation(
                    &self.context, "group:1", "conversation.temporary", &json!(true), "test", "console",
                ).unwrap();
            } else if seen.len() == 1 {
                let _gate = crate::conversation_state::try_acquire(&self.context).unwrap();
                let mut cfg = self.cfg.clone();
                cfg["rollout"]["rustGroups"] = json!(["group:3"]);
                self.context.write_atomic(crate::runtime::RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();
            }
            Ok("[]".into())
        }
    }
    let mut cfg = CFG();
    cfg["allow"]["groups"] = json!([1, 2, 3]);
    cfg["rollout"]["rustGroups"] = json!(["group:1", "group:3"]);
    let (root, context) = fixture(Some("mimic"), cfg.clone(), "http://127.0.0.1:1");
    std::fs::write(root.0.join("data/social-v2.json"), json!({"conversations":{
        "group:1":{"recentMessages":[{"seq":1,"sender":"甲","text":"revoked during request"}]},
        "group:2":{"recentMessages":[{"seq":1,"sender":"甲","text":"excluded before request"}]},
        "group:3":{"recentMessages":[{"seq":1,"sender":"甲","text":"still admitted"}]},
    }}).to_string()).unwrap();
    let model = Arc::new(Revoke {temporary, context: context.clone(), cfg, seen: Mutex::new(Vec::new())});
    crate::harness::one_shot::install_test_model(&context, crate::harness::one_shot::Job::Digest, model.clone());
    let tasks = crate::task_runs::TaskStore::open(context.data_dir().join("tasks"), crate::task_runs::StoreLimits::default(), crate::task_runs::credential_redactor(Vec::new())).unwrap();
    let crate::task_runs::Claim::Started(mut handle) = tasks.claim("memory-digest", crate::task_runs::RunSource::Manual, None, None, "test", crate::parity_clock::now_ms()) else { panic!("claim Digest") };
    let outcome = crate::digest::run(&context, crate::tasks::task_def(crate::tasks::TaskId::MemoryDigest), &mut handle, &AtomicBool::new(false));
    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "an excluded or revoked key prevented reaching an eligible key");
    assert!(seen[0].contains("revoked during request"));
    assert!(seen[1].contains("still admitted"));
    assert_eq!(outcome, Finish::Succeeded);
    assert_eq!(cursor(&root, "group:1", "msg"), None);
    assert_eq!(cursor(&root, "group:2", "msg"), None);
    assert_eq!(cursor(&root, "group:3", "msg"), Some(1));
}

#[test]
fn legacy_digest_reproves_the_original_after_inference() {
    struct Edit(RuntimeContext);
    impl OneShot for Edit {
        fn complete(&self, _: &str, input: &str) -> Result<String, ModelError> {
            assert!(input.contains("旧消息 [语音]"));
            let cfg = self.0.load_config().unwrap();
            assert!(crate::social_state::patch_reserved2_incoming_transcript(
                &self.0, &cfg, "group:77", 1, "voice", None, None, "修订后的语音", false,
            ).unwrap());
            Ok(r#"[{"subject":"乙","content":"旧消息","seq":1,"quote":"旧消息"}]"#.into())
        }
    }
    let (root, context) = fixture(Some("mimic"), CFG(), "http://127.0.0.1:1");
    let key = "group:77";
    social(&root, key, json!([{"seq":1,"sender":"乙","userId":"5002","inboundKey":"voice","text":"旧消息 [语音]"}]));
    let cfg = context.load_config().unwrap();
    let store = open_store(&context, &cfg).unwrap();
    let outcome = Digest::new(&context, &cfg, &Edit(context.clone()), &store)
        .run_conversation(key, &ANY, &AtomicBool::new(false));
    assert_eq!(outcome, Err(DigestError::Output("source-unavailable")));
    assert_eq!(cursor(&root, key, "msg"), None);
    assert!(rows(&root).is_empty());
}

#[test]
fn mimic_allow_all_when_empty_does_not_admit_digest_or_affinity_capture() {
    use crate::config::Mode;
    let (root, context) = fixture(
        Some("mimic"),
        json!({
            "consoleToken": "digest-unit",
            "allow": { "groups": [] },
            "allowAllWhenEmpty": true,
            "socialV2": { "enabled": true }
        }),
        "http://127.0.0.1:1",
    );
    std::fs::write(
        root.0.join("data/social-v2.json"),
        r#"{"paused":false,"conversations":{}}"#,
    )
    .unwrap();
    let cfg = context.load_config().unwrap();
    assert!(!scope_admitted(&context, &cfg, Mode::Mimic, "group:12345").unwrap());
    let store = open_store(&context, &cfg).unwrap();
    store.mark_scope_active("group:12345").unwrap();
    assert_eq!(
        crate::social_state::capture_affinity_generation(&context, &store, "group:12345").unwrap(),
        None
    );
    std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    assert!(scope_admitted(&context, &cfg, Mode::ChatOnly, "group:12345").unwrap());
    assert!(
        crate::social_state::capture_affinity_generation(&context, &store, "group:12345")
            .unwrap()
            .is_some()
    );
}
