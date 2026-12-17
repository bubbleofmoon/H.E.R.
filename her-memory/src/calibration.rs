//! Offline Gate 2 two-tier dense calibration, durable freeze receipt, and disjoint 80% regression
//! verifier (`#584` Gate 2, `#601`).
//!
//! Uses the shared production ranking paths (`sparse_recall_candidates`, `rank_cached`,
//! `dense_only_admits`, `fuse_two_tier_recall`) and shared `Gate2Thresholds` schema.
//! Never reads or scores private `#59` turns and never enables dense recall by default (`#564`).

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::super::{
    self as memory, load_gate2_thresholds_json, Gate2Thresholds, Hit, MemoryInput, RecallConfig,
    FUSION_DEPTH, RECALL_MAX_ITEMS,
};
use super::{
    encode_one, encode_query, guarded, pending_rows, publish, rank_cached, register_sqlite_vec,
    LocalModel, BACKFILL_BATCH, MULTILINGUAL_E5_SMALL,
};

const CONVERSATION: &str = "group:101";
const PUBLIC_FILE_NAME: &str = "longmemeval_s_cleaned.json";
const PUBLIC_SHA256_B64: &str = "1vIeqdYKDVbzSgW2CceciKRR0q4DWXgh6j1alnjDpEI=";
const PUBLIC_CAL_ID_SHA256_B64: &str = "VwgsAUQDBTAJaPBURgGUknx/RTRqSmtEuB+ke6Ouec4=";
const PUBLIC_REG_ID_SHA256_B64: &str = "5Lo91f7g9jjDmca/XwdInnBbCaaXBVTjOqSXYbUzsJM=";
const ZH_REPLACEMENT_SHA256_B64: &str = "/rKneibJ/wHlmdm5UOaTgoipVjZgKZbhd+iWGGggTTs=";
const SCORER_POLICY_ID: &str = "two-tier-rrf-v1:max_distance=0.18,k=60,sw=1,dw=1,depth=20,cap=5";
const DEFAULT_THRESHOLDS_JSON: &str =
    include_str!("../../her/tests/fixtures/eval/slice1a-thresholds.json");
const REPLACEMENT_NOTICE: &str = "zh-replacement-v1.json is an owner-approved synthetic replacement for the missing #579 Chinese development suite; results are not paired with the original suite.";
const REGRESSION_NOTICE: &str = "The 80% LongMemEval split is a reproducible offline regression check, never unseen evaluation data; private #59 Gate 3 and #564 opt-in promotion remain separate.";

const GRID_D_MAX_MILLI: u16 = 180;
const GRID_G_MIN_MILLI: u16 = 1;
const GRID_G_MAX_MILLI: u16 = 180;
const GRID_CELL_COUNT: usize = 32_580;

const DEV_CLAIM_FILE: &str = "development.claim";
const DEV_GRID_FILE: &str = "development-grid.json";
const DEV_TIMINGS_FILE: &str = "development-timings.json";
const DEV_RECEIPT_FILE: &str = "development-receipt.json";
const REG_CLAIM_FILE: &str = "regression.claim";
const REG_TIMINGS_FILE: &str = "regression-timings.json";
const REG_REPORT_FILE: &str = "gate2-report.json";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

type GridCellTuple = (u16, u16, f64, usize, usize, usize);

#[derive(Debug, Clone, Deserialize)]
struct Case {
    question_id: String,
    question: String,
    haystack_session_ids: Vec<String>,
    haystack_sessions: Vec<Vec<Turn>>,
    answer_session_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Turn {
    content: String,
}

impl Case {
    fn abstains(&self) -> bool {
        self.question_id.ends_with("_abs")
    }
}

struct PublicSplits {
    cal: [Vec<Case>; 2],
    reg: [Vec<Case>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GridRankKey {
    misses: usize,
    cal_units_60: Reverse<u64>,
    zh_hits: Reverse<usize>,
    zh_neg_fp: usize,
    cal_abstention_fp: usize,
    d_milli: u16,
    g_milli: Reverse<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaseScore {
    units_60: u64,
    abstention_fp: bool,
    exact_hit: bool,
}

#[derive(Debug, Clone, Copy)]
enum CaseGridBehavior {
    Fixed(CaseScore),
    Gated {
        d1: f64,
        d2: Option<f64>,
        rejected: CaseScore,
        admitted: CaseScore,
    },
}

impl CaseGridBehavior {
    fn score_at(self, d_max: f64, g_min: f64) -> CaseScore {
        match self {
            CaseGridBehavior::Fixed(score) => score,
            CaseGridBehavior::Gated {
                d1,
                d2,
                rejected,
                admitted,
            } => {
                if memory::dense_only_admits(
                    d1,
                    d2,
                    MULTILINGUAL_E5_SMALL.max_distance,
                    d_max,
                    g_min,
                ) {
                    admitted
                } else {
                    rejected
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ObservedCase {
    abstains: bool,
    sparse: CaseScore,
    behavior: CaseGridBehavior,
    timing_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExactRecall {
    units_60: u64,
    den_60: u64,
    answerable: usize,
    abstentions: usize,
    abstention_fp: usize,
}

impl ExactRecall {
    fn mean_f64(self) -> f64 {
        if self.den_60 == 0 {
            0.0
        } else {
            self.units_60 as f64 / self.den_60 as f64
        }
    }

    fn gain_pp_f64(self, baseline: Self) -> f64 {
        (self.mean_f64() - baseline.mean_f64()) * 100.0
    }

    fn meets_gain_pp(self, baseline: Self, min_gain_pp: f64) -> bool {
        if self.den_60 == 0 || self.den_60 != baseline.den_60 || self.units_60 < baseline.units_60 {
            return false;
        }
        let delta = u128::from(self.units_60 - baseline.units_60);
        let den = u128::from(self.den_60);
        if min_gain_pp.to_bits() == 2.0f64.to_bits() {
            delta * 100 >= den * 2
        } else {
            (delta as f64) * 100.0 >= (den as f64) * min_gain_pp
        }
    }
}

#[derive(Debug, Clone)]
struct GridRow {
    d_milli: u16,
    g_milli: u16,
    cal_units_60: u64,
    cal_den_60: u64,
    cal_mean: f64,
    cal_abstention_fp: usize,
    zh_hits: usize,
    zh_neg_fp: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevelopmentGridFile {
    schema_version: u32,
    cal_answerable: usize,
    cal_den_60: u64,
    cal_abstentions: usize,
    zh_answerable: usize,
    zh_negatives: usize,
    sparse_cal_abstention_fp: usize,
    /// `[d_milli, g_milli, cal_mean_f64, cal_abstention_fp, zh_hits, zh_neg_fp]` per cell.
    cells: Vec<GridCellTuple>,
    cal_units_60: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimingsFile {
    schema_version: u32,
    phase: String,
    expected_queries: usize,
    ineligible_queries: usize,
    p95_ns: u64,
    p95_index_1based: usize,
    timings_ns: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunIdentities {
    model_id: String,
    model_revision: String,
    model_fingerprint_b64: String,
    model_intra_threads: usize,
    model_max_length: usize,
    ort_dylib_sha256_b64: String,
    ort_runtime_version: String,
    scorer_policy_id: String,
    scorer_code_sha256_b64: String,
    thresholds_sha256_b64: String,
    thresholds: Gate2Thresholds,
    public_dataset_sha256_b64: String,
    cal_split_id_sha256_b64: String,
    reg_split_id_sha256_b64: String,
    zh_replacement_sha256_b64: String,
    platform_os: String,
    platform_arch: String,
}

struct IdentityInputs<'a> {
    model_fingerprint: &'a [u8; 32],
    ort_dylib_sha256_b64: &'a str,
    ort_runtime_version: &'a str,
    thresholds_raw: &'a str,
    thresholds: Gate2Thresholds,
    public_sha256_b64: &'a str,
    cal_split_sha256_b64: &'a str,
    reg_split_sha256_b64: &'a str,
    zh_sha256_b64: &'a str,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SparseDevelopmentSummary {
    public_cal: ExactRecall,
    public_cal_mean: f64,
    zh_answerable: usize,
    zh_hits: usize,
    zh_negatives: usize,
    zh_neg_fp: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SelectedTuple {
    dense_only_max_distance_milli: u16,
    dense_only_min_gap_milli: u16,
    dense_only_max_distance: f64,
    dense_only_min_gap: f64,
    cal_units_60: u64,
    cal_den_60: u64,
    cal_mean: f64,
    cal_abstention_fp: usize,
    zh_hits: usize,
    zh_neg_fp: usize,
    misses: usize,
    diagnostic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhaseTimingSummary {
    query_count: usize,
    ineligible_queries: usize,
    p95_ns: u64,
    p95_index_1based: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevelopmentReceiptBody {
    schema_version: u32,
    replacement_notice: String,
    identities: RunIdentities,
    sparse_baseline: SparseDevelopmentSummary,
    selected: SelectedTuple,
    timing: PhaseTimingSummary,
    grid_sha256_b64: String,
    timings_sha256_b64: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevelopmentReceipt {
    #[serde(flatten)]
    body: DevelopmentReceiptBody,
    receipt_sha256_b64: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Gate2Checks {
    development_passed: bool,
    regression_recall_gain_passed: bool,
    regression_abstention_passed: bool,
    zh_paraphrase_recall_passed: bool,
    zh_hard_negative_fp_passed: bool,
    cpu_p95_passed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Gate2Report {
    schema_version: u32,
    replacement_notice: String,
    regression_notice: String,
    passed: bool,
    diagnostic: bool,
    opt_in_preserved: bool,
    dense_default_promoted: bool,
    development_receipt_sha256_b64: String,
    selected: SelectedTuple,
    thresholds: Gate2Thresholds,
    regression_sparse: ExactRecall,
    regression_sparse_mean: f64,
    regression_hybrid: ExactRecall,
    regression_hybrid_mean: f64,
    regression_recall_gain_pp: f64,
    regression_extra_abstention_fp: isize,
    development_timing: PhaseTimingSummary,
    regression_timing: PhaseTimingSummary,
    combined_timing: PhaseTimingSummary,
    checks: Gate2Checks,
    failed_criteria: Vec<String>,
}

fn sha256_b64(bytes: &[u8]) -> String {
    STANDARD.encode(Sha256::digest(bytes))
}

fn scorer_code_sha256_b64() -> String {
    let mut hash = Sha256::new();
    for (name, bytes) in [
        ("lib.rs", include_bytes!("lib.rs").as_slice()),
        ("dense.rs", include_bytes!("dense.rs").as_slice()),
        ("dense/spec.rs", include_bytes!("dense/spec.rs").as_slice()),
        ("gate2.rs", include_bytes!("gate2.rs").as_slice()),
        (
            "calibration.rs",
            include_bytes!("calibration.rs").as_slice(),
        ),
    ] {
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    STANDARD.encode(hash.finalize())
}

fn split_id_digest(answerable: &[Case], abstentions: &[Case]) -> String {
    let mut buf = String::new();
    for case in answerable.iter().chain(abstentions.iter()) {
        buf.push_str(&case.question_id);
        buf.push('\n');
    }
    sha256_b64(buf.as_bytes())
}

fn nearest_rank_p95_ns(samples: &[u64]) -> Result<(u64, usize), String> {
    if samples.is_empty() {
        return Err("missing query timing samples".to_string());
    }
    if samples.contains(&0) {
        return Err("invalid zero-nanosecond query timing sample".to_string());
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx_1based = (95 * sorted.len()).div_ceil(100);
    Ok((sorted[idx_1based - 1], idx_1based))
}

fn normalize_canonical_path_str(raw: &str) -> Result<String, String> {
    let slash = raw.replace('\\', "/");
    let lower = slash.to_ascii_lowercase();
    if lower.starts_with("//?/unc/") || lower.starts_with("//./") {
        return Err(format!("refusing UNC or device output path: {raw}"));
    }
    let stripped = lower.strip_prefix("//?/").unwrap_or(&lower);
    if stripped.starts_with("//") {
        return Err(format!("refusing UNC network output path: {raw}"));
    }
    let leading_slash = stripped.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("refusing parent-traversal output path: {raw}"));
        }
        segments.push(seg);
    }
    let joined = segments.join("/");
    if leading_slash {
        Ok(format!("/{joined}"))
    } else {
        Ok(joined)
    }
}

fn validate_canonical_output_path(
    canonical_raw: &str,
    repo_root_canonical: &str,
) -> Result<(), String> {
    let norm = normalize_canonical_path_str(canonical_raw)?;
    if norm.is_empty() {
        return Err("empty output path".to_string());
    }
    let repo_norm = normalize_canonical_path_str(repo_root_canonical)?;
    if repo_norm.is_empty() || norm == repo_norm || norm.starts_with(&format!("{repo_norm}/")) {
        return Err(
            "refusing output directory inside or without a verified checkout boundary".into(),
        );
    }
    for forbidden in [
        "c:/qqbot",      // layout-literal: forbid output under the production install
        "c:/qqbot-rust", // layout-literal: forbid output under the retired Rust install
        "c:/her-orch/relay",
        "c:/qqbot-legacy", // layout-literal: forbid output under the legacy install
        "c:/qqbot-archive", // layout-literal: forbid output under the archived install
        "c:/qqbot-bak",    // layout-literal: forbid output under the install backup
    ] {
        if norm == forbidden || norm.starts_with(&format!("{forbidden}/")) {
            return Err(format!("refusing protected output path: {canonical_raw}"));
        }
    }
    for segment in norm.split('/') {
        if matches!(
            segment,
            "qqbot" | "qqbot-rust" | "qqbot-old" | "qqbot-backup" | ".dsh" // layout-literal: forbidden output segments
        ) {
            return Err(format!(
                "refusing protected production/legacy segment in output path: {canonical_raw}"
            ));
        }
    }
    Ok(())
}

fn verified_checkout(checkout: Option<&Path>) -> Result<PathBuf, String> {
    let dir = checkout.ok_or("missing repository checkout")?;
    let canonical =
        fs::canonicalize(dir).map_err(|e| format!("cannot verify the repository checkout: {e}"))?;
    if !fs::metadata(&canonical)
        .map_err(|e| format!("cannot inspect the repository checkout: {e}"))?
        .is_dir()
    {
        return Err("repository checkout is not a directory".into());
    }
    Ok(canonical)
}

fn is_plain_dir(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir() && !meta.file_type().is_symlink()
}

fn check_output_components(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("output must use an absolute path without parent traversal".into());
    }
    for part in dir.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = fs::symlink_metadata(part)
            .map_err(|e| format!("cannot inspect output directory: {e}"))?;
        if !is_plain_dir(&meta) {
            return Err("output must use ordinary directories without redirects".into());
        }
    }
    memory::check_evidence_destination(dir).map_err(str::to_string)
}

fn resolve_existing_output_dir(dir: &Path) -> Result<PathBuf, String> {
    check_output_components(dir)?;
    let canonical =
        fs::canonicalize(dir).map_err(|e| format!("failed to canonicalize output dir: {e}"))?;
    let repo = verified_checkout(Path::new(env!("CARGO_MANIFEST_DIR")).parent())?;
    validate_canonical_output_path(&canonical.to_string_lossy(), &repo.to_string_lossy())?;
    Ok(canonical)
}

thread_local! {
    static FAIL_DIRECTORY_SYNC: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// File sync alone cannot persist a new directory entry on Unix. A failure
/// leaves the exclusive claim in place and prevents any subsequent scoring.
fn sync_evidence_directory(dir: &Path) -> Result<(), String> {
    if FAIL_DIRECTORY_SYNC.with(|slot| slot.borrow().as_deref() == Some(dir)) {
        return Err("synthetic directory sync failure".into());
    }
    #[cfg(unix)]
    fs::File::open(dir)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("cannot sync evidence directory: {error}"))?;
    Ok(())
}

fn claim_phase_file(dir: &Path, claim_name: &str, blocked: &[&str]) -> Result<(), String> {
    for &existing in blocked {
        let p = dir.join(existing);
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(format!(
                    "refusing overwrite/repeat: {existing} already exists in {}",
                    dir.display()
                ))
            }
            Err(e) => return Err(format!("cannot verify prior phase artifacts: {e}")),
        }
    }
    check_output_components(dir)?;
    let claim_path = dir.join(claim_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&claim_path)
        .map_err(|e| format!("failed to claim {claim_name}: {e}"))?;
    writeln!(file, "pid={}", std::process::id())
        .map_err(|e| format!("failed to write {claim_name}: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync {claim_name}: {e}"))?;
    sync_evidence_directory(dir)
}

fn write_new_durable_json<T: Serialize>(
    dir: &Path,
    file_name: &str,
    value: &T,
) -> Result<String, String> {
    let target = dir.join(file_name);
    match fs::symlink_metadata(&target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(format!(
                "refusing to overwrite existing durable artifact: {file_name}"
            ))
        }
        Err(error) => return Err(format!("cannot verify durable destination: {error}")),
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("serialize {file_name} failed: {e}"))?;
    let hash = sha256_b64(&bytes);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    check_output_components(dir)?;
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create temp {file_name} failed: {e}"))?;
        file.write_all(&bytes)
            .map_err(|e| format!("write temp {file_name} failed: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync temp {file_name} failed: {e}"))?;
    }
    check_output_components(dir)?;
    let link_res = fs::hard_link(&tmp, &target);
    fs::remove_file(&tmp).map_err(|error| format!("remove staged {file_name}: {error}"))?;
    link_res.map_err(|e| format!("publish {file_name} without overwrite failed: {e}"))?;
    sync_evidence_directory(dir)?;
    Ok(hash)
}

fn score_hits(case: &Case, hits: &[Hit]) -> Result<CaseScore, String> {
    if case.abstains() {
        return Ok(CaseScore {
            units_60: 0,
            abstention_fp: !hits.is_empty(),
            exact_hit: false,
        });
    }
    let gold: HashSet<&str> = case.answer_session_ids.iter().map(String::as_str).collect();
    if gold.is_empty() || 60 % gold.len() != 0 {
        return Err(format!(
            "unsupported gold count {} in case {}",
            gold.len(),
            case.question_id
        ));
    }
    let mut recalled: HashSet<&str> = HashSet::new();
    for hit in hits {
        let idx = usize::try_from(hit.id - 1)
            .map_err(|_| format!("invalid hit row id {} in case {}", hit.id, case.question_id))?;
        let sid = case
            .haystack_session_ids
            .get(idx)
            .ok_or_else(|| format!("hit id {} out of range in {}", hit.id, case.question_id))?;
        recalled.insert(sid.as_str());
    }
    let matched = gold.intersection(&recalled).count() as u64;
    let units_60 = matched * (60 / gold.len() as u64);
    Ok(CaseScore {
        units_60,
        abstention_fp: false,
        exact_hit: gold.len() == 1 && matched == 1,
    })
}

fn validate_case_shape(case: &Case, allow_duplicate_distractors: bool) -> Result<usize, String> {
    if case.question.trim().is_empty() {
        return Err(format!("empty question in {}", case.question_id));
    }
    if case.haystack_session_ids.is_empty()
        || case.haystack_session_ids.len() != case.haystack_sessions.len()
    {
        return Err(format!("invalid haystack shape in {}", case.question_id));
    }
    for session in &case.haystack_sessions {
        if !session.iter().any(|t| !t.content.trim().is_empty()) {
            return Err(format!("empty session in {}", case.question_id));
        }
    }
    let label_set: HashSet<&str> = case.answer_session_ids.iter().map(String::as_str).collect();
    if label_set.len() != case.answer_session_ids.len() {
        return Err(format!("duplicate answer labels in {}", case.question_id));
    }
    let candidate_set: HashSet<&str> = case
        .haystack_session_ids
        .iter()
        .map(String::as_str)
        .collect();
    if !case.abstains() {
        if label_set.is_empty() || label_set.len() > 6 || 60 % label_set.len() != 0 {
            return Err(format!(
                "invalid answerable label count in {}",
                case.question_id
            ));
        }
        if !label_set.is_subset(&candidate_set) {
            return Err(format!(
                "answer label missing from candidates in {}",
                case.question_id
            ));
        }
    }
    let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, sid) in case.haystack_session_ids.iter().enumerate() {
        by_id.entry(sid.as_str()).or_default().push(idx);
    }
    let mut duplicates = 0usize;
    for (sid, positions) in by_id {
        if positions.len() > 1 {
            if !allow_duplicate_distractors {
                return Err(format!(
                    "unexpected duplicate session id in {}",
                    case.question_id
                ));
            }
            if positions.len() != 2 || label_set.contains(sid) {
                return Err(format!(
                    "invalid duplicate distractor shape in {}",
                    case.question_id
                ));
            }
            let first: Vec<&str> = case.haystack_sessions[positions[0]]
                .iter()
                .map(|t| t.content.as_str())
                .collect();
            let second: Vec<&str> = case.haystack_sessions[positions[1]]
                .iter()
                .map(|t| t.content.as_str())
                .collect();
            if first != second {
                return Err(format!(
                    "duplicate distractor turns diverge in {}",
                    case.question_id
                ));
            }
            duplicates += positions.len() - 1;
        }
    }
    Ok(duplicates)
}

fn validate_and_split_pinned_public(bytes: &[u8]) -> Result<PublicSplits, String> {
    if sha256_b64(bytes) != PUBLIC_SHA256_B64 {
        return Err("pinned LongMemEval SHA-256 mismatch".to_string());
    }
    let mut cases: Vec<Case> =
        serde_json::from_slice(bytes).map_err(|e| format!("parse LongMemEval failed: {e}"))?;
    let mut seen_ids = HashSet::with_capacity(cases.len());
    let mut total_dups = 0usize;
    for case in &cases {
        if !seen_ids.insert(case.question_id.as_str()) {
            return Err(format!(
                "duplicate public question_id: {}",
                case.question_id
            ));
        }
        total_dups += validate_case_shape(case, true)?;
    }
    if cases.len() != 500 || total_dups != 13 {
        return Err(format!(
            "unexpected public dataset shape: cases={} duplicate_distractors={total_dups}",
            cases.len()
        ));
    }
    cases.sort_by_cached_key(|c| (c.abstains(), Sha256::digest(c.question_id.as_bytes())));
    let split = cases.partition_point(|c| !c.abstains());
    let abstentions = cases.split_off(split);
    let answerable = cases;
    if (answerable.len(), abstentions.len()) != (470, 30) {
        return Err(format!(
            "unexpected public strata counts: ({}, {})",
            answerable.len(),
            abstentions.len()
        ));
    }
    let mut cal = [Vec::new(), Vec::new()];
    let mut reg = [Vec::new(), Vec::new()];
    for (stratum, list) in [answerable, abstentions].into_iter().enumerate() {
        for (idx, case) in list.into_iter().enumerate() {
            if idx % 5 == 0 {
                cal[stratum].push(case);
            } else {
                reg[stratum].push(case);
            }
        }
    }
    if (cal[0].len(), cal[1].len()) != (94, 6) || (reg[0].len(), reg[1].len()) != (376, 24) {
        return Err("public stratified split counts mismatch".to_string());
    }
    if split_id_digest(&cal[0], &cal[1]) != PUBLIC_CAL_ID_SHA256_B64 {
        return Err("public calibration split ID digest mismatch".to_string());
    }
    if split_id_digest(&reg[0], &reg[1]) != PUBLIC_REG_ID_SHA256_B64 {
        return Err("public regression split ID digest mismatch".to_string());
    }
    Ok(PublicSplits { cal, reg })
}

fn count_shared_query_passage_terms(case: &Case) -> usize {
    let query: String = case.question.chars().take(200).collect();
    let q_terms: HashSet<String> = memory::recall_term_spans(&query)
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    let mut shared = 0usize;
    for session in &case.haystack_sessions {
        let passage = session
            .iter()
            .map(|t| t.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let p_terms: HashSet<String> = memory::segment(&passage)
            .into_iter()
            .filter_map(|tok| memory::recall_term(&tok))
            .collect();
        shared += q_terms.intersection(&p_terms).count();
    }
    shared
}

fn validate_pinned_zh_replacement(bytes: &[u8]) -> Result<Vec<Case>, String> {
    if sha256_b64(bytes) != ZH_REPLACEMENT_SHA256_B64 {
        return Err("pinned synthetic Chinese replacement SHA-256 mismatch".to_string());
    }
    let cases: Vec<Case> =
        serde_json::from_slice(bytes).map_err(|e| format!("parse zh replacement failed: {e}"))?;
    let mut seen_ids = HashSet::with_capacity(cases.len());
    let mut answerable = 0usize;
    let mut negatives = 0usize;
    let mut unique_items = 0usize;
    let mut gold_positions = BTreeMap::<usize, usize>::new();
    for case in &cases {
        if !seen_ids.insert(case.question_id.as_str()) {
            return Err(format!("duplicate zh question_id: {}", case.question_id));
        }
        validate_case_shape(case, false)?;
        if case.haystack_session_ids.len() != 4 {
            return Err(format!(
                "zh replacement case {} must have 4 candidates",
                case.question_id
            ));
        }
        unique_items += case.haystack_session_ids.len();
        if count_shared_query_passage_terms(case) != 0 {
            return Err(format!(
                "zh replacement case {} unexpectedly shares query/passage recall terms",
                case.question_id
            ));
        }
        if case.abstains() {
            if !case.answer_session_ids.is_empty() {
                return Err(format!(
                    "zh replacement abstention {} must have empty labels",
                    case.question_id
                ));
            }
            negatives += 1;
        } else {
            if case.answer_session_ids.len() != 1 {
                return Err(format!(
                    "zh replacement answerable {} must have exactly 1 gold label",
                    case.question_id
                ));
            }
            let pos = case
                .haystack_session_ids
                .iter()
                .position(|id| id == &case.answer_session_ids[0])
                .ok_or_else(|| format!("missing gold position in {}", case.question_id))?;
            *gold_positions.entry(pos).or_default() += 1;
            answerable += 1;
        }
    }
    if (answerable, negatives, unique_items) != (20, 4, 96) {
        return Err(format!(
            "unexpected zh replacement counts: answerable={answerable} negatives={negatives} items={unique_items}"
        ));
    }
    for pos in 0..4 {
        if gold_positions.get(&pos).copied().unwrap_or(0) != 5 {
            return Err(format!(
                "unexpected zh replacement gold position counts: {gold_positions:?}"
            ));
        }
    }
    Ok(cases)
}

fn prepare_case_store(case: &Case) -> Result<memory::MemoryStore, String> {
    let conn = Connection::open_in_memory().map_err(|e| format!("open memory db: {e}"))?;
    memory::atomic(&conn, memory::migrate).map_err(|e| format!("migrate memory db: {e}"))?;
    for session in &case.haystack_sessions {
        let content = session
            .iter()
            .map(|turn| turn.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        memory::write_memory(
            &conn,
            &MemoryInput {
                owner_type: "session",
                owner_id: CONVERSATION,
                scope: "group",
                kind: "fact",
                subject: None,
                content: &content,
                tags: None,
                source: "longmemeval",
                importance: 0.5,
            },
        )
        .map_err(|e| format!("index case session: {e}"))?;
    }
    conn.execute("UPDATE memory SET created_at = 0", [])
        .map_err(|e| format!("fix session timestamp: {e}"))?;
    Ok(memory::MemoryStore::from_connection(conn, None))
}

struct CollectedRankings {
    sparse_baseline: Vec<Hit>,
    eligible_channels: Option<(memory::SparseRecall, Vec<memory::DenseCandidate>, u64)>,
}

/// Collects scoped sparse and dense rankings using production paths without computing gold scores.
fn collect_case_rankings(
    case: &Case,
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
) -> Result<CollectedRankings, String> {
    let store = prepare_case_store(case)?;
    let reader = store.for_reader(CONVERSATION);
    let query: String = case.question.chars().take(200).collect();
    let base_cfg = RecallConfig {
        reference_now_ms: Some(0),
        ..RecallConfig::default()
    };

    let sparse_baseline = memory::recall_with_config(
        &reader,
        &query,
        None,
        None,
        RECALL_MAX_ITEMS,
        &[],
        &base_cfg,
    )
    .map_err(|e| format!("sparse baseline recall: {e}"))?;

    if query.chars().filter(|&c| memory::recall_counts(c)).count() < memory::RECALL_MIN_SHARED_CHARS
    {
        return Ok(CollectedRankings {
            sparse_baseline,
            eligible_channels: None,
        });
    }

    register_sqlite_vec(reader.conn).map_err(|e| format!("register sqlite-vec: {e}"))?;
    let incarnation =
        memory::db_incarnation(reader.conn).map_err(|e| format!("read incarnation: {e}"))?;
    for _ in case.haystack_sessions.chunks(BACKFILL_BATCH) {
        let pending = pending_rows(
            &reader,
            model_fingerprint,
            MULTILINGUAL_E5_SMALL.vector_bytes(),
        )
        .map_err(|e| format!("select pending passages: {e}"))?;
        if pending.is_empty() {
            break;
        }
        let vectors = pending
            .iter()
            .map(|row| {
                encode_one(
                    &MULTILINGUAL_E5_SMALL,
                    embed,
                    row.text(&MULTILINGUAL_E5_SMALL),
                )
                .ok_or_else(|| format!("passage embedding failed for {}", case.question_id))
            })
            .collect::<Result<Vec<_>, _>>()?;
        publish(
            &reader,
            &incarnation,
            model_fingerprint,
            MULTILINGUAL_E5_SMALL.vector_bytes(),
            &pending,
            vectors,
        )
        .map_err(|e| format!("publish passage vectors: {e}"))?;
    }

    let started = Instant::now();
    let query_vec = encode_query(&MULTILINGUAL_E5_SMALL, embed, &query)
        .ok_or_else(|| format!("query embedding failed for {}", case.question_id))?;
    let timing_ns = started.elapsed().as_nanos().clamp(1, u64::MAX as u128) as u64;

    let dense = rank_cached(
        &reader,
        &query_vec,
        "",
        FUSION_DEPTH.max(2),
        model_fingerprint,
        &base_cfg,
        None,
    )
    .ok_or_else(|| format!("dense ranking failed for {}", case.question_id))?;
    let sparse = memory::sparse_recall_candidates(
        &reader,
        &query,
        "",
        RECALL_MAX_ITEMS,
        Some(FUSION_DEPTH),
        &base_cfg,
    )
    .map_err(|e| format!("sparse candidate recall failed: {e}"))?;

    Ok(CollectedRankings {
        sparse_baseline,
        eligible_channels: Some((sparse, dense, timing_ns)),
    })
}

fn observe_case_for_grid(
    case: &Case,
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
) -> Result<ObservedCase, String> {
    let collected = collect_case_rankings(case, model_fingerprint, embed)?;
    let sparse_score = score_hits(case, &collected.sparse_baseline)?;
    let Some((sparse, dense, timing_ns)) = collected.eligible_channels else {
        return Ok(ObservedCase {
            abstains: case.abstains(),
            sparse: sparse_score,
            behavior: CaseGridBehavior::Fixed(sparse_score),
            timing_ns: None,
        });
    };

    let base_cfg = RecallConfig {
        reference_now_ms: Some(0),
        ..RecallConfig::default()
    };
    let rrf_dense_len = dense.len().min(base_cfg.fusion_depth);
    let has_overlap = dense[..rrf_dense_len]
        .iter()
        .any(|c| sparse.fusion.iter().any(|s| s.id == c.hit.id));
    let behavior = if dense.is_empty() || has_overlap {
        let fixed_hits = memory::fuse_two_tier_recall(
            sparse.fallback,
            sparse.fusion,
            dense,
            RECALL_MAX_ITEMS,
            &base_cfg,
        );
        CaseGridBehavior::Fixed(score_hits(case, &fixed_hits)?)
    } else {
        let d1 = dense[0].distance;
        let d2 = dense.get(1).map(|c| c.distance);
        let reject_cfg = RecallConfig {
            dense_only_max_distance: -1.0,
            ..base_cfg
        };
        let rejected_hits = memory::fuse_two_tier_recall(
            sparse.fallback.clone(),
            sparse.fusion.clone(),
            dense.clone(),
            RECALL_MAX_ITEMS,
            &reject_cfg,
        );
        let rejected = score_hits(case, &rejected_hits)?;
        if d2.is_some_and(|second| second <= d1) {
            CaseGridBehavior::Fixed(rejected)
        } else {
            let admit_cfg = RecallConfig {
                dense_only_max_distance: d1,
                dense_only_min_gap: d2.map_or(0.001, |second| (second - d1).max(f64::MIN_POSITIVE)),
                ..base_cfg
            };
            let admitted_hits = memory::fuse_two_tier_recall(
                sparse.fallback,
                sparse.fusion,
                dense,
                RECALL_MAX_ITEMS,
                &admit_cfg,
            );
            CaseGridBehavior::Gated {
                d1,
                d2,
                rejected,
                admitted: score_hits(case, &admitted_hits)?,
            }
        }
    };

    Ok(ObservedCase {
        abstains: case.abstains(),
        sparse: sparse_score,
        behavior,
        timing_ns: Some(timing_ns),
    })
}

/// Regression scores only sparse baseline and ONE frozen hybrid fusion (never hypothetical pairs).
fn observe_case_frozen(
    case: &Case,
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    frozen_cfg: &RecallConfig,
) -> Result<(CaseScore, CaseScore, Option<u64>), String> {
    let collected = collect_case_rankings(case, model_fingerprint, embed)?;
    let sparse_score = score_hits(case, &collected.sparse_baseline)?;
    let Some((sparse, dense, timing_ns)) = collected.eligible_channels else {
        return Ok((sparse_score, sparse_score, None));
    };
    let hybrid_hits = memory::fuse_two_tier_recall(
        sparse.fallback,
        sparse.fusion,
        dense,
        RECALL_MAX_ITEMS,
        frozen_cfg,
    );
    let hybrid_score = score_hits(case, &hybrid_hits)?;
    Ok((sparse_score, hybrid_score, Some(timing_ns)))
}

fn min_required_zh_hits(zh_answerable: usize, min_recall: f64) -> usize {
    if min_recall.to_bits() == 0.80f64.to_bits() {
        (zh_answerable * 4).div_ceil(5)
    } else {
        (zh_answerable as f64 * min_recall).ceil() as usize
    }
}

fn max_allowed_zh_neg_fp(zh_negatives: usize, max_fp_rate: f64) -> usize {
    if max_fp_rate.to_bits() == 0.25f64.to_bits() {
        zh_negatives / 4
    } else {
        (zh_negatives as f64 * max_fp_rate).floor() as usize
    }
}

fn select_best_grid_row(
    rows: &[GridRow],
    cal_abstentions: usize,
    sparse_cal_abs_fp: usize,
    zh_answerable: usize,
    zh_negatives: usize,
    thresholds: &Gate2Thresholds,
) -> Result<SelectedTuple, String> {
    if rows.len() != GRID_CELL_COUNT {
        return Err(format!(
            "incomplete development grid: expected {GRID_CELL_COUNT} cells, got {}",
            rows.len()
        ));
    }
    let min_zh_hits = min_required_zh_hits(zh_answerable, thresholds.min_zh_paraphrase_recall_at_5);
    let max_zh_neg_fp =
        max_allowed_zh_neg_fp(zh_negatives, thresholds.max_zh_hard_negative_fp_rate);
    let max_cal_abs_fp = sparse_cal_abs_fp + thresholds.max_longmemeval_extra_abstention_fp;

    let mut seen = HashSet::with_capacity(GRID_CELL_COUNT);
    let mut best: Option<(GridRankKey, &GridRow)> = None;

    for row in rows {
        if row.d_milli > GRID_D_MAX_MILLI
            || !(GRID_G_MIN_MILLI..=GRID_G_MAX_MILLI).contains(&row.g_milli)
        {
            return Err(format!(
                "out-of-range grid pair ({}, {})",
                row.d_milli, row.g_milli
            ));
        }
        if !seen.insert((row.d_milli, row.g_milli)) {
            return Err(format!(
                "duplicate grid pair ({}, {})",
                row.d_milli, row.g_milli
            ));
        }
        if row.cal_den_60 == 0
            || row.cal_units_60 > row.cal_den_60
            || row.cal_abstention_fp > cal_abstentions
            || row.zh_hits > zh_answerable
            || row.zh_neg_fp > zh_negatives
            || !row.cal_mean.is_finite()
            || !(0.0..=1.0).contains(&row.cal_mean)
            || (row.cal_mean - (row.cal_units_60 as f64 / row.cal_den_60 as f64)).abs() > 1e-12
        {
            return Err("invalid or inconsistent range in development grid".to_string());
        }
        let misses = min_zh_hits.saturating_sub(row.zh_hits)
            + row.zh_neg_fp.saturating_sub(max_zh_neg_fp)
            + row.cal_abstention_fp.saturating_sub(max_cal_abs_fp);
        let key = GridRankKey {
            misses,
            cal_units_60: Reverse(row.cal_units_60),
            zh_hits: Reverse(row.zh_hits),
            zh_neg_fp: row.zh_neg_fp,
            cal_abstention_fp: row.cal_abstention_fp,
            d_milli: row.d_milli,
            g_milli: Reverse(row.g_milli),
        };
        if best.as_ref().is_none_or(|(best_key, _)| key < *best_key) {
            best = Some((key, row));
        }
    }

    let (best_key, row) = best.ok_or_else(|| "empty development grid".to_string())?;
    Ok(SelectedTuple {
        dense_only_max_distance_milli: row.d_milli,
        dense_only_min_gap_milli: row.g_milli,
        dense_only_max_distance: f64::from(row.d_milli) / 1000.0,
        dense_only_min_gap: f64::from(row.g_milli) / 1000.0,
        cal_units_60: row.cal_units_60,
        cal_den_60: row.cal_den_60,
        cal_mean: row.cal_units_60 as f64 / row.cal_den_60 as f64,
        cal_abstention_fp: row.cal_abstention_fp,
        zh_hits: row.zh_hits,
        zh_neg_fp: row.zh_neg_fp,
        misses: best_key.misses,
        diagnostic: best_key.misses > 0,
    })
}

fn summarize_exact(cases: &[ObservedCase]) -> ExactRecall {
    let mut out = ExactRecall::default();
    for item in cases {
        if item.abstains {
            out.abstentions += 1;
            out.abstention_fp += usize::from(item.sparse.abstention_fp);
        } else {
            out.answerable += 1;
            out.den_60 += 60;
            out.units_60 += item.sparse.units_60;
        }
    }
    out
}

fn evaluate_grid(
    cal_cases: &[ObservedCase],
    zh_cases: &[ObservedCase],
) -> (Vec<GridRow>, ExactRecall) {
    let sparse_cal = summarize_exact(cal_cases);
    let cal_den_60 = sparse_cal.den_60;
    let mut rows = Vec::with_capacity(GRID_CELL_COUNT);

    for d_milli in 0..=GRID_D_MAX_MILLI {
        let d_max = f64::from(d_milli) / 1000.0;
        for g_milli in GRID_G_MIN_MILLI..=GRID_G_MAX_MILLI {
            let g_min = f64::from(g_milli) / 1000.0;
            let mut cal_units_60 = 0u64;
            let mut cal_abs_fp = 0usize;
            for item in cal_cases {
                let score = item.behavior.score_at(d_max, g_min);
                if item.abstains {
                    cal_abs_fp += usize::from(score.abstention_fp);
                } else {
                    cal_units_60 += score.units_60;
                }
            }

            let mut zh_hits = 0usize;
            let mut zh_neg_fp = 0usize;
            for item in zh_cases {
                let score = item.behavior.score_at(d_max, g_min);
                if item.abstains {
                    zh_neg_fp += usize::from(score.abstention_fp);
                } else {
                    zh_hits += usize::from(score.exact_hit);
                }
            }

            let cal_mean = if cal_den_60 == 0 {
                0.0
            } else {
                cal_units_60 as f64 / cal_den_60 as f64
            };
            rows.push(GridRow {
                d_milli,
                g_milli,
                cal_units_60,
                cal_den_60,
                cal_mean,
                cal_abstention_fp: cal_abs_fp,
                zh_hits,
                zh_neg_fp,
            });
        }
    }
    (rows, sparse_cal)
}

/// Deterministic canonical receipt digest over exact integer/string fields so JSON float formatting
/// never causes roundtrip hash drift.
fn receipt_body_hash(body: &DevelopmentReceiptBody) -> String {
    fn push_str(hash: &mut Sha256, s: &str) {
        hash.update((s.len() as u64).to_le_bytes());
        hash.update(s.as_bytes());
    }
    fn push_u64(hash: &mut Sha256, n: u64) {
        hash.update(n.to_le_bytes());
    }

    let mut hash = Sha256::new();

    push_u64(&mut hash, u64::from(body.schema_version));
    push_str(&mut hash, &body.replacement_notice);
    let id = &body.identities;
    for s in [
        id.model_id.as_str(),
        id.model_revision.as_str(),
        id.model_fingerprint_b64.as_str(),
        id.ort_dylib_sha256_b64.as_str(),
        id.ort_runtime_version.as_str(),
        id.scorer_policy_id.as_str(),
        id.scorer_code_sha256_b64.as_str(),
        id.thresholds_sha256_b64.as_str(),
        id.public_dataset_sha256_b64.as_str(),
        id.cal_split_id_sha256_b64.as_str(),
        id.reg_split_id_sha256_b64.as_str(),
        id.zh_replacement_sha256_b64.as_str(),
        id.platform_os.as_str(),
        id.platform_arch.as_str(),
    ] {
        push_str(&mut hash, s);
    }
    push_u64(&mut hash, id.model_intra_threads as u64);
    push_u64(&mut hash, id.model_max_length as u64);
    push_u64(
        &mut hash,
        id.thresholds.min_longmemeval_recall_at_5_gain_pp.to_bits(),
    );
    push_u64(
        &mut hash,
        id.thresholds.max_longmemeval_extra_abstention_fp as u64,
    );
    push_u64(
        &mut hash,
        id.thresholds.min_zh_paraphrase_recall_at_5.to_bits(),
    );
    push_u64(
        &mut hash,
        id.thresholds.max_zh_hard_negative_fp_rate.to_bits(),
    );
    push_u64(
        &mut hash,
        id.thresholds.max_single_query_cpu_p95_ms.to_bits(),
    );

    let sb = &body.sparse_baseline;
    push_u64(&mut hash, sb.public_cal.units_60);
    push_u64(&mut hash, sb.public_cal.den_60);
    push_u64(&mut hash, sb.public_cal.answerable as u64);
    push_u64(&mut hash, sb.public_cal.abstentions as u64);
    push_u64(&mut hash, sb.public_cal.abstention_fp as u64);
    push_u64(&mut hash, sb.zh_answerable as u64);
    push_u64(&mut hash, sb.zh_hits as u64);
    push_u64(&mut hash, sb.zh_negatives as u64);
    push_u64(&mut hash, sb.zh_neg_fp as u64);

    let sel = &body.selected;
    push_u64(&mut hash, u64::from(sel.dense_only_max_distance_milli));
    push_u64(&mut hash, u64::from(sel.dense_only_min_gap_milli));
    push_u64(&mut hash, sel.cal_units_60);
    push_u64(&mut hash, sel.cal_den_60);
    push_u64(&mut hash, sel.cal_abstention_fp as u64);
    push_u64(&mut hash, sel.zh_hits as u64);
    push_u64(&mut hash, sel.zh_neg_fp as u64);
    push_u64(&mut hash, sel.misses as u64);
    push_u64(&mut hash, u64::from(sel.diagnostic));

    push_u64(&mut hash, body.timing.query_count as u64);
    push_u64(&mut hash, body.timing.ineligible_queries as u64);
    push_u64(&mut hash, body.timing.p95_ns);
    push_u64(&mut hash, body.timing.p95_index_1based as u64);
    push_str(&mut hash, &body.grid_sha256_b64);
    push_str(&mut hash, &body.timings_sha256_b64);

    STANDARD.encode(hash.finalize())
}

fn build_identities(inputs: IdentityInputs<'_>) -> RunIdentities {
    RunIdentities {
        model_id: MULTILINGUAL_E5_SMALL.id.to_string(),
        model_revision: MULTILINGUAL_E5_SMALL.revision.to_string(),
        model_fingerprint_b64: STANDARD.encode(inputs.model_fingerprint),
        model_intra_threads: MULTILINGUAL_E5_SMALL.intra_threads,
        model_max_length: MULTILINGUAL_E5_SMALL.max_length,
        ort_dylib_sha256_b64: inputs.ort_dylib_sha256_b64.to_string(),
        ort_runtime_version: inputs.ort_runtime_version.to_string(),
        scorer_policy_id: SCORER_POLICY_ID.to_string(),
        scorer_code_sha256_b64: scorer_code_sha256_b64(),
        thresholds_sha256_b64: sha256_b64(inputs.thresholds_raw.as_bytes()),
        thresholds: inputs.thresholds,
        public_dataset_sha256_b64: inputs.public_sha256_b64.to_string(),
        cal_split_id_sha256_b64: inputs.cal_split_sha256_b64.to_string(),
        reg_split_id_sha256_b64: inputs.reg_split_sha256_b64.to_string(),
        zh_replacement_sha256_b64: inputs.zh_sha256_b64.to_string(),
        platform_os: std::env::consts::OS.to_string(),
        platform_arch: std::env::consts::ARCH.to_string(),
    }
}

fn run_development_freeze(
    out_dir: &Path,
    cal_cases: &[Case],
    zh_cases: &[Case],
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    identities: RunIdentities,
) -> Result<DevelopmentReceipt, String> {
    identities.thresholds.validate()?;
    if cal_cases.is_empty() || zh_cases.is_empty() {
        return Err(
            "development freeze requires non-empty public calibration and zh cohorts".into(),
        );
    }
    let out_dir = resolve_existing_output_dir(out_dir)?;
    claim_phase_file(
        &out_dir,
        DEV_CLAIM_FILE,
        &[
            DEV_CLAIM_FILE,
            DEV_GRID_FILE,
            DEV_TIMINGS_FILE,
            DEV_RECEIPT_FILE,
            REG_CLAIM_FILE,
            REG_TIMINGS_FILE,
            REG_REPORT_FILE,
        ],
    )?;

    let mut observed_cal = Vec::with_capacity(cal_cases.len());
    let mut timings_ns = Vec::with_capacity(cal_cases.len() + zh_cases.len());
    let mut ineligible_queries = 0usize;
    for case in cal_cases {
        let obs = observe_case_for_grid(case, model_fingerprint, embed)?;
        match obs.timing_ns {
            Some(ns) => timings_ns.push(ns),
            None => ineligible_queries += 1,
        }
        observed_cal.push(obs);
    }

    let mut observed_zh = Vec::with_capacity(zh_cases.len());
    let mut zh_answerable = 0usize;
    let mut zh_negatives = 0usize;
    let mut sparse_zh_hits = 0usize;
    let mut sparse_zh_neg_fp = 0usize;
    for case in zh_cases {
        let obs = observe_case_for_grid(case, model_fingerprint, embed)?;
        match obs.timing_ns {
            Some(ns) => timings_ns.push(ns),
            None => ineligible_queries += 1,
        }
        if obs.abstains {
            zh_negatives += 1;
            sparse_zh_neg_fp += usize::from(obs.sparse.abstention_fp);
        } else {
            zh_answerable += 1;
            sparse_zh_hits += usize::from(obs.sparse.exact_hit);
        }
        observed_zh.push(obs);
    }

    let (rows, sparse_cal) = evaluate_grid(&observed_cal, &observed_zh);
    if sparse_cal.answerable == 0
        || sparse_cal.abstentions == 0
        || zh_answerable == 0
        || zh_negatives == 0
    {
        return Err("absent cohort in development freeze".to_string());
    }
    let selected = select_best_grid_row(
        &rows,
        sparse_cal.abstentions,
        sparse_cal.abstention_fp,
        zh_answerable,
        zh_negatives,
        &identities.thresholds,
    )?;
    let (p95_ns, p95_index_1based) = nearest_rank_p95_ns(&timings_ns)?;

    let grid_file = DevelopmentGridFile {
        schema_version: 1,
        cal_answerable: sparse_cal.answerable,
        cal_den_60: sparse_cal.den_60,
        cal_abstentions: sparse_cal.abstentions,
        zh_answerable,
        zh_negatives,
        sparse_cal_abstention_fp: sparse_cal.abstention_fp,
        cells: rows
            .iter()
            .map(|r| {
                (
                    r.d_milli,
                    r.g_milli,
                    r.cal_mean,
                    r.cal_abstention_fp,
                    r.zh_hits,
                    r.zh_neg_fp,
                )
            })
            .collect(),
        cal_units_60: rows.iter().map(|r| r.cal_units_60).collect(),
    };
    let grid_sha256_b64 = write_new_durable_json(&out_dir, DEV_GRID_FILE, &grid_file)?;

    let timings_file = TimingsFile {
        schema_version: 1,
        phase: "development".to_string(),
        expected_queries: cal_cases.len() + zh_cases.len(),
        ineligible_queries,
        p95_ns,
        p95_index_1based,
        timings_ns,
    };
    let timings_sha256_b64 = write_new_durable_json(&out_dir, DEV_TIMINGS_FILE, &timings_file)?;

    let body = DevelopmentReceiptBody {
        schema_version: 1,
        replacement_notice: REPLACEMENT_NOTICE.to_string(),
        identities,
        sparse_baseline: SparseDevelopmentSummary {
            public_cal: sparse_cal,
            public_cal_mean: sparse_cal.mean_f64(),
            zh_answerable,
            zh_hits: sparse_zh_hits,
            zh_negatives,
            zh_neg_fp: sparse_zh_neg_fp,
        },
        selected,
        timing: PhaseTimingSummary {
            query_count: timings_file.timings_ns.len(),
            ineligible_queries,
            p95_ns,
            p95_index_1based,
        },
        grid_sha256_b64,
        timings_sha256_b64,
    };
    let receipt_sha256_b64 = receipt_body_hash(&body);
    let receipt = DevelopmentReceipt {
        body,
        receipt_sha256_b64,
    };
    // Publish completed receipt last after grid and timings are durably synced.
    write_new_durable_json(&out_dir, DEV_RECEIPT_FILE, &receipt)?;
    Ok(receipt)
}

fn read_development_artifact(dir: &Path, name: &str) -> Result<Vec<u8>, String> {
    check_output_components(dir)?;
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path).map_err(|e| format!("missing {name}: {e}"))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!("invalid development artifact: {name}"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x0400 != 0 {
            return Err(format!("redirected development artifact: {name}"));
        }
    }
    fs::read(&path).map_err(|e| format!("cannot read {name}: {e}"))
}

fn verify_development_receipt(
    out_dir: &Path,
    expected_identities: &RunIdentities,
    expected_pinned_cohorts: Option<(usize, usize, usize, usize)>,
) -> Result<(DevelopmentReceipt, TimingsFile), String> {
    expected_identities.thresholds.validate()?;
    let out_dir = resolve_existing_output_dir(out_dir)?;

    let receipt_bytes = read_development_artifact(&out_dir, DEV_RECEIPT_FILE)?;
    let receipt: DevelopmentReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|e| format!("corrupt {DEV_RECEIPT_FILE}: {e}"))?;
    if receipt.body.schema_version != 1 {
        return Err("unsupported development receipt schema version".to_string());
    }
    if receipt_body_hash(&receipt.body) != receipt.receipt_sha256_b64 {
        return Err("development-receipt.json integrity digest mismatch".to_string());
    }
    if receipt.body.replacement_notice != REPLACEMENT_NOTICE {
        return Err("development receipt replacement notice changed".into());
    }
    if &receipt.body.identities != expected_identities {
        return Err("development receipt identities do not match current run configuration".into());
    }

    let sb = &receipt.body.sparse_baseline;
    if sb.public_cal.answerable == 0
        || sb.public_cal.abstentions == 0
        || sb.zh_answerable == 0
        || sb.zh_negatives == 0
        || sb.public_cal.den_60 != (sb.public_cal.answerable as u64) * 60
        || sb.public_cal.units_60 > sb.public_cal.den_60
        || sb.public_cal.abstention_fp > sb.public_cal.abstentions
        || sb.zh_hits > sb.zh_answerable
        || sb.zh_neg_fp > sb.zh_negatives
        || !sb.public_cal_mean.is_finite()
        || (sb.public_cal_mean - sb.public_cal.mean_f64()).abs() > 1e-12
    {
        return Err("inconsistent sparse baseline counts or score in development receipt".into());
    }
    let sel = &receipt.body.selected;
    let expected_d = f64::from(sel.dense_only_max_distance_milli) / 1000.0;
    let expected_g = f64::from(sel.dense_only_min_gap_milli) / 1000.0;
    if sel.dense_only_max_distance_milli > GRID_D_MAX_MILLI
        || !(GRID_G_MIN_MILLI..=GRID_G_MAX_MILLI).contains(&sel.dense_only_min_gap_milli)
        || sel.cal_den_60 != sb.public_cal.den_60
        || sel.cal_units_60 > sel.cal_den_60
        || sel.cal_abstention_fp > sb.public_cal.abstentions
        || sel.zh_hits > sb.zh_answerable
        || sel.zh_neg_fp > sb.zh_negatives
        || !sel.cal_mean.is_finite()
        || (sel.cal_mean - (sel.cal_units_60 as f64 / sel.cal_den_60 as f64)).abs() > 1e-12
        || sel.dense_only_max_distance.to_bits() != expected_d.to_bits()
        || sel.dense_only_min_gap.to_bits() != expected_g.to_bits()
    {
        return Err("inconsistent selected tuple values in development receipt".into());
    }
    if let Some((exp_cal_ans, exp_cal_abs, exp_zh_ans, exp_zh_neg)) = expected_pinned_cohorts {
        if (
            sb.public_cal.answerable,
            sb.public_cal.abstentions,
            sb.zh_answerable,
            sb.zh_negatives,
        ) != (exp_cal_ans, exp_cal_abs, exp_zh_ans, exp_zh_neg)
        {
            return Err(
                "development receipt cohort counts disagree with pinned expectations".into(),
            );
        }
    }

    let grid_bytes = read_development_artifact(&out_dir, DEV_GRID_FILE)?;
    if sha256_b64(&grid_bytes) != receipt.body.grid_sha256_b64 {
        return Err("development-grid.json SHA-256 mismatch against frozen receipt".to_string());
    }
    let grid: DevelopmentGridFile =
        serde_json::from_slice(&grid_bytes).map_err(|e| format!("corrupt {DEV_GRID_FILE}: {e}"))?;
    if grid.schema_version != 1
        || grid.cells.len() != GRID_CELL_COUNT
        || grid.cal_units_60.len() != GRID_CELL_COUNT
        || grid.cal_answerable != sb.public_cal.answerable
        || grid.cal_den_60 != sb.public_cal.den_60
        || grid.cal_abstentions != sb.public_cal.abstentions
        || grid.zh_answerable != sb.zh_answerable
        || grid.zh_negatives != sb.zh_negatives
        || grid.sparse_cal_abstention_fp != sb.public_cal.abstention_fp
    {
        return Err("incomplete or mismatched development-grid.json".to_string());
    }
    let rows: Vec<GridRow> = grid
        .cells
        .iter()
        .zip(&grid.cal_units_60)
        .map(
            |(
                &(d_milli, g_milli, cal_mean, cal_abstention_fp, zh_hits, zh_neg_fp),
                &cal_units_60,
            )| {
                GridRow {
                    d_milli,
                    g_milli,
                    cal_units_60,
                    cal_den_60: grid.cal_den_60,
                    cal_mean,
                    cal_abstention_fp,
                    zh_hits,
                    zh_neg_fp,
                }
            },
        )
        .collect();
    let reselected = select_best_grid_row(
        &rows,
        grid.cal_abstentions,
        grid.sparse_cal_abstention_fp,
        grid.zh_answerable,
        grid.zh_negatives,
        &expected_identities.thresholds,
    )?;
    if reselected.dense_only_max_distance_milli != sel.dense_only_max_distance_milli
        || reselected.dense_only_min_gap_milli != sel.dense_only_min_gap_milli
        || reselected.cal_units_60 != sel.cal_units_60
        || reselected.cal_den_60 != sel.cal_den_60
        || reselected.cal_abstention_fp != sel.cal_abstention_fp
        || reselected.zh_hits != sel.zh_hits
        || reselected.zh_neg_fp != sel.zh_neg_fp
        || reselected.misses != sel.misses
        || reselected.diagnostic != sel.diagnostic
    {
        return Err("frozen receipt selection disagrees with independent grid re-selection".into());
    }

    let timings_bytes = read_development_artifact(&out_dir, DEV_TIMINGS_FILE)?;
    if sha256_b64(&timings_bytes) != receipt.body.timings_sha256_b64 {
        return Err("development-timings.json SHA-256 mismatch against frozen receipt".to_string());
    }
    let timings: TimingsFile = serde_json::from_slice(&timings_bytes)
        .map_err(|e| format!("corrupt {DEV_TIMINGS_FILE}: {e}"))?;
    let expected_total =
        grid.cal_answerable + grid.cal_abstentions + grid.zh_answerable + grid.zh_negatives;
    if timings.schema_version != 1
        || timings.phase != "development"
        || timings.expected_queries != expected_total
        || timings.timings_ns.len() + timings.ineligible_queries != expected_total
        || timings.ineligible_queries != receipt.body.timing.ineligible_queries
    {
        return Err("incomplete or mismatched development query timings".to_string());
    }
    if expected_pinned_cohorts.is_some() && timings.ineligible_queries != 0 {
        return Err("unexpected ineligible query in pinned development phase".to_string());
    }
    let (p95_ns, p95_idx) = nearest_rank_p95_ns(&timings.timings_ns)?;
    if p95_ns != receipt.body.timing.p95_ns
        || p95_idx != receipt.body.timing.p95_index_1based
        || timings.timings_ns.len() != receipt.body.timing.query_count
    {
        return Err("development timing summary disagrees with raw timings file".to_string());
    }

    Ok((receipt, timings))
}

fn evaluate_gate2_decision(
    receipt: &DevelopmentReceipt,
    dev_timings: &[u64],
    reg_sparse: ExactRecall,
    reg_hybrid: ExactRecall,
    reg_timings: &[u64],
    reg_ineligible: usize,
    thresholds: &Gate2Thresholds,
) -> Result<Gate2Report, String> {
    thresholds.validate()?;
    if reg_sparse.answerable == 0
        || reg_sparse.abstentions == 0
        || reg_sparse.answerable != reg_hybrid.answerable
        || reg_sparse.abstentions != reg_hybrid.abstentions
        || reg_sparse.den_60 != (reg_sparse.answerable as u64) * 60
        || reg_hybrid.den_60 != reg_sparse.den_60
        || reg_sparse.units_60 > reg_sparse.den_60
        || reg_hybrid.units_60 > reg_hybrid.den_60
        || reg_sparse.abstention_fp > reg_sparse.abstentions
        || reg_hybrid.abstention_fp > reg_hybrid.abstentions
    {
        return Err("absent, mismatched, or out-of-range regression cohorts".to_string());
    }
    let expected_reg_total = reg_sparse.answerable + reg_sparse.abstentions;
    if dev_timings.len() != receipt.body.timing.query_count {
        return Err(format!(
            "incomplete development timing samples: got {}, expected {}",
            dev_timings.len(),
            receipt.body.timing.query_count
        ));
    }
    if reg_timings.len() + reg_ineligible != expected_reg_total {
        return Err(format!(
            "incomplete regression timing samples: got {} + {} ineligible, expected {}",
            reg_timings.len(),
            reg_ineligible,
            expected_reg_total
        ));
    }

    let (reg_p95_ns, reg_p95_idx) = nearest_rank_p95_ns(reg_timings)?;
    let mut combined = Vec::with_capacity(dev_timings.len() + reg_timings.len());
    combined.extend_from_slice(dev_timings);
    combined.extend_from_slice(reg_timings);
    let (combined_p95_ns, combined_p95_idx) = nearest_rank_p95_ns(&combined)?;

    let sel = &receipt.body.selected;
    let zh_answerable = receipt.body.sparse_baseline.zh_answerable;
    let zh_negatives = receipt.body.sparse_baseline.zh_negatives;
    if sel.cal_den_60 == 0
        || sel.cal_units_60 > sel.cal_den_60
        || sel.zh_hits > zh_answerable
        || sel.zh_neg_fp > zh_negatives
    {
        return Err("out-of-range development counts in receipt".to_string());
    }

    let min_zh_hits = min_required_zh_hits(zh_answerable, thresholds.min_zh_paraphrase_recall_at_5);
    let max_zh_neg_fp =
        max_allowed_zh_neg_fp(zh_negatives, thresholds.max_zh_hard_negative_fp_rate);
    let max_p95_ns = thresholds.max_single_query_cpu_p95_ns()?;

    let checks = Gate2Checks {
        development_passed: !sel.diagnostic,
        regression_recall_gain_passed: reg_hybrid
            .meets_gain_pp(reg_sparse, thresholds.min_longmemeval_recall_at_5_gain_pp),
        regression_abstention_passed: reg_hybrid.abstention_fp
            <= reg_sparse.abstention_fp + thresholds.max_longmemeval_extra_abstention_fp,
        zh_paraphrase_recall_passed: sel.zh_hits >= min_zh_hits,
        zh_hard_negative_fp_passed: sel.zh_neg_fp <= max_zh_neg_fp,
        cpu_p95_passed: combined_p95_ns <= max_p95_ns,
    };

    let gain_pp = reg_hybrid.gain_pp_f64(reg_sparse);
    let extra_fp = reg_hybrid.abstention_fp as isize - reg_sparse.abstention_fp as isize;
    let mut failed_criteria = Vec::new();
    if !checks.development_passed {
        failed_criteria.push(format!(
            "development selection is diagnostic-only (misses={})",
            sel.misses
        ));
    }
    if !checks.regression_recall_gain_passed {
        failed_criteria.push(format!(
            "LongMemEval 80% recall@5 gain {gain_pp:.4} pp ({}/{} vs {}/{}) below +{:.2} pp",
            reg_hybrid.units_60,
            reg_hybrid.den_60,
            reg_sparse.units_60,
            reg_sparse.den_60,
            thresholds.min_longmemeval_recall_at_5_gain_pp
        ));
    }
    if !checks.regression_abstention_passed {
        failed_criteria.push(format!(
            "LongMemEval 80% abstention FPs {}/{} exceed BM25 {}/{} + {}",
            reg_hybrid.abstention_fp,
            reg_hybrid.abstentions,
            reg_sparse.abstention_fp,
            reg_sparse.abstentions,
            thresholds.max_longmemeval_extra_abstention_fp
        ));
    }
    if !checks.zh_paraphrase_recall_passed {
        failed_criteria.push(format!(
            "synthetic Chinese replacement hits {}/{} below required {}/{}",
            sel.zh_hits, zh_answerable, min_zh_hits, zh_answerable
        ));
    }
    if !checks.zh_hard_negative_fp_passed {
        failed_criteria.push(format!(
            "synthetic Chinese replacement hard-negative FPs {}/{} exceed {}/{}",
            sel.zh_neg_fp, zh_negatives, max_zh_neg_fp, zh_negatives
        ));
    }
    if !checks.cpu_p95_passed {
        failed_criteria.push(format!(
            "combined single-query CPU p95 {combined_p95_ns} ns exceeds {max_p95_ns} ns"
        ));
    }

    let passed = failed_criteria.is_empty();
    Ok(Gate2Report {
        schema_version: 1,
        replacement_notice: REPLACEMENT_NOTICE.to_string(),
        regression_notice: REGRESSION_NOTICE.to_string(),
        passed,
        diagnostic: sel.diagnostic,
        opt_in_preserved: true,
        dense_default_promoted: false,
        development_receipt_sha256_b64: receipt.receipt_sha256_b64.clone(),
        selected: sel.clone(),
        thresholds: *thresholds,
        regression_sparse: reg_sparse,
        regression_sparse_mean: reg_sparse.mean_f64(),
        regression_hybrid: reg_hybrid,
        regression_hybrid_mean: reg_hybrid.mean_f64(),
        regression_recall_gain_pp: gain_pp,
        regression_extra_abstention_fp: extra_fp,
        development_timing: receipt.body.timing.clone(),
        regression_timing: PhaseTimingSummary {
            query_count: reg_timings.len(),
            ineligible_queries: reg_ineligible,
            p95_ns: reg_p95_ns,
            p95_index_1based: reg_p95_idx,
        },
        combined_timing: PhaseTimingSummary {
            query_count: combined.len(),
            ineligible_queries: receipt.body.timing.ineligible_queries + reg_ineligible,
            p95_ns: combined_p95_ns,
            p95_index_1based: combined_p95_idx,
        },
        checks,
        failed_criteria,
    })
}

fn resolve_consumed_ledger_dir_at(default_dir: &Path) -> Result<PathBuf, String> {
    resolve_ledger_for_checkout(default_dir, Path::new(env!("CARGO_MANIFEST_DIR")).parent())
}

fn resolve_ledger_for_checkout(
    default_dir: &Path,
    checkout: Option<&Path>,
) -> Result<PathBuf, String> {
    if !default_dir.is_absolute() {
        return Err(format!(
            "consumed ledger directory must be absolute: {}",
            default_dir.display()
        ));
    }
    if default_dir
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "consumed ledger directory must not contain '..': {}",
            default_dir.display()
        ));
    }

    // Walk normalized components to find the deepest existing ancestor (rejecting symlinks
    // and non-directories) and collect the missing tail BEFORE creating any directory.
    let mut existing_ancestor = PathBuf::new();
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut reached_missing = false;
    for comp in default_dir.components() {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => {
                return Err(format!(
                    "consumed ledger directory must not contain '..': {}",
                    default_dir.display()
                ));
            }
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                existing_ancestor.push(comp);
            }
            std::path::Component::Normal(seg) => {
                if reached_missing {
                    missing_tail.push(seg.to_os_string());
                    continue;
                }
                let next = existing_ancestor.join(seg);
                match fs::symlink_metadata(&next) {
                    Ok(meta) => {
                        if !is_plain_dir(&meta) {
                            return Err(format!(
                                "consumed ledger ancestor must be an ordinary directory (not a symlink): {}",
                                next.display()
                            ));
                        }
                        existing_ancestor = next;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        reached_missing = true;
                        missing_tail.push(seg.to_os_string());
                    }
                    Err(err) => {
                        return Err(format!(
                            "inspect consumed ledger ancestor {}: {err}",
                            next.display()
                        ));
                    }
                }
            }
        }
    }

    let canonical_existing = fs::canonicalize(&existing_ancestor).map_err(|err| {
        format!(
            "canonicalize consumed ledger ancestor {}: {err}",
            existing_ancestor.display()
        )
    })?;
    let mut candidate = canonical_existing.clone();
    for seg in &missing_tail {
        candidate.push(seg);
    }

    let repo = verified_checkout(checkout)?;
    validate_canonical_output_path(&candidate.to_string_lossy(), &repo.to_string_lossy())?;

    memory::check_evidence_destination(&candidate)?;
    let mut path = canonical_existing;
    check_output_components(&path)?;
    for segment in missing_tail {
        path.push(segment);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create receipt directory: {e}")),
        }
        // Check the actual entry before descending into a newly created child.
        check_output_components(&path)?;
        sync_evidence_directory(path.parent().ok_or("missing receipt directory parent")?)?;
    }
    let resolved = resolve_existing_output_dir(&candidate)?;
    validate_canonical_output_path(&resolved.to_string_lossy(), &repo.to_string_lossy())?;
    Ok(resolved)
}

/// Host-local replay ledger: prevents consuming the same audited `receipt_sha256_b64` across
/// copied output directories anywhere on this host via an exclusive `create_new` marker before
/// inference (`HER_GATE2_CONSUMED_DIR` overrides when isolated per-run ledgers are desired).
fn resolve_consumed_ledger_dir() -> Result<PathBuf, String> {
    if let Some(raw) = std::env::var_os("HER_GATE2_CONSUMED_DIR") {
        return resolve_existing_output_dir(Path::new(&raw));
    }
    let host_root = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
            })
            .unwrap_or_else(std::env::temp_dir)
    };
    let default_dir = host_root.join("her-gate2-consumed");
    resolve_consumed_ledger_dir_at(&default_dir)
}

fn claim_consumed_receipt(
    ledger_dir: &Path,
    receipt_sha256_b64: &str,
    out_dir: &Path,
) -> Result<(), String> {
    let ledger_dir = resolve_existing_output_dir(ledger_dir)?;
    let digest = Sha256::digest(receipt_sha256_b64.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    let marker = ledger_dir.join(format!("gate2-{hex}.consumed"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .map_err(|e| {
            format!(
                "refusing regression replay: audited receipt already consumed in {}: {e}",
                ledger_dir.display()
            )
        })?;
    writeln!(file, "pid={} out={}", std::process::id(), out_dir.display())
        .map_err(|e| format!("write consumed ledger marker: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("sync consumed ledger marker: {e}"))?;
    sync_evidence_directory(&ledger_dir)
}

fn run_regression_from_receipt_with_ledger(
    out_dir: &Path,
    ledger_dir: Option<&Path>,
    reg_cases: &[Case],
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    expected_identities: &RunIdentities,
    expected_pinned_cohorts: Option<(usize, usize, usize, usize)>,
) -> Result<Gate2Report, String> {
    let out_dir = resolve_existing_output_dir(out_dir)?;
    let (receipt, dev_timings) =
        verify_development_receipt(&out_dir, expected_identities, expected_pinned_cohorts)?;
    if reg_cases.is_empty() {
        return Err("regression split is empty".to_string());
    }
    let ledger_dir = match ledger_dir {
        Some(dir) => resolve_existing_output_dir(dir)?,
        None => resolve_consumed_ledger_dir()?,
    };
    // Claim regression phase in both the output dir and the host-local receipt-digest ledger
    // before running any embeddings; refuses repeats, copies, and interrupted claims untouched.
    claim_phase_file(
        &out_dir,
        REG_CLAIM_FILE,
        &[REG_CLAIM_FILE, REG_TIMINGS_FILE, REG_REPORT_FILE],
    )?;
    claim_consumed_receipt(&ledger_dir, &receipt.receipt_sha256_b64, &out_dir)?;

    // Reconstruct frozen thresholds strictly from verified integer thousandths.
    let frozen_cfg = RecallConfig {
        dense_only_max_distance: f64::from(receipt.body.selected.dense_only_max_distance_milli)
            / 1000.0,
        dense_only_min_gap: f64::from(receipt.body.selected.dense_only_min_gap_milli) / 1000.0,
        reference_now_ms: Some(0),
        ..RecallConfig::default()
    };

    let mut reg_sparse = ExactRecall::default();
    let mut reg_hybrid = ExactRecall::default();
    let mut reg_timings = Vec::with_capacity(reg_cases.len());
    let mut reg_ineligible = 0usize;

    for case in reg_cases {
        let (sparse_score, hybrid_score, timing) =
            observe_case_frozen(case, model_fingerprint, embed, &frozen_cfg)?;
        match timing {
            Some(ns) => reg_timings.push(ns),
            None => reg_ineligible += 1,
        }
        for (dst, score) in [
            (&mut reg_sparse, sparse_score),
            (&mut reg_hybrid, hybrid_score),
        ] {
            if case.abstains() {
                dst.abstentions += 1;
                dst.abstention_fp += usize::from(score.abstention_fp);
            } else {
                dst.answerable += 1;
                dst.den_60 += 60;
                dst.units_60 += score.units_60;
            }
        }
    }

    let report = evaluate_gate2_decision(
        &receipt,
        &dev_timings.timings_ns,
        reg_sparse,
        reg_hybrid,
        &reg_timings,
        reg_ineligible,
        &expected_identities.thresholds,
    )?;

    let reg_timings_file = TimingsFile {
        schema_version: 1,
        phase: "regression".to_string(),
        expected_queries: reg_cases.len(),
        ineligible_queries: reg_ineligible,
        p95_ns: report.regression_timing.p95_ns,
        p95_index_1based: report.regression_timing.p95_index_1based,
        timings_ns: reg_timings,
    };
    write_new_durable_json(&out_dir, REG_TIMINGS_FILE, &reg_timings_file)?;
    write_new_durable_json(&out_dir, REG_REPORT_FILE, &report)?;
    Ok(report)
}

#[cfg(test)]
fn run_regression_from_receipt(
    out_dir: &Path,
    reg_cases: &[Case],
    model_fingerprint: &[u8; 32],
    embed: &mut impl FnMut(&[String]) -> Option<Vec<Vec<f32>>>,
    expected_identities: &RunIdentities,
    expected_pinned_cohorts: Option<(usize, usize, usize, usize)>,
) -> Result<Gate2Report, String> {
    run_regression_from_receipt_with_ledger(
        out_dir,
        None,
        reg_cases,
        model_fingerprint,
        embed,
        expected_identities,
        expected_pinned_cohorts,
    )
}

fn read_ordinary_file(path: &Path, label: &str) -> Result<Vec<u8>, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("resolve {label}: {e}"))?;
    if !canonical.is_file() {
        return Err(format!("{label} must be an ordinary file"));
    }
    fs::read(canonical).map_err(|e| format!("read {label}: {e}"))
}

fn load_thresholds_from_env() -> Result<(String, Gate2Thresholds), String> {
    let raw = match std::env::var_os("HER_GATE2_THRESHOLDS_PATH") {
        Some(path) => {
            let bytes = read_ordinary_file(Path::new(&path), "HER_GATE2_THRESHOLDS_PATH")?;
            String::from_utf8(bytes).map_err(|e| format!("thresholds UTF-8: {e}"))?
        }
        None => DEFAULT_THRESHOLDS_JSON.to_string(),
    };
    let parsed = load_gate2_thresholds_json(&raw)?;
    Ok((raw, parsed))
}

fn load_ort_identity_from_env() -> Result<(String, String), String> {
    let dylib = std::env::var_os("ORT_DYLIB_PATH").ok_or_else(|| {
        "set ORT_DYLIB_PATH to the verified local CPU ONNX Runtime library".to_string()
    })?;
    let dylib_path = Path::new(&dylib);
    if !dylib_path.is_absolute() {
        return Err("ORT_DYLIB_PATH must be an absolute path".to_string());
    }
    let dylib_bytes = read_ordinary_file(dylib_path, "ORT_DYLIB_PATH")?;
    let version = std::env::var("HER_ORT_VERSION").map_err(|_| {
        "set HER_ORT_VERSION to the verified local ONNX Runtime version".to_string()
    })?;
    let version = version.trim();
    if version.is_empty() {
        return Err("HER_ORT_VERSION must be non-empty".to_string());
    }
    Ok((sha256_b64(&dylib_bytes), version.to_string()))
}

fn verify_manifest_if_configured() -> Result<(), String> {
    let Some(path) = std::env::var_os("HER_GATE2_MANIFEST_PATH") else {
        return Ok(());
    };
    let bytes = read_ordinary_file(Path::new(&path), "HER_GATE2_MANIFEST_PATH")?;
    let doc: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse manifest JSON: {e}"))?;
    let checks = [
        (
            doc.pointer("/public/sha256_b64").and_then(|v| v.as_str()),
            PUBLIC_SHA256_B64,
            "public.sha256_b64",
        ),
        (
            doc.pointer("/public/calibration/id_sha256_b64")
                .and_then(|v| v.as_str()),
            PUBLIC_CAL_ID_SHA256_B64,
            "public.calibration.id_sha256_b64",
        ),
        (
            doc.pointer("/public/regression/id_sha256_b64")
                .and_then(|v| v.as_str()),
            PUBLIC_REG_ID_SHA256_B64,
            "public.regression.id_sha256_b64",
        ),
        (
            doc.pointer("/replacement/sha256_b64")
                .and_then(|v| v.as_str()),
            ZH_REPLACEMENT_SHA256_B64,
            "replacement.sha256_b64",
        ),
    ];
    for (actual, expected, field) in checks {
        if actual != Some(expected) {
            return Err(format!("manifest mismatch at {field}"));
        }
    }
    Ok(())
}

fn load_out_dir_from_env() -> Result<PathBuf, String> {
    let raw = std::env::var_os("HER_GATE2_OUT_DIR").ok_or_else(|| {
        "set HER_GATE2_OUT_DIR to an existing absolute output directory outside the repo"
            .to_string()
    })?;
    resolve_existing_output_dir(Path::new(&raw))
}

fn load_public_from_env() -> Result<PublicSplits, String> {
    let dir = PathBuf::from(
        std::env::var_os("HER_LONGMEMEVAL_DIR")
            .ok_or_else(|| "set HER_LONGMEMEVAL_DIR to the pinned public input dir".to_string())?,
    );
    let bytes = read_ordinary_file(&dir.join(PUBLIC_FILE_NAME), PUBLIC_FILE_NAME)?;
    validate_and_split_pinned_public(&bytes)
}

/// Phase 1 (offline): verify pinned public 20% calibration + synthetic Chinese replacement inputs,
/// score once with local CPU `Xenova/multilingual-e5-small` INT8, evaluate the 32,580-pair grid,
/// and durably write `development-grid.json`, `development-timings.json`, and
/// `development-receipt.json` into an existing fresh `HER_GATE2_OUT_DIR`.
#[test]
#[ignore = "requires staged E5 INT8 bundle, local CPU ONNX Runtime + HER_ORT_VERSION, pinned public/zh inputs, and fresh existing HER_GATE2_OUT_DIR"]
fn gate2_offline_development_freeze() {
    verify_manifest_if_configured().expect("verify manifest");
    let out_dir = load_out_dir_from_env().expect("resolve HER_GATE2_OUT_DIR");
    let (ort_sha, ort_ver) = load_ort_identity_from_env().expect("load ORT library identity");
    let (thresholds_raw, thresholds) = load_thresholds_from_env().expect("load Gate 2 thresholds");
    let splits = load_public_from_env().expect("load pinned LongMemEval");
    let zh_path = PathBuf::from(
        std::env::var_os("HER_ZH_REPLACEMENT_PATH")
            .expect("set HER_ZH_REPLACEMENT_PATH to pinned zh-replacement-v1.json"),
    );
    let zh_bytes = read_ordinary_file(&zh_path, "HER_ZH_REPLACEMENT_PATH")
        .expect("read synthetic zh replacement");
    let zh_cases =
        validate_pinned_zh_replacement(&zh_bytes).expect("validate synthetic zh replacement");

    let resources = super::tests::e5_bundle();
    let LocalModel {
        fingerprint,
        mut embed,
    } = guarded(|| LocalModel::load(&MULTILINGUAL_E5_SMALL, &resources))
        .expect("load pinned CPU E5 model");

    let cal_cases: Vec<Case> = splits.cal[0]
        .iter()
        .chain(splits.cal[1].iter())
        .cloned()
        .collect();
    let identities = build_identities(IdentityInputs {
        model_fingerprint: &fingerprint,
        ort_dylib_sha256_b64: &ort_sha,
        ort_runtime_version: &ort_ver,
        thresholds_raw: &thresholds_raw,
        thresholds,
        public_sha256_b64: PUBLIC_SHA256_B64,
        cal_split_sha256_b64: PUBLIC_CAL_ID_SHA256_B64,
        reg_split_sha256_b64: PUBLIC_REG_ID_SHA256_B64,
        zh_sha256_b64: ZH_REPLACEMENT_SHA256_B64,
    });
    let receipt = run_development_freeze(
        &out_dir,
        &cal_cases,
        &zh_cases,
        &fingerprint,
        &mut embed,
        identities,
    )
    .expect("run Gate 2 development freeze");

    let sel = &receipt.body.selected;
    println!(
        "gate2_development={} d_milli={} g_milli={} cal_units={}/{} cal_abs_fp={}/{} zh_hits={}/20 zh_neg_fp={}/4 misses={} dev_p95_ns={} receipt_sha256_b64={}",
        if sel.diagnostic { "DIAGNOSTIC_FAIL" } else { "FROZEN_PASS" },
        sel.dense_only_max_distance_milli,
        sel.dense_only_min_gap_milli,
        sel.cal_units_60,
        sel.cal_den_60,
        sel.cal_abstention_fp,
        receipt.body.sparse_baseline.public_cal.abstentions,
        sel.zh_hits,
        sel.zh_neg_fp,
        sel.misses,
        receipt.body.timing.p95_ns,
        receipt.receipt_sha256_b64,
    );
}

/// Phase 2 (offline): verify the audited durable development receipt + grid + timings + code/ORT
/// identities in `HER_GATE2_OUT_DIR`, claim regression once, measure the disjoint 80% LongMemEval
/// regression split under the frozen tuple, enforce every Gate 2 floor unrounded, write
/// `regression-timings.json` and `gate2-report.json`, and fail closed if any criterion fails.
#[test]
#[ignore = "requires audited Phase 1 receipt in HER_GATE2_OUT_DIR plus staged E5 INT8 bundle, ORT_DYLIB_PATH + HER_ORT_VERSION, and pinned LongMemEval"]
fn gate2_offline_regression_verify() {
    verify_manifest_if_configured().expect("verify manifest");
    let out_dir = load_out_dir_from_env().expect("resolve HER_GATE2_OUT_DIR");
    let (ort_sha, ort_ver) = load_ort_identity_from_env().expect("load ORT library identity");
    let (thresholds_raw, thresholds) = load_thresholds_from_env().expect("load Gate 2 thresholds");
    let splits = load_public_from_env().expect("load pinned LongMemEval");

    let resources = super::tests::e5_bundle();
    let LocalModel {
        fingerprint,
        mut embed,
    } = guarded(|| LocalModel::load(&MULTILINGUAL_E5_SMALL, &resources))
        .expect("load pinned CPU E5 model");

    let reg_cases: Vec<Case> = splits.reg[0]
        .iter()
        .chain(splits.reg[1].iter())
        .cloned()
        .collect();
    let expected_identities = build_identities(IdentityInputs {
        model_fingerprint: &fingerprint,
        ort_dylib_sha256_b64: &ort_sha,
        ort_runtime_version: &ort_ver,
        thresholds_raw: &thresholds_raw,
        thresholds,
        public_sha256_b64: PUBLIC_SHA256_B64,
        cal_split_sha256_b64: PUBLIC_CAL_ID_SHA256_B64,
        reg_split_sha256_b64: PUBLIC_REG_ID_SHA256_B64,
        zh_sha256_b64: ZH_REPLACEMENT_SHA256_B64,
    });
    let report = run_regression_from_receipt(
        &out_dir,
        &reg_cases,
        &fingerprint,
        &mut embed,
        &expected_identities,
        Some((94, 6, 20, 4)),
    )
    .expect("run Gate 2 regression verification");

    println!(
        "gate2_decision={} diagnostic={} reg_sparse={}/{} reg_hybrid={}/{} gain_pp={:.4} reg_abs_fp={}/{} (bm25={}/{}) dev_p95_ns={} reg_p95_ns={} combined_p95_ns={} opt_in_preserved={}",
        if report.passed { "PASS" } else { "FAIL" },
        report.diagnostic,
        report.regression_sparse.units_60,
        report.regression_sparse.den_60,
        report.regression_hybrid.units_60,
        report.regression_hybrid.den_60,
        report.regression_recall_gain_pp,
        report.regression_hybrid.abstention_fp,
        report.regression_hybrid.abstentions,
        report.regression_sparse.abstention_fp,
        report.regression_sparse.abstentions,
        report.development_timing.p95_ns,
        report.regression_timing.p95_ns,
        report.combined_timing.p95_ns,
        report.opt_in_preserved,
    );
    assert!(
        report.passed,
        "Gate 2 failed closed (dense recall remains opt-in; #564 unpromoted): {:?}",
        report.failed_criteria
    );
}

#[cfg(test)]
mod synthetic_tests {
    use super::*;
    use std::cell::Cell;

    struct TempOutDir(PathBuf);

    impl TempOutDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("her-gate2-{label}-{}-{seq}", std::process::id()));
            fs::create_dir(&path).expect("claim a fresh synthetic test output dir");
            Self(path)
        }
    }

    impl Drop for TempOutDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn unit_vec_cos(cos: f32, ortho_axis: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; MULTILINGUAL_E5_SMALL.dimensions];
        v[0] = cos;
        v[ortho_axis] = (1.0f32 - cos * cos).max(0.0).sqrt();
        v
    }

    fn make_synthetic_case(
        id: &str,
        question: &str,
        sessions: &[(&str, &str)],
        answers: &[&str],
    ) -> Case {
        Case {
            question_id: id.to_string(),
            question: question.to_string(),
            haystack_session_ids: sessions.iter().map(|(k, _)| (*k).to_string()).collect(),
            haystack_sessions: sessions
                .iter()
                .map(|(_, text)| {
                    vec![Turn {
                        content: (*text).to_string(),
                    }]
                })
                .collect(),
            answer_session_ids: answers.iter().map(|a| (*a).to_string()).collect(),
        }
    }

    fn synthetic_identities(fingerprint: &[u8; 32]) -> RunIdentities {
        let thresholds = load_gate2_thresholds_json(DEFAULT_THRESHOLDS_JSON).unwrap();
        build_identities(IdentityInputs {
            model_fingerprint: fingerprint,
            ort_dylib_sha256_b64: "synthetic-ort-sha",
            ort_runtime_version: "1.24.0-synthetic",
            thresholds_raw: DEFAULT_THRESHOLDS_JSON,
            thresholds,
            public_sha256_b64: "pub-h",
            cal_split_sha256_b64: "cal-h",
            reg_split_sha256_b64: "reg-h",
            zh_sha256_b64: "zh-h",
        })
    }

    fn synthetic_fixture_suite() -> (Vec<Case>, Vec<Case>, Vec<Case>, RunIdentities) {
        let identities = synthetic_identities(&[9u8; 32]);
        // 3 answerable calibration cases (1 hit + 2 misses => genuine non-exact fractional mean 1/3)
        // plus 1 abstention case.
        let cal = vec![
            make_synthetic_case(
                "cal_ans_1",
                "海洋生态珊瑚研究",
                &[("gold", "远古地质化石记录"), ("decoy", "山地徒步装备清单")],
                &["gold"],
            ),
            make_synthetic_case(
                "cal_ans_2",
                "海洋生态珊瑚研究",
                &[("gold", "古典音乐唱片收藏"), ("decoy", "传统木工榫卯工艺")],
                &["gold"],
            ),
            make_synthetic_case(
                "cal_ans_3",
                "海洋生态珊瑚研究",
                &[("gold", "古典音乐唱片收藏"), ("decoy", "传统木工榫卯工艺")],
                &["gold"],
            ),
            make_synthetic_case(
                "cal_abs_1_abs",
                "海洋生态珊瑚研究",
                &[("d1", "天文望远镜日志甲"), ("d2", "天文望远镜日志乙")],
                &["d1"],
            ),
        ];
        let mut zh = Vec::new();
        for i in 0..20 {
            zh.push(make_synthetic_case(
                &format!("zh_ans_{i}"),
                "海洋生态珊瑚研究",
                &[
                    ("gold", "深海热液生物群落"),
                    ("d1", "城市地铁线路规划"),
                    ("d2", "古典音乐唱片收藏"),
                    ("d3", "传统木工榫卯工艺"),
                ],
                &["gold"],
            ));
        }
        for i in 0..4 {
            zh.push(make_synthetic_case(
                &format!("zh_neg_{i}_abs"),
                "海洋生态珊瑚研究",
                &[
                    (
                        "d1",
                        if i == 0 {
                            "危险单峰干扰项"
                        } else {
                            "天文望远镜日志甲"
                        },
                    ),
                    (
                        "d2",
                        if i == 0 {
                            "古典音乐唱片收藏"
                        } else {
                            "天文望远镜日志乙"
                        },
                    ),
                    ("d3", "古典音乐唱片收藏"),
                    ("d4", "传统木工榫卯工艺"),
                ],
                &[],
            ));
        }
        let reg = vec![
            make_synthetic_case(
                "reg_ans_1",
                "海洋生态珊瑚研究",
                &[("gold", "远古地质化石记录"), ("decoy", "山地徒步装备清单")],
                &["gold"],
            ),
            make_synthetic_case(
                "reg_abs_1_abs",
                "海洋生态珊瑚研究",
                &[("d1", "天文望远镜日志甲"), ("d2", "天文望远镜日志乙")],
                &["d1"],
            ),
        ];
        (cal, zh, reg, identities)
    }

    fn synthetic_embed_vector(text: &str) -> Vec<f32> {
        if text.starts_with("query:") {
            unit_vec_cos(1.0, 1)
        } else if text.contains("远古地质") {
            unit_vec_cos(0.9105, 1) // d = 0.0895 -> min passing d_milli = 90
        } else if text.contains("山地徒步") {
            unit_vec_cos(0.8595, 2) // d = 0.1405 -> gap = 0.0510
        } else if text.contains("深海热液") {
            unit_vec_cos(0.9205, 1) // d = 0.0795
        } else if text.contains("城市地铁") {
            unit_vec_cos(0.8800, 2) // d = 0.1200 -> gap = 0.0405 -> max g_milli = 40
        } else if text.contains("危险单峰") {
            unit_vec_cos(0.9000, 3) // d = 0.1000 (isolated; fires for d_milli >= 100)
        } else if text.contains("日志甲") {
            unit_vec_cos(0.95, 4)
        } else if text.contains("日志乙") {
            unit_vec_cos(0.95, 5)
        } else {
            unit_vec_cos(0.0, 6)
        }
    }

    #[test]
    fn calibration_uses_independent_prefixed_model_inputs() {
        let case = make_synthetic_case(
            "independent",
            "preferred fruit",
            &[
                ("0", "fruit 0"),
                ("1", "fruit 1"),
                ("2", "fruit 2"),
                ("3", "fruit 3"),
                ("4", "fruit 4"),
                ("5", "fruit 5"),
            ],
            &["2"],
        );
        let mut calls = Vec::new();
        observe_case_for_grid(&case, &[0; 32], &mut |texts| {
            calls.push(texts.to_vec());
            Some(vec![vec![1.0; 384]; texts.len()])
        })
        .unwrap();
        let mut expected: Vec<_> = (0..6)
            .rev()
            .map(|i| vec![format!("passage: \nfruit {i}")])
            .collect();
        expected.push(vec!["query: preferred fruit".to_string()]);
        assert_eq!(
            calls, expected,
            "INT8 scales must not depend on other sessions"
        );
    }

    #[test]
    fn slice_1_matches_partial_terms_and_abstains_on_unrelated_queries() {
        let answerable = make_synthetic_case(
            "partial",
            "阿青昨天买的白桃乌龙茶放哪里",
            &[
                ("evidence", "白桃乌龙茶已经收在北边茶柜里"),
                ("decoy", "周末整理书柜"),
            ],
            &["evidence"],
        );
        let abstention = make_synthetic_case(
            "partial_abs",
            "我们养的橘猫叫什么名字",
            &[("decoy", "周末整理书柜")],
            &["decoy"],
        );
        let mut dummy = |texts: &[String]| Some(vec![unit_vec_cos(1.0, 1); texts.len()]);
        let a = observe_case_for_grid(&answerable, &[0; 32], &mut dummy).unwrap();
        let b = observe_case_for_grid(&abstention, &[0; 32], &mut dummy).unwrap();
        assert_eq!(a.sparse.units_60, 60);
        assert!(!b.sparse.abstention_fp);
    }

    #[test]
    fn gate2_evaluator_rejects_any_extra_abstention_fp_and_enforces_exact_gain_boundary() {
        let thresholds = load_gate2_thresholds_json(DEFAULT_THRESHOLDS_JSON).unwrap();
        assert_eq!(thresholds, Gate2Thresholds::FROZEN_FLOORS);

        let reg_sparse = ExactRecall {
            units_60: 10_000,
            den_60: 22_560,
            answerable: 376,
            abstentions: 24,
            abstention_fp: 2,
        };
        let miss_451 = ExactRecall {
            units_60: 10_451,
            ..reg_sparse
        };
        let pass_452 = ExactRecall {
            units_60: 10_452,
            ..reg_sparse
        };
        assert!(!miss_451.meets_gain_pp(reg_sparse, 2.0));
        assert!(pass_452.meets_gain_pp(reg_sparse, 2.0));

        let body = DevelopmentReceiptBody {
            schema_version: 1,
            replacement_notice: REPLACEMENT_NOTICE.to_string(),
            identities: synthetic_identities(&[0; 32]),
            sparse_baseline: SparseDevelopmentSummary {
                public_cal: ExactRecall {
                    units_60: 3000,
                    den_60: 5640,
                    answerable: 94,
                    abstentions: 6,
                    abstention_fp: 0,
                },
                public_cal_mean: 3000.0 / 5640.0,
                zh_answerable: 20,
                zh_hits: 0,
                zh_negatives: 4,
                zh_neg_fp: 0,
            },
            selected: SelectedTuple {
                dense_only_max_distance_milli: 120,
                dense_only_min_gap_milli: 20,
                dense_only_max_distance: 0.12,
                dense_only_min_gap: 0.02,
                cal_units_60: 3200,
                cal_den_60: 5640,
                cal_mean: 3200.0 / 5640.0,
                cal_abstention_fp: 0,
                zh_hits: 16,
                zh_neg_fp: 1,
                misses: 0,
                diagnostic: false,
            },
            timing: PhaseTimingSummary {
                query_count: 124,
                ineligible_queries: 0,
                p95_ns: 25_000_000,
                p95_index_1based: 118,
            },
            grid_sha256_b64: "g".into(),
            timings_sha256_b64: "t".into(),
        };
        let receipt_sha256_b64 = receipt_body_hash(&body);
        let fake_receipt = DevelopmentReceipt {
            body,
            receipt_sha256_b64,
        };
        let mut dev_ns = vec![25_000_000u64; 118];
        dev_ns.extend(vec![25_000_001u64; 6]);
        let mut reg_ns = vec![25_000_000u64; 380];
        reg_ns.extend(vec![25_000_001u64; 20]);

        let ok = evaluate_gate2_decision(
            &fake_receipt,
            &dev_ns,
            reg_sparse,
            pass_452,
            &reg_ns,
            0,
            &thresholds,
        )
        .unwrap();
        assert!(ok.passed && ok.opt_in_preserved && !ok.dense_default_promoted);
        assert_eq!(ok.combined_timing.p95_index_1based, 498);

        let extra_fp = ExactRecall {
            abstention_fp: 3,
            ..pass_452
        };
        assert!(
            !evaluate_gate2_decision(
                &fake_receipt,
                &dev_ns,
                reg_sparse,
                extra_fp,
                &reg_ns,
                0,
                &thresholds
            )
            .unwrap()
            .checks
            .regression_abstention_passed
        );
        assert!(
            !evaluate_gate2_decision(
                &fake_receipt,
                &dev_ns,
                reg_sparse,
                miss_451,
                &reg_ns,
                0,
                &thresholds
            )
            .unwrap()
            .checks
            .regression_recall_gain_passed
        );
        let mut slow_dev = dev_ns.clone();
        slow_dev[0] = 25_000_001;
        assert!(
            !evaluate_gate2_decision(
                &fake_receipt,
                &slow_dev,
                reg_sparse,
                pass_452,
                &reg_ns,
                0,
                &thresholds
            )
            .unwrap()
            .checks
            .cpu_p95_passed
        );
    }

    #[test]
    fn gate2_evaluator_uses_production_two_tier_gating_on_bunched_abstention_and_duplicates() {
        let bunched_abs = make_synthetic_case(
            "synthetic_bunched_abs",
            "海洋生态珊瑚研究",
            &[("d1", "天文望远镜日志甲"), ("d2", "天文望远镜日志乙")],
            &["d1"],
        );
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect());
        let obs = observe_case_for_grid(&bunched_abs, &[0; 32], &mut embed).unwrap();
        assert!(matches!(obs.behavior, CaseGridBehavior::Fixed(s) if !s.abstention_fp));

        let dup_case = make_synthetic_case(
            "public_dup",
            "海洋生态珊瑚研究",
            &[
                ("gold", "海洋生态珊瑚研究记录"),
                ("dup", "无关杂项记录"),
                ("dup", "无关杂项记录"),
            ],
            &["gold"],
        );
        assert_eq!(validate_case_shape(&dup_case, true).unwrap(), 1);
        assert!(validate_case_shape(&dup_case, false).is_err());

        // Output path guard refuses production, legacy, UNC, and repo paths without touching disk.
        for bad in [
            r"C:\qqbot",          // layout-literal: synthetic production root rejection
            r"\\?\C:\qqbot\sub",  // layout-literal: synthetic extended path rejection
            r"C:\qqbot-rust\out", // layout-literal: synthetic retired install rejection
            r"D:\qqbot\gate2",
            r"C:\her-orch\relay\out",
            r"C:\fixtures\sample\.dsh\out",
            r"\\?\UNC\server\share\out",
            r"C:\work\repo\sub",
        ] {
            assert!(
                validate_canonical_output_path(bad, r"C:\work\repo").is_err(),
                "must refuse protected/repo output path: {bad}"
            );
        }
        assert!(
            validate_canonical_output_path(r"\\?\C:\her-orch\601\gate2-out", r"C:\work\repo")
                .is_ok()
        );
        // Missing output dir is refused (must already exist).
        let fixture = TempOutDir::new("missing-dir");
        let missing = fixture.0.join("missing");
        assert!(resolve_existing_output_dir(&missing).is_err());

        // Consumed-ledger resolver must reject symlinked ancestors or protected paths BEFORE
        // creating any target directory.
        let root = TempOutDir::new("consumed-precheck");
        assert!(
            resolve_consumed_ledger_dir_at(&root.0.join("qqbot").join("her-gate2-consumed"))
                .is_err()
        );
        assert!(!root.0.join("qqbot").exists());
        assert!(resolve_consumed_ledger_dir_at(Path::new("relative/ledger")).is_err());
        let file_ancestor = root.0.join("not-a-dir");
        fs::write(&file_ancestor, b"x").unwrap();
        assert!(resolve_consumed_ledger_dir_at(&file_ancestor.join("her-gate2-consumed")).is_err());

        #[cfg(windows)]
        let symlink_res: std::io::Result<()> = {
            let real_dir = root.0.join("real-target");
            fs::create_dir_all(&real_dir).unwrap();
            let link_dir = root.0.join("link-ancestor");
            std::os::windows::fs::symlink_dir(&real_dir, &link_dir)
        };
        #[cfg(not(windows))]
        let symlink_res: std::io::Result<()> = {
            let real_dir = root.0.join("real-target");
            fs::create_dir_all(&real_dir).unwrap();
            let link_dir = root.0.join("link-ancestor");
            std::os::unix::fs::symlink(&real_dir, &link_dir)
        };
        if symlink_res.is_ok() {
            let link_target = root.0.join("link-ancestor").join("her-gate2-consumed");
            assert!(
                resolve_consumed_ledger_dir_at(&link_target).is_err(),
                "symlinked ancestor must be refused before create_dir_all"
            );
            assert!(
                !root
                    .0
                    .join("real-target")
                    .join("her-gate2-consumed")
                    .exists(),
                "must not create subdirectory through symlinked ancestor"
            );
        }
    }

    #[test]
    fn gate2_evaluator_two_phase_freeze_audit_regression_and_fail_closed_tamper_checks() {
        let (cal, zh, reg_pass, identities) = synthetic_fixture_suite();
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect());

        // 1) Passing regression in dedicated temp dir; verifies genuine non-exact 1/3 fractional
        // mean roundtrips cleanly through JSON + verify_development_receipt.
        let pass_dir = TempOutDir::new("pass-reg");
        let receipt = run_development_freeze(
            &pass_dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        assert!(!receipt.body.selected.diagnostic);
        assert_eq!(receipt.body.selected.dense_only_max_distance_milli, 90);
        assert_eq!(receipt.body.selected.dense_only_min_gap_milli, 40);
        assert_eq!(receipt.body.selected.cal_units_60, 60);
        assert_eq!(receipt.body.selected.cal_den_60, 180);
        assert_eq!(receipt.body.selected.zh_hits, 20);
        assert_eq!(receipt.body.selected.zh_neg_fp, 0);

        let pass_ledger = TempOutDir::new("pass-ledger");
        let pass_report = run_regression_from_receipt_with_ledger(
            &pass_dir.0,
            Some(&pass_ledger.0),
            &reg_pass,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        )
        .unwrap();
        assert!(
            pass_report.passed
                && pass_report.opt_in_preserved
                && !pass_report.dense_default_promoted
        );

        // 2) Failing regression in its own dedicated temp dir fails closed & reports failed floor.
        let fail_dir = TempOutDir::new("fail-reg");
        run_development_freeze(
            &fail_dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        let reg_fail = vec![
            make_synthetic_case(
                "reg_ans_miss",
                "海洋生态珊瑚研究",
                &[("gold", "古典音乐唱片收藏"), ("decoy", "传统木工榫卯工艺")],
                &["gold"],
            ),
            make_synthetic_case(
                "reg_abs_1_abs",
                "海洋生态珊瑚研究",
                &[("d1", "天文望远镜日志甲"), ("d2", "天文望远镜日志乙")],
                &["d1"],
            ),
        ];
        let fail_ledger = TempOutDir::new("fail-ledger");
        let fail_report = run_regression_from_receipt_with_ledger(
            &fail_dir.0,
            Some(&fail_ledger.0),
            &reg_fail,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        )
        .unwrap();
        assert!(
            !fail_report.passed
                && !fail_report.checks.regression_recall_gain_passed
                && fail_report.opt_in_preserved
                && !fail_report.dense_default_promoted
                && !fail_report.failed_criteria.is_empty()
        );

        // 3) Tamper/identity mismatch checks in a fresh dedicated temp dir refuse before scoring.
        let tamper_dir = TempOutDir::new("tamper");
        run_development_freeze(
            &tamper_dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        let mut bad_thr = identities.clone();
        bad_thr.thresholds_sha256_b64 = "tampered".into();
        assert!(verify_development_receipt(&tamper_dir.0, &bad_thr, None).is_err());
        let mut bad_ort = identities.clone();
        bad_ort.ort_dylib_sha256_b64 = "other-ort".into();
        assert!(verify_development_receipt(&tamper_dir.0, &bad_ort, None).is_err());
        let mut bad_ver = identities.clone();
        bad_ver.ort_runtime_version = "0.0.0-other".into();
        assert!(verify_development_receipt(&tamper_dir.0, &bad_ver, None).is_err());
        let mut bad_code = identities.clone();
        bad_code.scorer_code_sha256_b64 = "other-code".into();
        assert!(verify_development_receipt(&tamper_dir.0, &bad_code, None).is_err());
        fs::write(tamper_dir.0.join(DEV_GRID_FILE), b"{}").unwrap();
        assert!(verify_development_receipt(&tamper_dir.0, &identities, None).is_err());
    }

    #[test]
    fn gate2_evaluator_review_red_refuses_second_freeze_without_scoring_or_overwriting() {
        let dir = TempOutDir::new("refreeze");
        let (cal, zh, _, identities) = synthetic_fixture_suite();
        let calls = Cell::new(0usize);
        let mut embed = |texts: &[String]| {
            calls.set(calls.get() + texts.len());
            Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect())
        };

        run_development_freeze(
            &dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        assert!(calls.get() > 0);
        let receipt_before = fs::read(dir.0.join(DEV_RECEIPT_FILE)).unwrap();
        let grid_before = fs::read(dir.0.join(DEV_GRID_FILE)).unwrap();
        let timings_before = fs::read(dir.0.join(DEV_TIMINGS_FILE)).unwrap();

        calls.set(0);
        let second = run_development_freeze(&dir.0, &cal, &zh, &[9u8; 32], &mut embed, identities);
        assert!(
            second.is_err(),
            "second development freeze on same output dir must fail before scoring"
        );
        assert_eq!(
            calls.get(),
            0,
            "refused second freeze must perform zero embedding calls"
        );
        assert_eq!(
            fs::read(dir.0.join(DEV_RECEIPT_FILE)).unwrap(),
            receipt_before
        );
        assert_eq!(fs::read(dir.0.join(DEV_GRID_FILE)).unwrap(), grid_before);
        assert_eq!(
            fs::read(dir.0.join(DEV_TIMINGS_FILE)).unwrap(),
            timings_before
        );
    }

    #[test]
    fn gate2_evaluator_review_red_refuses_second_regression_without_scoring_or_overwriting() {
        let dir = TempOutDir::new("rereg");
        let (cal, zh, reg, identities) = synthetic_fixture_suite();
        let calls = Cell::new(0usize);
        let mut embed = |texts: &[String]| {
            calls.set(calls.get() + texts.len());
            Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect())
        };

        run_development_freeze(
            &dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        let rereg_ledger = TempOutDir::new("rereg-ledger");
        let first = run_regression_from_receipt_with_ledger(
            &dir.0,
            Some(&rereg_ledger.0),
            &reg,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        )
        .unwrap();
        assert!(first.passed);

        let receipt_before = fs::read(dir.0.join(DEV_RECEIPT_FILE)).unwrap();
        let reg_timings_before = fs::read(dir.0.join(REG_TIMINGS_FILE)).unwrap();
        let report_before = fs::read(dir.0.join(REG_REPORT_FILE)).unwrap();

        calls.set(0);
        let second = run_regression_from_receipt_with_ledger(
            &dir.0,
            Some(&rereg_ledger.0),
            &reg,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        );
        assert!(
            second.is_err(),
            "second regression run on same receipt/dir must fail before scoring"
        );
        assert_eq!(
            calls.get(),
            0,
            "refused second regression must perform zero embedding calls"
        );
        assert_eq!(
            fs::read(dir.0.join(DEV_RECEIPT_FILE)).unwrap(),
            receipt_before
        );
        assert_eq!(
            fs::read(dir.0.join(REG_TIMINGS_FILE)).unwrap(),
            reg_timings_before
        );
        assert_eq!(
            fs::read(dir.0.join(REG_REPORT_FILE)).unwrap(),
            report_before
        );
    }

    #[test]
    fn gate2_evaluator_review_red_diagnostic_fails_closed_and_rejects_incomplete_timings() {
        let dir = TempOutDir::new("diag");
        let (cal, zh, reg, identities) = synthetic_fixture_suite();
        let mut diag_embed = |texts: &[String]| {
            Some(
                texts
                    .iter()
                    .map(|t| {
                        if t.contains("深海热液") {
                            unit_vec_cos(0.0, 6)
                        } else {
                            synthetic_embed_vector(t)
                        }
                    })
                    .collect(),
            )
        };
        let receipt = run_development_freeze(
            &dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut diag_embed,
            identities.clone(),
        )
        .unwrap();
        assert!(receipt.body.selected.diagnostic && receipt.body.selected.misses >= 16);

        let diag_ledger = TempOutDir::new("diag-ledger");
        let report = run_regression_from_receipt_with_ledger(
            &dir.0,
            Some(&diag_ledger.0),
            &reg,
            &[9u8; 32],
            &mut diag_embed,
            &identities,
            None,
        )
        .unwrap();
        assert!(
            !report.passed
                && report.diagnostic
                && !report.checks.development_passed
                && !report.checks.zh_paraphrase_recall_passed
                && report.opt_in_preserved
                && !report.dense_default_promoted,
            "diagnostic development freeze must fail closed and still enforce all floors"
        );

        let dev_timings: TimingsFile =
            serde_json::from_slice(&fs::read(dir.0.join(DEV_TIMINGS_FILE)).unwrap()).unwrap();
        assert!(
            evaluate_gate2_decision(
                &receipt,
                &dev_timings.timings_ns,
                report.regression_sparse,
                report.regression_hybrid,
                &[1_000_000],
                0,
                &identities.thresholds,
            )
            .is_err(),
            "missing regression timing samples must be rejected"
        );
        assert!(
            evaluate_gate2_decision(
                &receipt,
                &dev_timings.timings_ns[..dev_timings.timings_ns.len() - 1],
                report.regression_sparse,
                report.regression_hybrid,
                &[1_000_000, 1_000_000],
                0,
                &identities.thresholds,
            )
            .is_err(),
            "missing development timing samples must be rejected"
        );
    }

    #[test]
    fn risk601_receipt_rejects_sub_epsilon_float_drift_from_thousandths() {
        let dir = TempOutDir::new("drift");
        let (cal, zh, _, identities) = synthetic_fixture_suite();
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect());
        run_development_freeze(
            &dir.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();

        let receipt_path = dir.0.join(DEV_RECEIPT_FILE);
        let original = fs::read_to_string(&receipt_path).unwrap();

        // Drift denseOnlyMaxDistance by +5e-13 (< 1e-12) without changing integer thousandths.
        let drifted_d = 0.09f64 + 5e-13;
        let drifted_max = original.replacen(
            "\"denseOnlyMaxDistance\": 0.09,",
            &format!("\"denseOnlyMaxDistance\": {drifted_d},"),
            1,
        );
        assert_ne!(drifted_max, original);
        fs::write(&receipt_path, &drifted_max).unwrap();
        assert!(
            verify_development_receipt(&dir.0, &identities, None).is_err(),
            "sub-1e-12 drift in denseOnlyMaxDistance must be rejected"
        );

        // Drift denseOnlyMinGap by -5e-13 (< 1e-12) without changing integer thousandths.
        let drifted_g = 0.04f64 - 5e-13;
        let drifted_gap = original.replacen(
            "\"denseOnlyMinGap\": 0.04,",
            &format!("\"denseOnlyMinGap\": {drifted_g},"),
            1,
        );
        assert_ne!(drifted_gap, original);
        fs::write(&receipt_path, &drifted_gap).unwrap();
        assert!(
            verify_development_receipt(&dir.0, &identities, None).is_err(),
            "sub-1e-12 drift in denseOnlyMinGap must be rejected"
        );
    }

    #[test]
    fn gate2_evaluator_grid_and_frozen_regression_parity() {
        // Verify all integer thousandths 0..=180 roundtrip bit-for-bit through JSON.
        for milli in 0..=GRID_D_MAX_MILLI {
            let val = f64::from(milli) / 1000.0;
            let json = serde_json::to_string(&val).unwrap();
            let parsed: f64 = serde_json::from_str(&json).unwrap();
            assert_eq!(
                parsed.to_bits(),
                val.to_bits(),
                "roundtrip drift at {milli}"
            );
        }

        // Verify parity across corroborated, admitted dense-only, rejected bunched, and ineligible
        // queries between Phase 1 2-outcome grid evaluation and Phase 2 single-fusion regression.
        let cases = [
            make_synthetic_case(
                "parity_corroborated",
                "海洋生态珊瑚研究",
                &[
                    ("gold", "海洋生态珊瑚研究记录"),
                    ("closer", "深海热液生物群落"),
                ],
                &["gold"],
            ),
            make_synthetic_case(
                "parity_admitted",
                "海洋生态珊瑚研究",
                &[("gold", "远古地质化石记录"), ("decoy", "山地徒步装备清单")],
                &["gold"],
            ),
            make_synthetic_case(
                "parity_rejected_abs",
                "海洋生态珊瑚研究",
                &[("d1", "天文望远镜日志甲"), ("d2", "天文望远镜日志乙")],
                &["d1"],
            ),
            make_synthetic_case(
                "parity_short",
                "你好",
                &[("gold", "远古地质化石记录")],
                &["gold"],
            ),
        ];
        let mut embed = |texts: &[String]| {
            Some(
                texts
                    .iter()
                    .map(|t| {
                        if t.contains("珊瑚研究记录") {
                            unit_vec_cos(0.88, 3) // d = 0.12 (corroborated)
                        } else {
                            synthetic_embed_vector(t)
                        }
                    })
                    .collect(),
            )
        };
        let frozen_cfg = RecallConfig {
            dense_only_max_distance: 0.09,
            dense_only_min_gap: 0.04,
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        for case in &cases {
            let grid_obs = observe_case_for_grid(case, &[9u8; 32], &mut embed).unwrap();
            let grid_hybrid = match grid_obs.behavior {
                CaseGridBehavior::Fixed(s) => s,
                CaseGridBehavior::Gated {
                    d1,
                    d2,
                    rejected,
                    admitted,
                } => {
                    if memory::dense_only_admits(
                        d1,
                        d2,
                        frozen_cfg.max_distance,
                        frozen_cfg.dense_only_max_distance,
                        frozen_cfg.dense_only_min_gap,
                    ) {
                        admitted
                    } else {
                        rejected
                    }
                }
            };
            let (reg_sparse, reg_hybrid, reg_timing) =
                observe_case_frozen(case, &[9u8; 32], &mut embed, &frozen_cfg).unwrap();
            assert_eq!(
                reg_sparse, grid_obs.sparse,
                "sparse parity failed for {}",
                case.question_id
            );
            assert_eq!(
                reg_hybrid, grid_hybrid,
                "hybrid parity failed for {}",
                case.question_id
            );
            assert_eq!(reg_timing.is_some(), grid_obs.timing_ns.is_some());
        }
    }

    #[test]
    fn w2_gate2_exact_latency_boundary_at_fractional_ms() {
        let thresholds = Gate2Thresholds {
            max_single_query_cpu_p95_ms: 8.001,
            ..Gate2Thresholds::FROZEN_FLOORS
        };
        assert!(thresholds.validate().is_ok());

        let fake_receipt = DevelopmentReceipt {
            body: DevelopmentReceiptBody {
                schema_version: 1,
                replacement_notice: REPLACEMENT_NOTICE.into(),
                identities: build_identities(IdentityInputs {
                    model_fingerprint: &[1u8; 32],
                    ort_dylib_sha256_b64: "ort-sha",
                    ort_runtime_version: "1.24.0",
                    thresholds_raw: "{}",
                    thresholds,
                    public_sha256_b64: "pub",
                    cal_split_sha256_b64: "cal",
                    reg_split_sha256_b64: "reg",
                    zh_sha256_b64: "zh",
                }),
                sparse_baseline: SparseDevelopmentSummary {
                    public_cal: ExactRecall {
                        units_60: 5064,
                        den_60: 5640,
                        answerable: 94,
                        abstentions: 6,
                        abstention_fp: 6,
                    },
                    public_cal_mean: 5064.0 / 5640.0,
                    zh_answerable: 20,
                    zh_hits: 0,
                    zh_negatives: 4,
                    zh_neg_fp: 0,
                },
                selected: SelectedTuple {
                    dense_only_max_distance_milli: 153,
                    dense_only_min_gap_milli: 10,
                    dense_only_max_distance: 0.153,
                    dense_only_min_gap: 0.010,
                    cal_units_60: 5166,
                    cal_den_60: 5640,
                    cal_mean: 5166.0 / 5640.0,
                    cal_abstention_fp: 6,
                    zh_hits: 17,
                    zh_neg_fp: 0,
                    misses: 0,
                    diagnostic: false,
                },
                timing: PhaseTimingSummary {
                    query_count: 124,
                    ineligible_queries: 0,
                    p95_ns: 8_001_000,
                    p95_index_1based: 118,
                },
                grid_sha256_b64: "grid".into(),
                timings_sha256_b64: "tim".into(),
            },
            receipt_sha256_b64: "rec".into(),
        };
        let reg_sparse = ExactRecall {
            units_60: 19762,
            den_60: 22560,
            answerable: 376,
            abstentions: 24,
            abstention_fp: 24,
        };
        let reg_hybrid = ExactRecall {
            units_60: 20940,
            den_60: 22560,
            answerable: 376,
            abstentions: 24,
            abstention_fp: 24,
        };
        let dev_exact = vec![8_001_000; 124];
        let reg_exact = vec![8_001_000; 400];
        let pass = evaluate_gate2_decision(
            &fake_receipt,
            &dev_exact,
            reg_sparse,
            reg_hybrid,
            &reg_exact,
            0,
            &thresholds,
        )
        .unwrap();
        assert!(
            pass.checks.cpu_p95_passed && pass.passed,
            "8,001,000 ns must pass exact 8.001 ms boundary: {:?}",
            pass.failed_criteria
        );

        let mut over_one_ns = vec![8_000_000; 400];
        // Combined has 124 + 400 = 524 queries (p95 index 498 -> 27th largest sample).
        for sample in over_one_ns.iter_mut().take(27) {
            *sample = 8_001_001;
        }
        let fail = evaluate_gate2_decision(
            &fake_receipt,
            &dev_exact,
            reg_sparse,
            reg_hybrid,
            &over_one_ns,
            0,
            &thresholds,
        )
        .unwrap();
        assert!(
            !fail.checks.cpu_p95_passed && !fail.passed,
            "8,001,001 ns must fail 8.001 ms boundary"
        );
    }

    #[test]
    fn gate2_directory_sync_failure_cannot_certify_publication_or_start_scoring() {
        let output = TempOutDir::new("sync-output");
        let ledger = TempOutDir::new("sync-ledger");
        let (cal, zh, reg, identities) = synthetic_fixture_suite();
        let mut embed = |texts: &[String]| {
            Some(
                texts
                    .iter()
                    .map(|text| synthetic_embed_vector(text))
                    .collect(),
            )
        };
        run_development_freeze(
            &output.0,
            &cal,
            &zh,
            &[9; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        let ledger_path = resolve_existing_output_dir(&ledger.0).unwrap();
        FAIL_DIRECTORY_SYNC.with(|slot| *slot.borrow_mut() = Some(ledger_path.clone()));
        let calls = Cell::new(0);
        let result = run_regression_from_receipt_with_ledger(
            &output.0,
            Some(&ledger_path),
            &reg,
            &[9; 32],
            &mut |texts| {
                calls.set(calls.get() + 1);
                embed(texts)
            },
            &identities,
            None,
        );
        let claim = claim_phase_file(&ledger_path, "synthetic-claim", &[]);
        let published = write_new_durable_json(&ledger_path, "synthetic-report", &true);
        FAIL_DIRECTORY_SYNC.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(calls.get(), 0, "a non-durable claim reached scoring");
        assert!(result.is_err() && claim.is_err() && published.is_err());
        assert!(!output.0.join(REG_REPORT_FILE).exists());
        assert!(
            ledger_path.join("synthetic-claim").exists(),
            "uncertain claims must survive"
        );
        assert!(claim_phase_file(&ledger_path, "synthetic-claim", &[]).is_err());
    }

    #[test]
    fn w2_gate2_refuses_copied_receipt_across_directories_and_interrupted_claims() {
        let dir_a = TempOutDir::new("copy-a");
        let dir_b = TempOutDir::new("copy-b");
        let dir_c = TempOutDir::new("copy-c");
        let shared_ledger = TempOutDir::new("shared-ledger");
        let (cal, zh, reg, identities) = synthetic_fixture_suite();
        let calls = Cell::new(0usize);
        let mut embed = |texts: &[String]| {
            calls.set(calls.get() + texts.len());
            Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect())
        };

        let receipt = run_development_freeze(
            &dir_a.0,
            &cal,
            &zh,
            &[9u8; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();

        // Copy verified Phase 1 artifacts into dir_b and dir_c before running regression.
        for file in [DEV_GRID_FILE, DEV_TIMINGS_FILE, DEV_RECEIPT_FILE] {
            fs::copy(dir_a.0.join(file), dir_b.0.join(file)).unwrap();
            fs::copy(dir_a.0.join(file), dir_c.0.join(file)).unwrap();
        }

        // First consumption in dir_a succeeds.
        let first = run_regression_from_receipt_with_ledger(
            &dir_a.0,
            Some(&shared_ledger.0),
            &reg,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        )
        .unwrap();
        assert!(first.passed);

        // Copied receipt in dir_b sharing the same host-local ledger fails closed with 0 embeddings.
        calls.set(0);
        let copied_res = run_regression_from_receipt_with_ledger(
            &dir_b.0,
            Some(&shared_ledger.0),
            &reg,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        );
        assert!(copied_res.is_err(), "copied receipt replay must be refused");
        assert_eq!(calls.get(), 0, "refused copied receipt must not embed");
        assert!(!dir_b.0.join(REG_REPORT_FILE).exists());

        // Concurrent/interrupted claim: pre-existing regression.claim (without report) also fails with 0 embeddings.
        claim_phase_file(&dir_c.0, REG_CLAIM_FILE, &[REG_CLAIM_FILE]).unwrap();
        let fresh_ledger = TempOutDir::new("fresh-ledger");
        let interrupted_res = run_regression_from_receipt_with_ledger(
            &dir_c.0,
            Some(&fresh_ledger.0),
            &reg,
            &[9u8; 32],
            &mut embed,
            &identities,
            None,
        );
        assert!(
            interrupted_res.is_err(),
            "interrupted prior claim must refuse second regression"
        );
        assert_eq!(calls.get(), 0);
        assert!(!receipt.receipt_sha256_b64.is_empty());

        // Competing consumers share a private host-level ledger, independently of output location.
        let ledger = TempOutDir::new("concurrent-ledger");
        let start = std::sync::Barrier::new(2);
        let claim = |out: &Path| {
            start.wait();
            claim_consumed_receipt(&ledger.0, "competing-receipt", out)
        };
        let attempts = std::thread::scope(|scope| {
            let a = scope.spawn(|| claim(&dir_a.0));
            let b = scope.spawn(|| claim(&dir_b.0));
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(attempts.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(attempts
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|s| s.contains("already consumed")));
        assert_eq!(fs::read_dir(&ledger.0).unwrap().count(), 1);
    }

    #[test]
    fn w2_wave1_equivalence_preserved_for_valid_frozen_and_default_configs() {
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|t| synthetic_embed_vector(t)).collect());
        let fp = [9u8; 32];

        let c_corr = make_synthetic_case(
            "eq_corr",
            "海洋生态珊瑚研究",
            &[("s1", "海洋生态珊瑚研究记录"), ("s2", "无关杂项记录")],
            &["s1"],
        );
        let c_admit = make_synthetic_case(
            "eq_admit",
            "海洋生态珊瑚研究",
            &[("s1", "远古地质化石记录"), ("s2", "山地徒步装备清单")],
            &["s1"],
        );
        let frozen = RecallConfig {
            dense_only_max_distance: 0.153,
            dense_only_min_gap: 0.010,
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        let default_cfg = RecallConfig {
            reference_now_ms: Some(0),
            ..RecallConfig::default()
        };
        let c_tie = make_synthetic_case(
            "eq_tie",
            "海洋生态珊瑚研究",
            &[("s1", "日志甲记录"), ("s2", "日志乙记录")],
            &["s1"],
        );
        // The frozen gap admits the isolated leader, the default gap rejects it.
        // An exact dense tie fails in both. No measured phase or real model is consulted.
        for (case, expected_sparse, expected_frozen, expected_default) in [
            (&c_corr, 60, 60, 60),
            (&c_admit, 0, 60, 0),
            (&c_tie, 0, 0, 0),
        ] {
            let collected = collect_case_rankings(case, &fp, &mut embed).unwrap();
            let (sparse, dense, _) = collected.eligible_channels.unwrap();
            for (cfg, expected) in [(&frozen, expected_frozen), (&default_cfg, expected_default)] {
                let (sp, hy, measured) = observe_case_frozen(case, &fp, &mut embed, cfg).unwrap();
                assert!(measured.is_some(), "{}", case.question_id);
                assert_eq!(
                    (sp.units_60, hy.units_60),
                    (expected_sparse, expected),
                    "{}",
                    case.question_id
                );
                let hits = memory::fuse_two_tier_recall(
                    sparse.fallback.clone(),
                    sparse.fusion.clone(),
                    dense.clone(),
                    RECALL_MAX_ITEMS,
                    cfg,
                );
                let ids = |items: &[Hit]| items.iter().map(|h| h.id).collect::<Vec<_>>();
                assert_eq!(
                    ids(&collected.sparse_baseline),
                    if expected_sparse == 60 {
                        vec![1]
                    } else {
                        vec![]
                    }
                );
                assert_eq!(
                    ids(&hits),
                    if expected == 60 { vec![1] } else { vec![] },
                    "{}",
                    case.question_id
                );
            }
        }
    }

    #[test]
    fn calibration_rejects_rehashed_changes_to_the_approved_notice() {
        let fixture = TempOutDir::new("notice");
        let (cal, zh, _, identities) = synthetic_fixture_suite();
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|s| synthetic_embed_vector(s)).collect());
        let mut receipt = run_development_freeze(
            &fixture.0,
            &cal,
            &zh,
            &[9; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        receipt.body.replacement_notice.clear();
        receipt.receipt_sha256_b64 = receipt_body_hash(&receipt.body);
        fs::write(
            fixture.0.join(DEV_RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        assert!(verify_development_receipt(&fixture.0, &identities, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn calibration_rejects_a_link_to_an_existing_artifact() {
        let fixture = TempOutDir::new("linked-input");
        let (cal, zh, _, identities) = synthetic_fixture_suite();
        let mut embed =
            |texts: &[String]| Some(texts.iter().map(|s| synthetic_embed_vector(s)).collect());
        run_development_freeze(
            &fixture.0,
            &cal,
            &zh,
            &[9; 32],
            &mut embed,
            identities.clone(),
        )
        .unwrap();
        for name in [DEV_GRID_FILE, DEV_TIMINGS_FILE, DEV_RECEIPT_FILE] {
            let file = fixture.0.join(name);
            let actual = fixture.0.join("original");
            fs::rename(&file, &actual).unwrap();
            std::os::unix::fs::symlink(&actual, &file).unwrap();
            assert!(verify_development_receipt(&fixture.0, &identities, None).is_err());
            fs::remove_file(&file).unwrap();
            fs::rename(&actual, &file).unwrap();
        }
    }

    #[test]
    fn calibration_rechecks_checkout_before_claim_and_publication() {
        let fixture = TempOutDir::new("changed-output");
        let output = fixture.0.join("output");
        fs::create_dir(&output).unwrap();
        let (cal, zh, _, identities) = synthetic_fixture_suite();
        let mut replaced = false;
        let mut embed = |texts: &[String]| {
            if !replaced {
                fs::rename(&output, fixture.0.join("previous")).unwrap();
                fs::create_dir(&output).unwrap();
                fs::write(output.join(".git"), b"gitdir: ../owner").unwrap();
                replaced = true;
            }
            Some(
                texts
                    .iter()
                    .map(|text| synthetic_embed_vector(text))
                    .collect(),
            )
        };
        let result = run_development_freeze(&output, &cal, &zh, &[9u8; 32], &mut embed, identities);
        assert!(replaced);
        assert!(result.is_err(), "published into a replacement worktree");
        assert!(claim_phase_file(&output, REG_CLAIM_FILE, &[]).is_err());
        assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
    }

    #[test]
    fn ledger_never_creates_a_git_marker_in_a_missing_tail() {
        let fixture = TempOutDir::new("ledger-marker");
        let marker = fixture.0.join("new").join(".git");
        assert!(resolve_consumed_ledger_dir_at(&marker.join("ledger")).is_err());
        assert!(!fixture.0.join("new").exists());
    }

    #[test]
    fn r6_ledger_refuses_sibling_checkout_and_worktree_before_any_creation() {
        let fixture = TempOutDir::new("ledger-sibling");
        for file in [false, true] {
            let sibling = fixture.0.join(if file { "worktree" } else { "checkout" });
            fs::create_dir(&sibling).unwrap();
            let marker = sibling.join(".git");
            if file {
                fs::write(&marker, b"gitdir: ../owner").unwrap();
            } else {
                fs::create_dir(&marker).unwrap();
            }
            let target = sibling.join("missing/ledger");
            let result = resolve_consumed_ledger_dir_at(&target);
            assert!(
                result.is_err(),
                "a sibling checkout accepted the consumed ledger"
            );
            assert!(!sibling.join("missing").exists());
            assert!(resolve_existing_output_dir(&sibling).is_err());
        }
    }

    #[test]
    fn r6_ledger_refuses_an_existing_plain_leaf_below_a_redirected_parent() {
        let fixture = TempOutDir::new("ledger-ancestor");
        let via = fixture.0.join("via");
        let target = fixture.0.join("target");
        let leaf = target.join("ledger");
        fs::create_dir_all(&leaf).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &via).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // A directory junction needs no symlink privilege. Both names are local to the fixture.
            let result = std::process::Command::new("cmd.exe")
                .creation_flags(0x0800_0000)
                .current_dir(&fixture.0)
                .args(["/d", "/c", "mklink", "/J", "via", "target"])
                .output()
                .unwrap();
            assert!(result.status.success());
        }
        assert_eq!(
            fs::canonicalize(via.join("ledger")).unwrap(),
            fs::canonicalize(&leaf).unwrap()
        );
        let result = claim_consumed_receipt(&via.join("ledger"), "synthetic-ancestor", &fixture.0);
        #[cfg(unix)]
        fs::remove_file(&via).unwrap();
        #[cfg(windows)]
        fs::remove_dir(&via).unwrap();
        assert!(
            result.is_err(),
            "receipt marker followed a redirected ledger parent"
        );
        assert_eq!(fs::read_dir(&leaf).unwrap().count(), 0);
        claim_consumed_receipt(&leaf, "synthetic-ancestor", &fixture.0).unwrap();
        assert_eq!(fs::read_dir(&leaf).unwrap().count(), 1);
    }

    #[test]
    fn r6_ledger_requires_a_verified_checkout_before_creation() {
        let fixture = TempOutDir::new("r6-ledger");
        let target = fixture.0.join("new-ledger");
        let result = resolve_ledger_for_checkout(&target, Some(&fixture.0.join("unavailable")));
        assert!(result.is_err(), "unknown checkout accepted");
        assert!(!target.exists(), "validation must precede creation");
    }

    #[test]
    fn r5_07_ledger_containment_rejects_unnormalized_repo_path_before_creating_dir() {
        let fixture = TempOutDir::new("r5-07-checkout");
        let repo_root = fixture.0.join("repo");
        fs::create_dir(&repo_root).unwrap();
        let probe_name = "new-ledger";
        let probe_actual = repo_root.join(probe_name);
        let repo_parent = repo_root.parent().expect("repo parent");
        let repo_parent_plain = repo_parent.to_string_lossy();
        let repo_parent_plain = repo_parent_plain
            .strip_prefix(r"\\?\")
            .unwrap_or(&repo_parent_plain);
        let repo_leaf = repo_root.file_name().expect("repo leaf").to_string_lossy();
        let dotted = PathBuf::from(format!("{repo_parent_plain}/.//{repo_leaf}/{probe_name}"));
        let err = resolve_ledger_for_checkout(&dotted, Some(&repo_root))
            .expect_err("repo-interior ledger path with interior '.' and '//' must be rejected");
        assert!(
            !probe_actual.exists(),
            "rejected ledger path must not create any directory before containment failure (err={err})"
        );

        // Accepted disposable destination outside checkout succeeds and preserves one-use receipt accounting.
        let valid_base = TempOutDir::new("r5-07-valid");
        let valid_ledger = valid_base.0.join("nested").join("consumed-ledger");
        assert!(!valid_ledger.exists());
        let resolved = resolve_consumed_ledger_dir_at(&valid_ledger).unwrap();
        assert!(resolved.is_dir());
        let receipt_hash = "synthetic-receipt-r5-07-hash";
        claim_consumed_receipt(&resolved, receipt_hash, &valid_base.0).unwrap();
        let replay_err = claim_consumed_receipt(&resolved, receipt_hash, &valid_base.0)
            .expect_err("equivalent receipt must remain one-use in accepted ledger");
        assert!(replay_err.contains("already consumed"), "{replay_err}");
    }
}
