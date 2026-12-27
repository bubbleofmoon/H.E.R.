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

#[test]
fn owner_recovers_the_only_interrupted_application_without_a_new_tool_or_evaluation() {
    for accepted in [false, true] {
        let (fix, item, base) = setup("owner-standalone");
        let ctx = &fix.context;
        if accepted {
            let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER test_stop BEFORE UPDATE ON persona_suggestions
                WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
            )
            .unwrap();
            let mut gate = passed_gate(&item);
            gate.summary.narrowed = true;
            assert_eq!(
                automatic::settle(ctx, &item, &base, gate, &open_authority)
                    .unwrap_err()
                    .0,
                503
            );
            db.execute_batch("DROP TRIGGER test_stop").unwrap();
        } else {
            assert_eq!(
                automatic::settle(ctx, &item, &base, passed_gate(&item), &|| Err(fail(
                    403, "rotated"
                )))
                .unwrap_err()
                .0,
                403
            );
        }
        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        let caller = crate::console_front::AdminCaller::new(&reopened);
        let read = || {
            let (status, _, body) = crate::console_persona::route(
                caller,
                "GET",
                "/api/personas/suggestions",
                &Default::default(),
                "",
            );
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        };
        let post = |receipt: &str| {
            let body = json!({"id":"ps1","recoveryId":receipt});
            crate::console_persona::route(
                caller,
                "POST",
                "/api/personas/suggestions/recover",
                &Default::default(),
                &body.to_string(),
            )
            .0
        };
        let row = &read()["suggestions"][0];
        assert!(row.get("publication").is_none());
        assert_eq!(row["status"], "verifying");
        let receipt = row["recoveryId"]
            .as_str()
            .expect("offer explicit reconciliation");
        assert_eq!(post("stale"), 409);
        let before = persona::load(&reopened).unwrap();
        assert_eq!(post(receipt), 200);
        assert_eq!(post(receipt), 409);
        assert_eq!(persona::load(&reopened).unwrap(), before);
        let page = read();
        let after = &page["suggestions"][0];
        assert!(after.get("recoveryId").is_none());
        assert_eq!(manual_outcomes(&reopened).len(), usize::from(accepted));
        if accepted {
            assert_eq!(page["personas"][0]["weeklyUsed"], 1);
            assert_eq!(after["undoState"], "eligible");
            assert_eq!(after["applicationOrigin"], "narrowed");
            undo_from_body(&reopened, after, &open_authority).unwrap();
            assert_eq!(manual_outcomes(&reopened).len(), 2);
        } else {
            assert_eq!(after["status"], "pending");
            assert!(
                automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority).is_err()
            );
        }
    }
}

#[test]
fn automatic_reservation_preserves_a_sibling_rejection_during_evaluation() {
    let (fix, mut item, base) = setup("competing-rejection");
    let ctx = &fix.context;
    item["editFingerprint"] = json!("same-edit");
    let pending = mutate_persona_suggestions(ctx, |tx| {
        save_suggestion_tx(tx, &item)?;
        let mut sibling = item.clone();
        sibling["status"] = json!("pending");
        sibling
            .as_object_mut()
            .unwrap()
            .remove("applicationRequest");
        insert_new_suggestion_tx(tx, sibling)
    })
    .unwrap();
    let gate = passed_gate(&item);
    reject(ctx, &json!({"id":pending["id"]}), &open_authority).unwrap();
    assert!(crate::evolution_ledger::is_recently_rejected(ctx, "p1", "same-edit").unwrap());
    assert_eq!(
        automatic::settle(ctx, &item, &base, gate, &open_authority)
            .unwrap_err()
            .0,
        409
    );
    assert!(crate::evolution_ledger::is_recently_rejected(ctx, "p1", "same-edit").unwrap());
    assert_eq!(
        persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
}

#[test]
fn automatic_group_policy_change_keeps_the_verified_proposal_for_manual_review() {
    let (fix, mut item, base) = setup("group-policy");
    let ctx = &fix.context;
    item["conversation"] = json!("group:420042");
    mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &item)).unwrap();
    let result = automatic::settle(ctx, &item, &base, passed_gate(&item), &open_authority).unwrap();
    assert_eq!(result["status"], "pending");
    assert_eq!(result["queueReason"], "group-rewrite-red-line");
    assert_eq!(
        persona::load(ctx).unwrap()["personas"]["p1"]["activeVersion"],
        2
    );
    assert!(manual_outcomes(ctx).is_empty());
}

fn recover_request(ctx: &RuntimeContext, receipt: &str) -> u16 {
    crate::console_persona::route(
        crate::console_front::AdminCaller::new(ctx),
        "POST",
        "/api/personas/suggestions/recover",
        &Default::default(),
        &serde_json::json!({"id": "ps1", "recoveryId": receipt}).to_string(),
    )
    .0
}

fn browser_recovery_context(context: &mut RuntimeContext) {
    use crate::console_auth;
    let token = context.effective_console_token(&context.load_config().unwrap());
    let id = [72; 32];
    let port = 3999;
    let last = crate::parity_clock::now_ms();
    console_auth::seed_browser_session(context, port, &token, id, last).unwrap();
    let token_digest = console_auth::credential_digest(&token);
    let session = console_auth::admit_browser(
        context,
        &console_auth::canonical_origin(port),
        Some(token_digest),
        &[id],
        false,
    )
    .unwrap()
    .unwrap();
    context.console_authority = Some(console_auth::ConsoleAuthority::Browser {
        token_digest,
        grant: session.proof,
    });
}

#[test]
fn automatic_recovery_browser_contention_does_not_hold_social_gate() {
    use crate::runtime::RuntimeArea;
    use std::{cell::Cell, rc::Rc};

    let (fix, item, _) = setup("browser-wait");
    let mut ctx = fix.context.clone();
    browser_recovery_context(&mut ctx);
    let receipt = crate::evolution_store::decision_digest(&item).unwrap();

    let blocker = ctx
        .open_locked_file(RuntimeArea::Data, "locks/settings-store.lock")
        .unwrap();
    let probe = ctx.clone();
    let contended = Rc::new(Cell::new(false));
    let seen = contended.clone();
    crate::runtime::ON_SETTINGS_CONTENTION.set(Some(Box::new(move || {
        seen.set(true);
        drop(
            probe
                .open_locked_file(RuntimeArea::Data, "locks/social-v2.lock")
                .unwrap(),
        );
        drop(blocker);
    })));

    let status = recover_request(&ctx, &receipt);
    drop(crate::runtime::ON_SETTINGS_CONTENTION.take());
    assert_eq!(status, 200);
    assert!(contended.get());
}

#[derive(Clone, Copy, PartialEq)]
enum Revoke {
    Never,
    DuringEvaluation,
    AfterFailedOpen,
}

struct OpenProbe {
    calls: std::rc::Rc<std::cell::Cell<usize>>,
    previous: Option<Box<dyn FnOnce()>>,
}

impl OpenProbe {
    fn install(action: impl FnOnce() + 'static) -> Self {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let fired = calls.clone();
        let previous = manual::FAILED_OPEN.replace(Some(Box::new(move || {
            fired.set(fired.get() + 1);
            action();
        })));
        Self { calls, previous }
    }
}

impl Drop for OpenProbe {
    fn drop(&mut self) {
        manual::FAILED_OPEN.set(self.previous.take());
    }
}

// Store creation on the tool path is part of submission. Change the schema
// only after the verifying row exists and restore it before reopening.
struct UnsupportedStore(std::path::PathBuf, i64);

impl UnsupportedStore {
    fn install(root: &std::path::Path) -> Self {
        let path = root.join("data/evolution.db");
        let db = Connection::open(&path).unwrap();
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        db.pragma_update(None, "user_version", version + 1).unwrap();
        Self(path, version)
    }
}

impl Drop for UnsupportedStore {
    fn drop(&mut self) {
        let restored = Connection::open(&self.0).and_then(|db| {
            let observed = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
            db.pragma_update(None, "user_version", self.1)?;
            observed
        });
        if !matches!(restored, Ok(version) if version == self.1 + 1) {
            if std::thread::panicking() {
                eprintln!("fixture schema restoration failed");
            } else {
                panic!("fixture schema restoration failed");
            }
        }
    }
}

#[test]
fn revoked_automatic_edit_hides_store_failure() {
    automatic_handoff(Revoke::DuringEvaluation, true, "tool authority changed");
}

#[test]
fn automatic_revocation_on_failed_open_precedes_storage_error() {
    automatic_handoff(Revoke::AfterFailedOpen, true, "tool authority changed");
}

#[test]
fn automatic_handoff_checks_authority_on_both_store_outcomes() {
    automatic_handoff(Revoke::DuringEvaluation, false, "tool authority changed");
    automatic_handoff(Revoke::Never, true, "evolution store is unavailable");
    automatic_handoff(Revoke::Never, false, "checkpoint verification unavailable");
}

// Exercise both real callers at the same two points. Only the evaluator
// callback has access to the newly persisted automatic proposal.
fn during_handoff<T>(
    context: &RuntimeContext,
    revoke: Revoke,
    damaged: bool,
    withdraw: fn(&RuntimeContext),
    run: impl FnOnce() -> T,
) -> (T, Value, Option<String>) {
    let late = context.clone();
    let opening = OpenProbe::install(move || {
        if revoke == Revoke::AfterFailedOpen {
            withdraw(&late);
        }
    });
    let (send, saved) = std::sync::mpsc::sync_channel(1);
    let early = context.clone();
    let _guard = EvalHookGuard;
    crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let row = find_persona_suggestion(&early, "ps1").unwrap().unwrap();
            let receipt = automatic::recovery_id(&row).unwrap();
            if revoke == Revoke::DuringEvaluation {
                withdraw(&early);
            }
            let damage = damaged.then(|| UnsupportedStore::install(early.runtime_root()));
            assert!(send.try_send((row, receipt, damage)).is_ok());
            None
        }));
    });
    let result = run();
    let (row, receipt, damage) = saved.try_recv().unwrap();
    drop(damage);
    assert_eq!(
        opening.calls.get(),
        usize::from(damaged && revoke != Revoke::DuringEvaluation)
    );
    (result, row, receipt)
}

fn automatic_handoff(revoke: Revoke, damaged: bool, expected: &str) {
    const KEY: &str = "private:8808";
    let (fix, _, args) = automatic_fixture("handoff");
    let ctx = &fix.context;
    let token = crate::social_state::ensure_or_rotate(ctx, KEY, false).unwrap();
    let tools = crate::harness::Tools::capture(
        ctx,
        &ctx.load_config().unwrap(),
        crate::config::Mode::Mimic,
        KEY,
        &crate::social_state::generation(&token),
    )
    .unwrap();
    let before = persona::load(ctx).unwrap();
    let _busy = crate::faithfulness::occupy_checkpoint(
        crate::faithfulness::ScenarioOperation::IdleRotation,
    );
    let ((result, detail), mut row, receipt) = during_handoff(
        ctx,
        revoke,
        damaged,
        |other| {
            crate::social_state::ensure_or_rotate(other, KEY, true).unwrap();
        },
        || diagnostics::observe(|| tools.dispatch_persona_edit(args)),
    );
    assert!(
        row["status"] == "verifying" && row["applicationRequest"].is_string() && receipt.is_some()
    );
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    let current = find_persona_suggestion(&reopened, "ps1").unwrap().unwrap();
    if !damaged && revoke == Revoke::Never {
        row["status"] = json!("pending");
        row["queueReason"] = json!("interrupted-evaluation");
    } else {
        assert!(automatic::recovery_id(&current).unwrap() == receipt);
    }
    assert!(current == row);
    assert!(persona::load(&reopened).unwrap() == before && manual_outcomes(&reopened).is_empty());
    assert!(
        detail == "gate=error phase=baseline stage=IdleRotation",
        "{detail}"
    );
    let message = &result["content"][0]["text"];
    assert!(
        result["isError"] == true && message == expected,
        "automatic handoff refusal mismatch, storage_error={}",
        message == "evolution store is unavailable"
    );
}

#[test]
fn competing_owner_decision_with_unavailable_checkpoint() {
    let (fix, item) = pending_manual("owner-won", false);
    let before = persona::load(&fix.context).unwrap();
    let _busy = crate::faithfulness::occupy_checkpoint(
        crate::faithfulness::ScenarioOperation::IdleRotation,
    );
    let ((result, owner), detail) = diagnostics::observe(|| {
        pause_evaluation_for(&fix.context, &item, &open_authority, || {
            reject(
                &fix.context,
                &json!({"id":item["id"],"reason":"owner decided"}),
                &open_authority,
            )
        })
    });
    assert!(owner.is_ok());
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    let row = find_persona_suggestion(&reopened, "ps1").unwrap().unwrap();
    assert!(row["status"] == "rejected" && row["resolvedBy"] == "owner");
    assert!(persona::load(&reopened).unwrap() == before && manual_outcomes(&reopened).len() == 1);
    let code = result.err().map_or(200, |e| e.0);
    assert!(
        code == 409 && detail == "gate=error phase=baseline stage=IdleRotation",
        "owner won but response={code} {detail}"
    );
}

#[test]
fn browser_logout_with_unavailable_checkpoint() {
    browser_error_precedence(Revoke::DuringEvaluation, false, 401);
}

#[test]
fn revoked_browser_and_unreadable_store_with_unavailable_checkpoint() {
    browser_error_precedence(Revoke::DuringEvaluation, true, 401);
}

#[test]
fn authorized_browser_and_unreadable_store_with_unavailable_checkpoint() {
    browser_error_precedence(Revoke::Never, true, 503);
}

#[test]
fn browser_revocation_on_failed_open_precedes_storage_error() {
    browser_error_precedence(Revoke::AfterFailedOpen, true, 401);
}

fn approve_browser(browser: &RuntimeContext, item: &Value) -> (u16, String) {
    diagnostics::observe(|| {
        crate::console_persona::route(
            crate::console_front::AdminCaller::new(browser),
            "POST",
            "/api/personas/suggestions/approve",
            &Default::default(),
            &item.to_string(),
        )
        .0
    })
}

fn browser_error_precedence(revoke: Revoke, damaged: bool, expected: u16) {
    let (fix, item) = pending_manual("owner-logout", false);
    let mut browser = fix.context.clone();
    browser_recovery_context(&mut browser);
    let before = persona::load(&fix.context).unwrap();
    let _busy = crate::faithfulness::occupy_checkpoint(
        crate::faithfulness::ScenarioOperation::BudgetCompaction,
    );
    let ((code, detail), row, receipt) = during_handoff(
        &browser,
        revoke,
        damaged,
        |ctx| {
            assert!(
                crate::console_auth::auth_logout(ctx, ctx.console_authority.as_ref())
                    .unwrap()
                    .is_some()
            );
        },
        || approve_browser(&browser, &item),
    );
    assert!(row == item && receipt.is_none());
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert!(find_persona_suggestion(&reopened, "ps1").unwrap().as_ref() == Some(&item));
    assert!(persona::load(&reopened).unwrap() == before && manual_outcomes(&reopened).is_empty());
    assert!(
        code == expected && detail == "gate=error phase=baseline stage=BudgetCompaction",
        "expected={expected} response={code} {detail}"
    );
}

#[derive(Clone, Copy, PartialEq)]
enum Winner {
    Publishing,
    Reselected,
    NewVersion,
}

#[test]
fn unavailable_approval_leaves_a_competing_publication_untouched() {
    conflicting_approval(Winner::Publishing);
}

#[test]
fn unavailable_approval_skips_recovery_even_after_base_reselection() {
    conflicting_approval(Winner::Reselected);
}

#[test]
fn unavailable_approval_detects_a_new_active_version_alone() {
    conflicting_approval(Winner::NewVersion);
}

fn conflicting_approval(winner: Winner) {
    let (fix, item) = pending_manual("conflicting-approval", false);
    let mut browser = fix.context.clone();
    browser_recovery_context(&mut browser);
    let base = persona::active_version_record(&persona::load(&fix.context).unwrap(), "p1").unwrap();
    let path = fix.root.clone();
    let original = item.clone();
    let (send, saved) = std::sync::mpsc::sync_channel(1);

    struct Steps(Option<Box<dyn FnMut(&'static str) -> std::io::Result<()>>>);
    impl Drop for Steps {
        fn drop(&mut self) {
            crate::guarded_file::STEP_HOOK.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _steps = Steps(crate::guarded_file::STEP_HOOK.with(|slot| slot.take()));
    let synced = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = synced.clone();
    let _guard = EvalHookGuard;
    crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            // Finish the competing writer before observing the original request.
            let state = std::thread::spawn(move || {
                let ctx = RuntimeContext::from_root(&path).unwrap();
                if winner == Winner::NewVersion {
                    persona::update(
                        &ctx,
                        &json!({"id":"p1","notes":"competing draft"}),
                        &open_authority,
                    )
                    .unwrap();
                    persona::approve(&ctx, &json!({"id":"p1","version":2}), &open_authority)
                        .unwrap();
                } else {
                    interrupt_final_commit(&ctx, &original);
                    if winner == Winner::Reselected {
                        persona::approve(&ctx, &json!({"id":"p1","version":1}), &open_authority)
                            .unwrap();
                    }
                }
                let doc = persona::load(&ctx).unwrap();
                let current = find_persona_suggestion(&ctx, "ps1").unwrap().unwrap();
                assert_eq!(
                    persona::active_version_record(&doc, "p1").as_ref() == Some(&base),
                    winner == Winner::Reselected
                );
                if winner == Winner::NewVersion {
                    assert!(current == original);
                } else {
                    assert!(
                        current["status"] == "publishing"
                            && doc["lastManualApproval"].is_string()
                            && doc["lastManualApproval"] == current["publication"]["token"]
                    );
                }
                (doc, current)
            })
            .join()
            .unwrap();
            send.try_send(state)
                .unwrap_or_else(|_| panic!("lost competing state"));
            crate::guarded_file::STEP_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |step| {
                    if step == "dir/sync" {
                        seen.set(true);
                    }
                    Ok(())
                }));
            });
            None
        }));
    });
    let _busy = crate::faithfulness::occupy_checkpoint(
        crate::faithfulness::ScenarioOperation::IdleRotation,
    );
    let (code, detail) = approve_browser(&browser, &item);
    let (doc, current) = saved.try_recv().unwrap();
    assert!(
        code == 409 && detail == "gate=error phase=baseline stage=IdleRotation",
        "status={code} {detail}"
    );
    assert!(!synced.get(), "losing approval attempted a directory sync");
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert!(persona::load(&reopened).unwrap() == doc);
    assert!(find_persona_suggestion(&reopened, "ps1").unwrap().as_ref() == Some(&current));
    assert!(manual_outcomes(&reopened).is_empty());
}

#[test]
fn automatic_recovery_logout_rejects_stale_browser_session_without_modifying_suggestion() {
    let (fix, item, _) = setup("browser-logout");
    let mut ctx = fix.context.clone();

    browser_recovery_context(&mut ctx);
    let receipt = crate::evolution_store::decision_digest(&item).unwrap();
    let original = find_persona_suggestion(&fix.context, "ps1")
        .unwrap()
        .unwrap();

    crate::console_auth::auth_logout(&fix.context, ctx.console_authority.as_ref()).unwrap();

    assert_eq!(recover_request(&ctx, &receipt), 401);
    assert_eq!(
        find_persona_suggestion(&fix.context, "ps1")
            .unwrap()
            .unwrap(),
        original
    );
}

#[test]
fn failed_evaluator_cannot_append_a_candidate_after_owner_recovery() {
    let (fix, id, _) = automatic_fixture("fail-stopped");
    let ctx = &fix.context;
    update_auto_rules(
        ctx,
        &json!({
            "id":id, "editMode":"auto", "autoRules":{
                "parts":["compact"], "perWeek":5, "monthlyDriftPause":false, "notify":false
            }
        }),
        &open_authority,
    )
    .unwrap();
    let before = persona::load(ctx).unwrap();
    let path = fix.root.clone();
    let _guard = EvalHookGuard;
    crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let other = RuntimeContext::from_root(&path).unwrap();
            let row = find_persona_suggestion(&other, "ps1").unwrap().unwrap();
            assert_eq!(row["status"], "verifying");
            let receipt = crate::evolution_store::decision_digest(&row).unwrap();
            assert_eq!(recover_request(&other, &receipt), 200);
            let mut gate = failed_gate(&row);
            gate.final_patch = row["patch"].clone();
            Some(gate)
        }));
    });
    let result = submit_from_tool(
        ctx,
        &ctx.load_config().unwrap(),
        "private:8808",
        &json!({
            "part":"compact", "proposedText":"我是另一个客服账号。", "reason":"漂移测试",
            "evidenceMessageIds":["m-priv-1"]
        }),
    );
    let other = RuntimeContext::from_root(&fix.root).unwrap();
    assert_eq!(
        find_persona_suggestion(&other, "ps1").unwrap().unwrap()["status"],
        "pending"
    );
    assert!(result.is_err(), "{result:?}");
    assert!(
        persona::load(&other).unwrap() == before,
        "late failure wrote the library"
    );
    assert!(manual_outcomes(&other).is_empty());
}

#[test]
fn full_tool_keeps_uncertain_automatic_publication_error_until_recovery() {
    let (fix, _, args) = automatic_fixture("uncertain-tool");
    let ctx = &fix.context;
    let root = fix.root.clone();
    let _guard = EvalHookGuard;
    crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let other = RuntimeContext::from_root(&root).unwrap();
            let row = find_persona_suggestion(&other, "ps1").unwrap().unwrap();
            let base =
                persona::active_version_record(&persona::load(&other).unwrap(), "p1").unwrap();
            let db = Connection::open(root.join("data/evolution.db")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER test_stop BEFORE UPDATE ON persona_suggestions
                WHEN NEW.status='applied' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
            )
            .unwrap();
            let mut gate = passed_gate(&row);
            gate.final_patch = row["patch"].clone();
            gate.final_candidate = overlay_candidate(&base, &gate.final_patch);
            Some(gate)
        }));
    });
    let result = submit_from_tool_with_route(
        ctx,
        &ctx.load_config().unwrap(),
        "private:8808",
        &args,
        None,
        Some("synthetic-call"),
        &open_authority,
    );
    assert_eq!(
        find_persona_suggestion(ctx, "ps1").unwrap().unwrap()["status"],
        "publishing"
    );
    assert_eq!(result.unwrap_err(), manual::retry().1);
    let before = persona::load(ctx).unwrap();
    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch("DROP TRIGGER test_stop").unwrap();
    assert_eq!(replay(&fix)["status"], "applied");
    assert_eq!(persona::load(ctx).unwrap(), before);
    assert_eq!(manual_outcomes(ctx).len(), 1);
}

#[test]
fn recovery_revocation_hides_missing_and_stale_rows() {
    let (fix, item, _) = setup("recover-revoked");
    for id in ["ps1", "absent"] {
        let admitted = std::cell::Cell::new(false);
        let authority = || {
            if admitted.replace(true) {
                Err(fail(401, "logged out"))
            } else {
                Ok(None)
            }
        };
        let result = recover_automatic(
            &fix.context,
            &json!({"id":id,"recoveryId":"stale"}),
            &authority,
        );
        assert_eq!(result.unwrap_err().0, 401);
        assert_eq!(
            find_persona_suggestion(&fix.context, "ps1")
                .unwrap()
                .unwrap(),
            item
        );
    }
}

fn failed_gate(item: &Value) -> crate::regression_gate::GateOutcome {
    let mut gate = passed_gate(item);
    gate.passed = false;
    gate.summary.passed = false;
    gate.summary.rejection_reason = Some("synthetic regression".to_owned());
    gate
}

#[test]
fn failed_evaluator_preserves_a_tightened_group_policy() {
    let (fix, mut item, base) = setup("failed-group");
    let ctx = &fix.context;
    item["conversation"] = json!("group:420042");
    mutate_persona_suggestions(ctx, |tx| save_suggestion_tx(tx, &item)).unwrap();
    let before = persona::load(ctx).unwrap();
    let result = automatic::settle(ctx, &item, &base, failed_gate(&item), &open_authority).unwrap();
    assert_eq!(result["queueReason"], "group-rewrite-red-line");
    assert_eq!(persona::load(ctx).unwrap(), before);
    assert!(manual_outcomes(ctx).is_empty());
}

#[test]
fn failed_evaluator_recovers_one_inactive_candidate_without_charging_a_weekly_slot() {
    let (fix, item, base) = setup("failed-commit");
    let ctx = &fix.context;
    let db = Connection::open(fix.root.join("data/evolution.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER test_stop BEFORE UPDATE ON persona_suggestions
        WHEN NEW.status='reverted' BEGIN SELECT RAISE(ABORT,'test stop'); END;",
    )
    .unwrap();
    let result = automatic::settle(ctx, &item, &base, failed_gate(&item), &open_authority);
    assert_eq!(result.unwrap_err(), manual::retry());
    let before = persona::load(ctx).unwrap();
    assert_eq!(before["personas"]["p1"]["activeVersion"], 2);
    let versions = before["personas"]["p1"]["versions"].as_array().unwrap();
    let latest = versions.last().unwrap();
    assert_eq!(latest["version"], 3);
    assert_eq!(latest["approved"], false);
    assert_eq!(latest["faithfulnessFailed"], true);
    assert!(manual_outcomes(ctx).is_empty());
    db.execute_batch("DROP TRIGGER test_stop").unwrap();
    let other = RuntimeContext::from_root(&fix.root).unwrap();
    let listed = list(&other, None, None).unwrap();
    let receipt = listed["suggestions"][0]["recoveryId"].as_str().unwrap();
    let response = recover_automatic(
        &other,
        &json!({"id":"ps1","recoveryId":receipt}),
        &open_authority,
    )
    .unwrap();
    assert_eq!(response["status"], "reverted");
    assert_eq!(
        list(&other, None, None).unwrap()["personas"][0]["weeklyUsed"],
        0
    );
    assert_eq!(replay(&fix)["ok"], false);
    assert_eq!(persona::load(&other).unwrap(), before);
    let outcomes = manual_outcomes(&other);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        outcomes[0].status,
        crate::evolution_ledger::LedgerStatus::Reverted
    );
}
