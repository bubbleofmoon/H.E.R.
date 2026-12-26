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
            summary: "层级印象丙 COLD_BERRY WARM_BERRY",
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

fn count_wake_reads<T>(render: impl FnOnce() -> T) -> (T, impl Fn(&str) -> usize) {
    use crate::runtime::OPTIONAL_TEXT_READS;
    OPTIONAL_TEXT_READS.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
    let output = render();
    let paths = OPTIONAL_TEXT_READS.with(|trace| trace.take().unwrap());
    (output, move |file: &str| {
        paths.iter().filter(|path| path.as_str() == file).count()
    })
}

#[test]
fn w2_wake_paired_clock_is_the_selected_replay_time_in_both_arms() {
    let (_root, mut context, cfg) = layered_wake_fixture("paired-clock", true);
    let reference = 1_700_000_000_000;
    let clock = crate::prompt::clock_line(&cfg, reference);
    for dense in [false, true] {
        context.shadow = Some(std::sync::Arc::new(
            crate::eval::shadow::ShadowCapture::new_for_test(
                reference,
                dense,
                None,
                None,
                her_memory::RecallConfig::default(),
            ),
        ));
        let wake = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
            context: &context,
            cfg: &cfg,
            key: KEY,
            reason: "atMention",
            prebuilt: "",
            conversation: None,
            include_token: false,
            redact_model_view: true,
            snapshot: &crate::briefing::InMemoryWakeSnapshot::empty(),
            recall_store: None,
        }).unwrap();
        assert!(wake.text.contains(&clock), "paired prompt used host time");
    }
}

#[test]
fn w2_mandatory_inputs_one_persona_read_and_fresh_generation_check() {
    use sha2::{Digest, Sha256};
    let (_root, context, mut cfg) = layered_wake_fixture("persona input", true);
    cfg["memory"]["layers"] = json!({"identityTokens": 10});
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["隐名"]);
    let core = "完整人设。".repeat(6);
    let mut library = json!({
        "format":1, "nextId":2, "default":"p1", "overrides":{},
        "personas":{"p1":{"activeVersion":1,"versions":[
            {"version":1,"approved":true,"name":" 小云 ","core":core,"compact":" 精简。 ","names":["云朵","隐名"]},
            {"version":2,"approved":false,"name":"旧名","core":"忽略","compact":"忽略"}
        ]}}
    });
    context
        .write_atomic(
            RuntimeArea::Data,
            "personas.json",
            library.to_string().as_bytes(),
        )
        .unwrap();
    let (first, count) = count_wake_reads(|| wake(&context, &cfg, "persona-shared"));
    let raw = json!(["p1", " 小云 ", core, " 精简。 "]);
    assert_eq!(
        first.record["persona"],
        format!("{:x}", Sha256::digest(raw.to_string()))
    );
    assert!(first.text.contains("【人设】小云\n精简。"));
    assert!(first.text.contains("云朵、【已隐藏】") && !first.text.contains("隐名"));
    assert!(!first.text.contains("忽略"));
    let writer = context.clone();
    crate::prompt::AFTER_SECTIONS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            library["personas"]["p1"]["versions"][0]["compact"] = json!("换版。");
            writer
                .write_atomic(
                    RuntimeArea::Data,
                    "personas.json",
                    library.to_string().as_bytes(),
                )
                .unwrap();
        }));
    });
    let changed = crate::prompt::prepare_test_wake(
        &context,
        &cfg,
        KEY,
        "sid-18",
        "epoch-18",
        "atMention",
        "persona-changed",
        "",
    )
    .unwrap_err();
    assert_eq!(changed, crate::briefing::WAKE_BRIEFING_CHANGED);
    assert_eq!(
        count("personas.json"),
        2,
        "one persona snapshot for generation, compact and names plus one fresh publication check"
    );
}

#[test]
fn w2_mandatory_inputs_behaviour_checks_credentials_once_per_render() {
    use crate::settings::REDACTION_DEADLINES;
    let (_root, context, mut cfg) = layered_wake_fixture("behaviour input", true);
    cfg["prompts"]["behaviour"] = json!({
        "notAClerk":"自然聊天。", "proactive":"适时提问。", "groupConduct":"听完再说。", "repeat":"避免重复。"
    });
    cfg["socialV2"]["sticker"]["enabled"] = json!(false);
    REDACTION_DEADLINES.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
    let started = std::time::Instant::now();
    let shown = wake(&context, &cfg, "first-behaviour");
    let reads = REDACTION_DEADLINES.with(|trace| trace.take().unwrap());
    assert!(shown
        .text
        .contains("自然聊天。\n\n适时提问。\n\n听完再说。\n\n避免重复。\n\n"));
    context
        .write_atomic(
            RuntimeArea::Config,
            "harness-api-key",
            "避免重复。".as_bytes(),
        )
        .unwrap();
    let next = wake(&context, &cfg, "second-behaviour");
    assert!(!next.text.contains("避免重复。") && next.text.contains(crate::prompt_text::REPEAT));
    assert_eq!(
        reads.len(),
        2,
        "one history read and one shared behaviour credential read"
    );
    assert!(reads.iter().all(
        |d| d.is_some_and(|dl| dl > started && dl <= started + crate::briefing::WAKE_RECALL_BUDGET)
    ));
}

#[test]
fn w2_mandatory_inputs_audit_uses_current_credentials_and_original_deadline() {
    use crate::settings::{PROMPT_AUDIT_DEADLINE, REDACTION_DEADLINES};
    let (_root, context, mut cfg) = layered_wake_fixture("behaviour audit", true);
    for text in ["先前安全句。", "后来变成凭据。"] {
        crate::settings::apply(
            &context,
            "prompt.repeat",
            &json!(text),
            "administrator",
            "console",
        )
        .unwrap();
    }
    cfg["socialV2"]["sticker"]["enabled"] = json!(false);
    cfg["prompts"]["behaviour"]["repeat"] = json!("初始拒绝项。");
    context
        .write_atomic(
            RuntimeArea::Config,
            "harness-api-key",
            "初始拒绝项。".as_bytes(),
        )
        .unwrap();
    let writer = context.clone();
    crate::prompt_text::BEFORE_PROMPT_AUDIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            writer
                .write_atomic(
                    RuntimeArea::Config,
                    "harness-api-key",
                    "后来变成凭据。".as_bytes(),
                )
                .unwrap();
        }));
    });
    REDACTION_DEADLINES.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
    PROMPT_AUDIT_DEADLINE.with(|observed| observed.set(None));
    let rendered = wake(&context, &cfg, "rotated-before-audit");
    let reads = REDACTION_DEADLINES.with(|trace| trace.take().unwrap());
    let audit = PROMPT_AUDIT_DEADLINE.with(|observed| observed.take());
    assert!(
        !rendered.text.contains("后来变成凭据。"),
        "audit accepted a newly active credential"
    );
    assert!(rendered.text.contains("先前安全句。") && !rendered.text.contains("初始拒绝项。"));
    assert!(
        audit.is_some() && reads.get(1) == Some(&audit),
        "audit extended the original Wake deadline"
    );
}

#[test]
fn w2_mandatory_inputs_audit_rechecks_earlier_and_later_rules_in_one_refresh() {
    use crate::settings::{PROMPT_AUDIT_DEADLINE, REDACTION_DEADLINES};
    let (_root, context, mut cfg) = layered_wake_fixture("whole prompt audit", true);
    crate::settings::apply(
        &context,
        "prompt.repeat",
        &json!("旧版可用句。"),
        "administrator",
        "console",
    )
    .unwrap();
    crate::sticker::save_for_runtime(&context, &[json!({"id":"fern","desc":"蕨叶"})]).unwrap();
    cfg["socialV2"]["sticker"] = json!({"enabled":true,"includeInPrompt":true});
    cfg["prompts"]["stickers"] = json!({"strategy":"表情先选轮换新词。","soften":"温和一点。"});
    cfg["prompts"]["behaviour"] = json!({
        "notAClerk":"前段轮换新词。","proactive":"第一处轮换旧词。",
        "groupConduct":"后段轮换新词。","repeat":"第二处轮换旧词。"
    });
    let (ordinary, initial) = count_wake_reads(|| wake(&context, &cfg, "normal-rules"));
    for marker in [
        "表情先选轮换新词",
        "前段轮换新词",
        "后段轮换新词",
        "第一处轮换旧词",
        "第二处轮换旧词",
    ] {
        assert!(
            ordinary.text.contains(marker),
            "the control did not render a configured sibling"
        );
    }
    context
        .write_atomic(
            RuntimeArea::Config,
            "harness-api-key",
            "轮换旧词".as_bytes(),
        )
        .unwrap();
    let writer = context.clone();
    crate::prompt_text::BEFORE_PROMPT_AUDIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            writer
                .write_atomic(
                    RuntimeArea::Config,
                    "harness-api-key",
                    "轮换新词".as_bytes(),
                )
                .unwrap();
        }));
    });
    REDACTION_DEADLINES.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
    PROMPT_AUDIT_DEADLINE.with(|observed| observed.set(None));
    let (checked, after) = count_wake_reads(|| wake(&context, &cfg, "rotated-rules"));
    let deadlines = REDACTION_DEADLINES.with(|trace| trace.take().unwrap());
    let audit = PROMPT_AUDIT_DEADLINE.with(|observed| observed.take());
    assert!(
        !checked.text.contains("轮换新词"),
        "a sibling retained a credential rotated during audit"
    );
    assert!(!checked.text.contains("轮换旧词"));
    assert!(
        checked.text.contains("旧版可用句。")
            && checked.text.contains("温和一点。")
            && checked.text.contains("蕨叶")
    );
    assert!(audit.is_some() && deadlines.get(1) == Some(&audit));
    assert_eq!(
        after("harness-api-key"),
        initial("harness-api-key") + 1,
        "two denied rules must share exactly one fresh audit read"
    );
}

#[test]
fn w2_mandatory_inputs_disabled_stickers_skip_wake_io_only() {
    let (_root, context, mut cfg) = layered_wake_fixture("sticker input gate", true);
    crate::sticker::save_for_runtime(&context, &[json!({"id":"leaf","desc":"叶子"})]).unwrap();
    for (enabled, include) in [(false, true), (true, false)] {
        cfg["socialV2"]["sticker"] = json!({"enabled":enabled,"includeInPrompt":include});
        let (block, count) =
            count_wake_reads(|| crate::prompt::sticker_line_with_view(&context, &cfg, &cfg));
        assert!(block.is_empty());
        let (active, included, total, text, strategy) =
            crate::prompt::sticker_parts_with_view(&context, &cfg, &cfg);
        assert_eq!((active, included, total), (enabled, include, 1));
        assert_eq!(text.contains("叶子"), include);
        assert_eq!(
            strategy,
            if include {
                crate::prompt_text::STICKER_STRATEGY
            } else {
                ""
            }
        );
        assert_eq!(
            count("stickers.json"),
            0,
            "omitted wake sticker section read its library"
        );
        assert_eq!(
            count("harness-api-key"),
            0,
            "omitted wake sticker section read credentials"
        );
    }
}

#[test]
fn w2_mandatory_inputs_enabled_stickers_render_strategy_once() {
    let (_root, context, mut cfg) = layered_wake_fixture("sticker input strategy", true);
    crate::sticker::save_for_runtime(&context, &[json!({"id":"leaf","desc":"叶子隐名"})]).unwrap();
    cfg["socialV2"]["sticker"] = json!({"enabled":true,"includeInPrompt":true});
    cfg["socialV2"]["context"]["stripFromModelText"] = json!(["隐名"]);
    cfg["prompts"]["stickers"] = json!({"strategy":"适时发送。","soften":"留意语气。"});
    let (block, count) =
        count_wake_reads(|| crate::prompt::sticker_line_with_view(&context, &cfg, &cfg));
    assert!(block.starts_with("适时发送。\n留意语气。\n"));
    assert!(block.contains("叶子【已隐藏】") && !block.contains("隐名"));
    assert_eq!(count("stickers.json"), 1);
    assert!(
        (1..=2).contains(&count("harness-api-key")),
        "one strategy and one softening rule, no duplicate strategy read"
    );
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
fn w2_material_keeps_exact_fit_before_optional_hint() {
    let (_root, context, mut cfg) = layered_wake_fixture("material exact fit", true);
    let baseline = wake(&context, &cfg, "material-baseline");
    assert_eq!(baseline.recalled.len(), 1);
    assert!(!baseline.recall_block.contains("【记忆索引】"));
    let exact = crate::briefing::estimate_tokens(&baseline.recall_block);
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    crate::memory::write_memory(
        &conn,
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: KEY,
            scope: "group",
            kind: "fact",
            subject: Some("额外词条"),
            content: "与当前消息无关的记录",
            tags: None,
            source: "fixture",
            importance: 0.5,
        },
    )
    .unwrap();
    drop(conn);
    assert!(wake(&context, &cfg, "material-hint")
        .recall_block
        .contains("【记忆索引】"));

    cfg["memory"]["layers"] = json!({"materialTokens": exact});
    let fitted = wake(&context, &cfg, "material-exact");
    assert_eq!(
        fitted.recalled, baseline.recalled,
        "the optional hint displaced a fitting hit"
    );
    assert_eq!(fitted.recall_block, baseline.recall_block);
    let started = std::time::Instant::now();
    let chat = crate::briefing::build_chatonly_material(
        &context,
        &cfg,
        KEY,
        &crate::social_state::generation("epoch-18"),
        &Default::default(),
        &crate::chat::Prompt::from("deepseek-v4.1-flash v0.2.1"),
        started,
    );
    let chat = crate::briefing::WakeRecallOutcome::finish_chatonly(&context, started, Ok(chat));
    assert_eq!(chat.recalled, baseline.recalled);
    assert_eq!(chat.recall_block, baseline.recall_block);
    cfg["memory"]["layers"]["materialTokens"] = json!(exact - 1);
    let cut = wake(&context, &cfg, "material-short");
    assert!(cut.recalled.is_empty() && cut.recall_block.is_empty());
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
fn w2_wake_voice_permission_is_bounded_and_never_inherits_a_broken_override() {
    let (_root, context, mut cfg) = layered_wake_fixture("bounded voice permission", true);
    cfg["socialV2"]["voice"] = json!({"enabled":true,"tts":{"enabled":true}});
    cfg["socialV2"]["tools"]["sendVoice"] = json!(true);
    crate::settings::apply_conversation(
        &context,
        KEY,
        "conversation.voiceTts",
        &json!(true),
        "fixture",
        "console",
    )
    .unwrap();
    assert!(wake(&context, &cfg, "voice-live")
        .text
        .contains("qq_say_voice"));
    let db = rusqlite::Connection::open(context.data_dir().join("settings.db")).unwrap();
    assert_eq!(db.execute("UPDATE conversation_settings SET value='42' WHERE conversation=?1 AND key='conversation.voiceTts'",[KEY]).unwrap(),1);
    assert!(
        !wake(&context, &cfg, "voice-invalid")
            .text
            .contains("【本地语音合成】"),
        "an unreadable override inherited the global voice permission"
    );
}

#[test]
fn w2_wake_voice_permission_does_not_wait_for_the_ordinary_settings_reader() {
    let (_root, context, mut cfg) = layered_wake_fixture("busy voice permission", true);
    cfg["socialV2"]["voice"] = json!({"enabled":true,"tts":{"enabled":true}});
    cfg["socialV2"]["tools"]["sendVoice"] = json!(true);
    crate::settings::apply_conversation(
        &context,
        KEY,
        "conversation.voiceTts",
        &json!(true),
        "fixture",
        "console",
    )
    .unwrap();
    assert!(
        crate::prompt::voice_tts_line_with_runtime(&context, &cfg, KEY).contains("qq_say_voice")
    );
    let db = rusqlite::Connection::open(context.data_dir().join("settings.db")).unwrap();
    db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    let started = std::time::Instant::now();
    let line =
        crate::prompt::voice_tts_line_with_runtime(&context.without_read_retries(), &cfg, KEY);
    let elapsed = started.elapsed();
    db.execute_batch("ROLLBACK").unwrap();
    assert!(
        elapsed <= crate::briefing::WAKE_RECALL_BUDGET,
        "voice lookup took {elapsed:?}"
    );
    assert!(line.is_empty());
}

#[test]
fn single_pass_blacklist_keeps_one_consistent_view_across_sections_and_snapshot() {
    let (_root, context, mut cfg) = layered_wake_fixture("single pass blacklist", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    context
        .write_atomic(
            RuntimeArea::Config,
            "model-text-blacklist.json",
            br#"{"strip":["COLD_BERRY"]}"#,
        )
        .unwrap();
    let mut state = context.read_social_state().unwrap();
    state["conversations"][KEY]["unread"] = json!([{
        "seq": 1,
        "sender": "甲",
        "userId": "1001",
        "text": "COLD_BERRY and WARM_BERRY",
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
                    br#"{"strip":["WARM_BERRY"]}"#,
                )
                .unwrap();
        }))
    });
    let rendered = wake(&context, &cfg, "rpc-single-pass-blacklist");

    let memory = section(&rendered.text, "impressions");
    assert!(
        !memory.contains("COLD_BERRY") && memory.contains("【已隐藏】 WARM_BERRY"),
        "sections used the initial blacklist: {memory}"
    );
    let (_, snapshot) = rendered.text.rsplit_once("【本次消息快照】\n").unwrap();
    let (packet, _) = snapshot.split_once('\n').unwrap();
    let packet: Value = serde_json::from_str(packet).unwrap();
    assert_eq!(
        packet["messages"][0]["text"], "【已隐藏】 and WARM_BERRY",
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

#[cfg(windows)]
#[test]
fn w2_wake_file_conflicts_do_not_restart_the_budget() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    let (_root, context, cfg) = layered_wake_fixture("bounded file reads", true);
    let conv = crate::conversation_state::ConversationState::for_runtime(&context)
        .read(KEY)
        .unwrap()
        .unwrap();
    context
        .write_atomic(RuntimeArea::Data, "console-token", b"synthetic-credential")
        .unwrap();
    let mut late = Vec::new();
    for leaf in [
        "console-token",
        "social-v2.json",
        "identity.json",
        "initial-prompts.json",
    ] {
        let gate = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(context.data_dir().join(leaf))
            .unwrap();
        let started = Instant::now();
        let preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
            context: &context,
            cfg: &cfg,
            key: KEY,
            reason: "atMention",
            prebuilt: "",
            conversation: Some(&conv),
            include_token: false,
            redact_model_view: true,
            snapshot: &crate::briefing::InMemoryWakeSnapshot::empty(),
            recall_store: None,
        })
        .unwrap();
        let elapsed = started.elapsed();
        drop(gate);
        eprintln!(
            "locked={leaf} elapsed={elapsed:?} path={:?}",
            preview.recall_path
        );
        if elapsed > Duration::from_millis(250) {
            late.push(leaf);
        }
        if matches!(leaf, "console-token" | "social-v2.json") {
            assert!(preview.recalled.is_empty() && !preview.history_slot.present);
            assert!(matches!(
                preview.recall_path,
                her_memory::RecallPath::SparseTimeout | her_memory::RecallPath::SparseUnavailable
            ));
        }
    }
    assert!(
        late.is_empty(),
        "file reads acquired another wait allowance: {late:?}"
    );
}

#[test]
fn w2_wake_ignores_locked_blacklist_diagnostics() {
    use std::time::{Duration, Instant};
    let (_root, context, cfg) = layered_wake_fixture("wake diagnostic lock", true);
    let gate = context
        .open_locked_file(RuntimeArea::Data, "locks/model-text-blacklist.lock")
        .unwrap();
    let started = Instant::now();
    let live = wake(&context, &cfg, "locked-blacklist");
    let live_elapsed = started.elapsed();
    let started = Instant::now();
    let chat = crate::briefing::build_chatonly_material(
        &context,
        &cfg,
        KEY,
        &crate::social_state::generation("epoch-18"),
        &Default::default(),
        &crate::chat::Prompt::from("deepseek-v4.1-flash v0.2.1"),
        started,
    );
    let chat = crate::briefing::WakeRecallOutcome::finish_chatonly(&context, started, Ok(chat));
    let chat_elapsed = started.elapsed();
    drop(gate);
    eprintln!("diagnostic lock live={live_elapsed:?} chat={chat_elapsed:?}");
    assert!(
        live_elapsed <= Duration::from_millis(250),
        "live waited on diagnostic state"
    );
    assert!(
        chat_elapsed <= Duration::from_millis(250),
        "ChatOnly waited on diagnostic state"
    );
    assert_eq!(live.recalled, [1]);
    assert_eq!(chat.recalled, [1]);
}

#[test]
fn w2_read_only_wake_does_not_create_or_upgrade_memory() {
    for preview in [true, false] {
        for enabled in [true, false] {
            for legacy in [false, true] {
                let (_root, context) = card_wake_fixture("read only wake", "fixture-console-token");
                let cfg = json!({"memory":{"enabled": enabled}});
                let shared = crate::harness::TurnMemoryStore::new();
                let conv = crate::conversation_state::Conversation::from_value(&json!({
                    "unread":[{"seq":1,"text":"synthetic query","sender":"speaker"}]
                }))
                .unwrap();
                if legacy {
                    drop(initialize_fixture_memory_database(&context));
                }
                let path = crate::memory::db_path_for_runtime(&context).unwrap();
                let before = legacy.then(|| std::fs::read(&path).unwrap());
                let (ids, path_taken) = if preview {
                    let wake =
                        crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
                            context: &context,
                            cfg: &cfg,
                            key: KEY,
                            reason: "atMention",
                            prebuilt: "",
                            conversation: Some(&conv),
                            include_token: false,
                            redact_model_view: true,
                            snapshot: &crate::briefing::InMemoryWakeSnapshot::empty(),
                            recall_store: Some(&shared),
                        })
                        .unwrap();
                    (wake.recalled, wake.recall_path)
                } else {
                    let started = std::time::Instant::now();
                    let chat = crate::briefing::build_chatonly_material(
                        &context,
                        &cfg,
                        KEY,
                        "epoch",
                        &conv,
                        &crate::chat::Prompt::from("synthetic query"),
                        started,
                    );
                    let chat = crate::briefing::WakeRecallOutcome::finish_chatonly(
                        &context, started, Ok(chat),
                    );
                    (chat.recalled, chat.recall_path)
                };
                let case = format!("preview={preview}, enabled={enabled}, legacy={legacy}");
                assert_eq!(
                    path.try_exists().unwrap(),
                    legacy,
                    "created memory.db for {case}"
                );
                if let Some(bytes) = before {
                    assert!(
                        std::fs::read(&path).unwrap() == bytes,
                        "upgraded memory.db for {case}"
                    );
                }
                assert!(ids.is_empty(), "{case}");
                if enabled && legacy {
                    assert_eq!(
                        path_taken,
                        her_memory::RecallPath::SparseUnavailable,
                        "{case}"
                    );
                }
            }
        }
    }
}

#[test]
fn w2_read_only_wake_projects_overdue_affinity_without_persisting_decay() {
    let (_root, context, cfg) = layered_wake_fixture("preview overdue affinity", true);
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    conn.execute(
        "INSERT INTO person_affinity VALUES('1001', ?1, 82, 0, 3, 1, 2, 3)",
        [KEY],
    )
    .unwrap();
    let shared = crate::harness::TurnMemoryStore::new();
    let preview = crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
        context: &context,
        cfg: &cfg,
        key: KEY,
        reason: "proactiveCheck",
        prebuilt: "",
        conversation: None,
        include_token: false,
        redact_model_view: true,
        snapshot: &crate::briefing::InMemoryWakeSnapshot::empty(),
        recall_store: Some(&shared),
    })
    .unwrap();
    assert!(section(&preview.text, "impressions").contains("50/100"));
    let state: (i64, i64, i64) = conn
        .query_row(
            "SELECT score, version, (SELECT count(*) FROM person_affinity_updates)
         FROM person_affinity WHERE canonical_scope=?1 AND person_id='1001'",
            [KEY],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, (82, 3, 0), "preview persisted passive decay");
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
        .commit_test_wake_briefing(&cfg, KEY, &epoch, "t-prev-1", &w1, record)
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

fn interrupt_wake_scan(delay: std::time::Duration) -> std::time::Duration {
    let scan = rusqlite::Connection::open_in_memory().unwrap();
    let began = std::time::Instant::now();
    let guard = her_memory::SqlDeadlineGuard::arm(&scan, began + delay).unwrap();
    let error = scan
        .query_row(
            "WITH RECURSIVE load(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM load)
             SELECT sum(n) FROM load",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    assert!(guard.finish());
    began.elapsed()
}

fn mimic_handoff_fixture(
    label: &str,
    stall: std::time::Duration,
) -> (
    FixtureRoot,
    RuntimeContext,
    Value,
    crate::turn_ledger::Recorder,
    std::thread::JoinHandle<(std::time::Instant, std::time::Duration, std::time::Instant)>,
) {
    use std::time::{Duration, Instant};

    let (root, context, mut cfg) = layered_wake_fixture(label, true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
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
    let cap = crate::wake::turn_budget(&cfg).hard_cap_ms;
    turn.set_budget(now, now + cap, cap, now + cap).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let context = context.with_console_port(listener.local_addr().unwrap().port());
    let served = context.clone();
    let served_cfg = context.load_config().unwrap();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stream = runtime.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .expect("missing mandatory snapshot request")
                .unwrap();
            socket.into_std().unwrap()
        });
        stream.set_nonblocking(false).unwrap();
        let requested = Instant::now();
        let stalled = if stall.is_zero() {
            Duration::ZERO
        } else {
            interrupt_wake_scan(stall)
        };
        let released = Instant::now();
        handle_conn(
            stream,
            served_cfg,
            served,
            std::sync::Arc::new(std::sync::Mutex::new(true)),
        );
        (requested, stalled, released)
    });
    (root, context, cfg, turn, server)
}

#[test]
fn w2_wake_chatonly_saturation_drops_the_queued_read() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let (_root, context, cfg) = layered_wake_fixture("chatonly saturated pool", true);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (occupied, entered) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let blocker = runtime.spawn_blocking(move || {
        occupied.send(()).unwrap();
        held.recv_timeout(Duration::from_millis(600)).is_ok()
    });
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let probe = crate::memory::install_open_probe(&context);
    let started = Instant::now();
    let result = runtime.block_on(crate::briefing::chatonly_recall(
        context.clone(),
        cfg,
        KEY.into(),
        crate::social_state::generation("epoch-18"),
        crate::chat::Prompt::from("deepseek-v4.1-flash v0.2.1"),
        started,
    ));
    let recall = crate::briefing::WakeRecallOutcome::finish_chatonly(&context, started, result);
    let elapsed = started.elapsed();
    let _ = release.send(());
    let released_by_caller = runtime.block_on(blocker).unwrap();
    drop(runtime);
    assert!(
        released_by_caller && elapsed <= crate::briefing::WAKE_RECALL_BUDGET,
        "ChatOnly waited {elapsed:?} for worker capacity"
    );
    assert_eq!(recall.recall_path, her_memory::RecallPath::SparseTimeout);
    assert!(recall.recalled.is_empty() && !recall.wake_deadline_exceeded);
    assert_eq!(probe.opens(), 0);
}

#[test]
fn w2_wake_mimic_saturated_pool_returns_timeout_before_mandatory_worker_retires() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let (_root, context, cfg, turn, server) =
        mimic_handoff_fixture("saturated wake pool", Duration::ZERO);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (occupied, entered) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let blocker = runtime.spawn_blocking(move || {
        occupied.send(()).unwrap();
        held.recv_timeout(Duration::from_millis(600)).is_ok()
    });
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    let mut received = None;
    let result = runtime.block_on(crate::briefing::observe_mimic_handoff(
        context,
        cfg,
        KEY,
        "epoch-18",
        turn.id.clone(),
        started,
        || {},
        |ids, _, nanos| {
            received = Some((started.elapsed(), ids.to_vec(), Duration::from_nanos(nanos)));
            let _ = release.send(());
        },
    ));
    let settled = started.elapsed();
    let released_by_caller = runtime.block_on(blocker).unwrap();
    server.join().unwrap();
    turn.end("completed", "bounded worker saturation").unwrap();
    let (wake, record) = result.unwrap();
    let (elapsed, ids, observed) = received.unwrap();
    eprintln!(
        "mimic pool saturation observed={observed:?} returned={elapsed:?} settled={settled:?}"
    );
    assert!(
        released_by_caller && elapsed <= crate::briefing::WAKE_RECALL_BUDGET,
        "Mimic waited for the blocking pool before reporting failure"
    );
    assert!(observed > Duration::ZERO && observed <= elapsed && elapsed < settled);
    assert_eq!(wake.wake_elapsed_ns, observed.as_nanos() as u64);
    assert_eq!(wake.recall_path, her_memory::RecallPath::SparseTimeout);
    assert!(ids.is_empty() && wake.recalled.is_empty() && wake.material_span.is_none());
    assert!(wake.has_snapshot);
    assert!(
        record.is_none(),
        "a late worker cannot replace an unverified plan"
    );
}

#[tokio::test]
async fn w2_wake_mimic_caller_receives_fitted_sparse_before_delayed_loopback() {
    use std::time::{Duration, Instant};

    let (_root, context, cfg, turn, server) =
        mimic_handoff_fixture("slow snapshot handoff", Duration::from_millis(300));
    let started = Instant::now();
    let mut received = None;
    let result = crate::briefing::observe_mimic_handoff(
        context,
        cfg,
        KEY,
        "epoch-18",
        turn.id.clone(),
        started,
        || {},
        |ids, fitted, nanos| {
            received = Some((
                Instant::now(),
                ids.to_vec(),
                fitted,
                Duration::from_nanos(nanos),
            ));
        },
    )
    .await;
    let settled = started.elapsed();
    let (requested, stalled, released) = server.join().unwrap();
    turn.end("completed", "loopback handoff").unwrap();
    let (wake, record) = result.unwrap();
    let (ready, ids, fitted, observed) = received.unwrap();
    let elapsed = ready.duration_since(started);
    eprintln!(
        "mimic sparse observed={observed:?} returned={elapsed:?} request={:?} stalled={stalled:?} settled={settled:?}",
        requested.duration_since(started)
    );
    assert!(stalled > crate::briefing::WAKE_RECALL_BUDGET);
    assert!(
        ready < released && elapsed <= crate::briefing::WAKE_RECALL_BUDGET,
        "the caller was blocked on the mandatory loopback snapshot for {elapsed:?}"
    );
    assert!(observed > Duration::ZERO && observed <= elapsed);
    assert_eq!(ids, [1]);
    assert!(fitted && !wake.wake_deadline_exceeded);
    assert!(wake.has_snapshot && wake.text.contains("【本次消息快照】"));
    assert!(!wake.text.contains("epoch-18"));
    assert_eq!(wake.recalled, ids);
    let record = record.unwrap();
    assert_eq!(record["pending"]["recalled"], json!([1]));
    assert_eq!(record["pending"]["rpcId"], turn.id);
    assert!(record["installed"].is_null());
}

#[tokio::test]
async fn w2_wake_mimic_late_caller_cannot_publish_a_ready_worker_selection() {
    use std::time::{Duration, Instant};

    let (_root, context, cfg, turn, server) =
        mimic_handoff_fixture("late worker handoff", Duration::ZERO);
    let started = Instant::now();
    let mut received = None;
    let mut blocked = Duration::ZERO;
    let result = crate::briefing::observe_mimic_handoff(
        context,
        cfg,
        KEY,
        "epoch-18",
        turn.id.clone(),
        started,
        || blocked = interrupt_wake_scan(Duration::from_millis(260)),
        |ids, _, nanos| {
            received = Some((started.elapsed(), ids.to_vec(), Duration::from_nanos(nanos)))
        },
    )
    .await;
    server.join().unwrap();
    turn.end("completed", "late receive").unwrap();
    let (wake, record) = result.unwrap();
    let (elapsed, ids, observed) = received.unwrap();
    eprintln!(
        "mimic worker receive blocked={blocked:?} observed={observed:?} returned={elapsed:?}"
    );
    assert!(
        observed >= blocked && observed <= elapsed && wake.wake_deadline_exceeded,
        "worker handoff delay is missing from the deadline"
    );
    assert_eq!(wake.recall_path, her_memory::RecallPath::SparseTimeout);
    assert!(ids.is_empty() && wake.recalled.is_empty() && wake.recall_block.is_empty());
    assert!(wake.material_span.is_none() && !wake.text.contains("层级材料戊"));
    assert!(wake.has_snapshot);
    assert_eq!(record.unwrap()["pending"]["recalled"], json!([]));
}

#[test]
fn w2_wake_late_snapshot_preserves_ready_material_in_both_views_only() {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    struct LateSnapshot(Cell<Option<(Instant, Duration)>>);
    impl crate::briefing::WakeSnapshot for LateSnapshot {
        fn fetch(&self, _: &str, _: &str, _: &str) -> Result<Option<Value>, String> {
            let began = Instant::now();
            let stalled = interrupt_wake_scan(Duration::from_millis(260));
            self.0.set(Some((began, stalled)));
            Ok(Some(
                json!({"messages": [{"seq": 1, "text": "snapshot-orchard"}]}),
            ))
        }
    }

    let (_root, context, cfg) = layered_wake_fixture("late mandatory snapshot", true);
    let first = wake(&context, &cfg, "first");
    assert_eq!(first.recalled, [1]);
    let mut record = first.record;
    assert!(crate::briefing_delivery::delivered(&mut record, "first", 1));
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    let next = crate::memory::write_memory(
        &conn,
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: KEY,
            scope: "group",
            kind: "fact",
            subject: None,
            content: "deepseek-v4.1-flash v0.2.1 second-orchard",
            tags: None,
            source: "fixture",
            importance: 1.0,
        },
    )
    .unwrap();
    drop(conn);
    let assemble = |snapshot: &dyn crate::briefing::WakeSnapshot| {
        crate::briefing::assemble_wake(
            &crate::briefing::WakeRequest {
                context: &context,
                cfg: &cfg,
                key: KEY,
                sid: "sid-18",
                alert_epoch: "epoch-18",
                token: "epoch-18",
                turn_id: "second",
                receipt_id: "second",
                reason: "atMention",
                prebuilt: "",
                include_token: false,
                snapshot,
                memory_store: None,
            },
            &mut record.clone(),
        )
        .unwrap()
    };
    let ordinary = assemble(&crate::briefing::InMemoryWakeSnapshot::empty());
    assert_eq!(ordinary.recalled, [next]);
    assert!(ordinary
        .full_projection()
        .unwrap()
        .text
        .contains("second-orchard"));

    let snapshot = LateSnapshot(Cell::new(None));
    let start = Instant::now();
    let late = assemble(&snapshot);
    let elapsed = start.elapsed();
    let observed = Duration::from_nanos(late.wake_elapsed_ns);
    let (fetch, stalled) = snapshot.0.get().unwrap();
    let before_fetch = fetch.duration_since(start);
    eprintln!(
        "mimic both views observed={observed:?} before_fetch={before_fetch:?} snapshot={stalled:?} settled={elapsed:?}"
    );
    assert!(stalled > crate::briefing::WAKE_RECALL_BUDGET);
    assert!(
        observed > Duration::ZERO
            && observed <= before_fetch
            && before_fetch <= crate::briefing::WAKE_RECALL_BUDGET,
        "both views must be ready before mandatory snapshot work"
    );
    assert!(elapsed >= before_fetch + stalled && !late.wake_deadline_exceeded);
    assert_eq!(late.recall_path, ordinary.recall_path);
    assert_eq!(late.record["pending"]["recalled"], json!([1, next]));
    assert_eq!(late.recalled, [next]);
    assert_eq!(late.recall_block, ordinary.recall_block);
    let (start, end) = late.material_span.unwrap();
    assert_eq!(&late.text[start..end], late.recall_block);
    let full = late.full_projection().unwrap();
    assert!(full
        .text
        .contains(crate::prompt::BRIEFING_RETRIEVAL_TEXT.trim_end()));
    assert!(full.text.contains("second-orchard") && full.has_material());
    for view in [&late.text, &full.text] {
        assert!(view.contains("snapshot-orchard"));
        assert!(view.find("second-orchard").unwrap() < view.find("snapshot-orchard").unwrap());
    }
}

#[test]
fn w2_audit_rebuild_never_starts_a_second_query() {
    let (_root, context, cfg) = layered_wake_fixture("same generation audit", true);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let _model = crate::memory::install_fixture_embeddings(&context, move |_| {
        observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        None
    });
    let first = wake(&context, &cfg, "audit-first");
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    let model = crate::memory::dense_model_for_wake(&context).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while model.is_busy() {
        assert!(
            std::time::Instant::now() < deadline,
            "first query did not retire"
        );
        std::thread::yield_now();
    }
    let mut record = first.record;
    assert!(crate::briefing_delivery::delivered(
        &mut record,
        "audit-first",
        1
    ));
    let rebuilt = crate::briefing::reassemble_full_for_audit(
        &context,
        &cfg,
        KEY,
        "sid-18",
        "epoch-18",
        "audit-second",
        "atMention",
        "",
        &mut record,
        None,
        "",
        Some(&first.impression_speakers),
    )
    .unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "audit issued another query"
    );
    assert_eq!(record["pending"]["recalled"], json!(first.recalled));
    assert_eq!(rebuilt.generation, first.generation);
    assert!(rebuilt.recalled.is_empty());
}

async fn chat_recall_probe(
    context: &RuntimeContext,
    cfg: &Value,
) -> crate::briefing::WakeRecallOutcome {
    let started = std::time::Instant::now();
    let result = crate::briefing::chatonly_recall(
        context.clone(),
        cfg.clone(),
        KEY.to_owned(),
        crate::social_state::generation("epoch-18"),
        crate::chat::Prompt::from("deepseek-v4.1-flash v0.2.1"),
        started,
    )
    .await;
    crate::briefing::WakeRecallOutcome::finish_chatonly(context, started, result)
}

async fn verify_stalled_dense_reader(mimic: bool) {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    };
    use std::time::{Duration, Instant};

    let (_root, context, mut cfg, server) = if mimic {
        let (root, context, cfg, turn, server) =
            mimic_handoff_fixture("dense reader Mimic", Duration::ZERO);
        (root, context, cfg, Some((turn, server)))
    } else {
        let (root, context, cfg) = layered_wake_fixture("dense reader chat", true);
        (root, context, cfg, None)
    };
    cfg["memory"]["inject"]["relatedTopK"] = json!(2);
    let second = crate::memory::write_memory(
        &crate::memory::open_for_runtime(&context).unwrap(),
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: KEY,
            scope: "group",
            kind: "fact",
            subject: None,
            content: "deepseek-v4.1-flash v0.2.1",
            tags: None,
            source: "fixture",
            importance: 1.0,
        },
    )
    .unwrap();
    let baseline = chat_recall_probe(&context, &cfg).await;
    assert_eq!(baseline.recalled, [second, 1]);

    let (entered, began) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    let mut stall = Some(move || {
        entered.send(Instant::now()).unwrap();
        // The bound also lets the original synchronous implementation retire.
        let _ = hold.recv_timeout(Duration::from_secs(4));
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let submitted = calls.clone();
    let root = context.clone();
    let _fixture = crate::memory::install_fixture_embeddings(&context, move |inputs| {
        submitted.fetch_add(1, Ordering::SeqCst);
        if let Some(stall) = stall.take() {
            // Install after encoding begins. The next actual open is the
            // optional ranking connection, after the initial sparse reader.
            crate::memory::on_next_fixture_open(&root, stall);
        }
        Some(vec![
            vec![1.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions];
            inputs.len()
        ])
    });
    let model = crate::memory::dense_model_for_wake(&context).unwrap();
    let started = Instant::now();
    let (ids, returned, measured, path) = if let Some((turn, server)) = server {
        let mut handoff = None;
        let response = crate::briefing::observe_mimic_handoff(
            context.clone(),
            cfg.clone(),
            KEY,
            "epoch-18",
            turn.id.clone(),
            started,
            || {},
            |ids, fitted, ns| handoff = Some((ids.to_vec(), started.elapsed(), ns, fitted)),
        )
        .await;
        server.join().unwrap();
        turn.end("completed", "dense reader handoff").unwrap();
        let (wake, receipt) = response.unwrap();
        let (ids, elapsed, ns, fitted) = handoff.unwrap();
        assert_eq!(wake.recalled, ids);
        assert!(fitted);
        assert_eq!(receipt.unwrap()["pending"]["recalled"], json!(ids));
        (ids, elapsed, ns, wake.recall_path)
    } else {
        let outcome = chat_recall_probe(&context, &cfg).await;
        (
            outcome.recalled,
            started.elapsed(),
            outcome.wake_elapsed_ns,
            outcome.recall_path,
        )
    };
    let entered = began.try_recv().expect("dense read never began");
    let busy = model.is_busy();
    let mut waiting = Vec::new();
    for _ in 0..2 {
        let result = chat_recall_probe(&context, &cfg).await;
        waiting.push((result.recalled, result.recall_path, result.wake_elapsed_ns));
    }
    let _ = release.send(());
    let bound = Instant::now() + Duration::from_secs(2);
    while model.is_busy() {
        assert!(Instant::now() < bound, "dense reader did not retire");
        std::thread::yield_now();
    }
    eprintln!("dense reader mimic={mimic} started={:?} handoff={returned:?} measured_ns={measured} ids={ids:?} held={busy} subsequent={waiting:?} retired={:?}",
        entered.duration_since(started), started.elapsed());
    assert_eq!(
        ids, baseline.recalled,
        "a stalled optional reader displaced the fitted sparse result"
    );
    assert_eq!(
        path,
        her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::DeadlineExceeded)
    );
    assert!(returned <= crate::briefing::WAKE_RECALL_BUDGET);
    assert!(measured > 0 && Duration::from_nanos(measured) <= returned);
    assert!(
        busy,
        "a late dense reader released its permit before retirement"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a request queued behind the reader"
    );
    for (kept, path, ns) in waiting {
        assert_eq!(kept, baseline.recalled);
        assert_eq!(
            path,
            her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Busy)
        );
        assert!(ns > 0 && Duration::from_nanos(ns) <= crate::briefing::WAKE_RECALL_BUDGET);
    }
    let fresh = chat_recall_probe(&context, &cfg).await;
    assert_eq!(fresh.recalled, baseline.recalled);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn w2_wake_chat_stalled_dense_reader_keeps_the_fitted_sparse_result() {
    verify_stalled_dense_reader(false).await;
}

#[tokio::test]
async fn w2_wake_mimic_stalled_dense_reader_keeps_the_fitted_sparse_result() {
    verify_stalled_dense_reader(true).await;
}

#[test]
fn w2_wake_250ms_isolation_under_stalled_load_inference_restore_busy_and_incarnation() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    };
    use std::time::{Duration, Instant};

    let measure = |context: &RuntimeContext, cfg: &Value, label: &str| {
        let started = Instant::now();
        let result = wake(context, cfg, label);
        let elapsed = started.elapsed();
        eprintln!(
            "{label} elapsed={elapsed:?} measured_ns={} path={:?} ordered_ids={:?}",
            result.wake_elapsed_ns, result.recall_path, result.recalled,
        );
        assert!(
            elapsed <= Duration::from_millis(250),
            "{label} overran: {elapsed:?}"
        );
        assert!(
            result.wake_elapsed_ns > 0 && !result.wake_deadline_exceeded,
            "{label}"
        );
        assert!(Duration::from_nanos(result.wake_elapsed_ns) <= elapsed);
        result
    };

    // Run both stalls against the identical database and the same independent sparse ranking.
    let lexical = "deepseek-v4.1-flash v0.2.1";
    let (_root, context, mut cfg) = layered_wake_fixture("w2-bounded-worker", true);
    cfg.as_object_mut().unwrap().remove("ownerQQ");
    cfg["memory"]["inject"]["relatedTopK"] = json!(2);
    let conn = crate::memory::open_for_runtime(&context).unwrap();
    let later = crate::memory::write_memory(
        &conn,
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: KEY,
            scope: "group",
            kind: "fact",
            subject: None,
            content: lexical,
            tags: None,
            source: "fixture",
            importance: 1.0,
        },
    )
    .unwrap();
    drop(conn);
    let mut sparse_context = context.clone();
    sparse_context.shadow = Some(Arc::new(crate::eval::shadow::ShadowCapture::new_for_test(
        crate::prompt::now_ms(),
        false,
        None,
        None,
        her_memory::RecallConfig::default(),
    )));
    let baseline = measure(&sparse_context, &cfg, "sparse-only");
    assert_eq!(
        baseline.recalled,
        [later, 1],
        "include the later, higher scoring row"
    );

    for phase in ["load", "inference"] {
        let (entered, started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (retired, finished) = mpsc::channel();
        // Only the fixture worker takes this receiver mutex, inside its model
        // callback. The controller signals it without holding any store gate.
        let released = Mutex::new(released);
        let peak = Arc::new(AtomicUsize::new(0));
        let observed = peak.clone();
        let active = AtomicUsize::new(0);
        let stall = move || {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            observed.fetch_max(now, Ordering::SeqCst);
            entered.send(Instant::now()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            active.fetch_sub(1, Ordering::SeqCst);
            retired.send(Instant::now()).unwrap();
        };
        let _fixture = if phase == "load" {
            crate::memory::install_fixture_embedding_loader(&context, move || {
                stall();
                None
            })
        } else {
            crate::memory::install_fixture_embeddings(&context, move |texts| {
                stall();
                Some(vec![
                    vec![1.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions];
                    texts.len()
                ])
            })
        };
        let model = crate::memory::dense_model_for_wake(&context).unwrap();
        let start = Instant::now();
        let first = measure(&context, &cfg, phase);
        let admission = started.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(model.is_busy(), "permit released before {phase} retired");
        assert_eq!(
            first.recall_path,
            her_memory::RecallPath::DenseFallback(
                her_memory::DenseFallbackReason::DeadlineExceeded,
            )
        );
        assert_eq!(first.recalled, baseline.recalled);
        assert_eq!(first.recall_block, baseline.recall_block);
        for attempt in 1..=3 {
            let busy = measure(&context, &cfg, &format!("{phase}-busy-{attempt}"));
            assert_eq!(
                busy.recall_path,
                her_memory::RecallPath::DenseFallback(her_memory::DenseFallbackReason::Busy,)
            );
            assert_eq!(busy.recalled, baseline.recalled);
            assert_eq!(busy.recall_block, baseline.recall_block);
            assert!(model.is_busy());
        }
        release.send(()).unwrap();
        let retirement = finished.recv_timeout(Duration::from_secs(1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while model.is_busy() {
            assert!(Instant::now() < deadline, "{phase} permit never retired");
            std::thread::yield_now();
        }
        assert!(
            started.try_recv().is_err(),
            "a rejected query entered the worker"
        );
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        eprintln!(
            "{phase} entered={:?} retired={:?} peak={} busy={}",
            admission.duration_since(start),
            retirement.duration_since(start),
            peak.load(Ordering::SeqCst),
            model.is_busy()
        );
    }
    let recovered = measure(&sparse_context, &cfg, "sparse-after-retirement");
    assert_eq!(recovered.recalled, baseline.recalled);
    assert_eq!(recovered.recall_block, baseline.recall_block);

    // A blocked initial memory read leaves time to report a bounded sparse failure.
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
    let w_rg = measure(&ctx_rg, &cfg_rg, "restore-gate");
    assert_eq!(w_rg.recall_path, her_memory::RecallPath::SparseTimeout);
    gate.unlock().unwrap();

    // Rotation between the sparse snapshot and hybrid completion rejects stale work.
    let (_root_inc, ctx_inc, _cfg_inc) = layered_wake_fixture("w2-incarnation", true);
    let store = crate::memory::open_store(&ctx_inc, &cfg).unwrap();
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

#[test]
fn w2_wake_plan_summary_and_directory_share_one_session_reader() {
    use crate::harness::store::INSPECT_BUSY_TIMEOUT_OBSERVER;
    use std::cell::Cell;
    use std::rc::Rc;
    let (_root, context, cfg) = layered_wake_fixture("one session read", true);
    drop(crate::harness::store::open_write_connection(&context).unwrap());
    let count = Rc::new(Cell::new(0usize));
    let opens = Rc::clone(&count);
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |_| opens.set(opens.get() + 1)));
    });
    let live = wake(&context, &cfg, "one-session-wake");
    let live_opens = count.replace(0);
    let generation = crate::social_state::generation("epoch-18");
    let started = std::time::Instant::now();
    let chat = crate::briefing::build_chatonly_material(
        &context,
        &cfg,
        KEY,
        &generation,
        &Default::default(),
        &crate::chat::Prompt::from("deepseek-v4.1-flash v0.2.1"),
        started,
    );
    let chat = crate::briefing::WakeRecallOutcome::finish_chatonly(&context, started, Ok(chat));
    let chat_opens = count.replace(0);
    let social = context.read_social_state().unwrap();
    let preview = crate::briefing::preview_recall(
        &context,
        &cfg,
        &social["conversations"][KEY],
        KEY,
        std::time::Instant::now(),
    );
    let preview_opens = count.get();
    INSPECT_BUSY_TIMEOUT_OBSERVER.with(|slot| drop(slot.borrow_mut().take()));
    assert_eq!(live.recalled, [1]);
    assert_eq!(chat.recalled, live.recalled);
    assert!(preview.ok);
    assert_eq!(preview.recalled, live.recalled);
    assert_eq!(
        [live_opens, chat_opens, preview_opens],
        [1, 1, 1],
        "plan, continuity and hints must share the same scoped conversations.db reader"
    );
}
