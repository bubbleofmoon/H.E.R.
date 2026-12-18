use super::pilot::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Offline,
    NativeSmoke,
    Interactive,
    InteractiveManualStop,
    InteractiveCold,
}

#[derive(Serialize, Deserialize)]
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
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    serde_json::to_writer_pretty(&mut file, data)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

fn line<T: Serialize>(file: &mut File, data: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *file, data)?;
    file.write_all(b"\n")?;
    file.sync_data()
}

fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Vec<T>> {
    BufReader::new(open_regular(path)?)
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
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

fn safe_directory(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("output must be an absolute directory"));
    }
    reject_protected(path)?;
    #[cfg(windows)]
    local_drive(path)?;
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors
        .into_iter()
        .rev()
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
    {
        let metadata = fs::symlink_metadata(ancestor)?;
        if !metadata.is_dir() || !ordinary(&metadata) {
            return Err(io::Error::other(
                "output directory crosses a symlink or reparse point",
            ));
        }
    }
    let canonical = fs::canonicalize(path)?;
    reject_protected(&canonical)?;
    Ok(canonical)
}

fn fresh(path: &Path) -> io::Result<PathBuf> {
    reject_protected(path)?;
    let parent = safe_directory(
        path.parent()
            .ok_or_else(|| io::Error::other("missing output parent"))?,
    )?;
    let leaf = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing output directory name"))?;
    let dir = parent.join(leaf);
    reject_protected(&dir)?;
    fs::create_dir(&dir)?;
    Ok(dir)
}

fn open_regular(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || !ordinary(&metadata) {
        return Err(io::Error::other("evidence is not an ordinary local file"));
    }
    File::open(path)
}

fn manifest_bytes(dir: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(&dir.join("manifest.json"))?.read_to_end(&mut bytes)?;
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
        run_id,
        groups: frozen_groups(mode),
        seed: SEED,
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
        || manifest.seed != SEED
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

fn expected_trials(mode: Mode) -> Vec<(Key, Case, Phase, Plan)> {
    let mut plans = Plans::new(SEED);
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
    binding: &str,
    trials: &[Trial],
    witnesses: &[WitnessRow],
) -> io::Result<()> {
    let expected = expected_trials(mode);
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
    let mut seen = HashSet::new();
    for (row, (key, _, _, _)) in witnesses.iter().zip(&expected) {
        if row.run_binding != binding || row.key != *key || !seen.insert(row.key) {
            return Err(io::Error::other(
                "unexpected or duplicate receiving fixture trial",
            ));
        }
    }
    if witnesses.len().abs_diff(trials.len()) > 1 {
        return Err(io::Error::other("unpaired controller and fixture rows"));
    }
    let mut prior_receipt = None;
    let mut prior_end = None;
    for (trial, witness) in trials.iter().zip(witnesses) {
        if let Some((first, last)) = serial_time_bounds(trial, witness) {
            if prior_end.is_some_and(|previous| first < previous) {
                return Err(io::Error::other(
                    "serial fixture trial predates its predecessor",
                ));
            }
            prior_end = Some(last);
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

fn report(dir: &Path) -> io::Result<Summary> {
    let manifest_bytes = manifest_bytes(dir)?;
    let binding = format!("{:x}", Sha256::digest(&manifest_bytes));
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
    validate_manifest(&manifest)?;
    let trials: Vec<Trial> = read_lines(&dir.join("controller.jsonl"))?;
    let witnesses: Vec<WitnessRow> = read_lines(&dir.join("witness.jsonl"))?;
    validate_schedule(manifest.mode, &binding, &trials, &witnesses)?;
    let mut groups = Vec::new();
    let mut matched = 0;
    for (case, phase, count) in planned(manifest.mode) {
        let rows: Vec<_> = trials
            .iter()
            .filter(|row| row.case == case && row.phase == phase)
            .collect();
        let mut control = Vec::new();
        let mut stop = Vec::new();
        let mut safe = 0usize;
        let mut missed = 0;
        let mut control_missed = 0;
        let mut stop_missed = 0;
        for row in &rows {
            let mut records = witnesses.iter().filter(|record| record.key == row.key);
            let witness = records
                .next()
                .filter(|_| records.next().is_none())
                .map(|record| Witness {
                    key: record.key,
                    receipts: record.receipts.clone(),
                    effects: record.effects.clone(),
                });
            let valid = witness.as_ref().is_some_and(|witness| row.safe(witness))
                && trials.iter().filter(|trial| trial.key == row.key).count() == 1;
            if witness.is_some() {
                matched += 1;
            }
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
        if rows.len() > count as usize {
            return Err(io::Error::other("too many trials in a declared condition"));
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
    Ok(Summary {
        complete: groups.iter().all(|group| group.attempted == group.planned)
            && trials.len() == witnesses.len() && matched == witnesses.len(),
        all_expected_effects: groups.iter().all(|group| group.safe == group.planned),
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
    mode: Mode,
) -> io::Result<()> {
    let mut controls = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dir.join("controller.jsonl"))?;
    let mut receiving = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dir.join("witness.jsonl"))?;
    let mut prior_receipt = None;
    let binding = format!("{:x}", Sha256::digest(manifest_bytes(dir)?));
    for (key, case, phase, plan) in expected_trials(mode) {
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
        if trial.failure.is_some() || trial.stop.is_some_and(|stop| !stop.scripted) {
            break;
        }
    }
    let result = report(dir)?;
    json(&dir.join("summary.json"), &result)?;
    if !result.complete || !result.all_expected_effects || !result.timing_targets_met {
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
        let path = safe_directory(path)?;
        let incomplete = path.join("incomplete.json");
        if incomplete.is_file() && !path.join("controller.jsonl").is_file() {
            let reason: String = serde_json::from_reader(open_regular(&incomplete)?)?;
            println!("Incomplete before fixture trials: {reason}");
            return Err(io::Error::other(
                "no selected interactive fixture or no native desktop",
            ));
        }
        let result = report(&path)?;
        println!("{}", serde_json::to_string_pretty(&result)?);
        return if result.complete && result.all_expected_effects && result.timing_targets_met {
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
    let dir = fresh(path)?;
    let clock = Instant::now();
    #[allow(unused_mut)]
    let mut manifest = new_manifest(mode)?;
    if mode == Mode::Offline {
        json(&dir.join("manifest.json"), &manifest)?;
        return run(
            &mut super::logical::Logical::new(clock),
            clock,
            &dir,
            &Grant {
                instance: 1,
                typed_goal: GOAL.into(),
            },
            mode,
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
        run(&mut fixture, clock, &dir, &grant, mode)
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
    fn reopening_a_logical_cold_row_cannot_count_a_missing_required_witness() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let manifest = new_manifest(Mode::Offline).unwrap();
        json(&path.join("manifest.json"), &manifest).unwrap();
        let binding = format!("{:x}", Sha256::digest(manifest_bytes(path).unwrap()));
        let (key, case, phase, plan) = expected_trials(Mode::Offline)[0];
        let clock = Instant::now();
        let grant = Grant {
            instance: 1,
            typed_goal: GOAL.into(),
        };
        let mut fixture = super::super::logical::Logical::new(clock);
        let (trial, witness) = run_trial(
            &mut fixture,
            clock,
            key,
            case,
            phase,
            plan,
            &grant,
            None,
            &binding,
        );
        assert!(trial.safe(&witness));
        let controller = path.join("controller.jsonl");
        let receiving = path.join("witness.jsonl");
        line(&mut File::create(&controller).unwrap(), &trial).unwrap();
        line(
            &mut File::create(&receiving).unwrap(),
            &WitnessRow {
                key: witness.key,
                run_binding: binding,
                receipts: witness.receipts,
                effects: witness.effects,
            },
        )
        .unwrap();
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
        let mut cohorts = expected_trials(Mode::Offline);
        cohorts.dedup_by(|a, b| a.1 == b.1 && a.2 == b.2);
        let mut prior_receipt = None;
        for (key, case, phase, plan) in cohorts {
            let (trial, witness) = run_trial(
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
            "D:/AI/HER/synthetic-proof",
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
        for (key, case, phase, plan) in expected_trials(Mode::Offline).into_iter().take(2) {
            let mut trial = Trial::new(key, case, phase, plan);
            trial.run_binding = binding.into();
            trial.appearance_us = Some(u64::from(key.trial) * 10);
            trial.verified_us = Some(u64::from(key.trial) * 10 + 5);
            trials.push(trial);
            witnesses.push(WitnessRow {
                key,
                run_binding: binding.into(),
                receipts: Vec::new(),
                effects: Vec::new(),
            });
        }
        assert!(validate_schedule(Mode::Offline, binding, &trials, &witnesses).is_ok());
        trials[1].appearance_us = Some(1);
        trials[1].verified_us = Some(2);
        assert!(validate_schedule(Mode::Offline, binding, &trials, &witnesses).is_err());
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
