//! Fresh stores with a deterministic evaluation and no transport.
use super::*;
use crate::persona::{self, open_authority};

fn setup(label: &str) -> (Fixture, Value, Value) {
    let (fix, mut item) = pending_manual(label, false);
    let ctx = &fix.context;
    persona::assign(ctx, &json!({"default":"p1"}), &open_authority).unwrap();
    update_auto_rules(
        ctx,
        &json!({
            "id":"p1", "editMode":"auto", "autoRules":{
                "parts":["notes"],"perWeek":1,"monthlyDriftPause":false,"notify":false
            }
        }),
        &open_authority,
    )
    .unwrap();
    let mut doc = persona::load(ctx).unwrap();
    let base = persona::active_version_record(&doc, "p1").unwrap();
    assert_eq!(base["version"], 2);
    doc["lastManualApproval"] = json!("fixture-prior");
    std::fs::write(fix.root.join("data/personas.json"), doc.to_string()).unwrap();
    item["status"] = json!("verifying");
    item["mode"] = json!("auto");
    item["baseVersion"] = json!(2);
    item["evaluationSelection"] = doc["personas"]["p1"]["selectionId"].clone();
    item["conversation"] = json!("private:8808");
    item["createdAt"] = json!(now());
    item["modelRoute"] = json!("fixture");
    item["modelId"] = json!("fixture");
    item["applicationRequest"] = json!("synthetic-call");
    mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &item)).unwrap();
    (fix, item, base)
}
fn replay(fix: &Fixture) -> Value {
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    // No proposal input or evaluator is needed to recover a lost tool reply.
    submit_from_tool_with_route(
        &reopened,
        &reopened.load_config().unwrap(),
        "private:8808",
        &Value::Null,
        None,
        Some("synthetic-call"),
        &open_authority,
    )
    .unwrap()
}

fn state(context: &RuntimeContext) -> Value {
    find_persona_suggestion(context, "ps1").unwrap().unwrap()
}

#[test]
fn original_and_narrowed_results_have_only_one_charge_and_one_verified_undo() {
    for narrowed in [false, true] {
        let (fix, item, base) = setup("automatic-origin");
        let ctx = &fix.context;
        let mut gate = passed_gate(&item);
        gate.summary.narrowed = narrowed;
        let settled = automatic::settle(ctx, &item, &base, gate, &open_authority).unwrap();
        assert_eq!(settled["status"], "applied");
        assert_eq!(
            settled["applicationOrigin"],
            if narrowed { "narrowed" } else { "auto" }
        );
        assert_eq!(settled["appliedVersion"], 3);
        let target = undo_target(ctx, "ps1");
        assert_eq!(
            replay(&fix)["undoCommand"],
            format!("/persona undo {target}")
        );
        assert_eq!(replay(&fix)["version"], 3);
        assert_eq!(manual_outcomes(ctx).len(), 1);
        undo(ctx, &target, &open_authority).unwrap();
        assert!(replay(&fix).get("undoCommand").is_none());
        assert_eq!(
            weekly_auto_applied_count(&load(ctx).unwrap(), "p1", now()),
            1
        );
        assert_eq!(manual_outcomes(ctx).len(), 2);
    }
}

#[test]
fn delayed_notice_rechecks_original_and_narrowed_application_before_transport() {
    for narrowed in [false, true] {
        let (fix, item, base) = setup("delayed-notice");
        let ctx = &fix.context;
        let mut gate = passed_gate(&item);
        gate.summary.narrowed = narrowed;
        let settled = automatic::settle(ctx, &item, &base, gate, &open_authority).unwrap();
        let token = settled["applicationId"].as_str().unwrap();
        let deliver = |token: &str| {
            let mut attempted = false;
            let delivered =
                crate::admin_alert::attempt_persona_notice(ctx, 8808, "ps1", token, |_| {
                    attempted = true;
                    Err("fixture transport unavailable".into())
                });
            assert!(!delivered);
            attempted
        };
        assert!(deliver(token));
        assert!(!deliver("prior-application"));
        assert_eq!(replay(&fix)["version"], 3);
        assert_eq!(manual_outcomes(ctx).len(), 1);
        undo(ctx, &undo_target(ctx, "ps1"), &open_authority).unwrap();
        assert!(!deliver(token));
        assert!(replay(&fix).get("undoCommand").is_none());
        assert_eq!(manual_outcomes(ctx).len(), 2);
    }
}

#[test]
fn original_and_narrowed_restore_a_durable_publication_after_final_commit_failure() {
    for narrowed in [false, true] {
        let (fix, item, base) = setup("automatic-crash");
        let ctx = &fix.context;
        super::undo_recovery::add_archive_inputs(&fix);
        let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER test_stop BEFORE UPDATE ON persona_suggestions
            WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
        )
        .unwrap();
        let mut gate = passed_gate(&item);
        gate.summary.narrowed = narrowed;
        assert_eq!(
            automatic::settle(ctx, &item, &base, gate, &open_authority)
                .unwrap_err()
                .0,
            503
        );
        assert_eq!(state(ctx)["status"], "publishing");
        assert_eq!(
            persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
            3
        );
        assert!(manual_outcomes(ctx).is_empty());
        db.execute_batch("DROP TRIGGER test_stop").unwrap();
        drop(db);
        let archive = crate::backup::create(ctx, &|| Ok(())).unwrap();
        persona::approve(ctx, &json!({"id":"p1", "version":2}), &open_authority).unwrap();
        assert_eq!(replay(&fix)["undoAvailable"], false);
        assert!(replay(&fix).get("undoCommand").is_none());
        assert_eq!(manual_outcomes(ctx).len(), 1);
        assert_eq!(state(ctx)["status"], "applied");
        assert!(undo(ctx, &undo_target(ctx, "ps1"), &open_authority).is_err());
        let chosen = persona::load(ctx).unwrap();
        assert_eq!(chosen["personas"]["p1"]["activeVersion"], 2);
        crate::restore::rollback_restore_fixture(ctx, &archive);
        assert_eq!(persona::load(ctx).unwrap(), chosen);
        crate::restore::restore_fixture(ctx, &archive);
        assert_eq!(state(ctx)["status"], "publishing");
        assert_eq!(replay(&fix)["undoAvailable"], true);
        assert_eq!(manual_outcomes(ctx).len(), 1);
    }
}

#[test]
fn interruption_before_replace_queues_review_and_after_replace_recovers_once() {
    for (step, after) in [
        ("temp/sync", false),
        ("leaf/replace", false),
        ("dir/sync", true),
    ] {
        let (fix, item, base) = setup("automatic-interrupted");
        let ctx = &fix.context;
        crate::guarded_file::STEP_HOOK.with(|slot| {
            let mut writing = false;
            *slot.borrow_mut() = Some(Box::new(move |current| {
                writing |= current == "temp/sync";
                if writing && current == step {
                    Err(std::io::Error::other("fixture"))
                } else {
                    Ok(())
                }
            }));
        });
        let result = automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority);
        crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(result.unwrap_err().0, 503);
        let reserved = state(ctx);
        assert_eq!(reserved["status"], "publishing");
        let path = fix.root.join("data/personas.json");
        let actual = persona::load(ctx).unwrap();
        let mut stripped = actual.clone();
        stripped["lastManualApproval"] = Value::Null;
        std::fs::write(&path, stripped.to_string()).unwrap();
        assert_eq!(
            manual::recover_previous(ctx, &open_authority)
                .unwrap_err()
                .0,
            503
        );
        assert_eq!(state(ctx), reserved);
        std::fs::write(&path, actual.to_string()).unwrap();
        let response = replay(&fix);
        assert_eq!(
            response["status"],
            if after { "applied" } else { "pending" }
        );
        assert_eq!(replay(&fix), response);
        assert_eq!(persona::load(ctx).unwrap(), actual);
        assert_eq!(manual_outcomes(ctx).len(), usize::from(after));
    }
}

#[test]
fn changed_proposal_assignment_authority_or_limits_cannot_activate() {
    for change in [
        "proposal",
        "base",
        "assignment",
        "revoked",
        "paused",
        "weekly",
    ] {
        let (fix, item, base) = setup(&format!("auto-{change}"));
        let ctx = &fix.context;
        match change {
            "proposal" => {
                let mut other = item.clone();
                other["reason"] = json!("a different edit");
                mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &other)).unwrap();
            }
            "base" => {
                persona::update(
                    ctx,
                    &json!({"id":"p1","notes":"owner edit"}),
                    &open_authority,
                )
                .unwrap();
            }
            "assignment" => {
                persona::assign(ctx, &json!({"default":null}), &open_authority).unwrap();
            }
            "paused" => mutate_persona_suggestions(ctx, |tx| {
                set_persona_auto_paused_tx(tx, "p1", &json!({"paused":true}))
            })
            .unwrap(),
            "weekly" => {
                mutate_persona_suggestions(ctx, |tx| {
                    insert_new_suggestion_tx(
                        tx,
                        json!({
                            "personaId":"p1","status":"applied","mode":"auto","createdAt":now()
                        }),
                    )
                })
                .unwrap();
            }
            _ => {}
        }
        let permission = || {
            if change == "revoked" {
                Err(fail(403, "revoked"))
            } else {
                Ok(None)
            }
        };
        let before = persona::load(ctx).unwrap();
        let result = automatic::settle(ctx, &item, &base, passed_gate(&item), &permission);
        if matches!(change, "paused" | "weekly") {
            assert_eq!(result.unwrap()["status"], "pending");
        } else {
            assert_eq!(
                result.unwrap_err().0,
                if change == "revoked" { 403 } else { 409 }
            );
        }
        assert_eq!(persona::load(ctx).unwrap(), before);
        assert!(manual_outcomes(ctx).is_empty());
    }
}

#[test]
fn interrupted_evaluation_reopens_as_manual_without_another_activation() {
    let (fix, item, base) = setup("pre-reservation-failure");
    let ctx = &fix.context;
    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER stop BEFORE UPDATE ON persona_suggestions
          WHEN NEW.status='publishing' BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
    )
    .unwrap();
    let result = automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority);
    assert_eq!(result.unwrap_err().0, 503);
    db.execute_batch("DROP TRIGGER stop").unwrap();
    assert_eq!(replay(&fix)["status"], "pending");
    assert!(automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority).is_err());
    assert_eq!(replay(&fix)["status"], "pending");
    assert_eq!(state(ctx)["queueReason"], "interrupted-evaluation");
    assert_eq!(
        persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    assert!(manual_outcomes(ctx).is_empty());
}

#[test]
fn explicit_reselection_ends_the_original_evaluation_even_at_the_same_version() {
    let (fix, item, base) = setup("owner-selected-again");
    let ctx = &fix.context;
    persona::approve(ctx, &json!({"id":"p1","version":2}), &open_authority).unwrap();
    let outcome = automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority);
    assert_eq!(outcome.unwrap_err().0, 409);
    assert_eq!(
        persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    assert_eq!(replay(&fix)["status"], "pending");
}
