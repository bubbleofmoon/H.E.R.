//! Unit tests of `voice_stt` (#170, #554). No test contacts QQ or binds a live socket:
//! audio downloads use `FakeFetcher`, notices use `FakeNotifier`, and helper calls use either
//! `FakeTranscriber` or `loopback_http::test_support::MemoryTransport` over `VoiceTranscriber`.

use super::*;
use crate::inbound::{Journal, SharedJournal};
use crate::loopback_http::test_support::{MemoryTransport, ScriptedStreamConfig, Step};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

/// A SILK v3 record as QQ sends it (leading 0x02) with `packets` three-byte packets.
pub(crate) fn silk(packets: usize) -> Vec<u8> {
    let mut bytes = vec![0x02];
    bytes.extend_from_slice(b"#!SILK_V3");
    for index in 0..packets {
        bytes.extend_from_slice(&3i16.to_le_bytes());
        bytes.extend_from_slice(&[0xA5, (index % 251) as u8, 0x5A]);
    }
    bytes
}

/// A `200` answer carrying `json`.
pub(crate) fn ok_reply(json: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    )
    .into_bytes()
}

fn header(head: &str, name: &str) -> Option<String> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

/// A selected runtime whose `config.json` holds `voice` as `voiceTranscription`, plus its open `SharedJournal`.
fn runtime(label: &str, voice: Value) -> (PathBuf, RuntimeContext, SharedJournal) {
    let root = crate::install_root::development_root(
        std::env::temp_dir().join(format!("her-stt-{label}-{}", crate::turn_ledger::mint_id(""))),
    );
    for dir in ["config", "data/logs", "resources", "user/dsh"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(
        root.join("config/config.json"),
        json!({"consoleToken": "synthetic-review-token", "voiceTranscription": voice}).to_string(),
    )
    .unwrap();
    std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let journal = SharedJournal::new(Journal::open(&context).unwrap());
    (root, context, journal)
}

fn record_message(url: &str) -> Value {
    json!([{"type": "record", "data": {"file": "0f0e.amr", "url": url}}])
}

/// The run-record lines of `context` naming `event`.
fn records(context: &RuntimeContext, event: &str) -> Vec<Value> {
    crate::recovery_log::flush(context);
    let text = std::fs::read_to_string(context.runtime_root().join("data/run-record.jsonl")).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["event"] == event)
        .collect()
}

/// Every file under `root` whose bytes contain `needle`.
fn files_holding(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read(&path)
                .unwrap_or_default()
                .windows(needle.len())
                .any(|w| w == needle)
            {
                found.push(path);
            }
        }
    }
    found
}

#[derive(Clone, Copy)]
enum Delay {
    Share,
    Fixed(Duration),
}

struct FakeFetcher {
    fixtures: Mutex<BTreeMap<String, Vec<u8>>>,
    delays: Mutex<BTreeMap<String, Delay>>,
    budgets: Mutex<BTreeMap<String, Duration>>,
}

impl FakeFetcher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fixtures: Mutex::new(BTreeMap::new()),
            delays: Mutex::new(BTreeMap::new()),
            budgets: Mutex::new(BTreeMap::new()),
        })
    }

    fn insert(&self, url: &str, bytes: Vec<u8>) {
        self.fixtures.lock().unwrap().insert(url.to_string(), bytes);
    }

    fn set_delay(&self, url: &str, delay: Delay) {
        self.delays.lock().unwrap().insert(url.to_string(), delay);
    }

    fn budget_for(&self, url: &str) -> Option<Duration> {
        self.budgets.lock().unwrap().get(url).copied()
    }
}

impl AudioFetcher for FakeFetcher {
    fn fetch(
        &self,
        context: &RuntimeContext,
        url: &str,
        max_bytes: usize,
        budget: Duration,
    ) -> Result<Vec<u8>, Failure> {
        self.budgets.lock().unwrap().insert(url.to_string(), budget);
        let delay = self.delays.lock().unwrap().get(url).copied();
        match delay {
            Some(Delay::Share) => std::thread::sleep(budget),
            Some(Delay::Fixed(fixed)) => std::thread::sleep(fixed),
            None => {}
        }
        transfer_folder(context)?;
        let bytes = self
            .fixtures
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .ok_or(Failure::Download)?;
        if bytes.len() > max_bytes {
            return Err(Failure::Download);
        }
        Ok(bytes)
    }
}

struct FakeTranscriber {
    answer: Mutex<Result<String, Failure>>,
    calls: AtomicUsize,
}

impl FakeTranscriber {
    fn answering(text: &str) -> Arc<Self> {
        Arc::new(Self {
            answer: Mutex::new(Ok(text.to_string())),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Transcriber for FakeTranscriber {
    fn transcribe(&self, _audio: &[u8], _deadline: Instant) -> Result<String, Failure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().unwrap().clone()
    }
}

struct FakeNotifier {
    now_ms: AtomicI64,
    told: Mutex<Vec<(String, String, i64)>>,
}

impl FakeNotifier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now_ms: AtomicI64::new(0),
            told: Mutex::new(Vec::new()),
        })
    }

    fn set_clock(&self, ms: i64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }

    fn messages(&self) -> Vec<String> {
        self.told
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text, _)| text.clone())
            .collect()
    }
}

impl OutageNotifier for FakeNotifier {
    fn notify(&self, _context: &RuntimeContext, _cfg: &Value, text: &str, key: &str) -> bool {
        let now = self.now_ms.load(Ordering::SeqCst);
        let mut told = self.told.lock().unwrap();
        if told.iter().any(|(k, _, at)| k == key && now - at < 60_000) {
            return false;
        }
        told.push((key.to_string(), text.to_string(), now));
        true
    }
}

#[test]
fn settings_are_off_by_default_and_clamp_each_bound_on_both_sides() {
    let off = Settings::from_config(&json!({}));
    assert!(!off.applies_to("group:1"), "no conversation is transcribed by default");
    assert_eq!(off.limits, Limits { max_bytes: 1_048_576, max_seconds: 60 });
    assert_eq!(off.timeout, Duration::from_millis(8_000));
    for (bytes, expected) in [(65_535u64, 65_536usize), (65_536, 65_536), (4_194_304, 4_194_304), (4_194_305, 4_194_304)] {
        let read = Settings::from_config(&json!({"voiceTranscription": {"maxBytes": bytes}})).limits.max_bytes;
        assert_eq!(read, expected, "maxBytes {bytes}");
    }
    for (ms, expected) in [(999u64, 1_000u64), (1_000, 1_000), (20_000, 20_000), (20_001, 20_000)] {
        let read = Settings::from_config(&json!({"voiceTranscription": {"timeoutMs": ms}})).timeout;
        assert_eq!(read, Duration::from_millis(expected), "timeoutMs {ms}");
    }
    for (seconds, expected) in [(0u64, 1u64), (1, 1), (60, 60), (61, 60)] {
        let read = Settings::from_config(&json!({"voiceTranscription": {"maxSeconds": seconds}})).limits.max_seconds;
        assert_eq!(read, expected, "maxSeconds {seconds}");
    }
    let odd = Settings::from_config(&json!({"voiceTranscription": {"maxBytes": "big", "conversations": ["group:1", 2, "private:3"]}}));
    assert_eq!(odd.limits.max_bytes, 1_048_576, "a value that is not a number reads as the default");
    assert!(odd.applies_to("group:1") && odd.applies_to("private:3"));
    assert!(!odd.applies_to("2") && !odd.applies_to("group:2"), "only key strings opt in");
}

#[test]
fn only_a_message_of_exactly_one_record_with_a_web_address_is_transcribed() {
    let url = "https://voice.fixture.test/1";
    assert_eq!(record_url(&record_message(url)).as_deref(), Some(url));
    let with_text = json!([{"type": "text", "data": {"text": "听"}}, {"type": "record", "data": {"url": url}}]);
    assert_eq!(record_url(&with_text).as_deref(), Some(url));
    let two = json!([{"type": "record", "data": {"url": url}}, {"type": "record", "data": {"url": url}}]);
    assert_eq!(record_url(&two), None, "two records are not one voice message");
    for message in [
        json!([{"type": "record", "data": {"file": "a.amr"}}]),
        json!([{"type": "record", "data": {"url": "file:///etc/passwd"}}]),
        json!([{"type": "record", "data": {"url": "ftp://voice.fixture.test/1"}}]),
        json!([{"type": "image", "data": {"url": url}}]),
        json!("[CQ:record,file=a.amr]"),
        Value::Null,
    ] {
        assert_eq!(record_url(&message), None, "{message}");
    }
}

#[test]
fn silk_framing_counts_packets_and_refuses_broken_framing() {
    assert_eq!(silk_packets(&silk(3)), Some(3));
    assert_eq!(silk_packets(&silk(2)[1..]), Some(2), "the leading 0x02 is optional");
    let mut ended = silk(2);
    ended.extend_from_slice(&(-1i16).to_le_bytes());
    assert_eq!(silk_packets(&ended), Some(2), "a final -1 ends the stream");
    let mut dtx = b"#!SILK_V3".to_vec();
    dtx.extend_from_slice(&0i16.to_le_bytes());
    assert_eq!(silk_packets(&dtx), Some(1), "a zero-length packet counts");
    let mut early = silk(1);
    early.extend_from_slice(&(-1i16).to_le_bytes());
    early.extend_from_slice(&[1, 2]);
    assert_eq!(silk_packets(&early), None, "a negative length before the end");
    let mut cut = silk(2);
    cut.pop();
    assert_eq!(silk_packets(&cut), None, "a cut packet");
    let mut half = silk(1);
    half.push(3);
    assert_eq!(silk_packets(&half), None, "half a length");
    assert_eq!(silk_packets(&silk(0)), None, "a header without packets is no record");
    assert_eq!(silk_packets(b"\x02#!SILK_V2\x03\x00abc"), None, "another header");
    assert_eq!(silk_packets(b"#!AMR\n"), None);
}

#[test]
fn a_record_longer_than_the_limit_or_not_silk_never_reaches_the_helper() {
    let (root, context, journal) = runtime("bounds", Value::Null);
    drop(journal);
    let fetcher = FakeFetcher::new();
    let limits = Limits { max_bytes: 1 << 20, max_seconds: 1 };
    let deadline = || Instant::now() + Duration::from_secs(5);
    let fixtures = [
        ("fifty", silk(50)),
        ("fifty-one", silk(51)),
        ("amr", b"#!AMR\n\x3c\x00\x00".to_vec()),
        ("small", silk(10)),
    ];
    for (name, bytes) in fixtures {
        fetcher.insert(&format!("https://voice.fixture.test/bounds-{name}"), bytes);
    }
    let url = |name: &str| format!("https://voice.fixture.test/bounds-{name}");
    let fake = FakeTranscriber::answering("好");
    let fifty = transcribe_record(&context, &*fetcher, &url("fifty"), limits, &*fake, deadline());
    let fifty_one = transcribe_record(&context, &*fetcher, &url("fifty-one"), limits, &*fake, deadline());
    let amr = transcribe_record(&context, &*fetcher, &url("amr"), limits, &*fake, deadline());
    let missing = transcribe_record(&context, &*fetcher, &url("missing"), limits, &*fake, deadline());
    let tight = Limits { max_bytes: silk(10).len() - 1, max_seconds: 60 };
    let over_cap = transcribe_record(&context, &*fetcher, &url("small"), tight, &*fake, deadline());
    let calls = fake.calls();
    let silent = FakeTranscriber::answering("<|zh|><|EMO_UNKNOWN|>");
    let empty = transcribe_record(&context, &*fetcher, &url("small"), limits, &*silent, deadline());
    let spent = transcribe_record(&context, &*fetcher, &url("small"), limits, &*fake, Instant::now());
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(fifty, Ok("好".to_string()), "50 packets fit one second");
    assert_eq!(fifty_one, Err(Failure::TooLong), "51 packets prove more than one second");
    assert_eq!(amr, Err(Failure::Unsupported));
    assert_eq!(missing, Err(Failure::Download));
    assert_eq!(over_cap, Err(Failure::Download), "one byte over maxBytes");
    assert_eq!(calls, 1, "only the record within the limits reached the helper");
    assert_eq!(empty, Err(Failure::Empty));
    assert_eq!(spent, Err(Failure::Deadline), "a spent deadline downloads nothing");
}

#[test]
fn the_transcript_loses_tags_brackets_and_line_breaks_and_is_capped() {
    assert_eq!(
        clean("<|zh|><|NEUTRAL|><|Speech|><|withitn|>今天[CQ:at,qq=1]去【会话令牌】abc\r\n好的。").as_deref(),
        Some("今天［CQ:at,qq=1］去〔会话令牌〕abc 好的。")
    );
    assert_eq!(clean("[语音]").as_deref(), Some("［语音］"), "a transcript never forms the voice label");
    assert_eq!(clean("<|zh|><|EMO_UNKNOWN|>  \n "), None);
    assert_eq!(clean(""), None);
    let exact = "字".repeat(MAX_TRANSCRIPT_CHARS);
    assert_eq!(clean(&exact), Some(exact.clone()), "600 characters stay whole");
    let over = "字".repeat(MAX_TRANSCRIPT_CHARS + 1);
    assert_eq!(clean(&over), Some(format!("{exact}…")), "601 are cut to 600 and marked");
}

#[test]
fn the_transcript_replaces_only_the_messages_own_voice_label() {
    let heard = label("你好");
    assert_eq!(apply("[引用 小明：[语音]] [语音]", &heard), format!("[引用 小明：[语音]] {heard}"));
    assert_eq!(apply("[语音]", &heard), heard);
    assert_eq!(apply("没有语音", &heard), "没有语音");
}

#[test]
fn the_label_names_no_denied_term_and_the_transcript_passes_the_model_view_strip() {
    assert!(
        crate::model_text_policy::denied_terms(&label("你好")).is_empty(),
        "the label names no harness, model maker or AI: {:?}",
        crate::model_text_policy::denied_terms(&label("你好"))
    );
    assert_eq!(LABEL, "[语音转文字]");
    let cfg = json!({"socialV2": {"context": {"stripFromModelText": ["秘密"]}}});
    assert_eq!(crate::model_view::strip_from_model_text(&label("说了秘密"), &cfg), label("说了【已隐藏】"));
}

#[test]
fn the_helper_must_be_a_loopback_ip_origin() {
    for origin in ["http://127.0.0.1:9000", "http://[::1]:9000", "http://127.8.9.10:9000"] {
        assert!(HttpTranscriber::new(origin).is_some(), "{origin}");
    }
    for origin in [
        "http://192.168.1.5:9000",
        "http://10.0.0.2:9000",
        "http://8.8.8.8:80",
        "http://localhost:9000",
        "https://127.0.0.1:9000",
        "http://127.0.0.1:9000/",
        "http://127.0.0.1",
        "http://user@127.0.0.1:9000",
        "http://127.0.0.1:0",
        "",
    ] {
        assert!(HttpTranscriber::new(origin).is_none(), "member audio goes to this host only: {origin}");
    }
}

#[test]
fn the_helper_gets_the_record_bytes_and_its_text_is_read() {
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"你好","lang":"zh","emotion":"NEUTRAL"}"#,
        )),
    )]));
    let helper = HttpTranscriber::with_transport(
        "http://127.0.0.1:9000",
        Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>,
    )
    .unwrap();
    let audio = silk(3);
    let text = helper.transcribe(&audio, Instant::now() + Duration::from_secs(5));
    assert_eq!(text, Ok("你好".to_string()));
    let raw_requests = transport.written_bytes();
    assert_eq!(raw_requests.len(), 1);
    let sep = raw_requests[0]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap();
    let head = std::str::from_utf8(&raw_requests[0][..sep]).unwrap();
    let body = &raw_requests[0][sep + 4..];
    assert!(head.starts_with("POST /v1/transcribe HTTP/1.1\r\n"));
    assert_eq!(header(head, "content-type").as_deref(), Some("application/octet-stream"));
    assert_eq!(body, audio.as_slice(), "the record goes as it is");
}

#[test]
fn helper_failures_are_classified_and_bounded_by_the_deadline() {
    let ask_step = |step: Step, timeout: Duration| {
        let transport = Arc::new(MemoryTransport::new(vec![step]));
        HttpTranscriber::with_transport("http://127.0.0.1:9000", transport)
            .unwrap()
            .transcribe(&silk(2), Instant::now() + timeout)
    };
    let ask = |reply: Vec<u8>| {
        ask_step(
            Step::Stream(ScriptedStreamConfig::reply_bytes(reply)),
            Duration::from_secs(5),
        )
    };
    assert_eq!(
        ask(b"HTTP/1.1 500 Internal\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec()),
        Err(Failure::Refused),
        "a 500 is a refusal"
    );
    assert_eq!(
        ask(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9000/other\r\nContent-Length: 0\r\n\r\n".to_vec()),
        Err(Failure::Refused),
        "redirects are refused without following"
    );
    assert_eq!(ask(ok_reply("not json")), Err(Failure::InvalidReply));
    assert_eq!(ask(ok_reply(r#"{"lang":"zh"}"#)), Err(Failure::InvalidReply), "no text");
    assert_eq!(
        ask(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"text\":\"hi\"}".to_vec()),
        Err(Failure::InvalidReply),
        "missing Content-Length is rejected"
    );
    assert_eq!(
        ask(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec()),
        Err(Failure::InvalidReply),
        "only a Content-Length body"
    );
    let chunked_json = r#"{"text":"你好"}"#;
    let chunked_valid = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        chunked_json.len(),
        chunked_json
    );
    assert_eq!(
        ask(chunked_valid.into_bytes()),
        Err(Failure::InvalidReply),
        "Transfer-Encoding: chunked must be rejected even for valid JSON"
    );
    let fits = format!(r#"{{"text":"{}"}}"#, "a".repeat(REPLY_MAX_BYTES - 11));
    assert_eq!(fits.len(), REPLY_MAX_BYTES);
    assert_eq!(ask(ok_reply(&fits)), Ok("a".repeat(REPLY_MAX_BYTES - 11)), "an answer of exactly 16 KiB is read");
    let over = format!(r#"{{"text":"{}"}}"#, "a".repeat(REPLY_MAX_BYTES - 10));
    assert_eq!(ask(ok_reply(&over)), Err(Failure::InvalidReply), "one byte more is refused");

    assert_eq!(
        ask_step(
            Step::Stream(ScriptedStreamConfig {
                write_plan: Vec::new(),
                read_plan: VecDeque::from([Ok(b"HTTP/1.1 200 OK\r\n".to_vec())]),
                delay_per_read: Duration::from_millis(120),
                delay_per_write: Duration::ZERO,
            }),
            Duration::from_millis(80),
        ),
        Err(Failure::TimedOut)
    );

    assert_eq!(
        ask_step(
            Step::ConnectError(std::io::ErrorKind::ConnectionRefused, "refused"),
            Duration::from_secs(5),
        ),
        Err(Failure::Unreachable)
    );

    // A helper that reads its request slowly cannot stretch the deadline: the write is bounded, not only each step of
    // it, and the runtime's one transcription slot is free again afterwards.
    let (root, context, journal) = runtime("slow-reader", Value::Null);
    let url = "https://voice.fixture.test/slow-reader";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(10));
    let slow_transport = Arc::new(MemoryTransport::new(vec![Step::Stream(ScriptedStreamConfig {
        write_plan: vec![Ok(4); 25],
        read_plan: VecDeque::new(),
        delay_per_read: Duration::ZERO,
        delay_per_write: Duration::from_millis(100),
    })]));
    let helper = HttpTranscriber::with_transport("http://127.0.0.1:9000", slow_transport).unwrap();
    let limits = Limits { max_bytes: 1 << 20, max_seconds: 60 };
    let vt = VoiceTranscriber::new(context.clone(), journal);
    let permit = vt.claim_running().expect("the slot is free");
    let deadline = Instant::now() + Duration::from_millis(1500);
    let slow = {
        let _permit = permit;
        transcribe_record(&context, &*fetcher, url, limits, &helper, deadline)
    };
    let freed = vt.claim_running().is_some();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(slow, Err(Failure::TimedOut), "a helper that takes the record too slowly is a timeout");
    assert!(freed, "the transcription slot is released");
}

#[tokio::test]
async fn a_store_that_cannot_be_written_still_gives_the_transcript() {
    let (root, context, journal) = runtime(
        "unwritable",
        json!({"conversations": ["group:777003"], "helper": "http://127.0.0.1:9000"}),
    );
    let db_path = root.join("data/inbound.db");
    journal
        .run(move |_| {
            let db = rusqlite::Connection::open(&db_path).unwrap();
            db.execute("DROP TABLE voice_transcript_cache", []).unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let url = "https://voice.fixture.test/unwritable";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"记下来"}"#)),
    )]));
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transport(transport);
    let cfg = context.load_config().unwrap();
    let heard = vt
        .for_message(&cfg, "group:777003", "group:777003|message:1", &record_message(url))
        .await;
    let failed = records(&context, "voice-transcript-store");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(heard, Some(label("记下来")), "a broken cache loses only the replay copy");
    assert_eq!(failed.len(), 1, "the store failure is on the record");
    assert_eq!(failed[0]["component"], "stt");
}

#[test]
fn transfer_leftovers_are_removed_before_a_download() {
    let (root, context, journal) = runtime("leftovers", Value::Null);
    drop(journal);
    std::fs::create_dir_all(root.join("data/voice/transfer")).unwrap();
    std::fs::write(root.join("data/voice/transfer/her-fetch-1-2-3.bin"), b"#!SILK_V3 left by a crash").unwrap();
    std::fs::write(root.join("data/voice/transfer/keep.txt"), b"other").unwrap();
    let folder = transfer_folder(&context).unwrap();
    let mut left: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(left, ["keep.txt"], "a crashed download's file is removed before the next one");
}

#[tokio::test]
async fn verbatim_voice_masks_retired_credentials_before_the_helper_limit_and_cache() {
    let key = "private:10001";
    let (root, context, journal) = runtime(
        "history-clip",
        json!({"conversations": [key], "helper": "http://127.0.0.1:9000"}),
    );
    let retired = "retired-material";
    for secret in [retired, "different-material"] {
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_KEY.key,
            &json!(secret),
            "fixture",
            "console",
        )
        .unwrap();
    }
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/mask";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let answer = format!("{} {retired}", "甲".repeat(MAX_TRANSCRIPT_CHARS - 8));
    let engine = FakeTranscriber::answering(&answer);
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transcriber(Arc::clone(&engine) as Arc<dyn Transcriber>);
    let message = record_message(url);
    let event = "private:10001|message:7";
    let first = vt.for_message(&cfg, key, event, &message).await.unwrap();
    let replay = vt.for_message(&cfg, key, event, &message).await.unwrap();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(engine.calls(), 1);
    assert_eq!(first, replay);
    assert!(
        first.contains('甲') && !first.contains("retired"),
        "credential clipped before masking"
    );
}

#[tokio::test]
async fn an_opted_in_voice_reaches_the_model_as_its_transcript_and_a_replay_asks_the_helper_once() {
    let (root, context, journal) = runtime(
        "replay",
        json!({"conversations": ["private:10001"], "helper": "http://127.0.0.1:9000"}),
    );
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/replay";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(25));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"<|zh|><|NEUTRAL|><|Speech|>明天见"}"#)),
    )]));
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);
    let message = record_message(url);
    let first = vt.for_message(&cfg, "private:10001", "private:10001|message:7", &message).await;
    let again = vt.for_message(&cfg, "private:10001", "private:10001|message:7", &message).await;
    let other = vt.for_message(&cfg, "private:10002", "private:10002|message:8", &message).await;
    let requests = transport.connect_count();
    let leaked = files_holding(&root, b"#!SILK_V3");
    assert!(!root.join("data/voice/transcripts.json").exists());
    assert!(!root.join("data/locks/voice-transcripts.lock").exists());
    drop(vt);
    std::fs::remove_dir_all(&root).unwrap();
    assert_eq!(first, Some(label("明天见")));
    assert_eq!(again, first, "a replay reads the kept transcript from inbound.db");
    assert_eq!(other, None, "a conversation that did not opt in keeps the label");
    assert_eq!(requests, 1, "the helper was asked once");
    assert!(leaked.is_empty(), "no file under the runtime holds the record's bytes: {leaked:?}");
}

#[tokio::test]
async fn no_helper_keeps_the_label_and_tells_the_owner_once() {
    let (root, context, journal) = runtime("no-helper", json!({"conversations": ["group:777001"]}));
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/no-helper";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let notifier = FakeNotifier::new();
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let first = vt.for_message(&cfg, "group:777001", "group:777001|message:1", &record_message(url)).await;
    let second = vt.for_message(&cfg, "group:777001", "group:777001|message:2", &record_message(url)).await;
    let told = notifier.messages();
    let edges = records(&context, "voice-transcription-unavailable");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!((first, second), (None, None), "the messages keep [语音]");
    assert_eq!(told.len(), 1, "the owner is told once per outage: {told:?}");
    assert!(told[0].contains("尚未配置本地语音识别服务地址"), "{told:?}");
    assert_eq!(edges.len(), 1, "one unavailable record: {edges:?}");
}

#[tokio::test]
async fn a_silent_helper_times_out_pauses_for_a_minute_and_its_recovery_is_told() {
    let (root, context, journal) = runtime(
        "silent",
        json!({"conversations": ["group:777002"], "helper": "http://127.0.0.1:9000", "timeoutMs": 1000}),
    );
    let cfg = context.load_config().unwrap();
    let fetcher = FakeFetcher::new();
    for id in 1..=3 {
        fetcher.insert(&format!("https://voice.fixture.test/silent-{id}"), silk(5));
    }
    let notifier = FakeNotifier::new();
    let transport = Arc::new(MemoryTransport::new(vec![
        Step::Stream(ScriptedStreamConfig {
            write_plan: Vec::new(),
            read_plan: VecDeque::from([Err(std::io::ErrorKind::TimedOut)]),
            delay_per_read: Duration::ZERO,
            delay_per_write: Duration::ZERO,
        }),
        Step::Stream(ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"好了"}"#))),
    ]));
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let message = |id: u32| record_message(&format!("https://voice.fixture.test/silent-{id}"));
    let first = vt.for_message(&cfg, "group:777002", "group:777002|message:1", &message(1)).await;
    let second = vt.for_message(&cfg, "group:777002", "group:777002|message:2", &message(2)).await;
    let asked_during_cooldown = transport.connect_count();
    vt.expire_cooldown();
    let third = vt.for_message(&cfg, "group:777002", "group:777002|message:3", &message(3)).await;
    let told = notifier.messages();
    let recovered = records(&context, "voice-transcription-recovered");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(first, None);
    assert_eq!(second, None, "the pause keeps the label");
    assert_eq!(asked_during_cooldown, 1, "the pause asked the helper nothing");
    assert_eq!(third, Some(label("好了")));
    assert_eq!(told.len(), 2, "one notice down, one up: {told:?}");
    assert!(told[0].contains("没有按时回复"), "{told:?}");
    assert_eq!(told[1], "语音转文字已恢复。");
    assert_eq!(recovered.len(), 1);
}

#[test]
fn the_helper_keeps_a_share_of_the_attempt_and_is_asked_only_with_time_left() {
    assert_eq!(helper_share(Duration::from_secs(8)), HELPER_RESERVE);
    assert_eq!(helper_share(HELPER_RESERVE * 2), HELPER_RESERVE, "half of six seconds is the whole reserve");
    assert_eq!(
        helper_share(HELPER_RESERVE * 2 - Duration::from_millis(1)),
        (HELPER_RESERVE * 2 - Duration::from_millis(1)) / 2,
        "less is half"
    );
    assert_eq!(
        helper_share(Duration::from_secs(1)),
        Duration::from_millis(500),
        "a short attempt still leaves the download half"
    );
    let now = Instant::now();
    assert!(helper_has_time(now + HELPER_FLOOR, now), "exactly the floor is enough");
    assert!(!helper_has_time(now + HELPER_FLOOR - Duration::from_millis(1), now), "a millisecond less is not");
    assert!(!helper_has_time(now, now) && !helper_has_time(now, now + Duration::from_secs(1)), "none left, or past");

    let (root, context, journal) = runtime("reserve", Value::Null);
    drop(journal);
    let url = "https://voice.fixture.test/reserve";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let fake = FakeTranscriber::answering("好");
    for (total, expected) in [
        (Duration::from_secs(8), Duration::from_secs(5)),
        (Duration::from_secs(1), Duration::from_millis(500)),
    ] {
        let got = transcribe_record(
            &context,
            &*fetcher,
            url,
            Limits { max_bytes: 1 << 20, max_seconds: 60 },
            &*fake,
            Instant::now() + total,
        );
        let budget = fetcher.budget_for(url).unwrap();
        assert_eq!(got, Ok("好".to_string()));
        assert!(
            budget <= expected && budget > expected - Duration::from_millis(500),
            "of {total:?} the download gets all but the helper's share ({expected:?}): {budget:?}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_download_that_uses_its_share_leaves_the_helper_time_and_one_that_overruns_is_no_outage() {
    let (root, context, journal) = runtime(
        "share",
        json!({"conversations": ["group:777006"], "helper": "http://127.0.0.1:9000", "timeoutMs": 1000}),
    );
    let cfg = context.load_config().unwrap();
    let (share, overrun) = ("https://voice.fixture.test/share", "https://voice.fixture.test/overrun");
    let fetcher = FakeFetcher::new();
    for url in [share, overrun] {
        fetcher.insert(url, silk(5));
    }
    fetcher.set_delay(share, Delay::Share);
    fetcher.set_delay(overrun, Delay::Fixed(Duration::from_millis(1100)));
    let notifier = FakeNotifier::new();
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"到了"}"#)),
    )]));
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let used = vt.for_message(&cfg, "group:777006", "group:777006|message:1", &record_message(share)).await;
    let asked_after_share = transport.connect_count();
    let overran = vt.for_message(&cfg, "group:777006", "group:777006|message:2", &record_message(overrun)).await;
    let asked = transport.connect_count();
    let told = notifier.messages();
    let (down, state_told, _) = vt.health_snapshot();
    let failed = records(&context, "voice-transcription");
    let outages = records(&context, "voice-transcription-unavailable");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(used, Some(label("到了")), "the helper still has its share after a download that took all of its own");
    assert_eq!(asked_after_share, 1);
    assert_eq!(overran, None, "the label stays");
    assert_eq!(asked, 1, "a healthy helper is not asked with no time left");
    assert!(told.is_empty(), "a slow download is no helper outage: {told:?}");
    assert_eq!((down, state_told), (false, false), "the helper is not marked down");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["reason"].as_str(), Some(Failure::Deadline.reason()));
    assert!(outages.is_empty());
}

#[test]
fn an_outage_notice_the_limiter_refused_is_tried_again_and_a_recovery_has_its_own_key() {
    let (root, context, journal) = runtime("notices", Value::Null);
    let cfg = json!({});
    let notifier = FakeNotifier::new();
    let vt = VoiceTranscriber::new(context, journal)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let down = Err(Failure::Unreachable);
    notifier.set_clock(0);
    vt.settle_outcome(&cfg, down);
    notifier.set_clock(30_000);
    vt.settle_outcome(&cfg, Ok(()));
    notifier.set_clock(40_000);
    vt.settle_outcome(&cfg, down);
    let after_refusal = notifier.messages().len();
    notifier.set_clock(70_000);
    vt.settle_outcome(&cfg, down);
    notifier.set_clock(80_000);
    vt.settle_outcome(&cfg, down);
    let told = notifier.messages();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(after_refusal, 2, "the second outage came within a minute of the first notice: refused");
    assert_eq!(told.len(), 3, "one outage notice each time it was admitted and nothing else: {told:?}");
    assert!(told[0].contains("连接不上") && told[2].contains("连接不上"), "{told:?}");
    assert_eq!(told[1], "语音转文字已恢复。", "the recovery is told although an outage was told a moment before");
}

#[test]
fn a_recovery_is_not_told_for_an_outage_the_owner_never_heard_of() {
    let (root, context, journal) = runtime("untold", Value::Null);
    let cfg = json!({});
    let notifier = FakeNotifier::new();
    let vt = VoiceTranscriber::new(context, journal)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    notifier.set_clock(0);
    assert!(vt.notify_with(&cfg, "earlier", DOWN_KEY), "the stand-in admits the first notice of a key");
    notifier.set_clock(10_000);
    vt.settle_outcome(&cfg, Err(Failure::Refused));
    notifier.set_clock(100_000);
    vt.settle_outcome(&cfg, Ok(()));
    let told = notifier.messages();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(told, ["earlier"], "the refused outage notice leaves nothing to recover from");
}

#[test]
fn the_pause_ends_exactly_at_its_deadline() {
    let now = Instant::now();
    assert!(cooling(Some(now + Duration::from_millis(1)), now), "a millisecond before the end it holds");
    assert!(!cooling(Some(now), now), "at exactly the deadline the pause has ended");
    assert!(!cooling(None, now));
}

#[tokio::test]
async fn a_second_voice_while_one_runs_keeps_the_label() {
    let (root, context, journal) = runtime(
        "busy",
        json!({"conversations": ["group:777004"], "helper": "http://127.0.0.1:9000"}),
    );
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/busy";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let transcriber = FakeTranscriber::answering("不会被问到");
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transcriber(Arc::clone(&transcriber) as Arc<dyn Transcriber>);
    let held = vt.claim_running().expect("the test holds the runtime's one transcription");
    let result = vt.for_message(&cfg, "group:777004", "group:777004|message:1", &record_message(url)).await;
    drop(held);
    let asked = transcriber.calls();
    let skipped = records(&context, "voice-transcription");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result, None, "the second voice keeps [语音]");
    assert_eq!(asked, 0);
    assert_eq!(skipped.len(), 1);
    assert_eq!(
        (skipped[0]["outcome"].as_str(), skipped[0]["reason"].as_str()),
        (Some("skipped"), Some(Failure::Busy.reason()))
    );
}

#[tokio::test]
async fn a_failed_download_keeps_the_label_and_is_no_helper_outage() {
    let (root, context, journal) = runtime(
        "download",
        json!({"conversations": ["group:777005"], "helper": "http://127.0.0.1:9000"}),
    );
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/no-fixture?rkey=secret-rkey-0451";
    let fetcher = FakeFetcher::new();
    let notifier = FakeNotifier::new();
    let transcriber = FakeTranscriber::answering("不会被问到");
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transcriber(transcriber)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let result = vt.for_message(&cfg, "group:777005", "group:777005|message:1", &record_message(url)).await;
    let failed = records(&context, "voice-transcription");
    let told = notifier.messages();
    let (_, _, cool_until) = vt.health_snapshot();
    let leaked = files_holding(&root, b"secret-rkey");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result, None);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["reason"].as_str(), Some(Failure::Download.reason()));
    assert!(told.is_empty(), "a download failure is not a helper outage: {told:?}");
    assert_eq!(cool_until, None, "and pauses nothing");
    assert!(leaked.is_empty(), "the record's address is never written: {leaked:?}");
}

#[tokio::test]
async fn settings_store_opt_in_and_loopback_helper_drive_for_message() {
    let (root, _context, initial_journal) = runtime("settings-opt-in", json!({}));
    drop(initial_journal);
    std::fs::write(
        root.join("config/config.json"),
        json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [777010, 777011], "private": []}
        })
        .to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let journal = SharedJournal::new(Journal::open(&context).unwrap());

    // Global helper + global enable + per-conversation opt-in/opt-out through the settings store.
    crate::settings::apply(
        &context,
        "voiceTranscription.helper",
        &json!("http://127.0.0.1:9000"),
        "administrator",
        "console",
    )
    .expect("voiceTranscription.helper must be registered");
    crate::settings::apply(
        &context,
        "voiceTranscription.enabled",
        &json!(true),
        "administrator",
        "console",
    )
    .expect("voiceTranscription.enabled must be registered");
    crate::settings::apply_conversation(
        &context,
        "group:777011",
        "conversation.voiceTranscription",
        &json!(false),
        "administrator",
        "console",
    )
    .expect("conversation.voiceTranscription must be registered");

    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/settings-opt-in";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"设置生效"}"#)),
    )]));
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);

    let inherited_on = vt
        .for_message(&cfg, "group:777010", "group:777010|message:1", &record_message(url))
        .await;
    let overridden_off = vt
        .for_message(&cfg, "group:777011", "group:777011|message:1", &record_message(url))
        .await;
    let requests = transport.connect_count();

    // Clearing helper via empty string canonicalizes to unset (null) identically to missing/null.
    let cleared = crate::settings::apply(
        &context,
        "voiceTranscription.helper",
        &json!(""),
        "administrator",
        "console",
    )
    .unwrap();
    let cleared_again = crate::settings::apply(
        &context,
        "voiceTranscription.helper",
        &Value::Null,
        "administrator",
        "console",
    )
    .unwrap();

    // Resetting conversation.voiceTranscription clears override so conversation inherits global again.
    crate::settings::reset_conversation(
        &context,
        "group:777011",
        "conversation.voiceTranscription",
        "administrator",
    )
    .unwrap();
    let inherited_after_reset = crate::settings::conversation_value(
        &context,
        "group:777011",
        "conversation.voiceTranscription",
    );

    drop(vt);
    std::fs::remove_dir_all(root).unwrap();

    assert_eq!(inherited_on, Some(label("设置生效")));
    assert_eq!(overridden_off, None);
    assert_eq!(requests, 1);
    assert_eq!(cleared.value, Value::Null);
    assert!(!cleared_again.changed);
    assert_eq!(inherited_after_reset, None);
}

#[test]
fn is_opted_in_precedence_and_legacy_canonicalization() {
    let (root, _context, journal) = runtime("opt-in-precedence", json!({}));
    drop(journal);
    std::fs::write(
        root.join("config/config.json"),
        json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [701, 702, 703], "private": []},
            "voiceTranscription": {"conversations": [" group:00703 "]}
        })
        .to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();

    // Global off: legacy canonicalized list opts in group:703 (even with leading zeros in key), others off.
    let cfg = context.load_config().unwrap();
    assert!(!is_opted_in(&context, &cfg, "group:701"));
    assert!(is_opted_in(&context, &cfg, "group:703"));
    assert!(is_opted_in(&context, &cfg, "group:00703"));
    assert!(!is_opted_in(&context, &cfg, "not-a-key"));

    // Explicit per-conversation true opts in even while global is off; explicit false blocks legacy list.
    crate::settings::apply_conversation(
        &context,
        "group:701",
        "conversation.voiceTranscription",
        &json!(true),
        "administrator",
        "console",
    )
    .unwrap();
    crate::settings::apply_conversation(
        &context,
        "group:703",
        "conversation.voiceTranscription",
        &json!(false),
        "administrator",
        "console",
    )
    .unwrap();
    let cfg = context.load_config().unwrap();
    assert!(is_opted_in(&context, &cfg, "group:701"));
    assert!(is_opted_in(&context, &cfg, "group:0701"));
    assert!(!is_opted_in(&context, &cfg, "group:703"));
    assert!(!is_opted_in(&context, &cfg, "group:702"));

    // Global enabled turns on conversations without explicit false.
    crate::settings::apply(
        &context,
        "voiceTranscription.enabled",
        &json!(true),
        "administrator",
        "console",
    )
    .unwrap();
    let cfg = context.load_config().unwrap();
    assert!(is_opted_in(&context, &cfg, "group:702"));
    assert!(!is_opted_in(&context, &cfg, "group:703"));

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn preflight_distinguishes_not_applicable_cached_and_pending() {
    let (root, context, journal) = runtime(
        "preflight",
        json!({"conversations": ["group:701"], "timeoutMs": 3200}),
    );
    let vt = VoiceTranscriber::new(context.clone(), journal.clone());
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/preflight";
    let msg = record_message(url);

    // Non-opted-in conversation -> NotApplicable.
    assert_eq!(
        vt.preflight(&cfg, "group:702", "group:702|message:1", &msg).await,
        Preflight::NotApplicable
    );
    // Opted-in but non-record message -> NotApplicable.
    assert_eq!(
        vt.preflight(
            &cfg,
            "group:701",
            "group:701|message:1",
            &json!([{"type": "text", "data": {"text": "hi"}}]),
        )
        .await,
        Preflight::NotApplicable
    );
    // Opted-in, eligible record, uncached -> Pending.
    assert_eq!(
        vt.preflight(&cfg, "group:701", "group:701|message:2", &msg).await,
        Preflight::Pending
    );
    // Cached transcript in inbound.db -> Cached(label) without hitting helper.
    journal
        .cache_voice_transcript(
            "group:701|message:2".to_string(),
            "缓存好了".to_string(),
            crate::parity_clock::now_ms(),
        )
        .await
        .unwrap();
    assert_eq!(
        vt.preflight(&cfg, "group:701", "group:701|message:2", &msg).await,
        Preflight::Cached(label("缓存好了"))
    );

    drop(vt);
    drop(journal);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn dependencies_json_voice_helper_fallback_drives_for_message() {
    let (root, _context, initial_journal) = runtime("dep-voice-fallback", json!({}));
    drop(initial_journal);
    std::fs::write(
        root.join("config/config.json"),
        json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [777020], "private": []}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("dependencies.json"),
        json!({
            "model": "http://127.0.0.1:1",
            "onebot": "http://127.0.0.1:1",
            "voice": "http://127.0.0.1:19088"
        })
        .to_string(),
    )
    .unwrap();
    let context = RuntimeContext::from_root(&root).unwrap();
    let journal = SharedJournal::new(Journal::open(&context).unwrap());
    crate::settings::apply_conversation(
        &context,
        "group:777020",
        "conversation.voiceTranscription",
        &json!(true),
        "administrator",
        "console",
    )
    .unwrap();
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/dep-voice-fallback";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(5));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"依赖回退"}"#)),
    )]));
    let vt = VoiceTranscriber::new(context, journal)
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);

    let got = vt
        .for_message(&cfg, "group:777020", "group:777020|message:1", &record_message(url))
        .await;
    let requests = transport.connect_count();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();

    assert_eq!(got, Some(label("依赖回退")));
    assert_eq!(requests, 1);
}

#[tokio::test]
async fn voice_transcriber_settled_handles_hide_grace_and_hold_margin_and_settle_cleanly() {
    let (root, context, journal) = runtime(
        "settled-handles",
        json!({"conversations": ["group:777030", "group:777031"], "timeoutMs": 1000}),
    );
    let cfg = context.load_config().unwrap();
    let url_ok = "https://voice.fixture.test/settled-ok";
    let url_overrun = "https://voice.fixture.test/settled-overrun";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url_ok, silk(5));
    fetcher.insert(url_overrun, silk(5));
    fetcher.set_delay(url_overrun, Delay::Fixed(Duration::from_millis(1700)));
    let transcriber = FakeTranscriber::answering("后台完成");
    let mut vt = VoiceTranscriber::new(context.clone(), journal.clone())
        .with_fetcher(Arc::clone(&fetcher) as Arc<dyn AudioFetcher>)
        .with_transcriber(Arc::clone(&transcriber) as Arc<dyn Transcriber>);

    // 1. Submit an ordinary job, observe notification, and drain settled result.
    let before = Instant::now();
    let id_ok = vt.submit(
        &cfg,
        "group:777030",
        "group:777030|message:1",
        &record_message(url_ok),
        "tok-1",
    );
    let deadline = vt.pending_deadline(id_ok).expect("pending handle tracks deadline");
    assert!(
        deadline >= before + Duration::from_millis(1000) + GRACE + HOLD_MARGIN,
        "background handle deadline must include GRACE and HOLD_MARGIN internally"
    );
    assert!(vt.has_pending());
    while vt.has_pending() {
        vt.notified().await;
        let settled = vt.drain_settled();
        if !settled.is_empty() {
            assert_eq!(
                settled,
                vec![SettledJob {
                    id: id_ok,
                    key: "group:777030".to_string(),
                    token: "tok-1".to_string(),
                    label: Some(label("后台完成")),
                }]
            );
        }
    }
    assert_eq!(
        journal.cached_voice_transcript("group:777030|message:1".to_string(), crate::parity_clock::now_ms()).await.unwrap().as_deref(),
        Some("后台完成")
    );

    // 2. Overrunning fetcher settles internal timeout (Component::Stt + cooldown) before HOLD_MARGIN.
    let id_over = vt.submit(
        &cfg,
        "group:777031",
        "group:777031|message:2",
        &record_message(url_overrun),
        "tok-2",
    );
    while vt.has_pending() {
        vt.notified().await;
        let settled = vt.drain_settled();
        if !settled.is_empty() {
            assert_eq!(
                settled,
                vec![SettledJob {
                    id: id_over,
                    key: "group:777031".to_string(),
                    token: "tok-2".to_string(),
                    label: None,
                }]
            );
        }
    }
    let deadline_records = records(&context, "voice-transcription");
    assert!(
        deadline_records
            .iter()
            .any(|r| r["reason"] == Failure::Deadline.reason()),
        "overrunning background job must settle Component::Stt deadline before hold abort"
    );
    assert!(vt.health_snapshot().2.is_some(), "cooldown must be active after deadline overrun");

    // 3. Explicit expiration past handle deadline aborts the task and yields None; cancel_conversation clears only target key.
    vt.expire_cooldown();
    struct SlowWaitTranscriber {
        stop: Arc<AtomicBool>,
        exited: Arc<tokio::sync::Notify>,
    }
    impl Transcriber for SlowWaitTranscriber {
        fn transcribe(&self, _audio: &[u8], _deadline: Instant) -> Result<String, Failure> {
            while !self.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok("late".to_string())
        }
    }
    impl Drop for SlowWaitTranscriber {
        fn drop(&mut self) {
            self.exited.notify_one();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let exited = Arc::new(tokio::sync::Notify::new());
    let mut vt_abort = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(Arc::clone(&fetcher) as Arc<dyn AudioFetcher>)
        .with_transcriber(Arc::new(SlowWaitTranscriber {
            stop: Arc::clone(&stop),
            exited: Arc::clone(&exited),
        }));
    let id_a = vt_abort.submit(&cfg, "group:777030", "group:777030|message:3", &record_message(url_ok), "tok-a");
    let deadline_a = vt_abort.pending_deadline(id_a).unwrap();
    let expired = vt_abort.drain_settled_at(deadline_a);
    assert_eq!(
        expired,
        vec![SettledJob {
            id: id_a,
            key: "group:777030".to_string(),
            token: "tok-a".to_string(),
            label: None,
        }]
    );
    assert!(!vt_abort.has_pending());
    stop.store(true, Ordering::Relaxed);
    drop(vt_abort);
    drop(vt);
    tokio::time::timeout(Duration::from_secs(5), exited.notified())
        .await
        .expect("SlowWaitTranscriber must exit promptly");

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn for_message_bounds_cache_write_within_timeout_plus_grace_and_returns_transcript() {
    let voice_cfg = json!({
        "enabled": true,
        "timeoutMs": 1000
    });
    let (root, context, journal) = runtime("bounded-cache-write", voice_cfg);
    let journal_cleanup = journal.clone();
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/bounded-cache";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(4));

    let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let journal_for_blocker = journal.clone();
    let blocker_handle = Arc::new(Mutex::new(None::<tokio::task::JoinHandle<()>>));
    let blocker_handle_bg = Arc::clone(&blocker_handle);

    struct LockJournalOnTranscribe {
        journal: SharedJournal,
        lock_acquired_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        lock_acquired_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        handle_slot: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    }
    impl Transcriber for LockJournalOnTranscribe {
        fn transcribe(&self, _audio: &[u8], _deadline: Instant) -> Result<String, Failure> {
            let tx = self.lock_acquired_tx.lock().unwrap().take().unwrap();
            let rx = self.lock_acquired_rx.lock().unwrap().take().unwrap();
            let release = self.release_rx.lock().unwrap().take().unwrap();
            let journal = self.journal.clone();
            let jh = tokio::runtime::Handle::current().spawn(async move {
                let _ = journal
                    .run(move |_| {
                        let _ = tx.send(());
                        let _ = release.recv();
                        Ok(())
                    })
                    .await;
            });
            *self.handle_slot.lock().unwrap() = Some(jh);
            // Synchronize on observable mutex acquisition before returning the transcript.
            rx.recv().unwrap();
            Ok("你好世界".to_string())
        }
    }

    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(Arc::clone(&fetcher) as Arc<dyn AudioFetcher>)
        .with_transcriber(Arc::new(LockJournalOnTranscribe {
            journal: journal_for_blocker,
            lock_acquired_tx: Mutex::new(Some(lock_acquired_tx)),
            lock_acquired_rx: Mutex::new(Some(lock_acquired_rx)),
            release_rx: Mutex::new(Some(release_rx)),
            handle_slot: blocker_handle_bg,
        }));

    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        vt.for_message(&cfg, "group:777040", "group:777040|message:9", &record_message(url)),
    )
    .await;
    let elapsed = started.elapsed();

    // Always unblock the journal mutex holder cleanly before asserting/cleaning up.
    let _ = release_tx.send(());
    let blocker_join = blocker_handle.lock().unwrap().take();
    if let Some(jh) = blocker_join {
        let _ = jh.await;
    }

    let answer = result.expect("for_message must bound cache_voice_transcript within timeout + GRACE");
    assert_eq!(
        answer.as_deref(),
        Some("[语音转文字] 你好世界"),
        "cache write timeout must still return the transcript"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "cache write should settle near timeoutMs + GRACE (~1.5s), took {:?}",
        elapsed
    );
    let store_logs = records(&context, "voice-transcript-store");
    assert!(
        !store_logs.is_empty(),
        "cache write timeout must record voice-transcript-store recovery log"
    );

    drop(vt);
    // Drain any timed-out cache_voice_transcript spawn_blocking task so inbound.db closes before cleanup on Windows.
    let closed = journal_cleanup
        .run(|j| Ok(j.drop_notify()))
        .await
        .unwrap();
    drop(journal_cleanup);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .expect("Journal background task must drop its handle before directory removal");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn t260_concurrent_ok_and_empty_settle_overlapping_outage_notice_never_drop_recovery_notice() {
    type DownHook = Box<dyn FnOnce() + Send>;
    struct HookedNotifier {
        admit_down: bool,
        told: Mutex<Vec<(String, String)>>,
        on_down: Mutex<Option<DownHook>>,
    }
    impl OutageNotifier for HookedNotifier {
        fn notify(&self, _context: &RuntimeContext, _cfg: &Value, text: &str, key: &str) -> bool {
            let admitted = if key == DOWN_KEY { self.admit_down } else { true };
            if admitted {
                self.told.lock().unwrap().push((key.to_string(), text.to_string()));
            }
            if key == DOWN_KEY {
                if let Some(hook) = self.on_down.lock().unwrap().take() {
                    std::thread::spawn(hook).join().unwrap();
                }
            }
            admitted
        }
    }

    for (label_suffix, overlap_outcome) in [("ok", Ok(())), ("empty", Err(Failure::Empty))] {
        let (root, context, journal) = runtime(&format!("t260-overlap-{label_suffix}"), Value::Null);
        let cfg = json!({});
        let notifier = Arc::new(HookedNotifier {
            admit_down: true,
            told: Mutex::new(Vec::new()),
            on_down: Mutex::new(None),
        });
        let vt = Arc::new(
            VoiceTranscriber::new(context.clone(), journal)
                .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>),
        );
        let vt_overlap = Arc::clone(&vt);
        let cfg_overlap = cfg.clone();
        *notifier.on_down.lock().unwrap() = Some(Box::new(move || {
            vt_overlap.settle_outcome(&cfg_overlap, overlap_outcome);
        }));

        vt.settle_outcome(&cfg, Err(Failure::Unreachable));
        let told = notifier.told.lock().unwrap().clone();
        let recovered = records(&context, "voice-transcription-recovered");
        drop(vt);
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(
            told.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec![DOWN_KEY, UP_KEY],
            "overlapping {label_suffix} settle during outage notice must still send recovery notice: {told:?}"
        );
        assert_eq!(recovered.len(), 1);
    }

    // When the outage notice was refused (rate-limited), an overlapping Ok must NOT send recovery.
    let (root, context, journal) = runtime("t260-overlap-refused", Value::Null);
    let cfg = json!({});
    let notifier = Arc::new(HookedNotifier {
        admit_down: false,
        told: Mutex::new(Vec::new()),
        on_down: Mutex::new(None),
    });
    let vt = Arc::new(
        VoiceTranscriber::new(context.clone(), journal)
            .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>),
    );
    let vt_overlap = Arc::clone(&vt);
    let cfg_overlap = cfg.clone();
    *notifier.on_down.lock().unwrap() = Some(Box::new(move || {
        vt_overlap.settle_outcome(&cfg_overlap, Ok(()));
    }));
    vt.settle_outcome(&cfg, Err(Failure::Unreachable));
    let told = notifier.told.lock().unwrap().clone();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert!(told.is_empty(), "refused outage notice must not trigger recovery: {told:?}");

    // NotConfigured in for_message must honor cooldown on immediate subsequent messages.
    let (root, context, journal) = runtime("t260-not-configured-cool", json!({"conversations": ["group:777099"]}));
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/t260-not-configured";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(4));
    let notifier = FakeNotifier::new();
    let vt = VoiceTranscriber::new(context.clone(), journal)
        .with_fetcher(fetcher)
        .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>);
    let first = vt.for_message(&cfg, "group:777099", "group:777099|message:1", &record_message(url)).await;
    let second = vt.for_message(&cfg, "group:777099", "group:777099|message:2", &record_message(url)).await;
    let stt_records = records(&context, "voice-transcription");
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!((first, second), (None, None));
    assert_eq!(stt_records.len(), 2);
    assert_eq!(stt_records[0]["outcome"], "failed");
    assert_eq!(stt_records[1]["outcome"], "skipped");
    assert_eq!(stt_records[1]["reason"], Failure::Cooling.reason());

    // Async `for_message` failure overlapping an `Ok` settlement during `notify(DOWN_KEY)` still emits recovery.
    let (root, context, journal) = runtime(
        "t260-for-message-overlap",
        json!({"conversations": ["group:777098"], "helper": "http://127.0.0.1:9000"}),
    );
    let cfg = context.load_config().unwrap();
    let url = "https://voice.fixture.test/t260-for-message-overlap";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(4));
    let notifier = Arc::new(HookedNotifier {
        admit_down: true,
        told: Mutex::new(Vec::new()),
        on_down: Mutex::new(None),
    });
    let vt = Arc::new(
        VoiceTranscriber::new(context.clone(), journal)
            .with_fetcher(fetcher)
            .with_transcriber(Arc::new(FakeTranscriber {
                answer: Mutex::new(Err(Failure::Unreachable)),
                calls: AtomicUsize::new(0),
            }))
            .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>),
    );
    let vt_overlap = Arc::clone(&vt);
    let cfg_overlap = cfg.clone();
    *notifier.on_down.lock().unwrap() = Some(Box::new(move || {
        vt_overlap.settle_outcome(&cfg_overlap, Ok(()));
    }));
    let got = vt
        .for_message(&cfg, "group:777098", "group:777098|message:1", &record_message(url))
        .await;
    let told = notifier.told.lock().unwrap().clone();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(got, None);
    assert_eq!(
        told.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        vec![DOWN_KEY, UP_KEY],
        "for_message overlapping Ok settle must not drop recovery notice: {told:?}"
    );
}

#[test]
fn stale_episode_down_notify_does_not_mark_next_episode_told() {
    use std::sync::atomic::AtomicBool;
    type Hook = Box<dyn FnOnce() + Send>;
    struct TwoEpisodeNotifier {
        admit_down: AtomicBool,
        told: Mutex<Vec<String>>,
        on_first_down: Mutex<Option<Hook>>,
    }
    impl OutageNotifier for TwoEpisodeNotifier {
        fn notify(&self, _context: &RuntimeContext, _cfg: &Value, _text: &str, key: &str) -> bool {
            let admitted = if key == DOWN_KEY {
                self.admit_down.load(Ordering::SeqCst)
            } else {
                true
            };
            if admitted {
                self.told.lock().unwrap().push(key.to_string());
            }
            if key == DOWN_KEY {
                let hook = self.on_first_down.lock().unwrap().take();
                if let Some(hook) = hook {
                    std::thread::spawn(hook).join().unwrap();
                }
            }
            admitted
        }
    }

    let (root, context, journal) = runtime("t260-stale-episode-down", Value::Null);
    let cfg = json!({});
    let notifier = Arc::new(TwoEpisodeNotifier {
        admit_down: AtomicBool::new(true),
        told: Mutex::new(Vec::new()),
        on_first_down: Mutex::new(None),
    });
    let vt = Arc::new(
        VoiceTranscriber::new(context.clone(), journal)
            .with_notifier(Arc::clone(&notifier) as Arc<dyn OutageNotifier>),
    );
    let vt_hook = Arc::clone(&vt);
    let cfg_hook = cfg.clone();
    let notifier_hook = Arc::clone(&notifier);
    *notifier.on_first_down.lock().unwrap() = Some(Box::new(move || {
        // Episode 1 recovers before its DOWN_KEY finishes, then Episode 2 starts while DOWN_KEY is rate-limited.
        vt_hook.settle_outcome(&cfg_hook, Ok(()));
        notifier_hook.admit_down.store(false, Ordering::SeqCst);
        vt_hook.settle_outcome(&cfg_hook, Err(Failure::Unreachable));
    }));

    vt.settle_outcome(&cfg, Err(Failure::Unreachable));
    let (down, told_flag, _) = vt.health_snapshot();
    assert!(down, "Episode 2 must remain down");
    assert!(
        !told_flag,
        "stale Episode 1 DOWN_KEY return must not mark Episode 2 as told"
    );
    assert_eq!(
        notifier.told.lock().unwrap().as_slice(),
        [DOWN_KEY],
        "must not emit UP_KEY while Episode 2 is actively down"
    );

    // Once Episode 2's DOWN_KEY retry is admitted, recovery must emit UP_KEY.
    notifier.admit_down.store(true, Ordering::SeqCst);
    vt.settle_outcome(&cfg, Err(Failure::Unreachable));
    assert!(vt.health_snapshot().1);
    vt.settle_outcome(&cfg, Ok(()));
    let told = notifier.told.lock().unwrap().clone();
    drop(vt);
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(told, vec![DOWN_KEY, DOWN_KEY, UP_KEY]);
}

#[tokio::test]
async fn m6_voice_emotion_metadata_formats_live_across_cache_hits_and_replays() {
    let (root, context, journal) = runtime(
        "m6-voice-emotion-live",
        json!({
            "enabled": true,
            "emotionEnabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 5000
        }),
    );

    // Setting is registered, defaults to true, and is live/non-chat.
    let setting = crate::settings::find(crate::settings::VOICE_STT_EMOTION_ENABLED.key)
        .expect("voiceTranscription.emotionEnabled must be registered");
    assert_eq!(setting.group, "voice");
    assert_eq!(setting.applies, "live");
    assert!(!setting.chat);
    assert_eq!(setting.default_value(), json!(true));

    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"今天超开心","emotion":"HAPPY","events":["Laughter","INJECTED_EVENT"]}"#,
        )),
    )]));
    let msg = record_message("https://example.com/v-emo.silk");
    let event_key = "group:777040|message:emo-1";
    journal
        .record_received(
            event_key.to_string(),
            "group:777040".to_string(),
            json!({
                "post_type": "message",
                "message_type": "group",
                "group_id": 777040,
                "user_id": 5001,
                "self_id": 9001,
                "message_id": "emo-1",
                "message": [{"type": "record", "data": {"url": "https://example.com/v-emo.silk"}}]
            })
            .to_string(),
            crate::parity_clock::now_ms(),
        )
        .await
        .unwrap();

    let fetcher = FakeFetcher::new();
    fetcher.insert("https://example.com/v-emo.silk", silk(2));
    let vt = VoiceTranscriber::new(context.clone(), journal.clone())
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);

    let cfg_on = context.load_config().unwrap();
    let first = vt
        .for_message(&cfg_on, "group:777040", event_key, &msg)
        .await
        .expect("first transcription succeeds");
    assert_eq!(first, "[语音转文字（语气：开心，含笑声）] 今天超开心");
    assert_eq!(transport.written_bytes().len(), 1);

    // Plain transcript + allowlisted cues persisted separately in inbound.db (no baked prefix, no INJECTED_EVENT).
    let rec = journal
        .run(|j| j.voice_transcript_record("group:777040|message:emo-1"))
        .await
        .unwrap();
    assert_eq!(
        rec.as_ref().map(|r| r.transcript.as_str()),
        Some("今天超开心")
    );

    // Toggle voiceTranscription.emotionEnabled -> false via settings API: cache hit immediately drops cues!
    let (status, body) = crate::console::admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "voiceTranscription.emotionEnabled", "value": false})),
    );
    assert_eq!(status, 200, "{body}");
    let cfg_off = context.load_config().unwrap();
    let cache_off = vt
        .for_message(&cfg_off, "group:777040", event_key, &msg)
        .await
        .expect("cache hit must succeed");
    assert_eq!(cache_off, "[语音转文字] 今天超开心");
    assert_eq!(transport.written_bytes().len(), 1, "cache hit makes 0 HTTP calls");

    // Toggle back to true and evict voice_transcript_cache: replay from inbound_events restores cues!
    let (status, _) = crate::console::admin_request(
        &context,
        "POST",
        "/api/settings/set",
        Some(&json!({"setting": "voiceTranscription.emotionEnabled", "value": true})),
    );
    assert_eq!(status, 200);
    let cfg_on_again = context.load_config().unwrap();
    let detailed = vt
        .for_message_detailed(&cfg_on_again, "group:777040", event_key, &msg)
        .await
        .unwrap();
    journal
        .run(move |j| {
            j.set_voice_transcript_record(
                event_key,
                &detailed.text,
                detailed.cues.emotion.as_deref(),
                &detailed.cues.events,
            )
        })
        .await
        .unwrap();
    // Evict cache directly so next lookup replays from inbound_events.
    {
        let db = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
        db.execute("DELETE FROM voice_transcript_cache", []).unwrap();
    }
    let replay_on = vt
        .for_message(&cfg_on_again, "group:777040", event_key, &msg)
        .await
        .unwrap();
    assert_eq!(replay_on, "[语音转文字（语气：开心，含笑声）] 今天超开心");
    let replay_off = vt
        .for_message(&cfg_off, "group:777040", event_key, &msg)
        .await
        .unwrap();
    assert_eq!(replay_off, "[语音转文字] 今天超开心");
    assert_eq!(transport.written_bytes().len(), 1, "replay makes 0 HTTP calls");

    // Truncated stored preview fields (`text`/`plain` cut at 200 UTF-16 units) also follow live emotionEnabled.
    let long_transcript = "今天真开心呀".repeat(60);
    let record = TranscriptRecord {
        text: long_transcript.clone(),
        cues: TranscriptCues {
            emotion: Some("HAPPY".into()),
            events: vec!["Laughter".into()],
        },
    };
    let initial = format_transcript(&cfg_on_again, &record);
    let (stored_text, stored_plain, stored_tail) = crate::inbound_text::stored_texts(&initial, &initial);
    let truncated_msg = json!({
        "text": stored_text,
        "plain": stored_plain,
        "tail": stored_tail,
        "fullText": initial,
        "textTruncated": true,
        "voiceTranscript": transcript_record_to_json(&record),
    });
    let rendered_off = render_message_with_cfg(&cfg_off, &truncated_msg);
    assert!(
        rendered_off["text"].as_str().unwrap().starts_with("[语音转文字] 今天真开心呀"),
        "truncated text must drop cue hint when emotionEnabled=false: {rendered_off}"
    );
    assert!(
        rendered_off["plain"].as_str().unwrap().starts_with("[语音转文字] 今天真开心呀"),
        "truncated plain must drop cue hint when emotionEnabled=false: {rendered_off}"
    );
    assert!(
        rendered_off["fullText"].as_str().unwrap().starts_with("[语音转文字] 今天真开心呀"),
        "fullText must drop cue hint when emotionEnabled=false: {rendered_off}"
    );
    assert_eq!(
        render_message_text(&cfg_off, &truncated_msg),
        format!("[语音转文字] {long_transcript}")
    );
    let rendered_back_on = render_message_with_cfg(&cfg_on_again, rendered_off.as_ref());
    assert!(
        rendered_back_on["text"]
            .as_str()
            .unwrap()
            .starts_with("[语音转文字（语气：开心，含笑声）] 今天真开心呀"),
        "truncated text must restore cue hint when emotionEnabled=true: {rendered_back_on}"
    );

    // Truncated preview cut right in the middle of the hint (`（语气：开…`) also drops hints when emotionEnabled=false.
    let prefixed_record = TranscriptRecord {
        text: "你好世界再说长一点点".to_string(),
        cues: TranscriptCues {
            emotion: Some("HAPPY".into()),
            events: vec!["Laughter".into()],
        },
    };
    let quoted_prefix = format!(
        "[回复 小明: {}] {}",
        "a".repeat(180),
        format_transcript(&cfg_on_again, &prefixed_record)
    );
    let (mid_cut_text, _, _) = crate::inbound_text::stored_texts(&quoted_prefix, &quoted_prefix);
    assert!(
        mid_cut_text.contains("[语音转文字（") && !mid_cut_text.contains("）] "),
        "fixture preview should cut mid-hint: {mid_cut_text}"
    );
    let mid_cut_msg = json!({
        "text": mid_cut_text,
        "plain": mid_cut_text,
        "fullText": quoted_prefix,
        "textTruncated": true,
        "voiceTranscript": transcript_record_to_json(&prefixed_record),
    });
    let mid_off = render_message_with_cfg(&cfg_off, &mid_cut_msg);
    let mid_off_text = mid_off["text"].as_str().unwrap();
    assert!(
        mid_off_text.contains("[语音转文字]") && !mid_off_text.contains("语气："),
        "mid-hint truncated preview must drop cue hint when emotionEnabled=false: {mid_off_text}"
    );
    let mid_off_plain = mid_off["plain"].as_str().unwrap();
    assert!(
        mid_off_plain.contains("[语音转文字]") && !mid_off_plain.contains("语气："),
        "mid-hint truncated plain without fullText anchor must drop cue hint when emotionEnabled=false: {mid_off_plain}"
    );

    // Truncated preview cut right at the closing `）]` (immediately before separator space) also drops hints.
    let close_boundary = format!(
        "[回复 小明: {}] {}",
        "a".repeat(172),
        format_transcript(&cfg_on_again, &prefixed_record)
    );
    let (close_cut_text, _, _) =
        crate::inbound_text::stored_texts(&close_boundary, &close_boundary);
    assert!(
        close_cut_text.ends_with("）]"),
        "fixture preview should cut immediately at closing bracket before space: {close_cut_text}"
    );
    let close_cut_msg = json!({
        "text": close_cut_text,
        "plain": close_cut_text,
        "textTruncated": true,
        "voiceTranscript": transcript_record_to_json(&prefixed_record),
    });
    let close_off = render_message_with_cfg(&cfg_off, &close_cut_msg);
    let close_off_text = close_off["text"].as_str().unwrap();
    let close_off_plain = close_off["plain"].as_str().unwrap();
    assert!(
        close_off_text.contains("[语音转文字]") && !close_off_text.contains("语气："),
        "closing-bracket truncated text must drop cue hint when emotionEnabled=false: {close_off_text}"
    );
    assert!(
        close_off_plain.contains("[语音转文字]") && !close_off_plain.contains("语气："),
        "closing-bracket truncated plain must drop cue hint when emotionEnabled=false: {close_off_plain}"
    );

    drop(vt);
    let closed = journal
        .run(|j| Ok(j.drop_notify()))
        .await
        .unwrap();
    drop(journal);
    tokio::time::timeout(std::time::Duration::from_secs(5), closed.notified())
        .await
        .expect("Journal background task must drop its handle before directory removal");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn voice_stt_cache_miss_retries_outside_lock_allowing_ingress_and_persists_cache_and_event() {
    let (root, context, journal) = runtime(
        "stt-miss-retry-ingress",
        json!({
            "enabled": true,
            "emotionEnabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 3000
        }),
    );
    let event_key = "group:777050|message:miss-1";
    journal
        .record_received(
            event_key.to_string(),
            "group:777050".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777050,"message_id":"miss-1"}"#.to_string(),
            100,
        )
        .await
        .unwrap();

    let url = "https://voice.fixture.test/miss-retry";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(3));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"重试后落盘","emotion":"HAPPY","events":["Laughter"]}"#,
        )),
    )]));
    let vt = Arc::new(
        VoiceTranscriber::new(context.clone(), journal.clone())
            .with_fetcher(fetcher)
            .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>),
    );
    let cfg = context.load_config().unwrap();

    // Hold an external SQLite write transaction so the miss store hits SQLITE_BUSY.
    let ext_conn = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
    ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let vt_task = {
        let vt = Arc::clone(&vt);
        let cfg = cfg.clone();
        tokio::spawn(async move {
            vt.for_message(&cfg, "group:777050", event_key, &record_message(url))
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(3), journal.wait_busy_retries(1))
        .await
        .expect("miss store must observe first SQLITE_BUSY retry");

    // Ingress read must acquire SharedJournal between retry attempts while external writer holds SQLite lock.
    let mid_replay = tokio::time::timeout(Duration::from_millis(600), journal.replayable_with_seq())
        .await
        .expect("replayable_with_seq must acquire SharedJournal lock between voice cache retries")
        .expect("replayable_with_seq succeeds under WAL while external writer is active");
    assert_eq!(mid_replay.len(), 1);

    ext_conn.execute_batch("COMMIT;").unwrap();
    drop(ext_conn);

    let got = tokio::time::timeout(Duration::from_secs(4), vt_task)
        .await
        .expect("for_message completes within deadline")
        .unwrap();
    assert_eq!(got.as_deref(), Some("[语音转文字（语气：开心，含笑声）] 重试后落盘"));
    assert!(records(&context, "voice-transcript-store").is_empty());

    let cached = journal
        .cached_voice_transcript_record_with_budget(
            event_key.to_string(),
            crate::parity_clock::now_ms(),
            Duration::from_secs(1),
        )
        .await
        .unwrap()
        .expect("cache row must persist after SQLITE_BUSY clears");
    assert_eq!(cached.transcript, "重试后落盘");
    assert_eq!(cached.emotion.as_deref(), Some("HAPPY"));
    assert_eq!(cached.events, vec!["Laughter"]);

    let event_rec = journal
        .voice_transcript_record_with_budget(event_key.to_string(), Duration::from_secs(1))
        .await
        .unwrap()
        .expect("inbound_events row must persist after SQLITE_BUSY clears");
    assert_eq!(event_rec.transcript, "重试后落盘");
    assert_eq!(event_rec.emotion.as_deref(), Some("HAPPY"));
    assert_eq!(event_rec.events, vec!["Laughter"]);

    drop(vt);
    let closed = journal.run(|j| Ok(j.drop_notify())).await.unwrap();
    journal.drain().await;
    drop(journal);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn voice_stt_cache_miss_persistent_busy_uses_one_total_deadline_and_allows_ingress() {
    let (root, context, journal) = runtime(
        "stt-miss-one-deadline",
        json!({
            "enabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 1000
        }),
    );
    let event_key = "group:777051|message:miss-budget";
    journal
        .record_received(
            event_key.to_string(),
            "group:777051".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777051,"message_id":"miss-budget"}"#.to_string(),
            100,
        )
        .await
        .unwrap();

    let url = "https://voice.fixture.test/miss-one-deadline";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(3));
    let transport = Arc::new(MemoryTransport::new(vec![Step::Stream(
        ScriptedStreamConfig::reply_bytes(ok_reply(r#"{"text":"超时仍返回"}"#)),
    )]));
    let vt = Arc::new(
        VoiceTranscriber::new(context.clone(), journal.clone())
            .with_fetcher(fetcher)
            .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>),
    );
    let cfg = context.load_config().unwrap();

    let ext_conn = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
    ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let started = Instant::now();
    let vt_task = {
        let vt = Arc::clone(&vt);
        let cfg = cfg.clone();
        tokio::spawn(async move {
            vt.for_message(&cfg, "group:777051", event_key, &record_message(url))
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(3), journal.wait_busy_retries(1))
        .await
        .expect("miss store must observe first SQLITE_BUSY retry");

    let mid_replay = tokio::time::timeout(Duration::from_millis(600), journal.replayable_with_seq())
        .await
        .expect("replayable_with_seq must run between retries during persistent SQLITE_BUSY")
        .unwrap();
    assert_eq!(mid_replay.len(), 1);

    let got = tokio::time::timeout(Duration::from_secs(4), vt_task)
        .await
        .expect("one total deadline must bound both cache and event writes within timeoutMs + GRACE")
        .unwrap();
    let elapsed = started.elapsed();

    ext_conn.execute_batch("COMMIT;").unwrap();
    drop(ext_conn);

    assert_eq!(got.as_deref(), Some("[语音转文字] 超时仍返回"));
    assert!(
        elapsed < Duration::from_millis(2500),
        "cache + event writes must share timeoutMs + GRACE (~1.5s) instead of two 5s budgets, elapsed={elapsed:?}"
    );
    let store_logs = records(&context, "voice-transcript-store");
    assert_eq!(store_logs.len(), 1, "must record one voice-transcript-store failure");
    assert_eq!(
        journal
            .cached_voice_transcript_record_with_budget(
                event_key.to_string(),
                crate::parity_clock::now_ms(),
                Duration::from_secs(1),
            )
            .await
            .unwrap(),
        None,
        "persistent busy timeout must not leave a partial cache write"
    );
    assert_eq!(
        journal
            .voice_transcript_record_with_budget(event_key.to_string(), Duration::from_secs(1))
            .await
            .unwrap(),
        None,
        "persistent busy timeout must not leave an event write"
    );

    drop(vt);
    let closed = journal.run(|j| Ok(j.drop_notify())).await.unwrap();
    journal.drain().await;
    drop(journal);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn voice_stt_cache_hit_preflight_retries_event_mirror_allowing_ingress() {
    let (root, context, journal) = runtime(
        "stt-hit-retry-ingress",
        json!({
            "enabled": true,
            "emotionEnabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 3000
        }),
    );
    let event_key = "group:777052|message:hit-1";
    journal
        .record_received(
            event_key.to_string(),
            "group:777052".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777052,"message_id":"hit-1"}"#.to_string(),
            100,
        )
        .await
        .unwrap();
    journal
        .cache_voice_transcript_record_with_budget(
            event_key.to_string(),
            crate::inbound::StoredVoiceTranscript {
                transcript: "缓存命中回写".to_string(),
                emotion: Some("SAD".to_string()),
                events: vec!["Cry".to_string()],
            },
            crate::parity_clock::now_ms(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();

    let vt = Arc::new(VoiceTranscriber::new(context.clone(), journal.clone()));
    let cfg = context.load_config().unwrap();
    let msg = record_message("https://voice.fixture.test/hit-retry");

    let ext_conn = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
    ext_conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

    let preflight_task = {
        let vt = Arc::clone(&vt);
        let cfg = cfg.clone();
        tokio::spawn(async move {
            vt.preflight_detailed(&cfg, "group:777052", event_key, &msg)
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(3), journal.wait_busy_retries(1))
        .await
        .expect("cache-hit mirror write must observe first SQLITE_BUSY retry");

    let mid_replay = tokio::time::timeout(Duration::from_millis(600), journal.replayable_with_seq())
        .await
        .expect("replayable_with_seq must acquire SharedJournal between cache-hit mirror retries")
        .unwrap();
    assert_eq!(mid_replay.len(), 1);

    ext_conn.execute_batch("COMMIT;").unwrap();
    drop(ext_conn);

    let preflight = tokio::time::timeout(Duration::from_secs(5), preflight_task)
        .await
        .expect("preflight_detailed completes within retry budget")
        .unwrap();
    assert_eq!(
        preflight,
        PreflightDetailed::Cached(TranscriptRecord {
            text: "缓存命中回写".to_string(),
            cues: TranscriptCues {
                emotion: Some("SAD".to_string()),
                events: vec!["Cry".to_string()],
            },
        })
    );
    assert!(records(&context, "voice-transcript-store").is_empty());

    let mirrored = journal
        .voice_transcript_record_with_budget(event_key.to_string(), Duration::from_secs(1))
        .await
        .unwrap()
        .expect("cache-hit mirror must populate inbound_events after SQLITE_BUSY clears");
    assert_eq!(mirrored.transcript, "缓存命中回写");
    assert_eq!(mirrored.emotion.as_deref(), Some("SAD"));
    assert_eq!(mirrored.events, vec!["Cry"]);

    drop(vt);
    let closed = journal.run(|j| Ok(j.drop_notify())).await.unwrap();
    journal.drain().await;
    drop(journal);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn voice_stt_partial_store_errors_are_reported_and_preserve_usable_transcript() {
    let (root, context, journal) = runtime(
        "stt-partial-errors",
        json!({
            "enabled": true,
            "emotionEnabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 2000
        }),
    );

    // 1. Cache-hit where mirroring to inbound_events fails: returns Cached AND logs voice-transcript-store (not swallowed).
    let hit_key = "group:777053|message:hit-err";
    journal
        .record_received(
            hit_key.to_string(),
            "group:777053".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777053,"message_id":"hit-err"}"#.to_string(),
            100,
        )
        .await
        .unwrap();
    journal
        .cache_voice_transcript_record_with_budget(
            hit_key.to_string(),
            crate::inbound::StoredVoiceTranscript {
                transcript: "命中但事件写入失败".to_string(),
                emotion: Some("HAPPY".to_string()),
                events: vec!["Laughter".to_string()],
            },
            crate::parity_clock::now_ms(),
            Duration::from_secs(1),
        )
        .await
        .unwrap();

    let db_path = root.join("data/inbound.db");
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER block_event_transcript_update
             BEFORE UPDATE OF transcript ON inbound_events
             BEGIN
               SELECT RAISE(ABORT, 'simulated inbound_events update failure');
             END;",
        )
        .unwrap();
    }

    let url = "https://voice.fixture.test/partial-err";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url, silk(3));
    let transport = Arc::new(MemoryTransport::new(vec![
        Step::Stream(ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"缺失触发仍缓存","emotion":"NEUTRAL","events":["Breath"]}"#,
        ))),
        Step::Stream(ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"缓存缺表仍写事件","emotion":"SURPRISED","events":["Applause"]}"#,
        ))),
    ]));
    let vt = VoiceTranscriber::new(context.clone(), journal.clone())
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);
    let cfg = context.load_config().unwrap();

    let hit_res = vt
        .preflight_detailed(&cfg, "group:777053", hit_key, &record_message(url))
        .await;
    assert_eq!(
        hit_res,
        PreflightDetailed::Cached(TranscriptRecord {
            text: "命中但事件写入失败".to_string(),
            cues: TranscriptCues {
                emotion: Some("HAPPY".to_string()),
                events: vec!["Laughter".to_string()],
            },
        })
    );
    assert_eq!(
        records(&context, "voice-transcript-store").len(),
        1,
        "cache-hit mirror error must not be swallowed"
    );

    // 2. Cache-miss where inbound_events update fails: rolls back BOTH cache and event atomically AND logs error.
    let miss_key = "group:777053|message:miss-err";
    journal
        .record_received(
            miss_key.to_string(),
            "group:777053".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777053,"message_id":"miss-err"}"#.to_string(),
            200,
        )
        .await
        .unwrap();
    let miss_res = vt
        .for_message(&cfg, "group:777053", miss_key, &record_message(url))
        .await;
    assert_eq!(
        miss_res.as_deref(),
        Some("[语音转文字（含喘息）] 缺失触发仍缓存")
    );
    assert_eq!(
        records(&context, "voice-transcript-store").len(),
        2,
        "cache-miss store error must not be swallowed"
    );
    assert_eq!(
        journal
            .cached_voice_transcript_record_with_budget(
                miss_key.to_string(),
                crate::parity_clock::now_ms(),
                Duration::from_secs(1),
            )
            .await
            .unwrap(),
        None,
        "failed inbound_events update must roll back voice_transcript_cache atomically"
    );
    assert_eq!(
        journal
            .voice_transcript_record_with_budget(miss_key.to_string(), Duration::from_secs(1))
            .await
            .unwrap(),
        None,
        "failed inbound_events update must leave inbound_events unchanged"
    );

    // 3. Cache-hit fallback to inbound_events when voice_transcript_cache table errors (DROP TABLE).
    let event_only_key = "group:777053|message:event-only";
    journal
        .record_received(
            event_only_key.to_string(),
            "group:777053".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777053,"message_id":"event-only"}"#.to_string(),
            300,
        )
        .await
        .unwrap();
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("DROP TRIGGER block_event_transcript_update;")
            .unwrap();
    }
    journal
        .set_voice_transcript_record(
            event_only_key.to_string(),
            "事件表兜底".to_string(),
            Some("ANGRY".to_string()),
            vec!["Cough".to_string()],
        )
        .await
        .unwrap();
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute("DROP TABLE voice_transcript_cache", []).unwrap();
    }
    let fallback_res = vt
        .preflight_detailed(&cfg, "group:777053", event_only_key, &record_message(url))
        .await;
    assert_eq!(
        fallback_res,
        PreflightDetailed::Cached(TranscriptRecord {
            text: "事件表兜底".to_string(),
            cues: TranscriptCues {
                emotion: Some("ANGRY".to_string()),
                events: vec!["Cough".to_string()],
            },
        })
    );

    // 4. Cache-miss when voice_transcript_cache is missing: returns transcript, rolls back transaction (no partial event write), and logs error once.
    let miss_cache_err_key = "group:777053|message:miss-cache-err";
    journal
        .record_received(
            miss_cache_err_key.to_string(),
            "group:777053".to_string(),
            r#"{"post_type":"message","message_type":"group","group_id":777053,"message_id":"miss-cache-err"}"#.to_string(),
            400,
        )
        .await
        .unwrap();
    let miss_cache_err_res = vt
        .for_message(&cfg, "group:777053", miss_cache_err_key, &record_message(url))
        .await;
    assert_eq!(
        miss_cache_err_res.as_deref(),
        Some("[语音转文字（语气：惊讶，含掌声）] 缓存缺表仍写事件")
    );
    assert_eq!(
        records(&context, "voice-transcript-store").len(),
        3,
        "cache-miss cache error must record voice-transcript-store once"
    );
    assert_eq!(
        journal
            .voice_transcript_record_with_budget(
                miss_cache_err_key.to_string(),
                Duration::from_secs(1),
            )
            .await
            .unwrap(),
        None,
        "failed cache table write must roll back atomic transaction without partial inbound_events write"
    );

    drop(vt);
    let closed = journal.run(|j| Ok(j.drop_notify())).await.unwrap();
    journal.drain().await;
    drop(journal);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn voice_stt_fresh_result_digest_durability_and_missing_event_preservation() {
    let (root, context, journal) = runtime(
        "stt-digest-durability",
        json!({
            "enabled": true,
            "emotionEnabled": true,
            "helper": "http://127.0.0.1:9000",
            "timeoutMs": 3000
        }),
    );
    let mut cfg = context.load_config_document().unwrap();
    cfg["allow"]["groups"] = json!([777054]);
    std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
    let event_key = "group:777054|message:digest-1";
    let raw_event = json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 777054,
        "user_id": 5002,
        "self_id": 9001,
        "message_id": "digest-1",
        "message": [{"type": "record", "data": {"url": "https://voice.fixture.test/digest-1"}}],
        "sender": {"card": "乙"}
    });
    let admission = crate::social_state::capture_admission(&context, "group:777054").unwrap();
    journal
        .record_received_with_admission(
            event_key.to_string(),
            "group:777054".to_string(),
            raw_event.to_string(),
            100,
            Some(admission),
        )
        .await
        .unwrap();

    let url1 = "https://voice.fixture.test/digest-1";
    let url2 = "https://voice.fixture.test/missing-ev";
    let fetcher = FakeFetcher::new();
    fetcher.insert(url1, silk(3));
    fetcher.insert(url2, silk(3));
    let transport = Arc::new(MemoryTransport::new(vec![
        Step::Stream(ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"摘要持久化","emotion":"HAPPY","events":["Laughter"]}"#,
        ))),
        Step::Stream(ScriptedStreamConfig::reply_bytes(ok_reply(
            r#"{"text":"无事件仍缓存"}"#,
        ))),
    ]));
    let vt = VoiceTranscriber::new(context.clone(), journal.clone())
        .with_fetcher(fetcher)
        .with_transport(Arc::clone(&transport) as Arc<dyn crate::loopback_http::Transport>);
    let cfg_on = context.load_config().unwrap();

    let got = vt
        .for_message(&cfg_on, "group:777054", event_key, &record_message(url1))
        .await;
    assert_eq!(
        got.as_deref(),
        Some("[语音转文字（语气：开心，含笑声）] 摘要持久化")
    );
    assert!(records(&context, "voice-transcript-store").is_empty());

    // Mark event handled and evict voice_transcript_cache so digest relies solely on durable inbound_events metadata.
    journal
        .mark_handled(vec![event_key.to_string()], 200)
        .await
        .unwrap();
    {
        let db = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
        db.execute("DELETE FROM voice_transcript_cache", []).unwrap();
    }
    std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();

    struct CaptureDigestModel(Mutex<Vec<String>>);
    impl crate::harness::one_shot::OneShot for CaptureDigestModel {
        fn complete(
            &self,
            _system: &str,
            input: &str,
        ) -> Result<String, crate::harness::one_shot::ModelError> {
            self.0.lock().unwrap().push(input.to_string());
            Ok("[]".to_string())
        }
    }
    let model = CaptureDigestModel(Mutex::new(Vec::new()));
    let store = crate::memory::open_store(&context, &cfg_on).unwrap();
    let cancel = AtomicBool::new(false);
    let digest_outcome = crate::digest::Digest::new(&context, &cfg_on, &model, &store)
        .run_conversation(
            "group:777054",
            &crate::digest::Limits {
                min_messages: 1,
                min_interval_ms: 0,
            },
            &cancel,
        )
        .expect("inbound digest must succeed from durable inbound_events");
    assert_eq!(
        digest_outcome,
        crate::digest::Outcome::Written {
            through: 1,
            memories: 0
        }
    );
    {
        let captured_inputs = model.0.lock().unwrap();
        assert_eq!(captured_inputs.len(), 1);
        assert!(
            captured_inputs[0].contains("#1 乙：[语音转文字（语气：开心，含笑声）] 摘要持久化"),
            "inbound digest must render durable transcript and cues: {}",
            captured_inputs[0]
        );
    }
    drop(store);

    let stored_rows = journal
        .run(|j| j.conversation_events_with_voice("group:777054", 0, 10))
        .await
        .unwrap();
    let stored_voice = stored_rows[0]
        .voice
        .as_ref()
        .expect("inbound_events must retain durable voice metadata");
    let mut cfg_off = cfg_on.clone();
    cfg_off["voiceTranscription"]["emotionEnabled"] = json!(false);
    assert_eq!(
        format_stored_transcript(&cfg_off, stored_voice),
        "[语音转文字] 摘要持久化"
    );

    // Legitimately missing inbound_events row still writes voice_transcript_cache cleanly and hits cache on replay.
    let missing_event_key = "group:777054|message:no-row";
    let first_missing = vt
        .for_message(&cfg_on, "group:777054", missing_event_key, &record_message(url2))
        .await;
    let second_missing = vt
        .for_message(&cfg_on, "group:777054", missing_event_key, &record_message(url2))
        .await;
    assert_eq!(first_missing.as_deref(), Some("[语音转文字] 无事件仍缓存"));
    assert_eq!(second_missing, first_missing);
    assert_eq!(transport.connect_count(), 2, "replay for missing-event key must hit cache");
    assert!(
        records(&context, "voice-transcript-store").is_empty(),
        "missing inbound_events row must not record a store error"
    );

    drop(vt);
    let closed = journal.run(|j| Ok(j.drop_notify())).await.unwrap();
    journal.drain().await;
    drop(journal);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
