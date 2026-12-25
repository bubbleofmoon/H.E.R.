//! Foreground progress with a cold, ready or stalled checkpoint worker.
use super::*;

#[tokio::test(flavor = "current_thread")]
async fn idle_cold_admission_reads_only_a_recent_tail_and_reports_the_gap() {
    let rig = rig("cold-tail", window_40k(), |_| {
        panic!("reply started a summary")
    })
    .await;
    rig.seed(1..=65, |n| format!("complete-round-{n}."), json!({}));
    let body = rig
        .turn("tail", "newest correction", answer("done", 20))
        .await;
    let sent = texts(&body);
    assert!(
        !contains(&sent, "complete-round-1."),
        "cold arrival loaded the full history"
    );
    assert!(contains(&sent, "complete-round-2."));
    assert!(contains(&sent, "complete-round-65."));
    assert_eq!(sent.last().unwrap(), "newest correction");
    let receipt = rig.events("history_window").pop().unwrap();
    assert_eq!(receipt["gap"], true);
    assert_eq!(receipt["facts"], 128);
    assert_eq!(receipt["through"], 0);
    assert_eq!(receipt["candidate"], "absent");
    assert!(rig.events("checkpoint").is_empty());
    assert_eq!(
        rig.events("assistant").len(),
        66,
        "history must remain intact"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn idle_admission_ignores_metadata_outside_the_retained_turns() {
    let rig = rig("displaced", window_40k(), |_| panic!("foreground started a summary")).await;
    rig.seed(1..=65, |n| format!("original-{n}."), json!({}));
    // An invalid legacy section in the discarded round must not be read or
    // associated with the retained 64 rounds. Its independent history stays intact.
    let db = rig.db();
    db.execute(
        "INSERT INTO events(session_id,turn_id,kind,payload,created_ms)
         SELECT session_id,id,'wake_briefing',?1,1 FROM turns WHERE id='seed-1'",
        [json!({"pending":{"full":"invalid"}}).to_string()],
    ).unwrap();
    drop(db);
    let body = rig.turn("bounded", "latest", answer("done", 20)).await;
    let sent = texts(&body);
    assert!(!contains(&sent, "original-1."));
    assert!(contains(&sent, "original-2."));
    assert_eq!(sent.last().unwrap(), "latest");
    assert_eq!(rig.events("history_window").last().unwrap()["facts"], 128);
}

#[tokio::test(flavor = "current_thread")]
async fn idle_policy_uses_the_same_route_lifetime_and_threshold_as_the_worker() {
    let rig = rig("idle-policy", json!({
        "routes":[{"id":"a","model":"first"},{"id":"b","model":"second"}],
        "cacheTtlMinutes":{"a":2.5},
        "rotation":{"caps":{"a":4200,"default":5300}}
    }), |_| panic!("preview invoked the model")).await;
    let (status, body) = crate::console::admin_request(&rig.context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["routes"][0]["idlePolicy"], json!({"cacheTtlMinutes":2.5,"inputTokenCap":4200}));
    assert_eq!(body["routes"][1]["idlePolicy"], json!({"cacheTtlMinutes":null,"inputTokenCap":5300}));
}

#[tokio::test(flavor = "current_thread")]
async fn idle_stale_selection_cannot_repeat_a_later_joint_attempt() {
    let mut rig = rig("stale-scan", rotating(json!({})), |_| Err(ModelError("timeout"))).await;
    rig.cfg["memory"]["learning"]["mode"] = json!("shared");
    rig.mimic();
    let original = rig.history_row(OWNER, 1, "first eligible");
    rig.history_seed("selected", json!({"messages":[original],"padding":"山".repeat(5_000)}));
    rig.sleep(10);
    let mut scan = store::preparation::Cursor::default();
    let page = scan.page(&rig.context).unwrap();
    let selected = page.iter().find(|row| row.key == OWNER).unwrap();
    assert!(matches!(rig.run_digest(), crate::task_runs::Finish::Failed { .. }));
    let first = rig.summaries();
    assert_eq!(first.len(), 1);
    assert!(first[0].1.contains("【仅整理这些原话】"));
    let result = crate::digest::prepare_checkpoint(&rig.context, &selected.key, &AtomicBool::new(false));
    assert_eq!(rig.summaries().len(), 1, "stale selection paid for the same checkpoint twice");
    assert_eq!(result, Ok(false));
}

#[tokio::test(flavor = "current_thread")]
async fn idle_lease_claim_cannot_grant_learning_to_a_newly_temporary_conversation() {
    let mut rig = rig("veto-after-claim", rotating(json!({})), |_| {
        Ok(json!({"memory":{"complete":true,"sources":[1],"memories":[],"cards":[],"events":[]}}).to_string())
    }).await;
    rig.mimic();
    rig.history_row(OWNER, 1, "unshared original");
    let context = rig.context.clone();
    store::extraction::AFTER_CLAIM.set(Some(Box::new(move || {
        crate::settings::apply_conversation(
            &context, OWNER, "conversation.temporary", &json!(true), "fixture", "console",
        ).unwrap();
    })));
    rig.digest();
    assert!(store::extraction::AFTER_CLAIM.take().is_none(), "lease was never acquired");
    assert!(rig.summaries().is_empty(), "scheduled learning ignored the new scoped veto");
    let memory = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    assert!(memory.for_reader(OWNER).digest_cursor("msg").unwrap().is_none());
}

fn bytes_of_candidate(rig: &Rig) -> String {
    rig.db()
        .query_row(
            "SELECT candidate FROM history_extraction WHERE conversation=?1",
            [OWNER],
            |row| row.get(0),
        )
        .unwrap()
}

fn replace_candidate(rig: &Rig, packet: impl ToString) {
    rig.db()
        .execute(
            "UPDATE history_extraction SET candidate=?2 WHERE conversation=?1",
            rusqlite::params![OWNER, packet.to_string()],
        )
        .unwrap();
}

fn desired(rig: &Rig, state: crate::lifecycle::DesiredState) {
    let now = crate::parity_clock::now_ms();
    let until = (state == crate::lifecycle::DesiredState::Maintenance).then_some(now + 60_000);
    crate::lifecycle::DesiredStore::new(rig.root.join("data/lifecycle"))
        .write(state, "fixture", "fixture", until, now)
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn idle_restore_rejects_archived_drafts_and_keeps_live_preparation_spend() {
    let rig = rig("restore-draft", rotating(json!({})), |_| {
        Ok("archived draft".into())
    })
    .await;
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    rig.sleep(4);
    assert_eq!(rig.prepare(), Ok(true));
    let live = crate::turn_ledger::snapshot_live(&rig.context).unwrap();
    // The restored database has the draft, but an older view of spend.
    rig.db()
        .execute("DELETE FROM checkpoint_attempts", [])
        .unwrap();
    crate::turn_ledger::restore_live_snapshot(&rig.context, &live, true).unwrap();
    let body = rig
        .turn("after-restore", "new instructions", answer("settled", 30))
        .await;
    assert!(
        !contains(&texts(&body), "archived draft"),
        "restore revived an archived preparation"
    );
    assert_eq!(
        rig.db()
            .query_row("SELECT sum(measured) FROM checkpoint_attempts", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        92
    );
    assert!(rig.events("checkpoint").is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn idle_bounded_preparation_uses_only_whole_rounds_before_an_oversized_barrier() {
    let rig = rig("barrier", window_40k(), |_| Ok("intact prefix".into())).await;
    rig.seed(1..=21, long_prompt, json!({}));
    // A later unreadable fact beyond the byte limit cannot affect a complete
    // earlier prefix. Its own turn is ineligible for either window.
    rig.db().execute(
        "INSERT INTO events(session_id,turn_id,kind,payload,created_ms)
         SELECT session_id,id,'tool_result',printf('%*s',?1,'large'),0 FROM turns WHERE id='seed-21'",
        [9*1024*1024],
    ).unwrap();
    assert_eq!(
        rig.prepare(),
        Ok(true),
        "background capture read past its first complete slice"
    );
    let body = rig.turn("after-barrier", "newest", answer("ok", 12)).await;
    assert!(contains(&texts(&body), "intact prefix"));
    assert!(!contains(&texts(&body), "第21轮"));
    assert_eq!(rig.events("history_window").last().unwrap()["gap"], true);
    let input = rig.summaries().pop().unwrap().1;
    assert!(input.contains("第1轮") && !input.contains("第20轮"));
}

fn seed_other(rig: &Rig, marker: &str) {
    let key = "group:401";
    let token = crate::social_state::ensure_or_rotate(&rig.context, key, false).unwrap();
    let mut request = rig.request("group-source", &format!("{marker} {}", "山".repeat(4_200)));
    request.conversation = key.into();
    request.generation = crate::social_state::generation(&token);
    request.tools = Tools::empty();
    let store = store::Store::open(&rig.context).unwrap();
    store.admit(&request).unwrap();
    let event = Event::Assistant {
        text: "好的1".into(),
        message: ChatMessage::assistant("好的1"),
        raw: json!({"captured_usage":{"prompt_tokens":20_000}}),
    };
    store
        .finish(
            &request.id,
            &Status::Completed("好的1".into()),
            Some(&event),
        )
        .unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn idle_owner_rollback_does_not_revive_a_rejected_draft() {
    for responses in [false, true] {
        let mut policy = if responses {
            responses_rotation()
        } else {
            rotating(json!({}))
        };
        policy["preparation"] = json!({"enabled":true});
        let mut rig = rig("rollback", policy, |_| Ok("old draft".into())).await;
        rig.seed(
            1..=3,
            long_prompt,
            json!({"captured_usage":{"prompt_tokens":20_000}}),
        );
        rig.sleep(4);
        assert_eq!(rig.prepare(), Ok(true));
        for (id, enabled) in [("off", false), ("on", true)] {
            rig.cfg["harness"]["preparation"]["enabled"] = json!(enabled);
            std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
            let reply = if responses {
                responses_fixture("reply", true)
            } else {
                answer("reply", 12)
            };
            let body = rig.turn(id, "new correction", reply).await;
            let lines = if responses {
                responses_texts(&body)
            } else {
                texts(&body)
            };
            assert_eq!(lines.last().unwrap(), "new correction");
            assert!(
                !contains(&lines, "old draft"),
                "a withdrawn draft revived after rollback"
            );
        }
        assert!(rig.events("checkpoint").is_empty());
        assert_eq!(rig.summaries().len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn idle_policy_read_contended_at_admission_falls_back_without_joining_the_reader() {
    let rig = rig("policy-busy", rotating(json!({})), |_| {
        Ok("validated draft".into())
    })
    .await;
    crate::evolution_store::with_write_tx_at_root(rig.context.runtime_root(), |_| Ok(())).unwrap();
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    rig.sleep(4);
    assert_eq!(rig.prepare(), Ok(true));
    let request = rig.request("slow-verify", "latest correction");
    let db = rusqlite::Connection::open(rig.root.join("data/evolution.db")).unwrap();
    db.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE;BEGIN EXCLUSIVE;DELETE FROM evolution_meta WHERE 0;",
    )
    .unwrap();
    let started = std::time::Instant::now();
    let mut turn = Harness::open(&rig.context).unwrap().admit(request).unwrap();
    let elapsed = started.elapsed();
    db.execute_batch("ROLLBACK;").unwrap();
    drop(db);
    assert!(
        elapsed < Duration::from_secs(2),
        "optional policy read held arrival for {elapsed:?}"
    );
    let server = serve(rig.model.clone(), vec![answer("done", 12)]);
    assert_eq!(turn.wait().await, Ok("done".into()));
    let wire = server.await.unwrap().pop().unwrap();
    assert!(!contains(&texts(&wire), "validated draft"));
    assert_eq!(
        rig.events("history_window").last().unwrap()["candidate"],
        "slow"
    );
    assert!(rig.events("checkpoint").is_empty());
    let next = rig.turn("unblocked", "continue", answer("ok", 20)).await;
    assert!(contains(&texts(&next), "validated draft"));
    assert!(contains(&texts(&next), "latest correction"));
    assert_eq!(rig.summaries().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn idle_schedule_pause_withdraws_a_shared_reading_before_publication() {
    let mut rig = rig("withdraw-schedule", rotating(json!({})), |n| {
        if n == 1 {
            Ok(
                json!({"summary":"withdrawn draft","memory":{"complete":true,"sources":[1],
                "memories":[],"cards":[],"events":[]}})
                .to_string(),
            )
        } else {
            Ok("summary only".into())
        }
    })
    .await;
    rig.cfg["memory"]["learning"]["mode"] = json!("shared");
    rig.mimic();
    let original = rig.history_row(OWNER, 1, "previous instruction");
    rig.history_seed(
        "source",
        json!({"messages":[original],"padding":"山".repeat(5_000)}),
    );
    rig.sleep(4);
    let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
    crate::schedule::ScheduleStore::new(&rig.context)
        .set_system_paused("memory-digest", true)
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        worker.await.unwrap(),
        Err(crate::digest::DigestError::CancelledAt("cancelled:paused")),
        "paused job published late work"
    );
    assert!(crate::memory::open_store(&rig.context, &rig.cfg)
        .unwrap()
        .for_reader(OWNER)
        .digest_cursor("msg")
        .unwrap()
        .is_none());
    rig.resume_after_failed_reading();
    assert_eq!(rig.prepare(), Ok(true));
    let readings = rig.summaries();
    assert_eq!(readings.len(), 2);
    assert_eq!(readings[1].0, SUMMARY_PROMPT);
    let body = rig
        .turn("later", "latest instruction", answer("ok", 12))
        .await;
    assert!(contains(&texts(&body), "summary only"));
    assert!(!contains(&texts(&body), "withdrawn draft"));
}

fn completed(content: &str, finish: &str) -> String {
    let payload=json!({"id":"idle","object":"chat.completion","created":1,"model":"fake-chat",
        "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":finish}],
        "usage":{"prompt_tokens":74,"completion_tokens":2,"total_tokens":76}}).to_string();
    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len())
}

#[tokio::test(flavor = "current_thread")]
async fn idle_provider_failures_keep_one_charge_no_retries_and_no_public_effect() {
    for (class, wire) in [
        ("quota", Some(status(429))),
        ("backend", Some(status(503))),
        ("refusal", Some(completed("", "content_filter"))),
        ("empty-response", Some(completed("", "stop"))),
        ("backend", Some(completed("ERROR: failed job", "stop"))),
        ("timeout", None),
    ] {
        let mut rig = rig(class, rotating(json!({})), |_| panic!("expected loopback")).await;
        rig.cfg["memory"]["digest"]["timeoutSecs"] = json!(if wire.is_some() { 10 } else { 1 });
        std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string()).unwrap();
        rig.seed(
            1..=3,
            long_prompt,
            json!({"captured_usage":{"prompt_tokens":20_000}}),
        );
        rig.sleep(4);
        let context = RuntimeContext::from_root(&rig.root).unwrap();
        let mut worker = tokio::task::spawn_blocking(move || {
            crate::digest::prepare_checkpoint(&context, OWNER, &AtomicBool::new(false))
        });
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(8), rig.model.accept())
            .await
            .unwrap()
            .unwrap();
        let request = read_body(&mut socket).await;
        assert_ne!(request["stream"], true);
        assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
        if let Some(reply) = wire {
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(4), &mut worker).await;
        drop(socket);
        let outcome = result
            .expect("the worker retried or exceeded its deadline")
            .unwrap();
        assert_eq!(
            outcome,
            Err(crate::digest::DigestError::Model(class)),
            "wrong state for {class}"
        );
        assert_eq!(rig.events("turn_ended").len(), 3);
        assert!(rig.events("checkpoint").is_empty() && rig.events("tool_started").is_empty());
        assert!(!rig.root.join("data/send-outbox.jsonl").exists());
        let ledger = std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl")).unwrap();
        let records: Vec<Value> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        let receipt = &records[1];
        assert_eq!(records[0]["k"], "request");
        assert_eq!(receipt["k"], "turn");
        assert_eq!(records[0]["attemptId"], receipt["attemptId"]);
        let id = receipt["attemptId"].as_str().unwrap();
        let (measured, submitted_ms, candidate_expires): (Option<i64>, i64, Option<i64>) = rig
            .db()
            .query_row(
                "SELECT measured,submitted_ms,candidate_expires_ms FROM checkpoint_attempts WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(measured, receipt["usage"]["total"].as_i64());
        assert!(submitted_ms > 0 && candidate_expires.is_none());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn idle_two_concurrent_arrivals_adopt_exactly_once_and_replay_the_winning_correction() {
    let rig = rig("race", rotating(json!({})), |_| Ok("verified draft".into())).await;
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    rig.sleep(4);
    assert_eq!(rig.prepare(), Ok(true));
    let start = Arc::new(std::sync::Barrier::new(3));
    let mut contenders = Vec::new();
    for (id, message) in [("left", "correction left"), ("right", "correction right")] {
        let request = rig.request(id, message);
        let store = store::Store::open(&rig.context).unwrap();
        let barrier = start.clone();
        contenders.push(std::thread::spawn(move || {
            barrier.wait();
            (id, message, store.admit(&request))
        }));
    }
    start.wait();
    let mut results = contenders
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect::<Vec<_>>();
    results.sort_by_key(|(_, _, result)| result.is_err());
    let (first, message, history) = results.remove(0);
    assert!(history.unwrap().adopted);
    let (second, correction, busy) = results.remove(0);
    assert!(busy.unwrap_err().contains("unfinished turn"));
    let store = store::Store::open(&rig.context).unwrap();
    let answer_event = Event::Assistant {
        text: "settled".into(),
        message: ChatMessage::assistant("settled"),
        raw: json!({}),
    };
    store
        .finish(
            first,
            &Status::Completed("settled".into()),
            Some(&answer_event),
        )
        .unwrap();
    drop(store);
    let body = rig.turn(second, correction, answer("reply", 12)).await;
    let lines = texts(&body);
    assert!(contains(&lines, "verified draft") && contains(&lines, message));
    assert_eq!(lines.last().unwrap(), correction);
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1);
    let id = checkpoints[0]["extractionId"].as_str().unwrap();
    let (submitted, expires, outcome): (i64, i64, String) = rig
        .db()
        .query_row(
            "SELECT submitted_ms,candidate_expires_ms,outcome FROM checkpoint_attempts WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(submitted > 0 && expires > submitted);
    assert_eq!(outcome, "adopted");
    assert_eq!(rig.events("turn_admitted").len(), 5);
    assert_eq!(rig.events("model_attempt_started").len(), 5);
    assert_eq!(rig.summaries().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn idle_matched_arrival_measures_first_dispatch_and_first_useful_result() {
    let mut baseline_input = 0;
    for (case, expected) in [
        ("off", "absent"),
        ("small", "absent"),
        ("near", "absent"),
        ("ready", "adopted"),
        ("failed", "failed"),
        ("cancelled", "cancelled"),
        ("stale", "stale"),
        ("held", "pending"),
    ] {
        let disabled = matches!(case, "off" | "small" | "near");
        let mut policy = rotating(json!({"preparation":{"enabled":!disabled}}));
        if case == "near" {
            assert!(baseline_input > 0);
            policy["contextTokens"] = json!({"fake-chat":baseline_input + u64::from(routes::DEFAULT_MAX_OUTPUT_TOKENS) + 8});
        }
        let mut rig = rig(case, policy, move |_| {
            if case == "failed" {
                Err(ModelError("timeout"))
            } else {
                Ok("verified draft".into())
            }
        })
        .await;
        rig.seed(
            1..=3,
            |i| {
                if case == "small" {
                    format!("第{i}轮")
                } else {
                    long_prompt(i)
                }
            },
            json!({"captured_usage":{"prompt_tokens": if case == "small" { 20 } else { 20_000 }}}),
        );
        rig.sleep(4);
        let mut pending = None;
        match case {
            "off" | "small" | "near" => assert_eq!(rig.prepare(), Ok(false)),
            "failed" => assert!(rig.prepare().is_err()),
            "cancelled" => {
                let flag = Arc::new(AtomicBool::new(false));
                let (release, task) = rig.stall(flag.clone()).await;
                flag.store(true, Ordering::SeqCst);
                release.send(()).unwrap();
                assert_eq!(
                    task.await.unwrap(),
                    Err(crate::digest::DigestError::CancelledAt("cancelled:hold"))
                );
            }
            "held" => pending = Some(rig.stall(Arc::new(AtomicBool::new(false))).await),
            _ => {
                assert_eq!(rig.prepare(), Ok(true));
                if case == "stale" {
                    rig.cfg["harness"]["model"] = json!("new-destination");
                    std::fs::write(rig.root.join("config/config.json"), rig.cfg.to_string())
                        .unwrap();
                }
            }
        }
        let before = std::time::Instant::now();
        let mut turn = rig.admit("return", "latest correction");
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), rig.model.accept())
            .await
            .unwrap()
            .unwrap();
        let sent = read_body(&mut socket).await;
        let received = before.elapsed();
        socket
            .write_all(answer("useful answer", 12).as_bytes())
            .await
            .unwrap();
        assert_eq!(turn.wait().await, Ok("useful answer".into()));
        let useful = before.elapsed();
        if let Some((release, task)) = pending {
            release.send(()).unwrap();
            assert_eq!(task.await.unwrap(), Ok(true));
        }
        let state = rig.events("history_window").pop().unwrap();
        let terminal = rig.events("turn_ended").pop().unwrap();
        assert_eq!(state["candidate"], expected, "{case}");
        assert_eq!(terminal["requests"], 1);
        assert_eq!(terminal["waitMs"], 0);
        assert_eq!(terminal["toolCalls"], 0);
        assert_eq!(rig.events("checkpoint").len(), usize::from(case == "ready"));
        assert_eq!(rig.summaries().len(), usize::from(!disabled));
        let lines = texts(&sent);
        assert_eq!(contains(&lines, "verified draft"), case == "ready");
        assert!(contains(&lines, "第3轮"));
        assert_eq!(lines.last().unwrap(), "latest correction");
        let start = rig.events("model_attempt_started").pop().unwrap();
        let measured = rig.events("model_receipt").pop().unwrap();
        let input = start["estimatedInputTokens"].as_u64().unwrap();
        let capacity =
            budget::window(&rig.cfg, "fake-chat") - u64::from(routes::DEFAULT_MAX_OUTPUT_TOKENS);
        assert!(input <= capacity);
        if case == "off" {
            baseline_input = input;
        } else if case == "near" {
            assert!(
                capacity - input <= 16,
                "near-window fixture missed its boundary"
            );
            assert_eq!(start["omittedRounds"], 0);
        } else if case == "small" {
            assert!(input < baseline_input);
        }
        let mut metrics = json!({"case":case,"receivedUs":received.as_micros(),
            "usefulUs":useful.as_micros(),"facts":state["facts"],"requests":terminal["requests"],
            "input":input,"capacity":capacity,"wireBytes":start["requestBytes"],"omitted":start["omittedRounds"],
            "usage":measured["usage"],"status":state["candidate"]});
        for (name, value) in turn.timing(before, Duration::ZERO) {
            metrics[name] = json!(value);
        }
        assert!(
            metrics["firstDispatchMs"].is_number() && metrics["firstUsefulReplyMs"].is_number()
        );
        println!("idle-trial {metrics}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn idle_civil_day_cap_counts_measured_work_once_and_split_digest_stays_available() {
    let mut fixture = rig("preparation-cap", rotating(json!({})), |_| {
        Ok("ready".into())
    })
    .await;
    fixture.mimic();
    seed_other(&fixture, "same input");
    fixture.seed(
        1..=1,
        |_| format!("same input {}", "山".repeat(4_200)),
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    fixture.sleep(4);
    assert_eq!(
        crate::digest::prepare_checkpoint(&fixture.context, "group:401", &AtomicBool::new(false)),
        Ok(true)
    );
    let (reserved, measured): (i64, i64) = fixture
        .db()
        .query_row(
            "SELECT reserved,measured FROM checkpoint_attempts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(measured, 92);
    assert!(reserved > measured);
    for (amount, accepted) in [(reserved + 91, false), (reserved + 92, true)] {
        fixture.cfg["harness"]["preparation"]["dailyTokenCap"] = json!(amount);
        fixture.mimic();
        assert_eq!(
            fixture.prepare(),
            Ok(accepted),
            "measured plus new reservation at {amount}"
        );
    }
    assert_eq!(fixture.summaries().len(), 2);
    assert_eq!(
        fixture
            .db()
            .query_row("SELECT sum(measured) FROM checkpoint_attempts", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        184
    );

    let mut fixture=rig("digest-separate",rotating(json!({"preparation":{"dailyTokenCap":1}})), |_| {
        Ok(json!({"memory":{"complete":true,"sources":[1],"memories":[],"cards":[],"events":[]}}).to_string())
    }).await;
    fixture.cfg["memory"]["learning"]["mode"] = json!("shared");
    fixture.mimic();
    let row = fixture.history_row(OWNER, 1, "permitted original");
    fixture.history_seed(
        "digest-alone",
        json!({"messages":[row],"padding":"山".repeat(5_000)}),
    );
    fixture.sleep(4);
    assert_eq!(fixture.prepare(), Ok(false));
    assert!(fixture.summaries().is_empty());
    fixture.digest();
    assert_eq!(fixture.summaries().len(), 1);
    let input = &fixture.summaries()[0].1;
    assert!(input.contains("permitted original") && !input.contains(CHAT_LABEL));
    let store = crate::memory::open_store(&fixture.context, &fixture.cfg).unwrap();
    assert_eq!(
        store
            .for_reader(OWNER)
            .digest_cursor("msg")
            .unwrap()
            .unwrap()
            .through,
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn idle_shutdown_drains_http_and_restart_continues_at_the_next_eligible_conversation() {
    use crate::digest::preparation::Worker;
    let mut rig = rig("idle-restart", rotating(json!({})), |_| {
        panic!("real loopback")
    })
    .await;
    rig.mimic();
    seed_other(&rig, "group marker");
    rig.sleep(4);
    let first = Worker::start(RuntimeContext::from_root(&rig.root).unwrap());
    let (mut held, _) = tokio::time::timeout(Duration::from_secs(10), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(contains(
        &texts(&read_body(&mut held).await),
        "group marker"
    ));
    let mut stop = tokio::task::spawn_blocking(move || drop(first));
    if tokio::time::timeout(Duration::from_secs(3), &mut stop)
        .await
        .is_err()
    {
        drop(held);
        let _ = stop.await;
        panic!("shutdown waited for a held model");
    }
    drop(held);
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    rig.sleep(4);
    let next = Worker::start(RuntimeContext::from_root(&rig.root).unwrap());
    let (mut held, _) = tokio::time::timeout(Duration::from_secs(10), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    let sent = texts(&read_body(&mut held).await);
    assert!(
        !contains(&sent, "group marker"),
        "restart retried an uncertain request"
    );
    assert!(contains(&sent, "第1轮"));
    desired(&rig, crate::lifecycle::DesiredState::Maintenance);
    let mut byte = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(3), held.read(&mut byte)).await;
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "maintenance did not cancel model I/O"
    );
    drop(next);
    let db = rig.db();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM checkpoint_attempts WHERE outcome='cancelled'
        AND measured IS NULL AND reserved>0",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    assert!(rig.events("checkpoint").is_empty());
    assert_eq!(rig.events("turn_ended").len(), 4);
}

#[tokio::test(flavor = "current_thread")]
async fn idle_eligibility_uses_real_usage_activity_and_the_active_route() {
    let mut unexpected = Vec::new();
    for (case, input, minutes, expected) in [
        ("missing-lifetime", Some(20_001), 30, false),
        ("unknown", None, 30, false),
        ("inconsistent", Some(20_001), 30, false),
        ("below", Some(19_999), 4, false),
        ("too-early", Some(20_001), 3, false),
        ("at", Some(20_000), 4, true),
        ("above", Some(20_001), 4, true),
        ("pressure", None, 0, true),
        ("both", Some(20_001), 4, true),
    ] {
        let mut cfg = rotating(json!({}));
        if matches!(case, "missing-lifetime" | "pressure") {
            cfg["cacheTtlMinutes"] = json!({"different":1});
        }
        if matches!(case, "pressure" | "both") {
            cfg["contextTokens"] = json!({"fake-chat":16_000});
            cfg["historyShare"] = json!(0.1);
        }
        let rig = rig(case, cfg, |_| Ok("prepared once".into())).await;
        let mut raw = json!({"captured_usage":{"prompt_tokens":input,
            "prompt_tokens_details":{"cached_tokens":30}}});
        if case == "inconsistent" {
            raw["captured_usage"]["total_tokens"] = json!(10);
        }
        rig.seed(1..=3, long_prompt, raw);
        rig.sleep(minutes);
        let result = rig.prepare();
        if result != Ok(expected) {
            unexpected.push((case, result));
        }
        assert_eq!(rig.prepare(), Ok(false), "duplicate producer {case}");
        assert!(rig.summaries().len() <= 1);
        assert_eq!(rig.events("turn_admitted").len(), 3);
        assert!(rig.events("checkpoint").is_empty());
    }
    assert!(
        unexpected.is_empty(),
        "wrong preparation triggers: {unexpected:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn idle_preparation_is_governed_separately_from_digest_and_yields_to_foreground_work() {
    let mut paid = Vec::new();
    for cause in [
        "disabled",
        "exclusive",
        "cap",
        "stopped",
        "maintenance",
        "active",
        "allowed",
    ] {
        let prep = match cause {
            "disabled" => json!({"enabled":false}),
            "exclusive" => json!({"exclusive":true}),
            "cap" => json!({"dailyTokenCap":10}),
            _ => json!({}),
        };
        let rig = rig(cause, rotating(json!({"preparation":prep})), |_| {
            Ok("one paid job".into())
        })
        .await;
        rig.seed(
            1..=3,
            long_prompt,
            json!({"captured_usage":{"prompt_tokens":20_000}}),
        );
        rig.sleep(4);
        match cause {
            "stopped" => desired(&rig, crate::lifecycle::DesiredState::Stopped),
            "maintenance" => desired(&rig, crate::lifecycle::DesiredState::Maintenance),
            "active" => {
                let mut other = rig.request("other-active", "different conversation");
                other.conversation = "private:777".into();
                other.tools = Tools::empty();
                store::Store::open(&rig.context)
                    .unwrap()
                    .admit(&other)
                    .unwrap();
            }
            _ => {}
        }
        let result = rig.prepare();
        if !rig.summaries().is_empty() {
            paid.push(cause);
        }
        if cause == "allowed" {
            assert_eq!(result, Ok(true));
        }
    }
    assert_eq!(paid, ["allowed"], "an ineligible job spent tokens");
}

#[tokio::test(flavor = "current_thread")]
async fn idle_cancel_interrupts_a_submitted_one_shot_and_keeps_the_unknown_charge() {
    let rig = rig("interrupt", rotating(json!({})), |_| {
        panic!("real loopback only")
    })
    .await;
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"prompt_tokens":20_000}}),
    );
    rig.sleep(4);
    let context = RuntimeContext::from_root(&rig.root).unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let stop = flag.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        crate::digest::prepare_checkpoint(&context, OWNER, &stop)
    });
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(8), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    let body = read_body(&mut socket).await;
    assert!(body["tools"].as_array().is_none_or(Vec::is_empty));
    assert_ne!(body["stream"], true);
    flag.store(true, Ordering::SeqCst);
    let stopped = tokio::time::timeout(Duration::from_secs(2), &mut worker).await;
    drop(socket);
    let outcome = match stopped {
        Ok(done) => done.unwrap(),
        Err(_) => {
            let _ = worker.await;
            panic!("cancelled extraction still waited for the held provider")
        }
    };
    assert_eq!(
        outcome,
        Err(crate::digest::DigestError::CancelledAt("cancelled:hold"))
    );
    let ledger = std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl")).unwrap();
    let charges: Vec<Value> = ledger
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(charges.len(), 2);
    assert_eq!(charges[0]["k"], "request");
    assert_eq!(charges[1]["k"], "turn");
    assert_eq!(charges[0]["attemptId"], charges[1]["attemptId"]);
    assert_eq!(charges[1]["usage"]["state"], "unavailable");
    assert_eq!(charges[0]["job"], "summary");
    assert_eq!(charges[0]["usage"]["state"], "unavailable");
    assert!(charges[0]["attemptId"].is_string());
    assert!(rig.events("checkpoint").is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn idle_unproven_packets_never_displace_the_previous_checkpoint() {
    for cause in [
        "missing-summary",
        "anchors",
        "prefix",
        "expired",
        "oversize",
        "ready",
    ] {
        let rig = rig(cause, rotating(json!({})), |n| {
            Ok(format!("continuation-{n}"))
        })
        .await;
        rig.seed(
            1..=5,
            long_prompt,
            json!({"captured_usage":{"prompt_tokens":20_000}}),
        );
        rig.sleep(4);
        assert_eq!(rig.prepare(), Ok(true));
        rig.turn("first", "middle", answer("first answer", 20_000))
            .await;
        let prior = rig.events("checkpoint")[0]["through"].clone();
        rig.seed(
            6..=10,
            long_prompt,
            json!({"captured_usage":{"prompt_tokens":20_000}}),
        );
        rig.sleep(4);
        assert_eq!(rig.prepare(), Ok(true));
        let mut candidate: Value = serde_json::from_str(&bytes_of_candidate(&rig)).unwrap();
        match cause {
            "missing-summary" => candidate["checkpoint"]["summary"] = Value::Null,
            "anchors" => candidate["checkpoint"]["anchors"] = json!([{"seq":2}]),
            "prefix" => {
                let latest: i64 = rig
                    .db()
                    .query_row(
                        "SELECT max(seq) FROM events WHERE kind='assistant'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                candidate["checkpoint"]["through"] = json!(latest);
            }
            "expired" => candidate["expires"] = json!(0),
            "oversize" => candidate["checkpoint"]["summary"] = json!("x".repeat(300 * 1024)),
            _ => {}
        }
        replace_candidate(&rig, candidate);
        let body = rig
            .turn("verify", "last correction", answer("done", 20))
            .await;
        let lines = texts(&body);
        assert_eq!(lines.last().unwrap(), "last correction");
        let receipts = rig.events("checkpoint");
        let history = rig.events("history_window").pop().unwrap();
        assert_eq!(rig.summaries().len(), 2);
        if cause == "ready" {
            assert_eq!(receipts.len(), 2);
            assert!(contains(&lines, "continuation-2"));
            assert_eq!(history["candidate"], "adopted");
        } else {
            assert_eq!(receipts.len(), 1, "unproven candidate adopted for {cause}");
            assert_eq!(history["through"], prior);
            assert!(contains(&lines, "continuation-1"), "{cause}");
            assert!(contains(&lines, "第6轮"), "{cause}");
            assert_eq!(
                history["candidate"],
                if cause == "expired" {
                    "expired"
                } else {
                    "invalid"
                }
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn idle_responses_foreground_dispatches_and_finishes_while_preparation_is_held() {
    let rig = rig("responses-held", responses_rotation(), |_| {
        Ok("verified draft".into())
    })
    .await;
    rig.seed(
        1..=3,
        long_prompt,
        json!({"captured_usage":{"input_tokens":20_000,"output_tokens":3,"total_tokens":20_003}}),
    );
    rig.sleep(4);
    let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
    assert_eq!(rig.summaries().len(), 1);

    // Hold the background model's completion until the foreground wire and
    // useful reply are both observed. No timing threshold proves causality.
    let before = std::time::Instant::now();
    let mut turn = rig.admit("return", "latest correction");
    let (mut foreground, _) = tokio::time::timeout(Duration::from_secs(10), rig.model.accept())
        .await
        .unwrap()
        .unwrap();
    let wire = read_body(&mut foreground).await;
    let received = before.elapsed();
    assert_eq!(wire["stream"], true);
    assert_eq!(wire["store"], false);
    let lines = responses_texts(&wire);
    assert!(contains(&lines, "第3轮"));
    assert_eq!(lines.last().unwrap(), "latest correction");
    assert!(!contains(&lines, "verified draft"));
    foreground
        .write_all(responses_fixture("useful answer", true).as_bytes())
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), turn.wait())
            .await
            .unwrap(),
        Ok("useful answer".into())
    );
    let useful = before.elapsed();
    assert!(
        !worker.is_finished(),
        "foreground waited for the background job to retire"
    );
    assert_eq!(
        rig.events("history_window").last().unwrap()["candidate"],
        "pending"
    );
    assert!(rig.events("checkpoint").is_empty());
    let terminal = rig.events("turn_ended").last().unwrap().clone();
    assert_eq!(terminal["requests"], 1);
    assert_eq!(terminal["waitMs"], 0);
    let mut metrics = json!({"protocol":"responses","case":"held","receivedUs":received.as_micros(),
        "usefulUs":useful.as_micros(),"requests":terminal["requests"]});
    for (name, value) in turn.timing(before, Duration::ZERO) {
        metrics[name] = json!(value);
    }
    assert!(metrics["firstDispatchMs"].is_number() && metrics["firstUsefulReplyMs"].is_number());
    println!("idle-responses-trial {metrics}");

    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap(), Ok(true));
    let next = rig
        .turn("later", "continue", responses_fixture("done", true))
        .await;
    let next_lines = responses_texts(&next);
    assert!(contains(&next_lines, "verified draft"));
    assert!(contains(&next_lines, "latest correction"));
    assert_eq!(rig.events("checkpoint").len(), 1);
    assert_eq!(
        rig.events("history_window").last().unwrap()["candidate"],
        "adopted"
    );
}
