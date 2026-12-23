//! Real disposable Persona library and Evolution database. No model or transport.
use super::*;

#[test]
fn never_switches_if_reservation_fails() {
    let fix = approved_manual("undo-reserve");
    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER block_claim BEFORE UPDATE ON persona_suggestions
         WHEN NEW.status='publishing' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let before = crate::persona::load(&fix.context).unwrap();
    let err = undo(
        &fix.context,
        &undo_target(&fix.context, "ps1"),
        &crate::persona::open_authority,
    )
    .unwrap_err();
    assert_eq!(err.0, 503);
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert_eq!(crate::persona::load(&reopened).unwrap(), before);
    assert_eq!(
        find_persona_suggestion(&reopened, "ps1").unwrap().unwrap()["status"],
        "approved"
    );
    assert_eq!(manual_outcomes(&reopened).len(), 1);
}

#[test]
fn prepared_decisions_never_wait_or_replay_a_busy_transaction() {
    let fix = approved_manual("undo-busy");
    let mut store = crate::evolution_store::ManualDecisions::open(&fix.context).unwrap();
    let timeout: i64 = store
        .commit(|tx| {
            Ok(tx
                .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
                .unwrap())
        })
        .unwrap();
    assert_eq!(timeout, 0);

    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let err = store
        .commit::<()>(|_| panic!("busy writer admitted the decision"))
        .unwrap_err();
    assert_eq!(err.0, 503);
    db.execute_batch("ROLLBACK").unwrap();
    assert_eq!(manual_outcomes(&fix.context).len(), 1);
}

#[test]
fn joins_overlapping_requests_and_keeps_one_reversal() {
    let fix = approved_manual("undo-race");
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let act = |via_body: bool| {
            let ctx = RuntimeContext::from_root(&fix.root).unwrap();
            let checked = std::cell::Cell::new(false);
            let permission = || {
                if !checked.replace(true) {
                    barrier.wait();
                }
                Ok(None)
            };
            if via_body {
                undo_from_body(&ctx, &undo_request(&ctx, "ps1"), &permission)
            } else {
                undo(&ctx, &undo_target(&ctx, "ps1"), &permission)
            }
        };
        let first = scope.spawn(move || act(true));
        let second = act(false);
        let first = first.join().unwrap().unwrap();
        assert_eq!(first["restoredVersion"], 1);
        assert_eq!(
            second.unwrap()["suggestion"]["undoId"],
            first["suggestion"]["undoId"]
        );
    });
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert_eq!(manual_outcomes(&reopened).len(), 2);
    assert_eq!(
        crate::persona::load(&reopened).unwrap()["personas"]["p1"]["activeVersion"],
        1
    );
}

#[test]
fn does_not_refund_automatic_use_or_charge_a_failed_gate() {
    let (fix, item) = pending_manual("undo-week", false);
    let stamp = now();
    let mut reverted = item;
    reverted["mode"] = json!("auto");
    reverted["status"] = json!("reverted");
    reverted["resolvedBy"] = json!("undo");
    reverted["applicationOrigin"] = json!("narrowed");
    reverted["createdAt"] = json!(stamp);
    let failed = json!({"id":"ps2","personaId":"p1","mode":"auto","status":"reverted",
                        "resolvedBy":"faithfulness","createdAt":stamp});
    let used = mutate_persona_suggestions(&fix.context, |tx| {
        save_suggestion_tx(tx, &reverted)?;
        insert_new_suggestion_tx(tx, failed)?;
        weekly_auto_applied_count_tx(tx, "p1", stamp - WEEK_MS)
    })
    .unwrap();
    assert_eq!(used, 1);
    let doc = load(&fix.context).unwrap();
    assert_eq!(weekly_auto_applied_count(&doc, "p1", stamp), 1);
    assert_eq!(
        weekly_auto_applied_count(&doc, "p1", stamp + WEEK_MS + 1),
        0
    );
}

fn open_stores(fix: &Fixture) -> RuntimeContext {
    RuntimeContext::from_root(&fix.root).unwrap()
}

fn undo_ledger_counts(ctx: &RuntimeContext) -> (usize, usize) {
    manual_outcomes(ctx)
        .iter()
        .fold((0, 0), |(accepted, reverted), entry| match &entry.status {
            crate::evolution_ledger::LedgerStatus::Accepted => (accepted + 1, reverted),
            crate::evolution_ledger::LedgerStatus::Reverted => (accepted, reverted + 1),
            _ => (accepted, reverted),
        })
}

fn interrupted_undo(step: &'static str, via_body: bool) -> Fixture {
    let fix = approved_manual(&format!(
        "interrupted-undo-{}-{via_body}",
        step.replace('/', "-")
    ));
    let ctx = &fix.context;
    let prior = crate::persona::load(ctx).unwrap();
    assert_eq!(prior["personas"]["p1"]["activeVersion"], 2);
    assert!(!prior["lastManualApproval"].is_null());

    let checked = std::cell::Cell::new(false);
    let interrupt = || {
        if checked.replace(true) {
            crate::guarded_file::STEP_HOOK.with(|slot| {
                let mut writing = false;
                *slot.borrow_mut() = Some(Box::new(move |current| {
                    writing |= current == "temp/sync";
                    if writing && current == step {
                        Err(std::io::Error::other("interrupted undo"))
                    } else {
                        Ok(())
                    }
                }));
            });
        }
        Ok(None)
    };
    let result = if via_body {
        undo_from_body(ctx, &undo_request(ctx, "ps1"), &interrupt)
    } else {
        undo(ctx, &undo_target(ctx, "ps1"), &interrupt)
    };
    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert_eq!(result.unwrap_err().0, 503);
    assert_eq!(
        find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
        "publishing"
    );
    assert_eq!(undo_ledger_counts(ctx), (1, 0));
    fix
}

#[test]
fn replays_interrupted_write_for_both_entries() {
    let open = &crate::persona::open_authority;
    for (step, via_body) in [
        ("temp/sync", false),
        ("temp/sync", true),
        ("dir/sync", false),
        ("dir/sync", true),
    ] {
        let fix = interrupted_undo(step, via_body);
        let ctx = open_stores(&fix);
        let before = crate::persona::load(&ctx).unwrap();
        assert_eq!(
            before["personas"]["p1"]["activeVersion"],
            if step == "temp/sync" { 2 } else { 1 }
        );
        let receipt = before["lastManualApproval"].clone();
        let approved = list(&ctx, None, Some("approved")).unwrap();
        assert_eq!(approved["suggestions"][0]["id"], "ps1");
        assert!(approved["suggestions"][0].get("publication").is_none());

        let recovered = if via_body {
            undo(&ctx, &undo_target(&ctx, "ps1"), open).unwrap()
        } else {
            undo_from_body(&ctx, &undo_request(&ctx, "ps1"), open).unwrap()
        };
        assert_eq!(recovered["restoredVersion"], 1);
        assert_eq!(recovered["activeVersion"], 1);
        let after = crate::persona::load(&ctx).unwrap();
        assert_eq!(after["personas"]["p1"]["activeVersion"], 1);
        if step == "temp/sync" {
            assert_ne!(after["lastManualApproval"], receipt);
        } else {
            assert_eq!(after["lastManualApproval"], receipt);
        }
        let final_receipt = after["lastManualApproval"].clone();

        let ctx = open_stores(&fix);
        let repeated = if via_body {
            undo(&ctx, &undo_target(&ctx, "ps1"), open).unwrap()
        } else {
            undo_from_body(&ctx, &undo_request(&ctx, "ps1"), open).unwrap()
        };
        assert_eq!(repeated["restoredVersion"], 1);
        assert_eq!(repeated["activeVersion"], 1);
        assert_eq!(undo_ledger_counts(&ctx), (1, 1));
        assert_eq!(
            crate::persona::load(&ctx).unwrap()["lastManualApproval"],
            final_receipt
        );
    }
}

#[test]
fn preserves_later_explicit_selection() {
    let fix = approved_manual("undo-recovery-reselection");
    let open = &crate::persona::open_authority;
    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER block_final BEFORE UPDATE ON persona_suggestions
         WHEN NEW.status='reverted' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
    )
    .unwrap();
    let ctx = open_stores(&fix);
    assert_eq!(
        undo(&ctx, &undo_target(&ctx, "ps1"), open).unwrap_err().0,
        503
    );
    assert_eq!(
        crate::persona::load(&ctx).unwrap()["personas"]["p1"]["activeVersion"],
        1
    );
    assert_eq!(
        find_persona_suggestion(&ctx, "ps1").unwrap().unwrap()["status"],
        "publishing"
    );

    crate::persona::approve(&ctx, &json!({"id": "p1", "version": 2}), open).unwrap();
    assert_eq!(
        crate::persona::load(&ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    db.execute_batch("DROP TRIGGER block_final").unwrap();
    let before = crate::persona::load(&ctx).unwrap();
    let revoked = || Err((403, "revoked".into()));
    assert_eq!(
        undo_from_body(&ctx, &undo_request(&ctx, "ps1"), &revoked)
            .unwrap_err()
            .0,
        403
    );
    assert_eq!(crate::persona::load(&ctx).unwrap(), before);
    assert_eq!(
        find_persona_suggestion(&ctx, "ps1").unwrap().unwrap()["status"],
        "publishing"
    );
    assert_eq!(undo_ledger_counts(&ctx), (1, 0));

    let restored = undo_from_body(&ctx, &undo_request(&ctx, "ps1"), open).unwrap();
    assert_eq!(restored["restoredVersion"], 1);
    assert_eq!(restored["activeVersion"], 2);
    assert_eq!(
        crate::persona::load(&ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    assert_eq!(
        find_persona_suggestion(&ctx, "ps1").unwrap().unwrap()["status"],
        "reverted"
    );
    assert_eq!(undo_ledger_counts(&ctx), (1, 1));
}

#[test]
fn owner_command_reports_the_historical_restore_and_keeps_a_later_choice() {
    let fix = approved_manual("undo-command");
    let ctx = &fix.context;
    let open = &crate::persona::open_authority;
    let command = format!("/persona undo {}", undo_target(ctx, "ps1"));
    let send = || crate::persona_command::execute(ctx, &command, open);
    let first = send();
    assert!(
        first.contains("已撤销") && first.contains("恢复至 v1"),
        "{first}"
    );
    crate::persona::approve(ctx, &json!({"id":"p1","version":2}), open).unwrap();
    let again = send();
    assert!(
        again.contains("恢复至 v1") && again.contains("当前启用 v2"),
        "{again}"
    );
    assert_eq!(undo_ledger_counts(ctx), (1, 1));
    assert_eq!(
        crate::persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
}

#[test]
fn revoked_or_superseded_before_publication_never_discloses_or_switches() {
    let fix = approved_manual("undo-competing");
    let ctx = &fix.context;
    let open = &crate::persona::open_authority;
    let entered = std::cell::Cell::new(false);
    let competing = || {
        if entered.replace(true) {
            crate::persona::update(ctx, &json!({"id":"p1","notes":"owner choice"}), open).unwrap();
        }
        Ok(None)
    };
    assert_eq!(
        undo(ctx, &undo_target(ctx, "ps1"), &competing)
            .unwrap_err()
            .0,
        409
    );
    assert_undo_refused(&fix, 3, true);
    let entered = std::cell::Cell::new(false);
    let revoked = || {
        if !entered.replace(true) {
            Ok(None)
        } else {
            Err(fail(403, "revoked"))
        }
    };
    let stale = json!({"id":"ps1","applicationId":"stale"});
    assert_eq!(
        undo_from_body(ctx, &stale, &revoked).unwrap_err(),
        fail(403, "revoked")
    );
}

#[test]
fn uncertain_receipts_never_retire_or_replace_a_reservation() {
    let fix = interrupted_undo("dir/sync", true);
    let ctx = &fix.context;
    let path = fix.root.join("data/personas.json");
    let valid = crate::persona::load(ctx).unwrap();
    let row = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
    for unknown in [Value::Null, json!("different-activation")] {
        let mut changed = valid.clone();
        changed["lastManualApproval"] = unknown;
        std::fs::write(&path, changed.to_string()).unwrap();
        let open = &crate::persona::open_authority;
        assert_eq!(
            undo(ctx, &undo_target(ctx, "ps1"), open).unwrap_err().0,
            503
        );
        assert_eq!(manual::recover_previous(ctx, open).unwrap_err().0, 503);
        assert_eq!(find_persona_suggestion(ctx, "ps1").unwrap().unwrap(), row);
        assert_eq!(crate::persona::load(ctx).unwrap(), changed);
        assert_eq!(undo_ledger_counts(ctx), (1, 0));
    }
    std::fs::write(&path, valid.to_string()).unwrap();
    undo(
        ctx,
        &undo_target(ctx, "ps1"),
        &crate::persona::open_authority,
    )
    .unwrap();
    assert_eq!(undo_ledger_counts(ctx), (1, 1));
}

pub(super) fn add_archive_inputs(fix: &Fixture) {
    Connection::open(fix.root.join("data/memory.db"))
        .unwrap()
        .execute_batch("CREATE TABLE probe(value TEXT)")
        .unwrap();
    Connection::open(fix.root.join("data/conversations.db"))
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE probe(value TEXT)")
        .unwrap();
}

#[test]
fn archived_claim_restores_the_matching_pair_on_either_side_of_replace() {
    for step in ["leaf/replace", "dir/sync"] {
        let fix = interrupted_undo(step, false);
        add_archive_inputs(&fix);
        let open = &crate::persona::open_authority;
        let ctx = &fix.context;
        let before = crate::persona::load(ctx).unwrap();
        let claim = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
        let archive = crate::backup::create(ctx, &|| Ok(())).unwrap();
        let once = undo(ctx, &undo_target(ctx, "ps1"), open).unwrap();
        crate::persona::approve(ctx, &json!({"id":"p1","version":2}), open).unwrap();
        let chosen = crate::persona::load(ctx).unwrap();
        crate::restore::rollback_restore_fixture(ctx, &archive);
        assert_eq!(crate::persona::load(ctx).unwrap(), chosen);
        assert_eq!(undo_ledger_counts(ctx), (1, 1));
        crate::restore::restore_fixture(ctx, &archive);
        let reopened = open_stores(&fix);
        assert_eq!(crate::persona::load(&reopened).unwrap(), before);
        assert_eq!(
            find_persona_suggestion(&reopened, "ps1").unwrap().unwrap(),
            claim
        );
        let again = undo_from_body(&reopened, &undo_request(&reopened, "ps1"), open).unwrap();
        assert_eq!(again["activeVersion"], 1);
        assert_eq!(
            again["suggestion"]["undoId"] == once["suggestion"]["undoId"],
            step == "dir/sync"
        );
        assert_eq!(undo_ledger_counts(&reopened), (1, 1));
    }
}

#[test]
fn restoring_earlier_counters_does_not_reuse_application_identity() {
    let (fix, item) = pending_manual("undo-restore-counter", false);
    add_archive_inputs(&fix);
    let open = &crate::persona::open_authority;
    let ctx = &fix.context;
    let doc = crate::persona::load(ctx).unwrap();
    let base = crate::persona::active_version_record(&doc, "p1").unwrap();
    let archive = crate::backup::create(ctx, &|| Ok(())).unwrap();
    let approve = || manual::settle(ctx, &item, &base, passed_gate(&item), open).unwrap();
    let first = approve();
    let stale = json!({"id":"ps1","applicationId":first["suggestion"]["applicationId"]});
    undo_from_body(ctx, &stale, open).unwrap();
    crate::restore::restore_fixture(ctx, &archive);
    let second = approve();
    assert_ne!(
        second["suggestion"]["applicationId"],
        stale["applicationId"]
    );
    assert_eq!(undo_from_body(ctx, &stale, open).unwrap_err().0, 409);
    let old_command = format!(
        "/persona undo ps1:{}",
        stale["applicationId"].as_str().unwrap()
    );
    let reply = crate::persona_command::execute(ctx, &old_command, open);
    assert!(reply.contains("失败"), "{reply}");
    assert_eq!(
        crate::persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    assert_eq!(undo_ledger_counts(ctx), (1, 0));
}

#[test]
fn ledger_and_suggestion_pressure_keep_decisions_through_recovery_and_replay() {
    let fix = interrupted_undo("dir/sync", false);
    let ctx = &fix.context;
    for _ in 0..2 {
        mutate_persona_suggestions(ctx, |tx| {
            for _ in 0..201 {
                insert_new_suggestion_tx(tx, json!({"personaId":"p2","status":"pending"}))?;
            }
            for _ in 0..401 {
                let entry = ledger_entry_from_suggestion(
                    ctx,
                    &json!({"personaId":"p2","modelRoute":"fixture","modelId":"fixture"}),
                    crate::evolution_ledger::LedgerStatus::Pending,
                    None,
                    None,
                    String::new(),
                    None,
                );
                insert_ledger_entry_in_tx(tx, entry)?;
            }
            Ok(())
        })
        .unwrap();
        let reopened = open_stores(&fix);
        let result = undo(
            &reopened,
            &undo_target(&reopened, "ps1"),
            &crate::persona::open_authority,
        )
        .unwrap();
        assert_eq!(result["restoredVersion"], 1);
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM ledger_entries WHERE suggestion_id='ps1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }
}

#[test]
fn approval_targets_cannot_be_inferred_from_a_reusable_suggestion_id() {
    let fix = approved_manual("undo-bare-id");
    let ctx = &fix.context;
    let open = &crate::persona::open_authority;
    let msg = crate::persona_command::execute(ctx, "/persona undo ps1", open);
    assert!(msg.contains("失败"), "{msg}");
    assert_eq!(
        undo_from_body(ctx, &json!({"id":"ps1"}), open)
            .unwrap_err()
            .0,
        400
    );
    assert_eq!(undo_ledger_counts(ctx), (1, 0));
}

#[test]
fn recovery_preserves_a_newer_rejection_of_the_same_edit() {
    let fix = interrupted_undo("dir/sync", true);
    let ctx = &fix.context;
    let open = &crate::persona::open_authority;
    let accepted = manual_outcomes(ctx).pop().unwrap();
    let other = mutate_persona_suggestions(ctx, |tx| {
        insert_new_suggestion_tx(
            tx,
            json!({
                "personaId":"p1", "mode":"manual", "status":"pending", "createdAt":now(),
                "editFingerprint":accepted.edit_fingerprint, "part":"notes", "baseVersion":1
            }),
        )
    })
    .unwrap();
    reject(ctx, &json!({"id":other["id"]}), open).unwrap();
    let latest = || {
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        db.query_row("SELECT entry_id FROM ledger_recent_rejections WHERE target_id='p1' AND edit_fingerprint=?1",
                     [&accepted.edit_fingerprint], |row| row.get::<_, String>(0)).unwrap()
    };
    let fresh = latest();
    manual::recover_previous(ctx, open).unwrap();
    assert_eq!(latest(), fresh);
    assert_eq!(undo_ledger_counts(ctx), (1, 1));
}

#[test]
fn full_reversal_history_retains_the_next_unrelated_ledger_outcome() {
    use crate::evolution_ledger::LedgerStatus;
    let (fix, _) = pending_manual("saturated-ledger", false);
    let ctx = &fix.context;
    let newest = mutate_persona_suggestions(ctx, |tx| {
        tx.execute("DELETE FROM persona_suggestions", []).unwrap();
        let fixture = json!({
            "personaId":"p2", "mode":"manual", "status":"reverted", "createdAt":1,
            "resolvedBy":"undo", "modelRoute":"fixture", "modelId":"fixture"
        });
        for n in 0..200 {
            let mut row = fixture.clone();
            row["applicationId"] = json!(format!("activation-{n}"));
            let row = insert_new_suggestion_tx(tx, row)?;
            for status in [LedgerStatus::Accepted, LedgerStatus::Reverted] {
                let entry = ledger_entry_from_suggestion(
                    ctx,
                    &row,
                    status,
                    None,
                    None,
                    String::new(),
                    None,
                );
                insert_ledger_entry_in_tx(tx, entry)?;
            }
        }
        let mut other = ledger_entry_from_suggestion(
            ctx,
            &fixture,
            LedgerStatus::Pending,
            None,
            None,
            String::new(),
            None,
        );
        other.target_kind = "playbook".to_owned();
        other.target_id = "example".to_owned();
        Ok(insert_ledger_entry_in_tx(tx, other)?.id)
    })
    .unwrap();
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert!(manual_outcomes(&reopened).iter().any(|e| e.id == newest));
}

#[test]
fn retention_retires_deleted_personas_but_preserves_in_flight_evaluation() {
    let fix = approved_manual("retire-deleted");
    let ctx = &fix.context;
    let current = find_persona_suggestion(ctx, "ps1").unwrap().unwrap();
    // These approvals are retired. The owner deleted every library entry
    // except p1 and reclaiming a slot must keep p1's activation available.
    mutate_persona_suggestions(ctx, |tx| {
        for index in 0..199 {
            let mut deleted = current.clone();
            deleted["personaId"] = json!(format!("deleted-{index}"));
            deleted["applicationId"] = json!(format!("activation-retired-{index}"));
            insert_new_suggestion_tx(tx, deleted)?;
        }
        insert_new_suggestion_tx(tx, json!({"personaId":"p1","status":"pending"}))
    })
    .unwrap();
    assert_eq!(
        list(ctx, Some("p1"), Some("approved")).unwrap()["suggestions"][0]["undoState"],
        "eligible"
    );
    assert_eq!(
        load(ctx).unwrap()["suggestions"].as_array().unwrap().len(),
        200
    );
}

#[test]
fn retention_never_evicts_the_in_flight_evaluator_to_admit_another_pending_row() {
    let fix = Fixture::new("retire-verifying");
    let ctx = &fix.context;
    let live = mutate_persona_suggestions(ctx, |tx| {
        for _ in 0..199 {
            insert_new_suggestion_tx(tx, json!({"personaId":"p1","status":"pending"}))?;
        }
        let live = insert_new_suggestion_tx(
            tx,
            json!({
                "personaId":"p1","status":"verifying","applicationRequest":"fixture"
            }),
        )?;
        insert_new_suggestion_tx(tx, json!({"personaId":"p2","status":"pending"}))?;
        Ok(live)
    })
    .unwrap();
    let id = live["id"].as_str().unwrap();
    assert_eq!(find_persona_suggestion(ctx, id).unwrap(), Some(live));
}

#[test]
fn retention_preserves_latest_active_and_weekly_charges_among_retired_proofs() {
    let fix = approved_manual("full-undo-window");
    let ctx = &fix.context;
    mutate_persona_suggestions(ctx, |tx| {
        insert_new_suggestion_tx(
            tx,
            json!({
                "personaId":"p2","mode":"auto","status":"reverted","resolvedBy":"undo",
                "applicationId":"auto-key","applicationOrigin":"auto","createdAt":now()
            }),
        )?;
        for i in 0..202 {
            insert_new_suggestion_tx(
                tx,
                json!({
                    "personaId":"p3","mode":"manual","status":"reverted","createdAt":1,
                    "applicationId":format!("retired-{i}"),"resolvedBy":"undo"
                }),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert_eq!(
        list(&reopened, Some("p1"), None).unwrap()["suggestions"][0]["undoState"],
        "eligible"
    );
    assert_eq!(
        weekly_auto_applied_count(&load(&reopened).unwrap(), "p2", now()),
        1
    );
}
