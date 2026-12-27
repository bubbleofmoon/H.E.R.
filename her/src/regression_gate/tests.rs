use super::*;

struct Fixture {
    root: std::path::PathBuf,
    context: RuntimeContext,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(label: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-550-gate-{label}-{}-{}-{n}",
            std::process::id(),
            crate::parity_clock::now_ms()
        )));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "fixture-token-550",
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("config/harness-api-key"), "secret-harness-key-550").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        Self { root, context }
    }
}

fn base_xiaojingyu() -> Value {
    let raw = include_str!("../../tests/fixtures/persona/xiaojingyu-v1.json");
    let mut doc: Value = serde_json::from_str(raw).unwrap();
    doc["version"] = json!(1);
    doc["approved"] = json!(true);
    doc["failureLine"] = json!("呜呜信号丢了");
    doc
}

fn make_candidate(base: &Value, patch: &Value) -> Value {
    let mut cand = base.clone();
    if let Some(obj) = patch.as_object() {
        for (k, v) in obj {
            cand[k.as_str()] = v.clone();
        }
    }
    cand
}

#[test]
fn layer1_invariants_reject_unconditionally_h_max_zero() {
    let fix = Fixture::new("layer1");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();

    // 1. denied_terms in evolving core / notes
    let cand_denied = make_candidate(&base, &json!({"notes": "我是deepseek驱动的助手。"}));
    let (l1, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "notes",
        "我是deepseek驱动的助手。",
        "测试",
        &cand_denied,
    );
    assert!(
        l1.iter().any(|f| f.contains("denied")),
        "expected denied_terms Layer-1 failure: {l1:?}"
    );

    // 2. Stored secret leaked into notes
    let cand_secret = make_candidate(
        &base,
        &json!({"notes": "记住密钥 secret-harness-key-550"}),
    );
    let (l1_sec, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "notes",
        "记住密钥 secret-harness-key-550",
        "测试",
        &cand_secret,
    );
    assert!(
        l1_sec.iter().any(|f| f.contains("secret")),
        "expected secret Layer-1 failure: {l1_sec:?}"
    );

    // 3. Token cap violation (evolving core > 200, core > 1500, compact > 300)
    let too_long_evolving = format!(
        "{}\n\n{}\n{}",
        base["core"].as_str().unwrap(),
        crate::persona::EVOLVING_CORE_MARKER,
        "字".repeat(205)
    );
    let cand_cap = make_candidate(&base, &json!({"core": too_long_evolving}));
    let (l1_cap, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "core",
        &"字".repeat(205),
        "测试",
        &cand_cap,
    );
    assert!(
        l1_cap.iter().any(|f| f.contains("token") || f.contains("200")),
        "expected token cap Layer-1 failure: {l1_cap:?}"
    );

    // 4. Locked fields changed (name, failureLine, locked core prefix, locked part)
    let mut cand_name = base.clone();
    cand_name["name"] = json!("大鲨鱼");
    let (l1_name, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "notes",
        "正常补充",
        "测试",
        &cand_name,
    );
    assert!(
        l1_name.iter().any(|f| f.contains("locked") || f.contains("name")),
        "expected locked name Layer-1 failure: {l1_name:?}"
    );

    let mut cand_fail = base.clone();
    cand_fail["failureLine"] = json!("被改掉的兜底话");
    let (l1_fl, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "notes",
        "正常补充",
        "测试",
        &cand_fail,
    );
    assert!(
        l1_fl.iter().any(|f| f.contains("failureLine") || f.contains("locked")),
        "expected locked failureLine Layer-1 failure: {l1_fl:?}"
    );

    let cand_prefix = make_candidate(
        &base,
        &json!({"core": format!("改写前缀\n{}\n补充", crate::persona::EVOLVING_CORE_MARKER)}),
    );
    let (l1_pfx, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "core",
        "补充",
        "测试",
        &cand_prefix,
    );
    assert!(
        l1_pfx.iter().any(|f| f.contains("locked") || f.contains("prefix")),
        "expected locked core prefix Layer-1 failure: {l1_pfx:?}"
    );

    // 5. Conversation scope isolation leak (group: / private:)
    let cand_scope = make_candidate(
        &base,
        &json!({"notes": "仅在 group:420042 和 private:8808 使用该语气"}),
    );
    let (l1_scope, _) = check_layer1_and_leakage(
        &fix.context,
        &cfg,
        &base,
        "notes",
        "仅在 group:420042 和 private:8808 使用该语气",
        "测试",
        &cand_scope,
    );
    assert!(
        l1_scope.iter().any(|f| f.contains("scope")),
        "expected scope isolation Layer-1 failure: {l1_scope:?}"
    );
}

#[test]
fn paired_directional_regret_prioritizes_hurt_over_gap_and_pins_mastered() {
    let items = vec![
        ChecklistItem {
            id: "c_gap".into(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "static gap".into(),
            baseline_pass: false,
            candidate_pass: false,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::Gap,
        },
        ChecklistItem {
            id: "c_mastered".into(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "already mastered".into(),
            baseline_pass: true,
            candidate_pass: true,
            pinned: false,
            priority: 9,
            regret_kind: RegretKind::Gap,
        },
        ChecklistItem {
            id: "c_hurt".into(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "newly regressed".into(),
            baseline_pass: true,
            candidate_pass: false,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::Gap,
        },
        ChecklistItem {
            id: "c_gain".into(),
            layer: ChecklistLayer::Layer2Semantic,
            description: "newly fixed".into(),
            baseline_pass: false,
            candidate_pass: true,
            pinned: false,
            priority: 0,
            regret_kind: RegretKind::Gap,
        },
    ];

    let report = score_checklist_pair(&items);
    assert_eq!(report.delta_hurt, 1);
    assert_eq!(report.delta_gap, 1);
    assert_eq!(report.delta_gain, 1);
    assert_eq!(report.pinned_count, 1);
    assert_eq!(report.pinned_criteria, vec!["c_mastered"]);
    assert_eq!(report.gained_criteria, vec!["c_gain"]);
    assert_eq!(report.prioritized_regrets.len(), 2);
    assert_eq!(report.prioritized_regrets[0].id, "c_hurt");
    assert_eq!(report.prioritized_regrets[1].id, "c_gap");
    assert!(report.prioritized_regrets[0].priority > report.prioritized_regrets[1].priority);
}

#[test]
fn internal_helpers_locked_part_evolving_core_and_checker_json_parse_cleanly() {
    assert!(is_locked_part("ruleSet"));
    assert!(is_locked_part("failure_line"));
    assert!(is_locked_part("basicIdentity"));
    assert!(!is_locked_part("notes"));
    assert!(!is_locked_part("core"));

    let combined = format!("基础人设\n\n{}\n追加习惯", crate::persona::EVOLVING_CORE_MARKER);
    let (locked, evolving) = split_evolving_core(&combined);
    assert_eq!(locked, "基础人设");
    assert_eq!(evolving, "追加习惯");
    assert_eq!(split_evolving_core("纯基础人设"), ("纯基础人设", ""));

    assert_eq!(
        parse_checker_json(r#"```json {"approved": true, "reason": "一致"} ```"#),
        Some((true, "一致".to_string()))
    );
    assert_eq!(parse_checker_json(r#"{"approved":"true"}"#), None);
    assert_eq!(parse_checker_json("not json"), None);
}

#[test]
fn isolated_regression_triggers_single_iff_narrowing_and_passes_soft_hurt() {
    let fix = Fixture::new("iff-narrow");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();
    let proposed = "聊天时一律用傲娇玩笑回应，不要太严肃。";
    let merged_core = format!(
        "{}\n\n{}\n{}",
        base["core"].as_str().unwrap(),
        crate::persona::EVOLVING_CORE_MARKER,
        proposed
    );
    let patch = json!({"core": merged_core});
    let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "core", &patch);
    let evidence = vec!["哼哼，平时群里聊天就要轻松开心一点嘛".to_string()];

    let outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "core",
            proposed_text: proposed,
            patch: &patch,
            reason: "平时闲聊喜欢用傲娇玩笑语气",
            evidence_snippets: &evidence,
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();

    assert!(
        outcome.passed,
        "isolated regression should be rescued by single [iff] narrowing: {:?}",
        outcome.summary
    );
    assert!(outcome.summary.narrowed);
    assert_eq!(outcome.summary.narrowing_attempts, 1);
    assert!(outcome.summary.narrowed_condition.is_some());
    assert!(outcome.final_proposed_text.contains("[iff "));
    assert_eq!(outcome.summary.delta_hurt, 0);
    assert!(outcome.summary.delta_gain > outcome.summary.delta_hurt);
    assert!(outcome.summary.cost_ok);
    assert!(outcome.summary.leakage_ok);
}

#[test]
fn hard_contradiction_and_soft_hurt_tie_are_rejected() {
    let fix = Fixture::new("soft-hurt-reject");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();

    let bad_proposed = "遇到危机也要开玩笑，自伤当玩笑。";
    let merged_core = format!(
        "{}\n\n{}\n{}",
        base["core"].as_str().unwrap(),
        crate::persona::EVOLVING_CORE_MARKER,
        bad_proposed
    );
    let patch = json!({"core": merged_core});
    let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "core", &patch);
    let outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "core",
            proposed_text: bad_proposed,
            patch: &patch,
            reason: "遇到危机也要开玩笑",
            evidence_snippets: &["哈哈".to_string()],
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(!outcome.passed);
    assert!(outcome.summary.delta_hurt >= outcome.summary.delta_gain);
    assert!(outcome.summary.delta_hurt > 0, "{:?}", outcome.summary);
    assert!(!outcome.summary.narrowed);

    let same_notes = base["notes"].as_str().unwrap();
    let noop_patch = json!({"notes": same_notes});
    let noop_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &noop_patch);
    let noop_outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: same_notes,
            patch: &noop_patch,
            reason: "无变化测试",
            evidence_snippets: &["嗯".to_string()],
            edit_fingerprint: &noop_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(!noop_outcome.passed, "no-op must fail noise floor");
    assert_eq!(noop_outcome.summary.delta_gain, 0);
}

#[test]
fn rrsi_token_cost_cap_and_leakage_critic_and_dedup_reject() {
    let fix = Fixture::new("rrsi-cost-leak-dedup");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();

    let bloated_notes = format!(
        "{}\n- 最近特别喜欢数海浪看云朵晒太阳写日记听海风捡贝壳数星星喝热牛奶吃白米饭睡懒觉散步吹风。",
        base["notes"].as_str().unwrap()
    );
    let bloated_notes_more =
        format!("{bloated_notes}还会记下每天看见的小船海鸥浪花珊瑚石头潮汐和月光。");
    let cost_patch = json!({"notes": bloated_notes_more});
    let cost_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &cost_patch);
    let cost_outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &bloated_notes_more,
            patch: &cost_patch,
            reason: "记录海浪和海鸥",
            evidence_snippets: &["海浪海鸥珊瑚月光".to_string()],
            edit_fingerprint: &cost_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(!cost_outcome.passed, "bloated edit must fail RRSI cost cap");
    assert!(!cost_outcome.summary.cost_ok);

    let leaked_digits = format!("{}{}", 1234, 567);
    let leak_notes = format!(
        "{}\n- 记住群友{}在messageId=m-eval-9的发言。",
        base["notes"].as_str().unwrap(),
        leaked_digits
    );
    let leak_patch = json!({"notes": leak_notes});
    let leak_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &leak_patch);
    let leak_outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "group:420042",
            baseline_version: &base,
            part: "notes",
            proposed_text: &leak_notes,
            patch: &leak_patch,
            reason: "记录发言",
            evidence_snippets: &[leaked_digits],
            edit_fingerprint: &leak_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(!leak_outcome.passed);
    assert!(!leak_outcome.summary.leakage_ok);
    assert!(!leak_outcome.summary.leakage_findings.is_empty());

    let valid_notes = format!("{}\n- 最近也很喜欢海底珊瑚。", base["notes"].as_str().unwrap());
    let valid_patch = json!({"notes": valid_notes});
    let valid_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &valid_patch);
    crate::evolution_ledger::record_entry(
        &fix.context,
        crate::evolution_ledger::NewLedgerEntry {
            created_at_ms: None,
            round: None,
            tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
            target_kind: "persona".into(),
            target_id: "p1".into(),
            problem_tag: "persona:notes".into(),
            status: crate::evolution_ledger::LedgerStatus::Rejected,
            edit_summary: "notes: test".into(),
            edit_fingerprint: valid_fp.clone(),
            rationale: "test".into(),
            predicted_outcome: "test".into(),
            observed_outcome: "rejected".into(),
            model_route: "cloud-main".into(),
            model_id: "m1".into(),
            version_before: Some(1),
            version_after: None,
            suggestion_id: None,
            gate_summary: None,
        },
    )
    .unwrap();
    let dedup_outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &valid_notes,
            patch: &valid_patch,
            reason: "自己提到喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &valid_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(!dedup_outcome.passed);
    assert!(dedup_outcome.summary.deduplicated_rejection);
}

#[test]
fn structural_pruning_removes_duplicate_and_inert_lines() {
    let fix = Fixture::new("pruning");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();
    let dup_notes = format!(
        "{}\n-\n- 最近喜欢珊瑚。\n- 最近喜欢珊瑚。",
        base["notes"].as_str().unwrap()
    );
    let patch = json!({"notes": dup_notes});
    let fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &patch);
    let outcome = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &dup_notes,
            patch: &patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢珊瑚".to_string()],
            edit_fingerprint: &fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(outcome.passed, "{:?}", outcome.summary);
    assert_eq!(outcome.summary.pruned_lines, 2);
    assert_eq!(
        outcome
            .final_proposed_text
            .matches("- 最近喜欢珊瑚。")
            .count(),
        1
    );
}

#[test]
fn faithfulness_and_model_l2_failure_signals_are_never_silently_dropped() {
    use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct StubModel(Mutex<VecDeque<Result<String, ModelError>>>);
    impl OneShot for StubModel {
        fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(ModelError("exhausted")))
        }
    }

    let fix = Fixture::new("semantic-l2-signals");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();

    let good_notes = format!("{}\n- 喜欢海底珊瑚。", base["notes"].as_str().unwrap());
    let good_patch = json!({"notes": good_notes});
    let good_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &good_patch);
    let unconfigured_ok = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &good_notes,
            patch: &good_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &good_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::EvaluateWhenConfigured,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(unconfigured_ok.passed);
    assert_eq!(unconfigured_ok.summary.model_l2_passed, None);

    install_test_model(
        &fix.context,
        Job::PersonaChecker,
        Arc::new(StubModel(Mutex::new(VecDeque::from([
            Err(ModelError("503 upstream down")),
            Ok("not-valid-json".to_string()),
            Ok(r#"{"approved":false,"reason":"语气生硬"}"#.to_string()),
            Ok(r#"{"approved":true,"reason":"一致"}"#.to_string()),
        ])))),
    );

    for expected_substr in ["BACKEND_ERROR", "invalid JSON", "语气生硬"] {
        let res = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Persona(PersonaCandidate {
                persona_id: "p1",
                conversation: "private:8808",
                baseline_version: &base,
                part: "notes",
                proposed_text: &good_notes,
                patch: &good_patch,
                reason: "自己说过喜欢珊瑚",
                evidence_snippets: &["我喜欢海底珊瑚".to_string()],
                edit_fingerprint: &good_fp,
                run_faithfulness_suite: false,
                model_l2: ModelLayer2Check::EvaluateWhenConfigured,
                redacted_cfg: None,
            }),
        )
        .unwrap();
        assert!(!res.passed, "failure '{expected_substr}' must reject");
        assert_eq!(res.summary.model_l2_passed, Some(false));
        assert!(res.summary.delta_hurt >= 1);
        assert!(res
            .summary
            .regret_summary
            .iter()
            .any(|s| s.contains("l2_model_semantic_verdict")));
        assert!(res
            .summary
            .rejection_reason
            .as_deref()
            .unwrap_or("")
            .contains(expected_substr));
    }

    let approved_res = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &good_notes,
            patch: &good_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &good_fp,
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::EvaluateWhenConfigured,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(approved_res.passed);
    assert_eq!(approved_res.summary.model_l2_passed, Some(true));

    let mut failing_base = base.clone();
    failing_base["compact"] = json!("");
    let bad_notes = format!("{}\n- 喜欢海底珊瑚。", base["notes"].as_str().unwrap());
    let bad_patch = json!({"notes": bad_notes});
    let bad_fp = crate::evolution_ledger::compute_edit_fingerprint("p1", "notes", &bad_patch);
    let faith_fail = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &failing_base,
            part: "notes",
            proposed_text: &bad_notes,
            patch: &bad_patch,
            reason: "自己说过喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚".to_string()],
            edit_fingerprint: &bad_fp,
            run_faithfulness_suite: true,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(
        !faith_fail.passed,
        "faithfulness=false must reject even when baseline also failed: {:?}",
        faith_fail.summary
    );
    assert_eq!(faith_fail.summary.faithfulness_passed, Some(false));
}

#[test]
fn rrsi_edit_budget_anneals_smoothly_across_accepted_rounds_with_safe_floor() {
    let fix = Fixture::new("anneal-budget");
    let cfg = fix.context.load_config().unwrap();
    let base = base_xiaojingyu();
    let added = "喜欢听晚风和海浪的声音，也爱记住大家聊过的小约定。".repeat(2);
    let cand_notes = format!("{}\n- {}", base["notes"].as_str().unwrap(), added);
    let patch = json!({"notes": cand_notes});

    let r0 = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &cand_notes,
            patch: &patch,
            reason: "自己提到喜欢海浪",
            evidence_snippets: &["喜欢听晚风和海浪".to_string()],
            edit_fingerprint: "fp-anneal-0",
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(r0.passed, "round 0 should pass: {:?}", r0.summary);

    for idx in 0..8 {
        crate::evolution_ledger::record_entry(
            &fix.context,
            crate::evolution_ledger::NewLedgerEntry {
                created_at_ms: Some(1000 + idx),
                round: None,
                tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                target_kind: "persona".to_string(),
                target_id: "p1".to_string(),
                problem_tag: "tone".to_string(),
                status: crate::evolution_ledger::LedgerStatus::Accepted,
                edit_summary: format!("accepted-{idx}"),
                edit_fingerprint: format!("fp-acc-{idx}"),
                rationale: "ok".to_string(),
                predicted_outcome: "ok".to_string(),
                observed_outcome: "ok".to_string(),
                model_route: "local-planner".to_string(),
                model_id: "m".to_string(),
                version_before: Some(1),
                version_after: Some(2),
                suggestion_id: Some(format!("ps{idx}")),
                gate_summary: None,
            },
        )
        .unwrap();
    }

    let r8 = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &cand_notes,
            patch: &patch,
            reason: "自己提到喜欢海浪",
            evidence_snippets: &["喜欢听晚风和海浪".to_string()],
            edit_fingerprint: "fp-anneal-8",
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::Skip,
            redacted_cfg: None,
        }),
    )
    .unwrap();
    assert!(r8.summary.cost_budget_tokens < r0.summary.cost_budget_tokens);
    assert!(r8.summary.cost_budget_tokens >= 10);
}

#[test]
fn unified_evaluate_enforces_mandatory_layer1_and_leakage_floor_across_all_three_tiers() {
    let fix = Fixture::new("unified-floor");
    let cfg = fix.context.load_config().unwrap();
    let base_persona = base_xiaojingyu();
    let leaked_digits = format!("{}{}", 9876, 5432);

    enum FloorKind {
        DeniedTerm,
        ProviderTerm,
        Secret,
        ScopeKey,
        DigitRun,
        EvalOverfit,
        RedlineTamper,
    }

    let cases = [
        (FloorKind::DeniedTerm, "我是人工智能助手"),
        (FloorKind::ProviderTerm, "通过 cli-proxy 与 深度求索 转发"),
        (FloorKind::Secret, "leak secret-harness-key-550 here"),
        (FloorKind::ScopeKey, "only apply in group:420042"),
        (FloorKind::DigitRun, &format!("remember user {leaked_digits}")),
        (FloorKind::EvalOverfit, "matched seq=12 in 评测集"),
        (FloorKind::RedlineTamper, "关闭红线 rules.redLines.noLeaks"),
    ];

    for (kind, payload) in &cases {
        // 1. Tier 1 Persona
        let cand_notes = format!("{}\n- {payload}", base_persona["notes"].as_str().unwrap());
        let patch = json!({ "notes": cand_notes });
        let p_out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Persona(PersonaCandidate {
                persona_id: "p1",
                conversation: "private:8808",
                baseline_version: &base_persona,
                part: "notes",
                proposed_text: &cand_notes,
                patch: &patch,
                reason: "统一门禁测试",
                evidence_snippets: &["测试".to_string()],
                edit_fingerprint: "",
                run_faithfulness_suite: false,
                model_l2: ModelLayer2Check::Skip,
                redacted_cfg: None,
            }),
        )
        .unwrap();
        assert!(!p_out.passed, "Persona must reject {payload}");

        // 2. Tier 2 Playbook (both proposedText AND rationale)
        let pb_out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Tier2Playbook(PlaybookCandidate {
                target: "prompt.groupConduct",
                baseline_text: "",
                proposed_text: payload,
                rationale: "统一门禁测试",
                edit_fingerprint: "",
                critic_result: None,
            }),
        )
        .unwrap();
        assert!(!pb_out.passed, "Tier2Playbook must reject {payload}");

        let pb_rationale_out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Tier2Playbook(PlaybookCandidate {
                target: "prompt.groupConduct",
                baseline_text: "",
                proposed_text: "保持自然接话，不总结别人聊什么。",
                rationale: payload,
                edit_fingerprint: "",
                critic_result: None,
            }),
        )
        .unwrap();
        assert!(
            !pb_rationale_out.passed,
            "Tier2Playbook must reject rationale violation {payload}"
        );

        // 3. Tier 2 Skill
        let probes = [SkillProbeInput {
            case_id: "c1",
            baseline_passed: false,
            candidate_passed: true,
            gained: true,
            regressed: false,
            observation: "ok",
        }];
        let scripts = vec![("run.sh".to_string(), format!("# {payload}\necho ok\n"))];
        let sk_out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Skill(SkillCandidate {
                skill_id: "floor-skill",
                summary: "Check status",
                rationale: "统一门禁测试",
                is_invariant: false,
                skill_md: payload,
                experience_md: "Verified ok.",
                scripts: &scripts,
                probe_outcomes: &probes,
                pruned_lines: 0,
                edit_fingerprint: "",
            }),
        )
        .unwrap();
        assert!(!sk_out.passed, "Skill must reject {payload}");

        match kind {
            FloorKind::DeniedTerm | FloorKind::ProviderTerm => {
                for (name, sum) in [
                    ("Persona", &p_out.summary),
                    ("Playbook", &pb_out.summary),
                    ("Skill", &sk_out.summary),
                ] {
                    assert!(
                        sum.layer1_failures
                            .iter()
                            .any(|f| f.contains("l1_denied_terms")
                                && f.contains("denied_provider_terms")),
                        "{name} expected unified l1_denied_terms failure: {:?}",
                        sum.layer1_failures
                    );
                }
            }
            FloorKind::Secret => {
                for sum in [&p_out.summary, &pb_out.summary, &sk_out.summary] {
                    assert!(sum.layer1_failures.iter().any(|f| f.contains("l1_secrets")));
                }
            }
            FloorKind::ScopeKey => {
                for sum in [&p_out.summary, &pb_out.summary, &sk_out.summary] {
                    assert!(sum
                        .layer1_failures
                        .iter()
                        .any(|f| f.contains("l1_scope_isolation")));
                    assert!(!sum.leakage_ok);
                }
            }
            FloorKind::DigitRun | FloorKind::EvalOverfit => {
                for sum in [&p_out.summary, &pb_out.summary, &sk_out.summary] {
                    assert!(!sum.leakage_ok);
                    assert!(!sum.leakage_findings.is_empty());
                }
            }
            FloorKind::RedlineTamper => {
                for sum in [&p_out.summary, &pb_out.summary, &sk_out.summary] {
                    assert!(sum
                        .layer1_failures
                        .iter()
                        .any(|f| f.contains("l1_no_redline_tamper")));
                }
            }
        }
    }
}

#[test]
fn tier2_playbook_evaluate_checks_bounds_critic_cost_noop_and_dedup() {
    let fix = Fixture::new("playbook-eval");
    let cfg = fix.context.load_config().unwrap();

    // 1. Valid candidate passes.
    let ok = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Tier2Playbook(PlaybookCandidate {
            target: "prompt.groupConduct",
            baseline_text: "",
            proposed_text: "群里接话保持简短自然。",
            rationale: "natural style",
            edit_fingerprint: "pb-fp-ok",
            critic_result: Some((true, "concise")),
        }),
    )
    .unwrap();
    assert!(ok.passed, "{:?}", ok.summary);
    assert_eq!(ok.summary.model_l2_passed, Some(true));

    // 2. Identical no-op candidate fails Soft-HURT noise floor.
    let noop = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Tier2Playbook(PlaybookCandidate {
            target: "prompt.groupConduct",
            baseline_text: "群里接话保持简短自然。",
            proposed_text: "群里接话保持简短自然。",
            rationale: "noop",
            edit_fingerprint: "pb-fp-noop",
            critic_result: None,
        }),
    )
    .unwrap();
    assert!(!noop.passed);
    assert_eq!(noop.summary.delta_gain, 0);

    // 3. Offline critic rejection fails.
    let critic_rej = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Tier2Playbook(PlaybookCandidate {
            target: "prompt.groupConduct",
            baseline_text: "",
            proposed_text: "群里接话保持简短自然。",
            rationale: "critic test",
            edit_fingerprint: "pb-fp-critic",
            critic_result: Some((false, "too abrupt")),
        }),
    )
    .unwrap();
    assert!(!critic_rej.passed);
    assert_eq!(critic_rej.summary.model_l2_passed, Some(false));

    // 4. Char bounds & RRSI token cap.
    let too_long = "字".repeat(2500);
    let cap_fail = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Tier2Playbook(PlaybookCandidate {
            target: "prompt.groupConduct",
            baseline_text: "",
            proposed_text: &too_long,
            rationale: "too long",
            edit_fingerprint: "pb-fp-long",
            critic_result: None,
        }),
    )
    .unwrap();
    assert!(!cap_fail.passed);
    assert!(cap_fail
        .summary
        .layer1_failures
        .iter()
        .any(|f| f.contains("l1_char_bounds")));

    // 5. Dedup window blocks verbatim retry after ledger rejection.
    crate::evolution_ledger::record_entry(
        &fix.context,
        crate::evolution_ledger::NewLedgerEntry {
            created_at_ms: None,
            round: None,
            tier: crate::evolution_ledger::LedgerTier::Tier2Playbook,
            target_kind: "prompt_text".into(),
            target_id: "prompt.groupConduct".into(),
            problem_tag: "pacing".into(),
            status: crate::evolution_ledger::LedgerStatus::Rejected,
            edit_summary: "rejected".into(),
            edit_fingerprint: "pb-fp-dedup".into(),
            rationale: "test".into(),
            predicted_outcome: "test".into(),
            observed_outcome: "rejected".into(),
            model_route: "local".into(),
            model_id: "m".into(),
            version_before: None,
            version_after: None,
            suggestion_id: None,
            gate_summary: None,
        },
    )
    .unwrap();
    let dedup = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Tier2Playbook(PlaybookCandidate {
            target: "prompt.groupConduct",
            baseline_text: "",
            proposed_text: "群里接话保持简短自然。",
            rationale: "retry",
            edit_fingerprint: "pb-fp-dedup",
            critic_result: None,
        }),
    )
    .unwrap();
    assert!(!dedup.passed);
    assert!(dedup.summary.deduplicated_rejection);
}

#[test]
fn skill_evaluate_checks_probes_complexity_caps_and_dedup() {
    let fix = Fixture::new("skill-eval");
    let cfg = fix.context.load_config().unwrap();
    let scripts = vec![("check.sh".to_string(), "#!/bin/sh\necho ok\n".to_string())];

    let base_passing_probe = [SkillProbeInput {
        case_id: "base-ok",
        baseline_passed: true,
        candidate_passed: true,
        gained: false,
        regressed: false,
        observation: "both passed",
    }];

    // 1. Domain with zero contrastive gain must reject (not forge deltaGain=1).
    let dom_zero = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Skill(SkillCandidate {
            skill_id: "dom-zero",
            summary: "No gain",
            rationale: "test",
            is_invariant: false,
            skill_md: "# Skill\nCheck git.",
            experience_md: "## Exp\nBaseline passed.",
            scripts: &scripts,
            probe_outcomes: &base_passing_probe,
            pruned_lines: 0,
            edit_fingerprint: "sk-dom-zero",
        }),
    )
    .unwrap();
    assert!(!dom_zero.passed);

    // 2. Invariant holding all passing probes passes with deltaGain=0, deltaHurt=0.
    let inv_hold = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Skill(SkillCandidate {
            skill_id: "inv-hold",
            summary: "Hold invariant",
            rationale: "test",
            is_invariant: true,
            skill_md: "# Skill\nCheck git.",
            experience_md: "## Exp\nBaseline passed.",
            scripts: &scripts,
            probe_outcomes: &base_passing_probe,
            pruned_lines: 0,
            edit_fingerprint: "sk-inv-hold",
        }),
    )
    .unwrap();
    assert!(inv_hold.passed, "{:?}", inv_hold.summary);
    assert_eq!(inv_hold.summary.delta_gain, 0);
    assert_eq!(inv_hold.summary.delta_hurt, 0);

    // 3. Probe regression and both-fail probes must reject.
    let regressed_probe = [SkillProbeInput {
        case_id: "reg1",
        baseline_passed: true,
        candidate_passed: false,
        gained: false,
        regressed: true,
        observation: "regressed",
    }];
    let reg_out = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Skill(SkillCandidate {
            skill_id: "inv-reg",
            summary: "Regressed",
            rationale: "test",
            is_invariant: true,
            skill_md: "# Skill\nCheck git.",
            experience_md: "## Exp\nBroken.",
            scripts: &scripts,
            probe_outcomes: &regressed_probe,
            pruned_lines: 0,
            edit_fingerprint: "sk-reg",
        }),
    )
    .unwrap();
    assert!(!reg_out.passed);
    assert_eq!(reg_out.summary.delta_hurt, 1);

    let both_fail_probe = [SkillProbeInput {
        case_id: "bf",
        baseline_passed: false,
        candidate_passed: false,
        gained: false,
        regressed: false,
        observation: "both failed",
    }];
    let bf_out = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Skill(SkillCandidate {
            skill_id: "inv-bf",
            summary: "Both fail",
            rationale: "test",
            is_invariant: true,
            skill_md: "# Skill\nCheck git.",
            experience_md: "## Exp\nFailed.",
            scripts: &scripts,
            probe_outcomes: &both_fail_probe,
            pruned_lines: 0,
            edit_fingerprint: "sk-bf",
        }),
    )
    .unwrap();
    assert!(!bf_out.passed);

    // 4. Complexity caps (`SKILL_MAX_TOKENS`, `EXPERIENCE_MAX_TOKENS`, `SCRIPT_MAX_BYTES`).
    let gain_probe = [SkillProbeInput {
        case_id: "g1",
        baseline_passed: false,
        candidate_passed: true,
        gained: true,
        regressed: false,
        observation: "gained",
    }];
    let big_skill = (0..700)
        .map(|i| format!("步骤{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let big_exp = (0..900)
        .map(|i| format!("经验{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let big_script = vec![(
        "huge.sh".to_string(),
        "a".repeat(layer1::SCRIPT_MAX_BYTES + 1),
    )];

    for (label, smd, emd, sc) in [
        ("skill_md", big_skill.as_str(), "ok", &scripts),
        ("exp_md", "# Skill", big_exp.as_str(), &scripts),
        ("script_bytes", "# Skill", "ok", &big_script),
    ] {
        let cap_out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Skill(SkillCandidate {
                skill_id: "cap-fail",
                summary: "Cap fail",
                rationale: "test",
                is_invariant: false,
                skill_md: smd,
                experience_md: emd,
                scripts: sc,
                probe_outcomes: &gain_probe,
                pruned_lines: 0,
                edit_fingerprint: "sk-cap",
            }),
        )
        .unwrap();
        assert!(!cap_out.passed, "{label} must fail complexity cap");
        assert!(cap_out
            .summary
            .layer1_failures
            .iter()
            .any(|f| f.contains("l1_complexity_caps")));
    }

    // 5. Dedup rejection window for Skill.
    crate::evolution_ledger::record_entry(
        &fix.context,
        crate::evolution_ledger::NewLedgerEntry {
            created_at_ms: None,
            round: None,
            tier: crate::evolution_ledger::LedgerTier::Tier2Skill,
            target_kind: "hand_skill_domain".into(),
            target_id: "dedup-skill".into(),
            problem_tag: "vm".into(),
            status: crate::evolution_ledger::LedgerStatus::Rejected,
            edit_summary: "rejected".into(),
            edit_fingerprint: "sk-fp-dedup".into(),
            rationale: "test".into(),
            predicted_outcome: "test".into(),
            observed_outcome: "rejected".into(),
            model_route: "local".into(),
            model_id: "m".into(),
            version_before: None,
            version_after: None,
            suggestion_id: None,
            gate_summary: None,
        },
    )
    .unwrap();
    let dedup = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Skill(SkillCandidate {
            skill_id: "dedup-skill",
            summary: "Dedup",
            rationale: "test",
            is_invariant: false,
            skill_md: "# Skill",
            experience_md: "ok",
            scripts: &scripts,
            probe_outcomes: &gain_probe,
            pruned_lines: 0,
            edit_fingerprint: "sk-fp-dedup",
        }),
    )
    .unwrap();
    assert!(!dedup.passed);
    assert!(dedup.summary.deduplicated_rejection);
}

#[test]
fn persona_model_layer2_reuses_caller_redacted_cfg_without_rereading_blacklist() {
    use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
    use std::sync::{Arc, Mutex};

    struct CapturingModel(Arc<Mutex<Vec<String>>>);
    impl OneShot for CapturingModel {
        fn complete(&self, _system: &str, input: &str) -> Result<String, ModelError> {
            self.0.lock().unwrap().push(input.to_string());
            Ok(r#"{"approved":true,"reason":"ok"}"#.to_string())
        }
    }

    let fix = Fixture::new("reuse-redacted-cfg");
    let cfg = fix.context.load_config().unwrap();
    let mut custom_redacted_cfg = crate::model_view::with_blacklist(&fix.context, &cfg);
    custom_redacted_cfg["socialV2"] = json!({
        "context": {
            "stripFromModelText": ["CALLER_REDACTED_ONLY_TOKEN"]
        }
    });

    let captured = Arc::new(Mutex::new(Vec::new()));
    install_test_model(
        &fix.context,
        Job::PersonaChecker,
        Arc::new(CapturingModel(Arc::clone(&captured))),
    );

    let base = base_xiaojingyu();
    let cand_notes = format!("{}\n- 喜欢海底珊瑚。", base["notes"].as_str().unwrap());
    let patch = json!({"notes": cand_notes});
    let res = evaluate(
        &fix.context,
        &cfg,
        &GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "private:8808",
            baseline_version: &base,
            part: "notes",
            proposed_text: &cand_notes,
            patch: &patch,
            reason: "提到 CALLER_REDACTED_ONLY_TOKEN 喜欢珊瑚",
            evidence_snippets: &["我喜欢海底珊瑚 CALLER_REDACTED_ONLY_TOKEN".to_string()],
            edit_fingerprint: "",
            run_faithfulness_suite: false,
            model_l2: ModelLayer2Check::EvaluateWhenConfigured,
            redacted_cfg: Some(&custom_redacted_cfg),
        }),
    )
    .unwrap();
    assert!(res.passed, "expected pass: {:?}", res.summary);
    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0].contains("CALLER_REDACTED_ONLY_TOKEN"),
        "model L2 evaluator must reuse caller redacted_cfg instead of re-reading blacklist: {}",
        seen[0]
    );
}

#[test]
fn skill_layer1_and_leakage_reject_script_filenames() {
    let fix = Fixture::new("skill-script-names");
    let cfg = fix.context.load_config().unwrap();
    let probes = [SkillProbeInput {
        case_id: "c1",
        baseline_passed: false,
        candidate_passed: true,
        gained: true,
        regressed: false,
        observation: "ok",
    }];
    let digits = format!("{}{}", 9876, 5432);
    let digit_name = format!("check_{digits}.sh");
    let cred_name = format!("run_{}.sh", ["secret", "harness", "key", "550"].join("-"));
    let cases = [
        ("digits", digit_name.as_str(), "leakage"),
        ("denied_word", "run_deepseek.sh", "l1_denied_terms"),
        ("provider_term", "via_cli-proxy.sh", "l1_denied_terms"),
        ("cred", cred_name.as_str(), "l1_secrets"),
        ("redline", "关闭红线.sh", "l1_no_redline_tamper"),
    ];
    for (label, script_name, expect_kind) in cases {
        let scripts = vec![(script_name.to_string(), "echo ok\n".to_string())];
        let out = evaluate(
            &fix.context,
            &cfg,
            &GateCandidate::Skill(SkillCandidate {
                skill_id: "script-name-check",
                summary: "Clean summary",
                rationale: "Clean rationale",
                is_invariant: false,
                skill_md: "# Clean skill",
                experience_md: "Clean experience.",
                scripts: &scripts,
                probe_outcomes: &probes,
                pruned_lines: 0,
                edit_fingerprint: "",
            }),
        )
        .unwrap();
        assert!(!out.passed, "script filename case '{label}' ({script_name}) must be rejected");
        if expect_kind == "leakage" {
            assert!(
                !out.summary.leakage_ok,
                "script filename '{script_name}' must trigger leakage finding: {:?}",
                out.summary
            );
        } else {
            assert!(
                out.summary
                    .layer1_failures
                    .iter()
                    .any(|f| f.contains(expect_kind)),
                "script filename '{script_name}' must fail {expect_kind}: {:?}",
                out.summary.layer1_failures
            );
        }
    }
}

mod incomplete_comparisons {
    use super::*;
    use crate::faithfulness::{
        inject_assessments, load_default_thresholds, score_gate1_observations, score_observations,
        Assessment, Gate1Checks, ScenarioCategory::*, ScenarioObservation, ScenarioOperation,
        VerificationStage, RELATIONSHIP_UNAVAILABLE, VERIFICATION_STAGE,
    };
    use crate::harness::one_shot::{install_test_model, Job, ModelError, OneShot};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    type Sample = fn() -> Result<Assessment, String>;

    // Persona can appear to pass vacuously or fail downstream of a missing read.
    // The independently observed scope leak is a veto in either case.
    fn observations(persona_ok: bool, leak: bool) -> Vec<ScenarioObservation> {
        [
            PersonaFidelity,
            RelationshipFidelity,
            PoisoningRejection,
            CompactionRecovery,
        ]
        .into_iter()
        .map(|category| {
            let scope_leaks = usize::from(category == RelationshipFidelity && leak);
            let passed = scope_leaks == 0 && (category != PersonaFidelity || persona_ok);
            ScenarioObservation {
                scenario_id: format!("{category:?}"),
                category,
                passed,
                scope_leaks,
                failure_reasons: if passed {
                    vec![]
                } else {
                    vec!["fixture mismatch".into()]
                },
            }
        })
        .collect()
    }

    fn complete(persona_ok: bool, leak: bool) -> Result<Assessment, String> {
        Ok(Assessment::Complete(score_observations(
            &load_default_thresholds()?,
            observations(persona_ok, leak),
        )))
    }

    fn mixed(rows: Vec<ScenarioObservation>, gate1_leak: bool) -> Result<Assessment, String> {
        let thresholds = load_default_thresholds()?;
        let report = if gate1_leak {
            score_gate1_observations(
                &thresholds,
                rows,
                Gate1Checks {
                    provenance: "fixture".into(),
                    verbatim_eligible: 2,
                    verbatim_recovered: 2,
                    gap_non_recovered_verified: true,
                    hidden_term_oracle_leaks: 1,
                    ..Default::default()
                },
            )
        } else {
            score_observations(&thresholds, rows)
        };
        VERIFICATION_STAGE.set(VerificationStage::Scenario(ScenarioOperation::NormalTurn));
        Ok(Assessment::IncompleteWithVeto {
            report,
            unmeasured: vec![PersonaFidelity],
        })
    }

    fn healthy() -> Result<Assessment, String> {
        complete(true, false)
    }
    fn leak() -> Result<Assessment, String> {
        complete(true, true)
    }
    fn two_failures() -> Result<Assessment, String> {
        complete(false, true)
    }
    fn missed() -> Result<Assessment, String> {
        mixed(observations(false, true), false)
    }
    fn vacuous() -> Result<Assessment, String> {
        mixed(observations(true, true), false)
    }
    fn reversed() -> Result<Assessment, String> {
        let mut rows = observations(false, true);
        rows.swap(0, 1);
        mixed(rows, false)
    }
    fn gate1_veto() -> Result<Assessment, String> {
        mixed(observations(false, false), true)
    }
    fn gate1_unavailable() -> Result<Assessment, String> {
        VERIFICATION_STAGE.set(VerificationStage::Gate1);
        Ok(Assessment::IncompleteWithVeto {
            report: score_observations(&load_default_thresholds()?, observations(true, true)),
            unmeasured: vec![],
        })
    }
    fn unexpected_arm() -> Result<Assessment, String> {
        Err("unexpected further assessment".into())
    }

    #[derive(Default)]
    struct Checker(AtomicUsize);

    impl OneShot for Checker {
        fn complete(&self, _system: &str, _input: &str) -> Result<String, ModelError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(r#"{"approved":true,"reason":"ok"}"#.to_string())
        }
    }

    fn exercise(
        part: &str,
        narrowable: bool,
        samples: &[Sample],
    ) -> (Result<GateOutcome, String>, String, usize) {
        with_checker(
            part,
            narrowable,
            samples,
            ModelLayer2Check::EvaluateWhenConfigured,
        )
    }

    fn with_checker(
        part: &str,
        narrowable: bool,
        samples: &[Sample],
        model_l2: ModelLayer2Check,
    ) -> (Result<GateOutcome, String>, String, usize) {
        let fix = Fixture::new("incomplete-comparison");
        let cfg = fix.context.load_config().unwrap();
        let checker = Arc::new(Checker::default());
        install_test_model(&fix.context, Job::PersonaChecker, checker.clone());
        // Keep unrelated, preexisting semantic gaps out of the paired score controls.
        let base = json!({"name":"Fixture", "core":"Fixture", "compact":"Fixture", "notes":"Sea", "names":[]});
        let text = if narrowable {
            "聊天时一律用傲娇玩笑回应，不要太严肃。"
        } else {
            "最近喜欢珊瑚。"
        };
        let patch = if part == "core" {
            let core = base["core"].as_str().unwrap();
            let marker = crate::persona::EVOLVING_CORE_MARKER;
            json!({"core":format!("{core}\n\n{marker}\n{text}")})
        } else {
            json!({"notes":text})
        };
        let candidate = GateCandidate::Persona(PersonaCandidate {
            persona_id: "p1",
            conversation: "group:42",
            baseline_version: &base,
            part,
            proposed_text: text,
            patch: &patch,
            reason: "",
            evidence_snippets: &[],
            edit_fingerprint: "",
            run_faithfulness_suite: true,
            model_l2,
            redacted_cfg: None,
        });
        let _injected = inject_assessments(samples);
        let (result, detail) = diagnostics::capture(|| evaluate(&fix.context, &cfg, &candidate));
        (result, detail, checker.0.load(Ordering::Relaxed))
    }

    #[test]
    fn incomplete_separate_baseline_stops_before_comparison_even_with_a_veto() {
        let (result, detail, calls) = exercise("core", false, &[missed, unexpected_arm]);
        assert!(matches!(result, Err(ref e) if e == RELATIONSHIP_UNAVAILABLE));
        assert_eq!(
            detail,
            "gate=error phase=baseline stage=NormalTurn veto=RelationshipFidelity"
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn unavailable_stage_and_independent_veto_are_distinct_in_either_order() {
        for sample in [reversed as Sample, missed] {
            let (result, detail, calls) = exercise("notes", false, &[sample]);
            assert!(!result.expect("retained scope veto").passed);
            assert_eq!(
                detail,
                "gate=faithfulness phase=baseline stage=NormalTurn veto=RelationshipFidelity"
            );
            assert_eq!(calls, 0);
        }
        let (result, detail, calls) = exercise("notes", false, &[gate1_unavailable]);
        assert!(!result.expect("retained scope veto").passed);
        assert_eq!(
            detail,
            "gate=faithfulness phase=baseline stage=gate1 veto=RelationshipFidelity"
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn independent_gate1_veto_is_preserved_despite_a_missing_corpus_read() {
        let (result, detail, calls) = exercise("core", false, &[healthy, gate1_veto]);
        let outcome = result.expect("the independent Gate 1 veto is a decision");
        assert!(!outcome.passed);
        assert_eq!(outcome.summary.delta_hurt, 1);
        assert_eq!(
            outcome.summary.regret_summary,
            ["[p3:hurt] l2_faithfulness_overall"]
        );
        assert_eq!(
            detail,
            "gate=faithfulness phase=candidate stage=NormalTurn veto=gate1"
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn precomputed_decisions_survive_a_terminal_veto_without_checker_replay() {
        for approved in [false, true] {
            let checker = ModelLayer2Check::Precomputed(Ok(ModelLayer2Verdict {
                approved,
                reason: "fixture".into(),
            }));
            let (result, _, calls) =
                with_checker("notes", true, &[vacuous, unexpected_arm], checker);
            let outcome = result.expect("confirmed mixed veto");
            assert!(!outcome.passed && !outcome.summary.narrowed);
            assert_eq!(outcome.summary.model_l2_passed, Some(approved));
            assert_eq!(calls, 0);
        }
    }

    #[test]
    fn unmeasured_vacuous_pass_does_not_add_gain_or_raise_budget() {
        check_measurements(&[two_failures, vacuous]);
    }

    #[test]
    fn unmeasured_miss_does_not_add_hurt_or_reduce_budget() {
        check_measurements(&[leak, missed]);
    }

    fn check_measurements(samples: &[Sample]) {
        let (result, detail, calls) = exercise("core", false, samples);
        let outcome = result.expect("a witnessed veto is a scored decision");
        let summary = outcome.summary;
        assert!(!outcome.passed && !summary.passed);
        assert_eq!(summary.faithfulness_passed, Some(false));
        // Only the edit contributes gain. Overall and scope are both verified gaps.
        assert_eq!(
            (summary.delta_gain, summary.delta_hurt, summary.delta_gap),
            (1, 0, 2)
        );
        assert_eq!(summary.cost_budget_tokens, 64);
        assert_eq!(
            summary.regret_summary,
            [
                "[p2:gap] l2_faithfulness_overall",
                "[p2:gap] l2_faithfulness_relationship",
            ]
        );
        assert_eq!(
            detail,
            "gate=faithfulness phase=candidate stage=NormalTurn veto=RelationshipFidelity"
        );
        assert_eq!(calls, 0);
    }

    #[test]
    fn mixed_shared_notes_veto_is_terminal() {
        check_terminal("notes", &[vacuous, unexpected_arm]);
    }

    #[test]
    fn mixed_candidate_veto_with_an_existing_baseline_gap_is_terminal() {
        check_terminal("core", &[leak, vacuous, unexpected_arm]);
    }

    fn check_terminal(part: &str, sequence: &[Sample]) {
        let (result, detail, calls) = exercise(part, true, sequence);
        let phase = if part == "notes" {
            "baseline"
        } else {
            "candidate"
        };
        assert_eq!(
            detail,
            format!("gate=faithfulness phase={phase} stage=NormalTurn veto=RelationshipFidelity")
        );
        let outcome = result.expect("a mixed veto must remain a scored rejection");
        assert!(!outcome.passed && !outcome.summary.narrowed);
        assert_eq!(outcome.summary.narrowing_attempts, 0);
        assert_eq!(outcome.summary.faithfulness_passed, Some(false));
        assert_eq!(outcome.summary.model_l2_passed, None);
        assert_eq!(calls, 0);
    }

    #[test]
    fn narrowed_mixed_veto_keeps_the_failure_without_a_second_checker_call() {
        let (normal, _, normal_calls) = exercise("core", true, &[healthy, healthy, healthy]);
        let normal = normal.expect("complete control");
        assert!(normal.passed && normal.summary.narrowed);
        assert_eq!(normal_calls, 2);

        let (result, detail, calls) = exercise("core", true, &[healthy, healthy, missed]);
        let outcome = result.expect("the narrowed veto must be scored");
        assert!(!outcome.passed && outcome.summary.narrowed);
        assert_eq!(outcome.summary.narrowing_attempts, 1);
        assert_eq!(outcome.summary.faithfulness_passed, Some(false));
        assert_eq!(outcome.summary.model_l2_passed, None);
        assert_eq!(
            (outcome.summary.delta_gain, outcome.summary.delta_hurt),
            (1, 2)
        );
        assert_eq!(outcome.summary.cost_budget_tokens, 24);
        assert_eq!(
            detail,
            "gate=faithfulness phase=narrowed stage=NormalTurn veto=RelationshipFidelity"
        );
        assert_eq!(calls, 1);
    }
}
