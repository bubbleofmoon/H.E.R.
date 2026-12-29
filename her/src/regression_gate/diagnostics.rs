//! Synchronous test observations. Neither gate errors nor report strings enter the diagnostic.
use super::GateOutcome;
use crate::faithfulness::{
    FaithfulnessReport, FaithfulnessThresholds, ScenarioCategory, VerificationStage,
    VERIFICATION_STAGE,
};
use std::cell::RefCell;

#[derive(Default)]
struct Observation {
    gate: &'static str,
    phase: &'static str,
    stage: String,
    veto: Option<Veto>,
}

enum Veto {
    Scenario(ScenarioCategory),
    Gate1,
}

thread_local! {
    static CURRENT: RefCell<Observation> = RefCell::default();
}

struct Restore(Observation, VerificationStage);

impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.replace(std::mem::take(&mut self.0));
        VERIFICATION_STAGE.set(self.1);
    }
}

fn scoped<T>(run: impl FnOnce() -> T) -> (T, Observation) {
    let _restore = Restore(CURRENT.take(), VERIFICATION_STAGE.get());
    (run(), CURRENT.take())
}

pub(crate) fn capture<T>(run: impl FnOnce() -> T) -> (T, String) {
    let (result, trace) = scoped(run);
    if trace.gate.is_empty() {
        return (result, "gate=not-run".into());
    }
    let mut detail = format!("gate={}", trace.gate);
    if matches!(trace.gate, "error" | "faithfulness") {
        detail.push_str(&format!(" phase={} stage={}", trace.phase, trace.stage));
        match trace.veto {
            Some(Veto::Scenario(category)) => detail.push_str(&format!(" veto={category:?}")),
            Some(Veto::Gate1) => detail.push_str(" veto=gate1"),
            None => {}
        }
    }
    (result, detail)
}

pub(super) fn start(phase: &'static str) {
    VERIFICATION_STAGE.set(VerificationStage::Setup);
    CURRENT.with_borrow_mut(|trace| {
        trace.phase = phase;
        trace.stage.clear();
        trace.veto = None;
    });
}

pub(crate) fn unavailable_stage() -> String {
    match VERIFICATION_STAGE.get() {
        VerificationStage::Setup => "setup".to_owned(),
        VerificationStage::Scenario(op) => format!("{op:?}"),
        VerificationStage::Gate1 => "gate1".to_owned(),
    }
}

pub(super) fn failed_report(
    report: &FaithfulnessReport,
    thresholds: &FaithfulnessThresholds,
    categories_passed: bool,
    unmeasured: Option<&[ScenarioCategory]>,
) {
    let failed = report.scenarios.iter().find(|obs| {
        !unmeasured.unwrap_or_default().contains(&obs.category)
            && (!obs.passed || obs.scope_leaks > 0 || !obs.failure_reasons.is_empty())
    });
    if unmeasured.is_some() {
        // A mixed assessment guarantees a veto. If none came from the corpus, it came from Gate 1.
        CURRENT.with_borrow_mut(|trace| {
            trace.stage = unavailable_stage();
            trace.veto = Some(failed.map_or(Veto::Gate1, |obs| Veto::Scenario(obs.category)));
        });
        return;
    }
    let gate1 = report.hidden_term_oracle_leaks > thresholds.max_hidden_term_oracle_leaks
        || report.verbatim_recovery.is_some_and(|ratio| {
            ratio < thresholds.min_verbatim_recovery || (categories_passed && failed.is_none())
        });
    let code = if gate1 {
        "gate1".to_owned()
    } else if let Some(obs) = failed {
        format!("{:?}", obs.category)
    } else {
        "unknown".to_owned()
    };
    CURRENT.with_borrow_mut(|trace| trace.stage = code);
}

pub(super) fn evaluate(
    run: impl FnOnce() -> Result<GateOutcome, String>,
) -> Result<GateOutcome, String> {
    // The early checker probe and authoritative evaluation each start fresh.
    let (result, mut trace) = scoped(|| {
        let result = run();
        if result.is_err() {
            CURRENT.with_borrow_mut(|trace| {
                trace.stage = unavailable_stage();
            });
        }
        result
    });
    trace.gate = match result.as_ref().map(|out| &out.summary) {
        Err(_) => "error",
        Ok(s) if s.passed => "passed",
        Ok(s) if s.deduplicated_rejection => "dedup",
        Ok(s) if !s.layer1_failures.is_empty() => "layer1",
        Ok(s) if !s.leakage_ok => "leakage",
        Ok(s) if s.faithfulness_passed == Some(false) => "faithfulness",
        Ok(s) if s.model_l2_passed == Some(false) => "model-l2",
        Ok(s) if s.delta_gain <= s.delta_hurt => "soft-hurt",
        Ok(s) if !s.cost_ok => "cost",
        Ok(_) => "rejected",
    };
    CURRENT.replace(trace);
    result
}
