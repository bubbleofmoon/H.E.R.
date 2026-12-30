//! ticket 12 external-behaviour acceptance: chat mode (ordinary chat in allowed groups and private
//! conversations), the public slash commands, status and reset, the automatic reply with its
//! duplicate-forward suppression, the failure paths that must stay out of groups, and the console
//! mode switch that has to change what the running bridge does.
//!
//! Everything runs against real `her` processes (live bridge + `--console-serve`) on a
//! synthetic runtime root, a fake DSH whose simulated model follows markers in the prompt, and a
//! fake OneBot gateway (WebSocket for events, HTTP for actions). No real QQ, model or DSH endpoint
//! is contacted.

include!("support/chat.rs");

#[test]
fn a_muted_group_gets_no_turn_or_social_record_but_keeps_clearable_history() {
    let mut rig = Rig::new("muted-chat", Seed::default());
    let mute_path = rig.root.join("data/group-mutes.json");
    let seed_mute = |until: i64| {
        let mut groups = serde_json::Map::new();
        groups.insert(GROUP_KEY.to_string(), json!({"personalUntil": until, "wholeGroup": false, "rev": 1, "noticedRev": 1, "seq": 1}));
        fs::write(&mute_path, json!({"v": 1, "groups": groups}).to_string()).unwrap();
    };
    seed_mute(now_ms() + 600_000);
    rig.start();
    rig.push(group_event(
        1101,
        1001,
        "tester",
        "",
        vec![text_seg("while muted")],
    ));
    let handled = wait_for(LONG, || {
        let Ok(db) = rusqlite::Connection::open_with_flags(
            rig.root.join("data/inbound.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return false;
        };
        db.query_row(
            "SELECT stage FROM inbound_events WHERE event_key = ?1",
            [format!("group:{GROUP_ID}|message:1101")],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .as_deref()
            == Some("handled")
    });
    assert!(handled, "the muted message was never marked handled");
    assert!(
        rig.model.prompts().is_empty(),
        "no turn ran for a muted group: {:?}",
        rig.model.prompts()
    );
    assert!(
        rig.texts_to(GROUP_KEY).is_empty(),
        "nothing was sent: {:?}",
        rig.sends()
    );
    assert!(
        rig.data_json("social-v2.json")["conversations"]
            .get(GROUP_KEY)
            .is_none(),
        "no conversation record was created"
    );

    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/conversations.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let retained = || {
        db.query_row(
            "SELECT COUNT(*) FROM verbatim_messages WHERE conversation=?1 AND message_id='1101'",
            [GROUP_KEY],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(retained(), 1);
    let (status, response) = rig.console(
        "POST",
        "/api/session/clear-history",
        Some(&json!({"key":GROUP_KEY, "confirm":true})),
    );
    assert_eq!(status, 200, "{response}");
    assert_eq!(retained(), 0);

    seed_mute(0);
    rig.push(group_event(
        1102,
        1001,
        "tester",
        "",
        vec![text_seg("after the mute")],
    ));
    assert_eq!(
        rig.wait_texts(GROUP_KEY, 2),
        vec![ACK.to_string(), "synthetic reply".to_string()]
    );
    assert_eq!(
        rig.model.prompts().len(),
        1,
        "only the message after the mute ran a turn"
    );
}

#[test]
fn a_group_message_round_trips_with_ack_plain_reply_session_and_records() {
    let mut rig = Rig::new("roundtrip", Seed::default());
    rig.start();
    rig.push(group_event(
        1001,
        1001,
        "tester",
        "",
        vec![text_seg("你好 世界")],
    ));
    let texts = rig.wait_texts(GROUP_KEY, 2);
    assert_eq!(
        texts,
        vec![ACK.to_string(), "synthetic reply".to_string()],
        "ack first, then the reply"
    );

    let prompts = rig.model.prompts();
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        body_of(&prompts[0].text),
        "tester：你好 世界",
        "group prompt is `sender：text`, no admin tag"
    );

    // Records: one completed turn in the ledger, every sent item confirmed in the outbox.
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "completed")),
        "{:?}",
        rig.ledger()
    );
    assert!(
        wait_for(LONG, || rig
            .data_lines("send-outbox.jsonl")
            .iter()
            .filter(|r| r["k"] == "confirmed")
            .count()
            == 2),
        "both send confirmations were not published"
    );
    let outbox = rig.data_lines("send-outbox.jsonl");
    assert_eq!(
        outbox.iter().filter(|r| r["k"] == "intent").count(),
        2,
        "{outbox:?}"
    );
    assert_eq!(
        outbox.iter().filter(|r| r["k"] == "confirmed").count(),
        2,
        "{outbox:?}"
    );
}

#[test]
fn owner_prompts_carry_the_admin_tag_and_the_persona_core_in_the_old_layout() {
    let mut rig = Rig::new("owner", Seed::default());
    fs::write(rig.root.join("data/personas.json"), json!({"format": 1, "nextId": 2, "default": "p1", "overrides": {}, "importedRolesAt": null,
        "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [{"version": 1, "approved": true, "name": "小鲸鱼", "core": "你是一只爱聊天的小鲸鱼。"}]}}}).to_string()).unwrap();
    rig.start();
    says(&rig, OWNER_KEY, OWNER, "owner", "私聊你好");
    says(&rig, GROUP_KEY, OWNER, "owner", "群里你好");
    rig.wait_texts(OWNER_KEY, 2);
    rig.wait_texts(GROUP_KEY, 2);
    let bodies: Vec<String> = rig
        .model
        .prompts()
        .iter()
        .map(|p| body_of(&p.text).to_string())
        .collect();
    let private = bodies
        .iter()
        .find(|b| b.contains("私聊你好"))
        .expect("private prompt");
    let group = bodies
        .iter()
        .find(|b| b.contains("群里你好"))
        .expect("group prompt");
    assert_eq!(
        private, "【人设】小鲸鱼\n你是一只爱聊天的小鲸鱼。\n\n【管理员】私聊你好",
        "persona core, blank line, admin tag, text"
    );
    assert_eq!(
        group,
        "【人设】小鲸鱼\n你是一只爱聊天的小鲸鱼。\n\n【管理员】owner：群里你好"
    );
}

#[test]
fn at_names_quotes_and_media_are_rendered_like_the_old_bridge() {
    let mut rig = Rig::new("render", Seed::default());
    rig.start();
    // @ of a member with a card, a quote of the bot's own message, and an image.
    rig.push(group_event(
        2001,
        1001,
        "tester",
        "",
        vec![
            json!({"type": "reply", "data": {"id": "5555"}}),
            json!({"type": "at", "data": {"qq": "1002"}}),
            text_seg(" 看这个"),
            json!({"type": "image", "data": {"file": "a.png", "url": "http://x.invalid/a.png"}}),
        ],
    ));
    rig.wait_texts(GROUP_KEY, 2);
    let body = body_of(&rig.model.prompts()[0].text).to_string();
    assert_eq!(
        body,
        "tester：[引用 bot：之前机器人说的话]@Alice 看这个[图片]\n【图文提示】该条消息附带 1 个图片或表情（消息ID=2001）。\n\n[图片1]（图片获取失败）"
    );

    // A quote whose target belongs to another group is not resolved (plain placeholder).
    rig.push(group_event(
        2002,
        1001,
        "tester",
        "",
        vec![
            json!({"type": "reply", "data": {"id": "5556"}}),
            text_seg("嗯"),
        ],
    ));
    rig.wait_texts(GROUP_KEY, 4);
    assert_eq!(
        body_of(&rig.model.prompts()[1].text),
        "tester：[引用消息]嗯"
    );

    // A bare quote of the bot's message has no text of its own but still addresses the bot.
    rig.push(group_event(
        2003,
        1001,
        "tester",
        "",
        vec![json!({"type": "reply", "data": {"id": "5555"}})],
    ));
    rig.wait_texts(GROUP_KEY, 6);
    assert_eq!(
        body_of(&rig.model.prompts()[2].text),
        "tester：[引用 bot：之前机器人说的话]"
    );
}

#[test]
fn markdown_is_flattened_long_replies_split_and_silent_or_empty_replies_are_not_sent() {
    let mut rig = Rig::new("reply", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#MD#");
    let texts = rig.wait_texts(GROUP_KEY, 2);
    assert_eq!(
        texts[1],
        "加粗 和 链接 (http://example.invalid/x)\n标题\n• 条目"
    );

    says(&rig, GROUP_KEY, 1001, "tester", "#LONG#");
    let texts = rig.wait_texts(GROUP_KEY, 5);
    assert_eq!(texts[3].chars().count(), 4000, "QQ part limit");
    assert_eq!(texts[4].chars().count(), 500);

    says(&rig, GROUP_KEY, 1001, "tester", "#SILENT#");
    says(&rig, GROUP_KEY, 1001, "tester", "#EMPTY#");
    // The ack goes out for both; the model's silence and the empty text send nothing more.
    let texts = rig.wait_texts(GROUP_KEY, 7);
    assert_eq!(&texts[5..], &[ACK.to_string(), ACK.to_string()]);
    let texts = rig.sentinel(GROUP_KEY, 7);
    assert_eq!(
        &texts[7..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "nothing was sent for [SILENT] or the empty reply"
    );
}

#[test]
fn a_send_tool_that_succeeded_suppresses_the_auto_forward_a_failed_one_does_not() {
    let mut rig = Rig::new(
        "dup",
        Seed {
            mode: "closed-agent",
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, OWNER_KEY, OWNER, "owner", "#PRIV_TOOLOK#");
    // Tool already sent `已发送`; the model's closing sentence must be suppressed.
    rig.wait_texts(OWNER_KEY, 2);
    let texts = rig.sentinel(OWNER_KEY, 2);
    assert_eq!(
        texts,
        vec![
            ACK.to_string(),
            "已发送".to_string(),
            ACK.to_string(),
            "synthetic reply".to_string()
        ],
        "{texts:?}"
    );

    says(&rig, OWNER_KEY, OWNER, "owner", "#PRIV_TOOLERR#");
    let texts = rig.wait_texts(OWNER_KEY, 6);
    assert_eq!(
        &texts[4..],
        &[ACK.to_string(), "tool failed reply".to_string()],
        "a failed send tool does not suppress the reply"
    );
}

#[test]
fn only_allowed_non_self_non_empty_messages_reach_the_model() {
    let mut rig = Rig::new(
        "filter",
        Seed {
            config: json!({"allow": {"groups": [GROUP_ID, 420043]}, "deny": {"groups": [420043]}}),
            ..Seed::default()
        },
    );
    rig.start();
    // not on the allow-list
    rig.push(json!({"time": 1, "self_id": SELF_ID, "post_type": "message", "message_type": "group", "sub_type": "normal", "message_id": 1, "group_id": 999,
                    "user_id": 1001, "sender": {"user_id": 1001, "nickname": "t", "card": ""}, "message": [text_seg("x")], "raw_message": "x"}));
    // on the allow-list but denied
    rig.push(json!({"time": 1, "self_id": SELF_ID, "post_type": "message", "message_type": "group", "sub_type": "normal", "message_id": 2, "group_id": 420043,
                    "user_id": 1001, "sender": {"user_id": 1001, "nickname": "t", "card": ""}, "message": [text_seg("x")], "raw_message": "x"}));
    // private chat of someone not allowed
    rig.push(private_event(3, 5150, "nobody", vec![text_seg("x")]));
    // the bot's own message
    rig.push(group_event(
        4,
        SELF_ID,
        "bot",
        "",
        vec![text_seg("我自己说的")],
    ));
    // nothing but an empty message
    rig.push(group_event(5, 1001, "tester", "", vec![]));
    // finally a real one
    rig.push(group_event(
        6,
        1001,
        "tester",
        "",
        vec![text_seg("真的消息")],
    ));
    let texts = rig.wait_texts(GROUP_KEY, 2);
    assert_eq!(texts, vec![ACK.to_string(), "synthetic reply".to_string()]);
    let prompts = rig.model.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert_eq!(body_of(&prompts[0].text), "tester：真的消息");
    assert_eq!(
        rig.sends().len(),
        2,
        "no reply anywhere else: {:?}",
        rig.sends()
    );
}

// ───────────────────────── AC2: commands, status, reset ─────────────────────────

#[test]
fn non_owners_cannot_run_commands_or_change_the_role_by_talking() {
    let mut rig = Rig::new("nonowner", Seed::default());
    rig.start();
    // A member's slash text is dropped silently: no refusal, no command, nothing reaches the model
    // (DSH would run `/model` itself). Role-control words in ordinary text are plain input.
    says(&rig, GROUP_KEY, 1001, "tester", "/reset");
    says(&rig, GROUP_KEY, 1001, "tester", "/silent");
    says(&rig, GROUP_KEY, 1001, "tester", "/model");
    says(&rig, GROUP_KEY, 1001, "tester", "请切换角色到猫娘");
    // The ordinary message's acknowledgement and reply come first; the sentinel's follow them.
    rig.wait_texts(GROUP_KEY, 2);
    let texts = rig.sentinel(GROUP_KEY, 2);
    let bodies: Vec<String> = rig
        .model
        .prompts()
        .iter()
        .map(|p| body_of(&p.text).to_string())
        .collect();
    assert_eq!(
        bodies,
        ["tester：请切换角色到猫娘", "tester：sentinel"],
        "member slash text reached DSH"
    );
    assert!(
        texts
            .iter()
            .all(|t| !t.contains("仅管理员") && !t.contains("当前模型")),
        "no refusal and no command result: {texts:?}"
    );
    assert_ne!(
        rig.data_json("current-role.json")["mode"],
        json!("silent"),
        "a member cannot silence the bridge"
    );
}

#[test]
fn ordinary_owner_messages_with_command_words_reach_the_model() {
    let mut rig = Rig::new(
        "owner-words",
        Seed {
            roles: vec![("小鲸鱼", "你是小鲸鱼。\n")],
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, OWNER_KEY, OWNER, "owner", "游戏里怎么切换角色？");
    says(&rig, OWNER_KEY, OWNER, "owner", "/usr/bin/env 是什么");
    says(&rig, OWNER_KEY, OWNER, "owner", "/reset now");
    assert!(
        wait_for(LONG, || rig.model.prompts().len() >= 3),
        "{:?}",
        rig.model.prompts()
    );
    let bodies: Vec<String> = rig
        .model
        .prompts()
        .iter()
        .map(|p| body_of(&p.text).to_string())
        .collect();
    for expected in [
        "【管理员】游戏里怎么切换角色？",
        "【管理员】/usr/bin/env 是什么",
        "【管理员】/reset now",
    ] {
        assert!(
            bodies.iter().any(|b| b == expected),
            "{expected} missing in {bodies:?}"
        );
    }
    let state = rig.data_json("current-role.json");
    assert!(
        state["role"].is_null() && state["mode"] != json!("silent"),
        "no command ran: {state}"
    );
}

#[test]
fn status_role_silent_and_active_commands_have_the_old_texts_and_effects() {
    let mut rig = Rig::new(
        "commands",
        Seed {
            roles: vec![("小鲸鱼", "你是小鲸鱼。\n")],
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, OWNER_KEY, OWNER, "owner", "/status");
    let t = rig.wait_texts(OWNER_KEY, 1);
    assert_eq!(t[0], "会话 未创建；白名单 通过；角色 无；模式 active");

    says(&rig, OWNER_KEY, OWNER, "owner", "/role 小鲸鱼");
    says(&rig, OWNER_KEY, OWNER, "owner", "/role 不存在的");
    says(&rig, OWNER_KEY, OWNER, "owner", "/status");
    let t = rig.wait_texts(OWNER_KEY, 4);
    assert_eq!(
        t[1],
        "角色卡已停用：请用 /persona 或控制台的人设页切换人设。"
    );
    assert_eq!(
        t[2], "角色卡已停用：请用 /persona 或控制台的人设页切换人设。",
        "an unknown name gets the same notice"
    );
    assert_eq!(t[3], "会话 未创建；白名单 通过；角色 无；模式 active");
    assert!(
        rig.data_json("current-role.json")["role"].is_null(),
        "a retired /role writes nothing"
    );

    says(&rig, OWNER_KEY, OWNER, "owner", "/role off");
    let t = rig.wait_texts(OWNER_KEY, 5);
    assert_eq!(
        t[4],
        "角色卡已停用：请用 /persona 或控制台的人设页切换人设。"
    );
    assert!(rig.data_json("current-role.json")["role"].is_null());

    // /silent: members are ignored (not even a refusal), the owner still gets answers.
    says(&rig, OWNER_KEY, OWNER, "owner", "/silent");
    let t = rig.wait_texts(OWNER_KEY, 6);
    assert_eq!(
        t[5],
        "静默模式已启用：非管理员群友消息将忽略，仅回应管理员。"
    );
    assert_eq!(rig.data_json("current-role.json")["mode"], json!("silent"));
    says(&rig, GROUP_KEY, 1001, "tester", "silent 里说话");
    says(&rig, GROUP_KEY, 1001, "tester", "/reset");
    says(&rig, OWNER_KEY, OWNER, "owner", "管理员说话");
    let t = rig.wait_texts(OWNER_KEY, 8);
    assert_eq!(
        &t[6..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "the owner is answered in private"
    );
    assert!(
        rig.texts_to(GROUP_KEY).is_empty(),
        "members get nothing, not even a refusal: {:?}",
        rig.sends()
    );
    assert_eq!(rig.model.prompts().len(), 1);
    assert_eq!(
        body_of(&rig.model.prompts()[0].text),
        "【管理员】管理员说话"
    );

    // JS quirk kept: a reply in a group is held back in silent mode even when the owner asked for it.
    says(&rig, GROUP_KEY, OWNER, "owner", "群里的管理员");
    assert_eq!(rig.wait_texts(GROUP_KEY, 1), vec![ACK.to_string()]);
    let t = rig.sentinel(OWNER_KEY, 8);
    assert_eq!(t.len(), 10);
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .filter(|r| r["k"] == "ended")
            .count()
            == 3),
        "{:?}",
        rig.ledger()
    );
    assert_eq!(
        rig.texts_to(GROUP_KEY),
        vec![ACK.to_string()],
        "ack only: the in-flight group reply is blocked"
    );

    says(&rig, OWNER_KEY, OWNER, "owner", "/active");
    let t = rig.wait_texts(OWNER_KEY, 11);
    assert_eq!(t[10], "静默模式已取消，恢复正常发言。");
    assert_eq!(rig.data_json("current-role.json")["mode"], json!("active"));
}

#[test]
fn busy_history_retries_on_the_same_connection_in_receipt_order() {
    for mode in ["chatonly", "mimic"] {
        let mut rig = Rig::new(
            mode,
            Seed {
                mode,
                config: json!({"socialV2":{"proactive":{"enabled":false}}}),
                ..Seed::default()
            },
        );
        if mode == "mimic" {
            // Keep ordinary group messages quiet. Bootstrap and wake reminders
            // would produce unrelated model requests during the receipt check.
            let state = json!({"conversations":{(GROUP_KEY):{
                "agentToken":"held-receipt","bootstrapSent":true,
                "lastUnreadSeq":0,"lastReadThroughSeq":0,
                "wakeConfig":{"mode":"diving","infinite":true,"confirmedAt":now_ms(),
                    "triggers":{"atMention":true,"atAll":false,"nameMention":false}}
            }}});
            fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        }
        rig.start();
        let push = |id, text: &str| {
            rig.push(group_event(id, 1001, "tester", "", vec![text_seg(text)]));
        };
        let stage = |id| {
            rusqlite::Connection::open_with_flags(
                rig.root.join("data/inbound.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .and_then(|db| {
                db.query_row(
                    "SELECT stage FROM inbound_events WHERE event_key=?1",
                    [format!("{GROUP_KEY}|message:{id}")],
                    |row| row.get::<_, String>(0),
                )
            })
            .ok()
        };
        push(1111, "primer");
        assert!(wait_for(LONG, || stage(1111).as_deref() == Some("handled")));
        let db = rusqlite::Connection::open_with_flags(
            rig.root.join("data/conversations.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        push(1112, "first held");
        push(1113, "second held");
        assert!(wait_for(LONG, || stage(1113).as_deref() == Some("received")));
        assert_eq!(stage(1112).as_deref(), Some("received"));
        db.execute_batch("ROLLBACK").unwrap();
        assert!(
            wait_for(LONG, || stage(1113).as_deref() == Some("handled")),
            "{mode}"
        );
        assert_eq!(stage(1112).as_deref(), Some("handled"), "{mode}");
        let rows: Vec<String> = db
            .prepare(
                "SELECT message_id FROM verbatim_messages
                 WHERE conversation=?1 AND direction='inbound' ORDER BY seq",
            )
            .unwrap()
            .query_map([GROUP_KEY], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, ["1111", "1112", "1113"], "{mode}");
        if mode == "chatonly" {
            let prompts = rig.wait_prompts(3);
            assert_eq!(prompts.len(), 3);
            for (prompt, expected) in prompts.iter().zip(["primer", "first held", "second held"]) {
                assert!(prompt.text.contains(expected), "lost or reordered prompt");
            }
        } else {
            assert!(rig.model.prompts().is_empty());
        }
    }
}

#[test]
fn reset_drops_the_context_and_the_next_message_starts_fresh() {
    let mut rig = Rig::new("reset", Seed::default());
    rig.start();
    // /reset with nothing to reset says nothing at all (as before).
    says(&rig, OWNER_KEY, OWNER, "owner", "/reset");
    says(&rig, OWNER_KEY, OWNER, "owner", "第一句");
    let t = rig.wait_texts(OWNER_KEY, 2);
    assert_eq!(t, vec![ACK.to_string(), "synthetic reply".to_string()]);

    says(&rig, OWNER_KEY, OWNER, "owner", "/new");
    let t = rig.wait_texts(OWNER_KEY, 3);
    assert_eq!(t[2], "会话已清理，下一条消息起将开启全新上下文");

    says(&rig, OWNER_KEY, OWNER, "owner", "第二句");
    rig.wait_texts(OWNER_KEY, 5);
    let reqs = lock(&rig.model.requests);
    let second_msgs = reqs.last().unwrap()["messages"].to_string();
    assert!(
        !second_msgs.contains("第一句"),
        "old context leaked after /new: {second_msgs}"
    );
}

// ───────────────────────── AC3: failure, timeout, cancel, authority ─────────────────────────

#[test]
fn model_failure_never_puts_an_internal_error_in_the_group_and_the_fallback_answers() {
    let mut rig = Rig::new(
        "failure",
        Seed {
            config: json!({"harness": {"routes": [{"id": "bad", "model": "bad-model"}, {"id": "ok", "model": "ticket12-model"}]}}),
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "走降级");
    let t = rig.wait_texts(GROUP_KEY, 2);
    assert_eq!(
        t,
        vec![ACK.to_string(), "synthetic reply".to_string()],
        "one ack, the fallback model's reply, no error text"
    );
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "the prompt was re-delivered once on the next candidate"
    );

    // Without a fallback chain left, the group sees only the ack; the owner receives metadata.
    let mut rig2 = Rig::new("failure2", Seed::default());
    rig2.start();
    says(&rig2, GROUP_KEY, 1001, "tester", "#FAIL#");
    rig2.wait_texts(GROUP_KEY, 1);
    assert!(
        wait_for(LONG, || rig2
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "failed")),
        "{:?}",
        rig2.ledger()
    );
    let t = rig2.sentinel(GROUP_KEY, 1);
    assert_eq!(
        t,
        vec![
            ACK.to_string(),
            ACK.to_string(),
            "synthetic reply".to_string()
        ],
        "{t:?}"
    );
    let sends = rig2.sends();
    let owner_alerts: Vec<_> = sends.iter().filter(|(key, _)| key == OWNER_KEY).collect();
    assert_eq!(owner_alerts.len(), 2, "{sends:?}");
    assert_eq!(owner_alerts[0].1, "[group:420042] 模型/后端回合失败：backend=harness provider=openai model=ticket12-model class=backend code=boom");
    assert!(
        owner_alerts[1].1.contains("所有回复线路都失败了"),
        "{owner_alerts:?}"
    );
    for (key, text) in sends {
        assert!(
            !text.contains("exploded") && !text.contains("internal"),
            "raw error leaked to {key}: {text}"
        );
        if key != OWNER_KEY {
            assert!(
                !text.contains("boom") && !text.contains("class=backend"),
                "failure metadata leaked to {key}: {text}"
            );
        }
    }
}

const T48_FAILURE_LINE: &str = "**Give me a moment.** [表情28]";

fn t48_failed_dsh_turn(name: &str, line: Option<&str>) -> Rig {
    let mut rig = Rig::new(name, Seed::default());
    if let Some(line) = line {
        fs::write(rig.root.join("data/personas.json"), json!({
            "format": 1, "nextId": 3, "default": "p1", "overrides": {(GROUP_KEY): "p2"},
            "personas": {
                "p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Default", "core": "Speak plainly.", "failureLine": "Default line."}
                ]},
                "p2": {"id": "p2", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Override", "core": "Speak plainly.", "failureLine": line},
                    {"version": 2, "approved": false, "name": "Override", "core": "Draft core.", "failureLine": "Draft line."}
                ]}
            }
        }).to_string()).unwrap();
    }
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#FAIL#");
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "failed")),
        "the DSH failure must settle: {:?}",
        rig.ledger()
    );
    rig
}

#[test]
fn t48_terminal_failure_is_silent_without_a_persona_line() {
    let rig = t48_failed_dsh_turn("t48-no-failure-line", None);
    assert_eq!(
        rig.texts_to(GROUP_KEY),
        [ACK],
        "a persona without a line owes no conversation reply"
    );
}

#[test]
fn t48_terminal_failure_sends_one_literal_persona_line() {
    let rig = t48_failed_dsh_turn("t48-literal-failure-line", Some(T48_FAILURE_LINE));
    assert_eq!(
        rig.texts_to(GROUP_KEY),
        [ACK, T48_FAILURE_LINE],
        "the exhausted chain sends exactly one literal line"
    );
    let requests = rig.model.prompts();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].text.contains(T48_FAILURE_LINE));
    assert!(!serde_json::to_string(&rig.ledger())
        .unwrap()
        .contains(T48_FAILURE_LINE));
    let outbox = rig.data_lines("send-outbox.jsonl");
    assert_eq!(
        outbox
            .iter()
            .filter(|r| r["k"] == "intent" && r["purpose"] == "persona-failure")
            .count(),
        1
    );
}

#[test]
fn t48_persona_line_preserves_private_owner_reporting() {
    let rig = t48_failed_dsh_turn("t48-owner-failure-report", Some(T48_FAILURE_LINE));
    let expected = "[group:420042] 模型/后端回合失败：backend=harness provider=openai model=ticket12-model class=backend code=boom";
    assert!(
        rig.texts_to(OWNER_KEY).iter().any(|t| t == expected),
        "the owner receives the original metadata-only alert: {:?}",
        rig.texts_to(OWNER_KEY)
    );
}

#[test]
fn t48_failure_line_obeys_outbound_policy() {
    let rig = t48_failed_dsh_turn(
        "t48-failure-line-outbound",
        Some(r"Try again at C:\fixture\private."),
    );
    assert_eq!(
        rig.texts_to(GROUP_KEY),
        [ACK],
        "outbound policy must block the configured line"
    );
}

#[test]
fn a_timed_out_turn_says_nothing() {
    let mut rig = Rig::new(
        "abort",
        Seed {
            config: json!({"socialV2": {"turnTimeoutSecs": 3}}),
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW#");
    assert!(
        wait_for(Duration::from_secs(30), || {
            let ledger = rig.ledger();
            ledger
                .iter()
                .any(|r| r["k"] == "ended" && r["outcome"] == "failed")
        }),
        "the timed-out turn must close in the ledger: {:?}",
        rig.ledger()
    );
    let t = rig.sentinel(GROUP_KEY, 1);
    assert_eq!(
        t,
        vec![
            ACK.to_string(),
            ACK.to_string(),
            "synthetic reply".to_string()
        ],
        "timeout: ack only, no error text: {t:?}"
    );
}

#[test]
fn a_reset_while_the_model_runs_cancels_the_turn_and_its_late_reply_is_not_sent() {
    let mut rig = Rig::new("resetbusy", Seed::default());
    rig.start();
    says(&rig, OWNER_KEY, OWNER, "owner", "#SLOW#");
    rig.wait_texts(OWNER_KEY, 1);
    rig.wait_prompts(1);
    says(&rig, OWNER_KEY, OWNER, "owner", "/reset");
    let t = rig.wait_texts(OWNER_KEY, 2);
    assert_eq!(
        t[1], "会话已清理，下一条消息起将开启全新上下文",
        "the reset is handled while the turn is still running"
    );
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "cancelled")),
        "{:?}",
        rig.ledger()
    );
    let t = rig.sentinel(OWNER_KEY, 2);
    assert_eq!(
        &t[2..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "no late reply and no 已停止 from the cancelled turn: {t:?}"
    );
}

#[test]
fn revoking_the_group_while_the_model_runs_stops_the_reply() {
    let mut rig = Rig::new("revoke", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW#");
    rig.wait_texts(GROUP_KEY, 1);
    rig.wait_prompts(1);
    // The operator removes the group from the allow-list while the turn is in flight, then the model finishes it.
    rig.revoke_group_while_turn_active();
    rig.model
        .release_slow
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        wait_for(LONG, || rig.ledger().iter().any(|r| r["k"] == "ended")),
        "{:?}",
        rig.ledger()
    );
    assert_eq!(
        rig.texts_to(GROUP_KEY),
        vec![ACK.to_string()],
        "no reply (not even 已停止) once the group is no longer allowed"
    );
}

#[test]
fn a_reply_with_a_local_path_or_credential_is_blocked_not_sent() {
    let mut rig = Rig::new("sentinel", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#PATH#");
    rig.wait_texts(GROUP_KEY, 1);
    let t = rig.sentinel(GROUP_KEY, 1);
    assert_eq!(
        t,
        vec![
            ACK.to_string(),
            ACK.to_string(),
            "synthetic reply".to_string()
        ],
        "{t:?}"
    );
}

#[test]
fn hotfix88_outbound_guard_false_sends_sensitive_reply_without_notice() {
    let mut rig = Rig::new(
        "guard88-off",
        Seed {
            config: json!({"security":{"outboundGuard":false}, "socialV2":{"context":{"stripFromModelText":["STRIPCFG88"]}}}),
            ..Seed::default()
        },
    );
    fs::write(
        rig.root.join("config/model-text-blacklist.json"),
        r#"{"strip":["STRIPFILE88"]}"#,
    )
    .unwrap();
    rig.start();
    says(
        &rig,
        GROUP_KEY,
        1001,
        "tester",
        "#GUARD88# STRIPCFG88 STRIPFILE88",
    );
    assert_eq!(
        rig.wait_texts(GROUP_KEY, 2),
        vec![
            ACK.to_string(),
            "文件在 C:\\Users\\tester\\secret.txt，密码：qwerty123".to_string()
        ]
    );
    let prompt = &rig.model.prompts()[0].text;
    assert!(
        !prompt.contains("STRIPCFG88"),
        "config stripping remains active with the guard off"
    );
    assert!(
        !prompt.contains("STRIPFILE88"),
        "file blacklist remains active with the guard off"
    );
    rig.sentinel(GROUP_KEY, 2);
    assert!(
        rig.texts_to(OWNER_KEY).is_empty(),
        "guard off sends no blocked-reply notice"
    );
}

#[test]
fn hotfix88_outbound_guard_absent_and_true_still_block_sensitive_reply() {
    for security in [json!({}), json!({"outboundGuard":true})] {
        let mut rig = Rig::new(
            "guard88-on",
            Seed {
                config: json!({"security":security}),
                ..Seed::default()
            },
        );
        rig.start();
        says(&rig, GROUP_KEY, 1001, "tester", "#GUARD88#");
        assert!(rig.wait_texts(OWNER_KEY, 1)[0].contains("已拦截未发"));
        assert_eq!(
            rig.sentinel(GROUP_KEY, 1),
            vec![
                ACK.to_string(),
                ACK.to_string(),
                "synthetic reply".to_string()
            ]
        );
    }
}

#[test]
fn hotfix88_outbound_guard_is_reloaded_before_an_in_flight_reply() {
    let mut rig = Rig::new("guard88-reload", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW# #GUARD88#");
    assert!(wait_for(LONG, || !rig.model.prompts().is_empty()));
    let (status, body) = rig.console(
        "POST",
        "/api/security",
        Some(&json!({"outboundGuard":false,"confirm":true})),
    );
    assert_eq!(status, 200, "{body}");
    rig.model
        .release_slow
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        rig.wait_texts(GROUP_KEY, 2),
        vec![
            ACK.to_string(),
            concat!("文件在 C:\\", "Users\\tester\\secret.txt，密码：qwerty123").to_string()
        ]
    );
    rig.sentinel(GROUP_KEY, 2);
    assert!(rig.texts_to(OWNER_KEY).is_empty());
}

// ───────────────────────── AC4: console mode switch ─────────────────────────

#[test]
fn switching_to_chat_in_the_console_is_stored_reported_and_changes_the_running_bridge() {
    let mut rig = Rig::new(
        "switch",
        Seed {
            mode: "reserved2",
            ..Seed::default()
        },
    );
    let mode_path = rig.root.join("data/mode.json");
    let legacy = br#"{ "mode": "reserved2", "revision": "legacy-epoch" }"#;
    fs::write(&mode_path, legacy).unwrap();
    rig.start();
    let (status, body) = rig.console("GET", "/api/status", None);
    assert_eq!(
        (status, body["mode"].clone()),
        (200, json!("mimic")),
        "{body}"
    );

    assert_eq!(
        fs::read(&mode_path).unwrap(),
        legacy,
        "startup and status must be read-only"
    );
    let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode": "bogus"})));
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        rig.data_json("mode.json")["mode"],
        json!("reserved2"),
        "a refused switch changes nothing"
    );

    let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode": "chat"})));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["mode"], json!("chatonly"));
    assert_eq!(
        rig.data_json("mode.json")["mode"],
        json!("chatonly"),
        "the selected runtime's own mode file"
    );
    let (_, status_body) = rig.console("GET", "/api/status", None);
    assert_eq!(status_body["mode"], json!("chatonly"));
    assert_eq!(status_body["roleMode"], json!("active"));

    // The same process now serves chatonly with an acknowledgement and a plain reply.
    says(&rig, GROUP_KEY, 1001, "tester", "切过来了吗");
    let t = rig.wait_texts(GROUP_KEY, 2);
    assert_eq!(t, vec![ACK.to_string(), "synthetic reply".to_string()]);

    // The public simulation alias writes and returns the canonical spelling.
    let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode": "simulation"})));
    assert_eq!(
        (status, body["mode"].clone()),
        (200, json!("mimic")),
        "{body}"
    );
    assert_eq!(rig.data_json("mode.json")["mode"], json!("mimic"));
    for mode in ["chatonly", "mimic"] {
        let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode":mode})));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["mode"], mode);
        assert_eq!(rig.data_json("mode.json")["mode"], mode);
        assert_eq!(rig.console("GET", "/api/status", None).1["mode"], mode);
    }
}

#[test]
fn status_reports_the_stored_role_and_role_mode() {
    let rig = Rig::new(
        "status",
        Seed {
            roles: vec![("小鲸鱼", "你是小鲸鱼。\n")],
            current_role: Some(json!({"role": "小鲸鱼", "mode": "silent"})),
            ..Seed::default()
        },
    );
    let (status, body) = rig.console("GET", "/api/status", None);
    assert_eq!(status, 200);
    assert_eq!(body["mode"], json!("chatonly"));
    assert_eq!(body["role"], json!("小鲸鱼"));
    assert_eq!(body["roleMode"], json!("silent"));
}

#[path = "fixtures/media.rs"]
mod media_fixtures;

#[path = "fixtures/motion.rs"]
mod motion;

#[path = "fixtures/visual_reads.rs"]
mod visual_reads;

#[cfg(feature = "parity-clock")]
#[path = "fixtures/media_window.rs"]
mod media_window;

#[test]
fn review_chat_market_sticker_reaches_model_as_images() {
    let mut rig = Rig::new("review-market-chat", Seed::default());
    rig.start();
    rig.push(group_event(
        19002,
        1001,
        "tester",
        "",
        vec![
            text_seg("查看表情"),
            json!({"type":"mface","data":{"file":"ticket19.gif", "summary":"市场表情"}}),
        ],
    ));
    let prompts = rig.wait_prompts(1);
    assert_eq!(
        prompts[0].images.len(),
        8,
        "market sticker lost: {:?}",
        prompts[0]
    );
    rig.wait_texts(GROUP_KEY, 2);
}

fn synthetic_still(format: image::ImageFormat, width: u32) -> String {
    use base64::Engine;
    let mut bytes = std::io::Cursor::new(Vec::new());
    if format == image::ImageFormat::Bmp {
        let size = 54 + (3 * width).div_ceil(4) * 4 * 32;
        let mut raw = vec![0; size as usize];
        raw[..2].copy_from_slice(b"BM");
        for (offset, n) in [(2, size), (10, 54), (14, 40), (18, width), (22, 32)] {
            raw[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
        }
        raw[26] = 1;
        raw[28] = 24;
        return base64::engine::general_purpose::STANDARD.encode(raw);
    }
    image::DynamicImage::new_rgb8(width, 32)
        .write_to(&mut bytes, format)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
}

#[cfg(feature = "parity-clock")]
#[path = "fixtures/visual.rs"]
mod video_fixtures;

fn arm_visual_capture(rig: &Rig) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_her-cli"));
    hide_window(&mut cmd);
    assert!(cmd
        .args([
            "upstream-capture",
            "arm",
            "--route",
            "harness",
            "--runtime-root"
        ])
        .arg(&rig.root)
        .env_remove("HER_RUNTIME_ROOT")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn automatic_visual_input_sends_only_original_stills_and_never_replays_them() {
    let bmp = synthetic_still(image::ImageFormat::Bmp, 48);
    let png = synthetic_still(image::ImageFormat::Png, 47);
    for (mode, model, key) in [
        ("chat", "qwen3.8-flash", GROUP_KEY),
        ("closed-agent", "qwen4-max", OWNER_KEY),
    ] {
        let mut rig = Rig::new(
            model,
            Seed {
                mode,
                config: json!({"harness":{"model":model}}),
                ..Default::default()
            },
        );
        let (first, second) = (bmp.clone(), png.clone());
        lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
            if action != "get_image" {
                return None;
            }
            let data = match body["file"].as_str()? {
                "first.jpg" => &first,
                "second.jpg" => &second,
                "damaged.jpg" => "YnJva2Vu",
                _ => return None,
            };
            Some(json!({"status":"ok","retcode":0,"data":{"base64":data}}))
        }));
        rig.start();
        let event = |id, segments| {
            if key == GROUP_KEY {
                group_event(id, 1001, "tester", "", segments)
            } else {
                private_event(id, OWNER, "owner", segments)
            }
        };
        let message = event(
            19191,
            vec![
                text_seg("Inspect the originals"),
                json!({"type":"image","data":{"file":"first.jpg"}}),
                json!({"type":"image","data":{"file":"ticket19.gif"}}),
                json!({"type":"image","data":{"file":"damaged.jpg"}}),
                json!({"type":"mface","data":{"file":"second.jpg"}}),
            ],
        );
        rig.push(message.clone());
        let first = rig.wait_prompts(1).remove(0);
        assert_eq!(
            first.images.len(),
            2,
            "{model} sent unsupported or sampled frames"
        );
        assert!(first.images[0] == format!("data:image/bmp;base64,{bmp}"));
        assert!(first.images[1] == format!("data:image/png;base64,{png}"));
        assert!(first.text.contains("Inspect the originals") && first.text.contains("不可用"));
        assert_eq!(lock(&rig.model.requests)[0]["model"], model);
        assert!(lock(&rig.model.requests)[0]
            .get("reasoning_effort")
            .is_none());
        let wire = lock(&rig.model.requests)[0].to_string();
        assert!(!wire.contains("first.jpg") && !wire.contains("second.jpg"));
        rig.wait_texts(key, 1);
        rig.push(message);
        rig.push(event(19192, vec![text_seg("follow-up")]));
        let next = rig.wait_prompts(2);
        assert!(next[1].text.contains("follow-up"));
        let wire = lock(&rig.model.requests)[1].to_string();
        assert!(!wire.contains(&bmp) && !wire.contains(&png));
        assert_eq!(rig.gateway_calls("get_image"), 4);
    }
}

#[test]
fn automatic_visual_input_treats_plain_qq_faces_as_text() {
    let mut rig = Rig::new(
        "visual-smiley",
        Seed {
            config: json!({"harness":{"model":"qwen4-max"}}),
            ..Default::default()
        },
    );
    rig.start();
    for (i, id) in [19203, 19204].into_iter().enumerate() {
        if i == 1 {
            let (status, response) = rig.console(
                "POST",
                "/api/settings/conversation/set",
                Some(&json!({
                    "conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput","value":false
                })),
            );
            assert_eq!(status, 200, "{response}");
        }
        rig.push(group_event(
            id,
            1001,
            "tester",
            "",
            vec![
                text_seg("a plain smiley"),
                json!({"type":"face","data":{"id":"14"}}),
            ],
        ));
        let prompt = rig.wait_prompts(i + 1).pop().unwrap();
        assert!(prompt.text.contains("a plain smiley"));
        assert!(prompt.images.is_empty());
        assert!(!prompt.text.contains("部分图片或视频不可用"));
    }
    assert_eq!(rig.gateway_calls("fetch_face_entity"), 0);
}

#[test]
fn automatic_visual_input_refuses_gateway_thumbnails_even_with_inline_bytes() {
    let mut rig = Rig::new(
        "visual-thumbnail",
        Seed {
            config: json!({"harness":{"model":"qwen3.8-flash"}}),
            ..Default::default()
        },
    );
    let original = synthetic_still(image::ImageFormat::Png, 128);
    let expected = format!("data:image/png;base64,{original}");
    let thumbnail = synthetic_still(image::ImageFormat::Png, 64);
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        if action != "get_image" {
            return None;
        }
        let (spec, bytes) = match body["file"].as_str()? {
            "original.png" => (0, &original),
            "smaller.png" => (720, &thumbnail),
            _ => return None,
        };
        let url = format!("https://multimedia.nt.qq.com.cn/download?spec={spec}");
        Some(json!({"status":"ok","data":{"base64":bytes,"url":url}}))
    }));
    rig.start();
    rig.push(group_event(
        19205,
        1001,
        "tester",
        "",
        vec![
            text_seg("inspect full size"),
            json!({"type":"image","data":{"file":"original.png"}}),
            json!({"type":"image","data":{"file":"smaller.png"}}),
        ],
    ));
    let prompt = rig.wait_prompts(1).remove(0);
    assert_eq!(
        prompt.images.len(),
        1,
        "gateway thumbnail reached the model"
    );
    assert_eq!(prompt.images[0], expected);
    assert!(prompt.text.contains("inspect full size") && prompt.text.contains("不可用"));
}

#[test]
fn automatic_visual_input_applies_explicit_limits_across_the_batch() {
    for (label, caps, expected) in [
        ("bytes", json!({"maxBytes":262_144}), vec![1900]),
        ("count", json!({"maxCount":2}), vec![1900, 64]),
        (
            "pixels",
            json!({"maxPixels":1_000_000}),
            vec![1700, 1800, 1900, 64],
        ),
    ] {
        let mut rig = Rig::new(
            label,
            Seed {
                config: json!({
                    "harness":{"model":"qwen4-max"},
                    "socialV2":{"media":caps}
                }),
                ..Default::default()
            },
        );
        lock(&rig.gateway).intercept = Some(Arc::new(|action, body| {
            if action != "get_image" {
                return None;
            }
            let width = body["file"].as_str()?.parse::<u32>().ok()?;
            let data = synthetic_still(image::ImageFormat::Bmp, width);
            Some(json!({"status":"ok","retcode":0,"data":{"base64":data}}))
        }));
        rig.start();
        let mut parts = vec![text_seg("compare attachments")];
        for width in [1700, 1800, 1900] {
            parts.push(json!({"type":"image","data":{"file":width.to_string()}}));
        }
        parts.push(json!({"type":"image","data":{"file":"64","size":"999999"}}));
        rig.push(group_event(19193, 1001, "tester", "", parts));
        let prompt = rig.wait_prompts(1).remove(0);
        let count = expected.len();
        assert_eq!(prompt.images.len(), count, "{label} limit");
        for (actual, width) in prompt.images.iter().zip(expected) {
            let expected = synthetic_still(image::ImageFormat::Bmp, width);
            assert!(actual == &format!("data:image/bmp;base64,{expected}"));
        }
    }
}

#[test]
fn automatic_visual_input_cannot_be_reopened_after_revocation_and_replay() {
    let mut rig = Rig::new(
        "visual-revocation",
        Seed {
            config: json!({
                "harness":{"routes":[{"id":"target","model":"qwen4-max"},{"id":"other","model":"other"}]}
            }),
            ..Default::default()
        },
    );
    rig.start();
    rig.push(group_event(
        19194,
        1001,
        "tester",
        "",
        vec![text_seg("#SLOW#")],
    ));
    rig.wait_prompts(1);
    let photo = group_event(
        19195,
        1001,
        "tester",
        "",
        vec![
            text_seg("waiting photo"),
            json!({"type":"image","data":{"file":"ticket19.gif"}}),
        ],
    );
    rig.push(photo.clone());
    rig.push(group_event(19196, 1001, "tester", "", vec![]));
    let db = rusqlite::Connection::open(rig.root.join("data/inbound.db")).unwrap();
    let event = format!("{GROUP_KEY}|message:19195");
    let stage = |id: i64| {
        db.query_row(
            "SELECT stage FROM inbound_events WHERE event_key=?1",
            [format!("{GROUP_KEY}|message:{id}")],
            |row| row.get::<_, String>(0),
        )
    };
    assert!(wait_for(LONG, || stage(19196).is_ok_and(|s| s == "handled")));
    assert_eq!(stage(19195).unwrap(), "received");
    let set = |action: &str, setting: &str, value: Option<Value>| {
        let mut body = json!({"conversation":GROUP_KEY,"setting":setting});
        if let Some(value) = value {
            body["value"] = value;
        }
        let (status, response) = rig.console(
            "POST",
            &format!("/api/settings/conversation/{action}"),
            Some(&body),
        );
        assert_eq!(status, 200, "{response}");
    };
    set(
        "set",
        "conversation.automaticVisualInput",
        Some(json!(false)),
    );
    set("reset", "conversation.automaticVisualInput", None);
    rig.model.release_slow.store(true, Ordering::SeqCst);
    let next = rig.wait_prompts(2);
    assert!(next[1].text.contains("waiting photo") && next[1].images.is_empty());
    assert_eq!(rig.gateway_calls("get_image"), 0);
    assert!(wait_for(LONG, || stage(19195).is_ok_and(|s| s == "handled")));
    set("set", "conversation.route", Some(json!("other")));
    rig.push(photo);
    let mut child = rig.candidate.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        db.execute(
            "UPDATE inbound_events SET stage='received' WHERE event_key=?1",
            [event]
        )
        .unwrap(),
        1
    );
    rig.start();
    let replay = rig.wait_prompts(3);
    assert!(replay[2].text.contains("waiting photo") && replay[2].images.is_empty());
    assert_eq!(rig.gateway_calls("get_image"), 0);
}

#[test]
fn automatic_visual_input_withdrawal_preserves_text_during_a_blocked_download() {
    let mut rig = Rig::new(
        "visual-withdrawal",
        Seed {
            config: json!({"harness":{"model":"qwen4-max"}}),
            ..Default::default()
        },
    );
    lock(&rig.gateway).hold_images = true;
    rig.start();
    let message = |id| {
        group_event(
            id,
            1001,
            "tester",
            "",
            vec![
                text_seg("Question with a picture"),
                json!({"type":"image","data":{"file":"ticket24-hold.gif"}}),
            ],
        )
    };
    rig.push(message(19198));
    assert!(wait_for(LONG, || rig.gateway_calls("get_image") == 1));
    let (status, response) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({
            "conversation":GROUP_KEY,"setting":"conversation.automaticVisualInput","value":false
        })),
    );
    assert_eq!(status, 200, "{response}");
    assert!(
        wait_for(Duration::from_secs(5), || !rig.model.prompts().is_empty()),
        "withdrawal waited for the acquisition deadline"
    );
    lock(&rig.gateway).hold_images = false;
    rig.push(message(19199));
    for prompt in rig.wait_prompts(2) {
        assert!(prompt.images.is_empty());
        assert!(prompt.text.contains("Question with a picture") && prompt.text.contains("不可用"));
    }
    assert_eq!(rig.gateway_calls("get_image"), 1);
}

#[test]
fn automatic_visual_input_cannot_inherit_legacy_work_after_an_inflight_switch() {
    let mut rig = Rig::new(
        "visual-legacy",
        Seed {
            config: json!({"harness":{"routes":[
                {"id":"other","model":"another-model"},
                {"id":"target","model":"qwen3.8-flash"}
            ]}}),
            ..Default::default()
        },
    );
    lock(&rig.gateway).hold_images = true;
    rig.start();
    rig.push(group_event(
        19201,
        1001,
        "tester",
        "",
        vec![
            text_seg("legacy message"),
            json!({"type":"image","data":{"file":"ticket24-hold.gif"}}),
        ],
    ));
    assert!(wait_for(LONG, || rig.gateway_calls("get_image") == 1));
    let (status, response) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({
            "conversation":GROUP_KEY,"setting":"conversation.route","value":"target"
        })),
    );
    assert_eq!(status, 200, "{response}");
    lock(&rig.gateway).hold_images = false;
    let first = rig.wait_prompts(1).remove(0);
    assert_eq!(lock(&rig.model.requests)[0]["model"], "qwen3.8-flash");
    assert!(
        first.images.is_empty(),
        "a switched target received a normalized legacy image"
    );
}

#[test]
fn automatic_visual_input_checks_declared_file_bytes_on_an_idless_message() {
    let mut rig = Rig::new(
        "visual-size",
        Seed {
            config: json!({"harness":{"model":"qwen3.8-flash"}}),
            ..Default::default()
        },
    );
    let data = synthetic_still(image::ImageFormat::Bmp, 64);
    let expected = format!("data:image/bmp;base64,{data}");
    lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
        if action != "get_image" {
            return None;
        }
        let bytes = if body["file"] == "gateway.bmp" {
            6197
        } else {
            6198
        };
        Some(json!({"status":"ok","retcode":0,"data":{"base64":data,"file_size":bytes}}))
    }));
    rig.start();
    let mut message = group_event(
        19202,
        1001,
        "tester",
        "",
        vec![
            text_seg("check original lengths"),
            json!({"type":"image","data":{"file":"correct.bmp","file_size":"6198","size":"42"}}),
            json!({"type":"image","data":{"file":"mismatch.bmp","file_size":"6199"}}),
            json!({"type":"image","data":{"file":"gateway.bmp"}}),
            json!({"type":"video","data":{"file":"motion.mp4"}}),
        ],
    );
    message.as_object_mut().unwrap().remove("message_id");
    rig.push(message);
    let first = rig.wait_prompts(1).remove(0);
    assert_eq!(
        first.images.len(),
        1,
        "a mismatched byte count granted an original"
    );
    assert_eq!(first.images[0], expected);
    assert!(first.text.contains("不可用"));
}

#[test]
fn media_chat_delivers_composed_sampled_images_in_order() {
    use base64::Engine;
    let mut rig = Rig::new("media-chat", Seed::default());
    rig.start();
    rig.push(group_event(
        19001,
        1001,
        "tester",
        "",
        vec![
            text_seg("查看动图"),
            json!({"type":"image","data":{"file":"ticket19.gif"}}),
        ],
    ));
    let prompts = rig.wait_prompts(1);
    assert_eq!(prompts[0].images.len(), 8, "{:?}", prompts[0]);
    assert!(prompts[0].text.contains("动图，共 37 帧，已均匀抽取 8 帧"));
    for (url, expected) in prompts[0]
        .images
        .iter()
        .zip([0u8, 5, 10, 15, 20, 25, 30, 36])
    {
        let b64 = url
            .strip_prefix("data:image/jpeg;base64,")
            .expect("data jpeg url");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let img = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (40, 30));
        assert!(img.get_pixel(0, 0)[0].abs_diff(expected) <= 4);
    }
    rig.wait_texts(GROUP_KEY, 2);
}

#[test]
fn mixed_images_share_a_deadline_and_reopen_as_the_submitted_parts() {
    let mut rig = Rig::new("mixed-image-shared-budget", Seed::default());
    rig.start();
    lock(&rig.gateway).hold_images = true;
    let mixed_segments = || {
        vec![
            text_seg("查看混合图片"),
            json!({"type": "image", "data": {"file": "ticket19.gif"}}),
            json!({"type": "image", "data": {"file": "ticket24-hold.gif"}}),
            json!({"type": "image", "data": {"file": "ticket19.gif"}}),
        ]
    };
    for i in 0..2 {
        rig.push(group_event(
            73601 + i as i64,
            1001,
            "tester",
            "",
            mixed_segments(),
        ));
        assert!(wait_for(LONG, || rig.gateway_calls("get_image") >= 2 * i + 2));
        let held = Instant::now();
        let prompts = rig.wait_prompts(i + 1);
        assert!(
            held.elapsed() < Duration::from_secs(14),
            "waited for the full gateway timeout"
        );
        let prompt = &prompts[i];
        assert_eq!(prompt.images.len(), 8);
        assert!(prompt.text.contains("动图，共 37 帧，已均匀抽取 8 帧"));
        assert_eq!(prompt.text.matches("[图片1]").count(), 8);
        assert!(prompt.text.find("[图片1]").unwrap() < prompt.text.find("[图片2]").unwrap());
        assert!(prompt.text.find("[图片2]").unwrap() < prompt.text.find("[图片3]").unwrap());
        for index in [2, 3] {
            let label = format!("[图片{index}]（图片获取失败）");
            assert_eq!(prompt.text.matches(&label).count(), 1);
        }
        rig.wait_texts(GROUP_KEY, 2 * i + 2);
    }
    lock(&rig.gateway).hold_images = false;
    let texts = rig.sentinel(GROUP_KEY, 4);
    assert_eq!(texts, [ACK, "synthetic reply"].repeat(3));
    assert!(wait_for(LONG, || rig
        .ledger()
        .iter()
        .filter(|r| { r["k"] == "ended" && r["outcome"] == "completed" })
        .count()
        == 3));
    let prompts = rig.model.prompts();
    assert_eq!(prompts.len(), 3);
    assert!(prompts[2].images.is_empty() && prompts[2].text.contains("sentinel"));
    assert_eq!(rig.gateway_calls("get_image"), 4);
    let outbox = rig.data_lines("send-outbox.jsonl");
    for phase in ["intent", "confirmed"] {
        assert_eq!(
            outbox.iter().filter(|r| r["k"] == phase).count(),
            texts.len()
        );
    }
    let (code, view) = rig.console("GET", "/api/turns", None);
    assert_eq!(code, 200);
    assert_eq!(view["pausedCount"], 0);
    let turns = view["turns"].as_array().unwrap();
    assert_eq!(turns.len(), prompts.len());
    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/conversations.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for (turn, prompt) in turns.iter().zip(&prompts) {
        let confirmed: u64 = turn["sends"]
            .as_array()
            .unwrap()
            .iter()
            .map(|batch| batch["sent"].as_u64().unwrap())
            .sum();
        assert_eq!(confirmed, 2);
        let id = turn["turnId"].as_str().unwrap();
        let payload: String = db
            .query_row(
                "SELECT payload FROM events WHERE kind='user' AND turn_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let user: Value = serde_json::from_str(&payload).unwrap();
        let parts = user["message"]["content"].as_array().unwrap();
        let saved: Vec<_> = parts
            .iter()
            .filter_map(|p| p.get("Binary"))
            .map(|image| {
                let mime = image["content_type"].as_str().unwrap();
                let bytes = image["source"]["Base64"].as_str().unwrap();
                format!("data:{mime};base64,{bytes}")
            })
            .collect();
        assert!(
            saved == prompt.images,
            "stored frames differ from the submitted frames"
        );
        let labels: Vec<_> = parts
            .iter()
            .filter_map(|p| p["Text"].as_str())
            .skip(1)
            .collect();
        assert_eq!(labels.len(), if saved.is_empty() { 0 } else { 10 });
        for label in labels {
            assert!(prompt.text.contains(label));
        }
    }
}

#[test]
fn hf124_automatic_face_at_utf16_boundary_matches_wire_and_outbox() {
    let mut rig = Rig::new(
        "hf124-face-boundary",
        Seed {
            config: json!({"ackMessage":""}),
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#FACEBOUNDARY124#");
    assert_face_reply_parts(&rig, vec!["a".repeat(3998), "[表情28]后".into()]);
}

#[test]
fn hf124_automatic_newline_split_records_the_text_actually_sent() {
    let mut rig = Rig::new(
        "hf124-face-newline",
        Seed {
            config: json!({"ackMessage":""}),
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#FACENEWLINE124#");
    assert_face_reply_parts(&rig, vec!["a".repeat(3998), "[表情28]后".into()]);
}

fn assert_face_reply_parts(rig: &Rig, expected: Vec<String>) {
    assert!(
        wait_for(LONG, || rig
            .data_lines("send-outbox.jsonl")
            .iter()
            .filter(|r| r["k"] == "confirmed")
            .count()
            >= expected.len()),
        "reply did not settle"
    );
    let wire: Vec<_> = lock(&rig.gateway)
        .calls
        .iter()
        .filter(|(a, b)| a == "send_group_msg" && b["group_id"] == GROUP_ID)
        .map(|(_, b)| b["message"].clone())
        .collect();
    assert_eq!(wire.len(), expected.len());
    assert_eq!(
        wire[1][0],
        json!({"type":"face","data":{"id":"28"}}),
        "the boundary face must reach QQ as a face segment"
    );
    let mut actual = Vec::new();
    for segments in &wire {
        let text: String = segments
            .as_array()
            .unwrap()
            .iter()
            .map(|segment| match segment["type"].as_str().unwrap() {
                "text" => segment["data"]["text"].as_str().unwrap().to_owned(),
                "face" => format!("[表情{}]", segment["data"]["id"].as_str().unwrap()),
                other => panic!("unexpected reply segment: {other}"),
            })
            .collect();
        actual.push(text);
    }
    assert_eq!(actual, expected);
    let messages: Vec<_> = rig
        .data_lines("send-outbox.jsonl")
        .into_iter()
        .filter(|r| r["k"] == "intent")
        .flat_map(|r| r["messages"].as_array().unwrap().clone())
        .collect();
    assert_eq!(
        messages,
        actual.into_iter().map(Value::String).collect::<Vec<_>>(),
        "outbox parts must be exactly the canonical text sent on the wire"
    );
}

// ───────────────────────── ticket 24: access changes act on queued work immediately ─────────────────────────

/// The newest audit entry's id (the console lists newest first).
fn latest_audit_id(rig: &Rig, path: &str) -> Value {
    latest_audit_entry(rig, path)["id"].clone()
}

fn latest_audit_entry(rig: &Rig, path: &str) -> Value {
    let (status, recent) = rig.console("GET", "/api/audit/recent?limit=20", None);
    assert_eq!(status, 200, "{recent}");
    recent["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == path)
        .unwrap_or_else(|| panic!("no audit entry for {path}: {recent}"))
        .clone()
}

fn conversation_ledger_reset_count(rig: &Rig, key: &str) -> Result<usize, rusqlite::Error> {
    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/conversations.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.busy_timeout(Duration::from_millis(250))?;
    db.query_row(
        "SELECT COUNT(*) FROM turn_ledger_resets WHERE key=?1 OR key='*' OR key='*policy'",
        [key],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count as usize)
}

fn wait_for_ledger_reset(rig: &Rig, key: &str, before: usize, context: &str) {
    assert!(
        wait_for(LONG, || match conversation_ledger_reset_count(rig, key) {
            Ok(count) => count > before,
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                false
            }
            Err(error) => panic!("reading the revocation reset failed: {error}"),
        }),
        "{context} did not commit a conversation ledger reset"
    );
}

fn no_prompt_contains(rig: &Rig, marker: &str) -> bool {
    rig.model.prompts().iter().all(|p| !p.text.contains(marker))
}

// The slow turn occupies the worker. The bridge settles the next empty
// frame inline, after it has dispatched the preceding job to that worker.
fn queue_behind_slow_turn(rig: &Rig, text: &str) {
    rig.push(group_event(2401, 1001, "tester", "", vec![text_seg(text)]));
    rig.push(group_event(2402, 1001, "tester", "", vec![]));
    let db = rusqlite::Connection::open_with_flags(
        rig.root.join("data/inbound.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert!(
        wait_for(LONG, || {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM inbound_events WHERE event_key=?1 AND stage='received')
                    AND EXISTS(SELECT 1 FROM inbound_events WHERE event_key=?2 AND stage='handled')",
                [format!("{GROUP_KEY}|message:2401"), format!("{GROUP_KEY}|message:2402")],
                |row| row.get::<_, bool>(0),
            )
            .is_ok_and(|queued| queued)
        }),
        "the bridge never queued the job behind the slow turn"
    );
}

fn finish_revocation_or_wait_for_retry(rig: &Rig, status: u16, reply: &Value) -> bool {
    match status {
        200 => true,
        500 => {
            let error = reply["error"].as_str().unwrap_or_default();
            assert!(
                error.contains("立即撤销未完成"),
                "expected a saved configuration with pending revocation, got {reply}"
            );
            assert!(
                wait_for(LONG, || {
                    let pending = rig.data_json("access-revocations-pending.json");
                    pending["pending"].as_array().is_some_and(Vec::is_empty)
                }),
                "background maintenance did not drain the pending revocation"
            );
            false
        }
        _ => panic!("access change returned unexpected status {status}: {reply}"),
    }
}

#[test]
fn ticket24_chat_revoke_and_undo_drop_the_queued_job_and_the_late_reply() {
    let mut rig = Rig::new("t24-chat-revoke-undo", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW# first");
    rig.wait_texts(GROUP_KEY, 1);
    rig.wait_prompts(1);
    queue_behind_slow_turn(&rig, "queued-under-old-authority");
    let revoke_resets_before = conversation_ledger_reset_count(&rig, GROUP_KEY).unwrap();
    let ledger = rusqlite::Connection::open(rig.root.join("data/conversations.db")).unwrap();
    ledger.busy_timeout(Duration::from_secs(5)).unwrap();
    ledger.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (status, reply) = rig.console(
        "POST",
        "/api/whitelist",
        Some(&json!({"allow": {"groups": []}, "confirm": true})),
    );
    ledger.execute_batch("ROLLBACK").unwrap();
    drop(ledger);
    let revoke_completed_synchronously = finish_revocation_or_wait_for_retry(&rig, status, &reply);
    assert!(
        !revoke_completed_synchronously,
        "held ledger must defer revocation: {reply}"
    );
    wait_for_ledger_reset(
        &rig,
        GROUP_KEY,
        revoke_resets_before,
        "whitelist revocation",
    );
    assert_eq!(
        rig.console("GET", "/api/whitelist", None).1["allow"]["groups"],
        json!([]),
        "the whitelist removal must be saved before undo"
    );
    let revoke_audit = latest_audit_entry(&rig, "/api/whitelist");
    assert_eq!(revoke_audit["ok"], revoke_completed_synchronously);
    let id = revoke_audit["id"].clone();
    let undo_resets_before = conversation_ledger_reset_count(&rig, GROUP_KEY).unwrap();
    let (status, reply) = rig.console(
        "POST",
        "/api/audit/undo",
        Some(&json!({"id": id, "confirm": true})),
    );
    let undo_completed_synchronously = finish_revocation_or_wait_for_retry(&rig, status, &reply);
    if !undo_completed_synchronously {
        wait_for_ledger_reset(&rig, GROUP_KEY, undo_resets_before, "audit undo revocation");
    }
    // `/api/whitelist` reloads and canonicalizes access lists as strings (`whitelist_shape_matches_js`).
    assert_eq!(
        rig.console("GET", "/api/whitelist", None).1["allow"]["groups"],
        json!([GROUP_ID.to_string()]),
        "undo restored access"
    );
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "cancelled")),
        "revocation must stop the running turn: {:?}",
        rig.ledger()
    );
    let t = rig.sentinel(GROUP_KEY, 1);
    assert_eq!(
        &t[1..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "no late reply and no queued job after undo: {t:?}"
    );
    assert!(
        no_prompt_contains(&rig, "queued-under-old-authority"),
        "the queued job ran with the revoked authority: {:?}",
        rig.model.prompts()
    );
    let entries = rig.console("GET", "/api/audit/recent?limit=20", None).1["entries"].clone();
    assert_eq!(entries[0]["path"], "/api/audit/undo");
    assert_eq!(entries[0]["ok"], undo_completed_synchronously);
}

#[test]
fn ticket24_chat_mode_round_trip_drops_the_queued_job() {
    let mut rig = Rig::new("t24-chat-mode-trip", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW# first");
    rig.wait_texts(GROUP_KEY, 1);
    rig.wait_prompts(1);
    queue_behind_slow_turn(&rig, "queued-before-mode-change");
    assert_eq!(
        rig.console("POST", "/api/mode", Some(&json!({"mode": "reserved2"})))
            .0,
        200
    );
    assert_eq!(
        rig.console("POST", "/api/mode", Some(&json!({"mode": "chat"})))
            .0,
        200
    );
    let t = rig.sentinel(GROUP_KEY, 1);
    assert_eq!(
        &t[1..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "{t:?}"
    );
    assert!(
        no_prompt_contains(&rig, "queued-before-mode-change"),
        "a job queued before the mode change ran after it: {:?}",
        rig.model.prompts()
    );
}

#[test]
fn ticket24_social_v2_reset_drops_queued_chat_jobs() {
    let mut rig = Rig::new("t24-chat-v2-reset", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW# first");
    rig.wait_texts(GROUP_KEY, 1);
    rig.wait_prompts(1);
    queue_behind_slow_turn(&rig, "queued-before-reset");
    let (status, reply) = rig.console("POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply == json!({"ok": true}) || reply == json!({"ok": true, "cleanupPending": true}),
        "{reply}"
    );
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "cancelled")),
        "the running turn did not end cancelled: {:?}",
        rig.ledger()
    );
    let t = rig.sentinel(GROUP_KEY, 1);
    assert_eq!(
        &t[1..],
        &[ACK.to_string(), "synthetic reply".to_string()],
        "no late reply of the reset turn and no queued job: {t:?}"
    );
    assert!(
        no_prompt_contains(&rig, "queued-before-reset"),
        "a job queued before the reset ran after it: {:?}",
        rig.model.prompts()
    );
}

// ───────────────────────── ticket 24 second fix round ─────────────────────────

/// Codex 4: a chat job that passed its queue check and then waits for its image must not run after
/// a revocation and undo that happened during the download.
#[test]
fn ticket24_fix2_a_chat_job_waiting_for_its_image_does_not_run_after_revoke_and_undo() {
    revoke_during_image_download(None);
}

#[cfg(feature = "parity-clock")]
#[test]
fn ordered_media_window_discards_both_obsolete_items_after_revoke_and_undo() {
    revoke_during_image_download(Some(2));
}

fn revoke_during_image_download(media_window: Option<usize>) {
    let mut rig = Rig::new("t24-chat-media-epoch", Seed::default());
    lock(&rig.gateway).hold_images = true;
    rig.start_candidate(None, media_window);
    let count = media_window.unwrap_or(1);
    let mut segments = vec![text_seg("image-before-revoke")];
    for _ in 0..count {
        segments.push(json!({"type":"image","data":{"file":"ticket24-hold.gif"}}));
    }
    rig.push(group_event(24101, 1001, "tester", "", segments));
    assert!(
        wait_for(LONG, || rig.gateway_calls("get_image") == count),
        "the image download never started"
    );
    let (status, reply) = rig.console(
        "POST",
        "/api/whitelist",
        Some(&json!({"allow": {"groups": []}, "confirm": true})),
    );
    assert_eq!(status, 200, "{reply}");
    let id = latest_audit_id(&rig, "/api/whitelist");
    let (status, reply) = rig.console(
        "POST",
        "/api/audit/undo",
        Some(&json!({"id": id, "confirm": true})),
    );
    assert_eq!(status, 200, "{reply}");
    // Keep the obsolete download blocked until the fresh job has reached the peer.
    says(&rig, GROUP_KEY, 1001, "tester", "after-undo");
    assert!(
        wait_for(Duration::from_secs(6), || rig
            .model
            .prompts()
            .iter()
            .any(|p| p.text.contains("after-undo"))),
        "the new grant waited for the obsolete download"
    );
    lock(&rig.gateway).hold_images = false;
    rig.wait_texts(GROUP_KEY, 2);
    assert!(no_prompt_contains(&rig, "image-before-revoke"));
    assert_eq!(rig.model.prompts().len(), 1);
    assert_eq!(rig.gateway_calls("get_image"), count);
    assert_eq!(rig.ledger().iter().filter(|r| r["k"] == "begun").count(), 1);
}

/// S2 through the product path: a whole reset while a reserved2 turn runs stops that turn in DSH,
/// the turn ends through the normal path, and the next message starts a new session.
#[test]
fn ticket24_fix2_a_whole_reset_stops_the_running_reserved2_turn() {
    let mut rig = Rig::new(
        "t24-v2-reset-running",
        Seed {
            mode: "reserved2",
            ..Seed::default()
        },
    );
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "#SLOW# before-reset");
    rig.wait_prompts(1);
    let (status, reply) = rig.console("POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply == json!({"ok": true}) || reply == json!({"ok": true, "cleanupPending": true}),
        "{reply}"
    );
    assert!(
        wait_for(LONG, || rig
            .ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "cancelled")),
        "the running turn did not end through the normal path: {:?}",
        rig.ledger()
    );
    says(&rig, GROUP_KEY, 1001, "tester", "after-reset");
    assert!(
        wait_for(LONG, || rig
            .model
            .prompts()
            .iter()
            .any(|p| p.text.contains("after-reset"))),
        "the conversation does not wake after the reset: {:?}",
        rig.model.prompts()
    );
    let prompts = rig.model.prompts();
    assert_eq!(
        prompts
            .iter()
            .filter(|p| p.text.contains("before-reset"))
            .count(),
        1,
        "the reset turn ran again: {prompts:?}"
    );
}

/// Gap batch small-parity item 1: the stored reserved2 message of a private chat carries the sender
/// `私聊`, and an owner message carries JS `ownerLabel` (`bridge.js:11538`, `10290`).
#[test]
fn reserved2_stored_messages_use_the_private_sender_label_and_the_owner_label() {
    let mut rig = Rig::new(
        "v2-stored-sender",
        Seed {
            mode: "reserved2",
            ..Seed::default()
        },
    );
    rig.start();
    rig.push(private_event(
        31001,
        OWNER,
        "owner-nick",
        vec![text_seg("owner-private-marker")],
    ));
    rig.push(private_event(
        31002,
        STRANGER,
        "stranger-nick",
        vec![text_seg("stranger-private-marker")],
    ));
    rig.push(group_event(
        31003,
        OWNER,
        "owner-nick",
        "owner-card",
        vec![text_seg("owner-group-marker")],
    ));
    rig.push(group_event(
        31004,
        1001,
        "tester-nick",
        "",
        vec![text_seg("member-group-marker")],
    ));
    let stored = |key: &str, marker: &str| -> Option<Value> {
        rig.data_json("social-v2.json")["conversations"][key]["recentMessages"]
            .as_array()?
            .iter()
            .find(|m| m["plain"].as_str().is_some_and(|p| p.contains(marker)))
            .cloned()
    };
    assert!(
        wait_for(LONG, || stored(OWNER_KEY, "owner-private-marker").is_some()
            && stored("private:7707", "stranger-private-marker").is_some()
            && stored(GROUP_KEY, "owner-group-marker").is_some()
            && stored(GROUP_KEY, "member-group-marker").is_some()),
        "stored messages missing: {}",
        rig.data_json("social-v2.json")
    );
    let owner_private = stored(OWNER_KEY, "owner-private-marker").unwrap();
    assert_eq!(owner_private["sender"], json!("私聊"));
    assert_eq!(owner_private["isOwner"], json!(true));
    assert_eq!(owner_private["ownerLabel"], json!("管理员（ownerQQ 8808）"));
    let stranger = stored("private:7707", "stranger-private-marker").unwrap();
    assert_eq!(stranger["sender"], json!("私聊"));
    assert_eq!(stranger["ownerLabel"], json!(""));
    let owner_group = stored(GROUP_KEY, "owner-group-marker").unwrap();
    assert_eq!(owner_group["sender"], json!("owner-card"));
    assert_eq!(owner_group["ownerLabel"], json!("管理员（ownerQQ 8808）"));
    let member = stored(GROUP_KEY, "member-group-marker").unwrap();
    assert_eq!(member["sender"], json!("tester-nick"));
    assert_eq!(member["ownerLabel"], json!(""));
}

// Production hotfix #81: observe the actual reserved2 CLI delivery boundary.
#[test]
fn queued_chat_waits_for_update_admission_without_losing_the_message() {
    let mut rig = Rig::new("update-admission", Seed::default());
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "before update fence");
    assert_eq!(rig.wait_texts(GROUP_KEY, 2), vec![ACK, "synthetic reply"]);
    let gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(rig.root.join("data/locks/turn-update.lock"))
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(10), || gate.try_lock().is_ok()),
        "the baseline pipeline must finish before holding admission"
    );
    says(&rig, GROUP_KEY, 1001, "tester", "waiting-update-fence");
    assert!(
        wait_for(Duration::from_secs(10), || rig
            .console("GET", "/api/status", None)
            .1
            .to_string()
            .contains("waiting-update-fence")),
        "the message must reach live ingress while admission is held"
    );
    thread::sleep(Duration::from_secs(3));
    assert_eq!(
        rig.model.prompts().len(),
        1,
        "an update fence must prevent model dispatch"
    );
    assert_eq!(rig.texts_to(GROUP_KEY).len(), 2);
    drop(gate);
    assert!(
        wait_for(Duration::from_secs(10), || rig.texts_to(GROUP_KEY).len()
            == 4),
        "releasing update admission must run the waiting message"
    );
    assert_eq!(rig.model.prompts().len(), 2);
    assert!(rig.model.prompts()[1].text.contains("waiting-update-fence"));

    let gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(rig.root.join("data/locks/turn-update.lock"))
        .unwrap();
    assert!(wait_for(Duration::from_secs(10), || gate
        .try_lock()
        .is_ok()));
    says(&rig, GROUP_KEY, 1001, "tester", "obsolete-update-fence");
    assert!(wait_for(Duration::from_secs(10), || rig
        .console("GET", "/api/status", None)
        .1
        .to_string()
        .contains("obsolete-update-fence")));
    thread::sleep(Duration::from_millis(500));
    says(&rig, GROUP_KEY, OWNER, "owner", "/reset");
    assert!(rig.wait_texts(GROUP_KEY, 5)[4].contains("会话已清理"));
    drop(gate);
    says(&rig, GROUP_KEY, 1001, "tester", "after update reset");
    rig.wait_texts(GROUP_KEY, 7);
    assert_eq!(rig.model.prompts().len(), 3);
    assert!(rig.model.prompts()[2].text.contains("after update reset"));
    assert!(
        rig.model
            .prompts()
            .iter()
            .all(|prompt| !prompt.text.contains("obsolete-update-fence")),
        "a reset while admission waits must invalidate the queued epoch"
    );
}

struct DependencyMetadata16 {
    url: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl DependencyMetadata16 {
    fn new() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://127.0.0.1:{}/",
            listener.local_addr().unwrap().port()
        );
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = stop.clone();
        let worker = thread::spawn(move || {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let _ = read_request(&mut stream);
                    let addr = format!("http://127.0.0.1:{}", stream.local_addr().unwrap().port());
                    respond(
                        &mut stream,
                        200,
                        &json!([{
                            "tag_name": "v2.4.2",
                            "draft": false,
                            "prerelease": false,
                            "assets": [{
                                "name": "SnowLuma-v2.4.2-win-x64.zip",
                                "browser_download_url": format!("{addr}/SnowLuma-v2.4.2-win-x64.zip"),
                                "digest": format!("sha256:{}", "a".repeat(64))
                            }]
                        }]),
                    );
                } else {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });
        Self {
            url,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for DependencyMetadata16 {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}
#[test]
fn update_deps_private_administrator_approves_only_after_a_confirmed_reply() {
    let mut confirmed_report = String::new();
    for failure in [
        "success",
        "refusal",
        "quota",
        "server",
        "malformed",
        "empty",
        "lost",
    ] {
        let feed = DependencyMetadata16::new();
        let mut rig = Rig::new(
            &format!("dependency-approval-{failure}"),
            Seed {
                config: json!({"update":{"policy":"notify"},"dependencies":{"snowluma":{"version":"1.14.22","feedUrl":feed.url}}}),
                ..Seed::default()
            },
        );
        let (code, check) = rig.console("POST", "/api/dependencies/check", Some(&json!({})));
        assert_eq!(code, 200, "{check}");
        assert_eq!(check["dependencies"]["snowluma"]["available"], "2.4.2");
        rig.start();
        if failure == "success" {
            says(&rig, GROUP_KEY, OWNER, "owner", "/UPDATE DEPS");
            rig.wait_texts(GROUP_KEY, 1);
            says(&rig, "private:7707", STRANGER, "stranger", "/update deps");
            rig.wait_texts("private:7707", 1);
            assert_eq!(
                rig.console("GET", "/api/dependencies", None).1["approval"],
                Value::Null
            );
            assert!(rig.model.prompts().is_empty());
        } else {
            let result = match failure {
                "refusal" => json!({"status":"failed","retcode":1400}),
                "quota" => json!({"status":"failed","retcode":429}),
                "server" => json!({"status":"failed","retcode":500}),
                "empty" => json!({}),
                _ => json!({"status":"not-a-valid-reply"}),
            };
            if failure == "lost" {
                lock(&rig.gateway).lose_text = Some(confirmed_report.clone());
            } else {
                let expected = confirmed_report.clone();
                lock(&rig.gateway).intercept = Some(Arc::new(move |action, body| {
                    let text: String = body["message"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s["data"]["text"].as_str())
                        .collect();
                    (action.starts_with("send_") && text == expected).then(|| result.clone())
                }));
            }
        }
        says(&rig, OWNER_KEY, OWNER, "owner", "/UpDaTe DePs");
        rig.wait_texts(OWNER_KEY, 1);
        if failure == "success" {
            assert!(wait_for(LONG, || rig
                .console("GET", "/api/dependencies", None)
                .1["approval"]["version"]
                == "2.4.2"));
            let replies = rig.texts_to(OWNER_KEY).join("\n");
            assert!(replies.contains("1.14.22") && replies.contains("2.4.2"));
            confirmed_report = rig.texts_to(OWNER_KEY)[0].clone();
        } else {
            // A second control command is an observable FIFO barrier, without a model turn.
            says(&rig, OWNER_KEY, OWNER, "owner", "/update");
            rig.wait_texts(OWNER_KEY, 2);
            assert_eq!(
                rig.console("GET", "/api/dependencies", None).1["approval"],
                Value::Null
            );
        }
        assert!(
            rig.model.prompts().is_empty(),
            "update commands never reach the model"
        );
    }
}

fn hf129_now_ms() -> i64 {
    if cfg!(feature = "parity-clock") {
        1_760_000_000_000
    } else {
        now_ms()
    }
}

// The fake model waits for an explicit release, so arrivals and tool reads are ordered by witnesses.
fn hf129_rig(label: &str) -> Rig {
    let rig = Rig::new(
        label,
        Seed {
            mode: "reserved2",
            config: json!({"socialV2":{
                "proactive":{"enabled":false},
                "wake":{"preSleepWaitMs":1000,"maxWakeConfigReminders":1,"maxWakePerMinute":100,"maxWakePerHour":1000,"directedMaxWakePerMinute":100,"directedMaxWakePerHour":1000},
                "reply":{"wakeQuietMs":1,"quietMinMs":1,"quietMedianMs":1,"quietMaxMs":1},
                "send":{"firstGapEnabled":false},
                "wait":{"minMs":1,"maxMs":1000,"maxPerTurn":1}
            }}),
            ..Seed::default()
        },
    );
    *lock(&rig.model.loop_fixture) =
        Some((rig.root.clone(), rig.console_port, rig.gateway.clone()));
    fs::write(rig.root.join("data/social-v2.json"),json!({"conversations":{(GROUP_KEY):{
        "agentToken":"wake-test-token","bootstrapSent":true,"lastUnreadSeq":0,"lastReadThroughSeq":0,
        "unread":[],"recentMessages":[],"wakeConfig":{"mode":"diving","infinite":true,
            "confirmedAt":1,"triggers":{"atMention":true,"question":true,"probability":1.0}}
    }}}).to_string()).unwrap();
    rig
}

fn set_wake_fixture_setting(rig: &Rig, setting: &str, value: Value) {
    let (status, result) = rig.console(
        "POST",
        "/api/settings/set",
        Some(&json!({"setting":setting,"value":value})),
    );
    assert_eq!(status, 200, "{result}");
}

fn hf129_decisions(rig: &Rig) -> Vec<Value> {
    rig.data_lines("logs/rbridge-live.jsonl")
        .into_iter()
        .filter(|v| v["shouldWake"].is_boolean())
        .collect()
}

#[test]
fn hf129_probability_and_question_during_turn_never_queue_a_followup() {
    let mut rig = hf129_rig("hf129-in-turn");
    rig.start();
    rig.push(group_event(
        129001,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    for (id, text) in [
        (129002, "ordinary busy message"),
        (129003, "你有 Claude 一半强吗？"),
    ] {
        rig.push(group_event(id, 1001, "tester", "", vec![text_seg(text)]));
    }
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 3));
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    assert!(wait_for(LONG, || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("turn ended")));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        1,
        "busy unread messages must not cause another turn"
    );
    let decisions = hf129_decisions(&rig);
    assert_eq!(decisions[1]["reason"], "in-turn");
    assert_eq!(decisions[1]["shouldWake"], false);
    assert_eq!(decisions[2]["reason"], "in-turn");
    assert_eq!(decisions[2]["shouldWake"], false);
}

fn hf129_tool(rig: &Rig, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let state = rig.data_json("social-v2.json");
    let token = state["conversations"][GROUP_KEY]["agentToken"]
        .as_str()
        .unwrap();
    http_call(
        rig.console_port,
        method,
        path,
        &[("x-console-token", CONSOLE_TOKEN), ("x-agent-token", token)],
        body,
    )
    .unwrap()
}

#[test]
fn hf129_urgent_after_last_read_queues_exactly_one_and_covered_wakes_drop() {
    for read in ["none", "mark", "wait"] {
        let mut rig = hf129_rig(&format!("hf129-covered-{read}"));
        rig.start();
        rig.push(group_event(
            129010,
            1001,
            "tester",
            "",
            vec![
                json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
                text_seg("#HOLD129#"),
            ],
        ));
        rig.wait_prompts(1);
        // Wake snapshot has offered seq 1. Both urgent messages are after that last read.
        rig.push(group_event(
            129011,
            1001,
            "tester",
            "",
            vec![
                json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
                text_seg("urgent after read"),
            ],
        ));
        rig.push(group_event(
            129012,
            OWNER,
            "owner",
            "",
            vec![text_seg("owner after read")],
        ));
        assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 3));
        // An ordinary newer unread message must never resurrect covered urgent wakes.
        if read != "none" {
            let (status, packet) = if read == "wait" || read == "mark" {
                hf129_tool(
                    &rig,
                    "POST",
                    "/api/socialV2/wait",
                    Some(&json!({"key":GROUP_KEY,"purpose":"messages","timeoutMs":1})),
                )
            } else {
                hf129_tool(
                    &rig,
                    "GET",
                    &format!("/api/socialV2/unread?key={GROUP_KEY}"),
                    None,
                )
            };
            assert_eq!(status, 200, "{packet}");
            assert_eq!(packet["readThroughSeq"], 3, "{packet}");
            if read == "mark" {
                let (status, result) = hf129_tool(
                    &rig,
                    "POST",
                    "/api/socialV2/mark-read",
                    Some(&json!({"key":GROUP_KEY,"throughSeq":3})),
                );
                // Observation rules stay binding; use the existing wait-cap escape below if needed.
                assert_eq!(status, 200, "{result}");
            }
            rig.push(group_event(
                129013,
                1001,
                "tester",
                "",
                vec![text_seg("newer unrelated unread")],
            ));
            assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 4));
        }
        fs::write(rig.root.join("hf129-release"), "").unwrap();
        assert!(wait_for(LONG, || fs::read_to_string(
            rig.root.join("candidate-out.log")
        )
        .unwrap_or_default()
        .contains("turn ended")));
        if read == "none" {
            rig.wait_prompts(2);
        }
        thread::sleep(Duration::from_secs(2));
        assert_eq!(
            rig.model.prompts().len(),
            if read == "none" { 2 } else { 1 },
            "read={read}"
        );
        if read != "none" {
            let dropped: Vec<_> = hf129_decisions(&rig)
                .into_iter()
                .filter(|d| d["reason"] == "covered")
                .collect();
            assert_eq!(dropped.len(), 2, "{dropped:?}");
            assert!(dropped.iter().all(|d| d["shouldWake"] == false));
        }
    }
}

#[test]
fn hf130_questions_between_other_members_do_not_wake() {
    let mut rig = hf129_rig("hf130-unaddressed");
    let mut state = rig.data_json("social-v2.json");
    state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"] = json!({"question":true});
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.start();
    for (id, text) in [
        (130001, "今天吃啥？"),
        (130002, "你有Claude一半强吗？"),
        (130003, "GPT模型谁更强？"),
        (130004, "说话"),
    ] {
        rig.push(group_event(id, 1001, "tester", "", vec![text_seg(text)]));
    }
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 4));
    let decisions = hf129_decisions(&rig);
    assert!(
        decisions.iter().all(|d| d["shouldWake"] == false),
        "{decisions:?}"
    );
    assert!(rig.model.prompts().is_empty());
}

#[test]
fn hf130_question_direction_requires_a_quote_or_a_recent_exchange() {
    for (label, age, participant, quote, other_at, text, want) in [
        ("quote", 200_000, false, true, false, "今天吃啥？", true),
        ("answered", 1000, true, false, false, "你还有推荐吗？", true),
        (
            "unrelated",
            1000,
            false,
            false,
            false,
            "你有推荐吗？",
            false,
        ),
        (
            "expired",
            100_000,
            true,
            false,
            false,
            "你还有推荐吗？",
            false,
        ),
        ("other-at", 1000, true, false, true, "你还有推荐吗？", false),
        (
            "quote-other-at",
            1000,
            true,
            true,
            true,
            "今天吃啥？",
            false,
        ),
        ("nag-recent", 1000, true, false, false, "说话", true),
        ("nag-expired", 100_000, true, true, false, "说话", false),
    ] {
        let mut rig = hf129_rig(&format!("hf130-{label}"));
        let mut state = rig.data_json("social-v2.json");
        let conv = &mut state["conversations"][GROUP_KEY];
        conv["wakeConfig"]["triggers"] = json!({"question":true});
        // A previous confirmed targeted answer; no textual alias or AI keyword establishes direction.
        let at = hf129_now_ms() - age;
        conv["lastAiReplyAt"] = json!(at);
        conv["recentMessages"] = json!([{"isSelf":true,"text":"prior answer","time":at,"replyToUserId":if participant {"1001"}else{"1002"}}]);
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.start();
        let mut segments = vec![];
        if quote {
            segments.push(json!({"type":"reply","data":{"id":"5555"}}));
        }
        if other_at {
            segments.push(json!({"type":"at","data":{"qq":"1002"}}));
        }
        segments.push(text_seg(text));
        rig.push(group_event(130010, 1001, "tester", "", segments));
        assert!(wait_for(LONG, || !hf129_decisions(&rig).is_empty()));
        let decisions = hf129_decisions(&rig);
        assert_eq!(decisions[0]["shouldWake"], want, "{label}: {decisions:?}");
        if want {
            assert_eq!(decisions[0]["reason"], "question", "{label}");
            rig.wait_prompts(1);
        } else {
            assert!(rig.model.prompts().is_empty(), "{label}");
        }
    }
}

#[test]
fn hf129_idle_probability_and_hf130_question_switch_remain_independent() {
    for probability in [0.0, 1.0] {
        let mut rig = hf129_rig(&format!("hf129-idle-{probability}"));
        let mut state = rig.data_json("social-v2.json");
        state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"] =
            json!({"question":false,"probability":probability});
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.start();
        rig.push(group_event(
            129020,
            1001,
            "tester",
            "",
            vec![
                json!({"type":"reply","data":{"id":"5555"}}),
                text_seg("你有空吗？"),
            ],
        ));
        assert!(wait_for(LONG, || !hf129_decisions(&rig).is_empty()));
        let decision = hf129_decisions(&rig)[0].clone();
        assert_eq!(decision["shouldWake"], probability == 1.0, "{decision}");
        assert_eq!(
            decision["reason"],
            if probability == 1.0 {
                "probability"
            } else {
                "no-trigger"
            }
        );
        if probability == 1.0 {
            rig.wait_prompts(1);
        } else {
            assert!(rig.model.prompts().is_empty());
        }
    }
}

#[test]
fn hf130_a_confirmed_targeted_send_establishes_the_configured_exchange() {
    for window in [90_000, 1] {
        let mut rig = hf129_rig(&format!("hf130-send-{window}"));
        set_wake_fixture_setting(&rig, "wake.questionExchangeWindowMs", json!(window));
        let mut state = rig.data_json("social-v2.json");
        state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"] = json!({"question":true});
        fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
        rig.start();
        rig.push(group_event(
            130020,
            1001,
            "tester",
            "",
            vec![text_seg("ordinary exchange start")],
        ));
        assert!(wait_for(LONG, || hf129_decisions(&rig).len() == 1));
        let (status, result) = hf129_tool(
            &rig,
            "POST",
            "/api/socialV2/send-message",
            Some(&json!({"key":GROUP_KEY,"messages":["answer to you"],"replyToMessageId":"1"})),
        );
        assert_eq!(status, 200, "{result}");
        assert_eq!(rig.gateway_calls("send_group_msg"), 1);
        let own = rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["recentMessages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["isSelf"] == true)
            .unwrap()
            .clone();
        assert_eq!(own["replyToUserId"], "1001", "{own}");
        // Both parity processes use the same epoch but initialize their monotonic origins
        // independently. Witness live ingress past the confirmed console timestamp before
        // testing a follow-up; never make a future timestamp look like a valid exchange.
        let sent_at = own["time"].as_i64().unwrap();
        let mut synchronized = false;
        for barrier_id in 130100..130200 {
            let before = hf129_decisions(&rig).len();
            rig.push(group_event(
                barrier_id,
                1002,
                "other",
                "",
                vec![text_seg("clock barrier")],
            ));
            assert!(wait_for(LONG, || hf129_decisions(&rig).len() > before));
            if rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["lastIncomingAt"]
                .as_i64()
                .unwrap_or(0)
                > sent_at + 100
            {
                synchronized = true;
                break;
            }
        }
        assert!(
            synchronized,
            "live parity clock never passed the confirmed send"
        );
        let before = hf129_decisions(&rig).len();
        rig.push(group_event(
            130021,
            1001,
            "tester",
            "",
            vec![text_seg("你还有推荐吗？")],
        ));
        assert!(wait_for(LONG, || hf129_decisions(&rig).len() > before));
        let d = hf129_decisions(&rig).last().unwrap().clone();
        assert_eq!(d["shouldWake"], window == 90_000, "{d}");
        if window == 90_000 {
            assert_eq!(d["reason"], "question");
            rig.wait_prompts(1);
        } else {
            assert!(rig.model.prompts().is_empty());
        }
    }
}

#[test]
fn hf129_directed_questions_and_pokes_during_turn_do_not_queue() {
    let mut rig = hf129_rig("hf129-question-poke");
    let mut state = rig.data_json("social-v2.json");
    state["conversations"][GROUP_KEY]["wakeConfig"]["triggers"] =
        json!({"atMention":true,"question":true,"poke":true});
    fs::write(rig.root.join("data/social-v2.json"), state.to_string()).unwrap();
    rig.start();
    rig.push(group_event(
        129030,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129031,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"reply","data":{"id":"5555"}}),
            text_seg("你还有推荐吗？"),
        ],
    ));
    for user in [1001, OWNER] {
        rig.push(json!({"post_type":"notice","notice_type":"notify","sub_type":"poke","group_id":GROUP_ID,"self_id":SELF_ID,"user_id":user,"sender_id":user,"target_id":SELF_ID}));
    }
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 4));
    let d = hf129_decisions(&rig);
    assert!(
        d.iter()
            .skip(1)
            .all(|v| v["reason"] == "in-turn" && v["shouldWake"] == false),
        "{d:?}"
    );
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    assert!(wait_for(LONG, || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("turn ended")));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(rig.model.prompts().len(), 1);
}

#[test]
fn hf129_a_reminder_that_reads_a_queued_urgent_message_drops_its_followup() {
    let mut rig = hf129_rig("hf129-reminder");
    set_wake_fixture_setting(&rig, "wake.maxWakeConfigReminders", json!(2));
    rig.start();
    rig.push(group_event(
        129040,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129041,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("urgent after initial read"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    let prompts = rig.wait_prompts(2);
    assert!(prompts[1].text.contains("【提醒】"));
    assert!(wait_for(LONG, || fs::read(
        rig.root.join("hf129-reminder-read")
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    .is_some_and(|v| v["readThroughSeq"] == 2)));
    let packet: Value =
        serde_json::from_slice(&fs::read(rig.root.join("hf129-reminder-read")).unwrap()).unwrap();
    assert_eq!(packet["readThroughSeq"], 2, "{packet}");
    // This witnessed arrival pumps the old armed wake while the reminder is running,
    // and leaves a newer unread after the reminder's final read.
    rig.push(group_event(
        129042,
        1001,
        "tester",
        "",
        vec![text_seg("newer unrelated unread after reminder read")],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 3));
    fs::write(rig.root.join("hf129-reminder-release"), "").unwrap();
    assert!(wait_for(LONG, || rig
        .ledger()
        .iter()
        .filter(|r| r["k"] == "ended")
        .count()
        >= 2));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "a covered urgent wake must not run after the reminder read"
    );
    assert_eq!(
        hf129_decisions(&rig)
            .iter()
            .filter(|d| d["reason"] == "covered" && d["seq"] == 2)
            .count(),
        1
    );
}

#[test]
fn hf129_fix1_evicted_urgent_still_gets_exactly_one_followup() {
    let mut rig = hf129_rig("hf129-fix1-eviction");
    rig.start();
    rig.push(group_event(
        129100,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129101,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("unseen urgent"),
        ],
    ));
    for i in 0..31 {
        rig.push(group_event(
            129102 + i,
            1001,
            "tester",
            "",
            vec![text_seg("ordinary busy message")],
        ));
    }
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 33));
    assert!(
        !rig.data_json("social-v2.json")["conversations"][GROUP_KEY]["unread"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["seq"] == 2)
    );
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    rig.wait_prompts(2);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "eviction cannot prove delivery"
    );
}

#[test]
fn hf129_fix1_out_of_order_urgent_delivery_needs_no_followup() {
    let mut rig = hf129_rig("hf129-fix1-out-of-order");
    rig.start();
    rig.push(group_event(
        129140,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129141,
        1001,
        "tester",
        "",
        vec![text_seg("older unread gap")],
    ));
    rig.push(group_event(
        129142,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("urgent read out of order"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 3));
    let (status, packet) = hf129_tool(
        &rig,
        "GET",
        &format!("/api/socialV2/unread?key={GROUP_KEY}&afterSeq=2"),
        None,
    );
    assert_eq!(status, 200, "{packet}");
    assert!(
        packet["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["seq"] == 3),
        "{packet}"
    );
    assert!(
        packet["readThroughSeq"].as_i64().unwrap() < 3,
        "gap remains: {packet}"
    );
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    assert!(wait_for(LONG, || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("turn ended")));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        1,
        "the urgent seq was actually delivered"
    );
}

#[test]
fn hf129_fix1_collector_stream_failure_preserves_one_unseen_urgent_followup() {
    let mut rig = hf129_rig("hf129-fix1-stream");
    rig.start();
    rig.push(group_event(
        129210,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    let (status, packet) = hf129_tool(
        &rig,
        "GET",
        &format!("/api/socialV2/unread?key={GROUP_KEY}"),
        None,
    );
    assert_eq!(status, 200, "{packet}");
    rig.push(group_event(
        129211,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("unseen after last read"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    fs::write(rig.root.join("hf129-stream-break"), "").unwrap();
    rig.wait_prompts(2);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "exactly one followup survives collector failure"
    );
    let log = fs::read_to_string(rig.root.join("candidate-out.log")).unwrap();
    assert!(
        !log.contains("turn cap"),
        "this exercises a collector failure before the cap: {log}"
    );
}

#[test]
fn hf129_fix3_failed_turn_keeps_a_tool_delivered_urgent_followup() {
    let mut rig = hf129_rig("hf129-fix1-stream-failed-read");
    rig.start();
    rig.push(group_event(
        129520,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129521,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("delivered but the turn fails"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    let (status, packet) = hf129_tool(
        &rig,
        "GET",
        &format!("/api/socialV2/unread?key={GROUP_KEY}"),
        None,
    );
    assert_eq!(status, 200, "{packet}");
    assert!(packet["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["seq"] == 2));
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    fs::write(rig.root.join("hf129-stream-break"), "").unwrap();
    rig.wait_prompts(2);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "failed turns retain the base followup despite tool evidence"
    );
    assert!(!hf129_decisions(&rig)
        .iter()
        .any(|d| d["reason"] == "covered" && d["seq"] == 2));
}

#[test]
fn hf129_fix1_successful_replacement_tool_read_covers_the_urgent_seq() {
    let mut rig = hf129_rig("hf129-fix1-replacement");
    set_wake_fixture_setting(
        &rig,
        "harness.routes",
        json!([
            {"id": "primary", "model": "ticket12-model"},
            {"id": "fallback", "model": "fallback-model"}
        ]),
    );
    rig.start();
    rig.push(group_event(
        129160,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129161,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("DELIVERED_MENTION_129"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    rig.wait_prompts(2);
    assert!(wait_for(LONG, || hf129_decisions(&rig)
        .iter()
        .any(|d| d["reason"] == "covered" && d["seq"] == 2)));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "two attempts in the same turn, no followup"
    );
    assert_eq!(rig.data_lines("logs/rbridge-live-wakes.jsonl").len(), 1);
}

#[test]
fn hf129_fix1_console_mark_without_model_delivery_keeps_the_urgent_wake() {
    let mut rig = hf129_rig("hf129-fix1-console-mark");
    set_wake_fixture_setting(&rig, "wake.preSleepWaitEnabled", json!(false));
    rig.start();
    rig.push(group_event(
        129170,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129171,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("not delivered to the model"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    let (status, packet) = http_call(
        rig.console_port,
        "POST",
        "/api/socialV2/mark-read",
        &[("x-console-token", CONSOLE_TOKEN)],
        Some(&json!({"key":GROUP_KEY,"throughSeq":2})),
    )
    .unwrap();
    assert_eq!(status, 200, "{packet}");
    assert_eq!(packet["markedCount"], 2);
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    rig.wait_prompts(2);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        2,
        "console acknowledgement is not model delivery"
    );
}

#[test]
fn hf129_fix2_owner_reset_discards_an_unseen_mention() {
    let mut rig = hf129_rig("hf129-fix2-owner-reset");
    rig.start();
    rig.push(group_event(
        129430,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("#HOLD129#"),
        ],
    ));
    rig.wait_prompts(1);
    rig.push(group_event(
        129431,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("unseen before owner reset"),
        ],
    ));
    assert!(wait_for(LONG, || hf129_decisions(&rig).len() >= 2));
    let (status, reply) = rig.console("POST", "/api/socialV2/reset", Some(&json!({})));
    assert_eq!(status, 200, "{reply}");
    fs::write(rig.root.join("hf129-release"), "").unwrap();
    assert!(wait_for(LONG, || fs::read_to_string(
        rig.root.join("candidate-out.log")
    )
    .unwrap_or_default()
    .contains("turn ended")));
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        rig.model.prompts().len(),
        1,
        "owner reset discards the pending @"
    );
    rig.push(group_event(
        129432,
        1001,
        "tester",
        "",
        vec![
            json!({"type":"at","data":{"qq":SELF_ID.to_string()}}),
            text_seg("new generation after reset"),
        ],
    ));
    rig.wait_prompts(2);
    assert!(!rig.model.prompts()[1]
        .text
        .contains("unseen before owner reset"));
}

fn check_hotfix128_final_text(marker: &str, token: Option<&str>, guard: bool) {
    let mut rig = Rig::new(
        "hotfix128",
        Seed {
            mode: "reserved2",
            config: json!({
                "security":{"outboundGuard":guard},
                "socialV2":{"wake":{"maxWakeConfigReminders":1,"batchWindowMs":1000,"maxWakePerMinute":30,"maxWakePerHour":100,"directedMaxWakePerMinute":30,"directedMaxWakePerHour":100}}
            }),
            ..Seed::default()
        },
    );
    fs::write(
        rig.root.join("data/social-v2.json"),
        json!({"conversations":{
            GROUP_KEY:{"agentToken":"known-session-token-128","unread":[],"recentMessages":[]}
        }})
        .to_string(),
    )
    .unwrap();
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", &format!("@9001 {marker}"));
    assert!(
        wait_for(LONG, || fs::read_to_string(
            rig.root.join("candidate-out.log")
        )
        .unwrap_or_default()
        .contains("harness 回合结束")),
        "missing completed summary"
    );
    let live = fs::read_to_string(rig.root.join("candidate-out.log")).unwrap();
    let activity = fs::read_to_string(rig.root.join("data/qq-activity.log")).unwrap();
    let summary = live
        .lines()
        .find(|l| l.contains("harness 回合结束"))
        .unwrap();
    if let Some(token) = token {
        for (name, log) in [("live", live.as_str()), ("activity", activity.as_str())] {
            assert!(
                !log.contains(token) && !log.contains(&token[..10]),
                "{name} leaked a full or truncated token: {log}"
            );
            assert!(log.contains("***"), "{name} must mask the token: {log}");
        }
    } else if marker == "#THOUGHT128#" {
        assert!(
            summary.ends_with("public final128"),
            "reasoning block must be removed: {summary}"
        );
        assert!(!summary.contains("private plan") && !summary.contains("thought"));
    } else {
        assert!(
            summary.ends_with("synthetic reply"),
            "ordinary text is unchanged: {summary}"
        );
        assert!(activity.contains(
            "对话端本回合直接输出的这段文本并未外发（仅作内部草稿归档备查）：synthetic reply"
        ));
    }
    if marker == "#REPEAT128#" {
        assert_eq!(
            summary.matches("***").count(),
            2,
            "one fixed mask per repeated token"
        );
        let internal = activity
            .lines()
            .find(|line| {
                line.contains("对话端本回合直接输出的这段文本并未外发（仅作内部草稿归档备查）：")
            })
            .unwrap();
        assert_eq!(
            internal.matches("***").count(),
            2,
            "Markdown must preserve both masks: {internal}"
        );
    }
    assert!(
        rig.texts_to(OWNER_KEY).is_empty(),
        "local masking must not alert the owner: {:?}",
        rig.sends()
    );
    assert!(
        rig.texts_to(GROUP_KEY).is_empty(),
        "reserved2 final text is internal"
    );
}

#[test]
fn hotfix128_guard_off_masks_final_text_before_live_and_activity_previews() {
    check_hotfix128_final_text("#TOKEN128#", Some("known-session-token-128"), false);
}

#[test]
fn hotfix128_guard_off_masks_unknown_48_hex_tokens_before_previews() {
    check_hotfix128_final_text(
        "#SHAPE128#",
        Some("0123456789abcdef0123456789abcdef0123456789abcdef"),
        false,
    );
}

#[test]
fn hotfix128_summary_drops_leading_reasoning() {
    check_hotfix128_final_text("#THOUGHT128#", None, false);
}

#[test]
fn hotfix128_ordinary_final_text_is_unchanged() {
    check_hotfix128_final_text("#ORDINARY128#", None, false);
}

#[test]
fn hotfix128_token_masking_with_the_guard_on_is_quiet() {
    check_hotfix128_final_text("#TOKEN128#", Some("known-session-token-128"), true);
}

#[test]
fn hotfix128_repeated_tokens_keep_fixed_masks_in_activity() {
    check_hotfix128_final_text("#REPEAT128#", Some("known-session-token-128"), false);
}

#[test]
fn hotfix128_wrapped_fix1_lf_is_masked_in_live_and_activity() {
    check_hotfix128_final_text("#WRAPPEDLF128#", Some("known-session-token-128"), false);
}

#[test]
fn hotfix128_wrapped_fix1_crlf_is_masked_in_live_and_activity() {
    check_hotfix128_final_text("#WRAPPEDCRLF128#", Some("known-session-token-128"), false);
}

#[test]
fn hotfix128_fix2_reserved2_debug_error_masks_escaped_breaks() {
    for separator in ["\n", "\r\n"] {
        let mut rig = Rig::new(
            "debug-error-fix2",
            Seed {
                mode: "reserved2",
                config: json!({
                    "security":{"outboundGuard":false}
                }),
                ..Seed::default()
            },
        );
        fs::write(
            rig.root.join("data/social-v2.json"),
            json!({"conversations":{
                GROUP_KEY:{"agentToken":"K128sessionVALUExyz","unread":[],"recentMessages":[]}
            }})
            .to_string(),
        )
        .unwrap();
        *lock(&rig.model.preview_fault) =
            Some(format!("diagnostic K128session{separator}VALUExyz end"));
        rig.start();
        says(&rig, GROUP_KEY, 1001, "tester", "@9001 debug-error-fix2");
        assert!(
            wait_for(LONG, || fs::read_to_string(
                rig.root.join("candidate-out.log")
            )
            .unwrap_or_default()
            .contains("turn ended: Failed {")),
            "reserved2 error did not finish"
        );
        for name in [
            "candidate-out.log",
            "candidate-err.log",
            "data/qq-activity.log",
            "data/run-record.jsonl",
        ] {
            let text = fs::read_to_string(rig.root.join(name)).unwrap();
            assert!(
                !text.contains("K128session") && !text.contains("VALUExyz"),
                "{name} leaked escaped error: {text}"
            );
            if name == "candidate-out.log" {
                assert!(
                    text.contains("BACKEND_ERROR"),
                    "{name} should record fixed-vocabulary failure: {text}"
                );
            }
        }
        let ledger_text = serde_json::to_string(&rig.ledger()).unwrap();
        assert!(
            !ledger_text.contains("K128session") && !ledger_text.contains("VALUExyz"),
            "turn ledger leaked escaped error: {ledger_text}"
        );
        assert!(
            rig.texts_to(GROUP_KEY).is_empty(),
            "error is local/owner only"
        );
    }
}

#[test]
fn hf123_fake_model_old_send_wait_mark_read_loop_ends_within_four_calls() {
    let mut rig = Rig::new(
        "hf123-loop",
        Seed {
            mode: "reserved2",
            config: json!({"socialV2":{
                "wait":{"maxPerTurn":1,"minMs":100,"maxMs":1000},
                "wake":{"preSleepWaitMs":1000,"maxWakeConfigReminders":0},
                "reply":{"quietMedianMs":1,"quietMinMs":1,"quietMaxMs":1},
                "send":{"firstGapEnabled":false,"maxSendPerMinute":100,"maxSendPerHour":100}
            }}),
            ..Seed::default()
        },
    );
    *lock(&rig.model.loop_fixture) =
        Some((rig.root.clone(), rig.console_port, rig.gateway.clone()));
    fs::write(rig.root.join("data/social-v2.json"), json!({"conversations":{(GROUP_KEY):{
        "unread":[],"recentMessages":[],"wakeConfig":{"mode":"diving","infinite":true,"triggers":{"atMention":true}}
    }}}).to_string()).unwrap();
    rig.start();
    says(&rig, GROUP_KEY, 1001, "tester", "@9001 #LOOP123#");
    assert!(
        wait_for(LONG, || rig.ledger().iter().any(|r| r["k"] == "ended")),
        "turn never ended: {:?}",
        lock(&rig.model.loop_results)
    );
    let calls = lock(&rig.model.loop_results).clone();
    assert_eq!(
        calls.len(),
        4,
        "fake model must finish after initial observation + send → wait → mark_read: {calls:?}"
    );
    assert_eq!(calls[3]["result"]["nextAction"], "end_turn");
    assert!(
        rig.ledger()
            .iter()
            .any(|r| r["k"] == "ended" && r["outcome"] == "completed"),
        "{:?}",
        rig.ledger()
    );
    assert_eq!(
        rig.data_lines("send-outbox.jsonl")
            .iter()
            .filter(|r| r["k"] == "confirmed")
            .count(),
        1
    );
    assert_eq!(rig.gateway_calls("send_group_msg"), 1);
}

fn t249_silk_bytes(packets: usize) -> Vec<u8> {
    let mut bytes = vec![0x02];
    bytes.extend_from_slice(b"#!SILK_V3");
    for index in 0..packets {
        bytes.extend_from_slice(&3i16.to_le_bytes());
        bytes.extend_from_slice(&[0xA5, (index % 251) as u8, 0x5A]);
    }
    bytes
}

#[cfg(unix)]
fn install_t249_fake_curl(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin_dir = root.join("fake-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::write(root.join("voice-fixture.silk"), t249_silk_bytes(20)).unwrap();
    let script = format!(
        "#!/bin/sh\nid=$(sed -n 's|.*fixture.invalid/clip-\\([0-9]*\\)?.*|\\1|p')\nprintf 'HTTP/1.1 200 OK\\r\\n\\r\\n'\nif [ -n \"$id\" ]; then file=\"$(dirname \"$0\")/clip-$id\"; echo read >> \"$file.read\"; cat \"$file\"; else cat \"{}\"; fi\n",
        root.join("voice-fixture.silk").display()
    );
    let exe = bin_dir.join("curl");
    fs::write(&exe, script).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

#[cfg(windows)]
fn install_t249_fake_curl(root: &Path) -> PathBuf {
    let bin_dir = root.join("fake-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let silk_path = root.join("voice-fixture.silk");
    fs::write(&silk_path, t249_silk_bytes(20)).unwrap();
    let source = bin_dir.join("curl.cs");
    let escaped_silk = silk_path.display().to_string().replace('\\', "\\\\");
    fs::write(
        &source,
        format!(
            r#"using System; using System.IO;
class Curl {{ static int Main(string[] args) {{
  var clip = System.Text.RegularExpressions.Regex.Match(Console.In.ReadToEnd(), @"fixture\.invalid/(clip-[0-9]+)\?");
  byte[] head = System.Text.Encoding.ASCII.GetBytes("HTTP/1.1 200 OK\r\n\r\n");
  string path = clip.Success ? Path.Combine(AppDomain.CurrentDomain.BaseDirectory, clip.Groups[1].Value) : "{escaped_silk}";
  if (clip.Success) File.AppendAllText(path + ".read", "read\n");
  byte[] body = File.ReadAllBytes(path);
  using (var stdout = Console.OpenStandardOutput()) {{
    stdout.Write(head, 0, head.Length);
    stdout.Write(body, 0, body.Length);
  }}
  return 0;
}} }}"#
        ),
    )
    .unwrap();
    let compiler = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows root"))
        .join("Microsoft.NET/Framework64/v4.0.30319/csc.exe");
    let mut command = Command::new(compiler);
    command
        .current_dir(&bin_dir)
        .args(["/nologo", "/target:exe", "/out:curl.exe", "curl.cs"]);
    hide_window(&mut command);
    let output = command.output().expect("compile fake curl");
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    bin_dir.join("curl.exe")
}

struct T249FakeStt {
    origin: String,
    calls: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    reply_text: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
}

impl Drop for T249FakeStt {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn start_t249_stt(initial_text: &str) -> T249FakeStt {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind stt");
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(AtomicBool::new(false));
    let reply_text = Arc::new(Mutex::new(initial_text.to_string()));
    let stop = Arc::new(AtomicBool::new(false));
    let (calls_bg, fail_bg, text_bg, stop_bg) = (
        calls.clone(),
        fail.clone(),
        reply_text.clone(),
        stop.clone(),
    );
    thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_bg.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            if read_request(&mut stream).is_some() {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                if fail_bg.load(Ordering::SeqCst) {
                    let body = "error";
                    let resp = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let body = json!({"text": lock(&text_bg).clone()}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        }
    });
    T249FakeStt {
        origin,
        calls,
        fail,
        reply_text,
        stop,
    }
}

fn start_t249_candidate(rig: &mut Rig, fake_curl: &Path) {
    let log = |name: &str| {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(rig.root.join(name))
            .unwrap()
    };
    let out_before = fs::read_to_string(rig.root.join("candidate-out.log"))
        .unwrap_or_default()
        .matches("connected")
        .count();
    let ambient = rig.root.join("ambient");
    let mut command = Command::new(env!("CARGO_BIN_EXE_her"));
    command
        .arg("--runtime-root")
        .arg(&rig.root)
        .arg("--live")
        .arg("--live-groups")
        .arg(LIVE_GROUPS)
        .arg("--console-port")
        .arg(rig.console_port.to_string())
        .env_remove("HER_RUNTIME_ROOT")
        .env("TZ", "UTC")
        .env("HOME", &ambient)
        .env("USERPROFILE", &ambient)
        .env("APPDATA", ambient.join("Roaming"))
        .env("LOCALAPPDATA", ambient.join("Local"))
        .env("HER_TEST_FAKE_CURL", fake_curl)
        .stdout(Stdio::from(log("candidate-out.log")))
        .stderr(Stdio::from(log("candidate-err.log")));
    seed_reserved_fixture(&mut command, &rig.root);
    hide_window(&mut command);
    rig.candidate = Some(command.spawn().expect("spawn candidate"));
    assert!(
        wait_for(LONG, || {
            fs::read_to_string(rig.root.join("candidate-out.log"))
                .unwrap_or_default()
                .matches("connected")
                .count()
                > out_before
        }),
        "bridge never connected"
    );
}

fn voice_seg(url: &str) -> Value {
    json!({"type": "record", "data": {"file": "v.amr", "url": url}})
}

#[test]
fn t249_e2e_chat_and_closed_agent_voice_transcription_opt_in_opt_out_and_silent_activity() {
    let stt = start_t249_stt("<|zh|>你好世界 SECRET249E2E");
    let mut rig = Rig::new(
        "t249-e2e-modes",
        Seed {
            config: json!({
                "allow": {"groups": [GROUP_ID, 420043], "private": [OWNER, STRANGER]},
                "voiceTranscription": {"helper": stt.origin, "timeoutMs": 5000},
                "socialV2": {"context": {"stripFromModelText": ["SECRET249E2E"]}}
            }),
            ..Seed::default()
        },
    );
    let fake_curl = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake_curl);

    // Opt in group:420042 via settings store; leave group:420043 opted out.
    let (status, body) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation": GROUP_KEY, "setting": "conversation.voiceTranscription", "value": true})),
    );
    assert_eq!(status, 200, "{body}");

    rig.push(group_event(
        24910,
        1001,
        "tester",
        "",
        vec![voice_seg("http://8.8.8.8/v-24910.amr")],
    ));
    rig.wait_texts(GROUP_KEY, 2);
    let prompts = rig.wait_prompts(1);
    assert_eq!(
        body_of(&prompts[0].text),
        "tester：[语音转文字] 你好世界 【已隐藏】",
        "opted-in chat mode voice must reach harness prompt filtered by model_view"
    );
    let activity = fs::read_to_string(rig.root.join("data/qq-activity.log")).unwrap_or_default();
    assert!(
        activity.contains("[语音]") && !activity.contains("你好世界"),
        "{activity}"
    );

    // Opted-out conversation keeps [语音] and never calls the helper.
    rig.push(json!({
        "time": now_ms() / 1000, "self_id": SELF_ID, "post_type": "message", "message_type": "group",
        "sub_type": "normal", "message_id": 24911, "group_id": 420043, "user_id": 1001,
        "sender": {"user_id": 1001, "nickname": "tester", "card": ""},
        "message": [voice_seg("http://8.8.8.8/v-24911.amr")], "raw_message": "x", "font": 0
    }));
    let prompts = rig.wait_prompts(2);
    assert_eq!(body_of(&prompts[1].text), "tester：[语音]");
    assert_eq!(stt.calls.load(Ordering::SeqCst), 1);

    // Silent-mode member voice logs [语音] in qq-activity.log without leaking transcript.
    says(&rig, OWNER_KEY, OWNER, "owner", "/silent");
    rig.wait_texts(OWNER_KEY, 1);
    *lock(&stt.reply_text) = "静默模式秘密内容".to_string();
    rig.push(group_event(
        24912,
        1001,
        "tester",
        "",
        vec![voice_seg("http://8.8.8.8/v-24912.amr")],
    ));
    assert!(wait_for(LONG, || {
        fs::read_to_string(rig.root.join("data/qq-activity.log"))
            .unwrap_or_default()
            .contains("（静默模式）群友 1001：[语音]")
    }));
    let activity = fs::read_to_string(rig.root.join("data/qq-activity.log")).unwrap_or_default();
    assert!(!activity.contains("静默模式秘密内容"), "{activity}");

    // Switch to closed-agent, opt in owner private chat, verify voice transcript reaches prompt.
    let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode": "closed-agent"})));
    assert_eq!(status, 200, "{body}");
    let (status, body) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation": OWNER_KEY, "setting": "conversation.voiceTranscription", "value": true})),
    );
    assert_eq!(status, 200, "{body}");
    *lock(&stt.reply_text) = "私聊语音日程".to_string();
    rig.push(private_event(
        24913,
        OWNER,
        "owner",
        vec![voice_seg("http://8.8.8.8/v-24913.amr")],
    ));
    rig.wait_texts(OWNER_KEY, 3);
    let prompts = rig.wait_prompts(3);
    assert_eq!(
        body_of(&prompts[2].text),
        "【管理员】[语音转文字] 私聊语音日程",
        "opted-in closed-agent voice must reach harness prompt"
    );
}

#[test]
fn t249_e2e_voice_helper_failure_falls_back_and_replay_uses_persisted_transcript() {
    let stt = start_t249_stt("第一条可重放语音");
    let mut rig = Rig::new(
        "t249-e2e-replay",
        Seed {
            config: json!({
                "voiceTranscription": {"helper": stt.origin, "timeoutMs": 5000}
            }),
            ..Seed::default()
        },
    );
    let fake_curl = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake_curl);

    let (status, body) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation": GROUP_KEY, "setting": "conversation.voiceTranscription", "value": true})),
    );
    assert_eq!(status, 200, "{body}");

    // First voice message transcribes, settles, and persists in inbound.db (voice_transcript_cache + inbound_events.transcript).
    rig.push(group_event(
        24920,
        1001,
        "tester",
        "",
        vec![voice_seg("http://8.8.8.8/v-24920.amr")],
    ));
    rig.wait_texts(GROUP_KEY, 2);
    let prompts = rig.wait_prompts(1);
    assert_eq!(
        body_of(&prompts[0].text),
        "tester：[语音转文字] 第一条可重放语音"
    );
    assert_eq!(stt.calls.load(Ordering::SeqCst), 1);

    // Next message with failing helper falls back cleanly to [语音] without blocking the turn.
    stt.fail.store(true, Ordering::SeqCst);
    rig.push(group_event(
        24921,
        1001,
        "tester",
        "",
        vec![voice_seg("http://8.8.8.8/v-24921.amr")],
    ));
    rig.wait_texts(GROUP_KEY, 4);
    let prompts = rig.wait_prompts(2);
    assert_eq!(body_of(&prompts[1].text), "tester：[语音]");
    assert_eq!(stt.calls.load(Ordering::SeqCst), 2);
    assert!(wait_for(LONG, || {
        let Ok(db) = rusqlite::Connection::open_with_flags(
            rig.root.join("data/inbound.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return false;
        };
        let is_handled = |id: &str| {
            db.query_row(
                "SELECT stage FROM inbound_events WHERE event_key = ?1",
                [format!("{GROUP_KEY}|message:{id}")],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .as_deref()
                == Some("handled")
        };
        is_handled("24920")
            && is_handled("24921")
            && rig.ledger().iter().filter(|r| r["k"] == "ended").count() >= 2
    }));

    // Stop candidate, mark 24920 back to `received` to simulate a pre-settlement restart replay,
    // keep helper failing, and restart candidate: replay must use cached transcript without calling helper.
    if let Some(mut c) = rig.candidate.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    {
        let db = rusqlite::Connection::open(rig.root.join("data/inbound.db")).unwrap();
        let changed = db
            .execute(
                "UPDATE inbound_events SET stage = 'received' WHERE event_key = ?1",
                [format!("{GROUP_KEY}|message:24920")],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    start_t249_candidate(&mut rig, &fake_curl);
    rig.wait_texts(GROUP_KEY, 6);
    let prompts = rig.wait_prompts(3);
    assert_eq!(
        body_of(&prompts[2].text),
        "tester：[语音转文字] 第一条可重放语音",
        "replayed voice event must use cached transcript"
    );
    assert_eq!(
        stt.calls.load(Ordering::SeqCst),
        2,
        "replay must not re-call the STT helper"
    );
}

#[test]
fn t541_e2e_replay_reuses_journal_transcript_after_cache_eviction() {
    let stt = start_t249_stt("库内持久转写文本");
    let mut rig = Rig::new(
        "t541-e2e-journal-replay",
        Seed {
            config: json!({
                "voiceTranscription": {"helper": stt.origin, "timeoutMs": 5000}
            }),
            ..Seed::default()
        },
    );
    let fake_curl = install_t249_fake_curl(&rig.root);
    start_t249_candidate(&mut rig, &fake_curl);

    let (status, body) = rig.console(
        "POST",
        "/api/settings/conversation/set",
        Some(&json!({"conversation": GROUP_KEY, "setting": "conversation.voiceTranscription", "value": true})),
    );
    assert_eq!(status, 200, "{body}");

    rig.push(group_event(
        54101,
        1001,
        "tester",
        "",
        vec![voice_seg("http://8.8.8.8/v-54101.amr")],
    ));
    rig.wait_texts(GROUP_KEY, 2);
    let prompts = rig.wait_prompts(1);
    assert_eq!(
        body_of(&prompts[0].text),
        "tester：[语音转文字] 库内持久转写文本"
    );
    assert_eq!(stt.calls.load(Ordering::SeqCst), 1);
    assert!(wait_for(LONG, || {
        let Ok(db) = rusqlite::Connection::open_with_flags(
            rig.root.join("data/inbound.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return false;
        };
        let handled = db
            .query_row(
                "SELECT stage FROM inbound_events WHERE event_key = ?1",
                [format!("{GROUP_KEY}|message:54101")],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .as_deref()
            == Some("handled");
        handled && rig.ledger().iter().any(|r| r["k"] == "ended")
    }));

    if let Some(mut c) = rig.candidate.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    stt.fail.store(true, Ordering::SeqCst);
    assert!(!rig.root.join("data/voice/transcripts.json").exists());
    assert!(!rig.root.join("data/locks/voice-transcripts.lock").exists());
    {
        let db = rusqlite::Connection::open(rig.root.join("data/inbound.db")).unwrap();
        let evicted = db
            .execute("DELETE FROM voice_transcript_cache", [])
            .unwrap();
        assert!(
            evicted >= 1,
            "expected voice_transcript_cache row before eviction"
        );
        let changed = db
            .execute(
                "UPDATE inbound_events SET stage = 'received' WHERE event_key = ?1",
                [format!("{GROUP_KEY}|message:54101")],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    start_t249_candidate(&mut rig, &fake_curl);
    rig.wait_texts(GROUP_KEY, 4);
    let prompts = rig.wait_prompts(2);
    assert_eq!(
        body_of(&prompts[1].text),
        "tester：[语音转文字] 库内持久转写文本",
        "replayed voice event must reuse persisted journal transcript after voice_transcript_cache eviction"
    );
    assert_eq!(
        stt.calls.load(Ordering::SeqCst),
        1,
        "replay must make 0 extra HTTP STT requests"
    );
}

#[test]
fn t198_chat_and_closed_agent_hold_and_replay_across_unreadable_config() {
    let mut rig = Rig::new(
        "t198-hold-chat-ca",
        Seed {
            config: json!({
                "allow": {"groups": [], "private": []},
                "allowAllWhenEmpty": true,
            }),
            ..Seed::default()
        },
    );
    rig.start();

    // 1. Chat mode with allowAllWhenEmpty: break config.json, send a group message, restore config.json.
    let cfg_path = rig.root.join("config/config.json");
    let saved_cfg = fs::read(&cfg_path).expect("read config.json");
    fs::write(&cfg_path, "{ unreadable for t198 chat").expect("break config.json");

    rig.push(group_event(
        19801,
        1001,
        "tester",
        "",
        vec![text_seg("chat while unreadable")],
    ));
    assert!(
        wait_for(LONG, || {
            let Ok(db) = rusqlite::Connection::open_with_flags(
                rig.root.join("data/inbound.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ) else {
                return false;
            };
            db.query_row(
                "SELECT stage FROM inbound_events WHERE event_key = ?1",
                [format!("{GROUP_KEY}|message:19801")],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .as_deref()
                == Some("received")
        }),
        "chat mode must journal and hold inbound message while config.json is unreadable"
    );

    fs::write(&cfg_path, &saved_cfg).expect("restore config.json");
    assert_eq!(
        rig.wait_texts(GROUP_KEY, 2),
        vec![ACK.to_string(), "synthetic reply".to_string()],
        "held chat message must replay and reply once config.json is readable again"
    );

    // 2. Switch to closed-agent mode (where allow.private is empty, only ownerQQ is admitted):
    // break config.json, send owner private message, restore config.json, verify replay.
    let (status, body) = rig.console("POST", "/api/mode", Some(&json!({"mode": "closed-agent"})));
    assert_eq!(status, 200, "{body}");

    let saved_ca_cfg = fs::read(&cfg_path).expect("read closed-agent config.json");
    fs::write(&cfg_path, "{ unreadable for t198 closed-agent").expect("break config.json");

    rig.push(private_event(
        19802,
        OWNER,
        "owner",
        vec![text_seg("closed-agent while unreadable")],
    ));
    assert!(
        wait_for(LONG, || {
            let Ok(db) = rusqlite::Connection::open_with_flags(
                rig.root.join("data/inbound.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ) else {
                return false;
            };
            db.query_row(
                "SELECT stage FROM inbound_events WHERE event_key = ?1",
                [format!("{OWNER_KEY}|message:19802")],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .as_deref()
                == Some("received")
        }),
        "closed-agent mode must journal and hold owner message while config.json is unreadable"
    );

    fs::write(&cfg_path, &saved_ca_cfg).expect("restore closed-agent config.json");
    assert_eq!(
        rig.wait_texts(OWNER_KEY, 2),
        vec![ACK.to_string(), "synthetic reply".to_string()],
        "held closed-agent message must replay and reply once config.json is readable again"
    );
}
