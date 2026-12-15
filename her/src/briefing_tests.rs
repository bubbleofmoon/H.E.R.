use super::*;

const KEY: &str = "group:101";

/// A DSH-ready group whose briefing fills every layer: bot identity (optional), operator background, one
/// versioned card, retired fields, participation, and one memory the unread message recalls.
fn layered_wake_fixture(label: &str, identity: bool) -> (FixtureRoot, RuntimeContext, Value) {
    let (root, context) = fixture_runtime(label, "fixture-console-token-18");
    let state = json!({"conversations":{KEY:{
        "agentToken":"epoch-18","bootstrapSent":true,"lastUnreadSeq":1,"lastReadThroughSeq":0,"lastIncomingAt":1_000,
        "unread":[{"seq":1,"sender":"甲","userId":"1001","text":"deepseek-v4.1-flash v0.2.1","time":1_000,"isSelf":false}],
        "recentMessages":[],
        "activeTopics":[{"text":"层级话题甲","lastMentionAt":1_000}],
        "pendingThoughts":[{"text":"层级想法乙"}],
        "memberImpressions":{"甲":{"traits":["旧印象己"],"lastSeenAt":1_000,"interactionCount":0}},
        "wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"atMention":true}}}}});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    context.write_atomic(RuntimeArea::Data, "initial-prompts.json", json!({KEY:{"text":"层级背景丁"}}).to_string().as_bytes()).unwrap();
    if identity {
        context.write_atomic(RuntimeArea::Data, "identity.json", r#"{"nickname":"小鲸鱼","userId":"9001"}"#.as_bytes()).unwrap();
    }
    let mut allowed = context.load_config().unwrap();
    allowed["allow"]["groups"] = json!([101]);
    context.write_atomic(RuntimeArea::Config, "config.json", allowed.to_string().as_bytes()).unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let conn = initialize_fixture_memory_database(&context);
    crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
        owner_type: "session", owner_id: KEY, scope: "group", kind: "fact", subject: Some("评测"),
        content: "deepseek-v4.1-flash v0.2.1 层级材料戊", tags: None, source: "fixture", importance: 0.5,
    }).unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["memory"] = json!({"enabled":true,"inject":{"relatedTopK":1}});
    drop(conn);
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    store
        .for_reader(KEY)
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "1001",
            scope: KEY,
            summary: "层级印象丙 OLD_SECRET NEW_SECRET",
            provenance: "inference",
            pending: false,
            source_run: None,
            evidence: &[crate::memory::CardEvidenceInput {
                conversation: KEY.into(),
                scope: "group".into(),
                message_seq: Some(1),
                quote: "fixture".into(),
                owner_fact: false,
            }],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();
    (root, context, cfg)
}

/// Serve `n` console HTTP requests (for MCP tool calls); wake assembly uses `InMemoryWakeSnapshot` unless testing HTTP transport.
fn serve_console_requests(context: &RuntimeContext, n: usize) -> (RuntimeContext, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let context = context.clone().with_console_port(listener.local_addr().unwrap().port());
    let (served, served_cfg) = (context.clone(), context.load_config().unwrap());
    let server = std::thread::spawn(move || {
        let startup = std::sync::Arc::new(std::sync::Mutex::new(true));
        for _ in 0..n {
            let (stream, _) = listener.accept().unwrap();
            handle_conn(stream, served_cfg.clone(), served.clone(), startup.clone());
        }
    });
    (context, server)
}

fn wake(context: &RuntimeContext, cfg: &Value, rpc: &str) -> crate::prompt::TestWake {
    crate::prompt::prepare_test_wake(context, cfg, KEY, "sid-18", "epoch-18", "atMention", rpc, "").unwrap()
}

fn section(text: &str, name: &str) -> String {
    text.split(&format!("【简报节 {name}】\n")).nth(1)
        .map(|rest| rest.split("\n\n【").next().unwrap().to_string()).unwrap_or_default()
}

#[test]
fn dsh_wake_snapshot_applies_model_view_strip() {
    let (_root, context, mut cfg) = layered_wake_fixture("wake snapshot strip", true);
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["v0.2.1", "不必再重复拉取列表"]);
    let rendered = wake(&context, &cfg, "rpc-snapshot-strip");

    let (_, snapshot) = rendered.text.rsplit_once("【本次消息快照】\n").unwrap();
    let (packet, guidance) = snapshot.split_once('\n').unwrap();
    let packet: Value = serde_json::from_str(packet).unwrap();
    assert_eq!(packet["messages"][0]["text"], "deepseek-v4.1-flash 【已隐藏】");
    assert_eq!(packet["readThroughSeq"], 1);
    assert!(guidance.contains("下方已附带当前最新对话记录"));
    assert!(!guidance.contains("不必再重复拉取列表"), "snapshot guidance retained the configured strip literal");
}

#[test]
fn numeric_strip_entry_keeps_read_through_seq_and_message_seq_intact() {
    let (_root, context, mut cfg) = layered_wake_fixture("wake numeric strip", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["12"]);
    let mut state = context.read_social_state().unwrap();
    let unread: Vec<Value> = (1..=12)
        .map(|seq| {
            let text = if seq == 12 { "12点见，验证码12".to_string() } else { format!("消息{seq}") };
            json!({"seq": seq, "sender": "甲", "userId": "1001", "text": text, "time": 1_000 + seq, "isSelf": false})
        })
        .collect();
    state["conversations"][KEY]["unread"] = Value::Array(unread);
    state["conversations"][KEY]["lastUnreadSeq"] = json!(12);
    state["conversations"][KEY]["lastReadThroughSeq"] = json!(0);
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes())
        .unwrap();

    let snapshot = crate::briefing::InMemoryWakeSnapshot::from_runtime(&context, &cfg);
    let rendered = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        sid: "sid-18",
        alert_epoch: "epoch-18",
        token: "epoch-18",
        turn_id: "rpc-numeric-strip",
        receipt_id: "rpc-numeric-strip",
        reason: "atMention",
        prebuilt: "",
        include_token: true,
        snapshot: &snapshot,
        memory_store: None,
    })
    .unwrap();

    let (_, snapshot_block) = rendered.text.rsplit_once("【本次消息快照】\n").unwrap();
    let (packet, _) = snapshot_block.split_once('\n').unwrap();
    let packet: Value = serde_json::from_str(packet).unwrap();
    assert_eq!(packet["readThroughSeq"], 12, "numeric strip entry must keep readThroughSeq intact: {packet}");
    let last = &packet["messages"][11];
    assert_eq!(last["seq"], 12, "numeric strip entry must keep message seq intact: {last}");
    assert_eq!(last["text"], "【已隐藏】点见，验证码【已隐藏】", "chat text must still strip numeric entry: {last}");
}

#[test]
fn wake_bookkeeping_stays_out_of_model_output_and_tool_input() {
    let (_root, context, cfg) = layered_wake_fixture("wake bookkeeping", true);
    let mut state = context.read_social_state().unwrap();
    let conversation = &mut state["conversations"][KEY];
    conversation["preSleepWaitSatisfiedAt"] = conversation["lastIncomingAt"].clone();
    let stored = &mut conversation["wakeConfig"];
    let bookkeeping = [
        ("sleepRangeMs", json!([1000, 2000])),
        ("inheritsKeywords", json!(true)),
        ("customKeywordsFor", json!(["recommended"])),
    ];
    for (name, value) in &bookkeeping {
        stored[*name] = value.clone();
    }
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();

    let full = wake(&context, &cfg, "rpc-bookkeeping-full");
    crate::prompt::deliver_test_wake(&context, &full, 1);
    let delta = wake(&context, &cfg, "rpc-bookkeeping-delta");
    let omit = |text: &str| {
        for (name, _) in &bookkeeping {
            assert!(!text.contains(*name), "{name} leaked into {text}");
        }
    };

    let (context, server) = serve_console_requests(&context, 5);
    let args = json!({"key": KEY, "token": "epoch-18"});
    let prompt = crate::mcp::call_prepared("qq_get_prompt", &args, &context);
    let social = crate::mcp::call_prepared_recorded("qq_social_state", &args, &context);
    let unread = crate::mcp::call_prepared("qq_get_unread_messages", &args, &context);
    assert_ne!(unread["isError"], true, "{unread}");
    let unread: Value = serde_json::from_str(unread["content"][0]["text"].as_str().unwrap()).unwrap();
    let through = unread["readThroughSeq"].as_i64().unwrap();
    let mark_args = json!({"key": KEY, "token": "epoch-18", "throughSeq": through});
    let marked = crate::mcp::call_prepared("qq_mark_read", &mark_args, &context);
    let mut set_args = args;
    set_args["config"] = json!({
        "mode": "active",
        "sleepRangeMs": [3, 4],
        "inheritsKeywords": false,
        "customKeywordsFor": ["injected"],
    });
    let set = crate::mcp::call_prepared("qq_set_wake_config", &set_args, &context);
    server.join().unwrap();

    assert!(delta.text.contains("【唤醒增量】"));
    let wake_config = delta.text.lines()
        .find_map(|line| line.strip_prefix("【当前唤醒配置】"))
        .unwrap();
    let wake_config: Value = serde_json::from_str(wake_config).unwrap();
    assert_eq!(wake_config["mode"], "diving");
    omit(&delta.text);
    for (outcome, field, mode) in [
        (prompt, "currentWakeConfig", "diving"),
        (social, "wakeConfig", "diving"),
        (marked, "wakeConfig", "diving"),
        (set, "wakeConfig", "active"),
    ] {
        assert_ne!(outcome["isError"], true, "{outcome}");
        let text = outcome["content"][0]["text"].as_str().unwrap();
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result[field]["mode"], mode, "{result}");
        omit(text);
    }
    let state = context.read_social_state().unwrap();
    let stored = &state["conversations"][KEY]["wakeConfig"];
    assert_eq!(stored["mode"], "active");
    for (name, value) in bookkeeping {
        assert_eq!(stored[name], value, "{name}");
    }
}

#[test]
fn every_briefing_section_belongs_to_its_memory_layer_and_the_wake_reports_counts() {
    let (_root, context, cfg) = layered_wake_fixture("layers assigned", true);
    let w = wake(&context, &cfg, "rpc-18");
    assert!(section(&w.text, "identity").contains("小鲸鱼"), "{}", w.text);
    assert!(section(&w.text, "operator").contains("层级背景丁"), "{}", w.text);
    assert!(section(&w.text, "impressions").contains("层级印象丙"), "impressions are Relationship's own section:\n{}", w.text);
    for retired in ["层级话题甲", "层级想法乙", "旧印象己"] {
        assert!(!w.text.contains(retired), "retired social field reached wake: {retired}");
    }
    assert!(section(&w.text, "participation").contains("参与参考基准"), "{}", w.text);
    assert!(w.text.contains("层级材料戊"), "the recalled memory is Material in the wake delta");
    assert_eq!(w.layers, crate::briefing::Counts { identity: 1, relationship: 2, conversation: 1, material: 1 });
    assert_eq!(w.cut, crate::briefing::Counts::default());
    assert!(w.alerted.is_empty());
}

#[test]
fn under_budget_pressure_material_is_cut_first_then_conversation_and_identity_relationship_never() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers cut order", true);
    // Identity is over a 1-token budget; the overflow takes all of Material's 10 tokens first.
    cfg["memory"]["layers"] = json!({"identityTokens":1,"materialTokens":10});
    let w = wake(&context, &cfg, "rpc-18a");
    assert!(!w.text.contains("层级材料戊"), "material is cut first:\n{}", w.text);
    assert!(w.recalled.is_empty(), "a cut memory is not carried, so it is never counted as a hit");
    assert_eq!((w.layers.material, w.cut.material), (0, 1));
    assert!(w.text.contains("小鲸鱼") && w.text.contains("层级背景丁") && w.text.contains("层级印象丙"));
    // Budgets are runtime configuration: the next wake reads the edited value.
    cfg["memory"]["layers"] = json!({"conversationTokens":1});
    let w = wake(&context, &cfg, "rpc-18b");
    for gone in ["层级话题甲", "层级想法乙", "参与参考基准"] {
        assert!(!w.text.contains(gone), "conversation is cut: {gone}\n{}", w.text);
    }
    assert!(w.text.contains("小鲸鱼") && w.text.contains("层级背景丁") && w.text.contains("层级印象丙"), "identity and relationship are never cut");
    assert!(w.text.contains("层级材料戊"), "material fits its own budget again");
    assert_eq!(w.layers, crate::briefing::Counts { identity: 1, relationship: 2, conversation: 0, material: 1 });
    assert_eq!(w.cut.conversation, 1);
}

#[test]
fn a_wake_with_an_empty_identity_raises_the_owner_alert_once_per_generation() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers empty identity", false);
    cfg.as_object_mut().unwrap().remove("ownerQQ"); // the alert is only logged: no owner message from a unit test
    let first = wake(&context, &cfg, "rpc-18c");
    let again = wake(&context, &cfg, "rpc-18d");
    assert_eq!(first.layers.identity, 0, "{}", first.text);
    assert_eq!(first.alerted, vec![crate::briefing::Layer::Identity]);
    assert!(again.alerted.is_empty(), "one alert per conversation and session generation");
}

#[test]
fn redaction_marks_the_nickname_and_preserves_the_identity_and_id() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers stripped identity", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ"); // the alert is only logged: no owner message from a unit test
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["小鲸鱼", "9001"]);
    let w = wake(&context, &cfg, "rpc-18e");
    assert!(w.text.contains("【已隐藏】") && w.text.contains("QQ 9001"), "{}", w.text);
    assert_eq!(w.layers.identity, 1);
    assert!(w.alerted.is_empty());
}

#[test]
fn the_index_hint_line_stays_within_its_allowance() {
    let (_root, context, cfg) = layered_wake_fixture("layers index hint", true);
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    for n in 0..6 {
        let subject = format!("{}{n}", "长话题".repeat(30));
        let content = format!("与当前消息无关的记录{n}");
        crate::memory::write_memory(&conn, &crate::memory::MemoryInput {
            owner_type: "session", owner_id: KEY, scope: "group", kind: "fact",
            subject: Some(&subject), content: &content, tags: None, source: "fixture", importance: 0.5,
        }).unwrap();
    }
    let state = context.read_social_state().unwrap();
    let block = crate::prompt::recall_block_with_runtime(&context, &cfg, &state["conversations"][KEY], KEY);
    assert!(block.contains("【记忆】"), "the fixture recalls its matching memory:\n{block}");
    if let Some(hint) = block.lines().find(|line| line.starts_with("【记忆索引】")) {
        let tokens = crate::briefing::estimate_tokens(hint);
        assert!(tokens <= crate::prompt::RECALL_HINT_MAX, "the index hint takes {tokens} tokens:\n{hint}");
    }
}

#[test]
fn a_redacted_operator_field_retains_the_relationship_item() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers stripped operator", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ"); // the alert is only logged: no owner message from a unit test
    let operator = crate::initial_prompts::format_injection(&context, &cfg, KEY);
    assert!(operator.contains("层级背景丁"), "{operator}");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["层级背景丁"]);
    let w = wake(&context, &cfg, "rpc-18f");
    assert!(!w.text.contains("层级背景丁"), "the redaction must cover the operator text:\n{}", w.text);
    assert!(w.text.contains("层级印象丙"), "{}", w.text);
    assert!(w.text.contains("【已隐藏】") && w.text.contains("管理员预置"));
    assert_eq!(w.layers.relationship, 2);
}

#[test]
fn a_redacted_slang_field_retains_the_conversation_item() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers stripped slang", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ"); // the alert is only logged: no owner message from a unit test
    context.write_atomic(RuntimeArea::Data, "slang.json",
        json!([{"status":"confirmed","content":"层级黑话戊","meaning":"层级含义己","count":3}]).to_string().as_bytes()).unwrap();
    let slang = crate::slang::build_context(&crate::slang::load_entries_for_runtime(&context), None);
    assert!(slang.contains("层级黑话戊"), "{slang}");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["层级黑话戊"]);
    let w = wake(&context, &cfg, "rpc-18g");
    assert!(!w.text.contains("层级黑话戊"), "the redaction must cover the slang text:\n{}", w.text);
    assert!(w.text.contains("【已隐藏】：层级含义己"));
    assert_eq!(w.layers.conversation, 2);
}

#[test]
fn a_redacted_recall_retains_the_material_item_and_its_id() {
    let (_root, context, mut cfg) = layered_wake_fixture("layers stripped recall", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ"); // the alert is only logged: no owner message from a unit test
    let state = context.read_social_state().unwrap();
    let block = crate::prompt::recall_block_with_runtime(&context, &cfg, &state["conversations"][KEY], KEY);
    assert!(block.contains("层级材料戊"), "{block}");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["层级材料戊"]);
    let w = wake(&context, &cfg, "rpc-18h");
    assert!(!w.text.contains("层级材料戊"), "the redaction must cover the recall block:\n{}", w.text);
    assert!(w.text.contains("【已隐藏】"));
    assert_eq!(w.layers.material, 1);
    assert_eq!(w.recalled.len(), 1);
    assert_eq!(w.record["pending"]["recalled"], json!(w.recalled));
}

#[test]
fn recall_masks_a_term_crossing_the_visible_character_limit_before_budgeting() {
    let (_root, context, mut cfg) = layered_wake_fixture("recall clipping", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["MASK_SPLIT"]);
    let start = "deepseek-v4.1-flash v0.2.1 ";
    let prefix = format!("{start}{}", "界".repeat(115 - start.chars().count()));
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    assert_eq!(conn.execute("UPDATE memory SET content=?1", [format!("{prefix}MASK_SPLIT trailing")]).unwrap(), 1);
    let state = context.read_social_state().unwrap();
    let preview = crate::prompt::recall_block_with_runtime(&context, &cfg, &state["conversations"][KEY], KEY);
    let turn = wake(&context, &cfg, "rpc-masked-recall");
    for text in [&preview, &turn.text] {
        assert!(!text.contains("MASK_"), "clipping exposed a fragment of a masked term");
        assert!(text.contains(&format!("{prefix}【已隐藏】")));
        assert!(!text.contains("trailing"));
    }
    assert_eq!(turn.layers.material, 1);
    assert_eq!(turn.recalled.len(), 1);
}

#[test]
fn single_pass_blacklist_keeps_one_consistent_view_across_sections_and_snapshot() {
    let (_root, context, mut cfg) = layered_wake_fixture("single pass blacklist", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    context
        .write_atomic(
            RuntimeArea::Config,
            "model-text-blacklist.json",
            br#"{"strip":["OLD_SECRET"]}"#,
        )
        .unwrap();
    let mut state = context.read_social_state().unwrap();
    state["conversations"][KEY]["unread"] = json!([{
        "seq": 1,
        "sender": "甲",
        "userId": "1001",
        "text": "OLD_SECRET and NEW_SECRET",
        "time": 1_000,
        "isSelf": false
    }]);
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes())
        .unwrap();

    let mutator = context.clone();
    crate::prompt::AFTER_SECTIONS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            mutator
                .write_atomic(
                    RuntimeArea::Config,
                    "model-text-blacklist.json",
                    br#"{"strip":["NEW_SECRET"]}"#,
                )
                .unwrap();
        }))
    });
    let rendered = wake(&context, &cfg, "rpc-single-pass-blacklist");

    let memory = section(&rendered.text, "impressions");
    assert!(
        !memory.contains("OLD_SECRET") && memory.contains("NEW_SECRET"),
        "sections used the initial blacklist: {memory}"
    );
    let (_, snapshot) = rendered.text.rsplit_once("【本次消息快照】\n").unwrap();
    let (packet, _) = snapshot.split_once('\n').unwrap();
    let packet: Value = serde_json::from_str(packet).unwrap();
    assert_eq!(
        packet["messages"][0]["text"], "【已隐藏】 and NEW_SECRET",
        "the whole wake must use one blacklist snapshot without re-reading mid-wake: {packet}"
    );
}

#[test]
fn console_http_wake_snapshot_transport_applies_single_pass_blacklist() {
    let (_root, context, mut cfg) = layered_wake_fixture("console http snapshot transport", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    context
        .write_atomic(
            RuntimeArea::Config,
            "model-text-blacklist.json",
            br#"{"strip":["OLD_HTTP_SECRET"]}"#,
        )
        .unwrap();
    let mut state = context.read_social_state().unwrap();
    state["conversations"][KEY]["unread"] = json!([{
        "seq": 1,
        "sender": "甲",
        "userId": "1001",
        "text": "OLD_HTTP_SECRET and NEW_HTTP_SECRET",
        "time": 1_000,
        "isSelf": false
    }]);
    context
        .write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes())
        .unwrap();

    let turn = crate::turn_ledger::Recorder::begin_reserved2(
        &context,
        KEY,
        "harness",
        "atMention",
        &crate::send_outbox::token_epoch("epoch-18"),
        &[],
    )
    .unwrap();
    let now = crate::turn_ledger::now_ms();
    let budget = crate::wake::turn_budget(&cfg);
    let deadline = now + budget.hard_cap_ms;
    turn.set_budget(now, deadline, budget.hard_cap_ms, deadline).unwrap();

    let (context, server) = serve_console_requests(&context, 1);
    let mutator = context.clone();
    crate::prompt::AFTER_SECTIONS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            mutator
                .write_atomic(
                    RuntimeArea::Config,
                    "model-text-blacklist.json",
                    br#"{"strip":["NEW_HTTP_SECRET"]}"#,
                )
                .unwrap();
        }))
    });
    let mut record = crate::briefing_delivery::fresh(KEY, "epoch-18");
    let http_snapshot = crate::briefing::ConsoleHttpWakeSnapshot {
        context: &context,
        cfg: &cfg,
    };
    let rendered = crate::briefing::assemble_wake(
        &crate::briefing::WakeRequest {
            context: &context,
            cfg: &cfg,
            key: KEY,
            sid: "sid-18",
            alert_epoch: "epoch-18",
            token: "epoch-18",
            turn_id: &turn.id,
            receipt_id: &turn.id,
            reason: "atMention",
            prebuilt: "",
            include_token: true,
            snapshot: &http_snapshot,
            memory_store: None,
        },
        &mut record,
    )
    .unwrap();
    server.join().unwrap();
    turn.end("completed", "http transport test").unwrap();

    let (_, snapshot) = rendered.text.rsplit_once("【本次消息快照】\n").unwrap();
    let (packet, _) = snapshot.split_once('\n').unwrap();
    let packet: Value = serde_json::from_str(packet).unwrap();
    assert_eq!(
        packet["messages"][0]["text"],
        "【已隐藏】 and NEW_HTTP_SECRET",
        "ConsoleHttpWakeSnapshot must use the single-pass blacklist overlay: {packet}"
    );
}

#[test]
fn preview_recall_honors_the_same_layer_budgets_as_wake_assembly() {
    let (_root, context, mut cfg) = layered_wake_fixture("preview honors budgets", true);
    cfg["memory"]["layers"] = json!({"identityTokens": 1, "materialTokens": 10});
    let state = context.read_social_state().unwrap();
    let block = crate::prompt::recall_block_with_runtime(&context, &cfg, &state["conversations"][KEY], KEY);
    assert!(
        !block.contains("层级材料戊"),
        "preview must apply the same layer budget cut as wake assembly:\n{block}"
    );
}

#[test]
fn preview_wake_shares_delta_fallback_alert_and_recall_rules_without_receipts_or_hits() {
    let (_root, context, mut cfg) = layered_wake_fixture("preview shares rules", false);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["v0.2.1"]);
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    let hits = || -> i64 {
        conn.query_row("SELECT SUM(hits) FROM memory", [], |row| row.get(0)).unwrap()
    };

    let preview_snapshot = crate::briefing::PreviewWakeSnapshot {
        context: &context,
        cfg: &cfg,
        conversation: None,
    };
    let preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: true,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(preview.full);
    assert_eq!(preview.alerted, vec![crate::briefing::Layer::Identity]);
    assert_eq!(preview.recalled.len(), 1);
    assert!(preview.text.contains("deepseek-v4.1-flash 【已隐藏】"));
    assert_eq!(hits(), 0, "preview must never count recall hits");
    assert_eq!(
        crate::wake_snapshot::receipts_for(&context, KEY, &context.read_social_state().unwrap()["conversations"][KEY]),
        Vec::<i64>::new(),
        "preview must never grant snapshot receipts"
    );
    assert!(!crate::harness::has_briefing(&context, KEY, &crate::social_state::generation("epoch-18")).unwrap());

    // Deliver a wake through the assembler, then confirm preview switches to delta and skips held recall.
    let w1 = wake(&context, &cfg, "rpc-preview-1");
    assert_eq!(w1.alerted, vec![crate::briefing::Layer::Identity]);
    crate::prompt::deliver_test_wake(&context, &w1, 1);
    let delta_preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: true,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(!delta_preview.full, "preview must switch to delta after delivered wake");
    assert!(delta_preview.recalled.is_empty(), "preview must skip memories already held in this generation");
    assert_eq!(hits(), 0, "delta preview must never count recall hits");

    // A history gap in this generation switches preview back to full fallback while keeping held recall.
    crate::prompt::update_test_briefing(&context, KEY, "epoch-18", |r| {
        crate::briefing_delivery::history_gap(r, 5);
    });
    let gap_preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: true,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(gap_preview.full, "history gap must trigger full fallback in preview");
    assert!(gap_preview.recalled.is_empty(), "same-generation history gap keeps held recall");
    assert_eq!(hits(), 0);

    // Switching persona bumps generation in preview too, resetting held recall without mutating state.
    let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
    let id = crate::persona::create(
        &context,
        &json!({"name": "新角色", "core": "你是新角色。"}),
        open,
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    crate::persona::approve(&context, &json!({"id": id, "version": 1}), open).unwrap();
    crate::persona::assign(&context, &json!({"default": id}), open).unwrap();
    let persona_preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: true,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(persona_preview.full);
    assert_eq!(persona_preview.generation, 1);
    assert_eq!(persona_preview.recalled.len(), 1, "persona bump resets held recall in preview");
    assert_eq!(hits(), 0);
}

#[test]
fn preview_wake_reads_harness_briefing_and_resets_on_persona_switch() {
    let (_root, context, mut cfg) = layered_wake_fixture("preview harness db", true);
    cfg["harness"] = json!({"model": "fixture-model"});
    context
        .write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes())
        .unwrap();
    context
        .write_atomic(RuntimeArea::Config, "harness-api-key", b"fixture-harness-key")
        .unwrap();
    let harness = crate::harness::Harness::open(&context).unwrap();
    let epoch = crate::send_outbox::token_epoch("epoch-18");
    let mut record = harness.wake_briefing(KEY, &epoch).unwrap();
    let empty_snapshot = crate::briefing::InMemoryWakeSnapshot::empty();
    let w1 = crate::briefing::assemble_wake(
        &crate::briefing::WakeRequest {
            context: &context,
            cfg: &cfg,
            key: KEY,
            sid: &epoch,
            alert_epoch: &epoch,
            token: "epoch-18",
            turn_id: "t-prev-1",
            receipt_id: "t-prev-1",
            reason: "atMention",
            prebuilt: "",
            include_token: false,
            snapshot: &empty_snapshot,
            memory_store: None,
        },
        &mut record,
    )
    .unwrap();
    assert_eq!(w1.recalled.len(), 1);
    harness
        .commit_test_wake_briefing(&cfg, KEY, &epoch, "t-prev-1", &w1.text, record)
        .unwrap();

    let preview_snapshot = crate::briefing::PreviewWakeSnapshot {
        context: &context,
        cfg: &cfg,
        conversation: None,
    };
    let delta_preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: false,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(!delta_preview.full, "preview reads persisted Harness wake_briefing");
    assert!(delta_preview.recalled.is_empty(), "preview excludes Harness-delivered recall");

    let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
    let id = crate::persona::create(
        &context,
        &json!({"name": "新角色", "core": "你是新角色。"}),
        open,
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    crate::persona::approve(&context, &json!({"id": id, "version": 1}), open).unwrap();
    crate::persona::assign(&context, &json!({"default": id}), open).unwrap();
    let persona_preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "atMention",
        prebuilt: "",
        conversation: None,
        include_token: false,
        redact_model_view: true,
        snapshot: &preview_snapshot,
        recall_store: None,
    })
    .unwrap();
    assert!(persona_preview.full);
    assert_eq!(persona_preview.generation, 1);
    assert_eq!(persona_preview.recalled.len(), 1);
}

#[test]
fn tight_identity_budget_uses_approved_compact_and_missing_compact_returns_identity_unavailable() {
    let (_root, context, mut cfg) = layered_wake_fixture("tight compact fallback", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    cfg["memory"]["layers"] = json!({"identityTokens": 20});
    let open: crate::persona::Authority<'static> = &crate::persona::open_authority;
    let id = crate::persona::create(
        &context,
        &json!({"name": "小鲸鱼", "core": "完整人设核心。".repeat(20), "compact": "精简人设。"}),
        open,
    )
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    crate::persona::approve(&context, &json!({"id": id, "version": 1}), open).unwrap();
    crate::persona::assign(&context, &json!({"default": id}), open).unwrap();

    // Unapproved v2 compact must not override approved v1 compact.
    crate::persona::update(&context, &json!({"id": id, "compact": "未批准精简。"}), open).unwrap();
    let w = wake(&context, &cfg, "rpc-t20-compact");
    assert!(
        w.text.contains("【人设】小鲸鱼\n精简人设。") && !w.text.contains("完整人设核心。") && !w.text.contains("未批准精简。"),
        "{}",
        w.text
    );

    // Clear compact and approve -> now missing compact returns IdentityUnavailable.
    let v3 = crate::persona::update(&context, &json!({"id": id, "compact": ""}), open).unwrap()["version"]
        .as_u64()
        .unwrap();
    crate::persona::approve(&context, &json!({"id": id, "version": v3}), open).unwrap();
    let mut record = crate::briefing_delivery::fresh(KEY, "epoch-18");
    let snapshot = crate::briefing::InMemoryWakeSnapshot::empty();
    let err = crate::briefing::assemble_wake(
        &crate::briefing::WakeRequest {
            context: &context,
            cfg: &cfg,
            key: KEY,
            sid: "sid-18",
            alert_epoch: "epoch-18",
            token: "epoch-18",
            turn_id: "t-t20-missing",
            receipt_id: "t-t20-missing",
            reason: "atMention",
            prebuilt: "",
            include_token: false,
            snapshot: &snapshot,
            memory_store: None,
        },
        &mut record,
    )
    .unwrap_err();
    assert!(
        matches!(err, crate::briefing::BriefingError::IdentityUnavailable(_)),
        "expected IdentityUnavailable, got {err:?}"
    );
}

#[test]
fn identity_unavailable_alert_deduplicates_per_conv_session_epoch_and_generation() {
    let sent = std::cell::RefCell::new(Vec::<String>::new());
    let notify = |text: &str, key: &str| {
        sent.borrow_mut().push(format!("{key}|{text}"));
        true
    };
    let (_fix, context) = fixture_runtime("identity dedupe", "fixture");
    let scope = &context;
    assert!(crate::briefing::alert_identity_unavailable_with(
        scope, "group:9", "sid-1", "epoch-1", 0, "no compact", &notify
    ));
    assert!(
        !crate::briefing::alert_identity_unavailable_with(
            scope, "group:9", "sid-1", "epoch-1", 0, "no compact", &notify
        ),
        "must dedupe identical conv/sid/epoch/generation"
    );
    assert!(crate::briefing::alert_identity_unavailable_with(
        scope, "group:9", "sid-1", "epoch-1", 1, "no compact", &notify
    ));
    assert!(crate::briefing::alert_identity_unavailable_with(
        scope, "group:9", "sid-2", "epoch-1", 1, "no compact", &notify
    ));
    assert!(crate::briefing::alert_identity_unavailable_with(
        scope, "group:9", "sid-2", "epoch-2", 1, "no compact", &notify
    ));
    assert_eq!(sent.borrow().len(), 4);
}

// Card and shared history checks need a real owner scope. Supply a synthetic
// identity so missing setup cannot enqueue an unrelated asynchronous notification.
fn card_wake_fixture(label: &str, token: &str) -> (FixtureRoot, RuntimeContext) {
    let (root, context) = fixture_runtime(label, token);
    context.write_atomic(RuntimeArea::Data, "identity.json",
        br#"{"nickname":"Orchard","userId":"9001"}"#).unwrap();
    (root, context)
}

#[test]
fn seam1_owner_private_briefing_injects_owner_card_with_model_view_redaction() {
    let (_root, context) = card_wake_fixture("seam1 owner private card", "fixture-console-token-26");
    let owner_key = "private:8808";
    let state = json!({"conversations":{owner_key:{
        "agentToken":"epoch-owner-26","bootstrapSent":true,"lastUnreadSeq":1,"lastReadThroughSeq":0,"lastIncomingAt":1_000,
        "unread":[{"seq":1,"sender":"主人","userId":"8808","text":"晚上好","time":1_000,"isSelf":false}],
        "recentMessages":[],
        "wakeConfig":{"mode":"active","infinite":true,"confirmedAt":1,"triggers":{"private":true}}}}});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["ownerQQ"] = json!(8808);
    cfg["allow"]["private"] = json!([8808]);
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["SECRETWORD"]);
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();

    drop(initialize_fixture_memory_database(&context));
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    store
        .for_reader(owner_key)
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "8808",
            scope: owner_key,
            summary: "喜欢喝冰美式，保密词 SECRETWORD",
            provenance: "inference",
            pending: false,
            source_run: Some("digest:1"),
            evidence: &[crate::memory::CardEvidenceInput {
                conversation: owner_key.into(),
                scope: "private".into(),
                message_seq: Some(1),
                quote: "我只喝冰美式".into(),
                owner_fact: false,
            }],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();
    drop(store);

    let turn_store = crate::harness::TurnMemoryStore::new();
    let probe = crate::memory::install_open_probe(&context);
    let snapshot = crate::briefing::InMemoryWakeSnapshot::from_runtime(&context, &cfg);
    let w = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: owner_key,
        sid: "sid-owner-26",
        alert_epoch: "epoch-owner-26",
        token: "epoch-owner-26",
        turn_id: "t-owner-26",
        receipt_id: "t-owner-26",
        reason: "private",
        prebuilt: "",
        include_token: false,
        snapshot: &snapshot,
        memory_store: Some(&turn_store),
    })
    .unwrap();
    assert!(w.alerted.is_empty(), "card fixture triggered owner alerts: {:?}", w.alerted);
    let imp = section(&w.text, "impressions");
    assert!(imp.contains("喜欢喝冰美式"), "owner card must appear in Relationship layer:\n{}", w.text);
    assert!(!imp.contains("SECRETWORD"), "model_view redaction must apply to Relationship card:\n{}", imp);
    assert!(imp.contains("【已隐藏】"), "redaction marker expected:\n{}", imp);
    assert!(w.layers.relationship >= 1, "Relationship count must include injected card");
    assert_eq!(probe.opens(), 1, "cards + recall must reuse single TurnMemoryStore");
}

#[test]
fn seam1_group_briefing_injects_newest_speakers_and_hides_private_evidence_card() {
    let (_root, context) = card_wake_fixture("seam1 group speaker cards", "fixture-console-token-26b");
    let group_key = "group:202";
    let state = json!({"conversations":{group_key:{
        "agentToken":"epoch-g-26","bootstrapSent":true,"lastUnreadSeq":4,"lastReadThroughSeq":0,"lastIncomingAt":4_000,
        "unread":[
            {"seq":1,"sender":"老一","userId":"1001","text":"早","time":1_000,"isSelf":false},
            {"seq":2,"sender":"老二","userId":"1002","text":"在吗","time":2_000,"isSelf":false},
            {"seq":3,"sender":"老三","userId":"1003","text":"来了","time":3_000,"isSelf":false},
            {"seq":4,"sender":"老四","userId":"1004","text":"开聊","time":4_000,"isSelf":false}
        ],
        "recentMessages":[],
        "wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"atMention":true}}}}});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["ownerQQ"] = json!(8808);
    cfg["allow"]["groups"] = json!([202]);
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();

    drop(initialize_fixture_memory_database(&context));
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    // Seed group cards for 1001, 1002, 1003 (pure group), and 1004 (tainted with private evidence!).
    for (pid, text) in [
        ("1001", "最早发言的老一印象"),
        ("1002", "老二喜欢摄影"),
        ("1003", "老三爱吃抹茶"),
    ] {
        store
            .for_reader(group_key)
            .save_card_version(&crate::memory::DigestCardWrite {
                person_id: pid,
                scope: group_key,
                summary: text,
                provenance: "inference",
                pending: false,
                source_run: Some("digest:1"),
                evidence: &[crate::memory::CardEvidenceInput {
                    conversation: group_key.into(),
                    scope: "group".into(),
                    message_seq: Some(1),
                    quote: text.into(),
                    owner_fact: false,
                }],
                superseded_evidence_ids: &[],
                clear_active: false,
            })
            .unwrap();
    }
    // 1004 has a private evidence row -> MUST NEVER appear in group:202!
    store
        .for_reader(group_key)
        .save_card_version(&crate::memory::DigestCardWrite {
            person_id: "1004",
            scope: group_key,
            summary: "老四私聊秘密绝对不能进群",
            provenance: "inference",
            pending: false,
            source_run: Some("digest:1"),
            evidence: &[
                crate::memory::CardEvidenceInput {
                    conversation: group_key.into(),
                    scope: "group".into(),
                    message_seq: Some(4),
                    quote: "开聊".into(),
                    owner_fact: false,
                },
                crate::memory::CardEvidenceInput {
                    conversation: "private:8808".into(),
                    scope: "private".into(),
                    message_seq: Some(9),
                    quote: "私聊秘密".into(),
                    owner_fact: false,
                },
            ],
            superseded_evidence_ids: &[],
            clear_active: false,
        })
        .unwrap();
    drop(store);

    let turn_store = crate::harness::TurnMemoryStore::new();
    let probe = crate::memory::install_open_probe(&context);
    let snapshot = crate::briefing::InMemoryWakeSnapshot::from_runtime(&context, &cfg);
    let w = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: group_key,
        sid: "sid-g-26",
        alert_epoch: "epoch-g-26",
        token: "epoch-g-26",
        turn_id: "t-g-26",
        receipt_id: "t-g-26",
        reason: "atMention",
        prebuilt: "",
        include_token: false,
        snapshot: &snapshot,
        memory_store: Some(&turn_store),
    })
    .unwrap();
    assert!(w.alerted.is_empty(), "card fixture triggered owner alerts: {:?}", w.alerted);
    let imp = section(&w.text, "impressions");
    assert!(!imp.contains("老四私聊秘密"), "private-evidence card MUST NEVER appear in group:\n{}", w.text);
    assert!(imp.contains("老三爱吃抹茶"), "newest visible speaker 1003 must appear:\n{}", imp);
    assert!(imp.contains("老二喜欢摄影"), "recent visible speaker 1002 must appear:\n{}", imp);
    assert_eq!(probe.opens(), 1);
}

#[test]
fn seam1_owner_private_briefing_injects_bounded_redacted_shared_history_via_single_store() {
    let (_root, context) = card_wake_fixture("seam1 owner shared history", "fixture-console-token-27");
    let owner_key = "private:8808";
    let group_key = "group:202";
    let state = json!({"conversations":{
        owner_key:{
            "agentToken":"epoch-owner-27","bootstrapSent":true,"lastUnreadSeq":1,"lastReadThroughSeq":0,"lastIncomingAt":1_000,
            "unread":[{"seq":1,"sender":"管理员","userId":"8808","text":"还记得去年冬天吗","time":1_000,"isSelf":false}],
            "recentMessages":[],
            "wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"private":true}}
        },
        group_key:{
            "agentToken":"epoch-g-27","bootstrapSent":true,"lastUnreadSeq":1,"lastReadThroughSeq":0,"lastIncomingAt":1_000,
            "unread":[{"seq":1,"sender":"甲","userId":"1001","text":"早","time":1_000,"isSelf":false}],
            "recentMessages":[],
            "wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":1,"triggers":{"atMention":true}}
        }
    }});
    context.write_atomic(RuntimeArea::Data, "social-v2.json", state.to_string().as_bytes()).unwrap();
    context.write_atomic(RuntimeArea::Data, "mode.json", br#"{"mode":"reserved2"}"#).unwrap();
    let mut cfg = context.load_config().unwrap();
    cfg["ownerQQ"] = json!(8808);
    cfg["allow"]["private"] = json!([8808]);
    cfg["allow"]["groups"] = json!([202]);
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["SECRET27"]);
    context.write_atomic(RuntimeArea::Config, "config.json", cfg.to_string().as_bytes()).unwrap();

    drop(initialize_fixture_memory_database(&context));
    let store = crate::memory::open_store(&context, &cfg).unwrap();
    let owner_reader = store.for_reader(owner_key);
    for i in 1..=10 {
        owner_reader
            .write_dated_event(&crate::memory::NewDatedEvent {
                occurred_at: &format!("2025-10-{i:02}"),
                saved_at: Some(1_760_000_000_000 + i),
                participants: &["8808".to_string(), "小鲸鱼".to_string()],
                summary: &format!("第{i}次海边散步 SECRET27"),
                sources: &[],
                provenance: "owner_fact",
                source_kind: "live_note",
            })
            .unwrap();
    }
    let old_id = owner_reader
        .write_dated_event(&crate::memory::NewDatedEvent {
            occurred_at: "2024-01-01",
            saved_at: Some(1_700_000_000_000),
            participants: &["8808".to_string()],
            summary: "已被更正的旧历史",
            sources: &[],
            provenance: "inference",
            source_kind: "digest",
        })
        .unwrap();
    owner_reader.supersede_dated_event(old_id, 999).unwrap();
    store
        .for_reader(group_key)
        .write_dated_event(&crate::memory::NewDatedEvent {
            occurred_at: "2025-11-01",
            saved_at: Some(1_761_000_000_000),
            participants: &["1001".to_string()],
            summary: "群里发生的事件不应混入私聊",
            sources: &[],
            provenance: "inference",
            source_kind: "digest",
        })
        .unwrap();
    drop(store);

    let turn_store = crate::harness::TurnMemoryStore::new();
    let probe = crate::memory::install_open_probe(&context);
    let snapshot = crate::briefing::InMemoryWakeSnapshot::from_runtime(&context, &cfg);
    let w = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: owner_key,
        sid: "sid-owner-27",
        alert_epoch: "epoch-owner-27",
        token: "epoch-owner-27",
        turn_id: "t-owner-27",
        receipt_id: "t-owner-27",
        reason: "private",
        prebuilt: "",
        include_token: false,
        snapshot: &snapshot,
        memory_store: Some(&turn_store),
    })
    .unwrap();
    assert!(w.alerted.is_empty(), "history fixture triggered owner alerts: {:?}", w.alerted);
    let sh = section(&w.text, "shared_history");
    assert!(sh.contains("2025-10-10"), "shared_history must appear in owner private briefing:\n{}", w.text);
    assert!(sh.contains("第10次海边散步"), "newest event expected:\n{}", sh);
    assert!(!sh.contains("第1次海边散步"), "shared_history must be bounded:\n{}", sh);
    assert!(!sh.contains("SECRET27"), "model_view redaction must apply to shared_history:\n{}", sh);
    assert!(sh.contains("【已隐藏】"), "redaction marker expected:\n{}", sh);
    assert!(!sh.contains("已被更正的旧历史"), "superseded event must stay hidden:\n{}", sh);
    assert!(!sh.contains("群里发生的事件不应混入私聊"), "group events must not leak into owner shared history:\n{}", sh);
    assert_eq!(probe.opens(), 1, "shared_history + cards + recall must reuse single TurnMemoryStore");

    // Group briefing must NOT render owner private shared_history.
    let gw = crate::briefing::assemble_test_wake(&crate::briefing::WakeRequest {
        context: &context,
        cfg: &cfg,
        key: group_key,
        sid: "sid-g-27",
        alert_epoch: "epoch-g-27",
        token: "epoch-g-27",
        turn_id: "t-g-27",
        receipt_id: "t-g-27",
        reason: "atMention",
        prebuilt: "",
        include_token: false,
        snapshot: &snapshot,
        memory_store: Some(&turn_store),
    })
    .unwrap();
    assert!(gw.alerted.is_empty(), "history fixture triggered owner alerts: {:?}", gw.alerted);
    assert!(!gw.text.contains("海边散步"), "private shared_history must never appear in group briefing:\n{}", gw.text);
}

#[test]
fn w2_wake_250ms_isolation_under_stalled_load_inference_restore_busy_and_incarnation() {
    use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc};
    use std::time::{Duration, Instant};

    // 1. Stalled model load (>450ms) finishes promptly within budget with sparse hits intact.
    let lexical = "deepseek-v4.1-flash v0.2.1";
    let (_root_load, ctx_load, mut cfg) = layered_wake_fixture("w2-stalled-load", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    let _stalled_load = crate::memory::install_fixture_embedding_loader(&ctx_load, || {
        std::thread::sleep(Duration::from_millis(450));
        None
    });
    let t0 = Instant::now();
    let w_load = wake(&ctx_load, &cfg, "rpc-w2-load");
    assert!(t0.elapsed() < Duration::from_millis(430), "stalled load blocked wake: {:?}", t0.elapsed());
    assert!(w_load.wake_elapsed_ns > 0 && w_load.wake_elapsed_ns < 430_000_000);
    assert_eq!(w_load.wake_deadline_exceeded, w_load.wake_elapsed_ns > 250_000_000);
    assert!(w_load.text.contains("层级材料戊"), "sparse hit must survive stalled load");
    assert!(matches!(
        w_load.recall_path,
        her_memory::RecallPath::DenseFallback(
            her_memory::DenseFallbackReason::DeadlineExceeded
                | her_memory::DenseFallbackReason::Unavailable
        )
    ));
    drop(_stalled_load);

    // 2. Stalled inference (>450ms) leaves peak worker concurrency == 1 and returns DeadlineExceeded + Busy.
    let (_root_inf, ctx_inf, mut cfg_inf) = layered_wake_fixture("w2-stalled-inf", true);
    cfg_inf.as_object_mut().unwrap().remove("ownerQQ");
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicBool::new(false));
    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let entered_c = Arc::clone(&entered);
    let _stalled_inf = crate::memory::install_fixture_embeddings(&ctx_inf, move |texts| {
        let now = active_c.fetch_add(1, Ordering::SeqCst) + 1;
        peak_c.fetch_max(now, Ordering::SeqCst);
        entered_c.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(450));
        active_c.fetch_sub(1, Ordering::SeqCst);
        Some(texts.iter().map(|_| vec![1.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions]).collect())
    });
    let t1 = Instant::now();
    let w_inf = wake(&ctx_inf, &cfg_inf, "rpc-w2-inf-1");
    assert!(t1.elapsed() < Duration::from_millis(430));
    assert!(w_inf.text.contains("层级材料戊"));
    assert_eq!(w_inf.recall_path, her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::DeadlineExceeded));
    if entered.load(Ordering::SeqCst) {
        let w_busy = wake(&ctx_inf, &cfg_inf, "rpc-w2-inf-2");
        assert!(matches!(
            w_busy.recall_path,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Busy | her_memory::DenseFallbackReason::DeadlineExceeded)
        ));
    }
    std::thread::sleep(Duration::from_millis(260));
    assert_eq!(peak.load(Ordering::SeqCst), 1, "bounded worker peak concurrency must stay 1");
    drop(_stalled_inf);

    // 3. Held restore-writers.lock exclusive >300ms yields RecallPath::SparseTimeout promptly.
    let (_root_rg, ctx_rg, mut cfg_rg) = layered_wake_fixture("w2-restore-gate", true);
    cfg_rg.as_object_mut().unwrap().remove("ownerQQ");
    let lock_path = ctx_rg
        .resolve_path(
            crate::runtime::RuntimeArea::Data,
            "locks/restore-writers.lock",
            crate::runtime::PathIntent::WriteFile,
        )
        .unwrap();
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let gate = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).unwrap();
    gate.lock().unwrap();
    let t2 = Instant::now();
    let w_rg = wake(&ctx_rg, &cfg_rg, "rpc-w2-rg");
    assert!(t2.elapsed() < Duration::from_millis(430), "held restore lock blocked wake: {:?}", t2.elapsed());
    assert_eq!(w_rg.recall_path, her_memory::RecallPath::SparseTimeout);
    gate.unlock().unwrap();

    // 4. rotate_incarnation between sparse snapshot and hybrid completion rejects stale snapshot.
    let (_root_inc, ctx_inc, _cfg_inc) = layered_wake_fixture("w2-incarnation", true);
    let store = crate::memory::open_store(&ctx_inc, &cfg_inf).unwrap();
    let snapshot = her_memory::prepare_sparse_snapshot(
        &store.for_reader(KEY),
        lexical,
        5,
        &[],
        &her_memory::RecallConfig::default(),
        true,
    )
    .unwrap();
    let conn = crate::memory::open_ready_for_runtime(&ctx_inc).unwrap();
    her_memory::rotate_incarnation(&conn).unwrap();
    let hybrid_after = her_memory::complete_hybrid_from_snapshot(
        &store.for_reader(KEY),
        &snapshot,
        &vec![0u8; her_memory::MULTILINGUAL_E5_SMALL.dimensions * std::mem::size_of::<f32>()],
        &her_memory::MULTILINGUAL_E5_SMALL.fingerprint(),
        5,
        &her_memory::RecallConfig::default(),
    )
    .unwrap();
    assert!(matches!(hybrid_after, Err(her_memory::DenseFallbackReason::SnapshotChanged)));
}

#[test]
fn w2_wake_sparse_timeout_and_sparse_unavailable_are_distinct() {
    let (_root, context, mut cfg) = layered_wake_fixture("w2-sparse-unavail", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    std::fs::write(
        context.resolve_path(RuntimeArea::Memory, "memory.db", crate::runtime::PathIntent::WriteFile).unwrap(),
        b"corrupt non-sqlite bytes",
    )
    .unwrap();
    let w = wake(&context, &cfg, "rpc-w2-corrupt");
    assert_eq!(w.recall_path, her_memory::RecallPath::SparseUnavailable);
}
