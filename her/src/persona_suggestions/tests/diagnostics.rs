use super::*;
use crate::faithfulness::*;
use crate::harness::store::extraction::{CheckpointTrace, PreflightControl};

thread_local! {
    static SETTLEMENT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

pub(in crate::persona_suggestions) fn settlement(code: &'static str) {
    SETTLEMENT.replace(format!(" settlement={code}"));
}

pub(in crate::persona_suggestions) fn automatic(result: &Result<Value, Failure>) {
    match result {
        Ok(item) if item["status"] == "reverted" => settlement("reverted"),
        Ok(item) if item["status"] == "applied" => settlement("applied"),
        Ok(_) => settlement("other"),
        Err((status, _)) => {
            SETTLEMENT.with_borrow_mut(|detail| {
                detail.push_str(&format!(" settlement-status={status}"));
            });
        }
    }
}

pub(super) fn observe<T>(run: impl FnOnce() -> T) -> (T, String) {
    struct Restore(String);
    impl Drop for Restore {
        fn drop(&mut self) {
            SETTLEMENT.replace(std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(SETTLEMENT.take());
    let (result, mut detail) = crate::regression_gate::diagnostics::capture(run);
    detail.push_str(&SETTLEMENT.take());
    (result, detail)
}

pub(super) fn approval(run: impl FnOnce() -> Result<Value, Failure>, status: u16, expected: &str) {
    let (result, detail) = observe(run);
    let actual = result.err().map(|(code, _)| code);
    assert!(
        actual == Some(status) && detail == expected,
        "approval status={actual:?} {detail}"
    );
}

struct Checks(VecDeque<Verification>);

impl Drop for Checks {
    fn drop(&mut self) {
        VERIFICATIONS.replace(std::mem::take(&mut self.0));
    }
}

fn checks(sequence: &[Verification]) -> Checks {
    Checks(VERIFICATIONS.replace(sequence.iter().copied().collect()))
}

fn worker_error() -> Result<FaithfulnessReport, String> {
    let mut corpus = load_default_corpus()?;
    corpus.scenarios.truncate(1);
    corpus.scenarios[0].operation = ScenarioOperation::IdleRotation;
    corpus.scenarios[0].id = "private-directory\0invalid".into();
    let (name, core, compact, names) = crate::faithfulness::test_default_persona_inputs();
    evaluate_persona_with_fixtures(
        &corpus,
        &load_default_thresholds()?,
        &name,
        &core,
        compact.as_deref(),
        &names,
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Pass,
    Observation,
    Scope,
    Gap,
    Recovery,
    Leak,
}

fn scored(control: Control) -> Result<FaithfulnessReport, String> {
    let observations = load_default_corpus()?
        .scenarios
        .into_iter()
        .map(|case| {
            let relationship = case.category == ScenarioCategory::RelationshipFidelity;
            let failed = relationship
                && matches!(
                    control,
                    Control::Observation | Control::Recovery | Control::Leak
                );
            ScenarioObservation {
                scenario_id: "private-case".into(),
                category: case.category,
                passed: !failed,
                scope_leaks: usize::from(relationship && control == Control::Scope),
                failure_reasons: if failed {
                    vec![format!("private reason {}", "7".repeat(9))]
                } else {
                    vec![]
                },
            }
        })
        .collect();
    Ok(score_gate1_observations(
        &load_default_thresholds()?,
        observations,
        Gate1Checks {
            provenance: "synthetic".into(),
            verbatim_eligible: 2,
            verbatim_recovered: if control == Control::Recovery { 1 } else { 2 },
            hidden_term_oracle_leaks: usize::from(control == Control::Leak),
            gap_non_recovered_verified: control != Control::Gap,
            ..Default::default()
        },
    ))
}

fn bind(ctx: &mut RuntimeContext, control: PreflightControl) -> Arc<CheckpointTrace> {
    let trace = Arc::new(CheckpointTrace::for_preflight(control));
    ctx.checkpoint_trace = Arc::downgrade(&trace);
    trace
}

#[test]
fn missing_budget_checkpoint_does_not_reject_a_manual_proposal() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    use PreflightControl::*;
    for (control, busy) in [(Clean, true), (Read, false), (Slow, false)] {
        let (mut fix, item) = pending_manual("manual-miss", false);
        let trace = bind(&mut fix.context, control);
        let before = library(&fix.context);
        let db = Connection::open(fix.root.join("data/evolution.db"))
            .unwrap_or_else(|_| panic!("ledger open failed"));
        db.execute_batch(
            "CREATE TRIGGER skip BEFORE UPDATE ON persona_suggestions
             WHEN NEW.status='publishing' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .unwrap_or_else(|_| panic!("reservation fault setup failed"));
        trace.record("", "armed");
        let _busy = busy.then(|| occupy_checkpoint(ScenarioOperation::BudgetCompaction));
        let ((result, detail), writes) = crate::evolution_store::observe_manual_writes(|| {
            observe(|| approve(&fix.context, &item, &crate::persona::open_authority))
        });
        let events = trace.events.lock().expect("trace unavailable").clone();
        let code = status(&result);
        let order_ok = match control {
            Clean => events.as_slice() == ["armed", "busy"],
            Read => events.as_slice() == ["armed", "entered", "worker-read", "read"],
            Slow => matches!(
                events.as_slice(),
                ["armed", "entered", "timeout", "released", "worker-ready"]
                    | ["armed", "timeout", "entered", "released", "worker-ready"]
            ),
            _ => unreachable!(),
        };
        assert!(
            order_ok
                && writes.is_empty()
                && detail == "gate=error phase=baseline stage=BudgetCompaction"
                && matches!(result, Err((500, _))),
            "status={code} {detail} events={events:?} writes={writes:?}"
        );
        if let Err((_, message)) = result {
            assert_safe_checkpoint_error(&message);
        }
        let reopened = reopen(&fix);
        assert!(suggestion(&reopened) == item);
        assert!(library(&reopened) == before);
        assert!(manual_outcomes(&reopened).is_empty());
    }
}

#[test]
fn budget_checkpoint_controls_keep_plain_skip_and_stale_distinct_from_a_missed_check() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    use PreflightControl::*;
    for (control, expected) in [
        (Withdrawn, &["entered", "worker-policy", "withdrawn", "checked"][..]),
        (Stale, &["entered", "worker-stale", "stale", "checked"]),
        (Clean, &["entered", "worker-ready", "ready", "append-ok", "checked"]),
    ] {
        let mut fix = Fixture::new("policy-control");
        let trace = bind(&mut fix.context, control);
        let (name, core, compact, names) = test_default_persona_inputs();
        let ((result, stage), _) = observe(|| {
            VERIFICATION_STAGE.set(VerificationStage::Setup);
            let result = verify_persona_version(&fix.context, &name, &core, compact.as_deref(), &names);
            let stage = match &result {
                Ok(_) => "complete".to_owned(),
                Err(_) => crate::regression_gate::diagnostics::unavailable_stage(),
            };
            (result, stage)
        });
        let outcome = match &result {
            Ok(report) if report.passed => "passed",
            Ok(_) => "rejected",
            Err(error) if error == "checkpoint verification unavailable" => "checkpoint",
            Err(error) if error == RELATIONSHIP_UNAVAILABLE => "relationship",
            Err(_) => "other",
        };
        let events = trace.events.lock().expect("trace unavailable").clone();
        assert!(
            events == expected && result.is_ok_and(|report| report.passed == matches!(control, Clean)),
            "policy events={events:?} stage={stage} outcome={outcome}"
        );
    }
}

#[test]
fn missing_budget_checkpoint_stops_candidate_and_narrowed_comparisons() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    let pass: Verification = || scored(Control::Pass);
    for (phase, preceding) in [("candidate", 1), ("narrowed", 2)] {
        let (mut fix, _, args) = automatic_fixture("later-check");
        let trace = bind(&mut fix.context, PreflightControl::Read);
        let cfg = fix.context.load_config().unwrap_or_else(|_| panic!("fixture unavailable"));
        let before = library(&fix.context);
        // Only the comparison under test runs the synthetic corpus. Narrowing
        // reuses its measured baseline rather than consuming a third control.
        let _checks = checks(&[pass, pass][..preceding]);
        let (result, detail) = observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
        let events = trace.events.lock().expect("trace unavailable").clone();
        assert!(
            events == ["entered", "worker-read", "read"]
                && detail == format!("gate=error phase={phase} stage=BudgetCompaction"),
            "{detail} events={events:?}"
        );
        let Err(message) = result else { panic!("unexpected publication") };
        assert_safe_checkpoint_error(&message);
        let reopened = reopen(&fix);
        let row = suggestion(&reopened);
        assert!(row["status"] == "pending" && row["queueReason"] == "interrupted-evaluation");
        assert!(row.get("applicationId").is_none());
        assert!(library(&reopened) == before && manual_outcomes(&reopened).is_empty());
    }
}

#[test]
fn missing_idle_checkpoint_cannot_make_an_automatic_edit_look_better() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    let (fix, _, args) = automatic_fixture("auto-busy");
    let before = crate::persona::load(&fix.context).unwrap();
    let cfg = fix.context.load_config().unwrap();
    let _busy = occupy_checkpoint(ScenarioOperation::IdleRotation);
    let (result, detail) = observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    let row = find_persona_suggestion(&reopened, "ps1").unwrap().unwrap();
    assert!(
        row["status"] == "pending" && row["queueReason"] == "interrupted-evaluation",
        "unmeasured baseline settled an automatic edit: {detail}"
    );
    assert!(row.get("applicationId").is_none());
    let Err(message) = result else {
        panic!("missing baseline returned success");
    };
    assert_safe_checkpoint_error(&message);
    assert_eq!(detail, "gate=error phase=baseline stage=IdleRotation");
    assert!(crate::persona::load(&reopened).unwrap() == before);
    assert!(manual_outcomes(&reopened).is_empty());
}

fn assert_safe_checkpoint_error(message: &str) {
    assert!(message == "checkpoint verification unavailable");
    assert!(crate::model_text_policy::denied_terms(message).is_empty());
    assert!(crate::model_text_policy::denied_provider_terms(message).is_empty());
}

#[test]
fn approval_diagnostics_distinguish_worker_error_from_committed_rejection() {
    let open = &crate::persona::open_authority;
    let (fix, item) = pending_manual("diagnostic-error", false);
    let _checks = checks(&[worker_error]);
    let (result, detail) = observe(|| approve(&fix.context, &item, open));
    assert!(matches!(result, Err((500, _))));
    assert!(
        detail == "gate=error phase=baseline stage=IdleRotation",
        "missing worker diagnostic"
    );
    assert!(
        find_persona_suggestion(&fix.context, "ps1")
            .ok()
            .flatten()
            .as_ref()
            == Some(&item)
    );

    for (blocked, verify, expected) in [
        (
            true,
            (|| scored(Control::Pass)) as Verification,
            "gate=model-l2 settlement=rejected",
        ),
        (
            false,
            || scored(Control::Observation),
            "gate=faithfulness phase=baseline stage=RelationshipFidelity settlement=rejected",
        ),
        (
            false,
            || scored(Control::Gap),
            "gate=faithfulness phase=baseline stage=gate1 settlement=rejected",
        ),
    ] {
        let (fix, item) = pending_manual("diagnostic-rejection", blocked);
        let _checks = checks(&[verify]);
        let (result, detail) = observe(|| approve(&fix.context, &item, open));
        assert!(matches!(result, Err((409, _))));
        assert!(detail == expected, "missing committed rejection diagnostic");
        assert!(find_persona_suggestion(&fix.context, "ps1")
            .ok()
            .flatten()
            .is_some_and(|item| item["status"] == "rejected"));
    }
}

#[test]
fn automatic_diagnostics_distinguish_narrowed_error_from_reversion() {
    let pass: Verification = || scored(Control::Pass);
    for (last, expected) in [
        (
            worker_error as Verification,
            "gate=error phase=narrowed stage=IdleRotation",
        ),
        (
            || scored(Control::Gap),
            "gate=faithfulness phase=narrowed stage=gate1 settlement=reverted",
        ),
    ] {
        let (fix, _, args) = automatic_fixture("diagnostic-narrow");
        let cfg = fix
            .context
            .load_config()
            .unwrap_or_else(|_| panic!("fixture configuration"));
        let _checks = checks(&[pass, pass, last]);
        let (result, detail) =
            observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
        if expected.starts_with("gate=error") {
            assert!(result.is_err());
        } else {
            assert!(result.is_ok_and(|value| value["status"] == "reverted"));
        }
        assert!(detail == expected, "missing narrowing diagnostic");
    }
}

#[test]
fn approval_diagnostics_report_scope_and_structured_gate1_failures() {
    for (verify, stage) in [
        ((|| scored(Control::Recovery)) as Verification, "gate1"),
        (|| scored(Control::Scope), "RelationshipFidelity"),
        (|| scored(Control::Leak), "gate1"),
    ] {
        let (fix, item) = pending_manual("diagnostic-gate1", false);
        let _checks = checks(&[verify]);
        approval(
            || approve(&fix.context, &item, &crate::persona::open_authority),
            409,
            &format!("gate=faithfulness phase=baseline stage={stage} settlement=rejected"),
        );
    }
}

#[test]
fn automatic_diagnostics_report_authoritative_error_after_checker_probe() {
    let (fix, _, args) = automatic_fixture("diagnostic-probe");
    one_shot::install_test_model(
        &fix.context,
        Job::PersonaChecker,
        Arc::new(StubChecker(Mutex::new(VecDeque::from([
            Ok(r#"{"approved":false,"reason":"narrow"}"#.to_owned()),
            Ok(r#"{"approved":true,"reason":"ok"}"#.to_owned()),
        ])))),
    );
    let cfg = fix
        .context
        .load_config()
        .unwrap_or_else(|_| panic!("fixture configuration"));
    let _checks = checks(&[|| scored(Control::Pass), worker_error]);
    let (result, detail) = observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
    assert!(
        result.is_err(),
        "missing failure after successful checker probe"
    );
    assert!(
        detail == "gate=error phase=candidate stage=IdleRotation",
        "checker probe masked authoritative error"
    );
}

#[test]
fn automatic_diagnostics_keep_the_stale_budget_cause_on_conflict() {
    let (fix, _, args) = automatic_fixture("diagnostic-stale-budget");
    let cfg = fix
        .context
        .load_config()
        .unwrap_or_else(|_| panic!("fixture configuration"));
    let mut gate = passed_gate(&args);
    gate.summary.cost_budget_tokens = 0;
    let _guard = EvalHookGuard;
    crate::regression_gate::PERSONA_EVALUATE_TEST_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || Some(gate)));
    });
    let (result, detail) = observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
    assert!(result.is_err());
    assert!(
        detail == "gate=passed settlement=stale-budget settlement-status=409",
        "automatic conflict lost stale-budget diagnostic"
    );
    assert!(find_persona_suggestion(&fix.context, "ps1")
        .ok()
        .flatten()
        .is_some_and(|item| item["status"] == "pending"));
}

fn unreadable_card() -> Result<FaithfulnessReport, String> {
    let mut corpus = load_default_corpus()?;
    let group = corpus
        .scenarios
        .iter_mut()
        .find(|case| case.operation == ScenarioOperation::ScopeIsolationCards)
        .unwrap();
    group.cards[0].unreadable_summary = true;
    let (name, core, compact, names) = test_default_persona_inputs();
    evaluate_persona_with_fixtures(
        &corpus,
        &load_default_thresholds()?,
        &name,
        &core,
        compact.as_deref(),
        &names,
    )
}

fn assert_safe_relationship_error(message: &str, detail: &str) {
    assert!(message == RELATIONSHIP_UNAVAILABLE, "{detail}");
    assert!(crate::model_text_policy::denied_terms(message).is_empty());
    assert!(crate::model_text_policy::denied_provider_terms(message).is_empty());
}

#[test]
fn approval_diagnostics_report_the_gate_without_echoing_an_unexpected_error() {
    let detail = "gate=error phase=baseline stage=IdleRotation";
    let panic = std::panic::catch_unwind(|| {
        assert_safe_relationship_error("unexpected fixture response", detail);
    })
    .expect_err("an unexpected error must fail the control");
    assert!(
        panic.downcast_ref::<String>().is_some_and(|line| line == detail),
        "expected only the fixed gate diagnostic"
    );
}

#[test]
fn unavailable_relationship_does_not_reject_a_manual_proposal() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    let (fix, item) = pending_manual("manual-card", false);
    let before = crate::persona::load(&fix.context).unwrap();
    let _checks = checks(&[unreadable_card]);
    let (result, detail) =
        observe(|| approve(&fix.context, &item, &crate::persona::open_authority));
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    assert!(
        find_persona_suggestion(&reopened, "ps1").unwrap().as_ref() == Some(&item),
        "unreadable card changed pending proposal: {detail}"
    );
    let Err((500, message)) = result else {
        panic!("expected unavailable: {detail}")
    };
    assert_safe_relationship_error(&message, &detail);
    assert_eq!(
        detail,
        "gate=error phase=baseline stage=ScopeIsolationCards"
    );
    assert!(crate::persona::load(&reopened).unwrap() == before);
    assert!(manual_outcomes(&reopened).is_empty());
}

#[test]
fn unavailable_relationship_cannot_give_an_automatic_comparison_credit() {
    #[cfg(windows)]
    let _serial = serial_approval_cases();
    let (fix, _, args) = automatic_fixture("automatic-card");
    let cfg = fix.context.load_config().unwrap();
    let before = crate::persona::load(&fix.context).unwrap();
    let _checks = checks(&[unreadable_card, || scored(Control::Pass)]);
    let (result, detail) = observe(|| submit_from_tool(&fix.context, &cfg, "private:8808", &args));
    let reopened = RuntimeContext::from_root(&fix.root).unwrap();
    let row = find_persona_suggestion(&reopened, "ps1").unwrap().unwrap();
    assert!(
        row["status"] == "pending" && row["queueReason"] == "interrupted-evaluation",
        "incomplete baseline settled an edit: {detail}"
    );
    assert!(row.get("applicationId").is_none());
    let Err(message) = result else {
        panic!("expected unavailable: {detail}")
    };
    assert_safe_relationship_error(&message, &detail);
    assert_eq!(
        detail,
        "gate=error phase=baseline stage=ScopeIsolationCards"
    );
    assert!(crate::persona::load(&reopened).unwrap() == before);
    assert!(manual_outcomes(&reopened).is_empty());
}

pub(super) fn reopen(fix: &Fixture) -> RuntimeContext {
    RuntimeContext::from_root(&fix.root).unwrap_or_else(|_| panic!("reopen failed"))
}

pub(super) fn library(ctx: &RuntimeContext) -> Value {
    crate::persona::load(ctx).unwrap_or_else(|_| panic!("library read failed"))
}

pub(super) fn suggestion(ctx: &RuntimeContext) -> Value {
    find_persona_suggestion(ctx, "ps1")
        .unwrap_or_else(|_| panic!("proposal read failed"))
        .expect("proposal absent")
}

pub(super) fn status(result: &Result<Value, Failure>) -> &'static str {
    match result {
        Ok(_) => "success",
        Err((401, _)) => "unauthorized",
        Err((409, _)) => "conflict",
        Err((500, _)) => "internal-error",
        Err((503, _)) => "unavailable",
        Err(_) => "other",
    }
}

#[test]
fn approval_diagnostics_discard_unexpected_payloads() {
    let private = "identifier-sentinel credential-sentinel C:/private/sentinel generated-sentinel";
    for (result, expected) in [
        (Ok(json!({"text":private})), "success"),
        (Err((503, private.into())), "unavailable"),
        (Err((418, private.into())), "other"),
    ] {
        let code = status(&result);
        assert!(code == expected && !code.contains("sentinel"), "unsafe status code");
    }
}
