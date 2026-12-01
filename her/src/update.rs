//! Shared release handover admission and read-only trial image authority.
use crate::{install_root::InstallRoot, process_identity::ProcessIdentity, release_store};
use std::{
    fs,
    path::{Path, PathBuf},
};
pub fn release_path(root: &InstallRoot, tag: &str) -> Result<PathBuf, String> {
    release_store::version(tag).ok_or("release tag must be vX.Y.Z")?;
    let path = root.root().join("releases").join(tag);
    if !path.is_dir() {
        return Err("installed release directory unavailable".into());
    }
    release_store::directory(&path)?;
    Ok(path)
}

fn installed_metadata(root: &InstallRoot, tag: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    use crate::release_signature::{
        MAX_CHECKSUM_BYTES, MAX_SIGNATURE_BYTES, REFUSED, SIGNATURE_NAME,
    };
    let path = release_path(root, tag)?;
    let sums = release_store::read_bounded(&path.join("SHA256SUMS"), MAX_CHECKSUM_BYTES)
        .map_err(|_| REFUSED)?;
    let signature = release_store::read_bounded(&path.join(SIGNATURE_NAME), MAX_SIGNATURE_BYTES)
        .map_err(|_| REFUSED)?;
    Ok((sums, signature))
}
/// Hashes every image once and returns the fixed helper's verified bytes, so publication
/// never rereads a file that could have changed after verification.
fn verify_images(root: &InstallRoot, tag: &str, sums: &[u8]) -> Result<Vec<u8>, String> {
    use sha2::{Digest, Sha256};
    let path = release_path(root, tag)?;
    let hashes = release_store::sums(sums)?;
    let mut helper = Vec::new();
    for name in release_store::IMAGES {
        let file = path.join(name);
        let meta = fs::symlink_metadata(&file).map_err(|_| "installed image unavailable")?;
        if !meta.is_file() || crate::guarded_file::is_link(&meta) {
            return Err("installed image is redirected".into());
        }
        let bytes = fs::read(file).map_err(|_| "installed image unreadable")?;
        if format!("{:x}", Sha256::digest(&bytes)) != hashes[name] {
            return Err("installed image checksum mismatch".into());
        }
        if name == "herupdate.exe" {
            helper = bytes;
        }
    }
    Ok(helper)
}
/// Verified installed metadata supplies authority; staging cannot replace a valid selection.
pub(crate) struct Authority {
    pub current: Option<String>,
    identity: crate::release_signature::Identity,
    #[allow(dead_code)] // Used by the her/her-cli binaries.
    pub stamp: String,
    checksum: Vec<u8>,
    /// Selected current whose own metadata no longer verifies (authority was recovered).
    pub lost: Option<String>,
}
/// Reason recorded once when another installed release supplies current's authority.
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub(crate) const LOST_CURRENT: &str =
    "current release metadata unverifiable; using verified installed authority";
/// Read-only: callers on read paths never alert. Admission uses `admitted_authority`.
pub(crate) fn authority(root: &InstallRoot) -> Result<Authority, String> {
    let current = link_tag(root, "current");
    if let Ok(Some(tag)) = &current {
        if let Ok(authority) = installed_authority(root, tag) {
            return Ok(authority);
        }
    }
    let mut authority = recovered_authority(root)?;
    authority.lost = current.ok().flatten();
    Ok(authority)
}
/// Check/install admission records a refusal or recovered authority as one alert.
/// `restore_gate` is the update-restore gate when the caller already holds it;
/// `lost_alerted` is the lost current already alerted (`None` alerts it again).
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub(crate) fn admitted_authority(
    root: &InstallRoot,
    restore_gate: Option<&fs::File>,
    lost_alerted: &mut Option<String>,
) -> Result<Authority, String> {
    let authority = authority(root);
    admission_alert(root, &authority, restore_gate, lost_alerted)?;
    authority
}
/// Admission alerts never replace an undelivered alert or a rollback in progress.
/// A lost current alerts once per `lost_alerted` memory; a refusal on every admission.
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub(crate) fn admission_alert(
    root: &InstallRoot,
    authority: &Result<Authority, String>,
    restore_gate: Option<&fs::File>,
    lost_alerted: &mut Option<String>,
) -> Result<(), String> {
    let (failed, reason) = match authority {
        Ok(authority) => match &authority.lost {
            Some(tag) if lost_alerted.as_ref() != Some(tag) => (tag.clone(), LOST_CURRENT),
            Some(_) => return Ok(()),
            None => {
                *lost_alerted = None;
                return Ok(());
            }
        },
        Err(_) => (
            link_tag(root, "current")
                .ok()
                .flatten()
                .unwrap_or_else(|| "unselected".into()),
            crate::release_signature::REFUSED,
        ),
    };
    let _gate = alert_gate(root)?;
    if let Ok(Some(alert)) = read_alert(root) {
        if !alert.delivered || alert.rollback == "pending" && rollback_active(root, restore_gate) {
            return Ok(());
        }
    }
    let mut alert = UpdateAlert::new(&failed, "unchanged", reason);
    alert.rollback = "preserved".into();
    store_alert(root, &alert)?;
    if reason == LOST_CURRENT {
        *lost_alerted = Some(failed);
    }
    Ok(())
}
fn restore_gate_path(root: &InstallRoot) -> PathBuf {
    root.root().join("runtime/data/locks/update-restore.lock")
}
/// A rollback holds the update-restore gate throughout, so a `pending` alert is still in
/// progress only while someone else holds that gate; otherwise its helper died and it is stale.
/// Strictly non-blocking (`try_lock` via `gate_contended`): never creates directories or treats
/// redirect/I/O errors as active rollback.
#[allow(dead_code)] // Used by admission_alert in her/her-cli.
fn rollback_active(root: &InstallRoot, restore_gate: Option<&fs::File>) -> bool {
    restore_gate.is_none() && release_store::gate_contended(&restore_gate_path(root))
}
/// Only contention on the update-restore gate means a rollback may still be running; any other
/// gate failure leaves an alert deliverable, so a broken lock path cannot suppress delivery.
#[allow(dead_code)] // Used by claim_alert in her/her-cli.
fn restore_gate_contended(root: &InstallRoot) -> bool {
    release_store::gate_contended(&restore_gate_path(root))
}
fn recovered_authority(root: &InstallRoot) -> Result<Authority, String> {
    use crate::release_signature;
    // The newest verified recorded selection wins: last-good, or the lost current
    // retained by an interrupted switch, so an older last-good cannot lower its floor.
    let mut recorded = ["last-good", ".last-good-previous", ".current-previous"]
        .iter()
        .filter_map(|name| link_tag(root, name).ok().flatten())
        .filter_map(|tag| Some((release_store::version(&tag)?, tag)))
        .collect::<Vec<_>>();
    recorded.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, tag) in recorded {
        if let Ok(authority) = installed_authority(root, &tag) {
            return Ok(authority);
        }
    }
    let releases = root.root().join("releases");
    let mut occupied = [
        "current",
        "last-good",
        ".current-previous",
        ".last-good-previous",
    ]
    .iter()
    .any(|name| fs::symlink_metadata(root.root().join(name)).is_ok());
    let mut candidates = Vec::new();
    match fs::symlink_metadata(&releases) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(release_signature::REFUSED.into()),
        Ok(_) => {
            release_store::directory(&releases)?;
            for entry in fs::read_dir(&releases).map_err(|_| release_signature::REFUSED)? {
                let entry = entry.map_err(|_| release_signature::REFUSED)?;
                let name = entry.file_name();
                let tag = name.to_string_lossy();
                let meta =
                    fs::symlink_metadata(entry.path()).map_err(|_| release_signature::REFUSED)?;
                // Private, unpublished staging is not an installed release.
                if tag.starts_with(".staging-her-release-v1-") {
                    continue;
                }
                // Non-versioned local/bootstrap folders (including the invoking
                // image's) are not installed releases and never occupy the root.
                let Some(version) = release_store::version(&tag) else {
                    continue;
                };
                if meta.is_dir() || crate::guarded_file::is_link(&meta) {
                    occupied = true;
                    candidates.push((version, tag.into_owned()));
                }
            }
        }
    }
    candidates.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, tag) in candidates {
        if let Ok(authority) = installed_authority(root, &tag) {
            return Ok(authority);
        }
    }
    if occupied {
        return Err(release_signature::REFUSED.into());
    }
    Ok(Authority {
        current: None,
        identity: release_signature::Identity {
            generation: 0,
            keys: release_signature::pinned_keys(),
        },
        stamp: release_signature::trust_id(),
        checksum: Vec::new(),
        lost: None,
    })
}
fn installed_authority(root: &InstallRoot, tag: &str) -> Result<Authority, String> {
    use crate::release_signature;
    use sha2::{Digest, Sha256};
    let (sums, signature) = installed_metadata(root, tag)?;
    let identity = release_signature::identity(&sums, tag)?;
    release_signature::verify_with_keys(&sums, &signature, &identity.keys)?;
    Ok(Authority {
        current: Some(tag.into()),
        identity,
        stamp: format!(
            "{tag}:{:x}:{:x}",
            Sha256::digest(&sums),
            Sha256::digest(&signature)
        ),
        checksum: sums,
        lost: None,
    })
}
impl Authority {
    /// The version floor: current, or a higher selected current whose metadata was lost.
    pub(crate) fn floor(&self) -> Option<&str> {
        match (self.current.as_deref(), self.lost.as_deref()) {
            (Some(current), Some(lost)) => Some(
                if release_store::version(lost) > release_store::version(current) {
                    lost
                } else {
                    current
                },
            ),
            (current, lost) => current.or(lost),
        }
    }
    pub(crate) fn verify_candidate(
        &self,
        tag: &str,
        sums: &[u8],
        signature: &[u8],
    ) -> Result<(), String> {
        use crate::release_signature::{self, REFUSED};
        release_signature::verify_with_keys(sums, signature, &self.identity.keys)?;
        let identity = release_signature::identity(sums, tag)?;
        if identity.generation < self.identity.generation
            || identity.keys != self.identity.keys
                && identity.generation <= self.identity.generation
            || self
                .floor()
                .is_some_and(|floor| release_store::version(tag) <= release_store::version(floor))
        {
            return Err(REFUSED.into());
        }
        // The transition signer must survive in the new set, so installed metadata
        // remains independently verifiable during current selection and fallback.
        release_signature::verify_with_keys(sums, signature, &identity.keys)
    }
}
/// Supervisor retries of an installed candidate may write a refusal under the restore gate.
/// Pass `Some(gate)` when the caller already holds `update-restore.lock`.
#[allow(dead_code)]
pub(crate) fn verify_staged(
    root: &InstallRoot,
    tag: &str,
    restore_gate: Option<&fs::File>,
) -> Result<(), String> {
    let _gate = match restore_gate {
        Some(_) => None,
        None => Some(handover_gate(root)?),
    };
    verify(root, tag).map(drop)
}
/// Returns the verified candidate helper bytes. The caller holds the update-restore gate.
fn verify(root: &InstallRoot, tag: &str) -> Result<Vec<u8>, String> {
    let result = authority(root).and_then(|authority| verify_candidate(root, tag, &authority));
    if result.is_err() {
        let kept = link_tag(root, "current")
            .ok()
            .flatten()
            .unwrap_or_else(|| "unchanged".into());
        signature_refusal(root, tag, &kept)?;
    }
    result
}
pub(crate) fn verify_candidate(
    root: &InstallRoot,
    tag: &str,
    authority: &Authority,
) -> Result<Vec<u8>, String> {
    let (sums, signature) = installed_metadata(root, tag)?;
    authority.verify_candidate(tag, &sums, &signature)?;
    verify_images(root, tag, &sums)
}
/// An installed fallback keeps its own authenticated set, even across key rotation.
/// Returns its verified helper bytes.
pub(crate) fn verify_rollback(root: &InstallRoot, tag: &str) -> Result<Vec<u8>, String> {
    let authority = installed_authority(root, tag)?;
    verify_images(root, tag, &authority.checksum)
}
/// Crash recovery restores and publishes the helper of an independently verified
/// last-good only, never the failed release (whose own CLI may still retire its
/// owners while it verifies, see `retirement_release`).
#[allow(dead_code)] // Used by the herupdate binary.
pub(crate) fn recovery_release(
    root: &InstallRoot,
    failed: &str,
    last_good: Option<&str>,
) -> Result<String, String> {
    recovery_helper(root, failed, last_good).map(|(tag, _)| tag)
}
fn recovery_helper(
    root: &InstallRoot,
    failed: &str,
    last_good: Option<&str>,
) -> Result<(String, Vec<u8>), String> {
    let result = last_good
        .filter(|tag| *tag != failed)
        .ok_or_else(|| crate::release_signature::REFUSED.to_string())
        .and_then(|tag| verify_rollback(root, tag).map(|helper| (tag.to_string(), helper)));
    if result.is_err() {
        signature_refusal(root, failed, failed)?;
    }
    result
}
/// A failed release retires its owners through its own CLI only while its installed
/// metadata and images still verify; otherwise through the already verified last-good.
#[allow(dead_code)] // Used by the herupdate binary.
pub(crate) fn retirement_release(
    root: &InstallRoot,
    failed: &str,
    verified_last_good: &str,
) -> String {
    if verify_rollback(root, failed).is_ok() {
        failed.into()
    } else {
        verified_last_good.into()
    }
}
#[allow(dead_code)] // Used by the herupdate binary.
pub(crate) fn verify_handover(root: &InstallRoot, tag: &str, current: &str) -> Result<(), String> {
    verify_candidate(root, tag, &installed_authority(root, current)?).map(drop)
}
/// Helper, handover and recovery refusals always record their alert, replacing any
/// earlier one (as rollback does); only admission alerts defer to existing alerts.
pub(crate) fn signature_refusal(
    root: &InstallRoot,
    failed: &str,
    kept: &str,
) -> Result<(), String> {
    let mut alert = UpdateAlert::new(failed, kept, crate::release_signature::REFUSED);
    alert.rollback = "preserved".into();
    save_alert(root, &alert)
}

fn is_her_binary_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["her", "her-cli", "her.exe", "her-cli.exe"]
                .iter()
                .any(|her| name.eq_ignore_ascii_case(her))
        })
}

/// Only HER images in the same physical release can authorize each other.
#[allow(dead_code)]
pub fn same_release_image(expected: &str, observed: &str) -> bool {
    let (Ok(a), Ok(b)) = (fs::canonicalize(expected), fs::canonicalize(observed)) else {
        return false;
    };
    is_her_binary_name(&a) && is_her_binary_name(&b) && a.parent() == b.parent()
}

/// Exact caller/owner executable (including normalized Windows case/separators or canonical
/// resolution) or same-directory `her`/`her-cli` sibling twin.
#[allow(dead_code)]
pub fn same_release_twin(expected: &str, observed: &str) -> bool {
    if crate_identity_equal(expected, observed) || same_release_image(expected, observed) {
        return true;
    }
    fs::canonicalize(expected)
        .ok()
        .zip(fs::canonicalize(observed).ok())
        .is_some_and(|(a, b)| a == b)
}

/// Release membership for retiring recorded owners even after an image is lost.
/// This alone grants no process authority: callers must still verify PID/start/exe.
#[allow(dead_code)]
pub(crate) fn release_owner_image(root: &InstallRoot, tag: &str, image: &str) -> bool {
    let image = Path::new(image);
    if !is_her_binary_name(image) {
        return false;
    }
    let (Some(parent), Ok(release)) = (image.parent(), release_path(root, tag)) else {
        return false;
    };
    match (fs::canonicalize(parent), fs::canonicalize(release)) {
        (Ok(parent), Ok(release)) => parent == release,
        _ => false,
    }
}

/// Trial authority is read-only and restricted to the installed current release.
/// It never participates in process adoption or termination authorization.
#[allow(dead_code)]
pub fn health_image(caller: &str, owner: &str) -> bool {
    if same_release_twin(caller, owner) {
        return true;
    }
    let Some(selected) = std::env::var_os("HER_TRIAL_CURRENT") else {
        return false;
    };
    let Ok(root) = InstallRoot::configured() else {
        return false;
    };
    let caller_path = Path::new(caller);
    if root.require_release_image(caller_path).is_err() {
        return false;
    }
    let Ok(caller_canonical) = fs::canonicalize(caller_path) else {
        return false;
    };
    let Some(caller_tag) = caller_canonical
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    if !is_her_binary_name(&caller_canonical)
        || release_store::version(caller_tag).is_none()
        || release_path(&root, caller_tag)
            .and_then(|dir| fs::canonicalize(dir).map_err(|_| String::new()))
            .ok()
            .as_deref()
            != caller_canonical.parent()
    {
        return false;
    }
    let Ok(Some(current_tag)) = link_tag(&root, "current") else {
        return false;
    };
    let Ok(current_release) = release_path(&root, &current_tag)
        .and_then(|dir| fs::canonicalize(dir).map_err(|_| String::new()))
    else {
        return false;
    };
    let Ok(selected_canonical) = fs::canonicalize(selected) else {
        return false;
    };
    selected_canonical == current_release
        && release_owner_image(&root, &current_tag, owner)
        && same_release_image(&current_release.join("her.exe").to_string_lossy(), owner)
}
#[allow(dead_code)]
fn crate_identity_equal(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.replace('/', "\\")
            .eq_ignore_ascii_case(&b.replace('/', "\\"))
    } else {
        a == b
    }
}

/// Probe an existing owner gate without creating files or following links.
/// Returns `Some(identity)` only when the OS lock is actively held and its
/// bounded, non-redirected `.owner.json` marker matches `v == 1` and `expected_role`.
#[allow(dead_code)]
pub(crate) fn probe_held_owner_identity(
    lock_path: &Path,
    expected_role: &str,
) -> Option<ProcessIdentity> {
    let lock =
        crate::guarded_file::open_gate(lock_path, crate::guarded_file::Gate::Existing).ok()?;
    match lock.try_lock() {
        Err(fs::TryLockError::WouldBlock) => {}
        _ => return None,
    }
    drop(lock);
    let mut marker_os = lock_path.as_os_str().to_os_string();
    marker_os.push(".owner.json");
    let marker_path = PathBuf::from(marker_os);
    let bytes =
        crate::guarded_file::read_bounded_no_follow(&marker_path, 64 * 1024, false).ok()??;
    let marker: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if marker["v"].as_u64() != Some(1) || marker["role"].as_str() != Some(expected_role) {
        return None;
    }
    serde_json::from_value::<ProcessIdentity>(marker["identity"].clone()).ok()
}

/// Publish the verified helper outside releases and run it hidden. The helper
/// judges the trial before it retires the existing supervisor.
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub fn launch(root: &InstallRoot, target: &str, old: &ProcessIdentity) -> Result<u32, String> {
    launch_mode(root, target, old, false, false)
}
#[allow(dead_code)]
pub fn launch_with_gate(
    root: &InstallRoot,
    target: &str,
    old: &ProcessIdentity,
    automatic: bool,
    gate: fs::File,
) -> Result<u32, String> {
    launch_mode_with_gate(root, target, old, false, automatic, gate)
}
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub fn launch_recovery(
    root: &InstallRoot,
    target: &str,
    old: &ProcessIdentity,
) -> Result<u32, String> {
    launch_mode(root, target, old, true, false)
}
#[allow(dead_code)] // Used by launch/launch_recovery in her/her-cli.
fn launch_mode(
    root: &InstallRoot,
    target: &str,
    old: &ProcessIdentity,
    recovery: bool,
    automatic: bool,
) -> Result<u32, String> {
    let gate = handover_gate(root)?;
    launch_mode_with_gate(root, target, old, recovery, automatic, gate)
}
fn launch_mode_with_gate(
    root: &InstallRoot,
    target: &str,
    old: &ProcessIdentity,
    recovery: bool,
    automatic: bool,
    gate: fs::File,
) -> Result<u32, String> {
    use std::process::Stdio;
    // Publish exactly the helper bytes that were verified; never reread the file.
    let bytes = if recovery {
        let (current, last_good, _) = startup_selection(root)?;
        if current.as_deref() != Some(target) {
            return Err("current changed before crash recovery".into());
        }
        recovery_helper(root, target, last_good.as_deref())?.1
    } else {
        verify(root, target)?
    };
    #[cfg(feature = "parity-clock")]
    fixture_barrier(root, target, "pauseBeforeHelperPublish", "publish")?;
    let helper = root.root().join("herupdate.exe");
    release_store::write_atomic(&helper, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))
            .map_err(|_| "updater permissions unavailable")?;
    }
    drop(gate);
    let mut command = crate::subprocess::command_without_console(&helper);
    if recovery {
        command.arg("--recover");
    }
    if automatic {
        command.arg("--auto");
    }
    command
        .args([
            "--target",
            target,
            "--old-pid",
            &old.pid.to_string(),
            "--old-start",
            &old.start.to_string(),
            "--old-exe",
            &old.exe,
        ])
        .env(
            "HER_INSTALL_ROOT",
            crate::subprocess::external_path(root.root())?,
        )
        .current_dir(crate::subprocess::external_path(root.root())?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(feature = "parity-clock")]
    if let Some((path, _)) = handover_control(root)? {
        let log = path.with_extension("helper.stderr");
        root.check_development(&log)?;
        command.stderr(fs::File::create(log).map_err(|_| "fixture helper log unavailable")?);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "fixed updater could not start")?;
    let pid = child.id();
    #[cfg(feature = "parity-clock")]
    if std::env::var_os("HER_TEST_UPDATE_PLATFORM").is_some() {
        child
            .wait()
            .map_err(|_| "fixture updater could not finish")?;
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAlert {
    v: u8,
    pub id: String,
    pub failed: String,
    pub restored: String,
    pub reason: String,
    pub rollback: String,
    pub delivered: bool,
    retry_after: i64,
}
impl UpdateAlert {
    pub fn new(failed: &str, restored: &str, reason: &str) -> Self {
        Self {
            v: 1,
            id: format!("{}-{}", wall_clock_ms(), std::process::id()),
            failed: failed.into(),
            restored: restored.into(),
            reason: reason.into(),
            rollback: "pending".into(),
            delivered: false,
            retry_after: 0,
        }
    }
}
/// One shared health snapshot's peer-probe allowance.
pub const HEALTH_PROBE_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(5);
pub fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn alert_gate(root: &InstallRoot) -> Result<fs::File, String> {
    state_gate(root, "update-alert.lock")
}
/// Acquire `update-restore.lock` with bounded contention retry so a brief non-blocking probe
/// cannot refuse handover or recovery launch. Never acquires `update-alert.lock` while taking
/// `update-restore.lock` (lock order: `update-restore.lock` -> `update-alert.lock`).
pub(crate) fn handover_gate(root: &InstallRoot) -> Result<fs::File, String> {
    release_store::installation_gate_with_retry(
        &restore_gate_path(root),
        release_store::UPDATE_RESTORE_RETRY_WAIT,
    )
}
fn read_alert(root: &InstallRoot) -> Result<Option<UpdateAlert>, String> {
    let path = root.root().join("update-alert.json");
    let meta = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("update alert unavailable".into()),
        Ok(meta) => meta,
    };
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return Err("update alert redirected".into());
    }
    let alert: UpdateAlert =
        serde_json::from_slice(&fs::read(path).map_err(|_| "update alert unavailable")?)
            .map_err(|_| "update alert invalid")?;
    if alert.v != 1 {
        return Err("update alert version unsupported".into());
    }
    Ok(Some(alert))
}
fn store_alert(root: &InstallRoot, alert: &UpdateAlert) -> Result<(), String> {
    release_store::write_atomic(
        &root.root().join("update-alert.json"),
        &serde_json::to_vec(alert).map_err(|_| "update alert cannot serialize")?,
    )
}
pub fn save_alert(root: &InstallRoot, alert: &UpdateAlert) -> Result<(), String> {
    let _gate = alert_gate(root)?;
    store_alert(root, alert)
}
/// Finish only this rollback, preserving supervisor delivery claims/completion.
#[allow(dead_code)] // Used by the herupdate binary.
pub fn finish_rollback(root: &InstallRoot, id: &str, status: &str) -> Result<(), String> {
    let _gate = alert_gate(root)?;
    let mut alert = read_alert(root)?
        .filter(|alert| alert.id == id)
        .ok_or("rollback alert changed before completion")?;
    alert.rollback = status.into();
    store_alert(root, &alert)
}
/// `own` is the claiming supervisor's release tag (`None` when it cannot be resolved). A rollback
/// helper retires the failed release before restoring last-good and holds the update-restore gate
/// throughout, so while that gate is held (by a rollback, install, restore or dependency upgrade,
/// this process included) a `pending` alert is never claimed by the release it names as failed, or
/// by a supervisor that cannot rule that out: its send would be cut off and its claim would hold
/// the retry spacing against the restored supervisor. Deferring writes nothing. With the gate free
/// a `pending` alert is stale and every release may claim it.
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub fn claim_alert(
    root: &InstallRoot,
    now: i64,
    own: Option<&str>,
) -> Result<Option<UpdateAlert>, String> {
    let _gate = alert_gate(root)?;
    let Some(mut alert) = read_alert(root)? else {
        return Ok(None);
    };
    if alert.delivered || now < alert.retry_after {
        return Ok(None);
    }
    if alert.rollback == "pending"
        && own.is_none_or(|own| own == alert.failed)
        && restore_gate_contended(root)
    {
        return Ok(None);
    }
    alert.retry_after = now.saturating_add(60_000);
    store_alert(root, &alert)?;
    Ok(Some(alert))
}
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub fn complete_alert(root: &InstallRoot, id: &str) -> Result<(), String> {
    let _gate = alert_gate(root)?;
    if let Some(mut alert) = read_alert(root)?.filter(|alert| alert.id == id) {
        alert.delivered = true;
        store_alert(root, &alert)?;
    }
    Ok(())
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Starts {
    v: u8,
    releases: std::collections::BTreeMap<String, Vec<i64>>,
}
fn starts_gate(root: &InstallRoot) -> Result<fs::File, String> {
    state_gate(root, "update-starts.lock")
}
fn read_starts(root: &InstallRoot) -> Result<Starts, String> {
    let path = root.root().join("update-starts.json");
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Starts {
                v: 1,
                ..Starts::default()
            })
        }
        Err(_) => return Err("release start history unavailable".into()),
        Ok(m) => m,
    };
    if !meta.is_file() || crate::guarded_file::is_link(&meta) {
        return Err("release start history redirected".into());
    }
    let starts: Starts =
        serde_json::from_slice(&fs::read(path).map_err(|_| "release start history unavailable")?)
            .map_err(|_| "release start history invalid")?;
    if starts.v != 1 {
        return Err("release start history version unsupported".into());
    }
    Ok(starts)
}
fn save_starts(root: &InstallRoot, starts: &Starts) -> Result<(), String> {
    release_store::write_atomic(
        &root.root().join("update-starts.json"),
        &serde_json::to_vec(starts).map_err(|_| "release starts cannot serialize")?,
    )
}
fn within_window(at: i64, now: i64) -> bool {
    at <= now && now.saturating_sub(at) <= 600_000
}
#[allow(dead_code)] // Used by the her/her-cli binaries.
pub fn record_start(root: &InstallRoot, tag: &str, now: i64) -> Result<usize, String> {
    release_store::version(tag).ok_or("invalid start-history release")?;
    let _gate = starts_gate(root)?;
    let mut starts = read_starts(root)?;
    let times = starts.releases.entry(tag.into()).or_default();
    times.retain(|at| within_window(*at, now));
    times.push(now);
    let count = times.len();
    save_starts(root, &starts)?;
    Ok(count)
}
pub fn start_count(root: &InstallRoot, tag: &str, now: i64) -> Result<usize, String> {
    let _gate = starts_gate(root)?;
    Ok(read_starts(root)?.releases.get(tag).map_or(0, |times| {
        times.iter().filter(|at| within_window(**at, now)).count()
    }))
}
pub fn mark_healthy(root: &InstallRoot, tag: &str) -> Result<(), String> {
    let _gate = starts_gate(root)?;
    let mut starts = read_starts(root)?;
    starts.releases.remove(tag);
    save_starts(root, &starts)
}
pub fn link_tag(root: &InstallRoot, name: &str) -> Result<Option<String>, String> {
    match fs::symlink_metadata(root.root().join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("release link unreadable".into()),
        Ok(_) => {}
    }
    let path = fs::canonicalize(root.root().join(name)).map_err(|_| "release link unavailable")?;
    let releases =
        fs::canonicalize(root.root().join("releases")).map_err(|_| "releases unavailable")?;
    if path.parent() != Some(releases.as_path()) {
        return Err("release link is outside releases".into());
    }
    let tag = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("release tag unavailable")?;
    release_path(root, tag)?;
    Ok(Some(tag.into()))
}
#[cfg(feature = "parity-clock")]
fn fixture_platform(root: &InstallRoot) -> Result<Option<serde_json::Value>, String> {
    let Some(path) = std::env::var_os("HER_TEST_UPDATE_PLATFORM") else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    root.check_development(&path)?;
    serde_json::from_slice(&fs::read(path).map_err(|_| "fake platform unavailable")?)
        .map(Some)
        .map_err(|_| "fake platform invalid".into())
}
pub fn startup_selection(
    root: &InstallRoot,
) -> Result<(Option<String>, Option<String>, i64), String> {
    #[cfg(feature = "parity-clock")]
    if let Some(state) = fixture_platform(root)? {
        return Ok((
            state["current"].as_str().map(str::to_string),
            state["lastGood"].as_str().map(str::to_string),
            state["now"].as_i64().ok_or("fake clock missing")?,
        ));
    }
    // The helper finishes interrupted publication under its installation gate;
    // startup must still find the verified fallback needed to publish that helper.
    let last_good = match link_tag(root, "last-good")? {
        Some(tag) => Some(tag),
        None => link_tag(root, ".last-good-previous")?,
    };
    Ok((link_tag(root, "current")?, last_good, wall_clock_ms()))
}

// A supervisor can persist a start while the helper judges it. Serialize those
// short state transactions without treating a healthy overlap as update failure.
fn state_gate(root: &InstallRoot, name: &str) -> Result<fs::File, String> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        match release_store::installation_gate(&root.root().join("runtime/data/locks").join(name)) {
            Err(error)
                if error == "another release installation or restore is running"
                    && std::time::Instant::now() < end =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            result => return result,
        }
    }
}

/// Pause at a named fixture boundary for `tag` until the process-level fixture resumes it.
#[cfg(feature = "parity-clock")]
pub(crate) fn fixture_barrier(
    root: &InstallRoot,
    tag: &str,
    key: &str,
    phase: &str,
) -> Result<(), String> {
    let Some((path, control)) = handover_control(root)? else {
        return Ok(());
    };
    if !control[key]
        .as_array()
        .is_some_and(|tags| tags.iter().any(|value| value == tag))
    {
        return Ok(());
    }
    let waiting = path.with_extension(format!("{tag}-{phase}.waiting"));
    let resume = path.with_extension(format!("{tag}-{phase}.resume"));
    root.check_development(&waiting)?;
    root.check_development(&resume)?;
    fs::write(waiting, "ready").map_err(|_| "start barrier unavailable")?;
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !resume.is_file() {
        if std::time::Instant::now() >= end {
            return Err("start barrier timed out".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// Guarded fault/clock controls for process-level handover regression fixtures.
#[cfg(feature = "parity-clock")]
pub(crate) fn handover_control(
    root: &InstallRoot,
) -> Result<Option<(PathBuf, serde_json::Value)>, String> {
    let Some(path) = std::env::var_os("HER_TEST_HANDOVER_CONTROL") else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    root.check_development(&path)?;
    let value =
        serde_json::from_slice(&fs::read(&path).map_err(|_| "handover control unavailable")?)
            .map_err(|_| "handover control invalid")?;
    Ok(Some((path, value)))
}

#[cfg(test)]
mod claim_tests {
    use super::*;

    const RETIRING: &str = "v1.2.3";
    const RESTORED: &str = "v0.0.0";

    /// A throwaway install root, removed on drop (declare gates after it so they close first).
    struct Root(InstallRoot);
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.root());
        }
    }
    fn install(name: &str) -> Root {
        let path = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-update-claim-{name}-{}-{}",
            std::process::id(),
            wall_clock_ms()
        )));
        fs::create_dir_all(path.join("runtime/data/locks")).unwrap();
        Root(InstallRoot::new(&path).unwrap())
    }
    fn lock_path(root: &InstallRoot) -> PathBuf {
        root.root().join("runtime/data/locks/update-restore.lock")
    }
    /// Held the way a rollback helper holds it for the whole rollback.
    fn hold_restore_gate(root: &InstallRoot) -> fs::File {
        release_store::installation_gate(&lock_path(root)).unwrap()
    }
    fn pending(root: &InstallRoot) -> UpdateAlert {
        let alert = UpdateAlert::new(RETIRING, RESTORED, "fixture rollback");
        save_alert(root, &alert).unwrap();
        alert
    }
    fn stored(root: &InstallRoot) -> UpdateAlert {
        read_alert(root).unwrap().expect("alert stored")
    }
    /// The whole alert file, so a deferral that rewrote any byte shows.
    fn alert_bytes(root: &InstallRoot) -> Vec<u8> {
        fs::read(root.root().join("update-alert.json")).unwrap()
    }

    #[test]
    fn deferred_lost_current_alert_is_recorded_after_delivery() {
        let root = install("deferred-lost-current");
        let previous = pending(&root.0);
        let mut authority = authority(&root.0).unwrap();
        authority.lost = Some(RETIRING.into());
        let authority = Ok(authority);
        let mut alerted = None;

        admission_alert(&root.0, &authority, None, &mut alerted).unwrap();
        assert_eq!(stored(&root.0).reason, "fixture rollback");
        complete_alert(&root.0, &previous.id).unwrap();
        admission_alert(&root.0, &authority, None, &mut alerted).unwrap();
        assert_eq!(
            stored(&root.0).reason,
            LOST_CURRENT,
            "deferred loss must be recorded on the next admission"
        );
        assert_eq!(alerted.as_deref(), Some(RETIRING));
    }

    #[test]
    fn staged_verification_preserves_a_rollback_in_progress() {
        let root = install("staged-during-rollback");
        fs::create_dir_all(root.0.root().join("releases/v2.0.0")).unwrap();
        let rollback = pending(&root.0);
        let gate = hold_restore_gate(&root.0);
        let before = alert_bytes(&root.0);

        let result = verify_staged(&root.0, "v2.0.0", None);
        assert_eq!(
            alert_bytes(&root.0),
            before,
            "a staged verification must preserve the in-progress rollback alert"
        );
        assert!(result.is_err());
        finish_rollback(&root.0, &rollback.id, "restored").unwrap();
        drop(gate);

        assert_eq!(
            verify_staged(&root.0, "v2.0.0", None).unwrap_err(),
            crate::release_signature::REFUSED
        );
        assert_eq!(stored(&root.0).failed, "v2.0.0");
    }

    #[test]
    fn retiring_release_never_claims_its_rollback_in_progress() {
        let root = install("retiring");
        let alert = pending(&root.0);
        let before = alert_bytes(&root.0);
        let _gate = hold_restore_gate(&root.0);
        for now in [0, 60_000, i64::MAX] {
            assert!(
                claim_alert(&root.0, now, Some(RETIRING)).unwrap().is_none(),
                "the release a rollback retires must not claim its pending alert (now {now})"
            );
        }
        assert_eq!(
            alert_bytes(&root.0),
            before,
            "a deferred claim must not rewrite the alert or start the retry spacing"
        );
        let claimed = claim_alert(&root.0, 1_000, Some(RESTORED))
            .unwrap()
            .expect("the restored release claims the pending alert at once");
        assert_eq!(claimed.id, alert.id);
        assert_eq!(claimed.rollback, "pending");
        let claimed_bytes = alert_bytes(&root.0);
        assert!(
            claim_alert(&root.0, i64::MAX, Some(RETIRING))
                .unwrap()
                .is_none(),
            "past the lease the retiring release still cannot claim while the gate is held"
        );
        assert_eq!(
            alert_bytes(&root.0),
            claimed_bytes,
            "a deferral past the lease writes nothing"
        );
        finish_rollback(&root.0, &alert.id, "restored").unwrap();
        let finished = stored(&root.0);
        assert_eq!(
            finished.retry_after, 61_000,
            "rollback finish keeps the claim"
        );
        assert_eq!(finished.rollback, "restored");
    }

    #[test]
    fn unresolved_own_release_defers_only_a_rollback_in_progress() {
        let root = install("unresolved");
        pending(&root.0);
        let before = alert_bytes(&root.0);
        let gate = hold_restore_gate(&root.0);
        assert!(
            claim_alert(&root.0, 0, None).unwrap().is_none(),
            "a supervisor that cannot resolve its own release must not claim a rollback in progress"
        );
        assert_eq!(
            alert_bytes(&root.0),
            before,
            "a deferred claim writes nothing"
        );
        for status in ["restored", "failed", "preserved"] {
            for own in [None, Some(RETIRING)] {
                let mut alert = UpdateAlert::new(RETIRING, RESTORED, "fixture rollback");
                alert.rollback = status.into();
                save_alert(&root.0, &alert).unwrap();
                assert!(
                    claim_alert(&root.0, 0, own).unwrap().is_some(),
                    "a {status} alert stays deliverable to {own:?} while the gate is held"
                );
            }
        }
        pending(&root.0);
        drop(gate);
        assert!(
            claim_alert(&root.0, 0, None).unwrap().is_some(),
            "with the gate free a pending alert is stale and deliverable to an unresolved release"
        );
    }

    #[test]
    fn stale_pending_rollback_stays_deliverable_a_minute_apart() {
        let root = install("stale");
        // The on-disk form earlier builds wrote; a helper that died mid-rollback leaves it pending.
        let stale = serde_json::json!({
            "v": 1, "id": "1-1", "failed": RETIRING, "restored": RESTORED,
            "reason": "fixture rollback", "rollback": "pending", "delivered": false, "retryAfter": 0
        });
        fs::write(root.0.root().join("update-alert.json"), stale.to_string()).unwrap();
        let before = alert_bytes(&root.0);
        let gate = hold_restore_gate(&root.0);
        assert!(
            claim_alert(&root.0, 1_000, Some(RETIRING))
                .unwrap()
                .is_none(),
            "the failed release must not claim while the rollback helper holds the gate"
        );
        assert_eq!(
            alert_bytes(&root.0),
            before,
            "a deferred claim writes nothing"
        );
        drop(gate);
        let claimed = claim_alert(&root.0, 1_000, Some(RETIRING))
            .unwrap()
            .expect("with the gate free a pending alert is stale and deliverable");
        assert_eq!(claimed.rollback, "pending");
        assert_eq!(stored(&root.0).retry_after, 61_000);
        // Unconfirmed delivery (owner unreachable, notice budget spent) retries a minute apart.
        assert!(claim_alert(&root.0, 60_999, Some(RETIRING))
            .unwrap()
            .is_none());
        assert!(claim_alert(&root.0, 61_000, Some(RETIRING))
            .unwrap()
            .is_some());
        assert_eq!(stored(&root.0).retry_after, 121_000);
        complete_alert(&root.0, "1-1").unwrap();
        assert!(
            claim_alert(&root.0, i64::MAX, None).unwrap().is_none(),
            "a delivered alert is never claimed again"
        );
    }

    #[test]
    fn only_restore_gate_contention_defers_a_pending_alert() {
        let root = install("unusable-gate");
        pending(&root.0);
        let before = alert_bytes(&root.0);
        let gate = hold_restore_gate(&root.0);
        assert!(
            claim_alert(&root.0, 0, Some(RETIRING)).unwrap().is_none(),
            "a held update-restore gate defers the failed release's claim"
        );
        assert_eq!(
            alert_bytes(&root.0),
            before,
            "a deferred claim writes nothing"
        );
        drop(gate);
        // A directory planted at the gate path cannot suppress delivery.
        fs::remove_file(lock_path(&root.0)).unwrap();
        fs::create_dir(lock_path(&root.0)).unwrap();
        assert!(
            claim_alert(&root.0, 0, Some(RETIRING)).unwrap().is_some(),
            "a gate failure other than contention leaves the alert deliverable"
        );
    }

    #[test]
    fn issue106_rollback_active_is_read_only_and_ignores_non_contention_errors() {
        let path = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-update-claim-ro-{}-{}",
            std::process::id(),
            wall_clock_ms()
        )));
        fs::create_dir_all(&path).unwrap();
        let root = Root(InstallRoot::new(&path).unwrap());
        let locks_dir = root.0.root().join("runtime/data/locks");
        assert!(
            !rollback_active(&root.0, None),
            "missing lock directory is not an active rollback"
        );
        assert!(
            !locks_dir.exists(),
            "rollback_active probe must not create lock directories"
        );

        let lock = lock_path(&root.0);
        fs::create_dir_all(&lock).unwrap();
        assert!(
            !rollback_active(&root.0, None),
            "a directory at the gate path is not an active rollback"
        );
        fs::remove_dir(&lock).unwrap();

        let held = hold_restore_gate(&root.0);
        assert!(
            rollback_active(&root.0, None),
            "contended update-restore gate reports active rollback when caller does not hold it"
        );
        assert!(
            !rollback_active(&root.0, Some(&held)),
            "caller holding update-restore gate does not treat itself as active rollback"
        );
    }

    #[test]
    fn issue106_handover_gate_retries_brief_contention_and_respects_alert_gate_order() {
        let root = install("handover-gate-retry");
        let lock = lock_path(&root.0);

        // Brief (~60ms) hold on update-restore.lock (such as a concurrent probe) must succeed.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder_path = lock.clone();
        let holder = std::thread::spawn(move || {
            let gate = release_store::installation_gate(&holder_path).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(gate);
        });
        locked_rx.recv().unwrap();
        let gate = handover_gate(&root.0).expect("brief contention must not refuse handover_gate");
        drop(gate);
        holder.join().unwrap();

        // Lock-order independence: holding update-alert.lock longer than state_gate's 1s timeout
        // while update-restore.lock is briefly held must not block or fail handover_gate.
        let alert_lock = root.0.root().join("runtime/data/locks/update-alert.lock");
        let (alert_tx, alert_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let alert_holder = std::thread::spawn(move || {
            let alert = release_store::installation_gate(&alert_lock).unwrap();
            alert_tx.send(()).unwrap();
            let _ = done_rx.recv();
            drop(alert);
        });
        alert_rx.recv().unwrap();
        let (restore_tx, restore_rx) = std::sync::mpsc::channel();
        let holder_path = lock.clone();
        let restore_holder = std::thread::spawn(move || {
            let gate = release_store::installation_gate(&holder_path).unwrap();
            restore_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(gate);
        });
        restore_rx.recv().unwrap();
        let gate = handover_gate(&root.0);
        let _ = done_tx.send(());
        restore_holder.join().unwrap();
        alert_holder.join().unwrap();
        drop(gate.expect("handover_gate must not invert lock order onto update-alert.lock"));

        // Persistent hold (>500ms) still fails with contention error.
        let held = hold_restore_gate(&root.0);
        let started = std::time::Instant::now();
        let err = handover_gate(&root.0).unwrap_err();
        assert_eq!(err, "another release installation or restore is running");
        assert!(started.elapsed() >= std::time::Duration::from_millis(450));
        drop(held);
    }
}
