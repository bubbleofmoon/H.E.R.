//! Offline only. Observe the request *after* prompt fitting, not a ranked candidate list.
use super::*;
use her_memory::{write_memory, MemoryInput, RecallConfig};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

const PLAN: &str = include_str!("../../../scripts/recall/strategies.json");
const GROUP: &str = "group:420042";

pub(super) struct Probe {
    previous: Vec<Value>,
    seq: i64,
    sink: mpsc::Sender<Vec<String>>,
    expire_sparse_on: Option<i64>,
}

impl Probe {
    pub(super) fn resume(&self, recent: &mut Vec<Value>, seq: i64, ctx: &RuntimeContext) -> i64 {
        if seq == 1 {
            recent.clone_from(&self.previous);
        }
        if self.expire_sparse_on == Some(seq) {
            ctx.shadow
                .as_ref()
                .unwrap()
                .expire_sparse
                .store(true, Ordering::Relaxed);
        }
        self.seq + seq - 1
    }

    pub(super) fn observe(&self, requests: &[ShadowRequest]) {
        self.sink
            .send(requests.iter().map(|r| r.text.clone()).collect())
            .unwrap();
    }
}

// A fixed synthetic synonym encoder. No host model, weights or private data.
fn vectors(names: [String; 2]) -> her_memory::DenseModel {
    her_memory::DenseModel::with_loader(move |_| {
        let names = names.clone();
        Some(Box::new(move |texts: &[String]| -> Option<Vec<Vec<f32>>> {
            Some(
                texts
                    .iter()
                    .map(|text| {
                        let mut v = vec![0.0; her_memory::MULTILINGUAL_E5_SMALL.dimensions];
                        let topic = names.iter().any(|term| text.contains(term));
                        let query =
                            text.starts_with(her_memory::MULTILINGUAL_E5_SMALL.query_prefix);
                        v[if topic {
                            0
                        } else if query {
                            1
                        } else {
                            2
                        }] = 1.0;
                        v
                    })
                    .collect(),
            )
        }))
    })
}

fn evidence(db: &Connection, visible: bool, topic: &str, code: &str, created: i64) -> i64 {
    let id = write_memory(
        db,
        &MemoryInput {
            owner_type: "session",
            owner_id: if visible { GROUP } else { "private:8808" },
            scope: if visible { "group" } else { "private" },
            kind: "fact",
            subject: None,
            content: &format!("{topic} {code}"),
            tags: None,
            source: "fixture",
            importance: 0.8,
        },
    )
    .unwrap();
    db.execute("UPDATE memory SET created_at=?1 WHERE id=?2", (created, id))
        .unwrap();
    id
}

fn sample(plan: &Value, story: &Value, lang: &str, horizon: i64, phase: &str, arm: &str) -> Value {
    let names: [String; 2] = serde_json::from_value(story[lang].clone()).unwrap();
    let reference = crate::wake::parse_iso_ms(plan["start_utc"].as_str().unwrap()).unwrap();
    let now = reference + horizon * 1000;
    let allowed = !matches!(phase, "revoked" | "none");
    let corrected = !matches!(phase, "direct" | "repeat");
    let target = story[if corrected { "current" } else { "old" }]
        .as_str()
        .unwrap();
    let noise = if lang == "zh" {
        "天气预报"
    } else {
        "weather forecast"
    };
    let phrase = match phase {
        "none" => noise,
        "direct" => &names[0],
        _ => &names[1],
    };
    let query = if lang == "zh" {
        if phase == "none" {
            "聊聊天气预报吧".into()
        } else {
            format!("{phrase}的编号还记得吗？")
        }
    } else if phase == "none" {
        "Let's discuss the weather forecast.".into()
    } else {
        format!("What was the code for the {phrase}?")
    };
    let family = story["id"].as_str().unwrap();
    let key = format!("{family}-{lang}-{horizon}-{phase}");
    let turn = HistoryTurn {
        line_idx: horizon as usize,
        mid: Some(key.clone()),
        conv: GROUP.to_owned(),
        is_private: false,
        sender_id: "1001".to_owned(),
        sender_name: "Sam".to_owned(),
        time_ms: now,
        plain: query.clone(),
    };
    let cfg = prepare_disposable_config(
        &json!({"ownerQQ":8808,"allow":{"groups":[420042],"private":[8808]}}),
    );
    let source = crate::runtime::tests::runtime_fixture(
        std::env::temp_dir().join(crate::turn_ledger::mint_id("her-shadow-paired-")),
        &cfg,
        &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
    );
    let ctx = RuntimeContext::from_root(&source.0).unwrap();
    let db = crate::memory::open_ready_for_runtime(&ctx).unwrap();
    let start = if corrected { horizon / 2 } else { 1 };
    let ids = [
        evidence(&db, allowed, &names[0], target, reference + start * 1000),
        evidence(
            &db,
            true,
            noise,
            plan["noise"].as_str().unwrap(),
            reference + 2000,
        ),
        evidence(
            &db,
            false,
            &names[0],
            plan["hidden"].as_str().unwrap(),
            reference,
        ),
    ];
    if corrected {
        assert_eq!(
            evidence(
                &db,
                false,
                &names[0],
                story["old"].as_str().unwrap(),
                reference + 1000
            ),
            4
        );
    }
    assert_eq!(ids, [1, 2, 3]);
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(db);
    let hybrid = arm == "hybrid";
    let mut rc = RecallConfig::default();
    if hybrid {
        rc.dense_only_max_distance = paired::FROZEN_DENSE_ONLY_MAX_DISTANCE;
        rc.dense_only_min_gap = paired::FROZEN_DENSE_ONLY_MIN_GAP;
    }
    let (sink, received) = mpsc::channel();
    // A checkpoint resumes the same last four messages as the existing Shadow loop.
    let previous = (horizon - 4..horizon)
        .map(|seq| {
            let text = format!("turn {seq}");
            json!({"seq":seq,"sender":"Sam","userId":"1001","time":reference+seq*1000,
               "text":text,"plain":text,"tail":"","isSelf":false})
        })
        .collect();
    let probe = Probe {
        previous,
        seq: horizon,
        sink,
        expire_sparse_on: None,
    };
    let run = with_arm_root(|root| {
        run_arm_in_root(
            ArmSpec {
                runtime_root: &source.0,
                selected_turns: &[turn],
                disposable_cfg: &cfg,
                persona_doc: &load_persona_doc(None)?,
                mode: if hybrid {
                    ArmMode::Candidate
                } else {
                    ArmMode::Baseline
                },
                synthetic_model: hybrid.then(|| vectors(names)),
                model_resources: None,
                recall_config: rc,
                capture_spot_checks: false,
                #[cfg(all(debug_assertions, feature = "parity-clock"))]
                trace: false,
            },
            root,
            Some(probe),
        )
    })
    .unwrap();
    assert_eq!(run.turns_replayed, 1);
    assert_eq!(run.qq_sends, 0);
    let row = &run.turns[0];
    let requests = received.recv().unwrap();
    let mut times = Vec::new();
    if let (Some(ns), Some(path)) = (row.wake_elapsed_ns, &row.recall_path) {
        times.push(json!([ns, row.wake_deadline_exceeded, format!("{path:?}")]));
    }
    for (ns, late, path) in &row.extra_wake_latencies {
        times.push(json!([ns, late, format!("{path:?}")]));
    }
    let markers: Vec<_> = requests
        .iter()
        .map(|text| {
            text.split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|word| word.starts_with("R06"))
                .collect::<Vec<_>>()
        })
        .collect();
    json!({
        "arm":arm,"case":row.turn_key,"query":query,"now":now,"allowed":allowed,
        "memory_ids":row.recalled_ids,"material":row.material_tokens,"markers":markers,
        "request_matches":requests.iter().all(|s| s.contains(&query)),
        "base_tokens":row.prompt_tokens,"schema_tokens":row.tool_schema_tokens,
        "confirmed":!row.deferred && row.gap.is_none(),"gap":row.gap,
        "violations":run.scope_leaks+run.identity_drops+run.duplicate_recalls_per_gen,
        "wake":times
    })
}

fn plan() -> Value {
    let plan: Value = serde_json::from_str(PLAN).unwrap();
    assert_eq!(
        plan["hybrid"]["max_distance"],
        paired::FROZEN_DENSE_ONLY_MAX_DISTANCE
    );
    assert_eq!(plan["hybrid"]["min_gap"], paired::FROZEN_DENSE_ONLY_MIN_GAP);
    assert_eq!(plan["request_budget"], 128_000);
    plan
}

fn check_owner_relationship(mode: ArmMode, expire_sparse_on: Option<i64>) {
    const OWNER: &str = "private:8808";
    let cfg = prepare_disposable_config(&json!({"ownerQQ":8808,"allow":{"private":[8808]}}));
    let source = crate::runtime::tests::runtime_fixture(
        std::env::temp_dir().join(crate::turn_ledger::mint_id("her-owner-replay-")),
        &cfg,
        &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
    );
    let ctx = RuntimeContext::from_root(&source.0).unwrap();
    let now = crate::prompt::now_ms();
    let store = crate::memory::open_store(&ctx, &cfg).unwrap();
    let fact = evidence(store.conn(), false, "meteorite", "obsidian", now);
    store
        .correct_card_line("8808", OWNER, None, "orchard marker", Some("owner:console"))
        .unwrap();
    store
        .for_reader(OWNER)
        .write_dated_event(&crate::memory::NewDatedEvent {
            occurred_at: "2026-01-01",
            saved_at: Some(1),
            participants: &[],
            summary: "river marker",
            sources: &[],
            provenance: "inference",
            source_kind: "live_note",
        })
        .unwrap();
    drop(store);

    // First Wake, same-generation delta, then a fresh read of the same cue.
    let turns: Vec<_> = (1..=3)
        .map(|n| HistoryTurn {
            line_idx: n,
            mid: Some(format!("owner-{n}")),
            conv: OWNER.to_owned(),
            is_private: true,
            sender_id: "8808".into(),
            sender_name: "Sam".into(),
            time_ms: now + n as i64,
            plain: "meteorite".into(),
        })
        .collect();
    let (sink, received) = mpsc::channel();
    let probe = Probe {
        previous: Vec::new(),
        seq: 1,
        sink,
        expire_sparse_on,
    };
    let run = with_arm_root(|root| {
        run_arm_in_root(
            ArmSpec {
                runtime_root: &source.0,
                selected_turns: &turns,
                disposable_cfg: &cfg,
                persona_doc: &load_persona_doc(None)?,
                mode,
                synthetic_model: (mode == ArmMode::Candidate)
                    .then(|| vectors(["meteorite".into(), "stone".into()])),
                model_resources: None,
                recall_config: RecallConfig::default(),
                capture_spot_checks: false,
                #[cfg(all(debug_assertions, feature = "parity-clock"))]
                trace: true,
            },
            root,
            Some(probe),
        )
    })
    .unwrap();
    assert_eq!(run.turns.len(), turns.len());
    assert_eq!(run.in_process_model_requests, turns.len());
    let first_delivery = usize::from(expire_sparse_on == Some(1));
    for (i, row) in run.turns.iter().enumerate() {
        let requests = received.recv().unwrap();
        assert!(!row.deferred && row.gap.is_none() && requests.len() == 1);
        assert!(row.wake_elapsed_ns.is_some_and(|elapsed| elapsed > 0));
        assert!(row.extra_wake_latencies.is_empty() && !row.wake_deadline_exceeded);
        if Some(i as i64 + 1) == expire_sparse_on {
            assert_eq!(row.recall_path, Some(her_memory::RecallPath::SparseTimeout));
            assert_eq!(row.material_tokens, [0]);
        } else {
            assert!(!matches!(
                row.recall_path.as_ref().unwrap(),
                her_memory::RecallPath::SparseTimeout | her_memory::RecallPath::SparseUnavailable
            ));
        }
        if i == first_delivery {
            assert_eq!(row.recalled_ids, [fact]);
        } else {
            assert!(row.recalled_ids.is_empty());
        }
        assert!(
            requests[0].contains("orchard marker"),
            "owner card absent on Wake {}",
            i + 1
        );
        assert!(
            requests[0].contains("river marker"),
            "shared event absent on Wake {}",
            i + 1
        );
    }
    assert_eq!(run.identity_drops, 0);
    assert_eq!(run.qq_sends, 0);
    assert_eq!(run.duplicate_recalls_per_gen, 0);
}

#[test]
fn owner_relationship_survives_sparse_timeout_in_baseline() {
    for expiry in [None, Some(1), Some(2)] {
        check_owner_relationship(ArmMode::Baseline, expiry);
    }
}

#[test]
fn owner_relationship_survives_sparse_timeout_in_candidate() {
    for expiry in [None, Some(1), Some(2)] {
        check_owner_relationship(ArmMode::Candidate, expiry);
    }
}

#[test]
fn after_fit_receipt_excludes_hidden_and_revoked_sources() {
    let p = plan();
    for (arm, phase) in [("sparse", "direct"), ("hybrid", "revoked")] {
        let row = sample(&p, &p["stories"][0], "zh", 100, phase, arm);
        assert_eq!(row["violations"], 0);
        assert_eq!(row["confirmed"], true);
        assert_eq!(row["request_matches"], true);
        if phase == "direct" {
            assert_eq!(row["memory_ids"], json!([1]));
            assert_eq!(row["markers"], json!([[p["stories"][0]["old"]]]));
            assert!(row["material"][0].as_u64().unwrap() > 0);
        } else {
            assert_eq!(row["memory_ids"], json!([]));
            assert_eq!(row["markers"], json!([[]]));
            assert_eq!(row["material"], json!([0]));
        }
    }
}

#[test]
#[ignore = "full synthetic experiment with 600 isolated Wake deliveries, see scripts/recall"]
fn matched_wake_receipts() {
    let p = plan();
    println!(
        "R06PLAN {:x}",
        Sha256::digest(PLAN.replace("\r\n", "\n").as_bytes())
    );
    for story in p["stories"].as_array().unwrap() {
        for lang in p["languages"].as_array().unwrap() {
            for n in p["horizons"].as_array().unwrap() {
                for phase in p["phases"].as_array().unwrap() {
                    for arm in p["arms"].as_array().unwrap() {
                        let row = sample(
                            &p,
                            story,
                            lang.as_str().unwrap(),
                            n.as_i64().unwrap(),
                            phase.as_str().unwrap(),
                            arm.as_str().unwrap(),
                        );
                        println!("R06ROW {row}");
                    }
                }
            }
        }
    }
}
