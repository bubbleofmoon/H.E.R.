//! Shared Gate 2 offline recall calibration/regression threshold schema and strict validation
//! (`#584` Gate 2, `#601`). Both `her-memory` calibration and `her` threshold loading share this
//! single definition so missing, malformed, or relaxed floors fail closed identically everywhere.

use std::fmt;

use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

/// Frozen Gate 2 calibration/regression minimum floors (`#584` / `#601`).
/// Minimum Recall@5 gain (percentage points) over sparse baseline on LongMemEval.
pub const GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP: f64 = 2.0;
/// Maximum allowed additional abstention false positives on LongMemEval.
pub const GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP: usize = 0;
/// Minimum Recall@5 required on Chinese paraphrase cases.
pub const GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5: f64 = 0.80;
/// Maximum allowed false positive rate on Chinese hard-negative cases.
pub const GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE: f64 = 0.25;
/// Maximum allowed single-query CPU p95 latency in milliseconds.
pub const GATE2_MAX_SINGLE_QUERY_CPU_P95_MS: f64 = 25.0;

/// Converts a verbatim positive JSON decimal millisecond token (`<= 6` fractional digits)
/// to exact integer nanoseconds (`1 ms = 1_000_000 ns`) before any `f64` rounding.
pub fn parse_decimal_ms_str_to_ns(raw: &str, field: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid {field}: {trimmed}"));
    }
    if trimmed.contains(['e', 'E']) {
        return Err(format!(
            "unsupported scientific notation for {field}: {trimmed}"
        ));
    }
    let (int_str, frac_str) = match trimmed.split_once('.') {
        Some((i, f)) => (i, f),
        None => (trimmed, ""),
    };
    if frac_str.len() > 6 {
        return Err(format!(
            "unsupported sub-nanosecond precision in {field}: {trimmed}"
        ));
    }
    let int_part: u64 = int_str
        .parse()
        .map_err(|_| format!("invalid {field} integer part: {trimmed}"))?;
    let mut frac_padded = String::from(frac_str);
    while frac_padded.len() < 6 {
        frac_padded.push('0');
    }
    let frac_ns: u64 = frac_padded
        .parse()
        .map_err(|_| format!("invalid {field} fractional part: {trimmed}"))?;
    let ns = int_part
        .checked_mul(1_000_000)
        .and_then(|base| base.checked_add(frac_ns))
        .ok_or_else(|| format!("{field} overflow: {trimmed}"))?;
    if ns == 0 {
        return Err(format!("invalid {field}: must be > 0"));
    }
    Ok(ns)
}

const MAX_JSON_DEPTH: usize = 128;

struct JsonScanner<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            src: raw.trim_start_matches('\u{feff}').as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len()
            && matches!(self.src[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.src.get(self.pos).copied()
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.src.get(self.pos) != Some(&b'"') {
            return Err("expected JSON string".into());
        }
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.src.len() {
            match self.src[self.pos] {
                b'\\' => {
                    self.pos += 2;
                }
                b'"' => {
                    self.pos += 1;
                    let slice = std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|e| format!("invalid UTF-8 JSON string: {e}"))?;
                    return serde_json::from_str::<String>(slice)
                        .map_err(|e| format!("invalid JSON string escape: {e}"));
                }
                _ => self.pos += 1,
            }
        }
        Err("unterminated JSON string".into())
    }

    fn scan_number_token(&mut self) -> Result<String, String> {
        self.skip_ws();
        let start = self.pos;
        if self.src.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while self.pos < self.src.len()
            && matches!(
                self.src[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.src[start..self.pos])
            .map_err(|e| format!("invalid numeric UTF-8: {e}"))?;
        if slice.is_empty() || serde_json::from_str::<serde_json::Value>(slice).is_err() {
            return Err(format!("invalid JSON number token: {slice}"));
        }
        Ok(slice.to_string())
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_JSON_DEPTH {
            return Err(format!("JSON nesting depth exceeds {MAX_JSON_DEPTH}"));
        }
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    if self.peek() != Some(b':') {
                        return Err("expected ':' in JSON object".into());
                    }
                    self.pos += 1;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or '}' in JSON object".into()),
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("expected ',' or ']' in JSON array".into()),
                    }
                }
            }
            Some(b't') if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'f') if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(())
            }
            Some(b'n') if self.src[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => {
                let _ = self.scan_number_token()?;
                Ok(())
            }
            other => Err(format!("unexpected JSON token: {other:?}")),
        }
    }

    fn find_number_at_path(
        &mut self,
        path: &[&str],
        depth: usize,
    ) -> Result<Option<String>, String> {
        if depth > MAX_JSON_DEPTH {
            return Err(format!("JSON nesting depth exceeds {MAX_JSON_DEPTH}"));
        }
        if path.is_empty() {
            return Ok(Some(self.scan_number_token()?));
        }
        if self.peek() != Some(b'{') {
            return Ok(None);
        }
        self.pos += 1;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(None);
        }
        let target = path[0];
        let mut found: Option<String> = None;
        loop {
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err("expected ':' in JSON object".into());
            }
            self.pos += 1;
            if key == target {
                if found.is_some() {
                    return Err(format!("duplicate JSON key '{target}'"));
                }
                found = self.find_number_at_path(&path[1..], depth + 1)?;
            } else {
                self.skip_value(depth + 1)?;
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(found);
                }
                _ => return Err("expected ',' or '}' in JSON object".into()),
            }
        }
    }
}

/// Extracts the verbatim raw JSON number token at `key_path` before floating-point conversion.
pub fn extract_json_number_token(
    raw_json: &str,
    key_path: &[&str],
) -> Result<Option<String>, String> {
    let mut scanner = JsonScanner::new(raw_json);
    scanner.find_number_at_path(key_path, 0)
}

/// Converts a finite positive millisecond threshold to exact integer nanoseconds (`1 ms = 1_000_000 ns`),
/// rejecting values whose canonical decimal representation requires sub-nanosecond precision.
pub fn decimal_ms_to_ns(ms: f64) -> Result<u64, String> {
    if !ms.is_finite() || ms <= 0.0 {
        return Err(format!("invalid maxSingleQueryCpuP95Ms: {ms}"));
    }
    parse_decimal_ms_str_to_ns(&ms.to_string(), "maxSingleQueryCpuP95Ms")
}

/// Gate 2 calibration and regression threshold configuration parsed from JSON.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate2Thresholds {
    /// Minimum Recall@5 gain in percentage points on LongMemEval.
    pub min_longmemeval_recall_at_5_gain_pp: f64,
    /// Maximum additional abstention false positives permitted on LongMemEval.
    pub max_longmemeval_extra_abstention_fp: usize,
    /// Minimum Recall@5 score on Chinese paraphrase evaluation cases.
    pub min_zh_paraphrase_recall_at_5: f64,
    /// Maximum false-positive rate permitted on Chinese hard-negative cases.
    pub max_zh_hard_negative_fp_rate: f64,
    /// Maximum single-query CPU p95 latency ceiling in milliseconds.
    pub max_single_query_cpu_p95_ms: f64,
}

impl<'de> Deserialize<'de> for Gate2Thresholds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Gate2ThresholdsVisitor;

        impl<'de> Visitor<'de> for Gate2ThresholdsVisitor {
            type Value = Gate2Thresholds;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object defining Gate2Thresholds")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Gate2Thresholds, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut min_gain: Option<f64> = None;
                let mut max_extra_fp: Option<usize> = None;
                let mut min_zh_recall: Option<f64> = None;
                let mut max_zh_fp: Option<f64> = None;
                let mut max_p95_ms: Option<f64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "minLongmemevalRecallAt5GainPp" => {
                            if min_gain.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "minLongmemevalRecallAt5GainPp",
                                ));
                            }
                            min_gain = Some(map.next_value()?);
                        }
                        "maxLongmemevalExtraAbstentionFp" => {
                            if max_extra_fp.is_some() {
                                return Err(de::Error::duplicate_field(
                                    "maxLongmemevalExtraAbstentionFp",
                                ));
                            }
                            max_extra_fp = Some(map.next_value()?);
                        }
                        "minZhParaphraseRecallAt5" => {
                            if min_zh_recall.is_some() {
                                return Err(de::Error::duplicate_field("minZhParaphraseRecallAt5"));
                            }
                            min_zh_recall = Some(map.next_value()?);
                        }
                        "maxZhHardNegativeFpRate" => {
                            if max_zh_fp.is_some() {
                                return Err(de::Error::duplicate_field("maxZhHardNegativeFpRate"));
                            }
                            max_zh_fp = Some(map.next_value()?);
                        }
                        "maxSingleQueryCpuP95Ms" => {
                            if max_p95_ms.is_some() {
                                return Err(de::Error::duplicate_field("maxSingleQueryCpuP95Ms"));
                            }
                            max_p95_ms = Some(map.next_value()?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &[
                                    "minLongmemevalRecallAt5GainPp",
                                    "maxLongmemevalExtraAbstentionFp",
                                    "minZhParaphraseRecallAt5",
                                    "maxZhHardNegativeFpRate",
                                    "maxSingleQueryCpuP95Ms",
                                ],
                            ));
                        }
                    }
                }

                Ok(Gate2Thresholds {
                    min_longmemeval_recall_at_5_gain_pp: min_gain
                        .ok_or_else(|| de::Error::missing_field("minLongmemevalRecallAt5GainPp"))?,
                    max_longmemeval_extra_abstention_fp: max_extra_fp.ok_or_else(|| {
                        de::Error::missing_field("maxLongmemevalExtraAbstentionFp")
                    })?,
                    min_zh_paraphrase_recall_at_5: min_zh_recall
                        .ok_or_else(|| de::Error::missing_field("minZhParaphraseRecallAt5"))?,
                    max_zh_hard_negative_fp_rate: max_zh_fp
                        .ok_or_else(|| de::Error::missing_field("maxZhHardNegativeFpRate"))?,
                    max_single_query_cpu_p95_ms: max_p95_ms
                        .ok_or_else(|| de::Error::missing_field("maxSingleQueryCpuP95Ms"))?,
                })
            }
        }

        deserializer.deserialize_map(Gate2ThresholdsVisitor)
    }
}

impl Gate2Thresholds {
    pub const FROZEN_FLOORS: Self = Self {
        min_longmemeval_recall_at_5_gain_pp: GATE2_MIN_LONGMEMEVAL_RECALL_AT_5_GAIN_PP,
        max_longmemeval_extra_abstention_fp: GATE2_MAX_LONGMEMEVAL_EXTRA_ABSTENTION_FP,
        min_zh_paraphrase_recall_at_5: GATE2_MIN_ZH_PARAPHRASE_RECALL_AT_5,
        max_zh_hard_negative_fp_rate: GATE2_MAX_ZH_HARD_NEGATIVE_FP_RATE,
        max_single_query_cpu_p95_ms: GATE2_MAX_SINGLE_QUERY_CPU_P95_MS,
    };

    /// Exact integer nanosecond limit derived from `max_single_query_cpu_p95_ms`.
    pub fn max_single_query_cpu_p95_ns(&self) -> Result<u64, String> {
        decimal_ms_to_ns(self.max_single_query_cpu_p95_ms)
    }

    /// Rejects non-finite, out-of-range, sub-nanosecond-precision, or relaxed floors (even in custom threshold files).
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
        let _ = decimal_ms_to_ns(p95_ms)?;

        Ok(())
    }
}

struct Gate2Document {
    gate2: Gate2Thresholds,
}

impl<'de> Deserialize<'de> for Gate2Document {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Gate2DocumentVisitor;

        impl<'de> Visitor<'de> for Gate2DocumentVisitor {
            type Value = Gate2Document;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object containing a \"gate2\" section")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Gate2Document, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut gate2: Option<Gate2Thresholds> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "gate2" {
                        if gate2.is_some() {
                            return Err(de::Error::duplicate_field("gate2"));
                        }
                        gate2 = Some(map.next_value()?);
                    } else {
                        let _: de::IgnoredAny = map.next_value()?;
                    }
                }
                let gate2 = gate2.ok_or_else(|| de::Error::missing_field("gate2"))?;
                Ok(Gate2Document { gate2 })
            }
        }

        deserializer.deserialize_map(Gate2DocumentVisitor)
    }
}

/// Parses and validates the required `"gate2"` object directly via typed serde so duplicate
/// `"gate2"` sections, repeated inner keys, unknown fields, and relaxed floors all fail closed.
pub fn load_gate2_thresholds_json(raw: &str) -> Result<Gate2Thresholds, String> {
    if let Some(raw_ms) = extract_json_number_token(raw, &["gate2", "maxSingleQueryCpuP95Ms"])? {
        let _ = parse_decimal_ms_str_to_ns(&raw_ms, "maxSingleQueryCpuP95Ms")?;
    }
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

    #[test]
    fn w2_gate2_rejects_positional_arrays_and_sub_ns_latency_precision() {
        for (label, doc) in [
            (
                "nested positional array",
                r#"{"gate2":[2.0,0,0.8,0.25,25.0]}"#,
            ),
            ("top-level positional array", r#"[[2.0,0,0.8,0.25,25.0]]"#),
            (
                "sub-nanosecond latency precision",
                concat!(
                    r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"#,
                    r#""minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":8.000"#,
                    r#"0001}}"#
                ),
            ),
        ] {
            assert!(
                load_gate2_thresholds_json(doc).is_err(),
                "{label} must be rejected"
            );
        }

        let exact = load_gate2_thresholds_json(
            r#"{"gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":8.001}}"#,
        )
        .unwrap();
        assert_eq!(exact.max_single_query_cpu_p95_ns().unwrap(), 8_001_000);

        let f64_rounded_sub_ns = format!(
            r#"{{"gate2":{{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.{}1}}}}"#,
            "0".repeat(15)
        );
        assert!(
            load_gate2_thresholds_json(&f64_rounded_sub_ns).is_err(),
            "raw token with sub-ns precision must fail even if f64 rounds to 25.0"
        );
    }

    #[test]
    fn w2_gate2_rejects_excessive_nesting_depth() {
        let mut doc = String::from(r#"{"noise":"#);
        doc.push_str(&"[".repeat(150));
        doc.push('1');
        doc.push_str(&"]".repeat(150));
        doc.push_str(
            r#","gate2":{"minLongmemevalRecallAt5GainPp":2.0,"maxLongmemevalExtraAbstentionFp":0,"minZhParaphraseRecallAt5":0.8,"maxZhHardNegativeFpRate":0.25,"maxSingleQueryCpuP95Ms":25.0}}"#,
        );
        let err = load_gate2_thresholds_json(&doc).unwrap_err();
        assert!(
            err.contains("nesting depth"),
            "excessive JSON nesting must fail closed instead of recursing unboundedly: {err}"
        );
    }
}
