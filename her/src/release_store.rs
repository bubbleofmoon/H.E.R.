//! Shared release layout, checksums, guarded files and installation locks.
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::{Duration, Instant},
};
pub(crate) const IMAGES: [&str; 3] = ["her.exe", "her-cli.exe", "herupdate.exe"];
/// Bounded contention wait shared by real `update-restore.lock` takers so brief non-blocking
/// probes (`gate_contended`, `rollback_active`) cannot cause false refusals.
pub(crate) const UPDATE_RESTORE_RETRY_WAIT: Duration = Duration::from_millis(500);
const UPDATE_RESTORE_RETRY_STEP: Duration = Duration::from_millis(15);

/// Bounded metadata reads for installed checksum lists and detached signatures.
pub(crate) fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    match crate::guarded_file::read_bounded_no_follow(path, max as u64, false) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err("release metadata unavailable".into()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            Err("release metadata oversized".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err("release metadata redirected or oversized".into())
        }
        Err(_) => Err("release metadata unreadable".into()),
    }
}

pub(crate) fn version(tag: &str) -> Option<(u64, u64, u64)> {
    let parts = tag.strip_prefix('v')?.split('.').collect::<Vec<_>>();
    if parts.len() != 3
        || parts.iter().any(|p| {
            p.is_empty()
                || p.len() > 1 && p.starts_with('0')
                || !p.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

pub(crate) fn directory(path: &Path) -> Result<(), String> {
    crate::guarded_file::ensure_plain_directory(path).map_err(|failure| {
        String::from(match failure.class() {
            "refused" => "release directory is redirected or not a directory",
            "dir/create" => "release directory cannot be created",
            _ => "release directory cannot be inspected",
        })
    })
}

pub(crate) fn sums(bytes: &[u8]) -> Result<HashMap<String, String>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "SHA256SUMS must be UTF-8")?
        .trim_start_matches('\u{feff}');
    let mut hashes = HashMap::new();
    for line in text.lines().filter(|line| {
        !line.trim().is_empty()
            && !line.starts_with("# HER-RELEASE ")
            && !line.starts_with("# HER-KEYS ")
    }) {
        let (hash, name) = line
            .split_once(char::is_whitespace)
            .ok_or("SHA256SUMS line is invalid")?;
        let name = name.trim().strip_prefix('*').unwrap_or(name.trim());
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || name.is_empty()
            || hashes
                .insert(name.to_string(), hash.to_ascii_lowercase())
                .is_some()
        {
            return Err("SHA256SUMS contains an invalid or duplicate entry".into());
        }
    }
    if IMAGES.iter().any(|name| !hashes.contains_key(*name)) {
        return Err("SHA256SUMS must cover all three release images".into());
    }
    Ok(hashes)
}

#[allow(dead_code)] // herupdate compiles release_store without release.rs, the only caller
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    directory(path.parent().ok_or("release file has no directory")?)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if path.extension().is_some_and(|ext| ext == "exe") {
            0o700
        } else {
            0o600
        });
    }
    let mut file = options
        .open(path)
        .map_err(|_| "release file cannot be created")?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "release file cannot be saved".into())
}

/// Non-blocking gate acquisition for `update-restore.lock` and release/install locks.
///
/// Lock order: for any blocking/retrying taker, `update-restore.lock` precedes
/// `update-alert.lock` (`update::handover_gate` and `handover` never acquire `update-alert.lock`
/// before or while acquiring `update-restore.lock`). Non-blocking probes (`gate_contended`,
/// `update::rollback_active`) use `try_lock` only and never wait on either lock.
pub(crate) fn installation_gate(lock: &Path) -> Result<fs::File, String> {
    directory(lock.parent().ok_or("release gate has no directory")?)?;
    if fs::symlink_metadata(lock)
        .is_ok_and(|meta| !meta.is_file() || crate::guarded_file::is_link(&meta))
    {
        return Err("release install gate is redirected".into());
    }
    let gate = crate::guarded_file::open_gate(lock, crate::guarded_file::Gate::Create).map_err(
        |error| match error {
            crate::guarded_file::GateError::Open(_) => "release install gate unavailable",
            _ => "release install gate is redirected",
        },
    )?;
    gate.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => "another release installation or restore is running",
        fs::TryLockError::Error(_) => "release install gate unavailable",
    })?;
    if crate::guarded_file::file_link_count(&gate).ok() != Some(1) {
        return Err("release install gate is redirected".into());
    }
    Ok(gate)
}

/// Retry `attempt` in `UPDATE_RESTORE_RETRY_STEP` (15 ms) increments up to `wait` only when it
/// fails with `busy_error`. Any other error fails closed immediately without sleeping.
pub(crate) fn retry_on_busy_error<T>(
    wait: Duration,
    busy_error: &str,
    mut attempt: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let deadline = Instant::now() + wait;
    loop {
        match attempt() {
            Err(error) if error == busy_error => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(error);
                }
                std::thread::sleep(UPDATE_RESTORE_RETRY_STEP.min(deadline - now));
            }
            result => return result,
        }
    }
}

/// Acquire `installation_gate` with bounded retry (15 ms steps up to `wait`) on genuine lock
/// contention only (`"another release installation or restore is running"`). Redirect, hard-link,
/// and I/O errors fail closed immediately without sleeping.
///
/// Preserves lock ordering: `update-restore.lock` precedes `update-alert.lock`.
pub(crate) fn installation_gate_with_retry(
    lock: &Path,
    wait: Duration,
) -> Result<fs::File, String> {
    retry_on_busy_error(
        wait,
        "another release installation or restore is running",
        || installation_gate(lock),
    )
}

/// Every ancestor of `path` exists as a plain directory (no link or reparse point). Unlike
/// `directory`, never creates anything.
#[allow(dead_code)] // herupdate compiles release_store without callers of gate_contended
fn plain_directory(path: &Path) -> bool {
    crate::guarded_file::is_plain_directory(path)
}

/// True only when another handle holds the gate (a non-blocking lock attempt reports it would
/// block). Any other outcome is false: a missing or redirected parent directory (checked like
/// `installation_gate` but without creating folders), a redirected or non-file gate, another lock
/// error, or the lock acquired, which is released again before returning.
#[allow(dead_code)] // herupdate compiles release_store without callers of gate_contended
pub(crate) fn gate_contended(lock: &Path) -> bool {
    if !lock.parent().is_some_and(plain_directory) {
        return false;
    }
    if fs::symlink_metadata(lock)
        .is_ok_and(|meta| !meta.is_file() || crate::guarded_file::is_link(&meta))
    {
        return false;
    }
    let Ok(gate) = crate::guarded_file::open_gate(lock, crate::guarded_file::Gate::Create) else {
        return false;
    };
    matches!(gate.try_lock(), Err(fs::TryLockError::WouldBlock))
}

/// Fsynced root-level state/helper publication under the caller's installation gate.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    directory(path.parent().ok_or("release state has no parent")?)?;
    let mode = if path.extension().is_some_and(|ext| ext == "exe") {
        0o700
    } else {
        0o600
    };
    crate::guarded_file::publish_atomic_with(
        path,
        &mut &contents[..],
        |temp| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(mode);
            }
            #[cfg(not(unix))]
            let _ = mode;
            options.open(temp)
        },
        &mut || Ok::<(), String>(()),
    )
    .map_err(|failure| {
        String::from(match failure.class() {
            "refused" => "release state is redirected",
            "temp/create" => "release file cannot be created",
            "temp/write" | "temp/sync" => "release file cannot be saved",
            "dir/sync" => "release directory cannot sync",
            _ => "release state cannot publish",
        })
    })
}

/// Persist directory entries after publishing synced files or release links.
pub(crate) fn sync_directory(path: &Path) -> Result<(), String> {
    crate::guarded_file::sync_directory(path).map_err(|_| "release directory cannot sync".into())
}

#[cfg(test)]
mod gate_claim_tests {
    use super::*;
    use std::path::PathBuf;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-release-store-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn gate_contended_only_when_another_handle_holds_the_gate() {
        let scratch = Scratch::new("gate");
        let dir = &scratch.0;
        let lock = dir.join("gate.lock");
        let held = installation_gate(&lock).unwrap();
        let contended = gate_contended(&lock);
        drop(held);
        assert!(
            contended,
            "a gate held through another handle reads as contended"
        );
        assert!(!gate_contended(&lock), "a free gate is not contended");
        assert!(
            installation_gate(&lock).is_ok(),
            "the probe must not leave the gate held"
        );
        let planted = dir.join("planted.lock");
        fs::create_dir(&planted).unwrap();
        assert!(
            !gate_contended(&planted),
            "a directory at the gate path is not contention"
        );
        let absent = dir.join("absent").join("gate.lock");
        assert!(
            !gate_contended(&absent),
            "a missing parent directory is not contention"
        );
        assert!(
            !dir.join("absent").exists(),
            "the probe must not create folders"
        );
    }

    /// Unix only: the test helpers make no Windows junction.
    #[cfg(unix)]
    #[test]
    fn gate_contended_ignores_a_lock_under_a_redirected_parent() {
        let scratch = Scratch::new("redirect");
        let real = scratch.0.join("real");
        fs::create_dir(&real).unwrap();
        let link = scratch.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let held = installation_gate(&real.join("gate.lock")).unwrap();
        assert!(
            gate_contended(&real.join("gate.lock")),
            "control: the held gate is contended through its real path"
        );
        assert!(
            !gate_contended(&link.join("gate.lock")),
            "a lock under a redirected parent directory is not contention"
        );
        drop(held);
    }

    #[test]
    fn installation_gate_refuses_hard_linked_lock() {
        let scratch = Scratch::new("hard-link");
        let dir = &scratch.0;
        let victim = dir.join("victim.dat");
        fs::write(&victim, b"victim-release").unwrap();
        let lock = dir.join("gate.lock");
        fs::hard_link(&victim, &lock).unwrap();

        let err = installation_gate(&lock).unwrap_err();
        assert_eq!(err, "release install gate is redirected");
        assert!(!gate_contended(&lock));

        assert_eq!(fs::read(&victim).unwrap(), b"victim-release");
        let probe = fs::File::open(&victim).unwrap();
        assert!(probe.try_lock().is_ok());
    }

    #[test]
    fn installation_gate_with_retry_retries_contention_only_and_never_retries_hard_link() {
        let scratch = Scratch::new("retry-gate");
        let dir = &scratch.0;
        let lock = dir.join("gate.lock");

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder_path = lock.clone();
        let holder = std::thread::spawn(move || {
            let gate = installation_gate(&holder_path).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            drop(gate);
        });
        locked_rx.recv().unwrap();
        let acquired = installation_gate_with_retry(&lock, UPDATE_RESTORE_RETRY_WAIT)
            .expect("brief contention must succeed within retry window");
        holder.join().unwrap();

        let started = Instant::now();
        let err = installation_gate_with_retry(&lock, Duration::from_millis(90)).unwrap_err();
        assert_eq!(err, "another release installation or restore is running");
        assert!(started.elapsed() >= Duration::from_millis(75));
        drop(acquired);

        let _ = fs::remove_file(&lock);
        let victim = dir.join("victim.dat");
        fs::write(&victim, b"victim-release").unwrap();
        fs::hard_link(&victim, &lock).unwrap();
        let started = Instant::now();
        let err = installation_gate_with_retry(&lock, UPDATE_RESTORE_RETRY_WAIT).unwrap_err();
        assert_eq!(err, "release install gate is redirected");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "hard-linked gate must fail immediately without retry: {:?}",
            started.elapsed()
        );
    }
}
