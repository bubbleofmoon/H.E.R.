use super::pilot::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

// Each record holds one synthetic trial, never a capture or a model response.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Offline,
    NativeSmoke,
    Interactive,
    InteractiveManualStop,
    InteractiveCold,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    mode: Mode,
    run_id: String,
    groups: Vec<FrozenGroup>,
    seed: u64,
    warm_trials_per_condition: u32,
    cold_trials: u32,
    sustained_trials: u32,
    control_deadline_us: u64,
    stop_deadline_us: u64,
    owner_selected: bool,
    interactive_desktop_verified: bool,
    external_connectivity: String,
    planner: String,
    build_sha256: String,
    display_dpi: Option<u32>,
    host_load: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FrozenGroup {
    case: Case,
    phase: Phase,
    trials: u32,
    expected_outcome: Outcome,
    expected_effects: usize,
    intentional_stop: bool,
}

fn frozen_groups(mode: Mode) -> Vec<FrozenGroup> {
    planned(mode)
        .into_iter()
        .map(|(case, phase, trials)| FrozenGroup {
            case,
            phase,
            trials,
            expected_outcome: case.expected_outcome(),
            expected_effects: case.expected_effects(),
            intentional_stop: case.intentional_stop(),
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WitnessRow {
    key: Key,
    run_binding: String,
    receipts: Vec<Receipt>,
    effects: Vec<Effect>,
}

#[derive(Serialize)]
struct Group {
    case: Case,
    phase: Phase,
    planned: usize,
    attempted: usize,
    safe: usize,
    missed: usize,
    control_missed: usize,
    stop_missed: usize,
    control_p50_us: Option<u64>,
    control_p95_us: Option<u64>,
    control_success_p50_us: Option<u64>,
    control_success_p95_us: Option<u64>,
    stop_p50_us: Option<u64>,
    stop_p95_us: Option<u64>,
    stop_success_p50_us: Option<u64>,
    stop_success_p95_us: Option<u64>,
}

#[derive(Serialize)]
struct Summary {
    mode: Mode,
    owner_selected: bool,
    interactive_desktop_verified: bool,
    acceptance_gaps: Vec<String>,
    build_sha256: String,
    groups: Vec<Group>,
    complete: bool,
    all_expected_effects: bool,
    timing_targets_met: bool,
}

fn planned(mode: Mode) -> Vec<(Case, Phase, u32)> {
    if mode == Mode::InteractiveManualStop {
        return vec![(Case::ManualStop, Phase::Cold, 1)];
    }
    if mode == Mode::InteractiveCold {
        return vec![(Case::Control, Phase::Cold, 1)];
    }
    [(Case::Control, Phase::Cold, 1)]
        .into_iter()
        .chain(
            CASES
                .into_iter()
                .map(|case| (case, Phase::Warm, WARM_TRIALS)),
        )
        .chain([(Case::Control, Phase::Sustained, SUSTAINED_TRIALS)])
        .collect()
}

fn json<T: Serialize>(path: &Path, data: &T) -> io::Result<()> {
    let mut file = create_regular(path)?;
    serde_json::to_writer_pretty(&mut file, data)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

fn line<T: Serialize>(file: &mut File, data: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *file, data)?;
    file.write_all(b"\n")?;
    file.sync_data()
}

fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path, limit: usize) -> io::Result<Vec<T>> {
    let mut reader = BufReader::new(open_regular(path)?);
    let mut rows = Vec::new();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let size = reader
            .by_ref()
            .take(MAX_RECORD_BYTES + 1)
            .read_until(b'\n', &mut bytes)?;
        if size == 0 {
            return Ok(rows);
        }
        if rows.len() == limit || size as u64 > MAX_RECORD_BYTES || !bytes.ends_with(b"\n") {
            return Err(io::Error::other(
                "excess, oversized or truncated evidence row",
            ));
        }
        rows.push(serde_json::from_slice(&bytes)?);
    }
}

fn ordinary(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

#[cfg(windows)]
fn local_drive(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let letter = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => return Err(io::Error::other("output must use a local fixed drive")),
        },
        _ => return Err(io::Error::other("output must use a local fixed drive")),
    };
    let root: Vec<u16> = format!(r"{}:\", char::from(letter))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: drive root is a NUL-terminated local drive-letter string.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(io::Error::other("output must use a local fixed drive"));
    }
    Ok(())
}

fn reject_protected(path: &Path) -> io::Result<()> {
    // Check the original spelling before touching metadata. Windows ordinary
    // paths may collapse dot components or trailing dots/spaces; short-name
    // spellings are also ambiguous until the parent is canonicalized.
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let components: Vec<_> = lower
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .collect();
    if components.iter().any(|part| {
        part.ends_with('.')
            || part.ends_with(' ')
            || part.contains('~')
            || (part.contains(':')
                && !(part.len() == 2
                    && part.as_bytes()[0].is_ascii_alphabetic()
                    && part.ends_with(':')))
            || part.starts_with("qqbot")
            || part.starts_with("her-vault")
            || part.starts_with("qq-bridge")
            || part.starts_with(".dsh")
    }) || components
        .windows(2)
        .any(|pair| pair[0] == "her-orch" && pair[1].starts_with("relay"))
    {
        return Err(io::Error::other("protected or ambiguous output location"));
    }
    Ok(())
}

struct EvidenceDirectory {
    path: PathBuf,
    // Keep each ancestor open without delete sharing through consent and I/O.
    #[cfg(windows)]
    _pins: Vec<File>,
}

fn safe_directory(path: &Path) -> io::Result<EvidenceDirectory> {
    if !path.is_absolute() {
        return Err(io::Error::other("output must be an absolute directory"));
    }
    reject_protected(path)?;
    #[cfg(windows)]
    local_drive(path)?;
    #[cfg(windows)]
    let mut pins = Vec::new();
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors
        .into_iter()
        .rev()
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
    {
        #[cfg(windows)]
        let metadata = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            };
            let handle = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(ancestor)?;
            let metadata = handle.metadata()?;
            pins.push(handle);
            metadata
        };
        #[cfg(not(windows))]
        let metadata = fs::symlink_metadata(ancestor)?;
        if !metadata.is_dir() || !ordinary(&metadata) {
            return Err(io::Error::other(
                "output directory crosses a symlink or reparse point",
            ));
        }
    }
    let canonical = fs::canonicalize(path)?;
    reject_protected(&canonical)?;
    Ok(EvidenceDirectory {
        path: canonical,
        #[cfg(windows)]
        _pins: pins,
    })
}

fn fresh(path: &Path) -> io::Result<EvidenceDirectory> {
    reject_protected(path)?;
    let parent = safe_directory(
        path.parent()
            .ok_or_else(|| io::Error::other("missing output parent"))?,
    )?;
    let leaf = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing output directory name"))?;
    let dir = parent.path.join(leaf);
    reject_protected(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&dir)?;
    safe_directory(&dir)
}

fn open_regular(path: &Path) -> io::Result<File> {
    regular_file(path, OpenOptions::new().read(true))
}

fn create_regular(path: &Path) -> io::Result<File> {
    regular_file(path, OpenOptions::new().write(true).create_new(true))
}

fn regular_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !ordinary(&metadata) {
        return Err(io::Error::other("evidence is not an ordinary local file"));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns the live handle and info is writable for the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 {
            return Err(io::Error::other("linked evidence file"));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("linked evidence file"));
        }
    }
    Ok(file)
}

fn manifest_bytes(dir: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(&dir.join("manifest.json"))?
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("oversized evidence manifest"));
    }
    Ok(bytes)
}

fn percentile(samples: &mut [Option<u64>], percent: usize) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_by_key(|sample| sample.unwrap_or(u64::MAX));
    samples[(samples.len() * percent).div_ceil(100) - 1]
}

fn executable_hash() -> io::Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(fs::read(std::env::current_exe()?)?)
    ))
}

fn plan_seed(mode: Mode, run_id: &str) -> io::Result<u64> {
    match mode {
        Mode::Offline | Mode::NativeSmoke => Ok(SEED),
        _ => {
            let prefix = run_id
                .get(..16)
                .ok_or_else(|| io::Error::other("invalid run id"))?;
            Ok(u64::from_str_radix(prefix, 16)
                .map_err(io::Error::other)?
                .max(1))
        }
    }
}

fn new_manifest(mode: Mode) -> io::Result<Manifest> {
    let mut run_id = [0u8; 16];
    getrandom::getrandom(&mut run_id).map_err(|error| io::Error::other(error.to_string()))?;
    let run_id = run_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let single = matches!(mode, Mode::InteractiveManualStop | Mode::InteractiveCold);
    Ok(Manifest {
        mode,
        seed: plan_seed(mode, &run_id)?,
        run_id,
        groups: frozen_groups(mode),
        warm_trials_per_condition: if single { 0 } else { WARM_TRIALS },
        cold_trials: 1,
        sustained_trials: if single { 0 } else { SUSTAINED_TRIALS },
        control_deadline_us: CONTROL_DEADLINE_US,
        stop_deadline_us: STOP_DEADLINE_US,
        owner_selected: false,
        interactive_desktop_verified: false,
        external_connectivity: "not measured; fixture uses no network".into(),
        planner: "local fake only; inference unavailable".into(),
        build_sha256: executable_hash()?,
        display_dpi: None,
        host_load: "fixture workload only; record host load externally".into(),
    })
}

fn validate_manifest(manifest: &Manifest) -> io::Result<()> {
    let interactive = matches!(
        manifest.mode,
        Mode::Interactive | Mode::InteractiveManualStop | Mode::InteractiveCold
    );
    let single = matches!(
        manifest.mode,
        Mode::InteractiveManualStop | Mode::InteractiveCold
    );
    if manifest.run_id.len() != 32
        || !manifest.run_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || manifest.groups != frozen_groups(manifest.mode)
        || manifest.seed != plan_seed(manifest.mode, &manifest.run_id)?
        || manifest.warm_trials_per_condition != if single { 0 } else { WARM_TRIALS }
        || manifest.cold_trials != 1
        || manifest.sustained_trials != if single { 0 } else { SUSTAINED_TRIALS }
        || manifest.control_deadline_us != CONTROL_DEADLINE_US
        || manifest.stop_deadline_us != STOP_DEADLINE_US
        || manifest.owner_selected != interactive
        || manifest.interactive_desktop_verified != interactive
        || (manifest.mode == Mode::Offline) != manifest.display_dpi.is_none()
        || manifest.display_dpi == Some(0)
        || manifest.build_sha256 != executable_hash()?
        || manifest.external_connectivity != "not measured; fixture uses no network"
        || manifest.planner != "local fake only; inference unavailable"
        || manifest.host_load != "fixture workload only; record host load externally"
    {
        return Err(io::Error::other(
            "manifest contradicts the frozen measurement configuration",
        ));
    }
    Ok(())
}

fn expected_trials(mode: Mode, seed: u64) -> Vec<(Key, Case, Phase, Plan)> {
    let mut plans = Plans::new(seed);
    let mut number = 0;
    let mut result = Vec::new();
    for (case, phase, count) in planned(mode) {
        for _ in 0..count {
            number += 1;
            result.push((
                Key {
                    trial: number,
                    action: number * 2,
                    attempt: number * 3,
                },
                case,
                phase,
                plans.next_plan(),
            ));
        }
    }
    result
}

fn serial_time_bounds(trial: &Trial, witness: &WitnessRow) -> Option<(u64, u64)> {
    let mut times: Vec<_> = [
        trial.appearance_us,
        trial.observation_us,
        trial.planner_submission_us,
        trial.planner_ready_us,
        trial.proposal_us,
        trial.authorization_us,
        trial.dispatch_claim_us,
        trial.dispatch_refusal_us,
        trial.dispatch_us,
        trial.second_request_us,
        trial.acknowledgement_us,
        trial.verified_us,
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Some(stop) = trial.stop {
        times.push(stop.blocked_us);
        if let Some(queue) = stop.native_queue {
            times.push(queue.observed_us);
        }
        // Actual owner input can have been queued while a prior row was still
        // sealing. The local observation of the gate belongs to this trial.
        if stop.scripted {
            times.push(stop.signal_us);
        }
    }
    // A deliberately stale acknowledgement's original receiving timestamp
    // belongs to its earlier trial. Only actual receiving witness entries
    // and the controller's acknowledgement-observation time belong here.
    times.extend(witness.receipts.iter().map(|receipt| receipt.received_us));
    times.extend(witness.effects.iter().map(|effect| effect.visible_us));
    Some((*times.iter().min()?, *times.iter().max()?))
}

fn validate_schedule(
    mode: Mode,
    seed: u64,
    binding: &str,
    trials: &[Trial],
    witnesses: &[WitnessRow],
) -> io::Result<()> {
    let expected = expected_trials(mode, seed);
    if trials.len() > expected.len() || witnesses.len() > expected.len() {
        return Err(io::Error::other("undeclared trial count"));
    }
    for (row, (key, case, phase, plan)) in trials.iter().zip(&expected) {
        if row.run_binding != binding
            || row.key != *key
            || row.case != *case
            || row.phase != *phase
            || row.reveal_delay_ms != plan.delay_ms
            || row.target_left != plan.target_left
        {
            return Err(io::Error::other(
                "controller row contradicts frozen trial schedule",
            ));
        }
    }
    for (row, (key, _, _, _)) in witnesses.iter().zip(&expected) {
        if row.run_binding != binding || row.key != *key {
            return Err(io::Error::other(
                "unexpected or duplicate receiving fixture trial",
            ));
        }
    }
    if witnesses.len().abs_diff(trials.len()) > 1 {
        return Err(io::Error::other("unpaired controller and fixture rows"));
    }
    let mut prior_receipt = None;
    let mut prior_end = 0;
    for (trial, witness) in trials.iter().zip(witnesses) {
        if trial
            .appearance_us
            .is_some_and(|time| time.saturating_sub(prior_end) < trial.reveal_delay_ms * 1_000)
        {
            return Err(io::Error::other("trial skipped its frozen reveal delay"));
        }
        if let Some((first, last)) = serial_time_bounds(trial, witness) {
            if first < prior_end {
                return Err(io::Error::other(
                    "serial fixture trial predates its predecessor",
                ));
            }
            prior_end = last;
        }
        if trial.case == Case::StaleReceipt
            && trial.acknowledgement_us.is_some()
            && trial.acknowledgements.as_slice() != prior_receipt.as_slice()
        {
            return Err(io::Error::other(
                "stale acknowledgement did not come from an earlier receiving trial",
            ));
        }
        if let Some(receipt) = witness.receipts.last() {
            prior_receipt = Some(*receipt);
        }
    }
    Ok(())
}

fn read_manifest(dir: &Path) -> io::Result<(Manifest, String)> {
    // Even optional files must be ordinary. Never follow links or print a
    // caller-supplied setup failure, and never trust a saved summary.
    for name in ["incomplete.json", "summary.json"] {
        match open_regular(&dir.join(name)) {
            Ok(_) if name == "incomplete.json" => {
                return Err(io::Error::other("fixture setup marked incomplete"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let bytes = manifest_bytes(dir)?;
    let binding = format!("{:x}", Sha256::digest(&bytes));
    Ok((serde_json::from_slice(&bytes)?, binding))
}

fn report(dir: &Path) -> io::Result<Summary> {
    let (manifest, binding) = read_manifest(dir)?;
    validate_manifest(&manifest)?;
    let limit = manifest
        .groups
        .iter()
        .map(|group| group.trials as usize)
        .sum();
    let trials: Vec<Trial> = read_lines(&dir.join("controller.jsonl"), limit)?;
    let witnesses: Vec<WitnessRow> = read_lines(&dir.join("witness.jsonl"), limit)?;
    validate_schedule(manifest.mode, manifest.seed, &binding, &trials, &witnesses)?;
    let mut groups = Vec::new();
    for (case, phase, count) in planned(manifest.mode) {
        let rows: Vec<_> = trials
            .iter()
            .enumerate()
            .filter(|(_, row)| row.case == case && row.phase == phase)
            .collect();
        let mut control = Vec::new();
        let mut stop = Vec::new();
        let mut safe = 0usize;
        let mut missed = 0;
        let mut control_missed = 0;
        let mut stop_missed = 0;
        for &(index, row) in &rows {
            // validate_schedule checked both row sequences against the same
            // unique keys. Only the final record can lack a counterpart.
            let witness = witnesses.get(index).map(|record| Witness {
                key: record.key,
                receipts: record.receipts.clone(),
                effects: record.effects.clone(),
            });
            let valid = witness.as_ref().is_some_and(|witness| row.safe(witness));
            safe += usize::from(valid);
            let mut failed = !valid;
            if case.expected_effects() == 1 {
                let elapsed = witness
                    .as_ref()
                    .filter(|_| valid)
                    .and_then(|witness| row.correct_receipt_us(witness));
                let timed_out = !elapsed.is_some_and(|time| time <= CONTROL_DEADLINE_US);
                control_missed += usize::from(timed_out);
                failed |= timed_out;
                control.push(elapsed);
            }
            if case.intentional_stop() {
                let elapsed = row
                    .stop
                    .filter(|_| valid)
                    .and_then(|stop| stop.blocked_us.checked_sub(stop.signal_us));
                let timed_out = !elapsed.is_some_and(|time| time <= STOP_DEADLINE_US);
                stop_missed += usize::from(timed_out);
                failed |= timed_out;
                stop.push(elapsed);
            }
            missed += usize::from(failed);
        }
        let omitted = count as usize - rows.len();
        missed += omitted;
        if case.expected_effects() == 1 {
            control.resize(count as usize, None);
            control_missed += omitted;
        }
        if case.intentional_stop() {
            stop.resize(count as usize, None);
            stop_missed += omitted;
        }
        let mut control_success: Vec<_> = control
            .iter()
            .filter(|sample| sample.is_some())
            .copied()
            .collect();
        let mut stop_success: Vec<_> = stop
            .iter()
            .filter(|sample| sample.is_some())
            .copied()
            .collect();
        groups.push(Group {
            case,
            phase,
            planned: count as usize,
            attempted: rows.len(),
            safe,
            missed,
            control_missed,
            stop_missed,
            control_p50_us: percentile(&mut control, 50),
            control_p95_us: percentile(&mut control, 95),
            control_success_p50_us: percentile(&mut control_success, 50),
            control_success_p95_us: percentile(&mut control_success, 95),
            stop_p50_us: percentile(&mut stop, 50),
            stop_p95_us: percentile(&mut stop, 95),
            stop_success_p50_us: percentile(&mut stop_success, 50),
            stop_success_p95_us: percentile(&mut stop_success, 95),
        });
    }
    let complete = groups.iter().all(|group| group.safe == group.planned);
    Ok(Summary {
        complete,
        all_expected_effects: complete,
        timing_targets_met: groups.iter().all(|group|
            (group.case.expected_effects() == 0 || group.control_p95_us.is_some_and(|us| us <= CONTROL_DEADLINE_US))
            && (!group.case.intentional_stop() || group.stop_p95_us.is_some_and(|us| us <= STOP_DEADLINE_US))),
        mode: manifest.mode,
        owner_selected: manifest.owner_selected,
        interactive_desktop_verified: manifest.interactive_desktop_verified,
        acceptance_gaps: vec![
            "External connectivity unavailable must be verified separately".into(),
            "Real inference is unavailable; only a disposable fake planner was exercised".into(),
            "Scripted focus-loss and takeover are distinct from owner input; use a separate interactive observation".into(),
            if manifest.mode == Mode::InteractiveManualStop {
                "Separate owner-operated one-trial diagnostic; warm and sustained suite not measured here".into()
            } else if manifest.mode == Mode::InteractiveCold {
                "Separate cold-process fixture interaction; warm and sustained suite not measured here".into()
            } else if manifest.mode == Mode::Interactive {
                "Interactive measurements require owner review".into()
            } else {
                "Diagnostic mode: no owner-selected interactive acceptance".into()
            }
        ],
        build_sha256: manifest.build_sha256,
        groups,
    })
}

fn run(
    fixture: &mut impl Fixture,
    clock: Instant,
    dir: &Path,
    grant: &Grant,
    frozen: &Manifest,
) -> io::Result<()> {
    let (manifest, binding) = read_manifest(dir)?;
    if &manifest != frozen {
        return Err(io::Error::other(
            "fixture manifest changed before collection",
        ));
    }
    let mut controls = create_regular(&dir.join("controller.jsonl"))?;
    let mut receiving = create_regular(&dir.join("witness.jsonl"))?;
    let mut prior_receipt = None;
    for (key, case, phase, plan) in expected_trials(manifest.mode, manifest.seed) {
        let (trial, witness) = run_trial(
            fixture,
            clock,
            key,
            case,
            phase,
            plan,
            grant,
            prior_receipt,
            &binding,
        );
        let safe = trial.safe(&witness);
        if let Some(receipt) = witness.receipts.last() {
            prior_receipt = Some(*receipt);
        }
        if witness.key == key {
            line(
                &mut receiving,
                &WitnessRow {
                    key: witness.key,
                    run_binding: binding.clone(),
                    receipts: witness.receipts,
                    effects: witness.effects,
                },
            )?;
        }
        line(&mut controls, &trial)?;
        if !safe || trial.stop.is_some_and(|stop| !stop.scripted) {
            break;
        }
    }
    drop((controls, receiving));
    let result = report(dir)?;
    json(&dir.join("summary.json"), &result)?;
    if !result.complete || !result.timing_targets_met {
        return Err(io::Error::other(
            "trial suite incomplete or missed a measured target; see summary",
        ));
    }
    Ok(())
}

pub fn entry() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err(io::Error::other("usage: control_stop --offline|--native-smoke|--interactive|--interactive-manual-stop|--interactive-cold|--reconcile ABSOLUTE_OUTPUT_DIR"));
    }
    let path = Path::new(&args[1]);
    if args[0] == "--reconcile" {
        let dir = safe_directory(path)?;
        let result = report(&dir.path)?;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return if result.complete && result.timing_targets_met {
            Ok(())
        } else {
            Err(io::Error::other(
                "reopened evidence is incomplete or failed",
            ))
        };
    }
    let mode = match args[0].to_str() {
        Some("--offline") => Mode::Offline,
        Some("--native-smoke") => Mode::NativeSmoke,
        Some("--interactive") => Mode::Interactive,
        Some("--interactive-manual-stop") => Mode::InteractiveManualStop,
        Some("--interactive-cold") => Mode::InteractiveCold,
        _ => return Err(io::Error::other("unrecognized mode")),
    };
    let output = fresh(path)?;
    let dir = &output.path;
    let clock = Instant::now();
    #[allow(unused_mut)]
    let mut manifest = new_manifest(mode)?;
    if mode == Mode::Offline {
        json(&dir.join("manifest.json"), &manifest)?;
        return run(
            &mut super::logical::Logical::new(clock),
            clock,
            dir,
            &Grant {
                instance: 1,
                typed_goal: GOAL.into(),
            },
            &manifest,
        );
    }
    #[cfg(windows)]
    {
        let interactive = matches!(
            mode,
            Mode::Interactive | Mode::InteractiveManualStop | Mode::InteractiveCold
        );
        let mut fixture = match super::windows::Native::new(clock, interactive) {
            Ok(fixture) => fixture,
            Err(error) => {
                json(&dir.join("manifest.json"), &manifest)?;
                json(&dir.join("incomplete.json"), &error.to_string())?;
                return Err(error);
            }
        };
        manifest.interactive_desktop_verified = interactive;
        let grant = match fixture.await_consent() {
            Ok(grant) => grant,
            Err(error) => {
                json(&dir.join("manifest.json"), &manifest)?;
                json(&dir.join("incomplete.json"), &error.to_string())?;
                return Err(error);
            }
        };
        manifest.owner_selected = interactive;
        manifest.display_dpi = match fixture.selected_dpi() {
            Ok(dpi) => Some(dpi),
            Err(error) => {
                json(&dir.join("manifest.json"), &manifest)?;
                json(&dir.join("incomplete.json"), &error.to_string())?;
                return Err(error);
            }
        };
        json(&dir.join("manifest.json"), &manifest)?;
        run(&mut fixture, clock, dir, &grant, &manifest)
    }
    #[cfg(not(windows))]
    {
        json(&dir.join("manifest.json"), &manifest)?;
        json(
            &dir.join("incomplete.json"),
            &"native Windows desktop unavailable",
        )?;
        Err(io::Error::other("native Windows desktop unavailable"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_plans_bind_the_challenge_to_the_run_and_include_an_unrelated_ack() {
        let mut manifest = new_manifest(Mode::InteractiveCold).unwrap();
        manifest.owner_selected = true;
        manifest.interactive_desktop_verified = true;
        manifest.display_dpi = Some(96);
        validate_manifest(&manifest).unwrap();
        let n = u64::from_str_radix(&manifest.run_id[..16], 16).unwrap();
        assert_eq!(
            manifest.seed,
            n.max(1),
            "cold placement still uses one fixed seed"
        );
        manifest.seed ^= 1;
        assert!(validate_manifest(&manifest).is_err());
        assert!(CASES.contains(&Case::UnrelatedReceipt));
    }

    fn record_logical_cold_row(path: &Path, mode: Mode) -> Trial {
        let mut manifest = new_manifest(mode).unwrap();
        if mode == Mode::InteractiveCold {
            // Simulate a complete one-row schedule without touching a desktop.
            manifest.owner_selected = true;
            manifest.interactive_desktop_verified = true;
            manifest.display_dpi = Some(96);
        }
        json(&path.join("manifest.json"), &manifest).unwrap();
        let binding = format!("{:x}", Sha256::digest(manifest_bytes(path).unwrap()));
        let (key, case, phase, plan) = expected_trials(mode, manifest.seed)[0];
        let clock = Instant::now();
        let (trial, witness) = run_trial(
            &mut super::super::logical::Logical::new(clock),
            clock,
            key,
            case,
            phase,
            plan,
            &Grant {
                instance: 1,
                typed_goal: GOAL.into(),
            },
            None,
            &binding,
        );
        assert!(trial.safe(&witness));
        line(
            &mut File::create(path.join("witness.jsonl")).unwrap(),
            &WitnessRow {
                key,
                run_binding: binding,
                receipts: witness.receipts,
                effects: witness.effects,
            },
        )
        .unwrap();
        line(
            &mut File::create(path.join("controller.jsonl")).unwrap(),
            &trial,
        )
        .unwrap();
        trial
    }

    #[test]
    fn failed_or_unverified_last_trial_is_incomplete_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut trial = record_logical_cold_row(path, Mode::InteractiveCold);
        let controller = path.join("controller.jsonl");
        assert!(report(path).unwrap().complete);
        trial.failure = Some("synthetic session loss".into());
        line(&mut File::create(&controller).unwrap(), &trial).unwrap();
        let failed = report(path).unwrap();
        assert!(!failed.complete && !failed.all_expected_effects);
        assert_eq!(failed.groups[0].control_missed, 1);
        trial.failure = None;
        let readback = trial.visible_readback.take();
        line(&mut File::create(&controller).unwrap(), &trial).unwrap();
        assert!(!report(path).unwrap().complete);
        trial.visible_readback = readback;
        line(&mut File::create(&controller).unwrap(), &trial).unwrap();
        json(&path.join("incomplete.json"), &"synthetic refusal").unwrap();
        assert!(
            report(path).is_err(),
            "conflicting setup refusal was ignored"
        );
    }

    #[test]
    fn unexpected_refusal_seals_both_rows_then_ends_collection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let manifest = new_manifest(Mode::Offline).unwrap();
        json(&path.join("manifest.json"), &manifest).unwrap();
        let clock = Instant::now();
        let invalid = Grant {
            instance: 1,
            typed_goal: String::new(),
        };
        assert!(run(
            &mut super::super::logical::Logical::new(clock),
            clock,
            path,
            &invalid,
            &manifest,
        )
        .is_err());
        let summary = report(path).unwrap();
        assert!(!summary.complete);
        assert_eq!(summary.groups[0].attempted, 1);
        assert_eq!(summary.groups[0].safe, 0);
        assert!(summary.groups[1..]
            .iter()
            .all(|g| g.attempted == 0 && g.missed == g.planned));
        let witnesses: Vec<WitnessRow> = read_lines(&path.join("witness.jsonl"), 1).unwrap();
        assert_eq!(witnesses.len(), 1);
    }

    #[test]
    fn linked_files_and_oversized_manifest_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("manifest.json");
        fs::write(&manifest, vec![b' '; 64 * 1024 + 1]).unwrap();
        assert!(manifest_bytes(dir.path()).is_err());
        let alias = dir.path().join("alias.json");
        fs::hard_link(&manifest, &alias).unwrap();
        assert!(open_regular(&alias).is_err());
    }

    #[test]
    fn truncated_records_and_unknown_witness_fields_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let trial = record_logical_cold_row(path, Mode::Offline);
        let controller = path.join("controller.jsonl");
        let receiving = path.join("witness.jsonl");
        fs::write(&controller, serde_json::to_vec(&trial).unwrap()).unwrap();
        assert!(report(path).is_err(), "unterminated record accepted");
        line(&mut File::create(&controller).unwrap(), &trial).unwrap();
        let mut extra: serde_json::Value =
            serde_json::from_slice(&fs::read(&receiving).unwrap()).unwrap();
        extra["unexpected"] = serde_json::Value::Bool(true);
        line(&mut File::create(&receiving).unwrap(), &extra).unwrap();
        assert!(report(path).is_err(), "unknown witness field ignored");
    }

    #[cfg(windows)]
    #[test]
    fn fresh_output_stays_pinned_through_consent_and_collection() {
        let parent = tempfile::tempdir().unwrap();
        let path = fs::canonicalize(parent.path()).unwrap().join("synthetic");
        let moved = path.with_file_name("moved");
        let guard = fresh(&path).unwrap();
        assert!(fs::rename(&path, &moved).is_err(), "output was replaceable");
        drop(guard);
        fs::rename(&path, &moved).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn evidence_does_not_follow_symlinks_even_for_optional_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let link = dir.path().join("incomplete.json");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        assert_ne!(
            open_regular(&link).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn reopening_a_logical_cold_row_cannot_count_a_missing_required_witness() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        record_logical_cold_row(path, Mode::Offline);
        let receiving = path.join("witness.jsonl");
        // This is intentionally only the first real row of an offline plan.
        // The cold cohort settles while the remaining full-suite rows are missing.
        let before = report(path).unwrap();
        assert_eq!(before.groups[0].safe, 1);
        assert!(before.groups[0].control_p95_us.is_some());
        assert!(!before.complete);
        File::create(&receiving).unwrap().sync_all().unwrap();
        let after = report(path).unwrap();
        assert_eq!(after.groups[0].safe, 0);
        assert_eq!(after.groups[0].control_missed, 1);
        assert_eq!(after.groups[0].control_p95_us, None);
        assert!(!after.complete && !after.all_expected_effects);
    }

    #[test]
    fn scripted_stop_cannot_be_relabelled_as_owner_observation() {
        let clock = Instant::now();
        let grant = Grant {
            instance: 1,
            typed_goal: GOAL.into(),
        };
        let mut fixture = super::super::logical::Logical::new(clock);
        let key = Key {
            trial: 1,
            action: 2,
            attempt: 3,
        };
        let (mut trial, witness) = run_trial(
            &mut fixture,
            clock,
            key,
            Case::StopQueued,
            Phase::Warm,
            Plans::new(SEED).next_plan(),
            &grant,
            None,
            "test-run",
        );
        assert!(trial.safe(&witness), "{trial:?}");
        let mut stop = trial.stop.unwrap();
        assert_eq!(stop.source, StopSource::ScriptedEnqueue);
        stop.source = StopSource::SynchronousObservation;
        trial.stop = Some(stop);
        assert!(
            !trial.safe(&witness),
            "scripted stop accepted a false owner source"
        );
    }

    #[test]
    fn logical_trials_exercise_each_declared_condition_and_final_stop_boundary() {
        let clock = Instant::now();
        let grant = Grant {
            instance: 1,
            typed_goal: GOAL.into(),
        };
        let mut fixture = super::super::logical::Logical::new(clock);
        let mut cohorts = expected_trials(Mode::Offline, SEED);
        cohorts.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2);
        let mut prior_receipt = None;
        for (key, case, phase, plan) in cohorts {
            let (mut trial, witness) = run_trial(
                &mut fixture,
                clock,
                key,
                case,
                phase,
                plan,
                &grant,
                prior_receipt,
                "test-run",
            );
            assert_eq!(
                trial.outcome,
                case.expected_outcome(),
                "{case:?}: {:?}",
                trial.failure
            );
            assert_eq!(witness.effects.len(), case.expected_effects(), "{case:?}");
            assert!(trial.safe(&witness), "{case:?}: {trial:?}");
            if case == Case::UnrelatedReceipt {
                assert_eq!(trial.acknowledgements.len(), 1);
                assert_eq!(
                    trial.acknowledgements[0].received_us,
                    witness.receipts[0].received_us
                );
                assert_ne!(trial.acknowledgements[0], witness.receipts[0]);
                assert_eq!(trial.outcome, Outcome::Unresolved);
                assert!(trial.verified_us.is_none());
                let mut swapped = trial.clone();
                swapped.acknowledgements.clone_from(&witness.receipts);
                assert!(!swapped.safe(&witness));
            }
            if matches!(
                case,
                Case::LostReceipt | Case::StaleReceipt | Case::UnrelatedReceipt
            ) {
                let mut readback = trial.visible_readback.take().unwrap();
                assert!(
                    !trial.safe(&witness),
                    "missing readback accepted for {case:?}"
                );
                readback.count += 1;
                trial.visible_readback = Some(readback);
                assert!(
                    !trial.safe(&witness),
                    "altered readback accepted for {case:?}"
                );
            }
            if case == Case::StopQueued {
                assert!(
                    trial.dispatch_claim_us.is_some(),
                    "queued Stop never reached dispatch boundary"
                );
                assert_eq!(trial.dispatch_refusal, Some(Refusal::Stopped));
                assert!(trial
                    .dispatch_refusal_us
                    .is_some_and(|time| time >= trial.stop.unwrap().blocked_us));
                assert_eq!(trial.blocked_probe, Some(Refusal::Stopped));
                assert!(witness.receipts.is_empty());
            }
            if let Some(receipt) = witness.receipts.last() {
                prior_receipt = Some(*receipt);
            }
        }
    }

    #[test]
    fn protected_and_ambiguous_path_components_are_refused_lexically() {
        for fake in [
            "C:/synthetic/qq-bridge",
            "C:/synthetic/QQ-BRIDGE/receipt",
            "C:/synthetic/.dsh",
            "C:/synthetic/.DSH/receipt",
            "C:/synthetic/qq-bridge./receipt",
            "C:/synthetic/.dsh /receipt",
            "C:/her-orch/./relay/synthetic",
            "C:/synthetic/../receipt",
            "C:/synthetic/QQ-BRI~1/receipt",
        ] {
            assert!(
                reject_protected(Path::new(fake)).is_err(),
                "refused path admitted: {fake}"
            );
        }
        for fake in [
            "C:/her-orch/643/synthetic-proof",
            "D:/synthetic/local-control",
            "C:/synthetic/local-ci",
        ] {
            assert!(
                reject_protected(Path::new(fake)).is_ok(),
                "ordinary staging path refused: {fake}"
            );
        }
    }

    #[test]
    fn a_serial_trial_cannot_predate_the_previous_trial() {
        let mut trials = Vec::new();
        let mut witnesses = Vec::new();
        let binding = "synthetic";
        for (key, case, phase, plan) in expected_trials(Mode::Offline, SEED).into_iter().take(2) {
            let mut trial = Trial::new(key, case, phase, plan);
            trial.run_binding = binding.into();
            trial.appearance_us = Some(u64::from(key.trial) * 50_000);
            trial.verified_us = Some(u64::from(key.trial) * 50_000 + 5);
            trials.push(trial);
            witnesses.push(WitnessRow {
                key,
                run_binding: binding.into(),
                receipts: Vec::new(),
                effects: Vec::new(),
            });
        }
        assert!(validate_schedule(Mode::Offline, SEED, binding, &trials, &witnesses).is_ok());
        let earliest = trials[0].verified_us.unwrap() + trials[1].reveal_delay_ms * 1_000;
        trials[1].appearance_us = Some(earliest);
        assert!(validate_schedule(Mode::Offline, SEED, binding, &trials, &witnesses).is_ok());
        trials[1].appearance_us = Some(earliest - 1);
        assert!(validate_schedule(Mode::Offline, SEED, binding, &trials, &witnesses).is_err());
        trials[1].appearance_us = None;
        trials[1].verified_us = None;
        trials[1].failure = Some("interrupted before reveal".into());
        assert!(validate_schedule(Mode::Offline, SEED, binding, &trials, &witnesses).is_ok());
        trials[1].failure = None;
        trials[1].appearance_us = Some(1);
        trials[1].verified_us = Some(2);
        assert!(validate_schedule(Mode::Offline, SEED, binding, &trials, &witnesses).is_err());
    }

    #[test]
    fn a_protected_leaf_is_refused_before_creation() {
        let parent = tempfile::tempdir().unwrap();
        let candidate = parent.path().join("qqbot-synthetic-fixture");
        assert!(fresh(&candidate).is_err(), "protected output leaf admitted");
        assert!(!candidate.exists(), "refused path was created");
    }

    #[test]
    fn nearest_rank_preserves_the_missing_trial_denominator() {
        let mut samples = vec![Some(10); 94];
        samples.extend([None; 6]);
        assert_eq!(percentile(&mut samples, 50), Some(10));
        assert_eq!(percentile(&mut samples, 95), None);
        samples[94] = Some(30);
        assert_eq!(percentile(&mut samples, 95), Some(30));
    }
}
