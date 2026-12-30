use crate::runtime::tests::{runtime_fixture, FixtureRoot};
use crate::runtime::RuntimeContext;
use crate::social_state::record_reserved2_incoming;
use rusqlite::Connection;
use serde_json::json;

fn fixture() -> (FixtureRoot, RuntimeContext) {
    fixture_for(&[], &[])
}

fn fixture_for(groups: &[i64], private: &[i64]) -> (FixtureRoot, RuntimeContext) {
    let mut config = json!({"consoleToken":"fixture-console"});
    if !groups.is_empty() {
        config["allow"]["groups"] = json!(groups);
    }
    if !private.is_empty() {
        config["allow"]["private"] = json!(private);
    }
    let root = runtime_fixture(
        std::env::temp_dir().join(crate::turn_ledger::mint_id("her-verbatim-")),
        &config,
        &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
    );
    let context = RuntimeContext::from_root(&root.0).unwrap();
    drop(super::super::Store::open(&context).unwrap());
    (root, context)
}

fn receive(
    context: &RuntimeContext,
    key: &str,
    event: &str,
    id: Option<&str>,
    text: &str,
) -> Result<i64, crate::social_state::SocialError> {
    record_reserved2_incoming(
        context,
        &json!({}),
        key,
        event,
        json!({"userId":"41","sender":"member","messageId":id,"text":text,"plain":text,"time":42}),
    )
}

#[cfg(windows)]
#[test]
fn history_rechecks_vanishing_sidecars_but_refuses_main_loss_and_unknown_errors() {
    use crate::runtime::{PathIntent, BEFORE_CANONICALIZE};
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    fn denied() -> std::io::Error { std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32) }

    let (_root, ctx) = fixture();
    let check = |name: &str, step: fn(&std::path::Path) -> std::io::Result<()>| {
        let target = ctx.data_dir().join(name);
        let mut once = Some(step);
        BEFORE_CANONICALIZE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |path| {
                if path == target {
                    if let Some(step) = once.take() {
                        return step(path);
                    }
                }
                Ok(())
            }));
        });
        let result = super::super::database_path(&ctx, PathIntent::ReadOptionalFile);
        BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
        result
    };

    for name in ["conversations.db-shm", "conversations.db-wal", "conversations.db-journal"] {
        let sidecar = ctx.data_dir().join(name);
        std::fs::write(&sidecar, []).unwrap();
        assert!(check(name, |_| Err(std::io::Error::other("unknown"))).is_err());
        let result = check(name, |_| Err(denied()));
        assert_eq!(result.unwrap(), ctx.data_dir().join("conversations.db"));
        // Retrying must check the new link count, even if the first resolution was transient.
        assert!(check(name, |path| {
            std::fs::hard_link(path, path.with_extension("shared"))?;
            Err(denied())
        })
        .is_err());
        std::fs::remove_file(sidecar.with_extension("shared")).unwrap();
        let result = check(name, |path| std::fs::remove_file(path));
        assert!(!sidecar.try_exists().unwrap());
        assert_eq!(result.unwrap(), ctx.data_dir().join("conversations.db"));
    }
    let wal = ctx.data_dir().join("conversations.db-wal");
    std::fs::write(&wal, []).unwrap();
    BEFORE_CANONICALIZE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(
            move |path| {
                if path == wal {
                    Err(denied())
                } else {
                    Ok(())
                }
            },
        ));
    });
    let blocked = super::super::database_path(&ctx, PathIntent::ReadOptionalFile);
    BEFORE_CANONICALIZE.with(|slot| *slot.borrow_mut() = None);
    assert!(blocked.is_err());
    assert!(check("conversations.db", |_| Err(denied())).is_err());
    assert!(check("conversations.db", |path| std::fs::remove_file(path)).is_err());
    assert!(!ctx.data_dir().join("conversations.db").try_exists().unwrap());
}

#[test]
fn history_reset_and_revocation_readers_stay_available_during_receipt_commits() {
    const ROUNDS: i64 = 80;
    let (_root, ctx) = fixture();
    let key = "group:42";
    super::write(&ctx, |tx| {
        tx.execute(
            "INSERT INTO sessions(id, conversation, generation) VALUES('stable', ?1, 'current')",
            [key],
        )
    })
    .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let (errors, writes) = std::thread::scope(|scope| {
        let ctx = &ctx;
        let barrier = &barrier;
        let writer = scope.spawn(move || {
            let mut committed = 0;
            for index in 0..ROUNDS {
                barrier.wait();
                let result = super::write(ctx, |tx| {
                    tx.execute(
                        "INSERT INTO verbatim_state(conversation, high_water) VALUES(?1,?2)
                         ON CONFLICT(conversation) DO UPDATE SET high_water=excluded.high_water",
                        rusqlite::params![key, index],
                    )
                });
                committed += usize::from(result.is_ok());
            }
            committed
        });
        let mut errors = Vec::new();
        for _ in 0..ROUNDS {
            barrier.wait();
            for _ in 0..3 {
                match super::super::Store::live_sessions(
                    ctx,
                    [(key.to_owned(), "current".to_owned())].into(),
                ) {
                    Ok(sessions) if sessions.get(key).is_some_and(|id| id == "stable") => {}
                    other => errors.push(format!("inventory {other:?}")),
                }
                match crate::turn_ledger::reset_count(ctx, key) {
                    Ok(0) => {}
                    other => errors.push(format!("reset {other:?}")),
                }
            }
        }
        (errors, writer.join().unwrap())
    });
    assert!(writes > 0);
    assert!(errors.is_empty(), "missed reads: {errors:?}");
}

#[test]
fn verbatim_refuses_shared_database_names_before_inspection_or_write() {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let (_root, context) = fixture();
        let source = context.data_dir().join(format!("conversations.db{suffix}"));
        if !source.exists() {
            std::fs::write(&source, []).unwrap();
        }
        let external = tempfile::tempdir().unwrap();
        let alias = external.path().join("unrelated");
        std::fs::hard_link(&source, &alias).unwrap();
        let before = std::fs::read(&alias).unwrap();
        let epochs = super::restore::clear_epochs(&context);
        assert!(
            epochs.is_err(),
            "backup read a shared conversations.db{suffix}"
        );
        assert!(
            super::super::switch_reader(&context).is_err(),
            "inspector: {suffix}"
        );
        assert!(
            super::super::Store::open(&context).is_err(),
            "writer: {suffix}"
        );
        assert_eq!(std::fs::read(alias).unwrap(), before);
    }
}

#[test]
fn verbatim_commits_scoped_identity_before_projection_and_never_dedupes_by_text() {
    let (root, context) = fixture_for(&[41, 42], &[]);
    let state = root.0.join("data/social-v2.json");
    let before = json!({"conversations":{"group:41":{"lastUnreadSeq":41,"lastReadThroughSeq":41},
        "group:42":{"lastUnreadSeq":41}}})
    .to_string();
    std::fs::write(&state, &before).unwrap();
    let a = "group:41";
    let b = "group:42";
    assert_eq!(receive(&context, a, "first", None, "same").unwrap(), 42);
    std::fs::write(&state, &before).unwrap(); // Crash after SQL commit, before social publication.
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(receive(&reopened, a, "first", None, "same").unwrap(), 42);
    assert_eq!(receive(&reopened, a, "second", None, "same").unwrap(), 43);
    assert_eq!(
        receive(&reopened, a, "mid", Some("8"), "local").unwrap(),
        44
    );
    assert_eq!(
        receive(&reopened, a, "mid-retry", Some("8"), "replacement").unwrap(),
        44,
        "a transport retry must recover its first sequence"
    );
    assert_eq!(
        receive(&reopened, b, "mid", Some("8"), "other").unwrap(),
        42
    );
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    let rows = |key| {
        db.prepare("SELECT seq,text FROM verbatim_messages WHERE conversation=?1 ORDER BY seq")
            .unwrap()
            .query_map([key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(
        rows(a),
        [
            (42, "same".into()),
            (43, "same".into()),
            (44, "local".into())
        ]
    );
    assert_eq!(rows(b), [(42, "other".into())]);
    let social = crate::conversation_state::read_document(&context).unwrap();
    assert_eq!(social["conversations"][a]["lastUnreadSeq"], 44);
    assert_eq!(
        social["conversations"][a]["recentMessages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn verbatim_requires_a_complete_credential_snapshot_before_allocating_or_indexing() {
    let (root, context) = fixture_for(&[41], &[]);
    let state = root.0.join("data/social-v2.json");
    let before = json!({"conversations":{"group:42":{"agentToken":"fixture-agent"}}}).to_string();
    std::fs::write(&state, &before).unwrap();
    let disk_key = root.0.join("config/harness-api-key");
    std::fs::create_dir(&disk_key).unwrap();
    let key = "group:41";
    let event = "fixture-event";
    let text = "same fixture-console fixture-disk fixture-agent";
    assert!(
        receive(&context, key, event, None, text).is_err(),
        "an unreadable credential must block publication"
    );
    assert_eq!(std::fs::read_to_string(&state).unwrap(), before);
    std::fs::remove_dir(&disk_key).unwrap();
    std::fs::write(&disk_key, "fixture-disk").unwrap();
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    let settings = root.0.join("data/settings.db");
    std::fs::write(&settings, b"unreadable").unwrap();
    assert!(receive(&context, key, event, None, text).is_err());
    assert_eq!(std::fs::read_to_string(&state).unwrap(), before);
    std::fs::remove_file(settings).unwrap();
    let content = json!({"messageId":"fixture-console","userId":"fixture-agent","sender":"fixture-disk","text":text});
    assert_eq!(
        record_reserved2_incoming(&context, &json!({}), key, event, content).unwrap(),
        1
    );
    let persisted: String = db
        .query_row(
            "SELECT m.message_id||m.sender_id||m.sender||m.text||f.terms
         FROM verbatim_messages m JOIN verbatim_fts f ON m.id=f.rowid
         WHERE m.conversation=?1 AND f.conversation=?1",
            [key],
            |r| r.get(0),
        )
        .unwrap();
    assert!(persisted.contains("same"));
    for secret in ["fixture-console", "fixture-agent", "fixture-disk"] {
        assert!(
            !persisted.contains(secret),
            "credentials reached conversation history"
        );
    }
    assert_eq!(db.query_row("SELECT count(*) FROM verbatim_fts WHERE conversation=?1 AND verbatim_fts MATCH 'fixture'",[key],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[test]
fn verbatim_prunes_only_past_the_real_cap_in_the_same_transaction() {
    let (root, context) = fixture_for(&[41], &[41]);
    let key = "group:41";
    let other = "private:41";
    for scope in [key, other] {
        assert_eq!(
            receive(&context, scope, "first", None, "河流 passage").unwrap(),
            1
        );
    }
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    // Fill the interior in a single transaction. Exercise both exact edges through admission.
    db.execute_batch("BEGIN IMMEDIATE;
        WITH RECURSIVE fixture(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM fixture WHERE n<99999)
        INSERT INTO verbatim_messages(conversation,seq,source,at_ms,direction,sender,text)
          SELECT 'group:41',n,printf('fixture-%d',n),1,'inbound','member','interior' FROM fixture;
        INSERT INTO verbatim_fts(rowid,conversation,terms)
          SELECT id,conversation,text FROM verbatim_messages WHERE conversation='group:41' AND seq>=2;
        UPDATE verbatim_state SET high_water=99999,retained=99999 WHERE conversation='group:41';
        COMMIT;").unwrap();
    let snapshot = |scope: &str| {
        db.query_row(
        "SELECT count(*),min(seq),max(seq),
            (SELECT count(*) FROM verbatim_fts WHERE conversation=?1 AND verbatim_fts MATCH 'passage'),
            (SELECT count(*) FROM verbatim_fts WHERE conversation=?1)
         FROM verbatim_messages WHERE conversation=?1", [scope],
        |r|Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?, r.get::<_,i64>(2)?, r.get::<_,i64>(3)?, r.get::<_,i64>(4)?))).unwrap()
    };
    assert_eq!(
        receive(&context, key, "edge", None, "last").unwrap(),
        100_000
    );
    assert_eq!(snapshot(key), (100_000, 1, 100_000, 1, 100_000));
    db.execute_batch("CREATE TRIGGER prevent_prune AFTER DELETE ON verbatim_messages BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(
        receive(&context, key, "over", None, "next").is_err(),
        "a failed prune must roll back admission and its identity"
    );
    assert_eq!(snapshot(key), (100_000, 1, 100_000, 1, 100_000));
    db.execute_batch("DROP TRIGGER prevent_prune;").unwrap();
    assert_eq!(
        receive(&context, key, "over", None, "next").unwrap(),
        100_001
    );
    assert_eq!(snapshot(key), (100_000, 2, 100_001, 0, 100_000));
    assert_eq!(receive(&context, key, "first", None, "river").unwrap(), 1);
    assert_eq!(snapshot(key), (100_000, 2, 100_001, 0, 100_000));
    assert_eq!(snapshot(other), (1, 1, 1, 1, 1));
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    assert_eq!(
        receive(&reopened, key, "later", None, "again").unwrap(),
        100_002
    );
    assert_eq!(snapshot(key), (100_000, 3, 100_002, 0, 100_000));
}

#[test]
fn verbatim_visible_search_and_windows_never_cross_conversations_or_fill_missing_rows() {
    use super::read::{Detail, Reader};
    let (_root, context) = fixture_for(&[41], &[41]);
    let key = "group:41";
    let other = "private:41";
    let cfg = json!({"socialV2":{"context":{"stripFromModelText":["禁止 river","redacted","hidden speaker"]}}});
    let add = |scope: &str, id: &str, text: &str| {
        record_reserved2_incoming(&context,&cfg,scope,id,
        json!({"messageId":id,"sender":"hidden speaker","userId":"redacted","text":text,"time":42})).unwrap()
    };
    add(key, "8", "河流 river");
    add(key, "9", "禁止 river");
    add(key, "10", "rain");
    add(other, "8", "河流 river other");
    let view = crate::model_view::with_blacklist(&context, &cfg);
    let reader = Reader::open(&context, key, &view).unwrap();
    let search = reader.search("RIVER", 1).unwrap();
    assert_eq!(
        search.messages.len(),
        1,
        "a hidden candidate cannot consume the visible result budget"
    );
    let hit = &search.messages[0];
    assert_eq!(
        (hit.seq, hit.at_ms, hit.text.as_str()),
        (1, 42, "河流 river")
    );
    assert!(
        !hit.sender.contains("hidden")
            && !hit.sender_id.as_deref().unwrap_or("").contains("redacted")
    );
    assert!(!hit.source.is_empty());
    assert!(reader.search("禁止", 20).unwrap().messages.is_empty());
    assert_eq!(
        reader.search("河流", 20).unwrap().messages,
        std::slice::from_ref(hit)
    );
    assert!(reader.search("other", 20).unwrap().messages.is_empty());
    assert_eq!(reader.transport("8").unwrap(), Detail::Found(hit.clone()));
    assert_eq!(reader.sequence(1).unwrap(), Detail::Found(hit.clone()));
    assert_eq!(reader.transport("unknown").unwrap(), Detail::LegacyMiss);
    assert_eq!(
        reader.range(1, 1, 20).unwrap().messages,
        std::slice::from_ref(hit)
    );
    assert_eq!(reader.around(2, 3).unwrap().messages.len(), 3);
    assert!(reader.range(1, 4, 20).unwrap().availability.missing);
    assert!(reader.around(4, 3).unwrap().messages.is_empty());
    assert!(reader.range(1, 3, 0).is_err());
    assert!(reader.range(3, 2, 1).is_err());
    assert!(reader.sequence(0).is_err());
}

#[test]
fn verbatim_distinguishes_uncaptured_and_both_pruned_window_shapes() {
    use super::read::{Detail, Reader};
    let (root, context) = fixture_for(&[41], &[]);
    let key = "group:41";
    let cfg = json!({});
    let state = root.0.join("data/social-v2.json");
    std::fs::write(
        &state,
        json!({"conversations":{key:{"lastUnreadSeq":10}}}).to_string(),
    )
    .unwrap();
    receive(&context, key, "first", Some("41"), "start").unwrap();
    receive(&context, key, "second", Some("42"), "end").unwrap();
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    db.execute_batch(
        "BEGIN IMMEDIATE;
        DELETE FROM verbatim_messages WHERE conversation='group:41' AND seq=11;
        UPDATE verbatim_state SET retained=1, pruned_through=11 WHERE conversation='group:41';
        COMMIT;",
    )
    .unwrap();
    let r = Reader::open(&context, key, &cfg).unwrap();
    let before = r.range(1, 10, 20).unwrap();
    assert!(before.availability.uncaptured && !before.availability.pruned);
    let removed = r.range(11, 11, 20).unwrap();
    assert!(
        removed.availability.pruned && !removed.availability.uncaptured,
        "wholly pruned history must not look uncaptured"
    );
    assert_eq!(removed.earliest, Some(12));
    assert!(removed.messages.is_empty());
    assert!(matches!(r.transport("41").unwrap(),Detail::Unavailable(state) if state.pruned));
    let mixed = r.range(10, 12, 20).unwrap();
    assert!(mixed.availability.pruned && mixed.availability.uncaptured);
    assert_eq!(mixed.messages.len(), 1);
    assert_eq!(mixed.messages[0].seq, 12);
    assert_eq!(mixed.earliest, Some(12));
}

#[test]
fn verbatim_overlapping_current_and_retired_values_hide_the_entire_original_span() {
    use sha2::Digest;
    let short = "moss-lantern";
    let long = "moss-lantern-orchard";
    for (active, retired) in [(long, short), (short, long)] {
        let known = vec![active.to_owned()];
        let hashes = vec![(
            retired.len(),
            format!("{:x}", sha2::Sha256::digest(retired.as_bytes())),
        )];
        let credentials = super::Credentials {
            no_learning: false,
            known: known.clone(),
            retired: hashes.clone(),
        };
        let field = format!("before {long} after");
        let view = json!({"socialV2":{"context":{"stripFromModelText":["orchard after"]}}});
        for masked in [
            credentials.mask(&field),
            credentials.mask_for_view(&field, &json!({})),
            crate::harness::routes::redact_credentials_and_hashes(&field, &known, &hashes),
        ] {
            assert!(masked.starts_with("before ") && masked.ends_with(" after"));
            assert!(
                !masked.contains("moss") && !masked.contains("orchard"),
                "a credential survived another credential's mask"
            );
        }
        let masked = credentials.mask_for_view(&field, &view);
        assert!(
            masked.starts_with("before ")
                && !masked.contains("orchard")
                && !masked.contains("after")
        );
    }
}

#[test]
fn verbatim_retired_credentials_are_excluded_from_rows_search_and_late_voice() {
    use super::read::{Detail, Reader};
    let (root, context) = fixture_for(&[41], &[]);
    let key = "group:41";
    let cfg = json!({});
    let old = "retired-material";
    let ingest = |event: &str, id: &str| {
        record_reserved2_incoming(&context,&cfg,key,event,
        json!({"messageId":id,"sender":old,"userId":old,"text":format!("{old} [语音]"),"plain":"[语音]","time":42})).unwrap()
    };
    ingest("before", "8");
    for secret in [old, "different-material"] {
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_KEY.key,
            &json!(secret),
            "fixture",
            "console",
        )
        .unwrap();
    }
    assert!(!crate::settings::route_redaction_material(&context)
        .unwrap()
        .1
        .is_empty());
    let seq = ingest("after", old);
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    let stored = || {
        db.query_row(
            "SELECT m.message_id||m.sender_id||m.sender||m.text||f.terms
         FROM verbatim_messages m JOIN verbatim_fts f ON m.id=f.rowid
         WHERE m.conversation=?1 AND f.conversation=?1 AND m.seq=?2",
            rusqlite::params![key, seq],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert!(
        !stored().contains(old),
        "a retired credential reached the stored row"
    );
    let r = Reader::open(&context, key, &cfg).unwrap();
    assert!(r.search(old, 20).unwrap().messages.is_empty());
    for id in ["8", old] {
        let Detail::Found(message) = r.transport(id).unwrap() else {
            panic!("missing transport identity")
        };
        assert!(
            !format!("{message:?}").contains(old),
            "a retired credential reached delivery"
        );
    }
    let patch = |label: &str| {
        crate::social_state::patch_reserved2_incoming_transcript(
            &context, &cfg, key, seq, "after", None, None, label, false,
        )
    };
    let disk_key = root.0.join("config/harness-api-key");
    std::fs::create_dir(&disk_key).unwrap();
    assert!(patch("unreadable").is_err());
    std::fs::remove_dir(&disk_key).unwrap();
    assert!(patch(&format!("[语音转文字] river {old}")).unwrap());
    assert!(stored().contains("river") && !stored().contains(old));
    assert_eq!(r.search("river", 20).unwrap().messages[0].seq, seq);
    assert!(r.search(old, 20).unwrap().messages.is_empty());
    assert!(!patch("second").unwrap());
}

#[test]
fn verbatim_idless_receptions_are_distinct_but_journal_replay_is_stable() {
    use crate::inbound::{event_key, Journal, Receipt};
    let (root, context) = fixture_for(&[41], &[]);
    let key = "group:41";
    let raw = json!({"post_type":"message","message_type":"group","group_id":41,"user_id":42,
        "admission_key":"forged","message":[{"type":"text","data":{"text":"repeat"}}]})
    .to_string();
    let first = event_key(key, "message", None, &raw);
    let second = event_key(key, "message", None, &raw);
    assert_ne!(
        first, second,
        "identical arrivals without transport IDs are independent"
    );
    assert_eq!(
        event_key(key, "notice", None, &raw),
        event_key(key, "notice", None, &raw)
    );
    assert_eq!(
        event_key(key, "message", Some("8"), &raw),
        event_key(key, "message", Some("8"), "")
    );
    {
        let j = Journal::open(&context).unwrap();
        for id in [&first, &second] {
            assert_eq!(j.record_received(id, key, &raw, 42).unwrap(), Receipt::New);
        }
        assert_eq!(receive(&context, key, &first, None, "repeat").unwrap(), 1);
    }
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let j = Journal::open(&reopened).unwrap();
    let replayed = j.replayable().unwrap();
    assert_eq!(replayed.len(), 2);
    for (index, event) in replayed.iter().enumerate() {
        assert_eq!(
            receive(&reopened, key, &event.event_key, None, "repeat").unwrap(),
            index as i64 + 1
        );
    }
    assert_eq!(
        super::read::Reader::open(&context, key, &json!({}))
            .unwrap()
            .search("repeat", 20)
            .unwrap()
            .messages
            .len(),
        2
    );
}

#[test]
fn verbatim_reset_preserves_the_preupgrade_floor_and_rotation_preserves_exact_history() {
    use super::read::Reader;
    use crate::social_state::{ensure_or_rotate, generation, reset_conversation, rotate_if_epoch};
    let (root, context) = fixture_for(&[41], &[]);
    let key = "group:41";
    let cfg = json!({});
    std::fs::write(root.0.join("data/social-v2.json"),
        json!({"conversations":{key:{"lastReadThroughSeq":42,"lastUnreadSeq":39,"recentMessages":[{"seq":40}]}}}).to_string()).unwrap();
    reset_conversation(&context, key).unwrap();
    let seq = receive(&context, key, "first", Some("8"), "river").unwrap();
    assert_eq!(
        seq, 43,
        "an ordinary reset before first capture must not lose the allocation floor"
    );
    let token = ensure_or_rotate(&context, key, false).unwrap();
    rotate_if_epoch(&context, key, &[generation(&token)]).unwrap();
    assert_ne!(token, ensure_or_rotate(&context, key, false).unwrap());
    let before = Reader::open(&context, key, &cfg)
        .unwrap()
        .search("river", 20)
        .unwrap()
        .messages;
    assert_eq!(before.len(), 1);
    reset_conversation(&context, key).unwrap();
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let rows = Reader::open(&reopened, key, &cfg)
        .unwrap()
        .search("river", 20)
        .unwrap()
        .messages;
    assert_eq!(before, rows);
    let replay = crate::social_state::record_mimic_incoming(
        &reopened,
        &cfg,
        &crate::social_state::mode_stamp(&reopened).unwrap(),
        key,
        "first",
        json!({"messageId":"8","userId":"41","text":"river","time":42}),
        None,
    )
    .unwrap();
    assert!(
        replay.is_none(),
        "old receipts must not wake a reset session"
    );
    let social = crate::conversation_state::read_document(&reopened).unwrap();
    assert!(!social["conversations"][key].to_string().contains("river"));
    assert_eq!(receive(&reopened, key, "second", None, "next").unwrap(), 44);
}

const CLEAR: &str = "/api/session/clear-history";

fn clear(context: &RuntimeContext, key: &str) -> (u16, serde_json::Value) {
    crate::console::admin_request(
        context,
        "POST",
        CLEAR,
        Some(&json!({"key":key,"confirm":true})),
    )
}

#[test]
fn verbatim_clear_requires_explicit_admin_confirmation_and_fences_only_one_conversation() {
    use super::read::{Detail, Reader};
    let (root, context) = fixture_for(&[41, 42], &[]);
    let cfg = json!({});
    let a = "group:41";
    let b = "group:42";
    for key in [a, b] {
        receive(&context, key, "one", Some("8"), "river").unwrap();
        receive(&context, key, "two", None, "stream").unwrap();
    }
    let token = crate::social_state::ensure_or_rotate(&context, a, false).unwrap();
    let before = crate::conversation_state::read_document(&context).unwrap();
    let request = json!({"key":a,"confirm":true});
    assert_eq!(
        crate::console::agent_request(&context, "POST", CLEAR, Some(&request), &token).0,
        403
    );
    for bad in [
        json!({"key":a}),
        json!({"key":a,"confirm":false}),
        json!({"key":a,"confirm":"true"}),
        json!({"key":"*","confirm":true}),
        json!({"key":a,"confirm":true,"all":true}),
    ] {
        assert_eq!(
            crate::console::admin_request(&context, "POST", CLEAR, Some(&bad)).0,
            400
        );
    }
    assert_eq!(
        crate::conversation_state::read_document(&context).unwrap(),
        before
    );
    let open = Reader::open(&context, a, &cfg).unwrap();
    assert!(matches!(open.transport("8").unwrap(), Detail::Found(_)));
    let (status, body) = clear(&context, a);
    assert_eq!(status, 200, "clear failed: {body}");
    assert_eq!(body["key"], a);
    assert!(body["ok"] == true);
    assert!(matches!(open.sequence(1).unwrap(),Detail::Unavailable(v) if v.cleared));
    drop(open);
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let after = crate::conversation_state::read_document(&reopened).unwrap();
    assert_eq!(before["conversations"][b], after["conversations"][b]);
    assert!(!after["conversations"][a].to_string().contains("river"));
    assert_ne!(
        crate::social_state::token(&reopened, a).unwrap().as_deref(),
        Some(token.as_str())
    );
    let r = Reader::open(&reopened, a, &cfg).unwrap();
    for id in ["8", "unknown"] {
        assert!(matches!(r.transport(id).unwrap(),Detail::Unavailable(v) if v.cleared));
    }
    assert!(r.search("river", 20).unwrap().messages.is_empty());
    let other = Reader::open(&reopened, b, &cfg).unwrap();
    assert_eq!(other.search("river", 20).unwrap().messages.len(), 1);
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    for name in ["verbatim_messages", "verbatim_fts"] {
        let sql = format!("SELECT count(*) FROM {name} WHERE conversation=?1");
        assert_eq!(db.query_row(&sql, [a], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(db.query_row(&sql, [b], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }
    for (event, id) in [("one", Some("8")), ("two", None), ("copy", Some("8"))] {
        assert!(crate::social_state::record_mimic_incoming(
            &reopened,
            &cfg,
            &crate::social_state::mode_stamp(&reopened).unwrap(),
            a,
            event,
            json!({"messageId":id,"text":"river","time":42}),
            None
        )
        .unwrap()
        .is_none());
    }
    assert!(
        !crate::conversation_state::read_document(&reopened).unwrap()["conversations"][a]
            .to_string()
            .contains("river")
    );
    assert_eq!(receive(&reopened, a, "later", Some("9"), "new").unwrap(), 3);
    let w = r.range(1, 3, 20).unwrap();
    assert!(w.availability.cleared && w.availability.missing);
    assert_eq!(w.earliest, Some(3));
    assert_eq!(w.messages.len(), 1);
    assert_eq!(w.messages[0].text, "new");
}

#[test]
fn verbatim_clear_refuses_busy_or_invalid_storage_before_touching_state_and_fences_queued_admissions(
) {
    use crate::inbound::{event_key, Journal};
    let (root, context) = fixture_for(&[41], &[]);
    let key = "group:41";
    let identity = event_key(key, "message", None, "same");
    let j = Journal::open(&context).unwrap();
    j.record_received(&identity, key, "same", 42).unwrap();
    receive(&context, key, "recorded", Some("8"), "retained").unwrap();
    let old = crate::conversation_state::read_document(&context).unwrap();
    let resets = crate::turn_ledger::reset_count(&context, key).unwrap();
    let unchanged = || {
        assert_eq!(
            crate::conversation_state::read_document(&context).unwrap(),
            old
        );
        assert_eq!(
            crate::turn_ledger::reset_count(&context, key).unwrap(),
            resets
        );
        let window = super::read::Reader::open(&context, key, &json!({}))
            .unwrap()
            .search("retained", 20)
            .unwrap();
        assert_eq!(window.messages.len(), 1);
    };
    let mut errors = Vec::new();
    for path in ["conversations.db", "inbound.db"] {
        let blocker = Connection::open(root.0.join("data").join(path)).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = std::time::Instant::now();
        let (status, body) = clear(&context, key);
        assert_eq!(status, 503, "clear must refuse a busy {path}: {body}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "must not queue under the social gate"
        );
        errors.push(body["error"].as_str().unwrap().to_owned());
        drop(blocker);
        unchanged();
    }
    assert_eq!(errors, ["聊天记录库暂时不可用，请稍后重试。"; 2]);
    let db = Connection::open(root.0.join("data/conversations.db")).unwrap();
    db.execute_batch("CREATE TRIGGER prevent_clear AFTER DELETE ON verbatim_messages BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    let (status, body) = clear(&context, key);
    assert_eq!(status, 503);
    assert_eq!(
        body["error"],
        "暂时无法确认清除结果，请先刷新并核对会话状态。"
    );
    unchanged();
    db.execute_batch("DROP TRIGGER prevent_clear").unwrap();
    assert_eq!(clear(&context, key).0, 200);
    let queued = j.replayable().unwrap();
    assert_eq!(
        queued.len(),
        1,
        "the independent inbound ledger remains intact"
    );
    let reopened = RuntimeContext::from_root(&root.0).unwrap();
    let replay = crate::social_state::record_mimic_incoming(
        &reopened,
        &json!({}),
        &crate::social_state::mode_stamp(&reopened).unwrap(),
        key,
        &queued[0].event_key,
        json!({"userId":"41","text":"before-clear","time":42}),
        None,
    )
    .unwrap();
    assert_eq!(
        replay, None,
        "a queued pre-clear event is retired even if SQL never saw it"
    );
    assert_eq!(receive(&reopened, key, "new", None, "fresh").unwrap(), 2);
    assert!(!crate::conversation_state::read_document(&reopened)
        .unwrap()
        .to_string()
        .contains("before-clear"));
}

#[test]
fn verbatim_unconfirmed_first_reply_does_not_erase_the_legacy_boundary_on_reset() {
    let (root, context) = fixture_for(&[], &[41]);
    let key = "private:41";
    std::fs::write(
        root.0.join("data/social-v2.json"),
        json!({"conversations":{key:{"lastUnreadSeq":42}}}).to_string(),
    )
    .unwrap();
    super::begin_reply(&context, key).unwrap();
    crate::social_state::reset_conversation(&context, key).unwrap();
    assert_eq!(receive(&context, key, "first", None, "new").unwrap(), 43);
    let window = super::read::Reader::open(&context, key, &json!({}))
        .unwrap()
        .range(41, 43, 3)
        .unwrap();
    assert!(
        window.availability.uncaptured,
        "pre-upgrade messages must remain uncaptured"
    );
    assert_eq!(window.messages.len(), 1);
}

#[test]
fn w2_retained_history_reader_never_restarts_an_earlier_sqlite_busy_wait() {
    use std::time::{Duration, Instant};

    let (_root, context) = fixture();
    let writer = Connection::open(context.data_dir().join("conversations.db")).unwrap();
    writer.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    let view = json!({});
    let start = Instant::now();
    let deadline = start + Duration::from_millis(250);
    let reader =
        super::read::Reader::open_within(&context, "group:42", &view, Some(deadline)).unwrap();
    assert!(reader.pinned_within(&[], Some(deadline)).is_ok());

    // Spend part of the same clock on another statement before a writer enters.
    let scan = Connection::open_in_memory().unwrap();
    let guard =
        her_memory::SqlDeadlineGuard::arm(&scan, deadline - Duration::from_millis(100)).unwrap();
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

    writer.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let before = Instant::now();
    assert!(before < deadline);
    let blocked = reader.pinned_within(&[], Some(deadline));
    let returned = Instant::now();
    writer.execute_batch("ROLLBACK;").unwrap();
    eprintln!(
        "retained reader remaining={:?} waited={:?} total={:?}",
        deadline.duration_since(before),
        returned.duration_since(before),
        returned.duration_since(start),
    );
    assert!(
        blocked.is_err(),
        "contended history cannot be reported as an empty result"
    );
    assert!(
        returned < deadline,
        "a later statement reused the opening busy timeout"
    );
}

#[test]
fn w2_wake_directory_stops_between_anchors_and_preserves_sparse_result() {
    verify_directory_stall("prior-generation");
}

#[test]
fn w2_wake_directory_current_anchors_cannot_displace_a_complete_burst() {
    verify_directory_stall("current-generation");
}

fn verify_directory_stall(token: &str) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let (_root, context) = fixture_for(&[42], &[]);
    let key = "group:42";
    let seq1 = receive(&context, key, "first anchor", Some("m1"), "first").unwrap();
    let seq2 = receive(&context, key, "second anchor", Some("m2"), "second").unwrap();
    let messages = super::read::Reader::open(&context, key, &json!({}))
        .unwrap()
        .range(seq1, seq2, 2)
        .unwrap()
        .messages;
    let anchors = [messages[0].anchor(), messages[1].anchor()];
    super::super::seed_session(&context, key, "earlier", token);
    super::write(&context, |tx| {
        tx.execute(
            "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms)
             VALUES('t','earlier',?1,'mimic','completed',1,2)",
            [key],
        )?;
        tx.execute(
            "INSERT INTO events(session_id,turn_id,kind,payload,created_ms)
             VALUES('earlier','t','checkpoint',?1,1)",
            [json!({"newSummary":true, "through":1, "summary":"earlier", "anchors":anchors}).to_string()],
        )
    })
    .unwrap();
    let conn = crate::memory::open_ready_for_runtime(&context).unwrap();
    let hit = crate::memory::write_memory(
        &conn,
        &crate::memory::MemoryInput {
            owner_type: "session",
            owner_id: key,
            scope: "group",
            kind: "fact",
            subject: None,
            content: "orchard compass lantern",
            tags: None,
            source: "fixture",
            importance: 0.5,
        },
    )
    .unwrap();
    drop(conn);
    let conv = crate::conversation_state::Conversation::from_value(&json!({
        "agentToken":"current-generation",
        "unread":[{"seq":1, "text":"orchard compass lantern steady", "sender":"speaker"}]
    }))
    .unwrap();
    let preview = || {
        crate::briefing::preview_wake(&crate::briefing::WakePreviewRequest {
            context: &context,
            cfg: &json!({}),
            key,
            reason: "atMention",
            prebuilt: "",
            conversation: Some(&conv),
            include_token: false,
            redact_model_view: true,
            snapshot: &crate::briefing::InMemoryWakeSnapshot::empty(),
            recall_store: None,
        })
        .unwrap()
    };
    let normal = preview();
    assert!(normal.history_slot.present);
    assert_eq!(normal.recalled, [hit]);

    // Make the first anchor consume the directory's share of the original Wake.
    // A real interrupted SQL scan supplies the load without sleeping or waiting on a writer.
    let scan = Connection::open_in_memory().unwrap();
    let started = Instant::now();
    let stop = started + Duration::from_millis(165);
    super::read::TEST_PINNED_ANCHOR_QUERIES.store(0, Ordering::Relaxed);
    super::read::AFTER_PINNED_ANCHOR_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            if super::read::TEST_PINNED_ANCHOR_QUERIES.load(Ordering::Relaxed) != 1 {
                return;
            }
            let guard = her_memory::SqlDeadlineGuard::arm(&scan, stop).unwrap();
            let err = scan
                .query_row(
                    "WITH RECURSIVE load(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM load)
                 SELECT sum(n) FROM load",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_err();
            assert_eq!(
                err.sqlite_error_code(),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
            assert!(guard.finish());
        }));
    });
    let stalled = preview();
    let elapsed = started.elapsed();
    super::read::AFTER_PINNED_ANCHOR_HOOK.with(|slot| *slot.borrow_mut() = None);
    let queries = super::read::TEST_PINNED_ANCHOR_QUERIES.load(Ordering::Relaxed);
    eprintln!(
        "directory queries={queries} elapsed={elapsed:?} measured_ns={} ids={:?}",
        stalled.wake_elapsed_ns, stalled.recalled
    );
    assert_eq!(queries, 1, "a second directory anchor started after expiry");
    assert!(!stalled.history_slot.present);
    assert_eq!(stalled.recalled, normal.recalled);
    assert!(stalled.wake_elapsed_ns >= Duration::from_millis(150).as_nanos() as u64);
    assert!(elapsed <= Duration::from_millis(250));
    assert!(!stalled.wake_deadline_exceeded);
}

#[test]
fn r5_02_pinned_within_stops_before_later_anchor_after_deadline_expiry() {
    let (_root, context) = fixture_for(&[42], &[]);
    let key = "group:42";
    let seq1 = receive(&context, key, "first anchor", Some("m1"), "e1").unwrap();
    let seq2 = receive(&context, key, "second anchor", Some("m2"), "e2").unwrap();
    let cfg = json!({});
    let reader = super::read::Reader::open(&context, key, &cfg).unwrap();
    let msgs = reader.range(seq1, seq2, 10).unwrap().messages;
    assert_eq!(msgs.len(), 2);
    let anchors = vec![msgs[0].anchor(), msgs[1].anchor()];

    super::read::TEST_PINNED_ANCHOR_QUERIES.store(0, std::sync::atomic::Ordering::Relaxed);
    super::read::AFTER_PINNED_ANCHOR_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|| {
            std::thread::sleep(std::time::Duration::from_millis(35));
        }));
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(15);
    let err = reader.pinned_within(&anchors, Some(deadline)).unwrap_err();
    super::read::AFTER_PINNED_ANCHOR_HOOK.with(|slot| {
        *slot.borrow_mut() = None;
    });
    assert!(
        err.contains("budget expired"),
        "expected Wake deadline expiry on later anchor, got: {err}"
    );
    assert_eq!(
        super::read::TEST_PINNED_ANCHOR_QUERIES.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "second anchor query must not start after deadline expired following first anchor"
    );
}
