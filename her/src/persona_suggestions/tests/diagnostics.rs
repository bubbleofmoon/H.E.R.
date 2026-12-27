use super::*;
use crate::faithfulness::*;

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
            SETTLEMENT.replace(format!(" settlement-status={status}"));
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

fn scored(bad_observation: bool, gap: bool) -> Result<FaithfulnessReport, String> {
    let observations = load_default_corpus()?
        .scenarios
        .into_iter()
        .map(|case| {
            let failed = bad_observation && case.category == ScenarioCategory::RelationshipFidelity;
            ScenarioObservation {
                scenario_id: "private-case".into(),
                category: case.category,
                passed: !failed,
                scope_leaks: 0,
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
            verbatim_recovered: 2,
            gap_non_recovered_verified: !gap,
            ..Default::default()
        },
    ))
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
            (|| scored(false, false)) as Verification,
            "gate=model-l2 settlement=rejected",
        ),
        (
            false,
            || scored(true, false),
            "gate=faithfulness phase=baseline stage=RelationshipFidelity settlement=rejected",
        ),
        (
            false,
            || scored(false, true),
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
    let pass: Verification = || scored(false, false);
    for (last, expected) in [
        (
            worker_error as Verification,
            "gate=error phase=narrowed stage=IdleRotation",
        ),
        (
            || scored(false, true),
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
