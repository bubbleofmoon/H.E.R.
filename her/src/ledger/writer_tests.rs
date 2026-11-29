//! 写入侧的幂等规则（`plan_appends`）与占位记录的计数口径。

use super::*;
use serde_json::json;

fn load(lines: &[&str]) -> Ledger {
    let text = lines.join("\n");
    Ledger::load_all_from_sources(Some(&text), None, None)
}

fn turn_line(seq: i64, turn: i64, step: i64, output: i64) -> String {
    format!(
        r#"{{"k":"turn","t":1700000000000,"sid":"s1","key":"group:1","seq":{seq},"turn":{turn},"step":{step},"retry":0,"model":"deepseek-flash","provider":"official","b":{{"cacheMiss":10,"output":{output}}}}}"#
    )
}

#[test]
fn null_usage_placeholder_is_evidence_and_not_a_billed_step() {
    let l = load(&[r#"{"k":"turn","t":1700000000000,"sid":"s1","key":"group:1","seq":4,"turn":1,"step":0,"retry":0,"b":null}"#]);
    assert!(l.samples.is_empty(), "a turn without usage detail must not create a sample");
    let table = crate::pricing::PriceTable::default();
    let summary = l.summary(&table, 20);
    assert_eq!(summary["totals"]["steps"], 0);
    assert_eq!(summary["totals"]["turns"], 0);
}

#[test]
fn plan_appends_keeps_only_new_or_newer_samples_and_bases() {
    let t1 = turn_line(5, 1, 1, 10);
    let base = r#"{"k":"base","t":1700000000000,"sid":"s1","key":"group:1","seq":10,"model":"deepseek-flash","provider":"official","b":{"cacheMiss":100}}"#;
    let l = load(&[t1.as_str(), base]);

    let candidates = vec![
        serde_json::from_str::<Value>(&turn_line(5, 1, 1, 10)).unwrap(), // replay of seq 5: dropped
        serde_json::from_str::<Value>(&turn_line(6, 1, 1, 11)).unwrap(), // newer seq of the same sample: kept
        serde_json::from_str::<Value>(&turn_line(3, 2, 1, 12)).unwrap(), // new sample: kept
        serde_json::from_str::<Value>(&turn_line(3, 2, 1, 12)).unwrap(), // same batch again: dropped
        json!({"k":"base","t":1,"sid":"s1","key":"group:1","seq":10,"model":"deepseek-flash","provider":"official","b":{"cacheMiss":100,"cacheHit":0,"cacheWrite":0,"output":0,"reasoning":0}}), // same base: dropped
        json!({"k":"base","t":1,"sid":"s1","key":"group:1","seq":9,"model":"deepseek-flash","provider":"official","b":{"cacheMiss":1}}), // older base: dropped
        json!({"k":"base","t":1,"sid":"s1","key":"group:1","seq":12,"model":"deepseek-flash","provider":"official","b":{"cacheMiss":200}}), // newer base: kept
    ];
    let planned = plan_appends(&l, &candidates);
    let shape: Vec<(String, i64)> = planned
        .iter()
        .map(|r| (r["k"].as_str().unwrap().to_string(), r["seq"].as_i64().unwrap()))
        .collect();
    assert_eq!(shape, vec![("turn".to_string(), 6), ("turn".to_string(), 3), ("base".to_string(), 12)]);
}
