//! Shared Gate 2 offline recall calibration/regression threshold schema and strict validation
//! (`#584` Gate 2, `#601`). Both `her-memory` calibration and `her` threshold loading share this
//! single definition so missing, malformed, or relaxed floors fail closed identically everywhere.

use serde::{Deserialize, Serialize};

pub const GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP: f64 = 2.0;
pub const GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP: usize = 0;
pub const GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5: f64 = 0.80;
pub const GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE: f64 = 0.25;
pub const GATE2_MAX_SINGLE_QUERY_CPU_P95_MS: f64 = 25.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Gate2Thresholds {
    pub min_longmemeval_recall_at_5_gain_pp: f64,
    pub max_longmemeval_extra_abstention_fp: usize,
    pub min_zh_paraphrase_recall_at_5: f64,
    pub max_zh_hard_negative_fp_rate: f64,
    pub max_single_query_cpu_p95_ms: f64,
}

impl Gate2Thresholds {
    pub const FROZEN_FLOORS: Self = Self {
        min_longmemeval_recall_at_5_gain_pp: GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP,
        max_longmemeval_extra_abstention_fp: GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP,
        min_zh_paraphrase_recall_at_5: GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5,
        max_zh_hard_negative_fp_rate: GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE,
        max_single_query_cpu_p95_ms: GATE2_MAX_SINGLE_QUERY_CPU_P95_MS,
    };

    /// Rejects non-finite, out-of-range, or relaxed floors (even in custom threshold files).
    pub fn validate(&self) -> Result<(), String> {
        let gain = self.min_longmemeval_recall_at_5_gain_pp;
        if !gain.is_finite() || gain <= 0.0 || gain > 100.0 {
            return Err(format!("invalid minLongmemevalRecallAt5GainPp: {gain}"));
        }
        if gain < GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP {
            return Err(format!(
                "relaxed minLongmemevalRecallAt5GainPp {gain} < {GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP}"
            ));
        }

        let extra_fp = self.max_longmemeval_extra_abstention_fp;
        if extra_fp > GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP {
            return Err(format!(
                "relaxed maxLongmemevalExtraAbstentionFp {extra_fp} > {GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP}"
            ));
        }

        let zh_recall = self.min_zh_paraphrase_recall_at_5;
        if !zh_recall.is_finite() || zh_recall <= 0.0 || zh_recall > 1.0 {
            return Err(format!("invalid minZhParaphraseRecallAt5: {zh_recall}"));
        }
        if zh_recall < GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5 {
            return Err(format!(
                "relaxed minZhParaphraseRecallAt5 {zh_recall} < {GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5}"
            ));
        }

        let zh_fp = self.max_zh_hard_negative_fp_rate;
        if !zh_fp.is_finite() || !(0.0..=1.0).contains(&zh_fp) {
            return Err(format!("invalid maxZhHardNegativeFpRate: {zh_fp}"));
        }
        if zh_fp > GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE {
            return Err(format!(
                "relaxed maxZhHardNegativeFpRate {zh_fp} > {GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE}"
            ));
        }

        let p95_ms = self.max_single_query_cpu_p95_ms;
        if !p95_ms.is_finite() || p95_ms <= 0.0 {
            return Err(format!("invalid maxSingleQueryCpuP95Ms: {p95_ms}"));
        }
        if p95_ms > GATE2_MAX_SINGLE_QUERY_CPU_P95_MS {
            return Err(format!(
                "relaxed maxSingleQueryCpuP95Ms {p95_ms} > {GATE2_MAX_SINGLE_QUERY_CPU_P95_MS}"
            ));
        }

        Ok(())
    }
}

#[derive(Deserialize)]
struct Gate2Document {
    gate2: Gate2Thresholds,
}

/// Parses and validates the required `"gate2"` object directly via typed serde so duplicate
/// `"gate2"` sections, repeated inner keys, unknown fields, and relaxed floors all fail closed.
pub fn load_gate2_thresholds_json(raw: &str) -> Result<Gate2Thresholds, String> {
    let doc: Gate2Document = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid gate2 thresholds JSON: {e}"))?;
    doc.gate2.validate()?;
    Ok(doc.gate2)
}

#[cfg(test)]
mod tests {
    use super::{load_gate2_thresholds_json, Gate2Thresholds};

    #[test]
    fn gate2_thresholds_reject_missing_invalid_and_relaxed_values() {
        let valid = r#"{
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 2.0,
                "maxLongmemevalExtraAbstentionFp": 0,
                "minZhParaphraseRecallAt5": 0.80,
                "maxZhHardNegativeFpRate": 0.25,
                "maxSingleQueryCpuP95Ms": 25.0
            }
        }"#;
        assert_eq!(
            load_gate2_thresholds_json(valid).unwrap(),
            Gate2Thresholds::FROZEN_FLOORS
        );

        let stricter = r#"{
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 3.0,
                "maxLongmemevalExtraAbstentionFp": 0,
                "minZhParaphraseRecallAt5": 0.85,
                "maxZhHardNegativeFpRate": 0.20,
                "maxSingleQueryCpuP95Ms": 20.0
            }
        }"#;
        assert!(load_gate2_thresholds_json(stricter).is_ok());

        for (label, doc) in [
            ("missing section", r#"{"version": 1}"#),
            (
                "missing field",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0}}"#,
            ),
            (
                "unknown field",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0,"extra":1}}"#,
            ),
            (
                "relaxed gain",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":1.99,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            ),
            (
                "relaxed abstention fp",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":1,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            ),
            (
                "relaxed zh recall",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.79,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            ),
            (
                "relaxed zh fp rate",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.26,"maxSingleQueryCpuP95Ms":25.0}}"#,
            ),
            (
                "relaxed latency",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.1}}"#,
            ),
            (
                "invalid latency zero",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":0.0}}"#,
            ),
            (
                "invalid zh recall > 1",
                r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":1.1,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
            ),
        ] {
            assert!(
                load_gate2_thresholds_json(doc).is_err(),
                "{label} must be rejected"
            );
        }

        for invalid in [
            Gate2Thresholds {
                min_longmemeval_recall_at_5_gain_pp: f64::NAN,
                ..Gate2Thresholds::FROZEN_FLOORS
            },
            Gate2Thresholds {
                min_zh_paraphrase_recall_at_5: f64::INFINITY,
                ..Gate2Thresholds::FROZEN_FLOORS
            },
            Gate2Thresholds {
                max_zh_hard_negative_fp_rate: -0.01,
                ..Gate2Thresholds::FROZEN_FLOORS
            },
            Gate2Thresholds {
                max_single_query_cpu_p95_ms: f64::NAN,
                ..Gate2Thresholds::FROZEN_FLOORS
            },
        ] {
            assert!(
                invalid.validate().is_err(),
                "non-finite/out-of-range must fail"
            );
        }
    }

    #[test]
    fn risk601_gate2_rejects_duplicate_section_and_repeated_inner_keys() {
        let dup_section = r#"{
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 1.0,
                "maxLongmemevalExtraAbstentionFp": 5,
                "minZhParaphraseRecallAt5": 0.50,
                "maxZhHardNegativeFpRate": 0.50,
                "maxSingleQueryCpuP95Ms": 99.0
            },
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 2.0,
                "maxLongmemevalExtraAbstentionFp": 0,
                "minZhParaphraseRecallAt5": 0.80,
                "maxZhHardNegativeFpRate": 0.25,
                "maxSingleQueryCpuP95Ms": 25.0
            }
        }"#;
        assert!(
            load_gate2_thresholds_json(dup_section).is_err(),
            "duplicate top-level gate2 section must fail closed"
        );

        let dup_inner = r#"{
            "gate2": {
                "minLongmemevalRecallAt5GainPp": 2.0,
                "maxLongmemevalExtraAbstentionFp": 0,
                "minZhParaphraseRecallAt5": 0.80,
                "maxZhHardNegativeFpRate": 0.25,
                "maxSingleQueryCpuP95Ms": 99.0,
                "maxSingleQueryCpuP95Ms": 25.0
            }
        }"#;
        assert!(
            load_gate2_thresholds_json(dup_inner).is_err(),
            "repeated inner key inside gate2 must fail closed"
        );
    }
}
