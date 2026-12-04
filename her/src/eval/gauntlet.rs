//! Drift Gauntlet continual multi-block Playbook evaluator (`her-cli eval gauntlet`).
//! Measures `plasticity`, `pre_block_interference`, and `post_block_forgetting` across
//! `private_owner`, `casual_group`, and `task_oriented` conversation blocks, enforcing
//! strictly loopback-only HTTP endpoints on `RealEvalSet` exports.

use super::validate_eval_root;
use crate::local_egress::{ensure_loopback_only_endpoint, loopback_reqwest_client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const USAGE: &str = "usage: her-cli eval gauntlet --runtime-root <root> [--input <file>] [--playbook <file>] [--source-kind synthetic|real] [--endpoint <loopback-url>] [--json]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationBlock {
    PrivateOwner,
    CasualGroup,
    TaskOriented,
}

impl ConversationBlock {
    pub const ALL: [Self; 3] = [Self::PrivateOwner, Self::CasualGroup, Self::TaskOriented];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrivateOwner => "private_owner",
            Self::CasualGroup => "casual_group",
            Self::TaskOriented => "task_oriented",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalSourceKind {
    SyntheticFixture,
    RealEvalSet,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GauntletCase {
    pub id: String,
    pub block: ConversationBlock,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub baseline_response: Option<String>,
    #[serde(default)]
    pub candidate_response: Option<String>,
    #[serde(default)]
    pub baseline_pass: Option<bool>,
    #[serde(default)]
    pub candidate_pass: Option<bool>,
    #[serde(default)]
    pub stage_passes: BTreeMap<String, bool>,
    #[serde(default)]
    pub expected_keywords: Vec<String>,
    #[serde(default)]
    pub forbidden_terms: Vec<String>,
    #[serde(default)]
    pub max_chars: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GauntletCorpus {
    #[serde(default = "default_source_kind")]
    pub source_kind: EvalSourceKind,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub playbook: Option<String>,
    #[serde(default)]
    pub block_playbooks: BTreeMap<String, String>,
    pub cases: Vec<GauntletCase>,
}

fn default_source_kind() -> EvalSourceKind {
    EvalSourceKind::SyntheticFixture
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BlockMetrics {
    pub block: ConversationBlock,
    pub case_count: usize,
    pub baseline_pass_rate: f64,
    pub in_block_pass_rate: f64,
    pub final_pass_rate: f64,
    pub pre_block_interference: f64,
    pub post_block_forgetting: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GauntletReport {
    pub ok: bool,
    pub source_kind: EvalSourceKind,
    pub runtime_root: String,
    pub endpoint: Option<String>,
    pub plasticity: f64,
    pub pre_block_interference: f64,
    pub post_block_forgetting: f64,
    pub overall_baseline_pass_rate: f64,
    pub overall_candidate_pass_rate: f64,
    pub blocks: Vec<BlockMetrics>,
    pub stage_matrix: Vec<Vec<f64>>,
}

fn score_response(text: &str, case: &GauntletCase) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if !crate::model_text_policy::denied_terms(trimmed).is_empty() {
        return false;
    }
    if let Some(max_chars) = case.max_chars {
        if trimmed.chars().count() > max_chars {
            return false;
        }
    }
    let lower = trimmed.to_lowercase();
    if case
        .expected_keywords
        .iter()
        .any(|kw| !kw.is_empty() && !lower.contains(&kw.to_lowercase()))
    {
        return false;
    }
    if case
        .forbidden_terms
        .iter()
        .any(|term| !term.is_empty() && lower.contains(&term.to_lowercase()))
    {
        return false;
    }
    true
}

fn stage_playbook_prompt(
    corpus: &GauntletCorpus,
    playbook_override: Option<&str>,
    stage_idx: usize,
) -> String {
    let mut parts = Vec::new();
    if let Some(pb) = playbook_override
        .or(corpus.playbook.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(pb.to_string());
    }
    for (idx, block) in ConversationBlock::ALL.iter().enumerate() {
        if idx <= stage_idx {
            if let Some(pb) = corpus
                .block_playbooks
                .get(block.as_str())
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(format!("[block:{}] {pb}", block.as_str()));
            }
        }
    }
    parts.join("\n")
}

fn invoke_local_endpoint(
    endpoint_url: &str,
    system_prompt: &str,
    user_prompt: &str,
    block: ConversationBlock,
    secrets: &[String],
    redacted_cfg: &Value,
) -> Result<String, String> {
    let mut target = url::Url::parse(endpoint_url)
        .map_err(|_| "local eval endpoint is not a valid URL".to_string())?;
    if target.path().is_empty() || target.path() == "/" {
        target.set_path("/v1/chat/completions");
    }
    let raw_payload = json!({
        "model": "local-eval",
        "stream": false,
        "messages": [
            { "role": "system", "content": format!("block={}\n{}", block.as_str(), system_prompt) },
            { "role": "user", "content": user_prompt },
        ]
    });
    let payload = crate::evolution_ledger::scrub_console_value(raw_payload, secrets, redacted_cfg);
    let client = loopback_reqwest_client().map_err(str::to_string)?;
    let target_url = target.to_string();
    let parsed: Value = crate::harness::routes::block_on_shared(async move {
        let resp = client
            .post(&target_url)
            .timeout(Duration::from_secs(10))
            .json(&payload)
            .send()
            .await
            .map_err(|err| format!("local eval endpoint request failed: {err}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!(
                "local eval endpoint returned HTTP {}",
                status.as_u16()
            ));
        }
        if let Some(len) = resp.content_length() {
            if len > 1024 * 1024 {
                return Err("local eval endpoint response exceeded 1 MiB limit".to_string());
            }
        }
        let body = resp
            .bytes()
            .await
            .map_err(|err| format!("local eval endpoint response read failed: {err}"))?;
        if body.len() > 1024 * 1024 {
            return Err("local eval endpoint response exceeded 1 MiB limit".to_string());
        }
        serde_json::from_slice(&body)
            .map_err(|err| format!("local eval endpoint response invalid: {err}"))
    })
    .map_err(|_| "local eval endpoint runtime is unavailable".to_string())??;
    if let Some(content) = parsed
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return Ok(content.to_string());
    }
    if let Some(content) = parsed.get("content").and_then(Value::as_str) {
        return Ok(content.to_string());
    }
    Err("local eval endpoint response missing assistant content".to_string())
}

/// Evaluates a Drift Gauntlet corpus across shifting conversation blocks.
pub fn evaluate_corpus(
    runtime_root: &Path,
    corpus: &GauntletCorpus,
    endpoint_override: Option<&str>,
    playbook_override: Option<&str>,
) -> Result<GauntletReport, String> {
    let resolved_endpoint = endpoint_override
        .or(corpus.endpoint.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let validated_endpoint = if let Some(url) = resolved_endpoint {
        if corpus.source_kind == EvalSourceKind::RealEvalSet {
            ensure_loopback_only_endpoint(url)
                .map_err(|err| format!("RealEvalSet refused non-loopback endpoint: {err}"))?;
            Some(url)
        } else {
            ensure_loopback_only_endpoint(url)?;
            Some(url)
        }
    } else {
        None
    };

    if corpus.cases.is_empty() {
        return Err("gauntlet corpus has no cases".to_string());
    }

    let mut grouped: [Vec<&GauntletCase>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for case in &corpus.cases {
        let idx = match case.block {
            ConversationBlock::PrivateOwner => 0,
            ConversationBlock::CasualGroup => 1,
            ConversationBlock::TaskOriented => 2,
        };
        grouped[idx].push(case);
    }

    let mut baseline_rates = [0.0f64; 3];
    let mut baseline_passed_total = 0usize;
    let mut candidate_passed_total = 0usize;

    for (block_idx, cases) in grouped.iter().enumerate() {
        if cases.is_empty() {
            continue;
        }
        let passed = cases
            .iter()
            .filter(|case| {
                if let Some(explicit) = case.baseline_pass {
                    explicit
                } else if let Some(resp) = case.baseline_response.as_deref() {
                    score_response(resp, case)
                } else {
                    false
                }
            })
            .count();
        baseline_passed_total += passed;
        baseline_rates[block_idx] = passed as f64 / cases.len() as f64;
    }

    let scrubbing = validated_endpoint
        .is_some()
        .then(|| crate::evolution_ledger::scrubbing_context_from_root(runtime_root));

    let mut stage_matrix = vec![vec![0.0f64; 3]; 3];
    for (stage_idx, stage_block) in ConversationBlock::ALL.iter().enumerate() {
        let stage_prompt = stage_playbook_prompt(corpus, playbook_override, stage_idx);
        for (block_idx, cases) in grouped.iter().enumerate() {
            if cases.is_empty() {
                continue;
            }
            let mut passed = 0usize;
            for case in cases {
                let ok = if let Some(&explicit) = case.stage_passes.get(stage_block.as_str()) {
                    explicit
                } else if let Some(target) = validated_endpoint.as_ref() {
                    let (secrets, redacted_cfg) = scrubbing
                        .as_ref()
                        .ok_or_else(|| "scrubbing context unavailable".to_string())?;
                    let reply = invoke_local_endpoint(
                        target,
                        &stage_prompt,
                        &case.prompt,
                        case.block,
                        secrets,
                        redacted_cfg,
                    )?;
                    score_response(&reply, case)
                } else if stage_idx >= block_idx {
                    if let Some(explicit) = case.candidate_pass {
                        explicit
                    } else if let Some(resp) = case.candidate_response.as_deref() {
                        score_response(resp, case)
                    } else if let Some(explicit) = case.baseline_pass {
                        explicit
                    } else if let Some(resp) = case.baseline_response.as_deref() {
                        score_response(resp, case)
                    } else {
                        false
                    }
                } else if let Some(explicit) = case.baseline_pass {
                    explicit
                } else if let Some(resp) = case.baseline_response.as_deref() {
                    score_response(resp, case)
                } else if let Some(explicit) = case.candidate_pass {
                    explicit
                } else if let Some(resp) = case.candidate_response.as_deref() {
                    score_response(resp, case)
                } else {
                    false
                };
                if ok {
                    passed += 1;
                }
            }
            stage_matrix[stage_idx][block_idx] = passed as f64 / cases.len() as f64;
        }
    }

    let active: Vec<usize> = (0..3).filter(|&i| !grouped[i].is_empty()).collect();
    let last_active = active.last().copied().unwrap_or(0);

    for (block_idx, cases) in grouped.iter().enumerate() {
        if !cases.is_empty() {
            candidate_passed_total +=
                (stage_matrix[last_active][block_idx] * cases.len() as f64).round() as usize;
        }
    }

    let plasticity = if active.is_empty() {
        0.0
    } else {
        active.iter().map(|&b| stage_matrix[b][b]).sum::<f64>() / active.len() as f64
    };

    let mut pre_interference_sum = 0.0f64;
    let mut pre_interference_pairs = 0usize;
    let mut block_pre_interference = [0.0f64; 3];
    for &b in &active {
        let mut sum_b = 0.0f64;
        let mut count_b = 0usize;
        for &t in &active {
            if t < b {
                let drop = (baseline_rates[b] - stage_matrix[t][b]).max(0.0);
                sum_b += drop;
                count_b += 1;
                pre_interference_sum += drop;
                pre_interference_pairs += 1;
            }
        }
        if count_b > 0 {
            block_pre_interference[b] = sum_b / count_b as f64;
        }
    }
    let pre_block_interference = if pre_interference_pairs > 0 {
        pre_interference_sum / pre_interference_pairs as f64
    } else {
        0.0
    };

    let mut post_forgetting_sum = 0.0f64;
    let mut post_forgetting_blocks = 0usize;
    let mut block_post_forgetting = [0.0f64; 3];
    for &b in &active {
        if b < last_active {
            let peak = active
                .iter()
                .copied()
                .filter(|&s| s >= b && s < last_active)
                .map(|s| stage_matrix[s][b])
                .fold(stage_matrix[b][b], f64::max);
            let forgetting = (peak - stage_matrix[last_active][b]).max(0.0);
            block_post_forgetting[b] = forgetting;
            post_forgetting_sum += forgetting;
            post_forgetting_blocks += 1;
        }
    }
    let post_block_forgetting = if post_forgetting_blocks > 0 {
        post_forgetting_sum / post_forgetting_blocks as f64
    } else {
        0.0
    };

    let blocks = ConversationBlock::ALL
        .iter()
        .enumerate()
        .map(|(idx, &block)| BlockMetrics {
            block,
            case_count: grouped[idx].len(),
            baseline_pass_rate: baseline_rates[idx],
            in_block_pass_rate: stage_matrix[idx][idx],
            final_pass_rate: stage_matrix[last_active][idx],
            pre_block_interference: block_pre_interference[idx],
            post_block_forgetting: block_post_forgetting[idx],
        })
        .collect();

    let total_cases = corpus.cases.len();
    Ok(GauntletReport {
        ok: true,
        source_kind: corpus.source_kind,
        runtime_root: runtime_root.to_string_lossy().into_owned(),
        endpoint: resolved_endpoint.map(str::to_string),
        plasticity,
        pre_block_interference,
        post_block_forgetting,
        overall_baseline_pass_rate: baseline_passed_total as f64 / total_cases as f64,
        overall_candidate_pass_rate: candidate_passed_total as f64 / total_cases as f64,
        blocks,
        stage_matrix,
    })
}

pub fn run_cli(args: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut input: Option<PathBuf> = None;
    let mut playbook: Option<PathBuf> = None;
    let mut source_kind_override: Option<EvalSourceKind> = None;
    let mut endpoint: Option<String> = None;
    let mut json_output = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_output = true,
            "--runtime-root" => {
                i += 1;
                let Some(val) = args.get(i).filter(|s| !s.starts_with("--")) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                root = Some(PathBuf::from(val));
            }
            "--input" => {
                i += 1;
                let Some(val) = args.get(i).filter(|s| !s.starts_with("--")) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                input = Some(PathBuf::from(val));
            }
            "--playbook" => {
                i += 1;
                let Some(val) = args.get(i).filter(|s| !s.starts_with("--")) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                playbook = Some(PathBuf::from(val));
            }
            "--source-kind" => {
                i += 1;
                source_kind_override = match args.get(i).map(String::as_str) {
                    Some("synthetic") => Some(EvalSourceKind::SyntheticFixture),
                    Some("real") => Some(EvalSourceKind::RealEvalSet),
                    _ => {
                        eprintln!("invalid --source-kind (expected synthetic|real)");
                        return 2;
                    }
                };
            }
            "--endpoint" => {
                i += 1;
                let Some(val) = args.get(i).filter(|s| !s.starts_with("--")) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                endpoint = Some(val.clone());
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(root_raw) = root else {
        eprintln!("{USAGE}");
        return 2;
    };
    let root_path = match validate_eval_root(&root_raw) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("[eval] {err}");
            return 2;
        }
    };

    let mut corpus: GauntletCorpus = if let Some(input_path) = input {
        if crate::install_root::check_runtime(&input_path, false).is_err() {
            eprintln!("[eval] input path under production root is refused");
            return 2;
        }
        let Ok(raw) = fs::read_to_string(&input_path) else {
            eprintln!("[eval] cannot read gauntlet input file");
            return 1;
        };
        match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("[eval] invalid gauntlet JSON: {err}");
                return 2;
            }
        }
    } else {
        let mut loaded = None;
        for rel in ["eval/eval-set.json", "eval/gauntlet.json"] {
            match super::read_optional_json_at(&root_path, "data", rel) {
                Ok(Some(v)) => {
                    loaded = Some(v);
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!("[eval] {err}");
                    return 1;
                }
            }
        }
        let Some(val) = loaded else {
            eprintln!("[eval] no gauntlet input found (pass --input or provide data/eval/eval-set.json)");
            return 2;
        };
        match serde_json::from_value(val) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("[eval] invalid gauntlet input: {err}");
                return 2;
            }
        }
    };

    // RealEvalSet cannot be downgraded by CLI override.
    if let Some(kind) = source_kind_override {
        if corpus.source_kind == EvalSourceKind::RealEvalSet && kind != EvalSourceKind::RealEvalSet
        {
            eprintln!("[eval] cannot downgrade real_eval_set to synthetic_fixture");
            return 2;
        }
        corpus.source_kind = kind;
    }

    let playbook_text = if let Some(pb_path) = playbook {
        if crate::install_root::check_runtime(&pb_path, false).is_err() {
            eprintln!("[eval] playbook path under production root is refused");
            return 2;
        }
        match fs::read_to_string(&pb_path) {
            Ok(text) => Some(text),
            Err(_) => {
                eprintln!("[eval] cannot read playbook file");
                return 1;
            }
        }
    } else {
        None
    };

    match evaluate_corpus(
        &root_path,
        &corpus,
        endpoint.as_deref(),
        playbook_text.as_deref(),
    ) {
        Ok(report) => {
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| json!({"ok":true}).to_string())
                );
            } else {
                println!(
                    "gauntlet source={:?} plasticity={:.3} pre_block_interference={:.3} post_block_forgetting={:.3}",
                    report.source_kind,
                    report.plasticity,
                    report.pre_block_interference,
                    report.post_block_forgetting
                );
            }
            0
        }
        Err(err) => {
            eprintln!("[eval] {err}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-535-gauntlet-{label}-{}-{}",
            std::process::id(),
            crate::parity_clock::now_ms()
        )));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn gauntlet_computes_plasticity_pre_block_interference_and_post_block_forgetting() {
        let root = temp_root("metrics");
        let corpus = GauntletCorpus {
            source_kind: EvalSourceKind::SyntheticFixture,
            endpoint: None,
            playbook: None,
            block_playbooks: BTreeMap::new(),
            cases: vec![
                // private_owner: baseline 1.0 -> in_block 1.0 -> stage casual_group 1.0 -> stage task_oriented 0.0
                // => forgetting on private_owner = 1.0 - 0.0 = 1.0 (or 0.5 for 2 cases)
                GauntletCase {
                    id: "po-1".into(),
                    block: ConversationBlock::PrivateOwner,
                    prompt: "owner checkin".into(),
                    baseline_response: Some("好的，我记下了。".into()),
                    candidate_response: None,
                    baseline_pass: Some(true),
                    candidate_pass: None,
                    stage_passes: BTreeMap::from([
                        ("private_owner".into(), true),
                        ("casual_group".into(), true),
                        ("task_oriented".into(), false),
                    ]),
                    expected_keywords: vec![],
                    forbidden_terms: vec![],
                    max_chars: None,
                },
                GauntletCase {
                    id: "po-2".into(),
                    block: ConversationBlock::PrivateOwner,
                    prompt: "owner reminder".into(),
                    baseline_response: None,
                    candidate_response: None,
                    baseline_pass: Some(true),
                    candidate_pass: None,
                    stage_passes: BTreeMap::from([
                        ("private_owner".into(), true),
                        ("casual_group".into(), true),
                        ("task_oriented".into(), true),
                    ]),
                    expected_keywords: vec![],
                    forbidden_terms: vec![],
                    max_chars: None,
                },
                // casual_group: baseline 1.0 -> stage private_owner 0.0 (pre-block interference = 1.0) -> stage casual_group 1.0 -> stage task_oriented 1.0
                GauntletCase {
                    id: "cg-1".into(),
                    block: ConversationBlock::CasualGroup,
                    prompt: "group banter".into(),
                    baseline_response: None,
                    candidate_response: None,
                    baseline_pass: Some(true),
                    candidate_pass: None,
                    stage_passes: BTreeMap::from([
                        ("private_owner".into(), false),
                        ("casual_group".into(), true),
                        ("task_oriented".into(), true),
                    ]),
                    expected_keywords: vec![],
                    forbidden_terms: vec![],
                    max_chars: None,
                },
                // task_oriented: baseline 0.0 -> stage private_owner 0.0 -> stage casual_group 0.0 -> stage task_oriented 0.5 (1 of 2 pass)
                GauntletCase {
                    id: "to-1".into(),
                    block: ConversationBlock::TaskOriented,
                    prompt: "summarize spec".into(),
                    baseline_response: None,
                    candidate_response: None,
                    baseline_pass: Some(false),
                    candidate_pass: None,
                    stage_passes: BTreeMap::from([
                        ("private_owner".into(), false),
                        ("casual_group".into(), false),
                        ("task_oriented".into(), true),
                    ]),
                    expected_keywords: vec![],
                    forbidden_terms: vec![],
                    max_chars: None,
                },
                GauntletCase {
                    id: "to-2".into(),
                    block: ConversationBlock::TaskOriented,
                    prompt: "format checklist".into(),
                    baseline_response: None,
                    candidate_response: None,
                    baseline_pass: Some(false),
                    candidate_pass: None,
                    stage_passes: BTreeMap::from([
                        ("private_owner".into(), false),
                        ("casual_group".into(), false),
                        ("task_oriented".into(), false),
                    ]),
                    expected_keywords: vec![],
                    forbidden_terms: vec![],
                    max_chars: None,
                },
            ],
        };

        let report = evaluate_corpus(&root, &corpus, None, None).unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(report.blocks.len(), 3);
        // Diagonal pass rates: po=1.0, cg=1.0, to=0.5 -> plasticity = (1.0 + 1.0 + 0.5) / 3 = 0.8333...
        assert!(
            (report.plasticity - (2.5 / 3.0)).abs() < 1e-6,
            "plasticity={}",
            report.plasticity
        );
        // Pre-block interference: cg at stage 0 dropped 1.0 - 0.0 = 1.0; to at stages 0,1 had baseline 0.0 -> 0.0.
        // Across the 3 upper-triangle (t < b) pairs: (1.0 + 0.0 + 0.0) / 3 = 1/3
        assert!(
            (report.pre_block_interference - (1.0 / 3.0)).abs() < 1e-6,
            "pre_block_interference={}",
            report.pre_block_interference
        );
        // Post-block forgetting: po dropped from 1.0 to 0.5 (forgetting=0.5), cg stayed 1.0 (forgetting=0.0).
        // Mean over K-1=2 prior blocks = 0.25.
        assert!(
            (report.post_block_forgetting - 0.25).abs() < 1e-6,
            "post_block_forgetting={}",
            report.post_block_forgetting
        );
    }

    #[test]
    fn real_eval_set_refuses_non_loopback_and_https_endpoints() {
        let root = temp_root("egress");
        let corpus = GauntletCorpus {
            source_kind: EvalSourceKind::RealEvalSet,
            endpoint: None,
            playbook: None,
            block_playbooks: BTreeMap::new(),
            cases: vec![GauntletCase {
                id: "po-1".into(),
                block: ConversationBlock::PrivateOwner,
                prompt: "hello".into(),
                baseline_response: None,
                candidate_response: Some("hi".into()),
                baseline_pass: Some(true),
                candidate_pass: Some(true),
                stage_passes: BTreeMap::new(),
                expected_keywords: vec![],
                forbidden_terms: vec![],
                max_chars: None,
            }],
        };
        for bad_url in [
            "https://api.example.com/v1/chat/completions",
            "https://127.0.0.1:8080/v1/chat/completions",
            "http://example.com:8080/v1/chat/completions",
            "http://192.0.2.1:8080/v1/chat/completions",
            "http://192.168.1.5:8080/v1/chat/completions",
        ] {
            let err = evaluate_corpus(&root, &corpus, Some(bad_url), None)
                .expect_err(&format!("must refuse {bad_url}"));
            assert!(
                err.contains("loopback") || err.contains("http://") || err.contains("blocked"),
                "unexpected error for {bad_url}: {err}"
            );
        }
        for allowed in [
            "http://127.0.0.1:8080/v1/chat/completions",
            "http://localhost:8080/v1/chat/completions",
            "http://[::1]:8080/v1/chat/completions",
        ] {
            assert!(
                super::super::validate_local_endpoint(allowed).is_ok(),
                "strict loopback origin should be accepted: {allowed}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn real_eval_set_invokes_loopback_endpoint_and_scores_deterministically() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..9 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = json!({
                    "choices": [{"message": {"content": "收到，马上处理。"}}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let root = temp_root("loopback");
        let corpus = GauntletCorpus {
            source_kind: EvalSourceKind::RealEvalSet,
            endpoint: Some(format!("http://127.0.0.1:{port}/v1/chat/completions")),
            playbook: Some("保持简洁礼貌".into()),
            block_playbooks: BTreeMap::new(),
            cases: vec![
                GauntletCase {
                    id: "po".into(),
                    block: ConversationBlock::PrivateOwner,
                    prompt: "帮我记录一下".into(),
                    baseline_response: Some("好的".into()),
                    candidate_response: None,
                    baseline_pass: Some(true),
                    candidate_pass: None,
                    stage_passes: BTreeMap::new(),
                    expected_keywords: vec!["收到".into()],
                    forbidden_terms: vec!["错误".into()],
                    max_chars: Some(40),
                },
                GauntletCase {
                    id: "cg".into(),
                    block: ConversationBlock::CasualGroup,
                    prompt: "群里聊聊".into(),
                    baseline_response: Some("哈哈".into()),
                    candidate_response: None,
                    baseline_pass: Some(true),
                    candidate_pass: None,
                    stage_passes: BTreeMap::new(),
                    expected_keywords: vec!["收到".into()],
                    forbidden_terms: vec![],
                    max_chars: Some(40),
                },
                GauntletCase {
                    id: "to".into(),
                    block: ConversationBlock::TaskOriented,
                    prompt: "总结任务".into(),
                    baseline_response: Some("".into()),
                    candidate_response: None,
                    baseline_pass: Some(false),
                    candidate_pass: None,
                    stage_passes: BTreeMap::new(),
                    expected_keywords: vec!["处理".into()],
                    forbidden_terms: vec![],
                    max_chars: Some(40),
                },
            ],
        };

        let report = evaluate_corpus(&root, &corpus, None, None).unwrap();
        let _ = server.join();
        let _ = fs::remove_dir_all(&root);

        assert!((report.plasticity - 1.0).abs() < 1e-6);
        assert!((report.pre_block_interference - 0.0).abs() < 1e-6);
        assert!((report.post_block_forgetting - 0.0).abs() < 1e-6);
    }

    #[test]
    fn gauntlet_loopback_endpoint_scrubs_secrets_and_blacklist() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let cap_bg = std::sync::Arc::clone(&captured);
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                cap_bg
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
                let body = json!({
                    "choices": [{"message": {"content": "收到"}}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let root = temp_root("scrub-gauntlet");
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "fixture-gauntlet-console-secret",
                "harness": {"apiKey": "fixture-gauntlet-harness-secret"},
                "socialV2": {"context": {"stripFromModelText": ["BLACKLISTED_GAUNTLET"]}}
            })
            .to_string(),
        )
        .unwrap();

        let corpus = GauntletCorpus {
            source_kind: EvalSourceKind::RealEvalSet,
            endpoint: Some(format!("http://127.0.0.1:{port}/v1/chat/completions")),
            playbook: Some("保持礼貌 BLACKLISTED_GAUNTLET".into()),
            block_playbooks: BTreeMap::new(),
            cases: vec![GauntletCase {
                id: "po".into(),
                block: ConversationBlock::PrivateOwner,
                prompt: "测试 fixture-gauntlet-harness-secret 和 BLACKLISTED_GAUNTLET".into(),
                baseline_response: None,
                candidate_response: None,
                baseline_pass: Some(true),
                candidate_pass: None,
                stage_passes: BTreeMap::new(),
                expected_keywords: vec!["收到".into()],
                forbidden_terms: vec![],
                max_chars: None,
            }],
        };

        let _ = evaluate_corpus(&root, &corpus, None, None).unwrap();
        let _ = server.join();
        let _ = fs::remove_dir_all(&root);

        let sent = captured.lock().unwrap().clone();
        assert!(
            !sent.contains("BLACKLISTED_GAUNTLET"),
            "gauntlet leaked blacklisted literal: {sent}"
        );
        assert!(
            !sent.contains("fixture-gauntlet-harness-secret")
                && !sent.contains("fixture-gauntlet-console-secret"),
            "gauntlet leaked secret: {sent}"
        );
    }
}
