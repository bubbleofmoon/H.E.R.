//! Reopened records, provider boundary and failure evidence for independent results.
use super::*;

const KEY: &str = OWNER;

fn work_coverage(rig: &Rig) -> Value {
    let context = RuntimeContext::from_root(&rig.root).unwrap();
    let (status, body) =
        crate::console::admin_request(&context, "GET", "/api/settings/models", None);
    assert_eq!(status, 200, "{body}");
    body["workCoverage"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn work_coverage_keeps_the_submitted_reason_separate_from_current_policy() {
    for (scenario, policy, last) in [
        ("temporary", "eligible", "temporary"),
        ("disabled", "learningDisabled", "learningDisabled"),
        ("scheduled", "scheduledOnly", "scheduledOnly"),
        ("off", "digestDisabled", "digestDisabled"),
        ("pause", "digestPaused", "digestPaused"),
        ("budget", "eligible", "digestBudget"),
        ("chars", "eligible", "digestBudget"),
        ("seen", "eligible", "noOverlap"),
        ("failure", "eligible", "failed"),
        ("together", "eligible", "shared"),
    ] {
        let mut rig = rig(scenario, rotating(json!({})), move |n| {
            match (scenario, n) {
                ("seen", 1) => Ok(json!({"memory":complete(&[1])}).to_string()),
                ("failure", _) => Err(ModelError("timeout")),
                ("together", _) => {
                    Ok(json!({"summary":"retained", "memory":complete(&[1])}).to_string())
                }
                _ => Ok("continuation".into()),
            }
        })
        .await;
        rig.sharing();
        match scenario {
            "temporary" => rig.cfg["memory"]["temporary"] = json!(true),
            "disabled" | "scheduled" => rig.cfg["memory"]["learning"]["mode"] = json!(scenario),
            "off" => rig.cfg["memory"]["autoFlush"]["enabled"] = json!(false),
            "pause" => crate::schedule::ScheduleStore::new(&rig.context)
                .set_system_paused("memory-digest-check", true)
                .unwrap(),
            "budget" => rig.cfg["memory"]["digest"]["dailyTokenCap"] = json!(20),
            "chars" => rig.cfg["memory"]["digest"]["maxInputChars"] = json!(1_000),
            _ => {}
        }
        rig.save_config();
        rig.slice(1, "private original");
        if scenario == "seen" {
            rig.digest();
        }
        rig.sleep(10);
        let result = rig.prepare();
        if scenario == "failure" {
            assert_eq!(result, Err(crate::digest::DigestError::Model("timeout")));
        } else {
            assert_eq!(result, Ok(true), "{scenario}");
        }
        let work = work_coverage(&rig);
        assert_eq!(work["lastPreparation"], last, "{scenario}");
        assert_eq!(work["sharing"], policy, "{scenario}");
        assert_eq!(work["pendingPackets"], 0);
        rig.cfg["harness"]["summaries"] = json!(false);
        rig.save_config();
        let changed = work_coverage(&rig);
        assert_eq!(changed["sharing"], "summariesDisabled");
        assert_eq!(changed["lastPreparation"], last);
        assert_eq!(
            rig.summaries().len(),
            if scenario == "seen" { 2 } else { 1 }
        );
    }
}

fn complete(sources: &[i64]) -> Value {
    json!({"complete":true,"sources":sources,"memories":[],"cards":[],"events":[]})
}

#[tokio::test(flavor = "current_thread")]
async fn work_coverage_links_only_matching_submissions_and_committed_originals() {
    for case in ["empty", "missing", "lost-ack", "failed-write", "cancelled"] {
        let mut rig = rig(case, rotating(json!({})), move |_| match case {
            "missing" => Ok(json!({"summary":"valid continuation"}).to_string()),
            "cancelled" => Err(ModelError("cancelled")),
            _ => Ok(json!({"summary":"valid continuation","memory":complete(&[1,2])}).to_string()),
        })
        .await;
        rig.sharing();
        rig.slice(1, "private first");
        rig.slice(2, "private second");
        rig.sleep(10);
        let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
        let during = work_coverage(&rig);
        if case == "lost-ack" {
            rig.db()
                .execute_batch(
                    "CREATE TRIGGER lose_ack BEFORE UPDATE OF pending ON history_extraction
                 WHEN OLD.pending IS NOT NULL AND NEW.pending IS NULL
                 BEGIN SELECT RAISE(ABORT,'lost acknowledgement');END",
                )
                .unwrap();
        }
        if case == "failed-write" {
            crate::memory::open_for_runtime(&rig.context)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER fail_result BEFORE INSERT ON digest_cursor
                 BEGIN SELECT RAISE(ABORT,'write failed');END",
                )
                .unwrap();
        }
        release.send(()).unwrap();
        let result = worker.await.unwrap();
        assert_eq!(during["lastPreparation"], Value::Null);
        assert_eq!(
            during["joint"],
            json!({"submitted":1,"withoutVerifiedDigest":1})
        );
        let pending = matches!(case, "failed-write" | "lost-ack");
        let committed = matches!(case, "empty" | "lost-ack");
        if pending {
            assert_eq!(result, Err(crate::digest::DigestError::Storage));
        } else if case == "cancelled" {
            assert_eq!(
                result,
                Err(crate::digest::DigestError::CancelledAt("cancelled:model-cancelled"))
            );
        } else {
            assert_eq!(result, Ok(true));
        }
        let work = work_coverage(&rig);
        assert_eq!(
            work,
            json!({
                "sharing":"eligible",
                "lastPreparation": if case == "cancelled" { "cancelled" } else { "shared" },
                "digest":{"originals":if committed {2} else {0}, "replies":0, "gaps":0},
                "pendingPackets":i32::from(pending),
                "joint":{"submitted":1,"withoutVerifiedDigest":i32::from(!committed)}
            }),
            "{case}"
        );
        if case == "empty" {
            // A different scope cannot use a matching attempt id to claim credit.
            rig.db()
                .execute(
                    "UPDATE checkpoint_attempts SET conversation='group:102'",
                    [],
                )
                .unwrap();
            assert_eq!(work_coverage(&rig)["joint"]["withoutVerifiedDigest"], 1);
            rig.db()
                .execute("UPDATE checkpoint_attempts SET submitted_ms=NULL", [])
                .unwrap();
            let unknown = work_coverage(&rig);
            assert_eq!(unknown["joint"], Value::Null);
            assert_eq!(unknown["lastPreparation"], Value::Null);
        }
    }
}

impl Rig {
    fn sharing(&mut self) {
        self.mimic();
        self.cfg["memory"]["learning"]["mode"] = json!("shared");
        self.cfg["memory"]["autoFlush"]["minIntervalMinutes"] = json!(0);
        self.save_config();
    }

    fn save_config(&self) {
        std::fs::write(self.root.join("config/config.json"), self.cfg.to_string()).unwrap();
    }

    fn slice(&self, id: i64, text: &str) -> i64 {
        let row = self.history_row(KEY, id, text);
        self.history_seed(
            &format!("source-{id}"),
            json!({"messages":[row],"padding":"山".repeat(5_000)}),
        )
    }

    fn memory_cursor(&self, space: &str) -> Option<crate::memory::DigestCursor> {
        let store = crate::memory::open_store(&self.context, &self.cfg).unwrap_or_else(|_| panic!("digest cursor read"));
        store.for_reader(KEY).digest_cursor(space).unwrap_or_else(|_| panic!("digest cursor read"))
    }

    fn replace_memory_store(&self) {
        let path = self.root.join("data/memory.db");
        let retired = self.root.join("data/retired.db");
        std::fs::rename(&path, &retired).unwrap();
        assert!(self.memory_cursor("msg").is_none());
        // Windows can preserve the creation time when a name is reused.
        // Exercise that case even on volumes where it doesn't happen naturally.
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTimesExt;
            let created = retired.metadata().unwrap().created().unwrap();
            let replacement = std::fs::File::options().write(true).open(path).unwrap();
            replacement
                .set_times(std::fs::FileTimes::new().set_created(created))
                .unwrap();
            assert_eq!(replacement.metadata().unwrap().created().unwrap(), created);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_four_limits_restart_on_the_exact_uncovered_round_for_both_results() {
    let mut rig = rig("four-limits", rotating(json!({})), |n| {
        if n == 2 {
            return Err(ModelError("timeout"));
        }
        let slice = if n == 1 { 1 } else { (n - 1) as i64 };
        let sources: Vec<_> = ((slice - 1) * 2 + 1..=(slice * 2).min(10)).collect();
        Ok(
            json!({"summary":format!("first fact and correction {slice}"),
            "memory":complete(&sources)})
            .to_string(),
        )
    })
    .await;
    rig.sharing();
    rig.cfg["memory"]["digest"] = json!({"dailyTokenCap":1_000_000,"maxInputChars":100_000});
    rig.save_config();
    let mut positions = Vec::new();
    for i in 1..=10 {
        let marker = match i {
            1 => "first fact",
            5 => "correction one",
            6 => "correction two",
            10 => "last fact",
            _ => "middle",
        };
        let row = rig.history_row(
            KEY,
            i,
            &format!("source-{i}-start {marker} {} end-{i}", "史".repeat(10_000)),
        );
        positions.push(rig.history_seed(&format!("seed-{i}"), json!({"messages":[row]})));
    }
    for slice in 0..5 {
        rig.sleep(10);
        if slice == 1 {
            assert_eq!(
                rig.prepare(),
                Err(crate::digest::DigestError::Model("timeout"))
            );
            assert_eq!(rig.events("checkpoint").len(), 1);
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 2);
            let reopened = store::Store::history_for_extraction(&rig.context, KEY, &rig.generation)
                .unwrap()
                .unwrap();
            assert_eq!(reopened.through, positions[1]);
            assert_eq!(reopened.rounds[0].through, positions[2]);
            rig.resume_after_failed_reading();
        }
        assert_eq!(rig.prepare(), Ok(true), "slice {slice}");
        let seen = rig.summaries();
        let input = &seen.last().unwrap().1;
        assert!(text_tokens(input) <= SUMMARY_INPUT_TOKENS);
        assert!(input.contains(&format!("source-{}-start", 2 * slice + 1)));
        assert!(input.contains(&format!("source-{}-start", 2 * slice + 2)));
        assert!(!input.contains(&format!("source-{}-start", 2 * slice + 3)));
        if slice > 0 {
            assert!(input.contains(PREVIOUS_LABEL));
        }
        if slice == 1 {
            assert_eq!(
                seen[1], seen[2],
                "the unproven slice must be identical on retry"
            );
        }
        if slice == 2 {
            assert!(input.contains("correction one") && input.contains("correction two"));
        }
        assert_eq!(
            rig.memory_cursor("msg").unwrap().through,
            (2 * slice + 2) as i64
        );
        rig.turn(
            &format!("adopt-{slice}"),
            "recent correction",
            answer("done", 30_000),
        )
        .await;
        let checkpoints = rig.events("checkpoint");
        assert_eq!(checkpoints.len(), slice + 1);
        assert_eq!(checkpoints[slice]["through"], positions[2 * slice + 1]);
    }
    let seen = rig.summaries();
    assert_eq!(seen.len(), 6);
    assert!(seen.first().unwrap().1.contains("first fact"));
    assert!(seen.last().unwrap().1.contains("last fact"));
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_valid_summary_keeps_unproven_memory_pending_and_rejects_fragments() {
    for (case, memory) in [
        ("absent", Value::Null),
        (
            "bad",
            json!({"complete":true,"sources":[1],"memories":false,"cards":[],"events":[]}),
        ),
        (
            "partial",
            json!({"complete":false,"sources":[1],"memories":[],"cards":[],"events":[]}),
        ),
        (
            "foreign",
            json!({"complete":true,"sources":[1],"memories":[
            {"seq":2,"quote":"同样","content":"同样"}],"cards":[],"events":[]}),
        ),
        (
            "preference",
            json!({"complete":true,"sources":[1],"memories":[
            {"seq":1,"quote":"这次用英文","content":"以后用英文"}],"cards":[],"events":[]}),
        ),
    ] {
        let mut rig = rig(case, rotating(json!({})), move |n| {
            if n == 1 {
                let mut envelope = json!({"summary":"保留这次的要求 #1"});
                if !memory.is_null() {
                    envelope["memory"] = memory.clone();
                }
                Ok(envelope.to_string())
            } else {
                Ok(json!({"memory":complete(&[1])}).to_string())
            }
        })
        .await;
        rig.sharing();
        rig.slice(1, "这次用英文。同样");
        rig.sleep(10);
        assert_eq!(rig.prepare(), Ok(true), "{case}");
        assert!(rig.memory_cursor("msg").is_none());
        rig.turn("adopt", "continue", answer("ok", 2)).await;
        assert_eq!(rig.events("checkpoint").len(), 1);
        assert!(rig.memory_cursor("msg").is_none());
        rig.digest();
        assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
        let seen = rig.summaries();
        assert_eq!(seen.len(), 2);
        assert!(!seen[1].0.contains("较早的聊天记录") && !seen[1].1.contains(PREVIOUS_LABEL));
        let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
        assert!(store
            .for_reader(KEY)
            .active_memories_for_hygiene()
            .unwrap()
            .is_empty());
    }
    let mut partial = rig("truncated", rotating(json!({})), |_| {
        Ok(
            r#"{"summary":"looks valid","memory":{"complete":true,"sources":[1],"memories":[]"#
                .into(),
        )
    })
    .await;
    partial.sharing();
    partial.slice(1, "evidence");
    partial.sleep(10);
    assert_eq!(
        partial.prepare(),
        Err(crate::digest::DigestError::Output("malformed-envelope"))
    );
    assert!(partial.memory_cursor("msg").is_none());
    partial.turn("later", "continue", answer("ok", 2)).await;
    assert!(partial.events("checkpoint").is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_valid_memory_survives_invalid_summary_and_does_not_run_twice() {
    let mut rig = rig("memory-wins", rotating(json!({})), |n| {
        Ok(match n {
            1 => json!({"summary":"作为AI","memory":complete(&[1])}).to_string(),
            2 => "补完未保存的摘要".to_owned(),
            _ => panic!("unexpected submission"),
        })
    })
    .await;
    rig.sharing();
    rig.slice(1, "真实证据");
    rig.sleep(10);
    assert_eq!(
        rig.prepare(),
        Err(crate::digest::DigestError::Output("wording"))
    );
    let initial = rig.memory_cursor("msg").unwrap();
    assert_eq!(initial.through, 1);
    assert!(rig.events("checkpoint").is_empty());
    rig.resume_after_failed_reading();
    assert_eq!(rig.prepare(), Ok(true));
    assert_eq!(rig.summaries()[1].0, SUMMARY_PROMPT);
    rig.turn("later", "continue", answer("ok", 2)).await;
    assert_eq!(rig.events("checkpoint").len(), 1);
    rig.digest();
    assert_eq!(rig.summaries().len(), 2);
    assert_eq!(rig.memory_cursor("msg").unwrap(), initial);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_keeps_fresh_digest_work_when_a_prior_only_anchor_changes() {
    for edited in [1, 2] {
        let mut rig = rig("prior-anchor-change", rotating(json!({})), |call| {
            Ok(match call {
                1 => json!({"summary":"先前约定 #1","memory":complete(&[1])}).to_string(),
                2 => {
                    let mut memory = complete(&[2]);
                    memory["memories"] = json!([{"seq":2,"quote":"喜欢骑车","content":"喜欢骑车"}]);
                    json!({"summary":"最新约定 #2","memory":memory}).to_string()
                }
                3 => "新的连续摘要 #2".to_owned(),
                _ => panic!("a verified Digest result cannot be requested again"),
            })
        })
        .await;
        rig.sharing();
        let prior = rig.history_row(KEY, 1, "早先约定 [语音]");
        let prior_key = prior["inboundKey"].as_str().unwrap().to_owned();
        rig.history_seed(
            "prior-voice",
            json!({"messages":[prior],"padding":"山".repeat(5_000)}),
        );
        rig.sleep(10);
        assert_eq!(rig.prepare(), Ok(true));
        // Consume the first completed request's notification before arming a hold.
        rig.summariser.started.notified().await;
        assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
        rig.turn("adopt-prior", "continue", answer("ok", 2)).await;
        assert_eq!(rig.events("checkpoint").len(), 1);

        let fresh = rig.history_row(KEY, 2, "喜欢骑车。[语音]");
        let fresh_key = fresh["inboundKey"].as_str().unwrap().to_owned();
        rig.history_seed(
            "fresh-voice",
            json!({"messages":[fresh],"padding":"山".repeat(5_000)}),
        );
        rig.sleep(10);
        let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
        let seen = rig.summaries();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].1.contains(PREVIOUS_LABEL));
        assert!(seen[1].1.contains("喜欢骑车"));
        assert!(crate::social_state::patch_reserved2_incoming_transcript(
            &rig.context,
            &rig.cfg,
            KEY,
            edited,
            if edited == 1 { &prior_key } else { &fresh_key },
            None,
            None,
            "补充转录",
            false,
        )
        .unwrap());
        release.send(()).unwrap();
        let result = worker.await.unwrap();
        let store = crate::memory::open_for_runtime(&rig.context).unwrap();
        let fresh_receipts: i64 = store
            .query_row(
                "SELECT count(*) FROM digest_coverage WHERE original=2 AND gap IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let notes: i64 = store
            .query_row("SELECT count(*) FROM memory", [], |row| row.get(0))
            .unwrap();
        let used: i64 = store
            .query_row(
                "SELECT sum(tokens_used) FROM digest_token_usage",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(used, 184);
        drop(store);

        if edited == 1 {
            assert_eq!(
                result,
                Err(crate::digest::DigestError::Output("stale-checkpoint"))
            );
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 2);
            assert_eq!((fresh_receipts, notes), (1, 1));
            rig.resume_after_failed_reading();
            assert_eq!(rig.prepare(), Ok(true));
            assert_eq!(rig.summaries()[2].0, SUMMARY_PROMPT);
            rig.digest();
            assert_eq!(rig.summaries().len(), 3);
        } else {
            assert_eq!(
                result,
                Err(crate::digest::DigestError::Output("source-unavailable"))
            );
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
            assert_eq!((fresh_receipts, notes), (0, 0));
        }
        assert_eq!(rig.events("checkpoint").len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_recovers_a_verified_result_after_either_commit_and_lost_acknowledgement() {
    for failure in ["charge", "memory", "ack", "adoption"] {
        let mut rig=rig(failure,rotating(json!({})),|n|{
            assert_eq!(n,1,"a recovered verified result cannot be requested twice");
            let mut memory=complete(&[1]);
            memory["memories"]=json!([{"seq":1,"quote":"喜欢骑车","content":"喜欢骑车"}]);
            memory["cards"]=json!([{"personId":"8808","summary":"喜欢骑车","evidence":[{"seq":1,"quote":"喜欢骑车"}]}]);
            memory["events"]=json!([{"occurredAt":"2025-09-15","participants":["8808"],"summary":"去了海边",
                "sourceSeqs":[1],"quote":"2025-09-15 去了海边"}]);
            Ok(json!({"summary":"接着骑车 #1","memory":memory}).to_string())
        }).await;
        rig.sharing();
        rig.slice(1, "喜欢骑车。2025-09-15 去了海边");
        rig.sleep(10);
        assert!(rig.memory_cursor("msg").is_none());
        let memory = || crate::memory::open_for_runtime(&rig.context).unwrap();
        let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
        // Scheduled work and a second preparation see the same live lease.
        rig.digest();
        assert_eq!(rig.prepare(), Ok(false));
        match failure {
            "charge"=>memory().execute_batch("CREATE TRIGGER fail_charge BEFORE UPDATE OF measured ON digest_reservations
                 BEGIN SELECT RAISE(ABORT,'meter fault');END;").unwrap(),
            "memory"=>memory().execute_batch("CREATE TRIGGER fail_digest BEFORE INSERT ON digest_cursor
                 BEGIN SELECT RAISE(ABORT,'digest fault');END;").unwrap(),
            "ack"=>rig.db().execute_batch("CREATE TRIGGER fail_ack BEFORE UPDATE OF pending ON history_extraction
                WHEN OLD.pending IS NOT NULL AND NEW.pending IS NULL BEGIN SELECT RAISE(ABORT,'lost ack');END;").unwrap(),
            _=>rig.db().execute_batch("CREATE TRIGGER fail_adopt BEFORE INSERT ON events WHEN NEW.kind='checkpoint'
                BEGIN SELECT RAISE(ABORT,'adoption fault');END;").unwrap(),
        }
        release.send(()).unwrap();
        let result = worker.await.unwrap();
        if failure == "adoption" {
            assert_eq!(result, Ok(true));
            let store = store::Store::open(&rig.context).unwrap();
            assert!(store
                .admit(&rig.request("failed-adoption", "pending"))
                .is_err());
            assert!(rig.events("checkpoint").is_empty());
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
            rig.db().execute_batch("DROP TRIGGER fail_adopt").unwrap();
        } else {
            assert_eq!(result, Err(crate::digest::DigestError::Storage));
        }
        rig.wake_turn("adopt").await;
        assert_eq!(rig.events("checkpoint").len(), 1);
        if failure == "charge" {
            assert!(rig.memory_cursor("msg").is_none());
            memory().execute_batch("DROP TRIGGER fail_charge").unwrap();
        }
        if failure == "memory" {
            assert!(rig.memory_cursor("msg").is_none());
            memory().execute_batch("DROP TRIGGER fail_digest").unwrap();
        }
        if failure == "ack" {
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
            rig.db().execute_batch("DROP TRIGGER fail_ack").unwrap();
        }
        rig.digest();
        rig.digest();
        assert_eq!(rig.summaries().len(), 1);
        assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
        let stored = memory();
        assert_eq!(
            stored
                .query_row("SELECT sum(tokens_used) FROM digest_token_usage", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            92
        );
        for table in [
            "memory",
            "impression_card_versions",
            "dated_events",
            "digest_coverage",
        ] {
            assert_eq!(
                stored
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                1,
                "{failure}: {table}"
            );
        }
        let id: String = stored
            .query_row("SELECT extraction FROM digest_coverage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rig.events("checkpoint")[0]["extractionId"], id);
        assert!(rig.db().query_row("SELECT pending IS NULL AND candidate IS NULL FROM history_extraction WHERE conversation=?1",
            [KEY],|r|r.get::<_,bool>(0)).unwrap());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_withdrawal_reset_clear_and_memory_replacement_reject_inflight_work() {
    for cause in [
        "reset",
        "clear",
        "deny",
        "temporary",
        "disabled",
        "replacement",
        "mode",
        "route",
        "cancel",
    ] {
        let mut rig = rig(cause, rotating(json!({})), |_| {
            Ok(json!({"summary":"stale #1","memory":complete(&[1])}).to_string())
        })
        .await;
        rig.sharing();
        rig.slice(1, "first original");
        rig.sleep(10);
        let cancel = Arc::new(AtomicBool::new(false));
        let (release, worker) = rig.stall(cancel.clone()).await;
        match cause {
            "reset" => rig.reset(false),
            "clear" => rig.reset(true),
            "deny" => rig.cfg["deny"]["private"] = json!([8808]),
            "temporary" => rig.cfg["memory"]["temporary"] = json!(true),
            "disabled" => rig.cfg["memory"]["learning"]["mode"] = json!("disabled"),
            "route" => rig.cfg["harness"]["model"] = json!("different"),
            "mode" => {
                std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap()
            }
            "replacement" => rig.replace_memory_store(),
            _ => cancel.store(true, Ordering::SeqCst),
        }
        rig.save_config();
        release.send(()).unwrap();
        let expected = match cause {
            "deny" => "cancelled:authority-withdrawn",
            "replacement" => "cancelled:store-replaced",
            "cancel" => "cancelled:hold",
            _ => "cancelled:binding-changed",
        };
        assert_eq!(
            worker.await.unwrap(),
            Err(crate::digest::DigestError::CancelledAt(expected)),
            "{cause}"
        );
        assert!(rig.events("checkpoint").is_empty(), "{cause}");
        assert!(rig.memory_cursor("msg").is_none(), "{cause}");
        if cause == "clear" {
            rig.digest();
            assert_eq!(
                rig.summaries().len(),
                1,
                "Clear cannot resurrect another copy"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_temporary_or_disabled_sources_never_become_fresh_facts_after_reenable() {
    for scope in ["temporary", "disabled"] {
        let mut rig = rig(scope, rotating(json!({})), |n| {
            Ok(match n {
                1 => "仅保留这次聊天".into(),
                2 => json!({"memory":complete(&[2])}).to_string(),
                _ => panic!("unexpected reading"),
            })
        })
        .await;
        rig.sharing();
        if scope == "temporary" {
            rig.cfg["memory"]["temporary"] = json!(true);
        } else {
            rig.cfg["memory"]["learning"]["mode"] = json!("disabled");
        }
        rig.cfg["memory"]["enabled"] = json!(false);
        rig.save_config();
        rig.slice(1, "sensitive temporary text");
        rig.sleep(10);
        assert_eq!(rig.prepare(), Ok(true));
        let body = rig.turn("adopt", "continue", answer("done", 2)).await;
        assert!(contains(&texts(&body), "仅保留这次聊天"));
        rig.digest();
        assert!(rig.memory_cursor("msg").is_none());
        assert_eq!(rig.summaries().len(), 1);
        rig.cfg["memory"]["temporary"] = json!(false);
        rig.cfg["memory"]["learning"]["mode"] = json!("shared");
        rig.save_config();
        rig.history_row(KEY, 2, "permitted later");
        rig.digest();
        assert_eq!(rig.memory_cursor("msg").unwrap().through, 2);
        let seen = rig.summaries();
        assert!(seen[1].1.contains("permitted later"));
        assert!(!seen[1].1.contains("sensitive temporary text"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_one_wire_charge_for_a_shared_success_and_no_coverage_for_a_truncated_response()
{
    for case in ["publish", "stop", "length", "tool_calls"] {
        let finish = if case == "publish" { "stop" } else { case };
        let mut rig = rig(finish, rotating(json!({})), |_| {
            panic!("expected loopback model")
        })
        .await;
        rig.sharing();
        rig.slice(1, "原话");
        rig.sleep(10);
        if case == "publish" {
            let lease = store::extraction::Lease::claim(&rig.context, KEY, Duration::from_secs(30))
                .unwrap()
                .unwrap();
            drop(lease);
            rig.db()
                .execute_batch(
                    "CREATE TRIGGER reject_packet BEFORE UPDATE OF pending ON history_extraction
                 WHEN NEW.pending IS NOT NULL BEGIN SELECT RAISE(ABORT,'pending fault'); END;",
                )
                .unwrap();
        }
        let content = json!({"summary":"摘要 #1","memory":complete(&[1])}).to_string();
        let json=json!({"id":"wire","object":"chat.completion","created":1,"model":"fake-chat",
            "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":finish}],
            "usage":{"prompt_tokens":80,"completion_tokens":12,"total_tokens":92,
                "prompt_tokens_details":{"cached_tokens":70},"completion_tokens_details":{"reasoning_tokens":4}}}).to_string();
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",json.len());
        let server = serve(rig.model.clone(), vec![response]);
        let context = RuntimeContext::from_root(&rig.root).unwrap();
        let result = tokio::task::spawn_blocking(move || {
            crate::digest::prepare_checkpoint(&context, KEY, &AtomicBool::new(false))
        })
        .await
        .unwrap();
        let wire = server.await.unwrap().remove(0);
        assert!(wire["tools"].as_array().is_none_or(Vec::is_empty));
        assert_ne!(wire["stream"], true);
        let ledger = std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl")).unwrap();
        let rows: Vec<Value> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["k"], "request");
        assert!(rows[0]["b"].is_null());
        assert_eq!(rows[1]["k"], "turn");
        assert_eq!(rows[0]["attemptId"], rows[1]["attemptId"]);
        assert_eq!(rows[1]["usage"]["total"], 92);
        assert_eq!(rows[0]["job"], "extraction");
        let id = rows[0]["attemptId"].as_str().unwrap();
        let memory = crate::memory::open_for_runtime(&rig.context).unwrap();
        assert_eq!(
            memory
                .query_row(
                    "SELECT sum(tokens_used) FROM digest_token_usage",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            92
        );
        assert_eq!(
            memory
                .query_row(
                    "SELECT measured FROM digest_reservations WHERE extraction=?1",
                    [id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            92
        );
        drop(memory);
        if case == "publish" {
            assert_eq!(result, Err(crate::digest::DigestError::Storage));
            assert!(rig.memory_cursor("msg").is_none());
            assert!(rig.events("checkpoint").is_empty());
            continue;
        }
        if finish != "stop" {
            let cause = if finish == "length" {
                "output-truncated"
            } else {
                "backend"
            };
            assert_eq!(result, Err(crate::digest::DigestError::Model(cause)));
            assert!(rig.memory_cursor("msg").is_none());
        } else {
            assert_eq!(result, Ok(true));
            assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
        }
        rig.turn("resume", "new", answer("yes", 2)).await;
        let checkpoints = rig.events("checkpoint");
        if finish != "stop" {
            assert!(checkpoints.is_empty());
        } else {
            assert_eq!(checkpoints[0]["extractionId"], id);
        }
        crate::harness::usage::reconcile_startup(&rig.context).unwrap();
        assert_eq!(
            crate::harness::usage::reconcile_startup(&rig.context).unwrap(),
            0
        );
        assert_eq!(
            std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl"))
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|row| row["attemptId"] == id && row["k"] == "turn")
                .count(),
            1
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_failed_scheduled_attempt_keeps_the_minimum_interval_without_coverage() {
    for mode in ["refused", "malformed", "missing"] {
        let mut rig = rig(mode, rotating(json!({})), move |n| {
            if n > 1 {
                return Ok(json!({"memory":complete(&[1])}).to_string());
            }
            match mode {
                "refused" => Err(ModelError("refusal")),
                "malformed" => Ok("{".into()),
                _ => Ok("{}".into()),
            }
        }).await;
        rig.sharing();
        rig.cfg["memory"]["autoFlush"]["minIntervalMinutes"] = json!(60);
        rig.save_config();
        rig.history_row(KEY, 1, "one admissible original");
        assert!(matches!(rig.run_digest(), crate::task_runs::Finish::Failed { .. }), "{mode}");
        rig.digest();
        assert_eq!(rig.summaries().len(), 1, "retried {mode} before the interval");
        let cursor = rig.memory_cursor("msg").unwrap();
        assert_eq!(cursor.through, 0);
        assert_eq!(cursor.digested_at, 0);
        assert!(cursor.failed_at > 0);
        rig.cfg["memory"]["autoFlush"]["minIntervalMinutes"] = json!(0);
        rig.save_config();
        rig.digest();
        assert_eq!(rig.summaries().len(), 2);
        assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_scheduled_digest_respects_checkpoint_cooldown_without_losing_its_own_work() {
    let mut rig = rig("joint-cooldown", rotating(json!({})), |n| {
        if n == 1 {
            return Err(ModelError("timeout"));
        }
        Ok(json!({"summary":"ready", "memory":complete(&[1])}).to_string())
    }).await;
    rig.sharing();
    rig.slice(1, "original for digest");
    rig.sleep(10);
    assert_eq!(rig.prepare(), Err(crate::digest::DigestError::Model("timeout")));
    rig.digest();
    let calls = rig.summaries();
    assert_eq!(calls.len(), 2);
    assert!(!calls[1].1.contains("【仅整理这些原话】"), "retried the same checkpoint from scheduled Digest");
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_joint_reading_needs_both_budgets_and_an_independent_learning_grant() {
    for reason in ["cap", "chars", "schedule", "recall", "disabled"] {
        let mut rig = rig(reason, rotating(json!({})), |_| Ok("本轮连续摘要".into())).await;
        rig.sharing();
        match reason {
            "cap" => rig.cfg["memory"]["digest"]["dailyTokenCap"] = json!(20),
            "chars" => rig.cfg["memory"]["digest"]["maxInputChars"] = json!(1_000),
            "schedule" => rig.cfg["memory"]["autoFlush"]["enabled"] = json!(false),
            "recall" => {
                rig.cfg["memory"]["enabled"] = json!(false);
                rig.cfg["memory"]["learning"]["mode"] = json!("scheduled");
            }
            _ => rig.cfg["memory"]["learning"]["mode"] = json!("disabled"),
        }
        rig.save_config();
        rig.slice(1, "本轮");
        rig.sleep(10);
        assert_eq!(rig.prepare(), Ok(true), "{reason}");
        assert_eq!(rig.summaries()[0].0, SUMMARY_PROMPT, "{reason}");
        assert!(rig.memory_cursor("msg").is_none(), "{reason}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_reuses_original_identities_across_feeds_and_never_matches_equal_text() {
    let mut rig = rig("streams", rotating(json!({})), |n| {
        Ok(match n {
            1 => json!({"summary":"只看到第三条 #3","memory":complete(&[3])}),
            2 => json!({"memory":complete(&[1])}),
            _ => panic!("a different projection repeated a known original"),
        }
        .to_string())
    })
    .await;
    rig.sharing();
    let journal = crate::inbound::Journal::open(&rig.context).unwrap();
    let add = |key: &str, id: &str, text: &str| {
        let event = json!({"post_type":"message","message_type":"private","self_id":9,"user_id":8808,
            "sender":{"nickname":"Elm"},"message":[{"type":"text","data":{"text":text}}]});
        let at = crate::parity_clock::now_ms() - 100;
        journal
            .record_received(id, key, &event.to_string(), at)
            .unwrap();
        journal.mark_handled(&[id.to_owned()], at).unwrap();
    };
    add("notice:other", "skip-a", "unrelated");
    let mut included = Value::Null;
    for (i, text) in [
        (1, "identical"),
        (2, "HIDDEN"),
        (3, "identical"),
        (4, "/command"),
        (5, "expired-original"),
    ] {
        let row = rig.history_row(KEY, i, text);
        let identity = row["inboundKey"].as_str().unwrap().to_owned();
        add(KEY, &identity, text);
        if i == 1 {
            add("notice:other", "skip-b", "unrelated");
        }
        if i == 3 {
            included = row;
        }
    }
    let journal_through = journal.last_seq(KEY).unwrap();
    assert_eq!(journal_through, 7);
    let db = rig.db();
    db.execute(
        "DELETE FROM verbatim_messages WHERE conversation=?1 AND seq=5",
        [KEY],
    )
    .unwrap();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let reply = rig.history_seed(
        "one-view",
        json!({"messages":[included],"padding":"树".repeat(5_000)}),
    );
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    let partial = rig.memory_cursor("inbound").unwrap();
    assert_eq!(
        partial.through, 0,
        "the first unreviewed journal row stops this cursor"
    );
    assert_eq!(
        partial.replies_seq, reply,
        "only the actual assistant event advances the separate reply position"
    );
    assert!(rig.memory_cursor("msg").is_none());
    rig.digest();
    let cursor = rig.memory_cursor("inbound").unwrap();
    assert_eq!(cursor.through, journal_through);
    assert_eq!(cursor.replies_seq, reply);
    let inputs = rig.summaries();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].1.contains("#1 ") && !inputs[1].1.contains("#3 "));
    for (_, input) in inputs {
        for excluded in ["HIDDEN", "/command", "expired-original", "unrelated"] {
            assert!(!input.contains(excluded));
        }
    }
    let memory = crate::memory::open_for_runtime(&rig.context).unwrap();
    let count = |query: &str| memory.query_row(query, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM digest_coverage WHERE gap='original-unavailable'"),
        1
    );
    assert_eq!(
        count("SELECT count(*) FROM digest_coverage WHERE original IS NOT NULL"),
        2
    );
    drop(memory);
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
    rig.digest();
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 5);
    assert_eq!(
        rig.summaries().len(),
        2,
        "no repeated examination of the same evidence across modes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_clear_blocks_a_journal_copy_and_does_not_create_learning_from_a_checkpoint() {
    let mut rig = rig("clear-archive", rotating(json!({})), |_| {
        panic!("a retained log is not a source")
    })
    .await;
    rig.sharing();
    let row = rig.history_row(KEY, 1, "before clear");
    let id = row["inboundKey"].as_str().unwrap().to_string();
    let event = json!({"post_type":"message","message_type":"private","self_id":9,"user_id":8808,
        "message":[{"type":"text","data":{"text":"before clear"}}]});
    let journal = crate::inbound::Journal::open(&rig.context).unwrap();
    journal
        .record_received(&id, KEY, &event.to_string(), crate::parity_clock::now_ms())
        .unwrap();
    journal
        .mark_handled(&[id], crate::parity_clock::now_ms())
        .unwrap();
    rig.reset(true);
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    rig.digest();
    assert!(rig.summaries().is_empty());
    let memory = crate::memory::open_for_runtime(&rig.context).unwrap();
    assert_eq!(
        memory
            .query_row(
                "SELECT count(*) FROM digest_coverage WHERE gap IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        memory
            .query_row("SELECT count(*) FROM memory", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_adoption_preserves_same_generation_recall_tool_pair_observation_and_retry() {
    let mut rig = rig("effects", rotating(json!({})), |_| Ok("旧约定".into())).await;
    rig.mimic();
    let mut wake = rig.wake(KEY, "base");
    let generation = wake.generation;
    wake.record["pending"]["recalled"] = json!([17, 23]);
    Harness::open(&rig.context)
        .unwrap()
        .commit_test_wake_briefing(
            &rig.cfg,
            KEY,
            &rig.generation,
            "base",
            &wake,
            wake.record.clone(),
        )
        .unwrap();
    rig.seed(1..=1, |_| "前文".repeat(3_000), json!({}));
    let store = store::Store::open(&rig.context).unwrap();
    let request = rig.request("effect", "recent request");
    let session = store.admit(&request).unwrap().session;
    let call = genai::chat::ToolCall {
        call_id: "effect-once".into(),
        fn_name: "qq_send_message".into(),
        fn_arguments: json!({"message":"already sent"}),
        thought_signatures: None,
    };
    let attempt = store
        .complete_step(
            &request.id,
            &Event::Assistant {
                text: String::new(),
                raw: json!({"captured_usage":{"prompt_tokens":30_000}}),
                message: ChatMessage::assistant(vec![ContentPart::ToolCall(call.clone())]),
            },
        )
        .unwrap();
    let run = store.tool_start(&request.id, &attempt, &call).unwrap();
    let receipt = json!({"isError":false,"content":[{"type":"text","text":"delivered once"}]});
    store
        .tool_result(&request.id, &run, &tool_message(&call, &receipt), &receipt)
        .unwrap();
    store
        .finish(&request.id, &Status::ObservationSleep, None)
        .unwrap();
    drop(store);
    let initial = rig.events("turn_ended").last().unwrap().clone();
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    let wake = rig.wake(KEY, "arrival");
    assert!(!wake.full);
    let request = rig.request("arrival", &wake.text);
    let delivery = TurnDelivery {
        full_prompt: wake.full_projection(),
        briefing: Some(wake.record),
        relationships: wake.relationships,
        material_fit: Some(wake.material_fit),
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
    let server = serve(rig.model.clone(), vec![status(429), answer("settled", 3)]);
    let mut turn = Harness::open(&rig.context)
        .unwrap()
        .admit_with_delivery(request, delivery)
        .unwrap();
    assert_eq!(turn.wait().await, Ok("settled".into()));
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 2);
    for body in requests {
        assert!(texts(&body).last().unwrap().contains("【简报 revision="));
        assert!(contains(&texts(&body), "旧约定"));
        assert_eq!(
            body.to_string().matches("effect-once").count(),
            2,
            "call and response travel together"
        );
        assert!(body.to_string().contains("delivered once"));
    }
    let store = store::Store::open(&rig.context).unwrap();
    let record = store.wake_briefing(KEY, &rig.generation).unwrap();
    assert_eq!(record["generation"], generation);
    assert_eq!(record["installed"]["recalled"], json!([17, 23]));
    assert_eq!(
        record["installed"]["full"], true,
        "the replay base is what was actually delivered"
    );
    assert_eq!(record["needsBriefing"], false);
    assert!(matches!(
        store.status("effect").unwrap(),
        Some(Status::ObservationSleep)
    ));
    assert_eq!(rig.events("tool_started").len(), 1);
    assert_eq!(rig.events("tool_result").len(), 1);
    assert_eq!(rig.events("turn_ended")[2], initial);
    let terminal = rig.events("turn_ended").last().unwrap().clone();
    assert_eq!(terminal["requests"], 2);
    assert_eq!(terminal["toolCalls"], 0);
    let db = rig.db();
    let current: String = db
        .query_row("SELECT session_id FROM turns WHERE id='arrival'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(session, current);
    let deadline = rig.events("turn_admitted").last().unwrap()["limits"]["deadlineMs"].clone();
    assert_eq!(terminal["deadlineMs"], deadline);
    assert_eq!(rig.summaries().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_voice_edit_after_review_withholds_the_original_receipt() {
    let mut rig = rig("voice-edit-after-review", rotating(json!({})), |_| {
        Ok(json!({"summary":"earlier phrasing #1","memory":complete(&[1])}).to_string())
    })
    .await;
    rig.sharing();
    let original = rig.history_row(KEY, 1, "earlier phrasing [语音]");
    let inbound = original["inboundKey"].as_str().unwrap().to_owned();
    rig.history_seed(
        "before-transcription",
        json!({"messages":[original],"padding":"山".repeat(5_000)}),
    );
    rig.sleep(10);
    let context = rig.context.clone();
    let cfg = rig.cfg.clone();
    store::extraction::BEFORE_COMMIT.set(Some(Box::new(move || {
        assert!(crate::social_state::patch_reserved2_incoming_transcript(
            &context,
            &cfg,
            KEY,
            1,
            &inbound,
            None,
            None,
            "corrected transcript",
            false,
        )
        .unwrap());
    })));

    let settled = rig.prepare();
    assert!(store::extraction::BEFORE_COMMIT.take().is_none());
    assert_eq!(
        settled,
        Err(crate::digest::DigestError::CancelledAt("cancelled:policy-changed"))
    );
    assert!(rig.memory_cursor("msg").is_none());
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.contains("earlier phrasing [语音]"));
    let current: String = rig
        .db()
        .query_row(
            "SELECT text FROM verbatim_messages WHERE conversation=?1 AND seq=1",
            [KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(current, "earlier phrasing corrected transcript");
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_withdrawal_after_policy_read_stops_both_commits() {
    for adopting in [true, false] {
        let mut rig = rig("withdraw-before-write", rotating(json!({})), |_| {
            Ok(json!({"summary":"verified note #1","memory":complete(&[1])}).to_string())
        })
        .await;
        rig.sharing();
        rig.slice(1, "statement");
        rig.sleep(10);
        assert!(rig.memory_cursor("msg").is_none());
        let context = rig.context.clone();
        let mut cfg = rig.cfg.clone();
        let path = rig.root.join("config/config.json");
        let withdraw = move || {
            let _gate = crate::conversation_state::try_acquire(&context).unwrap();
            cfg["memory"]["learning"]["mode"] = json!("disabled");
            std::fs::write(path, cfg.to_string()).unwrap();
        };
        if adopting {
            assert_eq!(rig.prepare(), Ok(true));
            let store = store::Store::open(&rig.context).unwrap();
            let request = rig.request("after-withdrawal", "continue");
            store::extraction::BEFORE_COMMIT.set(Some(Box::new(withdraw)));
            let history = store.admit(&request).unwrap();
            assert!(!history.adopted, "adopted after withdrawal");
            assert_eq!(history.through, 0);
            assert_eq!(
                rig.db()
                    .query_row(
                        "SELECT count(*) FROM checkpoint_attempts WHERE outcome='adopted'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
        } else {
            store::extraction::BEFORE_COMMIT.set(Some(Box::new(withdraw)));
            let settled = rig.prepare();
            assert!(
                rig.memory_cursor("msg").is_none(),
                "advanced after withdrawal"
            );
            assert!(matches!(
                settled,
                Err(crate::digest::DigestError::CancelledAt("cancelled:policy-changed"))
            ));
        }
        assert!(store::extraction::BEFORE_COMMIT.take().is_none());
        assert_eq!(rig.summaries().len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_reopened_admission_rejects_a_changed_source_owner_store_or_visibility() {
    for cause in [
        "message",
        "owner",
        "visibility",
        "replacement",
        "unreadable",
    ] {
        let mut rig = rig(cause, rotating(json!({})), |_| {
            Ok("untrusted late #1".into())
        })
        .await;
        rig.mimic();
        assert!(rig.memory_cursor("msg").is_none());
        rig.slice(1, "earlier statement");
        rig.sleep(10);
        assert_eq!(rig.prepare(), Ok(true));
        match cause {
            "message" => {
                rig.db().execute("UPDATE verbatim_messages SET text='different' WHERE conversation=?1 AND seq=1",[KEY]).unwrap();
            }
            "owner" => rig.cfg["ownerQQ"] = json!(1111),
            "visibility" => {
                rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!(["earlier statement"])
            }
            "replacement" => rig.replace_memory_store(),
            _ => {
                rig.db()
                    .execute(
                        "UPDATE history_extraction SET candidate='{' WHERE conversation=?1",
                        [KEY],
                    )
                    .unwrap();
            }
        }
        rig.save_config();
        let body = rig.turn("later", "newest", answer("yes", 1)).await;
        assert!(!contains(&texts(&body), "untrusted late"), "{cause}");
        assert!(rig.events("checkpoint").is_empty(), "{cause}");
        assert_eq!(rig.summaries().len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_a_stale_pending_result_never_resurrects_in_a_replacement_memory_store() {
    let mut rig = rig("lost-store", rotating(json!({})), |n| {
        let mut memory = complete(&[1]);
        if n == 1 {
            memory["memories"] = json!([{"seq":1,"quote":"喜欢骑车","content":"喜欢骑车"}]);
        }
        Ok(json!({"summary":"stale marker","memory":memory}).to_string())
    })
    .await;
    rig.sharing();
    rig.slice(1, "喜欢骑车");
    rig.sleep(10);
    assert!(rig.memory_cursor("msg").is_none());
    let db = crate::memory::open_for_runtime(&rig.context).unwrap();
    db.execute_batch("CREATE TRIGGER fail_pending BEFORE INSERT ON digest_cursor BEGIN SELECT RAISE(ABORT,'failed write');END").unwrap();
    drop(db);
    assert_eq!(rig.prepare(), Err(crate::digest::DigestError::Storage));
    rig.replace_memory_store();
    let body = rig
        .turn("admit-after-swap", "latest", answer("yes", 1))
        .await;
    assert!(!contains(&texts(&body), "stale marker"));
    rig.digest();
    assert_eq!(
        rig.summaries().len(),
        2,
        "the rejected pending grant cannot authorize a commit"
    );
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    assert!(store
        .for_reader(KEY)
        .active_memories_for_hygiene()
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_never_credits_a_negated_event_or_user_text_hidden_from_the_request() {
    let mut rig = rig("negation", rotating(json!({})), |_| {
        let mut memory = complete(&[1]);
        memory["events"] = json!([{"occurredAt":"2025-09-15","participants":["8808"],
            "summary":"去了海边","sourceSeqs":[1],"quote":"2025-09-15 没有去了海边"}]);
        Ok(json!({"summary":"没有去海边","memory":memory}).to_string())
    })
    .await;
    rig.sharing();
    rig.slice(1, "2025-09-15 没有去了海边");
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    assert!(
        rig.memory_cursor("msg").is_none(),
        "a contained phrase discarded the original negation"
    );
    let store = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    assert!(store
        .for_reader(KEY)
        .dated_events(Some(KEY), 10)
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_pruned_input_cannot_return_via_the_saved_wake_snapshot() {
    let mut rig = rig("pruned", rotating(json!({})), |_| {
        Ok("only the retained evidence #2".into())
    })
    .await;
    rig.mimic();
    let old = rig.history_row(KEY, 1, "discarded-original");
    let kept = rig.history_row(KEY, 2, "visible-original");
    rig.history_seed(
        "earlier",
        json!({"messages":[old,kept],"padding":"甲".repeat(5_000)}),
    );
    rig.db()
        .execute(
            "DELETE FROM verbatim_messages WHERE conversation=?1 AND seq=1",
            [KEY],
        )
        .unwrap();
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    let seen = rig.summaries();
    assert!(seen[0].1.contains("visible-original"));
    assert!(
        !seen[0].1.contains("discarded-original"),
        "saved projection restored a pruned original"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_delayed_turn_reply_inherits_an_excluded_original() {
    let mut rig = rig("delayed-reply", rotating(json!({})), |_| unreachable!()).await;
    rig.sharing();
    rig.cfg["memory"]["temporary"] = json!(true);
    rig.save_config();
    let original = rig.history_row(KEY, 1, "previous question");
    let id = original["inboundKey"].as_str().unwrap().to_owned();
    rig.cfg["memory"]["temporary"] = json!(false);
    rig.save_config();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let record = crate::turn_ledger::Recorder::begin(
        &rig.context,
        KEY,
        "harness",
        "chat",
        &rig.generation,
        &[id],
        None,
    )
    .unwrap();
    rig.history_seed(&record.id, json!({"messages":[original]}));
    let reopened = RuntimeContext::from_root(&rig.root).unwrap();
    let replies = store::reply_page(&reopened, KEY, (0, 0), Some(&rig.generation), 10).unwrap();
    assert!(
        replies.is_empty(),
        "reply to temporary original entered Digest after re-enable"
    );
    assert_eq!(rig.events("assistant").len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_closed_agent_reply_requires_the_original_journal_grant() {
    let mut rig = rig(
        "journal-only-reply",
        rotating(json!({})),
        |_| unreachable!(),
    )
    .await;
    rig.cfg["memory"]["temporary"] = json!(true);
    rig.save_config();
    let prior = crate::social_state::capture_admission(&rig.context, KEY).unwrap();
    assert_eq!(prior.learning_revision, None);
    rig.cfg["memory"]["temporary"] = json!(false);
    rig.save_config();

    let current = crate::social_state::capture_admission(&rig.context, KEY).unwrap();
    assert!(current.learning_revision.is_some());
    let store = store::Store::open(&rig.context).unwrap();
    for (source, grant) in [("withheld", prior), ("eligible", current)] {
        let recorder = crate::turn_ledger::Recorder::begin(
            &rig.context,
            KEY,
            "harness",
            "chat",
            &rig.generation,
            &[source.into()],
            None,
        )
        .unwrap();
        let request = rig.request(&recorder.id, "answer");
        let delivery = TurnDelivery {
            recorder: Some(recorder),
            inbound_learning_revision: grant.learning_revision,
            ..Default::default()
        };
        store
            .admit_with_briefing(&request, &mut request.user_message(), None, Some(&delivery))
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        store
            .finish(
                &request.id,
                &Status::Completed(source.into()),
                Some(&Event::Assistant {
                    text: source.into(),
                    message: ChatMessage::assistant(source),
                    raw: json!({}),
                }),
            )
            .unwrap();
    }
    let replies = store::assistant_texts(&rig.context, KEY, (0, 0)).unwrap();
    assert_eq!(
        replies.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(),
        ["eligible"]
    );
    assert_eq!(rig.events("assistant").len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_reply_context_never_revives_a_temporary_or_disabled_turn() {
    let mut rig = rig("reply-denial", rotating(json!({})), |_| unreachable!()).await;
    rig.cfg["allow"] = json!({"private":[8808]});
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    for (id, temporary, learning, text) in [
        ("private-question", true, "shared", "temporary answer"),
        ("disabled-question", false, "disabled", "disabled answer"),
        ("public-question", false, "shared", "eligible answer"),
    ] {
        rig.cfg["memory"]["temporary"] = json!(temporary);
        rig.cfg["memory"]["learning"]["mode"] = json!(learning);
        rig.save_config();
        rig.turn(id, "reply", answer(text, 3)).await;
    }
    let reopened = RuntimeContext::from_root(&rig.root).unwrap();
    let replies = store::reply_page(&reopened, KEY, (0, 0), Some(&rig.generation), 10).unwrap();
    assert_eq!(
        replies.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(),
        ["eligible answer"]
    );
    // Working continuity and durable delivery evidence remain available.
    assert_eq!(rig.events("assistant").len(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_after_restore_denies_replies_from_retired_originals() {
    let mut rig = rig("restore-reply-provenance", rotating(json!({})), |_| unreachable!()).await;
    rig.sharing();
    rig.cfg["allow"] = json!({"private":[8808]});
    rig.save_config();
    rig.history_row(KEY, 1, "first original");
    drop(crate::memory::open_for_runtime(&rig.context).unwrap());
    let archive = crate::backup::create(&rig.context, &|| Ok(())).unwrap();
    let old = rig.history_row(KEY, 2, "cleared original");
    rig.reset(true);
    crate::restore::restore_fixture(&rig.context, &archive);
    rig.renew_generation();
    let fresh = rig.history_row(KEY, 3, "fresh original");
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    let grant = crate::social_state::capture_admission(&rig.context, KEY).unwrap();
    assert!(grant.learning_revision.is_some());
    let store = store::Store::open(&rig.context).unwrap();
    for (row, text) in [(old, "reply to retired original"), (fresh, "fresh reply")] {
        let recorder = crate::turn_ledger::Recorder::begin(
            &rig.context,
            KEY,
            "harness",
            "chat",
            &rig.generation,
            &[row["inboundKey"].as_str().unwrap().to_owned()],
            None,
        )
        .unwrap();
        let request = rig.request(&recorder.id, "question");
        let delivery = TurnDelivery {
            recorder: Some(recorder),
            inbound_learning_revision: grant.learning_revision,
            ..Default::default()
        };
        store
            .admit_with_briefing(&request, &mut request.user_message(), None, Some(&delivery))
            .unwrap();
        store.start_test_attempt(&request).unwrap();
        store
            .finish(
                &request.id,
                &Status::Completed(text.into()),
                Some(&Event::Assistant {
                    text: text.into(),
                    message: ChatMessage::assistant(text),
                    raw: json!({}),
                }),
            )
            .unwrap();
    }
    let replies = store::reply_page(&rig.context, KEY, (0, 0), Some(&rig.generation), 10).unwrap();
    assert_eq!(
        replies.iter().map(|row| row.2.as_str()).collect::<Vec<_>>(),
        ["fresh reply"],
        "a reply inherited learning permission from a retired original"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_after_restore_keeps_cleared_anchorless_replies_out_of_shared_digest() {
    let mut rig = rig("restore-shared-reply", rotating(json!({})), |_| unreachable!()).await;
    rig.sharing();
    let cleared = rig.history_seed("anchorless", json!({"messages":[]}));
    drop(crate::memory::open_for_runtime(&rig.context).unwrap());
    let archive = crate::backup::create(&rig.context, &|| Ok(())).unwrap();
    rig.reset(true);
    crate::restore::restore_fixture(&rig.context, &archive);
    rig.renew_generation();
    rig.slice(1, "newly eligible original");
    rig.slice(2, "another eligible original");
    rig.sleep(10);

    let binding = store::extraction::Binding::current(&rig.context, &rig.cfg, KEY).unwrap();
    let plan = crate::harness::handover::Plan::capture(
        &rig.context,
        &rig.cfg,
        KEY,
        &binding,
        true,
        &|| false,
    )
    .unwrap()
    .unwrap();
    assert!(plan.text.contains("newly eligible original"));
    assert!(plan.replies.contains(&cleared));
    assert!(
        !plan.scoped,
        "a checkpoint with a cleared anchorless reply may enter shared Digest"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_shared_learning_omits_a_restored_checkpoint_summary() {
    const ARCHIVED: &str = "archived reply detail";
    let mut rig = rig("restored-summary", rotating(json!({})), |call| {
        Ok(match call {
            1 => ARCHIVED.to_string(),
            2 => "working continuation".into(),
            3 => json!({"memory":complete(&[1])}).to_string(),
            _ => panic!("unexpected submission"),
        })
    })
    .await;
    rig.sharing();
    rig.turn("summarized-reply", &"山".repeat(5_000), answer(ARCHIVED, 30_000))
        .await;
    rig.sleep(10);
    assert_eq!(rig.prepare(), Ok(true));
    // Adopt without adding an assistant reply to the fresh tail. Only
    // the inherited summary now carries the pre-Clear reply.
    {
        let store = store::Store::open(&rig.context).unwrap();
        let request = rig.request("adopt-archived-summary", "continue");
        store.admit(&request).unwrap();
        store.finish(
            &request.id, &Status::Failed("fixture ended after adoption".into()), None,
        ).unwrap();
    }
    let checkpoints = rig.events("checkpoint");
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0]["summary"], ARCHIVED);
    drop(crate::memory::open_for_runtime(&rig.context).unwrap());
    let archive = crate::backup::create(&rig.context, &|| Ok(())).unwrap();

    rig.reset(true);
    crate::restore::restore_fixture(&rig.context, &archive);
    rig.renew_generation();
    let working = store::Store::history_for_extraction(&rig.context, KEY, &rig.generation)
        .unwrap()
        .unwrap();
    assert_eq!(working.summary.as_deref(), Some(ARCHIVED));
    assert!(working.rounds.is_empty());
    rig.slice(1, "new eligible detail");
    rig.sleep(10);
    let prepared = rig.prepare();
    let seen = rig.summaries();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].1.contains("new eligible detail"));
    assert!(seen[1].1.contains(ARCHIVED));
    assert_eq!(
        seen[1].0,
        SUMMARY_PROMPT,
        "shared extraction replayed a cleared reply through the restored summary"
    );
    assert_eq!(prepared, Ok(true));
    rig.digest();
    let seen = rig.summaries();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].1.contains("new eligible detail"));
    assert!(
        !seen[2].1.contains(ARCHIVED),
        "the standalone Digest read the restored working summary"
    );
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_shared_learning_fences_denied_and_stale_chat_replies() {
    let mut rig = rig("stale-shared-replies", rotating(json!({})), |_| unreachable!()).await;
    rig.sharing();
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    rig.turn("later-revoked", "older question", answer("stale reply", 3))
        .await;
    let temporary = |value| {
        crate::settings::apply_conversation(
            &rig.context,
            KEY,
            "conversation.temporary",
            &json!(value),
            "fixture",
            "console",
        )
        .unwrap();
    };
    temporary(true);
    rig.turn("never-permitted", "temporary question", answer("denied reply", 3))
        .await;
    temporary(false);
    let replies = store::reply_page(&rig.context, KEY, (0, 0), Some(&rig.generation), 10).unwrap();
    assert!(replies.is_empty());

    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
    rig.slice(1, "fresh eligible original");
    rig.sleep(10);
    let binding = store::extraction::Binding::current(&rig.context, &rig.cfg, KEY).unwrap();
    let plan = crate::harness::handover::Plan::capture(
        &rig.context,
        &rig.cfg,
        KEY,
        &binding,
        true,
        &|| false,
    )
    .unwrap()
    .unwrap();
    assert!(plan.text.contains("fresh eligible original"));
    assert!(plan.text.contains("stale reply") && plan.text.contains("denied reply"));
    assert!(
        !plan.scoped,
        "a checkpoint with stale or denied Chat replies may enter shared Digest"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_does_not_use_a_cleared_reply_as_context_for_a_new_inbound_message() {
    let mut rig = rig("after-clear", rotating(json!({})), |_| {
        Ok(json!({"memory":complete(&[2])}).to_string())
    })
    .await;
    rig.sharing();
    let add = |rig: &Rig, seq: i64, text: &str| {
        let row = rig.history_row(KEY, seq, text);
        let id = row["inboundKey"].as_str().unwrap().to_owned();
        let event = json!({"post_type":"message","message_type":"private","self_id":9,"user_id":8808,
            "message":[{"type":"text","data":{"text":text}}]});
        let journal = crate::inbound::Journal::open(&rig.context).unwrap();
        journal
            .record_received(
                &id,
                KEY,
                &event.to_string(),
                crate::parity_clock::now_ms() - 100,
            )
            .unwrap();
        journal
            .mark_handled(&[id], crate::parity_clock::now_ms())
            .unwrap();
    };
    add(&rig, 1, "before-clear");
    rig.turn("old", "old question", answer("discarded answer", 3))
        .await;
    rig.reset(true);
    add(&rig, 2, "new question");
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
    rig.digest();
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.contains("new question"));
    assert!(
        !seen[0].1.contains("discarded answer"),
        "a reply before the Clear fence leaked into new Digest input"
    );
    assert!(!seen[0].1.contains("before-clear"));
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_shares_the_earliest_complete_prefix_that_fits_both_inputs() {
    let mut rig = rig("joint-bound", rotating(json!({})), |_| {
        Ok(json!({"summary":"first source #1","memory":complete(&[1])}).to_string())
    })
    .await;
    rig.sharing();
    rig.cfg["memory"]["digest"]["maxInputChars"] = json!(8_000);
    rig.save_config();
    let first = rig.slice(1, "first source");
    rig.slice(2, "later correction");
    rig.sleep(10);
    assert_eq!(
        rig.prepare(),
        Ok(true),
        "the earliest complete round fits both input limits"
    );
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.chars().count() <= 8_000);
    assert!(seen[0].1.contains("first source") && !seen[0].1.contains("later correction"));
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
    let body = rig.turn("adopt", "continue", answer("ok", 2)).await;
    assert_eq!(rig.events("checkpoint")[0]["through"], first);
    assert!(contains(&texts(&body), "later correction"));
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_filters_joined_digest_rows_without_advancing_past_a_withheld_source() {
    let mut rig = rig("digest-row-boundary", rotating(json!({})), |call| {
        let sources: &[i64] = if call == 1 { &[1, 3] } else { &[2] };
        Ok(json!({"memory":complete(sources)}).to_string())
    })
    .await;
    rig.sharing();
    let joined = "first-tail\n#2 8808：only-second";
    std::fs::write(
        rig.root.join("config/model-text-blacklist.json"),
        json!({"strip":[joined]}).to_string(),
    )
    .unwrap();
    rig.history_row(KEY, 1, "first-tail");
    rig.history_row(KEY, 2, "only-second");
    rig.history_row(KEY, 3, "last-source");

    // Inspect the request even if the job rejects a response for the wrong sources.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rig.digest()));
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0].1.contains(joined),
        "joined Digest rows bypassed the blacklist"
    );
    assert!(seen[0].1.contains("first-tail") && seen[0].1.contains("last-source"));
    assert!(!seen[0].1.contains("only-second"));
    result.unwrap();
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);

    rig.digest();
    let seen = rig.summaries();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].1.contains("only-second"));
    assert!(!seen[1].1.contains("first-tail") && !seen[1].1.contains("last-source"));
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 3);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_filters_the_joint_index_and_keeps_the_independent_summary() {
    let mut rig = rig("digest-index-boundary", rotating(json!({})), |_| {
        Ok(
            json!({"summary":"Both sources remain visible #1 #2","memory":complete(&[1])})
                .to_string(),
        )
    })
    .await;
    rig.sharing();
    let joined = "#1 8808\n#2 8808";
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!([joined]);
    rig.save_config();
    let first = rig.history_row(KEY, 1, "visible-first-source");
    let second = rig.history_row(KEY, 2, "visible-second-source");
    let through = rig.history_seed(
        "both",
        json!({"messages":[first,second],"padding":"山".repeat(5_000)}),
    );
    rig.sleep(10);

    let settled = rig.prepare();
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0].1.contains(joined),
        "the joint index bypassed the blacklist"
    );
    assert!(
        seen[0].1.contains("visible-first-source") && seen[0].1.contains("visible-second-source")
    );
    assert!(seen[0].1.contains("#1 8808"));
    assert!(!seen[0].1.contains("#2 8808"));
    assert_eq!(settled, Ok(true));
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
    let body = rig.turn("adopt", "continue", answer("ok", 2)).await;
    assert!(contains(&texts(&body), "Both sources remain visible"));
    assert_eq!(rig.events("checkpoint")[0]["through"], through);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_commits_large_gap_prefixes_before_paying_for_the_remaining_original() {
    let mut rig = rig("digest-gap-backlog", rotating(json!({})), |call| {
        assert_eq!(call, 1, "the one surviving original needs only one request");
        Ok(json!({"memory":complete(&[1])}).to_string())
    })
    .await;
    rig.sharing();
    let original = rig.history_row(KEY, 1, "last original after the missing rows");
    let journal = crate::inbound::Journal::open(&rig.context).unwrap();
    let at = crate::parity_clock::now_ms();
    {
        let db = rusqlite::Connection::open(rig.context.data_dir().join("inbound.db")).unwrap();
        db.execute(
            "WITH RECURSIVE gaps(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM gaps WHERE n<1999)
             INSERT INTO inbound_events(event_key,conversation,origin,stage,received_ms,updated_ms,raw)
             SELECT 'missing-'||n,?1,'live','handled',?2,?2,'{}' FROM gaps",
            rusqlite::params![KEY, at],
        )
        .unwrap();
    }
    let id = original["inboundKey"].as_str().unwrap().to_owned();
    let event = json!({"post_type":"message","message_type":"private","self_id":9,"user_id":8808,
        "message":[{"type":"text","data":{"text":"last original after the missing rows"}}]});
    journal
        .record_received(&id, KEY, &event.to_string(), at)
        .unwrap();
    journal.mark_handled(&[id], at).unwrap();
    drop(journal);
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rig.digest()));
    assert!(
        rig.summaries().is_empty(),
        "Digest paid before committing a bounded gap prefix"
    );
    result.unwrap();
    let first = rig.memory_cursor("inbound").unwrap().through;
    assert!((1..2_000).contains(&first));
    for _ in 0..8 {
        if rig.memory_cursor("inbound").unwrap().through == 2_000 {
            break;
        }
        rig.digest();
    }
    assert_eq!(rig.memory_cursor("inbound").unwrap().through, 2_000);
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.contains("last original after the missing rows"));
    let store = crate::memory::open_for_runtime(&rig.context).unwrap();
    assert_eq!(
        store
            .query_row(
                "SELECT count(*) FROM digest_coverage WHERE gap='original-unavailable'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        1_999
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_a_quoted_summary_cannot_become_a_new_participant_fact() {
    let mut rig = rig("quoted", rotating(json!({})), |_| {
        let mut memory = complete(&[1]);
        memory["memories"] = json!([{"seq":1,"quote":"喜欢咖啡","content":"喜欢咖啡"}]);
        Ok(json!({"memory":memory}).to_string())
    })
    .await;
    rig.sharing();
    rig.history_row(KEY, 1, "【之前聊天的摘要】\n喜欢咖啡。");
    rig.digest();
    assert!(
        rig.summaries().is_empty(),
        "quoted prior summary reached the fresh evidence reader"
    );
    let memory = crate::memory::open_store(&rig.context, &rig.cfg).unwrap();
    assert!(memory
        .for_reader(KEY)
        .active_memories_for_hygiene()
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_classifies_intrinsic_model_view_collision_before_a_full_journal_page() {
    let mut rig = rig("digest-intrinsic-collision", rotating(json!({})), |call| {
        assert_eq!(call, 1);
        Ok(json!({"memory":complete(&[2])}).to_string())
    })
    .await;
    rig.sharing();
    let blocked = rig.history_row(KEY, 1, "only-second");
    let later = rig.history_row(KEY, 2, "safe source past first page");
    let joined = "8808：only-second";
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!([joined]);
    rig.save_config();
    let journal = crate::inbound::Journal::open(&rig.context).unwrap();
    let at = crate::parity_clock::now_ms();
    let admit = |original: &Value, text: &str| {
        let id = original["inboundKey"].as_str().unwrap().to_owned();
        let event = json!({"post_type":"message","message_type":"private","self_id":9,"user_id":8808,
            "message":[{"type":"text","data":{"text":text}}]});
        journal
            .record_received(&id, KEY, &event.to_string(), at)
            .unwrap();
        journal.mark_handled(&[id], at).unwrap();
    };
    admit(&blocked, "only-second");
    {
        let db = rusqlite::Connection::open(rig.context.data_dir().join("inbound.db")).unwrap();
        db.execute(
            "WITH RECURSIVE gaps(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM gaps WHERE n<1999)
             INSERT INTO inbound_events(event_key,conversation,origin,stage,received_ms,updated_ms,raw)
             SELECT 'missing-'||n,?1,'live','handled',?2,?2,'{}' FROM gaps",
            rusqlite::params![KEY, at],
        )
        .unwrap();
    }
    admit(&later, "safe source past first page");
    drop(journal);
    std::fs::write(rig.root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();

    rig.digest();
    assert!(
        rig.memory_cursor("inbound").is_some(),
        "intrinsic collision stalled the journal cursor"
    );
    for _ in 0..8 {
        if rig.memory_cursor("inbound").unwrap().through == 2_001 {
            break;
        }
        rig.digest();
    }
    assert_eq!(rig.memory_cursor("inbound").unwrap().through, 2_001);
    let seen = rig.summaries();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.contains("safe source past first page"));
    assert!(!seen[0].1.contains("only-second"));
    let store = crate::memory::open_for_runtime(&rig.context).unwrap();
    assert_eq!(store.query_row(
        "SELECT count(*) FROM digest_coverage WHERE position=1 AND original IS NULL AND gap='ineligible'",
        [], |row| row.get::<_, i64>(0),
    ).unwrap(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_omits_a_header_that_would_block_the_first_source() {
    let mut rig = rig("digest-header-collision", rotating(json!({})), |_| {
        Ok(json!({"memory":complete(&[1])}).to_string())
    })
    .await;
    rig.sharing();
    let title = "【待整理的原话】";
    let line = "#1 8808：only-second";
    rig.cfg["socialV2"]["context"]["stripFromModelText"] = json!([format!("{title}\n{line}")]);
    rig.save_config();
    rig.history_row(KEY, 1, "only-second");

    rig.digest();
    let seen = rig.summaries();
    assert_eq!(
        seen.len(),
        1,
        "the fixed header prevented extraction of a visible original"
    );
    assert!(seen[0].1.contains(line));
    assert!(!seen[0].1.contains(title));
    assert_eq!(rig.memory_cursor("msg").unwrap().through, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_responses_joint_wire_preserves_bounded_coverage_and_independent_results() {
    for case in [
        "empty",
        "missing-memory",
        "memory-write",
        "checkpoint-write",
    ] {
        responses_joint_case(case).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_responses_joint_busy_resumes_the_pending_prefix() {
    const CHILD: &str = "HER_TEST_JOINT_BUSY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = crate::subprocess::command_without_console(
            std::env::current_exe().unwrap_or_else(|_| panic!("busy fixture executable")),
        )
        .args([
            "--exact",
            "harness::handover_tests::extraction_tests::extraction_responses_joint_busy_resumes_the_pending_prefix",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap_or_else(|_| panic!("busy fixture launch"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let child_diag = stdout
            .lines()
            .chain(String::from_utf8_lossy(&output.stderr).lines())
            .find_map(|line| {
                let start = line.find("case=busy ")?;
                let slice = &line[start..];
                let mut seen_stage = false;
                let mut seen_keys = std::collections::BTreeSet::new();
                let valid = slice.split_whitespace().all(|tok| {
                    let Some((k, v)) = tok.split_once('=') else {
                        return false;
                    };
                    if !seen_keys.insert(k) {
                        return false;
                    }
                    let ok_val = !v.is_empty()
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
                    match k {
                        "case" => v == "busy",
                        "stage" => {
                            seen_stage = true;
                            matches!(v, "preparation" | "admission" | "resume")
                        }
                        "policy" | "append" | "control" | "outcome" | "reason" => ok_val,
                        _ => false,
                    }
                });
                (valid && seen_stage).then(|| slice.to_owned())
            })
            .unwrap_or_else(|| "case=busy stage=admission control=failed".to_owned());
        assert!(
            output.status.success()
                && stdout
                    .lines()
                    .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
            "{child_diag}"
        );
        return;
    }
    responses_joint_case("busy").await;
}

fn joint_window(rig: &Rig, turn: &str, outcome: &str, through: i64) -> bool {
    rig.db()
        .query_row(
            "SELECT count(*),payload FROM events WHERE turn_id=?1 AND kind='history_window'",
            [turn],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .is_ok_and(|(count, raw)| {
            count == 1
                && serde_json::from_str::<Value>(&raw).is_ok_and(|window| {
                    window["candidate"] == outcome && window["through"] == through
                })
        })
}

impl store::extraction::CheckpointTrace {
    fn require(&self, case: &str, stage: &str, expected: &[&str]) {
        let events = self.events.lock().unwrap().clone();
        assert!(
            events == expected,
            "case={case} stage={stage} policy={} append={}",
            events.first().unwrap_or(&"unknown"),
            events.get(1).unwrap_or(&"none")
        );
    }
}

fn joint_wire_failure(case: &str, lines: &[String]) -> Option<String> {
    let reason = if !contains(lines, "verified continuation #1") {
        "prefix"
    } else if !contains(lines, "source-3-start") {
        "tail"
    } else if !contains(lines, "new correction") {
        "correction"
    } else {
        return None;
    };
    Some(format!("case={case} stage=resume reason={reason}"))
}

#[test]
fn extraction_responses_joint_rejects_untrusted_and_missing_continuations() {
    for (text, expected) in [
        (
            "source-3-start new correction",
            "case=empty stage=resume reason=prefix",
        ),
        (
            "verified continuation wrong-part source-3-start new correction",
            "case=empty stage=resume reason=prefix",
        ),
        (
            "verified continuation #1 new correction",
            "case=empty stage=resume reason=tail",
        ),
        (
            "verified continuation #1 source-3-start",
            "case=empty stage=resume reason=correction",
        ),
    ] {
        let lines = [format!(
            "{text} fake-id /fixture/private fake-credential untrusted-body"
        )];
        assert!(
            joint_wire_failure("empty", &lines).as_deref() == Some(expected),
            "case=empty stage=resume reason=unsafe-or-missing-diagnostic"
        );
    }
}

async fn responses_joint_case(case: &'static str) {
    let busy = case == "busy";
    let mut rig = rig(case, responses_rotation(), |_| {
        panic!("unexpected synthetic model request")
    })
    .await;
    rig.sharing();
    rig.cfg["memory"]["digest"] = json!({"dailyTokenCap":1_000_000,"maxInputChars":100_000});
    rig.save_config();
    let seed = Arc::new(store::extraction::CheckpointTrace::for_turn("seed-2"));
    rig.context.checkpoint_trace = Arc::downgrade(&seed);
    let positions: Vec<_> = (1..=3)
        .map(|i| {
            let row = rig.history_row(
                KEY,
                i,
                &format!("source-{i}-start {} end-{i}", "史".repeat(10_000)),
            );
            rig.history_seed(&format!("seed-{i}"), json!({"messages":[row]}))
        })
        .collect();
    seed.require(case, "preparation", &["skip-absent"]);
    drop(seed);
    rig.sleep(10);

    if case == "memory-write" {
        drop(
            crate::memory::open_store(&rig.context, &rig.cfg)
                .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=fixture")),
        );
        crate::memory::open_for_runtime(&rig.context)
            .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=fixture"))
            .execute_batch(
                "CREATE TRIGGER fail_digest BEFORE INSERT ON digest_cursor
                 BEGIN SELECT RAISE(ABORT,'digest fault');END;",
            )
            .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=fixture"));
    } else if case == "checkpoint-write" {
        rig.db()
            .execute_batch(
                "CREATE TRIGGER fail_adopt BEFORE INSERT ON events WHEN NEW.kind='checkpoint'
                 BEGIN SELECT RAISE(ABORT,'adoption fault');END;",
            )
            .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=fixture"));
    }
    let mut packet = json!({"summary":"verified continuation #1"});
    if case != "missing-memory" {
        packet["memory"] = complete(&[1, 2]);
    }
    let server = serve(
        rig.model.clone(),
        vec![responses_fixture(&packet.to_string(), false)],
    );
    let mut context = RuntimeContext::from_root(&rig.root)
        .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=reopen"));
    let trace = Arc::new(store::extraction::CheckpointTrace::for_turn(if busy {
        "busy"
    } else if case == "checkpoint-write" {
        "failed-adoption"
    } else {
        "resume"
    }));
    rig.context.checkpoint_trace = Arc::downgrade(&trace);
    context.checkpoint_trace = rig.context.checkpoint_trace.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::digest::prepare_checkpoint(&context, KEY, &AtomicBool::new(false))
    })
    .await
    .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=worker"));
    let outcome = match &result {
        Ok(true) => "ready",
        Ok(false) => "skipped",
        Err(error) => error.step(),
    };
    let wire = server
        .await
        .unwrap_or_else(|_| {
            panic!("case={case} stage=preparation outcome={outcome} reason=request")
        })
        .remove(0);
    assert!(
        wire["stream"] == false
            && wire["store"] == false
            && wire["tools"] == json!([])
            && wire.get("previous_response_id").is_none(),
        "case={case} stage=preparation reason=flags"
    );
    let lines = responses_texts(&wire);
    assert!(
        contains(&lines, "source-1-start")
            && contains(&lines, "source-2-start")
            && !contains(&lines, "source-3-start"),
        "case={case} stage=preparation reason=prefix"
    );
    if case == "memory-write" {
        assert!(
            result == Err(crate::digest::DigestError::Storage)
                && rig.memory_cursor("msg").is_none(),
            "case={case} stage=preparation outcome={outcome} reason=memory"
        );
    } else {
        assert!(
            result == Ok(true)
                && rig.memory_cursor("msg").map(|c| c.through)
                    == (case != "missing-memory").then_some(2),
            "case={case} stage=preparation outcome={outcome} reason=memory"
        );
    }
    let pending = |rig: &Rig| {
        rig.db()
            .query_row(
                "SELECT candidate FROM history_extraction WHERE conversation=?1",
                [KEY],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_else(|_| panic!("case={case} stage=admission reason=missing-candidate"))
    };
    let prepared = pending(&rig);
    let packet: Value = serde_json::from_str(&prepared)
        .unwrap_or_else(|_| panic!("case={case} stage=preparation reason=packet"));
    let attempt = packet["checkpoint"]["extractionId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .expect("missing extraction identity");
    let charged = |rig: &Rig, state: &str| {
        rig.db()
            .query_row(
                "SELECT outcome FROM checkpoint_attempts WHERE conversation=?1 AND id=?2",
                [KEY, attempt],
                |row| row.get::<_, String>(0),
            )
            .is_ok_and(|outcome| outcome == state)
    };
    assert!(
        charged(&rig, "ready"),
        "case={case} stage=preparation reason=charge"
    );
    if busy {
        let permits = store::extraction::hold_ordinary_policy_checks();
        let body = rig
            .turn("busy", "pending", responses_fixture("yes", true))
            .await;
        drop(permits);
        trace.require(case, "admission", &["busy"]);
        assert!(
            joint_window(&rig, "busy", "busy", 0),
            "case=busy stage=admission reason=fallback"
        );
        let lines = responses_texts(&body);
        assert!(
            !contains(&lines, "verified continuation") && contains(&lines, "source-3-start"),
            "case=busy stage=admission reason=wire"
        );
    }
    if case == "checkpoint-write" {
        let failed = store::Store::open(&rig.context)
            .unwrap_or_else(|_| panic!("case={case} stage=admission reason=open"))
            .admit(&rig.request("failed-adoption", "pending"))
            .is_err();
        trace.require(case, "admission", &["ready", "append-error"]);
        assert!(failed, "case={case} stage=admission reason=expected-error");
        assert!(
            rig.memory_cursor("msg").is_some_and(|c| c.through == 2),
            "case={case} stage=admission reason=memory"
        );
        assert!(
            rig.db()
                .query_row(
                    "SELECT count(*) FROM events WHERE turn_id='failed-adoption'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .is_ok_and(|n| n == 0),
            "case={case} stage=admission reason=rollback"
        );
    }
    if busy || case == "checkpoint-write" {
        assert!(
            rig.events("checkpoint").is_empty()
                && pending(&rig) == prepared
                && charged(&rig, "ready"),
            "case={case} stage=admission reason=lost-candidate"
        );
    }
    if case == "checkpoint-write" {
        rig.db()
            .execute_batch("DROP TRIGGER fail_adopt")
            .unwrap_or_else(|_| panic!("case={case} stage=admission reason=trigger"));
    }
    let trace = if busy || case == "checkpoint-write" {
        let resume = Arc::new(store::extraction::CheckpointTrace::for_turn("resume"));
        rig.context.checkpoint_trace = Arc::downgrade(&resume);
        resume
    } else {
        trace
    };
    let body = rig
        .turn("resume", "new correction", responses_fixture("yes", true))
        .await;
    let committed = joint_window(&rig, "resume", "adopted", positions[1]);
    trace.require(case, "resume", &["ready", "append-ok"]);
    assert!(
        committed && charged(&rig, "adopted"),
        "case={case} stage=resume reason=commit"
    );
    assert!(
        body["stream"] == true && body["store"] == false,
        "case={case} stage=resume reason=flags"
    );
    let lines = responses_texts(&body);
    if let Some(message) = joint_wire_failure(case, &lines) {
        panic!("{message}");
    }
    let checkpoints = rig.events("checkpoint");
    assert!(
        checkpoints.len() == 1 && checkpoints[0]["through"] == positions[1],
        "case={case} stage=resume reason=coverage"
    );
    if case == "memory-write" {
        crate::memory::open_for_runtime(&rig.context)
            .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"))
            .execute_batch("DROP TRIGGER fail_digest")
            .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"));
        rig.digest();
        assert!(
            rig.memory_cursor("msg").is_some_and(|c| c.through == 2),
            "case={case} stage=resume reason=digest"
        );
    }
    let memory = crate::memory::open_for_runtime(&rig.context)
        .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"));
    let receipts: i64 = memory
        .query_row(
            "SELECT count(*) FROM digest_coverage WHERE gap IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"));
    assert!(
        receipts == if case == "missing-memory" { 0 } else { 2 },
        "case={case} stage=resume reason=receipts"
    );
    if case == "missing-memory" {
        assert!(
            rig.memory_cursor("msg").is_none(),
            "case={case} stage=resume reason=cursor"
        );
    }
    let rows: Vec<Value> = std::fs::read_to_string(rig.root.join("data/token-usage-rust.jsonl"))
        .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"))
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|_| panic!("case={case} stage=resume reason=fixture"))
        })
        .filter(|row| row["job"] == "extraction")
        .collect();
    assert!(
        rows.len() == 2
            && rows[0]["k"] == "request"
            && rows[1]["k"] == "turn"
            && rows[0]["attemptId"] == rows[1]["attemptId"]
            && rows[1]["usage"]["total"] == 92
            && checkpoints[0]["extractionId"] == rows[0]["attemptId"]
            && rows[0]["attemptId"] == attempt,
        "case={case} stage=resume reason=metering"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_preflight_distinguishes_withdrawn_authority_from_read_error() {
    use store::extraction::{Binding, PolicyError};

    let mut rig = rig("preflight-reasons", rotating(json!({})), |_| unreachable!()).await;
    rig.mimic();
    let binding = Binding::current(&rig.context, &rig.context.load_config().unwrap(), KEY).unwrap();
    assert!(matches!(binding.preflight(&rig.context, KEY), Ok(Some(_))));

    let original_cfg = rig.cfg.clone();
    rig.cfg["deny"]["private"] = json!([8808]);
    rig.save_config();
    assert_eq!(
        Binding::current(&rig.context, &rig.cfg, KEY),
        Err(PolicyError::Withdrawn)
    );
    assert_eq!(binding.verify(&rig.context, KEY), Err(PolicyError::Withdrawn));
    assert_eq!(
        binding.preflight(&rig.context, KEY).err(),
        Some(PolicyError::Withdrawn)
    );

    rig.cfg = original_cfg;
    rig.save_config();
    let intent = rig.root.join("data").join(crate::restore::RECOVERY_INTENT);
    std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
    std::fs::write(&intent, "{}").unwrap();
    assert_eq!(
        Binding::current(&rig.context, &rig.cfg, KEY),
        Err(PolicyError::Withdrawn)
    );
    assert_eq!(binding.verify(&rig.context, KEY), Err(PolicyError::Withdrawn));
    assert_eq!(
        binding.preflight(&rig.context, KEY).err(),
        Some(PolicyError::Withdrawn)
    );
    std::fs::remove_file(&intent).unwrap();

    std::fs::write(rig.root.join("config/config.json"), "{invalid").unwrap();
    assert_eq!(binding.verify(&rig.context, KEY), Err(PolicyError::Read));
    assert_eq!(
        binding.preflight(&rig.context, KEY).err(),
        Some(PolicyError::Read)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_foreground_guard_cancels_for_an_active_turn() {
    let rig = rig("active", window_40k(), |_| Ok("unused".into())).await;
    rig.seed(1..=19, long_prompt, json!({}));
    let (release, worker) = rig.stall(Arc::new(AtomicBool::new(false))).await;
    store::Store::open(&rig.context)
        .unwrap()
        .admit(&rig.request("active-foreground", "hi"))
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        worker.await.unwrap(),
        Err(crate::digest::DigestError::CancelledAt("cancelled:foreground"))
    );
    let outcome: String = rig
        .db()
        .query_row(
            "SELECT outcome FROM checkpoint_attempts ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(outcome, "cancelled");
    assert!(rig.records("summary-failed").is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn extraction_complete_guarded_preserves_first_guard_error_kind() {
    struct GuardModel {
        trigger: Box<dyn Fn() + Send + Sync>,
        restore: Box<dyn Fn() + Send + Sync>,
    }
    impl OneShot for GuardModel {
        fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
            unreachable!("extraction must invoke complete_guarded")
        }
        fn complete_guarded(
            &self,
            _system: &str,
            _input: &str,
            _within: Duration,
            held: &dyn Fn() -> bool,
        ) -> Result<(String, u64), ModelError> {
            (self.trigger)();
            assert!(held(), "guard callback must report stop");
            (self.restore)();
            Err(ModelError("cancelled"))
        }
    }

    for case in ["policy-read", "foreground-read", "hold"] {
        let rig = rig(case, window_40k(), |_| unreachable!()).await;
        rig.seed(1..=19, long_prompt, json!({}));
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg_path = rig.root.join("config/config.json");
        let saved_cfg = rig.cfg.to_string();
        let model: Arc<dyn OneShot> = if case == "policy-read" {
            let write_path = cfg_path.clone();
            Arc::new(GuardModel {
                trigger: Box::new(move || std::fs::write(&write_path, "{invalid").unwrap()),
                restore: Box::new(move || std::fs::write(&cfg_path, &saved_cfg).unwrap()),
            })
        } else if case == "foreground-read" {
            // Interrupt just the guard read, then restore the schema before settlement.
            let path = rig.root.join("data/conversations.db");
            let restore_path = path.clone();
            Arc::new(GuardModel {
                trigger: Box::new(move || {
                    rusqlite::Connection::open(&path).unwrap()
                        .execute_batch("ALTER TABLE turns RENAME TO turns_hidden").unwrap();
                }),
                restore: Box::new(move || {
                    rusqlite::Connection::open(&restore_path).unwrap()
                        .execute_batch("ALTER TABLE turns_hidden RENAME TO turns").unwrap();
                }),
            })
        } else {
            let stop = cancel.clone();
            Arc::new(GuardModel {
                trigger: Box::new(move || stop.store(true, Ordering::SeqCst)),
                restore: Box::new(|| {}),
            })
        };
        install_test_model(&rig.context, Job::Digest, model);
        let result = crate::digest::prepare_checkpoint(&rig.context, OWNER, &cancel);
        let outcome: String = rig
            .db()
            .query_row(
                "SELECT outcome FROM checkpoint_attempts ORDER BY rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if case == "policy-read" {
            assert_eq!(result, Err(crate::digest::DigestError::PolicyRead));
            assert_eq!(outcome, "failed");
            assert!(rig
                .records("summary-failed")
                .iter()
                .any(|r| r.contains("policy-read")));
        } else if case == "foreground-read" {
            assert_eq!(result, Err(crate::digest::DigestError::Storage));
            assert_eq!(outcome, "failed");
            assert!(rig.records("summary-failed").iter().any(|r| r.contains("storage")));
        } else {
            assert_eq!(
                result,
                Err(crate::digest::DigestError::CancelledAt("cancelled:hold"))
            );
            assert_eq!(outcome, "cancelled");
            assert!(rig.records("summary-failed").is_empty());
        }
    }
}
