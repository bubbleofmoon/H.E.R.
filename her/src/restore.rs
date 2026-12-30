//! Confirmed, transactional restore of a verified selected-runtime backup.
use crate::console_auth::{self, GenerationWriteError};
use crate::runtime::{AuthorityGuard, PathIntent, RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Ordinary filesystem spelling for operator-facing text; the verbatim form survives only when
/// `subprocess::external_path` has no safe ordinary spelling.
fn ordinary_path(path: &Path) -> String {
    crate::subprocess::external_path(path).unwrap_or_else(|_| path.display().to_string())
}

struct Staging(PathBuf);
impl Staging {
    fn new() -> Result<Self, String> {
        let mut id = [0u8; 16];
        getrandom::getrandom(&mut id).map_err(|e| e.to_string())?;
        let path =
            std::env::temp_dir().join(format!("her-restore-{:032x}", u128::from_ne_bytes(id)));
        crate::install_root::check_development_path(&path)?;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).map_err(|e| e.to_string())?;
        let staging = Self(path);
        crate::guarded_fs::restrict_path(&staging.0, crate::guarded_fs::AclPolicy::OwnerOnly)
            .map_err(|_| "restore staging permissions unavailable".to_string())?;
        Ok(staging)
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Prepared {
    prior_access: Option<crate::social_state::access::MemoryHandoff>,
    _staging: Staging,
    zip: PathBuf,
    scrubbed_settings_db: Option<PathBuf>,
    files: BTreeMap<String, (RuntimeArea, String)>,
    sizes: BTreeMap<String, u64>,
    state_included: bool,
    history_epochs: BTreeMap<String, String>,
    has_publication: bool,
    config: Option<Vec<u8>>,
    configured_token: Option<String>,
    expected_live_endpoint: Option<String>,
    view: Value,
}

fn label(area: RuntimeArea, relative: &str) -> String {
    format!(
        "{}/{relative}",
        match area {
            RuntimeArea::Config => "config",
            RuntimeArea::Resources => "resources",
            _ => "data",
        }
    )
}

/// How long a restore retries removing a file another process holds open. The supervisor keeps running through a
/// restore and reads `settings.db` through the configuration loader, and Windows refuses to remove a file SQLite has
/// open. The replacement retries the same violations for the same time (`guarded_file::Staged::commit`).
const OPEN_FILE_WAIT: Duration = Duration::from_secs(1);

/// Runs `operation` again while it fails with a Windows access, sharing or lock violation (OS errors 5, 32 and 33)
/// and `deadline` has not passed. `windows` is `cfg!(windows)` outside the policy test, so other hosts try once.
fn retry_open_file(
    windows: bool,
    deadline: Instant,
    mut operation: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    loop {
        match operation() {
            Err(error)
                if windows
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Removes a runtime file as `RuntimeContext::remove_file` does (the path resolved twice and compared), retrying
/// while another process holds it open (`retry_open_file`). A file that is already gone counts as removed.
fn remove_runtime_file(
    context: &RuntimeContext,
    area: RuntimeArea,
    relative: &str,
) -> Result<(), String> {
    let path = context.resolve_path(area, relative, PathIntent::ReadOptionalFile)?;
    if context.resolve_path(area, relative, PathIntent::ReadOptionalFile)? != path {
        return Err("runtime path is unavailable".into());
    }
    match retry_open_file(cfg!(windows), Instant::now() + OPEN_FILE_WAIT, || {
        fs::remove_file(&path)
    }) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(|e| format!("cannot remove runtime file: {e}")),
    }
}

impl Prepared {
    fn open(context: &RuntimeContext, path: &Path, memory_only: bool) -> Result<Self, String> {
        Self::open_internal(context, path, memory_only, true)
    }

    fn open_internal(context: &RuntimeContext, path: &Path, memory_only: bool, check_destination: bool) -> Result<Self, String> {
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(path)
        };
        crate::install_root::check_runtime(&absolute, false)?;
        let mut ancestor = PathBuf::new();
        for component in absolute.components() {
            ancestor.push(component);
            if !ancestor.has_root() || matches!(component, std::path::Component::Prefix(_)) {
                continue;
            }
            let meta = fs::symlink_metadata(&ancestor).map_err(|e| e.to_string())?;
            if crate::guarded_file::is_link(&meta) {
                return Err("restore archive path is redirected".into());
            }
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut source = options.open(&absolute).map_err(|e| e.to_string())?;
        let metadata = source.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("restore archive must be a regular file".into());
        }
        let staging = Staging::new()?;
        let zip = staging.0.join("source.zip");
        let mut target = File::create(&zip).map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 65536];
        loop {
            let n = source.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
            target.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
        }
        target.sync_all().map_err(|e| e.to_string())?;
        drop(target);
        let verified = crate::backup::verify_archive_for_restore(&zip, !memory_only)?;
        let manifest = verified.manifest;
        let credentials = verified.credentials;
        let mut warnings = Vec::new();
        if !memory_only {
            if !credentials.has_endpoints {
                warnings.push("整库覆写恢复将会抹掉本地保存的联网搜索密钥、直连服务商密钥与模型接口密钥。");
            }
            let password_warning = if credentials.has_password {
                "完全恢复会使用备份中的管理员密码，并退出所有浏览器会话。"
            } else {
                "完全恢复会清除管理员密码，恢复后需要首次设置密码，并退出所有浏览器会话。"
            };
            warnings.push(password_warning);
        }
        let mut state_included = true;
        let mut config_bytes = None;
        let mut configured_token = None;
        let mut scrubbed_settings_db = None;
        let mut live_effective_endpoint: Option<String> = None;
        let mut archive_effective_endpoint: Option<String> = None;
        let mut endpoint_switch_warning = false;
        if !memory_only {
            let mut archive = zip::ZipArchive::new(File::open(&zip).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            let mut bytes = crate::backup::read_bounded_zip_entry(
                archive.by_name("config.json").map_err(|e| e.to_string())?,
                crate::backup::MAX_CONFIG_BYTES,
                "backup config",
            )?;
            let mut raw = crate::backup::parse_archive_config(&bytes)?;
            let live_snap = crate::settings::resolve_model_endpoint_and_key(context);
            let host_disk_key = live_snap
                .as_ref()
                .ok()
                .and_then(|snap| snap.harness_disk_key.clone())
                .or_else(|| crate::settings::harness_credential(context));
            let archive_model_endpoint = crate::settings::classify_archive_model_endpoint_override(
                verified.archive_model_endpoint.clone(),
                &verified.archive_secrets,
                &verified.archive_scrubbed_hashes,
                host_disk_key.as_deref(),
            )
            .map_err(|error| format!("backup settings verification: {error}"))?;
            let archive_endpoint = crate::settings::archive_effective_model_endpoint(
                archive_model_endpoint.clone(),
                &raw,
                context.dependency_url("model"),
                &verified.archive_secrets,
                &verified.archive_scrubbed_hashes,
                host_disk_key.as_deref(),
            );
            archive_effective_endpoint = archive_endpoint;
            if let Ok(live_snap) = &live_snap {
                live_effective_endpoint = live_snap.effective_endpoint.clone();
                if let (Some(e_archive), Some(e_live)) = (
                    archive_effective_endpoint.as_deref(),
                    live_effective_endpoint.as_deref(),
                ) {
                    if e_live != e_archive {
                        endpoint_switch_warning = true;
                        warnings.push("完全恢复会将当前生效的模型接口地址（及对应绑定密钥）切换为备份中的接口地址。");
                    }
                }
            }
            if crate::settings::scrub_archived_config_endpoint(
                &mut raw,
                archive_model_endpoint.as_ref(),
                &verified.archive_secrets,
                &verified.archive_scrubbed_hashes,
                host_disk_key.as_deref(),
            ) {
                bytes = serde_json::to_vec_pretty(&raw)
                    .map_err(|e| format!("backup config is invalid: {e}"))?;
            }
            if let Some(expected) = manifest.files.get("settings.db") {
                let staged_db = staging.0.join("settings.db");
                {
                    let source = archive.by_name("settings.db").map_err(|e| e.to_string())?;
                    let mut out = File::create(&staged_db).map_err(|e| e.to_string())?;
                    crate::backup::stream_bounded_zip_entry(
                        source,
                        expected.size,
                        crate::backup::MAX_TOTAL_ARCHIVE_BYTES,
                        "settings.db",
                        &|| Ok(()),
                        |chunk| out.write_all(chunk).map_err(|e| e.to_string()),
                    )?;
                    out.sync_all().map_err(|e| e.to_string())?;
                }
                let known_secrets = crate::settings::archive_known_secrets(
                    &verified.archive_secrets,
                    host_disk_key.as_deref(),
                );
                if crate::settings::scrub_restored_settings_db(
                    &staged_db,
                    &known_secrets,
                    &verified.archive_scrubbed_hashes,
                )? {
                    scrubbed_settings_db = Some(staged_db);
                }
            }
            let (config, _) = crate::backup::validate_archive_config(
                context.runtime_root(),
                raw,
                &verified.settings_overlay,
            )?;
            state_included = config["backup"]["includeState"] != false
                || manifest.files.keys().any(|name| name.starts_with("state/"));
            if !state_included && check_destination {
                crate::harness::store::verbatim::restore::check_retained_projection(
                    context,
                    &verified.history_epochs,
                )?;
            }
            let archive_token = token_from_canonical_config(&config);
            context.read_protected_data_file(console_auth::TOKEN_FILE, 1024 * 1024)?;
            if check_destination && archive_token.is_none() {
                let live = console_auth::raw_token_config(context)?;
                if context.effective_console_token(&live).is_empty() {
                    return Err(recovery_error());
                }
            }
            configured_token = archive_token;
            config_bytes = Some(bytes);
        }
        let mut files = BTreeMap::new();
        let mut sizes = BTreeMap::new();
        for (name, digest) in &manifest.files {
            let entry = crate::backup::archive_location(name)?;
            if !memory_only || name == "memory.db" {
                context.resolve_path(entry.0, &entry.1, PathIntent::ReadOptionalFile)?;
                files.insert(name.clone(), entry);
                sizes.insert(name.clone(), digest.size);
            }
        }
        let mut replacements = crate::backup::runtime_inventory(
            context,
            crate::backup::ArchiveScope::for_restore(memory_only),
            &|| Ok(()),
        )?;
        if !state_included {
            replacements.retain(|name, _| !name.starts_with("state/"));
        }
        let removes: Vec<_> = replacements
            .iter()
            .filter(|(name, _)| !files.contains_key(*name))
            .map(|(_, (area, relative))| label(*area, relative))
            .collect();
        replacements.extend(files.clone());
        if !memory_only {
            replacements.insert(console_auth::TOKEN_FILE.into(), (RuntimeArea::Data, console_auth::TOKEN_FILE.into()));
        }
        let replaces: Vec<_> = replacements
            .values()
            .map(|(area, relative)| label(*area, relative))
            .collect();
        let contents: Vec<_> = manifest.files.keys().cloned().collect();
        let scope = if memory_only { "memory" } else { "everything" };
        // Bind both the bytes selected by the administrator and the replacement plan.
        hash.update(
            serde_json::to_vec(&json!([
                context.runtime_root(),
                scope,
                replaces,
                removes,
                live_effective_endpoint,
                archive_effective_endpoint,
                endpoint_switch_warning,
            ]))
            .map_err(|e| e.to_string())?,
        );
        let confirmation = format!("{:x}", hash.finalize());
        let time = metadata
            .modified()
            .map_err(|e| e.to_string())?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis() as i64;
        let view = json!({"runtimeRoot":context.runtime_root(),"archive":ordinary_path(&absolute),"time":time,"scope":scope,"contents":contents,"replaces":replaces,"removes":removes,"includesState":state_included,"warnings":warnings,"confirmation":confirmation});
        Ok(Self {
            prior_access: None,
            _staging: staging,
            zip,
            scrubbed_settings_db,
            files,
            sizes,
            state_included,
            history_epochs: verified.history_epochs,
            has_publication: verified.has_publication,
            config: config_bytes,
            configured_token,
            expected_live_endpoint: live_effective_endpoint,
            view,
        })
    }
}

/// Verify and preview without changing desired state, files or backup retention.
pub fn preview(
    context: &RuntimeContext,
    archive: &Path,
    memory_only: bool,
) -> Result<Value, String> {
    if recovery_pending(context) {
        return Err(recovery_error());
    }
    Ok(Prepared::open(context, archive, memory_only)?.view)
}

/// The same persistent gate must span every update and restore, including health/rollback.
/// Retries genuine lock contention (`"runtime file is already locked"`) up to
/// `UPDATE_RESTORE_RETRY_WAIT`; non-lock errors (such as `"runtime path is unavailable"` for
/// hard-linked or redirected lock paths) fail closed immediately without masking or retrying.
pub fn operation_gate(context: &RuntimeContext) -> Result<File, String> {
    crate::release_store::retry_on_busy_error(
        crate::release_store::UPDATE_RESTORE_RETRY_WAIT,
        "runtime file is already locked",
        || context.open_locked_file(RuntimeArea::Data, "locks/update-restore.lock"),
    )
    .map_err(|error| {
        if error == "runtime file is already locked" {
            "an update or another restore is running".into()
        } else {
            error
        }
    })
}

/// Persistent OS gate protecting `memory.db` and chat-tool `settings.db`/`config.json`
/// writers that a restore does not stop (`her-cli --mcp-serve`, direct `memory` opens).
///
/// Lock order:
/// 1. `locks/update-restore.lock` (`operation_gate`)
/// 2. `locks/restore.lock`
/// 3. `locks/console-credential.lock` (full restore & offline password CLI)
/// 4. `quiesce` (`tasks/locks/*.lock` -> `lifecycle/lifecycle.lock` -> `rbridge-live.lock`, `rbridge-console.lock`)
/// 5. `locks/restore-writers.lock` (this gate: exclusive during restore pre-snapshot/replacement; shared for unstopped `memory.db` and chat-tool writers)
/// 6. `locks/social-v2.lock` (`social_state::acquire_config_gate` / `conversation_state::acquire`)
/// 7. `locks/authority.lock`
/// 8. `locks/settings-store.lock` (`settings::restore_gate` / `store_gate`)
///
/// Unstopped writers (`memory_actions::handle_inner`, `memory::open_store`,
/// `harness::TurnMemoryStore`) acquire this gate shared before `locks/social-v2.lock`
/// or opening `memory.db`, and never take outer restore/lifecycle locks while holding it.
/// Restore acquires it exclusively only after `quiesce` stops live, console, and ordinary task
/// owners, and releases it with `Stopped` before `resume`/health.
const WRITER_RESTORE_GATE: &str = "locks/restore-writers.lock";
const WRITER_RESTORE_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
static WRITER_GATE_CONTENDED_THREADS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn note_writer_gate_contended() {
    WRITER_GATE_CONTENDED_THREADS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap()
        .insert(std::thread::current().id());
}

#[cfg(test)]
pub(crate) fn wait_until_writer_gate_contended(ids: &[std::thread::ThreadId]) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let ready = WRITER_GATE_CONTENDED_THREADS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .unwrap();
        if ids.iter().all(|id| ready.contains(id)) {
            return;
        }
        drop(ready);
        assert!(
            Instant::now() < deadline,
            "timed out waiting for writer threads to contend on writer_gate_shared"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Keep the controller out through the entire access edit or maintenance pass,
/// including memory-only replacement health checks. Acquire before interaction
/// or any store. Fields drop in declaration order, releasing inner gates first.
pub(crate) struct AccessLease {
    _writers: Option<File>,
    _restore: File,
}

pub(crate) fn access_lease(context: &RuntimeContext) -> Result<AccessLease, String> {
    let restore = context.open_shared_locked_file(RuntimeArea::Data, "locks/restore.lock")
        .map_err(|error| if error == "runtime file is already locked" {
            "access repair deferred during restore"
        } else {
            "access restore gate unavailable"
        })?;
    let writers = writer_gate_shared(context)?;
    if recovery_pending(context) {
        return Err(RECOVERY_REASON.into());
    }
    Ok(AccessLease { _writers: writers, _restore: restore })
}

pub(crate) fn writer_gate_shared(context: &RuntimeContext) -> Result<Option<File>, String> {
    writer_gate_shared_within(context, Instant::now() + WRITER_RESTORE_WAIT)
}

/// Acquire the shared writer restore gate before opening `deadline`-bounded SQLite access,
/// returning an error once `deadline` elapses while an exclusive restore holds the gate.
pub(crate) fn writer_gate_shared_within(
    context: &RuntimeContext,
    deadline: Instant,
) -> Result<Option<File>, String> {
    loop {
        match context.open_shared_locked_file(RuntimeArea::Data, WRITER_RESTORE_GATE) {
            Ok(file) => return Ok(Some(file)),
            Err(error)
                if error == "runtime file is already locked" && Instant::now() < deadline =>
            {
                #[cfg(test)]
                note_writer_gate_contended();
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("a backup restore is in progress".into());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(error) if error == "runtime file is already locked" => {
                return Err("a backup restore is in progress".into());
            }
            Err(error) => return Err(error),
        }
    }
}

fn writer_gate_exclusive(context: &RuntimeContext) -> Result<File, String> {
    let deadline = Instant::now() + WRITER_RESTORE_WAIT;
    loop {
        match context.open_locked_file(RuntimeArea::Data, WRITER_RESTORE_GATE) {
            Ok(file) => return Ok(file),
            Err(error)
                if error == "runtime file is already locked" && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error == "runtime file is already locked" => {
                return Err(
                    "unstopped memory or settings writers did not finish before restore".into(),
                );
            }
            Err(error) => return Err(error),
        }
    }
}

/// External process/health/notice boundary. File transactions always use the real runtime API.
trait Control {
    fn preflight(&mut self, context: &RuntimeContext) -> Result<(), String>;
    fn stop(&mut self, context: &RuntimeContext, revision: u64) -> Result<(), String>;
    #[cfg(feature = "parity-clock")]
    fn snapshot_ready(&mut self) -> Result<(), String> {
        Ok(())
    }
    #[cfg(test)]
    fn after_snapshot(&mut self, _context: &RuntimeContext) -> Result<(), String> {
        Ok(())
    }
    #[cfg(test)]
    fn after_apply(&mut self, _context: &RuntimeContext) -> Result<(), String> {
        Ok(())
    }
    fn restart(&mut self, _context: &RuntimeContext) -> Result<(), String> {
        Ok(())
    }
    fn health(&mut self, context: &RuntimeContext, budget: Duration) -> Result<(), String>;
    fn alert(&mut self, context: &RuntimeContext, config: &Value, reason: &str);
    /// Called after the settings files are replaced and removed, before conversation reconciliation.
    fn store_replaced(&mut self, _context: &RuntimeContext) {}
    fn publish_generation(&mut self, context: &RuntimeContext) -> Result<console_auth::Generation, GenerationWriteError> {
        console_auth::rotate_restore_generation(context)
    }
    fn replace(
        &mut self,
        context: &RuntimeContext,
        area: RuntimeArea,
        relative: &str,
        input: &mut dyn Read,
        authority: Option<&AuthorityGuard<'_>>,
    ) -> Result<(), String> {
        context.write_atomic_from(area, relative, input, authority)
    }
}

/// Restore also requires the configured live owner to have published its own ready heartbeat.
fn live_ready(context: &RuntimeContext) -> Result<(), String> {
    use crate::lifecycle::{
        verify_live_heartbeat, verify_owner, ImagePolicy, LiveLifecycle, OwnerObservation,
        OwnerRole, ProbeMode,
    };
    let cfg = context.load_config().map_err(str::to_owned)?;
    let target = crate::watchdog::live_target_from_config(&cfg)?;
    if target.groups.is_empty() {
        return Ok(());
    }
    let mut backend = LiveLifecycle;
    match verify_owner(
        &mut backend,
        context.data_dir(),
        OwnerRole::Live,
        &ImagePolicy::SameReleaseTwin,
        ProbeMode::Existing,
    ) {
        OwnerObservation::Verified(owner) => {
            verify_live_heartbeat(&mut backend, context.data_dir(), &owner.marker, &target.groups)
        }
        OwnerObservation::Mismatch {
            marker: Some(_), ..
        } => Err("live owner identity cannot be verified".into()),
        OwnerObservation::Free { .. } | OwnerObservation::Mismatch { .. } => {
            Err("configured live owner is not held or cannot be identified".into())
        }
        OwnerObservation::Unknown(reason) => Err(reason),
    }
}

struct RealControl;
impl Control for RealControl {
    fn preflight(&mut self, context: &RuntimeContext) -> Result<(), String> {
        use crate::lifecycle::{
            collect_verified_owners, verify_owner, ImagePolicy, LiveLifecycle, OwnerObservation,
            OwnerRole, ProbeMode,
        };
        let mut backend = LiveLifecycle;
        collect_verified_owners(
            &mut backend,
            context.data_dir(),
            &[OwnerRole::Live, OwnerRole::Console],
            &ImagePolicy::SameReleaseTwin,
            ProbeMode::Create,
            None,
        )?;
        match verify_owner(
            &mut backend,
            context.data_dir(),
            OwnerRole::Supervisor,
            &ImagePolicy::SameReleaseTwin,
            ProbeMode::Create,
        ) {
            OwnerObservation::Verified(_) | OwnerObservation::Free { .. } => Ok(()),
            _ => Err("supervisor owner cannot be verified for restore".into()),
        }
    }
    fn stop(&mut self, context: &RuntimeContext, revision: u64) -> Result<(), String> {
        crate::lifecycle_cli::stop_verified_owners(
            context.data_dir(),
            &crate::lifecycle::DesiredStore::new(context.data_dir().join("lifecycle")),
            revision,
            false,
        )
    }
    fn restart(&mut self, context: &RuntimeContext) -> Result<(), String> {
        use crate::lifecycle::{
            verify_owner, ImagePolicy, LiveLifecycle, OwnerObservation, OwnerRole, ProbeMode,
        };
        use std::process::Stdio;
        self.preflight(context)?;
        if matches!(
            verify_owner(
                &mut LiveLifecycle,
                context.data_dir(),
                OwnerRole::Supervisor,
                &ImagePolicy::SameReleaseTwin,
                ProbeMode::Create,
            ),
            OwnerObservation::Verified(_)
        ) {
            return Ok(());
        }
        let exe = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name(if cfg!(windows) { "her.exe" } else { "her" });
        let path = context.resolve_path(
            RuntimeArea::Data,
            "logs/restore-supervisor.log",
            PathIntent::WriteFile,
        )?;
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        let mut cmd =
            crate::subprocess::command_without_console(crate::subprocess::external_path(exe)?);
        cmd.args(["supervise", "--runtime-root"])
            .arg(crate::subprocess::external_path(context.runtime_root())?)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(log));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("supervisor restart failed: {e}"))?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    fn health(&mut self, context: &RuntimeContext, budget: Duration) -> Result<(), String> {
        let deadline = Instant::now() + budget;
        let permit = verifying_recovery(context);
        loop {
            let verdict = crate::health_check::check_restore_candidate(
                context.runtime_root(),
                deadline.min(Instant::now() + Duration::from_secs(5)),
                permit,
            );
            let live = live_ready(context);
            if verdict.ok && live.is_ok() && Instant::now() <= deadline {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "restored bot failed the health check within 2 minutes: {}; live: {}",
                    serde_json::to_string(&verdict).map_err(|e| e.to_string())?,
                    live.err().unwrap_or_else(|| "ready".into())
                ));
            }
            std::thread::sleep(
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
    fn alert(&mut self, context: &RuntimeContext, config: &Value, reason: &str) {
        crate::admin_alert::notify_notice_wait(
            context,
            config,
            reason,
            &format!("restore-{}", crate::parity_clock::now_ms()),
        );
    }
}

struct Stopped {
    _hold: crate::lifecycle::QuiescentHold,
    _writers: File,
}
fn quiesce(
    context: &RuntimeContext,
    by: &str,
    control: &mut dyn Control,
) -> Result<Stopped, Step> {
    use crate::lifecycle::{
        self, DesiredState, DesiredStore, LiveLifecycle, OwnerRole, QuiesceError,
    };
    let data = context.data_dir();
    lifecycle::validate_owner_gate_paths(data).map_err(Step::Refused)?;
    let store = DesiredStore::new(data.join("lifecycle"));
    let record = store
        .write(
            DesiredState::Stopped,
            by,
            "backup restore",
            None,
            crate::parity_clock::now_ms(),
        )
        .map_err(Step::Refused)?;
    control.stop(context, record.revision).map_err(Step::Refused)?;
    let hold = lifecycle::quiesce_stopped_gates(
        &mut LiveLifecycle,
        data,
        record.revision,
        &[OwnerRole::Live, OwnerRole::Console],
        "restore",
    )
    .map_err(|error| match error {
        QuiesceError::Superseded(message) | QuiesceError::Gate(message) => Step::Refused(message),
    })?;
    let writers = writer_gate_exclusive(context).map_err(Step::Refused)?;
    Ok(Stopped {
        _hold: hold,
        _writers: writers,
    })
}
fn resume(context: &RuntimeContext, by: &str) -> Result<(), String> {
    crate::lifecycle::DesiredStore::new(context.data_dir().join("lifecycle")).write(
        crate::lifecycle::DesiredState::Running,
        by,
        "backup restore restart",
        None,
        crate::parity_clock::now_ms(),
    )?;
    Ok(())
}

/// A refusal after quiescence precedes generation publication and file replacement.
enum Step {
    Refused(String),
    Failed(String),
}
impl From<String> for Step {
    fn from(message: String) -> Self {
        Step::Failed(message)
    }
}
impl Step {
    fn message(self) -> String {
        match self {
            Step::Refused(message) | Step::Failed(message) => message,
        }
    }
}

pub(crate) const RECOVERY_DIR: &str = "console-restore-recovery";
pub(crate) const RECOVERY_INTENT: &str = "console-restore-recovery/intent";
pub(crate) const RECOVERY_REASON: &str = "full restore requires recovery";
const RECOVERY_OUTCOME: &str = "console-restore-recovery/outcome";
const FORWARD_CONFIG: &str = "console-restore-recovery/forward-config";
const ROLLBACK_CONFIG: &str = "console-restore-recovery/rollback-config";
const ROLLBACK_ARCHIVE: &str = "console-restore-recovery/rollback-archive";
const DESTINATION_TOKEN: &str = "console-restore-recovery/destination-token";
const LIVE_LEDGER_SNAPSHOT: &str = "console-restore-recovery/live-ledger-snapshot";

pub(crate) fn recovery_pending(context: &RuntimeContext) -> bool {
    !matches!(context.read_protected_data_file(RECOVERY_INTENT, 4096), Ok(None))
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
enum RestorePhase {
    Forward,
    Verifying,
    Rollback,
    Committed,
    RolledBack,
}

impl RestorePhase {
    fn terminal(self) -> bool {
        matches!(self, Self::Committed | Self::RolledBack)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryIntent {
    v: u8,
    phase: RestorePhase,
    forward_config: [u8; 32],
    rollback_config: [u8; 32],
    rollback_archive: [u8; 32],
    destination_token: [u8; 32],
    live_ledger_snapshot: [u8; 32],
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DestinationToken {
    configured: bool,
    effective: String,
    original_file: Option<Vec<u8>>,
}

struct RestorePair {
    token: String,
    config: Vec<u8>,
}

fn recovery_error() -> String {
    RECOVERY_REASON.to_string()
}

fn hash_file(mut file: &File) -> Result<[u8; 32], String> {
    let mut digest = Sha256::new();
    let mut bytes = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut bytes).map_err(|_| recovery_error())?;
        if count == 0 { return Ok(digest.finalize().into()); }
        digest.update(&bytes[..count]);
    }
}

fn protected_stash_dir(context: &RuntimeContext) -> Result<(), String> {
    let path = context.resolve_path(RuntimeArea::Data, RECOVERY_DIR, PathIntent::CreateDirectory)?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(recovery_error()),
    }
    if context.resolve_path(RuntimeArea::Data, RECOVERY_DIR, PathIntent::ReadDirectory)? != path {
        return Err(recovery_error());
    }
    crate::guarded_fs::restrict_path(&path, crate::guarded_fs::AclPolicy::OwnerOnly)
        .map_err(|_| recovery_error())?;
    crate::guarded_file::sync_directory(context.data_dir()).map_err(|_| recovery_error())
}

fn token_from_canonical_config(config: &Value) -> Option<String> {
    config
        .get("consoleToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn checked_recovery_bytes_max(
    context: &RuntimeContext,
    name: &str,
    digest: [u8; 32],
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let bytes = context.read_protected_data_file(name, max_bytes)?
        .ok_or_else(recovery_error)?;
    if !console_auth::digests_equal(&digest, &Sha256::digest(&bytes).into()) {
        return Err(recovery_error());
    }
    Ok(bytes)
}

fn checked_recovery_bytes(context: &RuntimeContext, name: &str, digest: [u8; 32]) -> Result<Vec<u8>, String> {
    checked_recovery_bytes_max(context, name, digest, 16 * 1024 * 1024)
}

fn read_recovery_intent(context: &RuntimeContext, name: &str) -> Result<Option<RecoveryIntent>, String> {
    let Some(bytes) = context.read_protected_data_file(name, 4096)? else { return Ok(None) };
    let intent: RecoveryIntent = serde_json::from_slice(&bytes).map_err(|_| recovery_error())?;
    if intent.v != 1 { return Err(recovery_error()); }
    Ok(Some(intent))
}

pub(crate) fn verifying_recovery(context: &RuntimeContext) -> Option<[u8; 32]> {
    let bytes = context.read_protected_data_file(RECOVERY_INTENT, 4096).ok()??;
    let intent: RecoveryIntent = serde_json::from_slice(&bytes).ok()?;
    (intent.v == 1 && intent.phase == RestorePhase::Verifying).then(|| Sha256::digest(&bytes).into())
}

fn publish_recovery_intent(context: &RuntimeContext, intent: &RecoveryIntent) -> Result<(), String> {
    let bytes = serde_json::to_vec(intent).map_err(|_| recovery_error())?;
    context.write_atomic(RuntimeArea::Data, RECOVERY_INTENT, &bytes).map_err(|_| recovery_error())
}

fn set_restore_phase(context: &RuntimeContext, phase: RestorePhase) -> Result<(), String> {
    let mut intent = read_recovery_intent(context, RECOVERY_INTENT)?.ok_or_else(recovery_error)?;
    intent.phase = phase;
    publish_recovery_intent(context, &intent)
}

fn clear_finished_recovery(context: &RuntimeContext) -> Result<(), String> {
    for name in [
        FORWARD_CONFIG,
        ROLLBACK_CONFIG,
        ROLLBACK_ARCHIVE,
        DESTINATION_TOKEN,
        LIVE_LEDGER_SNAPSHOT,
    ] {
        context.remove_protected_data_file(name)?;
    }
    context.remove_protected_data_file(RECOVERY_OUTCOME)
}

// A terminal outcome survives namespace cleanup and lets recovery retry just the cleanup.
fn finish_recovery(context: &RuntimeContext, phase: RestorePhase) -> Result<(), String> {
    let _gate = crate::social_state::acquire_config_gate(context)?;
    let mut intent = read_recovery_intent(context, RECOVERY_INTENT)?.ok_or_else(recovery_error)?;
    intent.phase = phase;
    publish_recovery_intent(context, &intent)?;
    let bytes = serde_json::to_vec(&intent).map_err(|_| recovery_error())?;
    context.write_atomic(RuntimeArea::Data, RECOVERY_OUTCOME, &bytes)?;
    context.remove_protected_data_file(RECOVERY_INTENT)?;
    if clear_finished_recovery(context).is_err() {
        crate::safe_eprintln!("[restore] terminal recovery cleanup remains pending");
    }
    migrate_after_recovery(context);
    Ok(())
}

/// The restore outcome is final. A migration failure must not roll it back. The next startup
/// retries from the original file and its durable settings, under the same configuration gate.
fn migrate_after_recovery(context: &RuntimeContext) {
    if let Err(error) = crate::settings::migrate_settings_under_config_gate(context) {
        crate::safe_eprintln!("[restore] settings migration deferred to startup: {error}");
    }
}

fn stage_full_restore(
    context: &RuntimeContext,
    forward: &Prepared,
    rollback: &Prepared,
    live_snapshot: &crate::turn_ledger::LiveSnapshot,
) -> Result<RestorePair, String> {
    protected_stash_dir(context)?;
    if read_recovery_intent(context, RECOVERY_OUTCOME)?.is_some() {
        clear_finished_recovery(context)?;
    }
    let forward_config = forward.config.as_deref().ok_or_else(recovery_error)?;
    let rollback_config = rollback.config.as_deref().ok_or_else(recovery_error)?;
    let live = console_auth::raw_token_config(context)?;
    let effective = context.effective_console_token(&live);
    let overlaid = context.overlay_config_checked(live.clone())?;
    let (live_cfg, _) = crate::config::canonical_config(&overlaid).map_err(|_| recovery_error())?;
    let mode = token_from_canonical_config(&live_cfg);
    if effective.is_empty() || rollback.configured_token != mode {
        return Err(recovery_error());
    }
    let original_file = context.read_protected_data_file(console_auth::TOKEN_FILE, 1024 * 1024)?;
    let captured = DestinationToken { configured: mode.is_some(), effective, original_file };
    let serialized = serde_json::to_vec(&captured).map_err(|_| recovery_error())?;
    let snapshot_bytes = serde_json::to_vec(live_snapshot).map_err(|_| recovery_error())?;
    let archive = File::open(&rollback.zip).map_err(|_| recovery_error())?;
    let rollback_digest = hash_file(&archive)?;
    for (name, bytes) in [
        (FORWARD_CONFIG, forward_config),
        (ROLLBACK_CONFIG, rollback_config),
        (DESTINATION_TOKEN, serialized.as_slice()),
        (LIVE_LEDGER_SNAPSHOT, snapshot_bytes.as_slice()),
    ] {
        context.write_atomic(RuntimeArea::Data, name, bytes)?;
    }
    let mut archive = File::open(&rollback.zip).map_err(|_| recovery_error())?;
    context.write_atomic_from(RuntimeArea::Data, ROLLBACK_ARCHIVE, &mut archive, None)?;
    let intent = RecoveryIntent {
        v: 1, phase: RestorePhase::Forward,
        forward_config: Sha256::digest(forward_config).into(),
        rollback_config: Sha256::digest(rollback_config).into(),
        rollback_archive: rollback_digest,
        destination_token: Sha256::digest(&serialized).into(),
        live_ledger_snapshot: Sha256::digest(&snapshot_bytes).into(),
    };
    let config = checked_recovery_bytes(context, FORWARD_CONFIG, intent.forward_config)?;
    let token = forward
        .configured_token
        .clone()
        .unwrap_or(captured.effective);
    publish_recovery_intent(context, &intent)?;
    Ok(RestorePair { token, config })
}

fn rollback_artifacts(
    context: &RuntimeContext,
) -> Result<(Prepared, RestorePair, crate::turn_ledger::LiveSnapshot), String> {
    let intent = read_recovery_intent(context, RECOVERY_INTENT)?.ok_or_else(recovery_error)?;
    checked_recovery_bytes(context, FORWARD_CONFIG, intent.forward_config)?;
    let config = checked_recovery_bytes(context, ROLLBACK_CONFIG, intent.rollback_config)?;
    let token_bytes = checked_recovery_bytes(context, DESTINATION_TOKEN, intent.destination_token)?;
    let token: DestinationToken = serde_json::from_slice(&token_bytes).map_err(|_| recovery_error())?;
    let snapshot_bytes = checked_recovery_bytes_max(
        context,
        LIVE_LEDGER_SNAPSHOT,
        intent.live_ledger_snapshot,
        64 * 1024 * 1024,
    )?;
    let live_snapshot: crate::turn_ledger::LiveSnapshot =
        serde_json::from_slice(&snapshot_bytes).map_err(|_| recovery_error())?;
    let archive = context.resolve_path(RuntimeArea::Data, ROLLBACK_ARCHIVE, PathIntent::ReadFile)?;
    let file = crate::guarded_fs::open_protected_file(&archive)
        .map_err(|_| recovery_error())?
        .ok_or_else(recovery_error)?;
    if !console_auth::digests_equal(&intent.rollback_archive, &hash_file(&file)?) {
        return Err(recovery_error());
    }
    let prepared = Prepared::open_internal(context, &archive, false, false)?;
    if prepared.config.as_ref() != Some(&config) {
        return Err(recovery_error());
    }
    let mode = prepared.configured_token.clone();
    let saved_file = token.original_file.as_deref().and_then(|bytes| std::str::from_utf8(bytes).ok()).map(str::trim);
    if token.effective.is_empty() || token.configured != mode.is_some()
        || mode.as_deref().or(saved_file) != Some(token.effective.as_str())
    {
        return Err(recovery_error());
    }
    Ok((prepared, RestorePair { config, token: token.effective }, live_snapshot))
}

/// The private staging directory and ZIP belong to the verified pre-restore
/// archive. Keep its database only for the duration of forward publication.
fn prior_history(rollback: &Prepared) -> Result<PathBuf, String> {
    let name = "conversations.db";
    let expected = rollback
        .sizes
        .get(name)
        .copied()
        .ok_or("missing pre-restore history")?;
    let path = rollback._staging.0.join("prior-conversations.db");
    let mut archive = zip::ZipArchive::new(File::open(&rollback.zip).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let source = archive.by_name(name).map_err(|e| e.to_string())?;
    let mut out = File::create_new(&path).map_err(|e| e.to_string())?;
    crate::backup::stream_bounded_zip_entry(
        source,
        expected,
        crate::backup::MAX_TOTAL_ARCHIVE_BYTES,
        name,
        &|| Ok(()),
        |chunk| out.write_all(chunk).map_err(|e| e.to_string()),
    )?;
    out.sync_all().map_err(|e| e.to_string())?;
    Ok(path)
}

enum FullPublication<'a> {
    Forward(&'a Prepared),
    Rollback(&'a RestorePair),
}

enum ReplaceMode<'a> {
    Forward {
        memory_only: bool,
        pre_restore_archive: &'a mut Option<String>,
        previous_path: &'a mut Option<PathBuf>,
        rollback: &'a mut Option<Prepared>,
    },
    Rollback {
        pair: Option<(&'a RestorePair, &'a crate::turn_ledger::LiveSnapshot)>,
    },
}

/// Quiesce owners/tasks and take the writer restore gate first, then take the scoped pre-restore
/// snapshot (forward restore only), then acquire config/social-state, transport authority and the
/// settings store in that order. Release the publication gates before restoring the live ledger
/// snapshot, reconciliation or restart.
fn stop_and_replace(
    context: &RuntimeContext,
    by: &str,
    prepared: &Prepared,
    mode: ReplaceMode<'_>,
    control: &mut dyn Control,
) -> Result<(), Step> {
    let memory_only = match &mode {
        ReplaceMode::Forward { memory_only, .. } => *memory_only,
        ReplaceMode::Rollback { pair } => pair.is_none(),
    };
    let stopped = quiesce(context, by, control)?;
    let rollback = matches!(mode, ReplaceMode::Rollback {..});
    let mut live_snapshot = match &mode {
        ReplaceMode::Forward { memory_only: false, .. } if !prepared.state_included => {
            Some(crate::turn_ledger::snapshot_retaining_access(context).map_err(Step::Refused)?)
        }
        ReplaceMode::Forward { memory_only, .. } if !*memory_only => {
            Some(crate::turn_ledger::snapshot_live_validated(context).map_err(Step::Refused)?)
        }
        ReplaceMode::Rollback { pair: Some((_, persisted)) } => Some((*persisted).clone()),
        _ => None,
    };
    if !rollback {
        if let Some(live) = &mut live_snapshot {
            live.forward_state_included = Some(prepared.state_included);
        }
    }
    let mut retained = None;
    let live_ambiguities = if matches!(mode, ReplaceMode::Forward { memory_only: true, .. }) {
        crate::memory::legacy_impressions::read_ambiguity_fingerprints(context)
            .map_err(Step::Refused)?
    } else {
        Vec::new()
    };
    let mut history = None;
    let rollback_pair = match mode {
        ReplaceMode::Forward {
            memory_only,
            pre_restore_archive,
            previous_path,
            rollback,
        } => {
            // Revalidate after stopping the writers. A clear can race preview and confirmation.
            if !memory_only && !prepared.state_included {
                crate::harness::store::verbatim::restore::check_retained_projection(
                    context,
                    &prepared.history_epochs,
                )
                .map_err(Step::Refused)?;
            }
            let prev = crate::backup::create_pre_restore_scoped(context, memory_only, &|| Ok(()))
                .map_err(Step::Refused)?;
            *pre_restore_archive = prev
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            let rb = Prepared::open(context, &prev, memory_only).map_err(Step::Refused)?;
            // A state-excluding restore would remove the local reservation
            // but leave its persona library behind. Check after quiescence.
            if !memory_only && !prepared.state_included && rb.has_publication {
                return Err(Step::Refused(
                    "resolve the unfinished persona approval before restoring without state".into(),
                ));
            }
            if !memory_only {
                history = Some(
                    crate::harness::store::verbatim::restore::Boundary::capture(context, || {
                        prior_history(&rb)
                    })
                    .map_err(Step::Refused)?,
                );
            }
            *previous_path = Some(prev);
            *rollback = Some(rb);
            #[cfg(feature = "parity-clock")]
            control.snapshot_ready().map_err(Step::Refused)?;
            #[cfg(test)]
            control.after_snapshot(context).map_err(Step::Refused)?;
            if memory_only || !prepared.state_included {
                retained = crate::social_state::access::prepare_memory(context, memory_only)
                    .map_err(Step::Refused)?;
                if memory_only {
                    rollback.as_mut().ok_or_else(|| Step::Failed(recovery_error()))?.prior_access = retained.clone();
                }
            }
            if !memory_only {
                Some(FullPublication::Forward(
                    rollback.as_ref().expect("staged rollback"),
                ))
            } else {
                None
            }
        }
        ReplaceMode::Rollback { pair } => pair.map(|(pair, _)| FullPublication::Rollback(pair)),
    };
    if let Some(publication) = rollback_pair {
        let _config = crate::social_state::acquire_config_gate(context)
            .map_err(|error| Step::Refused(error.to_string()))?;
        let authority = context.authority_gate().map_err(Step::Refused)?;
        let _store = crate::settings::restore_gate(context).map_err(Step::Refused)?;
        let staged;
        // A rollback snapshot always captures the entire state inventory.
        // An empty inventory is authoritative even with includeState disabled.
        let scope = crate::backup::ArchiveScope::Full {
            include_state: prepared.state_included
                || matches!(publication, FullPublication::Rollback(_)),
        };
        let pair = match publication {
            FullPublication::Forward(rollback) => {
                let current_live = crate::settings::resolve_model_endpoint_and_key(context)
                    .map_err(Step::Refused)?
                    .effective_endpoint;
                if current_live != prepared.expected_live_endpoint {
                    return Err(Step::Refused(
                        "confirmation is missing or the archive/replacement plan changed; preview again".into(),
                    ));
                }
                let live_snapshot = live_snapshot
                    .as_ref()
                    .expect("full restore snapshots live turn ledger");
                staged = stage_full_restore(context, prepared, rollback, live_snapshot)
                    .map_err(|e| if recovery_pending(context) { Step::Failed(e) } else { Step::Refused(e) })?;
                &staged
            }
            FullPublication::Rollback(pair) => {
                set_restore_phase(context, RestorePhase::Rollback)?;
                pair
            }
        };
        control.publish_generation(context).map_err(|error| match error {
            GenerationWriteError::Unpublished(error) | GenerationWriteError::Published(error) => Step::Failed(error),
        })?;
        context.remove_protected_data_file(console_auth::DESKTOP_GRANTS_FILE)?;
        apply(context, prepared, scope, control, Some(&authority))?;
        #[cfg(test)]
        control.after_apply(context).map_err(Step::Failed)?;
        control.replace(context, RuntimeArea::Data, console_auth::TOKEN_FILE, &mut pair.token.as_bytes(), Some(&authority))?;
        control.replace(context, RuntimeArea::Config, "config.json", &mut pair.config.as_slice(), Some(&authority))?;
    } else {
        let mut staged_memory_db = None;
        if !live_ambiguities.is_empty() {
            let staged_path = prepared._staging.0.join("staged-memory.db");
            if let Some(expected_size) = prepared.sizes.get("memory.db").copied() {
                let mut archive =
                    zip::ZipArchive::new(File::open(&prepared.zip).map_err(|e| e.to_string())?)
                        .map_err(|e| Step::Failed(e.to_string()))?;
                let source = archive
                    .by_name("memory.db")
                    .map_err(|e| Step::Failed(e.to_string()))?;
                if source.is_symlink() || source.is_dir() || source.size() != expected_size {
                    return Err(Step::Failed("backup memory size or entry invalid".into()));
                }
                let mut out =
                    File::create(&staged_path).map_err(|e| Step::Failed(e.to_string()))?;
                let mut bounded = source.take(expected_size.saturating_add(1));
                let copied =
                    std::io::copy(&mut bounded, &mut out).map_err(|e| Step::Failed(e.to_string()))?;
                if copied != expected_size {
                    return Err(Step::Failed("backup memory size mismatch".into()));
                }
            }
            crate::memory::legacy_impressions::merge_ambiguity_fingerprints_in_file(
                &staged_path,
                &live_ambiguities,
            )
            .map_err(Step::Failed)?;
            staged_memory_db = Some(staged_path);
        }
        apply_with_staged_memory(
            context,
            prepared,
            crate::backup::ArchiveScope::MemoryOnly,
            control,
            None,
            staged_memory_db.as_deref(),
        )?;
        if let Some(staged_path) = staged_memory_db.as_deref() {
            if !prepared.files.contains_key("memory.db") {
                let mut source = File::open(staged_path).map_err(|e| Step::Failed(e.to_string()))?;
                control
                    .replace(context, RuntimeArea::Data, "memory.db", &mut source, None)
                    .map_err(Step::Failed)?;
            }
        }
    }
    control.store_replaced(context);
    let prior = if rollback {
        crate::social_state::access::check_rollback(context, prepared.prior_access.as_ref())?
    } else {
        None
    };
    if memory_only || prepared.files.contains_key("memory.db") {
        // Rotate memory.db incarnation under writer_gate_exclusive so any detached backfill,
        // migration batch, or hit-recording job from before restore fails closed.
        crate::memory::rotate_incarnation_on_restore(context).map_err(Step::Failed)?;
    }
    crate::social_state::access::finish_memory(context, retained.as_ref(), prior)?;
    if !memory_only {
        let live_snapshot = live_snapshot
            .as_mut()
            .expect("full restore snapshots live turn ledger");
        if !rollback && prepared.state_included {
            crate::social_state::access::bind_archive(context, live_snapshot, prepared.files.contains_key("conversations.db"))?;
        }
        crate::turn_ledger::restore_live_snapshot(
            context,
            live_snapshot,
            prepared.files.contains_key("conversations.db"),
        )?;
        if let Some(history) = history {
            history.merge(context)?;
        }
        if prepared.files.contains_key("conversations.db") {
            reconcile_conversations(context)?;
        }
    }
    drop(stopped);
    Ok(())
}

fn apply(
    context: &RuntimeContext,
    prepared: &Prepared,
    scope: crate::backup::ArchiveScope,
    control: &mut dyn Control,
    authority: Option<&AuthorityGuard<'_>>,
) -> Result<(), String> {
    apply_with_staged_memory(context, prepared, scope, control, authority, None)
}

fn apply_with_staged_memory(
    context: &RuntimeContext,
    prepared: &Prepared,
    scope: crate::backup::ArchiveScope,
    control: &mut dyn Control,
    authority: Option<&AuthorityGuard<'_>>,
    staged_memory_db: Option<&Path>,
) -> Result<(), String> {
    // A stopped writer must not leave an old WAL to replay against the replacement database. A reader in a process
    // the restore does not stop may hold a file open for a moment; removals retry that (`remove_runtime_file`).
    crate::memory::db_path_for_runtime(context)?;
    if !scope.is_memory_only() {
        crate::backup::conversation_db_path(context)?;
        crate::settings::store_path(context)?;
        crate::backup::evolution_db_path(context)?;
    }
    for database in scope.databases() {
        for suffix in ["-wal", "-shm", "-journal"] {
            remove_runtime_file(context, RuntimeArea::Data, &format!("{database}{suffix}"))?;
        }
    }
    let current = crate::backup::runtime_inventory(context, scope, &|| Ok(()))?;
    let mut archive = zip::ZipArchive::new(File::open(&prepared.zip).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    for (name, (area, relative)) in &prepared.files {
        if name == "config.json" { continue; }
        if name == "memory.db" {
            if let Some(staged_db) = staged_memory_db {
                let mut source = File::open(staged_db).map_err(|e| e.to_string())?;
                control
                    .replace(context, *area, relative, &mut source, authority)
                    .map_err(|e| {
                        format!(
                            "restore replacement failed for {}: {e}",
                            label(*area, relative)
                        )
                    })?;
                continue;
            }
        }
        if name == "settings.db" {
            if let Some(staged_db) = &prepared.scrubbed_settings_db {
                let mut source = File::open(staged_db).map_err(|e| e.to_string())?;
                control
                    .replace(context, *area, relative, &mut source, authority)
                    .map_err(|e| {
                        format!(
                            "restore replacement failed for {}: {e}",
                            label(*area, relative)
                        )
                    })?;
                continue;
            }
        }
        let source = archive.by_name(name).map_err(|e| e.to_string())?;
        if source.is_symlink() || source.is_dir() {
            return Err("backup contains unsafe or duplicate paths".into());
        }
        let expected_size = prepared
            .sizes
            .get(name)
            .copied()
            .ok_or_else(|| format!("backup file is not in manifest: {name}"))?;
        if source.size() != expected_size {
            return Err(format!("backup size mismatch: {name}"));
        }
        let mut bounded = source.take(expected_size.saturating_add(1));
        control
            .replace(context, *area, relative, &mut bounded, authority)
            .map_err(|e| {
                format!(
                    "restore replacement failed for {}: {e}",
                    label(*area, relative)
                )
            })?;
    }
    for (name, (area, relative)) in current {
        if !prepared.files.contains_key(&name) {
            remove_runtime_file(context, area, &relative)?;
        }
    }
    Ok(())
}

/// The archive rewinds conversation facts, but never the authoritative turn/send ledgers.
/// Run under the stopped writer gates for both restore and rollback, before requesting start.
fn reconcile_conversations(context: &RuntimeContext) -> Result<(), String> {
    use crate::harness::{store::Store, Status};
    use crate::turn_ledger::{self, Recorder, State};
    use crate::turn_recovery::{send_state, SendState};
    // An uninitialized database has no harness turns. Inspect without changing its
    // schema or journal mode; startup retains responsibility for initialization.
    {
        let db = rusqlite::Connection::open_with_flags(
            crate::backup::conversation_db_path(context)?,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| "cannot inspect restored conversation storage")?;
        let initialized: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='turns')",
                [],
                |r| r.get(0),
            )
            .map_err(|_| "cannot inspect restored conversation schema")?;
        if !initialized {
            return Ok(());
        }
    }
    let store = Store::open(context)?;
    let unfinished = store.unfinished()?;
    if unfinished.is_empty() {
        return Ok(());
    }
    let retained = turn_ledger::read_turns(context)?;
    for (id, key, generation, begun_ms) in &unfinished {
        if !retained.iter().any(|t| t.id == *id) {
            // Preserve the database ID so the ordinary administrator resolution path
            // cancels exactly this running turn. No inbound keys or text are invented.
            turn_ledger::insert_restored_turn(
                context,
                id,
                key,
                generation,
                *begun_ms,
                "restore-unknown",
            )?;
        }
    }
    let turns = turn_ledger::read_turns(context)?;
    let outbox = crate::send_outbox::read_records_waiting(context);
    for (id, key, _, _) in unfinished {
        let turn = turns
            .iter()
            .find(|t| t.id == id)
            .ok_or("restored turn ledger entry missing")?;
        if turn.key != key || turn.backend != "harness" {
            return Err("restored harness turn disagrees with the retained ledger".into());
        }
        let status = match turn.state {
            // The ledger proves completion, but contains no assistant text. Preserve only
            // archived facts; never regenerate or invent the missing model response.
            State::Completed => Some(Status::Completed(String::new())),
            State::Failed => Some(Status::Failed(
                "restored turn ended in the retained ledger".into(),
            )),
            State::Cancelled | State::Abandoned | State::Resumed | State::Resolved => {
                Some(Status::Cancelled)
            }
            _ => None,
        };
        if let Some(status) = status {
            store.finish_with_reason(&id, &status, None, Some(&turn.outcome_reason))?;
            continue;
        }
        // Use the same batch association and uncertainty classification as startup recovery.
        let next_begin = turns
            .iter()
            .filter(|t| t.key == key && t.begun_at > turn.begun_at)
            .map(|t| t.begun_at)
            .min();
        let sends = match &outbox {
            Ok(records) => send_state(&turn_ledger::batches_of_turn(turn, next_begin, records)),
            Err(error) => SendState::Unreadable(error.clone()),
        };
        let (reason, detail) = match sends {
            SendState::Unresolved(detail) | SendState::Unreadable(detail) => ("send-unresolved", detail),
            _ if turn.pause_reason == "send-unresolved" => ("send-unresolved", turn.pause_detail.clone()),
            _ if store.has_unsettled_tools(&id)? => ("send-unresolved", "Restored tool effect could not be confirmed; administrator confirmation required before retry".into()),
            _ if turn.reason == "restore-unknown" => ("harness-restore-unknown", "Restored harness turn is absent from the retained ledger; administrator resolution required".into()),
            _ => ("harness-interrupted", "Harness turn interrupted; administrator resolution required".into()),
        };
        // Revocation must succeed before recording a pause, just as in startup recovery.
        crate::social_state::ensure_or_rotate(context, &key, true)?;
        Recorder::attach(context, &id, &key).unknown(reason, &detail)?;
    }
    Ok(())
}

struct RecoveryAudit {
    rollback_status: &'static str,
    pre_restore_archive: Option<String>,
}
impl Default for RecoveryAudit {
    fn default() -> Self {
        Self {
            rollback_status: "not-attempted",
            pre_restore_archive: None,
        }
    }
}

fn audit(
    context: &RuntimeContext,
    by: &str,
    archive: &Path,
    memory_only: bool,
    result: &str,
    detail: &str,
    recovery: &RecoveryAudit,
) -> Result<(), String> {
    let started = Instant::now();
    let _gate = loop {
        match context.open_locked_file(RuntimeArea::Data, "locks/restore-audit.lock") {
            Ok(gate) => break gate,
            Err(error)
                if error == "runtime file is already locked"
                    && started.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => return Err(error),
        }
    };
    // The audit is an operator record, so the archive keeps its ordinary filesystem spelling; the
    // verbatim form survives only when no safe ordinary spelling exists for it.
    let archive = ordinary_path(archive);
    let entry = json!({"at":crate::parity_clock::now_ms(),"action":"backup.restore","by":by,"archive":archive,
        "scope":if memory_only {"memory"} else {"everything"},"result":result,"rollbackStatus":recovery.rollback_status,"preRestoreArchive":recovery.pre_restore_archive,
        "detail":crate::run_record::sanitize_reason(detail, &|s| crate::pipeline::redact_sensitive_text(s, &[]))});
    context.append_bytes(
        RuntimeArea::Data,
        "audit/audit.jsonl",
        format!("{entry}\n").as_bytes(),
    )
}

fn execute_with(
    context: &RuntimeContext,
    archive: &Path,
    memory_only: bool,
    confirmation: &str,
    by: &str,
    control: &mut dyn Control,
) -> Result<Value, String> {
    let mut recovery = RecoveryAudit::default();
    let result = (|| {
        let _operation = operation_gate(context)?;
        let _restore = context
            .open_locked_file(RuntimeArea::Data, "locks/restore.lock")
            .map_err(|_| "another restore is running")?;
        if recovery_pending(context) {
            return Err(recovery_error());
        }
        let _credential = if memory_only { None } else { Some(console_auth::credential_mutation_gate(context)?) };
        if !memory_only {
            let _config = crate::social_state::acquire_config_gate(context)?;
            console_auth::reconcile_token_rotation(context)?;
        }
        let prepared = Prepared::open(context, archive, memory_only)?;
        if confirmation != prepared.view["confirmation"].as_str().unwrap_or("") {
            return Err(
                "confirmation is missing or the archive/replacement plan changed; preview again"
                    .into(),
            );
        }
        control.preflight(context)?;
        let config = match context.load_config_requiring_settings() {
            Ok(config) => Some(config),
            Err(error) if memory_only => {
                crate::safe_eprintln!("[restore] local notices only, settings unavailable: {error}");
                None
            }
            Err(error) => return Err(error),
        };
        let alert = |control: &mut dyn Control, detail: &str| {
            if let Some(cfg) = &config {
                control.alert(context, cfg, detail);
            } else {
                crate::safe_eprintln!("[restore] {detail}");
            }
        };
        crate::backup::check_pre_restore_destination(context, memory_only).map_err(|error| {
            alert(control, &format!("Restore refused before stopping: {error}"));
            error
        })?;
        audit(
            context,
            by,
            archive,
            memory_only,
            "started",
            "verified archive; stopping writers and taking pre-restore backup",
            &recovery,
        )?;
        let mut previous: Option<PathBuf> = None;
        let mut rollback: Option<Prepared> = None;
        let attempt = (|| -> Result<PathBuf, Step> {
            stop_and_replace(
                context,
                by,
                &prepared,
                ReplaceMode::Forward {
                    memory_only,
                    pre_restore_archive: &mut recovery.pre_restore_archive,
                    previous_path: &mut previous,
                    rollback: &mut rollback,
                },
                control,
            )?;
            let previous_path = previous
                .clone()
                .ok_or_else(|| Step::Refused("pre-restore backup unavailable".into()))?;
            if !memory_only {
                let _config = crate::social_state::acquire_config_gate(context)
                    .map_err(|e| Step::Failed(e.to_string()))?;
                set_restore_phase(context, RestorePhase::Verifying)?;
            }
            resume(context, by)?;
            control.restart(context)?;
            control.health(context, Duration::from_secs(120))?;
            crate::backup::protect_pre_restore(&previous_path, &|| Ok(()))?;
            if !memory_only { finish_recovery(context, RestorePhase::Committed)?; }
            Ok(previous_path)
        })();
        match attempt {
            Ok(previous_path) => {
                let mut reply = json!({"ok":true,"result":"succeeded","preRestoreBackup":ordinary_path(&previous_path)});
                if !memory_only {
                    if let Ok(effective) = context.load_config() {
                        let notices = crate::watchdog::rollout_scope_gaps(&effective).lines();
                        if !notices.is_empty() {
                            reply["scopeNotices"] = json!(notices);
                        }
                    }
                }
                Ok(reply)
            }
            Err(Step::Refused(reason)) => {
                // Quiescence completed before the refusal. Resume the owners without replacing anything.
                let started = resume(context, by).and_then(|()| control.restart(context));
                let detail = match started {
                    Ok(()) => format!("Restore refused after stopping, nothing changed: {reason}"),
                    Err(error) => format!(
                        "Restore refused after stopping, nothing changed: {reason}; the bridge could not be started again: {error}"
                    ),
                };
                alert(control, &detail);
                Err(detail)
            }
            Err(Step::Failed(reason)) => {
                // Always re-quiesce; a failed health check may leave live writers running.
                let undo = (|| {
                    let previous = previous
                        .as_ref()
                        .ok_or_else(|| "pre-restore backup unavailable".to_string())?;
                    if memory_only {
                        let rollback = rollback
                            .as_ref()
                            .ok_or_else(|| "pre-restore rollback plan unavailable".to_string())?;
                        stop_and_replace(
                            context,
                            by,
                            rollback,
                            ReplaceMode::Rollback { pair: None },
                            control,
                        )
                        .map_err(Step::message)?;
                    } else {
                        let terminal = read_recovery_intent(context, RECOVERY_INTENT)?
                            .or(read_recovery_intent(context, RECOVERY_OUTCOME)?)
                            .is_some_and(|intent| intent.phase.terminal());
                        if terminal || !recovery_pending(context) { return Err(recovery_error()); }
                        let (rollback, pair, live_snapshot) = rollback_artifacts(context)?;
                        stop_and_replace(
                            context,
                            by,
                            &rollback,
                            ReplaceMode::Rollback { pair: Some((&pair, &live_snapshot)) },
                            control,
                        )
                        .map_err(Step::message)?;
                        finish_recovery(context, RestorePhase::RolledBack)?;
                    }
                    resume(context, by)?;
                    control.restart(context)?;
                    crate::backup::protect_pre_restore(previous, &|| Ok(()))
                })();
                let detail = match undo {
                    Ok(()) => {
                        recovery.rollback_status = "succeeded";
                        format!("Restore rolled back: pre-restore backup restored; bridge restart requested. Reason: {reason}")
                    }
                    Err(e) => {
                        recovery.rollback_status = "failed";
                        format!(
                            "{reason}; rollback failed: {e}; pre-restore backup: {}",
                            previous
                                .as_ref()
                                .map(|path| ordinary_path(path))
                                .unwrap_or_else(|| "unavailable".into())
                        )
                    }
                };
                alert(control, &detail);
                Err(detail)
            }
        }
    })();
    let (status, detail) = match &result {
        Ok(_) => ("succeeded", "health check passed"),
        Err(e) => ("failed", e.as_str()),
    };
    if result.is_ok() {
        recovery.rollback_status = "not-needed";
    }
    audit(context, by, archive, memory_only, status, detail, &recovery)?;
    result
}

pub fn execute(
    context: &RuntimeContext,
    archive: &Path,
    memory_only: bool,
    confirmation: &str,
    by: &str,
) -> Result<Value, String> {
    execute_with(
        context,
        archive,
        memory_only,
        confirmation,
        by,
        &mut RealControl,
    )
}

// The parity build runs real file transactions with deterministic process and health boundaries.
#[cfg(feature = "parity-clock")]
struct CliFixtureControl;

#[cfg(feature = "parity-clock")]
impl CliFixtureControl {
    fn barrier(stage: &str) -> Result<(), String> {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "restore fixture {stage}").map_err(|err| err.to_string())?;
        stdout.flush().map_err(|err| err.to_string())?;
        drop(stdout);
        let mut response = String::new();
        std::io::stdin().read_line(&mut response).map_err(|err| err.to_string())?;
        if response.trim_end() != "continue" {
            return Err("restore fixture stopped".into());
        }
        Ok(())
    }
}

#[cfg(feature = "parity-clock")]
impl Control for CliFixtureControl {
    fn preflight(&mut self, context: &RuntimeContext) -> Result<(), String> {
        crate::install_root::check_development_path(context.runtime_root())
    }
    fn stop(&mut self, _: &RuntimeContext, _: u64) -> Result<(), String> {
        Ok(())
    }
    fn snapshot_ready(&mut self) -> Result<(), String> {
        Self::barrier("snapshot")
    }
    fn health(&mut self, _: &RuntimeContext, _: Duration) -> Result<(), String> {
        Self::barrier("health")?;
        if std::env::var_os("HER_TEST_RESTORE_HEALTH").as_deref() == Some(std::ffi::OsStr::new("pass")) {
            Ok(())
        } else {
            Err("restore fixture candidate health failed".into())
        }
    }
    fn alert(&mut self, _: &RuntimeContext, _: &Value, _: &str) {}
    fn replace(
        &mut self, context: &RuntimeContext, area: RuntimeArea, relative: &str,
        input: &mut dyn Read, authority: Option<&AuthorityGuard<'_>>,
    ) -> Result<(), String> {
        if std::env::var_os("HER_TEST_RESTORE_PAIR_STEPS").is_some()
            && ((area == RuntimeArea::Config && relative == "config.json") || (area == RuntimeArea::Data && relative == console_auth::TOKEN_FILE))
        {
            let intent = read_recovery_intent(context, RECOVERY_INTENT)?.ok_or_else(recovery_error)?;
            if area == RuntimeArea::Config && relative == "config.json" {
                let stage = if intent.phase == RestorePhase::Rollback { "rollback-pair" } else { "forward-pair" };
                Self::barrier(stage)?;
            } else if area == RuntimeArea::Data && relative == console_auth::TOKEN_FILE && intent.phase == RestorePhase::Rollback {
                Self::barrier("rollback-before-token")?;
            }
        }
        context.write_atomic_from(area, relative, input, authority)
    }
}

fn recover_with(context: &RuntimeContext, control: &mut dyn Control) -> Result<Value, String> {
    let _operation = operation_gate(context)?;
    let _restore = context.open_locked_file(RuntimeArea::Data, "locks/restore.lock")?;
    let _credential = console_auth::credential_mutation_gate(context)?;
    let by = "her-cli:restore-recovery";
    let phase = {
        let _config = crate::social_state::acquire_config_gate(context)?;
        match read_recovery_intent(context, RECOVERY_INTENT)? {
            Some(intent) => intent.phase,
            None => {
                let outcome = read_recovery_intent(context, RECOVERY_OUTCOME)?.ok_or_else(recovery_error)?;
                if !outcome.phase.terminal() { return Err(recovery_error()); }
                clear_finished_recovery(context)?;
                migrate_after_recovery(context);
                return Ok(json!({"ok":true,"result":"cleanup-complete"}));
            }
        }
    };
    if phase.terminal() {
        finish_recovery(context, phase)?;
        if phase == RestorePhase::RolledBack {
            resume(context, by)?;
            control.restart(context)?;
        }
        return Ok(json!({"ok":true,"result":"cleanup-complete"}));
    }
    let (rollback, pair, live_snapshot) = rollback_artifacts(context)?;
    control.preflight(context)?;
    stop_and_replace(
        context,
        by,
        &rollback,
        ReplaceMode::Rollback { pair: Some((&pair, &live_snapshot)) },
        control,
    )
    .map_err(Step::message)?;
    finish_recovery(context, RestorePhase::RolledBack)?;
    resume(context, by)?;
    control.restart(context)?;
    Ok(json!({"ok":true,"result":"rolled-back"}))
}

/// Terminal entry: print the same preview as the console, then require a deliberate confirmation.
pub fn run_cli(args: &[String]) -> i32 {
    fn run(args: &[String]) -> Result<Value, String> {
        if args.first().map(String::as_str) != Some("restore") {
            return Err("usage: her-cli backup restore <archive> --runtime-root <root> [--memory-only] [--preview] [--confirm <confirmation>]".into());
        }
        if args.get(1).map(String::as_str) == Some("--recover") {
            let [_, _, option, root] = args else { return Err("usage: her-cli backup restore --recover --runtime-root <root>".into()) };
            if option != "--runtime-root" || !Path::new(root).is_absolute() {
                return Err("usage: her-cli backup restore --recover --runtime-root <root>".into());
            }
            let context = RuntimeContext::for_console_recovery(Path::new(root)).map_err(str::to_owned)?;
            #[cfg(feature = "parity-clock")]
            if std::env::var_os("HER_TEST_RESTORE_CONTROL").as_deref() == Some(std::ffi::OsStr::new("stdio")) {
                return recover_with(&context, &mut CliFixtureControl).map_err(|_| recovery_error());
            }
            return recover_with(&context, &mut RealControl).map_err(|_| recovery_error());
        }
        let archive = args
            .get(1)
            .filter(|v| !v.starts_with('-'))
            .ok_or("archive is required")?;
        let mut root = None;
        let mut memory_only = false;
        let mut preview_only = false;
        let mut confirmation = None;
        let mut by = format!(
            "cli:{}",
            std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_else(|_| "administrator".into())
        );
        let mut i = 2;
        while i < args.len() {
            match args[i].as_str() {
                "--memory-only" if !memory_only => memory_only = true,
                "--preview" if !preview_only => preview_only = true,
                "--runtime-root" | "--confirm" | "--by" => {
                    let value = args.get(i + 1).ok_or("option needs a value")?.clone();
                    match args[i].as_str() {
                        "--runtime-root" if root.is_none() => root = Some(value),
                        "--confirm" if confirmation.is_none() => confirmation = Some(value),
                        "--by" => by = value,
                        _ => return Err("option given twice".into()),
                    }
                    i += 1;
                }
                _ => return Err(format!("unknown or repeated option: {}", args[i])),
            }
            i += 1;
        }
        let root = root.ok_or("--runtime-root is required")?;
        if !Path::new(&root).is_absolute() {
            return Err("--runtime-root must be absolute".into());
        }
        let context = RuntimeContext::from_root(Path::new(&root)).map_err(str::to_owned)?;
        let plan = match preview(&context, Path::new(archive), memory_only) {
            Ok(plan) => plan,
            Err(error) => {
                if !preview_only {
                    audit(
                        &context,
                        &by,
                        Path::new(archive),
                        memory_only,
                        "failed",
                        &error,
                        &RecoveryAudit::default(),
                    )?;
                }
                return Err(error);
            }
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?
        );
        if preview_only {
            return Ok(json!({"ok":true,"preview":plan}));
        }
        let confirmation = match confirmation {
            Some(value) => value,
            None => {
                eprintln!("This replaces the files listed above. Type RESTORE to confirm:");
                std::io::stdout().flush().map_err(|e| e.to_string())?;
                let mut answer = String::new();
                std::io::stdin()
                    .read_line(&mut answer)
                    .map_err(|e| e.to_string())?;
                if answer.trim() != "RESTORE" {
                    audit(
                        &context,
                        &by,
                        Path::new(archive),
                        memory_only,
                        "cancelled",
                        "administrator did not confirm",
                        &RecoveryAudit::default(),
                    )?;
                    return Err("restore was not confirmed; nothing changed".into());
                }
                plan["confirmation"]
                    .as_str()
                    .ok_or("confirmation unavailable")?
                    .to_owned()
            }
        };
        #[cfg(feature = "parity-clock")]
        if std::env::var_os("HER_TEST_RESTORE_CONTROL").as_deref() == Some(std::ffi::OsStr::new("stdio")) {
            return execute_with(&context, Path::new(archive), memory_only, &confirmation, &by, &mut CliFixtureControl);
        }
        execute(
            &context,
            Path::new(archive),
            memory_only,
            &confirmation,
            &by,
        )
    }
    match run(args) {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(error) => {
            eprintln!("[restore] {error}");
            1
        }
    }
}

/// Start the independent CLI image so stopping the console cannot interrupt rollback.
pub fn queue(
    context: &RuntimeContext,
    archive: &Path,
    memory_only: bool,
    confirmation: &str,
) -> Result<Value, String> {
    let result = queue_inner(context, archive, memory_only, confirmation);
    if let Err(error) = &result {
        audit(
            context,
            "console:administrator",
            archive,
            memory_only,
            "failed",
            error,
            &RecoveryAudit::default(),
        )?;
    }
    result
}

fn queue_inner(
    context: &RuntimeContext,
    archive: &Path,
    memory_only: bool,
    confirmation: &str,
) -> Result<Value, String> {
    use std::process::Stdio;
    let _gate = operation_gate(context)?;
    let plan = preview(context, archive, memory_only)?;
    if plan["confirmation"] != confirmation {
        return Err("confirmation is missing or stale; preview again".into());
    }
    RealControl.preflight(context)?;
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(if cfg!(windows) {
            "her-cli.exe"
        } else {
            "her-cli"
        });
    let root = context.runtime_root();
    let log = context.resolve_path(RuntimeArea::Data, "logs/restore.log", PathIntent::WriteFile)?;
    let output = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| e.to_string())?;
    let mut cmd =
        crate::subprocess::command_without_console(crate::subprocess::external_path(exe)?);
    cmd.args(["backup", "restore"])
        .arg(crate::subprocess::external_path(archive)?)
        .arg("--runtime-root")
        .arg(crate::subprocess::external_path(root)?)
        .args(["--confirm", confirmation, "--by", "console:administrator"]);
    if memory_only {
        cmd.arg("--memory-only");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(output.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(output));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    drop(_gate);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(
        json!({"ok":true,"queued":true,"pid":pid,"message":"Restore started; the console will restart. The result is recorded in the audit log."}),
    )
}

#[cfg(test)]
pub(crate) use tests::{restore_fixture, rollback_restore_fixture};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::archive_location as location;
    use std::{fs, path::PathBuf};
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut id = [0u8; 8];
            getrandom::getrandom(&mut id).unwrap();
            let root = crate::install_root::development_root(
                std::env::temp_dir().join(format!("restore-{:x}", u64::from_ne_bytes(id))),
            );
            for dir in [
                "config",
                "data",
                "resources/roles",
                "resources/docs",
                "resources/patches",
            ] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(root.join("config/config.json"), br#"{"consoleToken":"fixture","backup":{},"rustGroups":["fixture"],"mcpRustBridge":true}"#).unwrap();
            fs::write(root.join("dependencies.json"), br#"{"dsh":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1","model":"http://127.0.0.1:1"}"#).unwrap();
            fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            fs::write(root.join("resources/docs/test.md"), "old doc").unwrap();
            let db = rusqlite::Connection::open(root.join("data/memory.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE probe(value TEXT); INSERT INTO probe VALUES('old memory');",
            )
            .unwrap();
            let conversations =
                rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
            conversations.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; CREATE TABLE probe(value TEXT); INSERT INTO probe VALUES('old conversation');").unwrap();
            Self(root)
        }
        fn with_inbound(allow: Value) -> Self {
            let fixture = Self::new();
            let path = fixture.0.join("config/config.json");
            let mut cfg: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            cfg["allow"] = allow;
            fs::write(path, cfg.to_string()).unwrap();
            fixture
        }
        fn context(&self) -> RuntimeContext {
            RuntimeContext::from_root(&self.0).unwrap()
        }
        fn backup(&self) -> PathBuf {
            crate::backup::create(&self.context(), &|| Ok(())).unwrap()
        }
        fn restore_full(&self, archive: &Path) {
            restore_fixture(&self.context(), archive);
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    pub(crate) fn restore_fixture(context: &RuntimeContext, archive: &Path) {
        let plan = preview(context, archive, false).unwrap();
        execute_with(
            context,
            archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
    }

    pub(crate) fn rollback_restore_fixture(context: &RuntimeContext, archive: &Path) {
        let plan = preview(context, archive, false).unwrap();
        let mut control = FakeControl { unhealthy: true, ..Default::default() };
        let error = execute_with(
            context,
            archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut control,
        ).unwrap_err();
        assert!(error.contains("pre-restore backup restored"), "{error}");
    }

    #[test]
    fn historical_repair_restore_intersects_archived_turns_with_retained_ledger() {
        use crate::turn_ledger::{self, Recorder, State};
        let source = Fixture::new();
        let key = "group:31";
        let file = |f: &Fixture| f.0.join("data").join(crate::social_state::PENDING_REVOCATIONS);
        let ctx = source.context();
        let old = Recorder::begin(&ctx, key, "harness", "mention", "prior", &[], None).unwrap();
        old.unknown("fixture", "pending").unwrap();
        fs::write(file(&source), json!({
            "pending":[{"mode":"closed-agent","before":{"ownerQQ":10},"after":{"ownerQQ":11}}],
            "stops":[{"key":key,"session":"old-session"}]
        }).to_string()).unwrap();
        let archive = source.backup();
        let destination = Fixture::new();
        let local = destination.context();
        let replacement = Recorder::begin(&local, key, "harness", "mention", "replacement", &[], None).unwrap();
        turn_ledger::record_held(&local, key, &["new-held".into()]).unwrap();
        destination.restore_full(&archive);
        let restored: Value = serde_json::from_slice(&fs::read(file(&destination)).unwrap()).unwrap();
        let nested = destination.backup();
        for _ in 0..2 {
            let reopened = destination.context();
            let (_, failures) = crate::social_state::finish_pending_revocations(&reopened).unwrap();
            assert!(failures.is_empty(), "{failures:?}");
            assert_eq!(turn_ledger::read_turn(&reopened, &replacement.id).unwrap().unwrap().state, State::Begun);
            assert_eq!(turn_ledger::held_events_of(&reopened, key).unwrap(), ["new-held"]);
            assert_eq!(turn_ledger::reset_count(&reopened, key).unwrap(), 0);
        }
        // A second restore must recover original provenance even after the
        // first destination had no matching turn in its retained ledger.
        source.restore_full(&nested);
        let rebound: Value = serde_json::from_slice(&fs::read(file(&source)).unwrap()).unwrap();
        assert_ne!(rebound["restoreAccessV1"]["binding"], restored["restoreAccessV1"]["binding"]);
        let (_, failures) = crate::social_state::finish_pending_revocations(&source.context()).unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(turn_ledger::read_turn(&source.context(), &old.id).unwrap().unwrap().state, State::Cancelled);
    }

    #[test]
    fn historical_repair_restore_respects_omitted_state_empty_rollback_and_stop_only() {
        let source = Fixture::new();
        let fixture = Fixture::new();
        let pending = crate::social_state::PENDING_REVOCATIONS;
        let destination = fixture.0.join("data").join(pending);
        let before = json!({"pending":[],"stops":[{"key":"group:31","session":"stale"}]}).to_string();
        fs::write(&destination, &before).unwrap();
        fixture.restore_full(&source.backup());
        assert!(!destination.exists());
        fs::write(source.0.join("data").join(pending), &before).unwrap();
        let archive = source.backup();
        rollback_restore_fixture(&fixture.context(), &archive);
        assert!(!destination.exists());
        fixture.restore_full(&archive);
        assert_eq!(fs::read_to_string(&destination).unwrap(), before);
        crate::social_state::finish_pending_revocations(&fixture.context()).unwrap();
        let after: Value = serde_json::from_slice(&fs::read(&destination).unwrap()).unwrap();
        assert_eq!(after["stops"], json!([]));
        let config = source.0.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg["backup"]["includeState"] = json!(false);
        fs::write(config, cfg.to_string()).unwrap();
        fs::write(&destination, &before).unwrap();
        fixture.restore_full(&source.backup());
        assert_eq!(fs::read_to_string(&destination).unwrap(), before);
    }

    #[test]
    fn historical_repair_retained_restore_refuses_a_missing_required_live_ledger() {
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        use crate::turn_ledger::{self, State};
        let (_source, archive) = migrated_archive_without_state();
        let (destination, saved, turn) = pending_ledger_outage();
        let context = destination.context();
        let data = context.data_dir();
        let db = data.join("conversations.db");
        let marker = data.join(PENDING_REVOCATIONS);
        let pending = fs::read(&marker).unwrap();
        let social = fs::read(data.join("social-v2.json")).unwrap();
        let config = fs::read(context.config_file()).unwrap();
        let generation = console_auth::restore_generation(&context).unwrap();
        let plan = preview(&context, &archive, false).unwrap();
        assert_eq!(plan["includesState"], false);
        let mut control = FakeControl::default();
        let result = execute_with(
            &context, &archive, false, plan["confirmation"].as_str().unwrap(), "fixture-admin", &mut control,
        );
        let error = result.expect_err("an archive database cannot satisfy a retained live ledger requirement");
        assert!(error.contains("Restore refused after stopping"), "{error}");
        assert_eq!((control.stops, control.writes, control.restarts), (1, 0, 1));
        assert!(control.replaced.is_empty() && control.health_finished.is_none());
        assert!(matches!(
            crate::lifecycle::DesiredStore::new(data.join("lifecycle")).read(),
            crate::lifecycle::DesiredRead::Present(state) if state.state == crate::lifecycle::DesiredState::Running
        ));
        assert!(!recovery_pending(&context) && !db.exists());
        assert_eq!(console_auth::restore_generation(&context).unwrap(), generation);
        assert_eq!(fs::read(context.config_file()).unwrap(), config);
        assert_eq!(fs::read(data.join("social-v2.json")).unwrap(), social);
        assert_eq!(fs::read(&marker).unwrap(), pending);
        fs::rename(saved, db).unwrap();
        for _ in 0..2 {
            let reopened = destination.context();
            assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
            assert_eq!(turn_ledger::reset_count(&reopened, "group:31").unwrap(), 1);
            assert_eq!(turn_ledger::read_turn(&reopened, &turn).unwrap().unwrap().state, State::Cancelled);
            assert!(turn_ledger::has_ended_hold(&reopened, "group:31", "prior-held").unwrap());
            assert_eq!(serde_json::from_slice::<Value>(&fs::read(&marker).unwrap()).unwrap()["pending"], json!([]));
        }
    }

    fn migrated_archive_without_state() -> (Fixture, PathBuf) {
        let source = Fixture::new();
        let config = source.0.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg["backup"]["includeState"] = json!(false);
        fs::write(config, cfg.to_string()).unwrap();
        let context = source.context();
        drop(crate::harness::store::Store::open(&context).unwrap());
        assert!(crate::harness::store::open_revocation_ledger(&context).unwrap().is_some());
        assert!(crate::harness::store::verbatim::restore::clear_epochs(&context).unwrap().is_empty());
        let archive = source.backup();
        (source, archive)
    }

    fn pending_ledger_outage() -> (Fixture, PathBuf, String) {
        use crate::social_state::{finish_pending_revocations, generation, PENDING_REVOCATIONS};
        let destination = Fixture::new();
        let context = destination.context();
        let data = context.data_dir();
        let key = "group:31";
        let old = "fixture-prior-generation";
        fs::write(data.join("social-v2.json"), json!({
            "conversations":{key:{"agentToken":old,"bootstrapSent":true}}
        }).to_string()).unwrap();
        crate::harness::store::seed_session(&context, key, "prior", old);
        let turn = crate::turn_ledger::Recorder::begin(
            &context, key, "harness", "mention", &generation(old), &[], None,
        ).unwrap();
        turn.unknown("fixture", "pending").unwrap();
        crate::turn_ledger::record_held(&context, key, &["prior-held".into()]).unwrap();
        let marker = data.join(PENDING_REVOCATIONS);
        fs::write(&marker, json!({"pending":[
            {"id":"prior-policy","mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}
        ]}).to_string()).unwrap();
        let db = data.join("conversations.db");
        let saved = data.join("prior-ledger.db");
        fs::rename(&db, &saved).unwrap();
        fs::create_dir(&db).unwrap();
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        let record: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(record["pending"][0]["requiresExistingLedger"], true);
        assert_eq!(record["pending"][0]["targets"], json!([key]));
        fs::remove_dir(&db).unwrap();
        (destination, saved, turn.id)
    }

    #[test]
    fn historical_repair_retained_restore_accepts_a_verified_store_and_genuine_first_use() {
        use crate::social_state::{begin_access_change, finish_pending_revocations, PENDING_REVOCATIONS};
        let (_source, archive) = migrated_archive_without_state();
        let (existing, saved, turn) = pending_ledger_outage();
        fs::rename(saved, existing.0.join("data/conversations.db")).unwrap();
        let empty = Fixture::new();
        fs::remove_file(empty.0.join("data/conversations.db")).unwrap();
        assert!(begin_access_change(
            &empty.context(), &json!({"allow":{"groups":[31]}}), &json!({}), "access-revoked",
        ).unwrap().is_some());
        for fixture in [&existing, &empty] {
            let context = fixture.context();
            let marker = context.data_dir().join(PENDING_REVOCATIONS);
            let before = fs::read(&marker).unwrap();
            let plan = preview(&context, &archive, false).unwrap();
            assert_eq!(plan["includesState"], false);
            fixture.restore_full(&archive);
            assert_eq!(fs::read(&marker).unwrap(), before);
            for _ in 0..2 {
                let reopened = fixture.context();
                assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
                assert_eq!(crate::turn_ledger::reset_count(&reopened, "group:31").unwrap(), 1);
            }
        }
        assert_eq!(crate::turn_ledger::read_turn(&existing.context(), &turn).unwrap().unwrap().state,
            crate::turn_ledger::State::Cancelled);
        assert!(crate::turn_ledger::has_ended_hold(&existing.context(), "group:31", "prior-held").unwrap());
    }

    #[test]
    fn historical_repair_retained_restore_refuses_a_malformed_unbound_identity() {
        check_retained_receipts(Some("UPDATE turn_ledger_meta SET value='bad' WHERE key='access-ledger'"));
    }

    #[test]
    fn historical_repair_retained_restore_refuses_a_receipt_without_its_identity() {
        check_retained_receipts(Some("DELETE FROM turn_ledger_meta WHERE key='access-ledger'"));
    }

    #[test]
    fn historical_repair_retained_restore_refuses_a_malformed_receipt_with_a_valid_identity() {
        check_retained_receipts(Some("UPDATE turn_ledger_meta SET value='{}' WHERE key GLOB 'access-reset/*'"));
    }

    #[test]
    fn historical_repair_retained_restore_refuses_a_receipt_with_a_different_reset_row() {
        check_retained_receipts(Some("UPDATE turn_ledger_resets SET why='different' WHERE key='group:31'"));
    }

    #[test]
    fn historical_repair_retained_restore_keeps_an_unbound_verified_receipt() {
        check_retained_receipts(None);
    }

    fn check_retained_receipts(damage: Option<&str>) {
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        use crate::turn_ledger as ledger;
        let (_source, archive) = migrated_archive_without_state();
        let destination = Fixture::new();
        let context = destination.context();
        let data = context.data_dir();
        let marker = data.join(PENDING_REVOCATIONS);
        drop(crate::harness::store::Store::open(&context).unwrap());
        fs::write(&marker, json!({"pending":[
            {"mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}
        ]}).to_string()).unwrap();
        assert!(finish_pending_revocations(&context).unwrap().1.is_empty());
        assert_eq!(ledger::reset_count(&context, "group:31").unwrap(), 1);
        fs::remove_file(&marker).unwrap();
        let db = data.join("conversations.db");
        if let Some(statement) = damage {
            assert_eq!(rusqlite::Connection::open(&db).unwrap().execute(statement, []).unwrap(), 1);
        }
        let original = ledger::snapshot_live(&context).unwrap();
        assert!(original.access.keys().any(|key| key.starts_with("access-reset/")));
        let generation = console_auth::restore_generation(&context).unwrap();
        let plan = preview(&context, &archive, false).unwrap();
        assert_eq!(plan["includesState"], false);
        let mut control = FakeControl::default();
        let result = execute_with(
            &context, &archive, false, plan["confirmation"].as_str().unwrap(), "fixture-admin", &mut control,
        );
        if damage.is_some() {
            let error = result.expect_err("unusable live access receipts were accepted");
            assert!(error.contains("Restore refused after stopping"), "{error}");
            assert_eq!((control.stops, control.writes, control.restarts), (1, 0, 1));
            assert!(control.replaced.is_empty() && control.health_finished.is_none());
            assert!(matches!(
                crate::lifecycle::DesiredStore::new(data.join("lifecycle")).read(),
                crate::lifecycle::DesiredRead::Present(state) if state.state == crate::lifecycle::DesiredState::Running
            ));
            assert_eq!(console_auth::restore_generation(&context).unwrap(), generation);
        } else {
            result.unwrap();
        }
        assert!(!recovery_pending(&context));
        let reopened = destination.context();
        let after = ledger::snapshot_live(&reopened).unwrap();
        assert_eq!(after.access, original.access);
        assert_eq!(after.resets, original.resets);
        assert_eq!(ledger::reset_count(&reopened, "group:31").unwrap(), 1);
    }

    #[test]
    fn historical_repair_retained_restore_resumes_owners_after_a_late_snapshot_read_failure() {
        let (_source, archive) = migrated_archive_without_state();
        let destination = Fixture::new();
        let context = destination.context();
        let data = context.data_dir();
        fs::remove_file(data.join("conversations.db")).unwrap();
        let plan = preview(&context, &archive, false).unwrap();
        assert_eq!(plan["includesState"], false);
        let mut control = FakeControl {
            on_stop: Some(Box::new(|context, _| {
                fs::create_dir(context.data_dir().join("turn-ledger.jsonl")).unwrap();
                Ok(())
            })),
            ..Default::default()
        };
        let error = execute_with(
            &context, &archive, false, plan["confirmation"].as_str().unwrap(), "fixture-admin", &mut control,
        ).unwrap_err();
        assert!(error.contains("Restore refused after stopping"), "snapshot failure must resume the owners");
        assert_eq!((control.stops, control.writes, control.restarts), (1, 0, 1));
        assert!(!recovery_pending(&context) && !data.join("conversations.db").exists());
        assert!(matches!(
            crate::lifecycle::DesiredStore::new(data.join("lifecycle")).read(),
            crate::lifecycle::DesiredRead::Present(state) if state.state == crate::lifecycle::DesiredState::Running
        ));
    }

    #[test]
    fn historical_repair_deferred_archive_uses_only_the_verified_source_session() {
        use crate::social_state::{finish_pending_revocations, token, PENDING_REVOCATIONS};
        use crate::turn_ledger::{self, Recorder, State};
        let (_source, archive) = deferred_archive("archived-session");
        let key = "group:31";
        for replace in [false, true] {
            let first = Fixture::new();
            first.restore_full(&archive);
            let nested = first.backup();
            let destination = Fixture::new();
            destination.restore_full(&nested);
            let context = destination.context();
            let path = context.data_dir().join(PENDING_REVOCATIONS);
            let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let old = token(&context, key).unwrap().unwrap();
            let newer = replace.then(|| {
                let current = crate::social_state::ensure_or_rotate(&context, key, true).unwrap();
                crate::harness::store::seed_session(&context, key, "destination-session", &current);
                let turn = Recorder::begin(&context, key, "harness", "mention",
                    &crate::social_state::generation(&current), &[], None).unwrap();
                turn_ledger::record_held(&context, key, &["destination-held".into()]).unwrap();
                (current, turn.id)
            });
            for _ in 0..2 {
                let reopened = destination.context();
                let (_, failures) = finish_pending_revocations(&reopened).unwrap();
                assert!(failures.is_empty(), "an exact archived stop and generation must survive a nested restore");
                let sessions = record["restoreAccessV1"]["source"]["live"].as_object().unwrap();
                assert_eq!(sessions.len(), 1, "unrelated sessions must stay out of the binding");
                assert_eq!(sessions[key]["session"], "archived-session");
                assert_eq!(sessions[key]["epoch"], crate::social_state::generation(&old));
                if let Some((current, id)) = &newer {
                    assert_eq!(token(&reopened, key).unwrap().as_ref(), Some(current));
                    assert_eq!(turn_ledger::reset_count(&reopened, key).unwrap(), 0);
                    assert_eq!(turn_ledger::read_turn(&reopened, id).unwrap().unwrap().state, State::Begun);
                    assert_eq!(turn_ledger::held_events_of(&reopened, key).unwrap(), ["destination-held"]);
                } else {
                    assert_ne!(token(&reopened, key).unwrap().unwrap(), old);
                    assert_eq!(turn_ledger::reset_count(&reopened, key).unwrap(), 1);
                }
                let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(after["pending"], json!([]));
                assert_eq!(after["stops"], json!([]));
            }
        }
    }

    fn deferred_archive(session: &str) -> (Fixture, PathBuf) {
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        let source = Fixture::new();
        let context = source.context();
        let data = context.data_dir();
        let social = data.join("social-v2.json");
        let db = data.join("conversations.db");
        let marker = data.join(PENDING_REVOCATIONS);
        fs::write(&social, json!({"conversations":{
            "group:31":{"agentToken":"fixture-source"},
            "group:32":{"agentToken":"fixture-unrelated"}
        }}).to_string()).unwrap();
        crate::harness::store::seed_session(&context, "group:31", "archived-session", "fixture-source");
        crate::harness::store::seed_session(&context, "group:32", "unrelated-session", "fixture-unrelated");
        fs::write(&marker, json!({
            "pending":[{"mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}],
            "stops":[{"key":"group:31","session":session}]
        }).to_string()).unwrap();
        let saved_db = source.0.join("saved.db");
        let saved_social = source.0.join("saved-social.json");
        fs::rename(&social, &saved_social).unwrap();
        fs::rename(&db, &saved_db).unwrap();
        fs::create_dir(&db).unwrap();
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
        let record: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(record["pending"][0]["deferredEpochsV1"], true);
        fs::remove_dir(&db).unwrap();
        fs::rename(saved_db, db).unwrap();
        fs::rename(saved_social, social).unwrap();
        let archive = source.backup();
        (source, archive)
    }

    #[test]
    fn historical_repair_deferred_archive_never_borrows_a_destination_match() {
        use crate::social_state::{finish_pending_revocations, live_sessions, token, PENDING_REVOCATIONS};
        let (_source, archive) = deferred_archive("old-stop");
        let first = Fixture::new();
        first.restore_full(&archive);
        let database = rusqlite::Connection::open(first.0.join("data/conversations.db")).unwrap();
        assert_eq!(database.execute("UPDATE sessions SET id='old-stop' WHERE id='archived-session'", []).unwrap(), 1);
        drop(database);
        let nested = first.backup();
        let second = Fixture::new();
        second.restore_full(&nested);
        for fixture in [&first, &second] {
            let context = fixture.context();
            let key = "group:31";
            assert_eq!(live_sessions(&context).unwrap()[key], "old-stop");
            let old = token(&context, key).unwrap();
            assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
            assert_eq!(token(&context, key).unwrap(), old);
            assert_eq!(crate::turn_ledger::reset_count(&context, key).unwrap(), 0);
            let pending = context.data_dir().join(PENDING_REVOCATIONS);
            let record: Value = serde_json::from_slice(&fs::read(pending).unwrap()).unwrap();
            assert_eq!(record["pending"].as_array().unwrap().len(), 1);
            assert_eq!(record["stops"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn historical_repair_deferred_archive_refuses_damaged_source_session_evidence() {
        use crate::social_state::{finish_pending_revocations, generation, token, PENDING_REVOCATIONS};
        let (_source, archive) = deferred_archive("archived-session");
        let destination = Fixture::new();
        destination.restore_full(&archive);
        let context = destination.context();
        let key = "group:31";
        let old = token(&context, key).unwrap().unwrap();
        let path = context.data_dir().join(PENDING_REVOCATIONS);
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["restoreAccessV1"]["source"].as_object_mut().unwrap().remove("live");
        fs::write(&path, record.to_string()).unwrap();
        assert!(!finish_pending_revocations(&context).unwrap().1.is_empty(),
            "an older archive without a source identity cannot borrow the current one");
        for damaged in [
            json!(null),
            json!({key:{"session":"archived-session","epoch":generation("replacement")}}),
            json!({key:{"session":"wrong","epoch":generation(&old)}}),
            json!({"group:031":{"session":"archived-session","epoch":generation(&old)}}),
            json!({"group:32":{"session":"unrelated-session","epoch":generation("fixture-unrelated")}}),
        ] {
            record["restoreAccessV1"]["source"]["live"] = damaged;
            let raw = record.to_string();
            fs::write(&path, &raw).unwrap();
            assert!(finish_pending_revocations(&context).is_err(), "invalid source binding accepted");
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            assert_eq!(token(&context, key).unwrap().as_deref(), Some(old.as_str()));
            assert_eq!(crate::turn_ledger::reset_count(&context, key).unwrap(), 0);
        }
    }

    #[test]
    fn historical_repair_partial_archive_checks_unfrozen_targets_against_the_source() {
        use crate::social_state::{finish_pending_revocations, generation, token, PENDING_REVOCATIONS};
        use crate::turn_ledger::{self, Recorder};
        let key = "group:31";
        let original = "original-fixture-token";
        for case in ["replacement", "conflicting-turn", "missing-proof", "destination", "matching"] {
            let source = Fixture::new();
            let context = source.context();
            let social = context.data_dir().join("social-v2.json");
            let marker = context.data_dir().join(PENDING_REVOCATIONS);
            crate::harness::store::seed_session(&context, key, "prior-session", original);
            fs::write(&social, json!({"conversations":{key:{"agentToken":false}}}).to_string()).unwrap();
            fs::write(&marker, json!({
                "pending":[{"mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}],
                "stops":[{"key":key,"session":"prior-session"}]
            }).to_string()).unwrap();
            assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
            let selection: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
            let partial = &selection["pending"][0]["repairV1"];
            assert_eq!(partial["selectionComplete"], false);
            assert!(partial["keys"].get(key).is_none());
            let credential = if case == "replacement" {
                crate::harness::store::seed_session(&context, key, "later-session", "later-fixture-token");
                "later-fixture-token"
            } else {
                original
            };
            fs::write(&social, json!({"conversations":{key:{"agentToken":credential}}}).to_string()).unwrap();
            if case == "conflicting-turn" {
                Recorder::begin(&context, key, "harness", "mention",
                    &generation("different-fixture-token"), &[], None).unwrap();
            }
            let destination = Fixture::new();
            destination.restore_full(&source.backup());
            let local = destination.context();
            let retained = local.data_dir().join(PENDING_REVOCATIONS);
            if case == "missing-proof" {
                let mut record: Value = serde_json::from_slice(&fs::read(&retained).unwrap()).unwrap();
                record["restoreAccessV1"]["source"].as_object_mut().unwrap().remove("live");
                fs::write(&retained, record.to_string()).unwrap();
            }
            if case == "destination" {
                crate::social_state::ensure_or_rotate(&local, key, true).unwrap();
            }
            let before = token(&local, key).unwrap().unwrap();
            for _ in 0..2 {
                let reopened = destination.context();
                let (_, errors) = finish_pending_revocations(&reopened).unwrap();
                let repaired = matches!(case, "matching" | "destination");
                assert_eq!(errors.is_empty(), repaired,
                    "an incomplete archived selection must verify its original session and turns: {case}");
                let record: Value = serde_json::from_slice(&fs::read(&retained).unwrap()).unwrap();
                assert_eq!(record["pending"].as_array().unwrap().is_empty(), repaired);
                assert_eq!(record["stops"].as_array().unwrap().is_empty(), repaired);
                assert_eq!(token(&reopened, key).unwrap().unwrap() != before, case == "matching");
                assert_eq!(turn_ledger::reset_count(&reopened, key).unwrap(), usize::from(case == "matching"));
            }
        }
    }

    #[test]
    fn historical_repair_empty_snapshot_keeps_a_required_migrated_ledger() {
        for probe in [false, true] {
            check_empty_access_snapshot(probe, "migrated", false);
            check_empty_access_snapshot(probe, "with-identity", false);
        }
    }

    #[test]
    fn historical_repair_empty_snapshot_preserves_a_fully_requeued_legacy_source() {
        for probe in [false, true] {
            check_empty_access_snapshot(probe, "requeued", false);
            check_empty_access_snapshot(probe, "held-and-requeued", false);
        }
    }

    #[test]
    fn historical_repair_empty_snapshot_leaves_unrequired_first_use_alone() {
        for probe in [false, true] {
            check_empty_access_snapshot(probe, "first-use", false);
        }
    }

    #[test]
    fn historical_repair_empty_snapshot_rollback_reuses_the_verified_empty_ledger() {
        for probe in [false, true] {
            for kind in ["migrated", "with-identity", "requeued", "held-and-requeued"] {
                check_empty_access_snapshot(probe, kind, true);
            }
        }
    }

    fn check_empty_access_snapshot(probe: bool, kind: &str, rollback: bool) {
        use crate::harness::store::{open_revocation_ledger, Store};
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        use crate::turn_ledger as ledger;
        let source = Fixture::new();
        let config = source.0.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg["backup"]["includeState"] = json!(false);
        fs::write(config, cfg.to_string()).unwrap();
        if !probe {
            fs::remove_file(source.0.join("data/conversations.db")).unwrap();
        }
        let archive = source.backup();
        let destination = Fixture::new();
        let context = destination.context();
        let data = context.data_dir();
        let db = data.join("conversations.db");
        let legacy = data.join("turn-ledger.jsonl");
        let marker = data.join(PENDING_REVOCATIONS);
        fs::remove_file(&db).unwrap();
        let key = "group:31";
        let identity = ledger::mint_id("ledger-");
        if kind != "first-use" {
            let sqlite = matches!(kind, "migrated" | "with-identity");
            let saved = destination.0.join("prior-ledger.db");
            if sqlite {
                drop(Store::open(&context).unwrap());
                if kind == "with-identity" {
                    rusqlite::Connection::open(&db).unwrap().execute(
                        "INSERT INTO turn_ledger_meta(key,value) VALUES('access-ledger',?1)", [&identity],
                    ).unwrap();
                }
                fs::rename(&db, &saved).unwrap();
            }
            fs::write(&marker, json!({"pending":[
                {"mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}
            ]}).to_string()).unwrap();
            let blocked = if sqlite { &db } else { &legacy };
            fs::create_dir(blocked).unwrap();
            assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
            fs::remove_dir(blocked).unwrap();
            let pending: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
            let requirement = if sqlite { "requiresExistingLedger" } else { "requiresLegacyLedger" };
            assert_eq!(pending["pending"][0][requirement], true);
            if sqlite {
                fs::rename(saved, &db).unwrap();
            } else {
                let held = json!({"k":"held","key":key,"inbound":["released"],"t":1});
                let release = json!({"k":"requeued","key":key,"inbound":["released"],"t":2});
                let rows = if kind == "requeued" { format!("{release}\n") } else { format!("{held}\n{release}\n") };
                fs::write(&legacy, rows).unwrap();
            }
        }
        assert_eq!(ledger::snapshot_live(&context).unwrap().has_data(), kind == "with-identity");
        let prior = fs::read(&marker).ok();
        let plan = preview(&context, &archive, false).unwrap();
        assert_eq!(plan["includesState"], false);
        let (send, receive) = std::sync::mpsc::channel();
        let mut control = FakeControl {
            unhealthy: rollback,
            on_health: Some(Box::new(move |ctx| {
                assert!(!ctx.data_dir().join("turn-ledger.jsonl").exists());
                send.send(ledger::snapshot_live(ctx)?.access).unwrap();
                Ok(())
            })),
            ..Default::default()
        };
        let result = execute_with(
            &context, &archive, false, plan["confirmation"].as_str().unwrap(), "fixture-admin", &mut control,
        );
        if rollback {
            let error = result.unwrap_err();
            assert!(error.contains("Restore rolled back"), "{error}");
            assert_eq!((control.stops, control.restarts), (2, 2));
        } else {
            result.unwrap();
        }
        let forward = receive.try_recv().unwrap();
        assert!(!recovery_pending(&context));
        assert_eq!(fs::read(&marker).ok(), prior);
        if kind == "first-use" {
            assert!(forward.is_empty());
            assert_eq!(db.exists(), probe);
            assert!(open_revocation_ledger(&context).unwrap().is_none());
            return;
        }
        assert!(open_revocation_ledger(&context).unwrap().is_some(),
            "a verified but empty retained ledger was discarded: {kind}, probe={probe}");
        let live = ledger::snapshot_live(&context).unwrap();
        assert!(ledger::access::valid_id(&forward["access-ledger"], "ledger-"));
        assert_eq!(live.access, forward);
        if kind == "with-identity" {
            assert_eq!(live.access.get("access-ledger"), Some(&identity));
        }
        assert!(!legacy.exists());
        for _ in 0..2 {
            let reopened = destination.context();
            assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
            assert_eq!(ledger::reset_count(&reopened, key).unwrap(), 1);
            assert_eq!(ledger::snapshot_live(&reopened).unwrap().access["access-ledger"], forward["access-ledger"]);
            assert!(ledger::held_events_of(&reopened, key).unwrap().is_empty());
            assert!(!ledger::has_ended_hold(&reopened, key, "released").unwrap());
            assert_eq!(serde_json::from_slice::<Value>(&fs::read(&marker).unwrap()).unwrap()["pending"], json!([]));
        }
    }

    #[test]
    fn historical_repair_empty_snapshot_checks_archive_identity_before_publication() {
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        use crate::turn_ledger as ledger;
        for (identity, bad_hold) in [
            (None, false),
            (Some(ledger::mint_id("ledger-")), false),
            (Some("malformed".to_owned()), false),
            (Some(ledger::mint_id("ledger-")), true),
        ] {
            let source = Fixture::new();
            let source_ctx = source.context();
            drop(crate::harness::store::Store::open(&source_ctx).unwrap());
            if let Some(id) = &identity {
                rusqlite::Connection::open(source_ctx.data_dir().join("conversations.db")).unwrap().execute(
                    "INSERT INTO turn_ledger_meta(key,value) VALUES('access-ledger',?1)", [id],
                ).unwrap();
            }
            if bad_hold {
                ledger::record_held(&source_ctx, "group:031", &["prior".into()]).unwrap();
                let captured = ledger::access::archived(&source_ctx, &Default::default()).unwrap().unwrap();
                assert_eq!(captured.inventory.ledger, *identity.as_ref().unwrap());
                assert_eq!(captured.inventory.holds[0].0, "group:031");
            }
            fs::write(source_ctx.data_dir().join(PENDING_REVOCATIONS), json!({"pending":[
                {"mode":"mimic","before":{"allow":{"groups":[31]}},"after":{}}
            ]}).to_string()).unwrap();
            let archive = source.backup();
            let destination = Fixture::new();
            let context = destination.context();
            let marker = context.data_dir().join(PENDING_REVOCATIONS);
            let prior = json!({"pending":[],"extra":"retained"}).to_string();
            fs::write(&marker, &prior).unwrap();
            let plan = preview(&context, &archive, false).unwrap();
            assert_eq!(plan["includesState"], true);
            let mut control = FakeControl::default();
            let result = execute_with(&context, &archive, false, plan["confirmation"].as_str().unwrap(),
                "fixture-admin", &mut control);
            if bad_hold || identity.as_deref() == Some("malformed") {
                let error = result.expect_err("malformed archived access evidence was published");
                assert!(error.contains("Restore rolled back"), "{error}");
                assert_eq!((control.stops, control.restarts), (2, 1));
                assert_eq!(fs::read_to_string(&marker).unwrap(), prior);
                assert!(!recovery_pending(&context));
                assert!(crate::harness::store::open_revocation_ledger(&context).unwrap().is_none());
            } else {
                assert!(result.is_ok());
                let record: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
                let id = record["restoreAccessV1"]["source"]["inventory"]["ledger"].as_str().unwrap();
                assert!(ledger::access::valid_id(id, "ledger-"));
                if let Some(old) = identity { assert_eq!(id, old); }
                let bound = record["restoreAccessV1"]["destinationLedger"].as_str().unwrap();
                for _ in 0..2 {
                    let reopened = destination.context();
                    assert!(finish_pending_revocations(&reopened).unwrap().1.is_empty());
                    assert_eq!(ledger::snapshot_live(&reopened).unwrap().access["access-ledger"], bound);
                    assert_eq!(ledger::reset_count(&reopened, "group:31").unwrap(), 0);
                    let done: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
                    assert_eq!(done["pending"], json!([]));
                    assert!(done.get("restoreAccessV1").is_none());
                }
            }
        }
    }

    #[test]
    fn historical_repair_restore_rebinds_only_verified_affinity_baselines() {
        use crate::social_state::{finish_pending_revocations, PENDING_REVOCATIONS};
        const KEY: &str = "group:31";
        for (memory_only, unhealthy, swapped) in [
            (true,false,false), (true,true,false), (false,true,false),
            (true,true,true), (false,true,true),
        ] {
            let f = Fixture::new();
            let context = f.context();
            let config = f.0.join("config/config.json");
            let mut cfg = context.load_config().unwrap();
            cfg["allow"] = json!({"groups":[31]});
            cfg["rollout"] = json!({"rustGroups":[KEY]});
            cfg["backup"] = json!({"includeState":true});
            fs::write(config, cfg.to_string()).unwrap();
            fs::write(f.0.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
            fs::write(f.0.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            let generation = || crate::memory::open_store(&context, &cfg).unwrap()
                .current_admission_generation(KEY).unwrap().unwrap();
            let first = generation();
            let archive = f.backup();
            let store = crate::memory::open_store(&context,&cfg).unwrap();
            store.mark_scope_revoking(KEY).unwrap();
            let prior = store.mark_scope_active(KEY).unwrap();
            drop(store);
            crate::turn_ledger::record_reset(&context,"private:11",None).unwrap();
            let ledger = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            ledger.execute_batch("CREATE TRIGGER block_reset BEFORE INSERT ON turn_ledger_resets
                BEGIN SELECT RAISE(ABORT, 'fixture'); END").unwrap();
            let path = f.0.join("data").join(PENDING_REVOCATIONS);
            fs::write(&path, json!({"pending":[{"mode":"chat","before":{"allow":{"groups":[31]}},"after":{}}]}).to_string()).unwrap();
            assert!(!finish_pending_revocations(&context).unwrap().1.is_empty());
            ledger.execute_batch("DROP TRIGGER block_reset").unwrap();
            drop(ledger);
            let frozen: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert!(frozen["pending"][0]["repairV1"].is_object());
            if swapped {
                let db = crate::memory::open_ready_for_runtime(&context).unwrap();
                her_memory::rotate_incarnation(&db).unwrap();
                db.execute("UPDATE affinity_scope_generations SET generation=generation+1", []).unwrap();
            }
            let plan = preview(&context, &archive, memory_only).unwrap();
            let mut control = FakeControl { unhealthy, ..Default::default() };
            let outcome = execute_with(&context,&archive,memory_only,plan["confirmation"].as_str().unwrap(),"fixture-admin",&mut control);
            if unhealthy {
                let error = outcome.unwrap_err();
                assert!(error.contains("pre-restore backup restored"),"{error}");
            } else {
                outcome.unwrap();
            }
            let restored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(restored["pending"], frozen["pending"]);
            if swapped {
                assert!(restored.get("memoryRestoreV1").is_none());
                for _ in 0..2 {
                    let result = finish_pending_revocations(&f.context());
                    assert!(result.is_err() || !result.unwrap().1.is_empty());
                    assert_eq!(generation(), prior+1);
                }
            } else {
                assert_eq!(restored["memoryRestoreV1"]["phase"], "ready");
                for _ in 0..2 {
                    let (_,failures) = finish_pending_revocations(&f.context()).unwrap();
                    assert!(failures.is_empty(),"{failures:?}");
                    assert_eq!(generation(), if unhealthy { prior+2 } else { first+2 });
                }
            }
        }
    }

    #[test]
    fn historical_repair_full_restore_refuses_corrupt_live_access_metadata() {
        let f = Fixture::new();
        let context = f.context();
        let config = f.0.join("config/config.json");
        let mut cfg = context.load_config().unwrap();
        cfg["backup"] = json!({"includeState": true});
        fs::write(&config, cfg.to_string()).unwrap();
        let archive = f.backup();
        crate::turn_ledger::record_reset(&context, "private:11", None).unwrap();
        let ledger = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        ledger
            .execute(
                "INSERT OR REPLACE INTO turn_ledger_meta(key, value) VALUES('access-ledger', 'not-valid')",
                [],
            )
            .unwrap();
        drop(ledger);
        let before = fs::read(&config).unwrap();
        let plan = preview(&context, &archive, false).unwrap();
        let mut control = FakeControl::default();
        let err = execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut control,
        )
        .unwrap_err();
        assert!(!err.contains("pre-restore backup restored"), "{err}");
        assert!(
            !f.0.join("data").join(RECOVERY_INTENT).exists(),
            "refused restore must not leave RECOVERY_INTENT behind"
        );
        assert_eq!(fs::read(&config).unwrap(), before);
    }

    #[test]
    fn restore_preview_verifies_and_describes_scope_without_mutation() {
        let f = Fixture::new();
        let archive = f.backup();
        let before = fs::read(f.0.join("config/config.json")).unwrap();
        let p = preview(&f.context(), &archive, false).unwrap();
        assert_eq!(p["scope"], "everything");
        assert!(p["replaces"].as_array().unwrap().contains(&json!("data/console-token")));
        assert!(p["time"].is_i64());
        assert!(p["contents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "memory.db"));
        assert!(p["replaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "resources/docs/test.md"));
        assert!(location("roles/legacy.md").is_ok(), "historic backup archives with roles/ stay readable");
        assert_eq!(
            preview(&f.context(), &archive, true).unwrap()["replaces"],
            json!(["data/memory.db"])
        );
        assert_eq!(fs::read(f.0.join("config/config.json")).unwrap(), before);
        assert!(!f.0.join("data/lifecycle/desired-state.json").exists());
        fs::write(&archive, b"damaged archive").unwrap();
        assert!(preview(&f.context(), &archive, false).is_err());
    }
    #[test]
    fn pre_restore_backup_includes_state_and_survives_short_retention() {
        let f = Fixture::new();
        let mut cfg: Value =
            serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
        cfg["backup"] = json!({"includeState":false,"keepDays":1});
        fs::write(
            f.0.join("config/config.json"),
            serde_json::to_vec(&cfg).unwrap(),
        )
        .unwrap();
        fs::write(f.0.join("data/probe.json"), br#"{"value":"before"}"#).unwrap();
        let pre = crate::backup::create_pre_restore(&f.context(), &|| Ok(())).unwrap();
        let manifest = crate::backup::verify_archive(&pre, &|| Ok(())).unwrap();
        assert!(manifest.files.contains_key("conversations.db"));
        assert!(
            manifest.files.contains_key("state/probe.json"),
            "pre-restore backups override includeState=false"
        );
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 86400);
        fs::File::options()
            .write(true)
            .open(&pre)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let ordinary = f.backup();
        assert!(crate::backup::verify_archive(&pre, &|| Ok(()))
            .unwrap()
            .files
            .contains_key("conversations.db"));
        assert!(crate::backup::verify_archive(&ordinary, &|| Ok(()))
            .unwrap()
            .files
            .contains_key("conversations.db"));
        assert!(
            pre.exists(),
            "seven-day pin overrides shorter ordinary retention"
        );
        assert!(!crate::backup::verify_archive(&ordinary, &|| Ok(()))
            .unwrap()
            .files
            .contains_key("state/probe.json"));
        fs::write(pre.with_extension("zip.restore-until"), b"0").unwrap();
        f.backup();
        assert!(
            !pre.exists(),
            "expired protection returns the archive to ordinary retention"
        );
    }

    fn write_stale_settings_sidecars(context: &RuntimeContext) {
        for suffix in ["-wal", "-shm", "-journal"] {
            fs::write(
                context
                    .runtime_root()
                    .join(format!("data/settings.db{suffix}")),
                b"stale settings sidecar",
            )
            .unwrap();
        }
    }

    #[derive(Default)]
    struct FakeControl {
        stops: usize,
        unhealthy: bool,
        fail_write: Option<usize>,
        writes: usize,
        alerts: Vec<String>,
        health_finished: Option<i64>,
        health_error: Option<String>,
        fail_rollback_stop: bool,
        fail_after_apply: bool,
        leave_conversation_sidecars: bool,
        leave_settings_sidecars: bool,
        leave_settings_sidecars_on_publish: bool,
        settings_sidecars_after_replace: Option<[bool; 3]>,
        fail_relative: Option<&'static str>,
        replaced: Vec<String>,
        probe_settings_write: bool,
        settings_probe: Option<Result<(), u16>>,
        writer_takes_gate_during_stop: bool,
        writer_hold: Option<fs::File>,
        store_free_at_stop: Vec<bool>,
        restarts: usize,
        probe_store_replaced: bool,
        settings_after_replace: Option<Result<(), u16>>,
        observe_generation: bool,
        generation_at_health: Option<console_auth::Generation>,
        generation_fault: Option<&'static str>,
        on_stop: Option<Box<dyn FnMut(&RuntimeContext, usize) -> Result<(), String> + Send>>,
        on_after_snapshot: Option<Box<dyn FnMut(&RuntimeContext) -> Result<(), String> + Send>>,
        on_health: Option<Box<dyn FnMut(&RuntimeContext) -> Result<(), String> + Send>>,
    }
    impl Control for FakeControl {
        fn preflight(&mut self, _: &RuntimeContext) -> Result<(), String> {
            Ok(())
        }
        fn stop(&mut self, context: &RuntimeContext, _: u64) -> Result<(), String> {
            self.stops += 1;
            if let Some(hook) = self.on_stop.as_mut() {
                hook(context, self.stops)?;
            }
            // The store gate is free while the restore waits for the owners and the task gates (a stop is the first
            // of those waits); a writer that takes it now holds it until the restore gives up.
            match context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock") {
                Ok(gate) => {
                    self.store_free_at_stop.push(true);
                    if self.writer_takes_gate_during_stop {
                        self.writer_hold = Some(gate);
                    }
                }
                Err(_) => self.store_free_at_stop.push(false),
            }
            if self.fail_rollback_stop && self.stops == 2 {
                return Err("fixture rollback stop failed".into());
            }
            Ok(())
        }
        fn health(&mut self, context: &RuntimeContext, budget: Duration) -> Result<(), String> {
            assert_eq!(budget, Duration::from_secs(120));
            if let Some(hook) = self.on_health.as_mut() {
                hook(context)?;
            }
            if self.observe_generation {
                let _config = crate::social_state::acquire_config_gate(context)?;
                self.generation_at_health = console_auth::restore_generation(context)?;
            }
            self.health_finished = Some(crate::parity_clock::now_ms());
            if self.unhealthy {
                Err(self
                    .health_error
                    .clone()
                    .unwrap_or_else(|| "fixture health deadline expired".into()))
            } else {
                Ok(())
            }
        }
        fn restart(&mut self, _: &RuntimeContext) -> Result<(), String> {
            self.restarts += 1;
            Ok(())
        }
        fn store_replaced(&mut self, context: &RuntimeContext) {
            if self.leave_settings_sidecars || self.leave_settings_sidecars_on_publish {
                let root = context.runtime_root();
                self.settings_sidecars_after_replace = Some(
                    ["-wal", "-shm", "-journal"]
                        .map(|suffix| root.join(format!("data/settings.db{suffix}")).exists()),
                );
            }
            if self.probe_store_replaced {
                self.settings_after_replace = Some(
                    crate::settings::apply(context, "reply.wakeQuietMs", &json!(4321), "probe", "console")
                        .map(|_| ())
                        .map_err(|(status, _)| status),
                );
            }
        }
        fn after_apply(&mut self, _context: &RuntimeContext) -> Result<(), String> {
            if self.fail_after_apply {
                return Err("fixture simulated crash right after apply".into());
            }
            Ok(())
        }
        fn alert(&mut self, _: &RuntimeContext, _: &Value, reason: &str) {
            self.alerts.push(reason.into());
        }
        fn after_snapshot(&mut self, context: &RuntimeContext) -> Result<(), String> {
            if self.leave_conversation_sidecars && self.stops == 1 {
                for suffix in ["-wal", "-shm", "-journal"] {
                    fs::write(
                        context
                            .runtime_root()
                            .join(format!("data/conversations.db{suffix}")),
                        b"stale conversation sidecar",
                    )
                    .unwrap();
                }
            }
            if self.leave_settings_sidecars && self.stops == 1 {
                write_stale_settings_sidecars(context);
            }
            if let Some(hook) = self.on_after_snapshot.as_mut() {
                hook(context)?;
            }
            Ok(())
        }
        fn publish_generation(&mut self, context: &RuntimeContext) -> Result<console_auth::Generation, GenerationWriteError> {
            if self.leave_settings_sidecars_on_publish && self.stops == 1 {
                write_stale_settings_sidecars(context);
            }
            let Some(fault) = self.generation_fault.take() else {
                return console_auth::rotate_restore_generation(context);
            };
            struct ClearHook;
            impl Drop for ClearHook {
                fn drop(&mut self) {
                    crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
                }
            }
            let _clear = ClearHook;
            crate::guarded_file::STEP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(move |phase| {
                if phase == fault {
                    Err(std::io::Error::other("fixture marker publication failed"))
                } else {
                    Ok(())
                }
            })));
            console_auth::rotate_restore_generation(context)
        }
        fn replace(
            &mut self,
            context: &RuntimeContext,
            area: RuntimeArea,
            relative: &str,
            input: &mut dyn Read,
            authority: Option<&AuthorityGuard<'_>>,
        ) -> Result<(), String> {
            self.writes += 1;
            self.replaced.push(label(area, relative));
            if self.probe_settings_write && self.settings_probe.is_none() {
                self.settings_probe = Some(
                    crate::settings::apply(context, "reply.wakeQuietMs", &json!(4321), "probe", "console")
                        .map(|_| ())
                        .map_err(|(status, _)| status),
                );
            }
            let fail_relative = self.fail_relative.is_some_and(|name| name == relative);
            if fail_relative {
                self.fail_relative = None;
            }
            if self.fail_write == Some(self.writes) || fail_relative {
                struct Interrupted<'a>(&'a mut dyn Read, bool);
                impl Read for Interrupted<'_> {
                    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                        if self.1 {
                            return Err(std::io::Error::other("fixture disk replacement failed"));
                        }
                        self.1 = true;
                        let size = bytes.len().min(16);
                        self.0.read(&mut bytes[..size])
                    }
                }
                return context.write_atomic_from(area, relative, &mut Interrupted(input, false), authority);
            }
            context.write_atomic_from(area, relative, input, authority)
        }
    }
    fn memory(f: &Fixture) -> String {
        rusqlite::Connection::open(f.0.join("data/memory.db"))
            .unwrap()
            .query_row("SELECT value FROM probe", [], |r| r.get(0))
            .unwrap()
    }
    fn conversation(f: &Fixture) -> String {
        rusqlite::Connection::open_with_flags(
            f.0.join("data/conversations.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
        .query_row("SELECT value FROM probe", [], |r| r.get(0))
        .unwrap()
    }

    fn mutate(f: &Fixture) {
        rusqlite::Connection::open(f.0.join("data/conversations.db"))
            .unwrap()
            .execute("UPDATE probe SET value='current conversation'", [])
            .unwrap();
        rusqlite::Connection::open(f.0.join("data/memory.db"))
            .unwrap()
            .execute("UPDATE probe SET value='current memory'", [])
            .unwrap();
        fs::write(f.0.join("resources/docs/test.md"), "current doc").unwrap();
        fs::write(f.0.join("data/probe.json"), br#"{"value":"current"}"#).unwrap();
        fs::write(f.0.join("resources/docs/new.md"), "new doc").unwrap();
        let mut cfg: Value =
            serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
        cfg["currentOnly"] = json!(true);
        fs::write(
            f.0.join("config/config.json"),
            serde_json::to_vec(&cfg).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn migration_during_backup_never_loses_a_trait_and_full_restore_retries_exactly_once() {
        use std::cell::Cell;
        use std::sync::atomic::AtomicBool;
        // With a live WAL the first SQLite step reads the source. A closed database
        // has already been staged and verified by the time the destination opens.
        for (during, live, copied_rows) in [
            ("memory.db", true, 1),
            ("memory.db", false, 0),
            ("conversations.db", false, 0),
        ] {
            let f = Fixture::new();
            let context = f.context();
            drop(crate::memory::open_ready_for_runtime(&context).unwrap());
            let migrate = || crate::memory::run_migration_once(&context, &AtomicBool::new(false), None).unwrap();
            migrate();
            let original = json!({"conversations": {"group:101": {
                "memberImpressions": {"1001": {"traits": ["violet"], "lastSeenAt": 42}}
            }}});
            let path = f.0.join("data/social-v2.json");
            fs::write(&path, original.to_string()).unwrap();
            let live_connection =
                live.then(|| crate::memory::open_ready_for_runtime(&context).unwrap());
            let ran = Cell::new(false);
            let archive = crate::backup::create(&context, &|| {
                // The first cancellation check with this destination open precedes its first SQLite step.
                if !ran.get() && fs::read_dir(f.0.join("backups")).is_ok_and(|mut files| {
                    files.any(|entry| entry.unwrap().path().join(during).is_file())
                }) {
                    ran.set(true);
                    migrate();
                }
                Ok(())
            })
            .unwrap();
            drop(live_connection);
            assert!(ran.get(), "migration did not interleave with {during}");
            let rows = || crate::memory::open_read_only_for_runtime(&context).unwrap()
                .query_row("SELECT count(*) FROM memory WHERE owner_id='group:101' AND subject='1001' AND content='violet'", [], |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(rows(), 1);
            let cleaned = fs::read(&path).unwrap();
            let restore = |memory_only| {
                let plan = preview(&context, &archive, memory_only).unwrap();
                execute_with(&context, &archive, memory_only, plan["confirmation"].as_str().unwrap(),
                    "fixture-admin", &mut FakeControl::default()).unwrap();
            };
            restore(false);
            assert_eq!(rows(), copied_rows, "during {during}, live={live}");
            assert_eq!(
                context.read_social_state().unwrap(),
                original,
                "retain the source before taking the SQL snapshot"
            );
            migrate();
            assert_eq!(rows(), 1);
            assert_eq!(fs::read(&path).unwrap(), cleaned);
            restore(true);
            assert_eq!(rows(), copied_rows, "memory-only restores exactly the archived database");
            assert_eq!(fs::read(&path).unwrap(), cleaned, "memory-only must not restore social input");
        }
    }

    #[test]
    fn confirmed_restore_applies_exact_scope_and_restarts_with_a_pre_restore_backup() {
        for (memory_only, archive_state) in [(true, true), (false, true), (false, false)] {
            let f = Fixture::new();
            fs::write(f.0.join("data/probe.json"), br#"{"value":"old"}"#).unwrap();
            if !archive_state {
                let mut cfg: Value =
                    serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap())
                        .unwrap();
                cfg["backup"]["includeState"] = json!(false);
                fs::write(
                    f.0.join("config/config.json"),
                    serde_json::to_vec(&cfg).unwrap(),
                )
                .unwrap();
            }
            let archive = f.backup();
            mutate(&f);
            let plan = preview(&f.context(), &archive, memory_only).unwrap();
            let mut control = FakeControl {
                leave_conversation_sidecars: true,
                ..Default::default()
            };
            let result = execute_with(
                &f.context(),
                &archive,
                memory_only,
                plan["confirmation"].as_str().unwrap(),
                "fixture-admin",
                &mut control,
            )
            .unwrap();
            for suffix in ["-wal", "-shm", "-journal"] {
                let sidecar = f.0.join(format!("data/conversations.db{suffix}"));
                if memory_only {
                    assert_eq!(fs::read(&sidecar).unwrap(), b"stale conversation sidecar");
                    fs::remove_file(sidecar).unwrap();
                } else {
                    assert!(!sidecar.exists(), "runtime restore must remove {suffix}");
                }
            }
            assert_eq!(
                conversation(&f),
                if memory_only {
                    "current conversation"
                } else {
                    "old conversation"
                }
            );
            assert_eq!(memory(&f), "old memory");
            assert_eq!(control.stops, 1);
            assert!(control.alerts.is_empty());
            assert_eq!(
                fs::read_to_string(f.0.join("resources/docs/test.md")).unwrap(),
                if memory_only {
                    "current doc"
                } else {
                    "old doc"
                }
            );
            assert_eq!(f.0.join("resources/docs/new.md").exists(), memory_only);
            let state: Value =
                serde_json::from_slice(&fs::read(f.0.join("data/probe.json")).unwrap()).unwrap();
            assert_eq!(
                state["value"],
                if memory_only || !archive_state {
                    "current"
                } else {
                    "old"
                }
            );
            let config: Value =
                serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
            assert_eq!(config.get("currentOnly").is_some(), memory_only);
            let pre = Path::new(result["preRestoreBackup"].as_str().unwrap());
            let pre_manifest = crate::backup::verify_archive(pre, &|| Ok(())).unwrap();
            assert!(pre_manifest.files.contains_key("memory.db"));
            assert_eq!(
                pre_manifest.files.contains_key("conversations.db"),
                !memory_only
            );
            assert_eq!(pre_manifest.files.contains_key("config.json"), !memory_only);
            let until: i64 = fs::read_to_string(pre.with_extension("zip.restore-until"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                until >= control.health_finished.unwrap() + 7 * 86_400_000,
                "protection starts after restored health"
            );
            assert_eq!(
                pre_manifest.files.contains_key("state/probe.json"),
                !memory_only
            );
            let audit = fs::read_to_string(f.0.join("data/audit/audit.jsonl")).unwrap();
            assert!(
                audit.contains("fixture-admin")
                    && audit.contains("succeeded")
                    && audit.contains(archive.file_name().unwrap().to_str().unwrap())
            );
        }
    }

    #[test]
    fn failed_replace_or_health_restores_current_files_restarts_and_alerts() {
        for during_replace in [true, false] {
            let f = Fixture::new();
            fs::write(f.0.join("data/probe.json"), br#"{"value":"old"}"#).unwrap();
            let archive = f.backup();
            mutate(&f);
            let current_config = fs::read(f.0.join("config/config.json")).unwrap();
            let plan = preview(&f.context(), &archive, false).unwrap();
            let mut control = FakeControl {
                unhealthy: !during_replace,
                fail_write: during_replace.then_some(2),
                ..Default::default()
            };
            let error = execute_with(
                &f.context(),
                &archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "rollback-admin",
                &mut control,
            )
            .unwrap_err();
            assert!(
                error.contains(if during_replace {
                    "temp/write"
                } else {
                    "health deadline expired"
                }),
                "{error}"
            );
            assert_eq!(memory(&f), "current memory");
            assert_eq!(conversation(&f), "current conversation");
            assert_eq!(
                fs::read(f.0.join("config/config.json")).unwrap(),
                current_config
            );
            assert_eq!(
                fs::read_to_string(f.0.join("resources/docs/test.md")).unwrap(),
                "current doc"
            );
            assert!(f.0.join("resources/docs/new.md").exists());
            assert_eq!(
                fs::read_to_string(f.0.join("data/probe.json")).unwrap(),
                r#"{"value":"current"}"#
            );
            assert_eq!(
                control.stops, 2,
                "rollback must stop writers again after failed health"
            );
            assert_eq!(control.alerts.len(), 1);
            assert!(control.alerts[0].contains("pre-restore backup restored"));
            assert!(
                matches!(crate::lifecycle::DesiredStore::new(f.0.join("data/lifecycle")).read(), crate::lifecycle::DesiredRead::Present(r) if r.state == crate::lifecycle::DesiredState::Running)
            );
            let audit = fs::read_to_string(f.0.join("data/audit/audit.jsonl")).unwrap();
            assert!(audit.contains("rollback-admin") && audit.contains("failed"));
        }
    }

    #[test]
    fn restored_unfinished_harness_turns_are_paused_and_accept_administrator_resolution() {
        for unreadable_outbox in [false, true] {
            use crate::harness::{Harness, ModelRoute, Status, TurnRequest};
            use crate::turn_ledger::{self, Recorder, State};
            let f = Fixture::new();
            let context = f.context();
            let mut cfg = context.load_config().unwrap();
            cfg["harness"] = json!({"model":"fake-chat"});
            fs::write(
                f.0.join("config/harness-api-key"),
                "synthetic-restore-key-77",
            )
            .unwrap();
            fs::write(f.0.join("config/config.json"), cfg.to_string()).unwrap();
            let archive = {
                let context = context.clone();
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(async {
                        let harness = Harness::open(&context).unwrap();
                        let mut handles = Vec::new();
                        for id in ["unknown", "unfinished", "uncertain", "cancelled"] {
                            let key = format!("private:{id}");
                            if id != "unknown" {
                                turn_ledger::insert_restored_turn(
                                    &context,
                                    id,
                                    &key,
                                    "generation-77",
                                    1,
                                    "chat",
                                )
                                .unwrap();
                            }
                            handles.push(
                                harness
                                    .admit(TurnRequest {
                                        id: id.into(),
                                        conversation: key,
                                        generation: "generation-77".into(),
                                        prompt: "interrupted input".into(),
                                        media: Vec::new(),
                                        profile: "chat".into(),
                                        route: ModelRoute::from_runtime(&context, &cfg).unwrap(),
                                        deadline: Duration::from_secs(10),
                                        tools: crate::harness::Tools::empty(),
                                        limits: crate::harness::Limits::from_config(&cfg),
                                    })
                                    .unwrap(),
                            );
                        }
                        crate::send_outbox::append_record(
                            &context,
                            &json!({
                                "k":"intent", "batch":"uncertain-batch", "key":"private:uncertain",
                                "epoch":"generation-77", "t":2, "messages":["possibly delivered"],
                            }),
                        )
                        .unwrap();
                        crate::send_outbox::append_record(
                            &context,
                            &json!({
                                "k":"attempt", "batch":"uncertain-batch", "idx":0, "t":3,
                            }),
                        )
                        .unwrap();
                        // No yield: every admission is committed, no model work has started.
                        // Runtime retirement then aborts these tasks, leaving the durable running rows.
                        let archive = crate::backup::create(&context, &|| Ok(())).unwrap();
                        Recorder::attach(&context, "cancelled", "private:cancelled")
                            .end("cancelled", "cancelled after backup")
                            .unwrap();
                        archive
                    })
                })
                .join()
                .unwrap()
            };
            if unreadable_outbox {
                fs::write(
                    f.0.join("data/send-outbox.jsonl"),
                    "unreadable send evidence\n",
                )
                .unwrap();
            }
            let outbox_before = fs::read(f.0.join("data/send-outbox.jsonl")).unwrap();
            let plan = preview(&context, &archive, false).unwrap();
            execute_with(
                &context,
                &archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "fixture",
                &mut FakeControl::default(),
            )
            .unwrap();
            let turns = turn_ledger::read_turns(&context).unwrap();
            let harness = Harness::open(&context).unwrap();
            assert!(matches!(
                harness.status("cancelled").unwrap(),
                Some(Status::Cancelled)
            ));
            for (id, reason) in [
                ("unknown", "harness-restore-unknown"),
                ("unfinished", "harness-interrupted"),
                ("uncertain", "send-unresolved"),
            ] {
                let turn = turns
                    .iter()
                    .find(|t| t.id == id)
                    .expect("restored turn missing from administrator ledger");
                assert_eq!(turn.state, State::Paused, "{id}");
                let reason = if unreadable_outbox {
                    "send-unresolved"
                } else {
                    reason
                };
                assert_eq!(turn.pause_reason, reason, "{id}");
                assert!(matches!(harness.status(id).unwrap(), Some(Status::Running)));
                if reason == "send-unresolved" {
                    assert_eq!(
                        crate::console::handle_turns_resolve(
                            &context,
                            &json!({"turnId":id,"action":"retry"}).to_string()
                        )
                        .unwrap_err()
                        .0,
                        409
                    );
                }
                let action = if id == "uncertain" {
                    "retry"
                } else {
                    "abandon"
                };
                let response = crate::console::handle_turns_resolve(
                    &context,
                    &json!({"turnId":id,"action":action,"confirm":true}).to_string(),
                )
                .unwrap();
                assert_eq!(response["ok"], true);
                // Apply the existing bridge resolution boundary, without replay or any network task.
                crate::harness::resolve_interrupted(&context, id).unwrap();
                Recorder::attach(&context, id, &turn.key).applied().unwrap();
                assert!(matches!(
                    harness.status(id).unwrap(),
                    Some(Status::Cancelled)
                ));
            }
            assert!(
                turns.iter().all(|t| t.attempts.is_empty()),
                "restore must not submit model work"
            );
            assert_eq!(
                fs::read(f.0.join("data/send-outbox.jsonl")).unwrap(),
                outbox_before,
                "restore/resolution must not append sends or rewrite unreadable evidence"
            );
        }
    }

    #[test]
    fn restored_unfinished_tool_intent_requires_confirmed_retry() {
        use crate::harness::{
            store::Store, Event, Harness, Limits, ModelRoute, Status, Tools, TurnRequest,
        };
        use crate::turn_ledger::{self, Recorder, State};
        use genai::chat::{ChatMessage, ToolCall, ToolResponse};

        for (known_turn, uncertain_result) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let f = Fixture::new();
            let context = f.context();
            let mut cfg = context.load_config().unwrap();
            cfg["harness"] = json!({"model":"fake-chat"});
            fs::write(
                f.0.join("config/harness-api-key"),
                "synthetic-restore-key-77",
            )
            .unwrap();
            let id = "unfinished-tool";
            let key = "private:unfinished-tool";
            if known_turn {
                turn_ledger::insert_restored_turn(&context, id, key, "generation-77", 1, "chat")
                    .unwrap();
            }
            let request = TurnRequest {
                id: id.into(),
                conversation: key.into(),
                generation: "generation-77".into(),
                prompt: "interrupted tool input".into(),
                media: Vec::new(),
                profile: "chat".into(),
                route: ModelRoute::from_runtime(&context, &cfg).unwrap(),
                deadline: Duration::from_secs(10),
                tools: Tools::empty(),
                limits: Limits::from_config(&cfg),
            };
            let call = ToolCall {
                call_id: "restore-call-77".into(),
                fn_name: "qq_send_private_message".into(),
                fn_arguments: json!({"message":"possibly delivered"}),
                thought_signatures: None,
            };
            let message = ChatMessage::assistant(vec![call.clone()]);
            let archive = {
                // Model a process lost after the durable intent but before result settlement.
                // Use the store's real schema-v2 writes; never dispatch a handler or model request.
                let store = Store::open(&context).unwrap();
                store.admit(&request).unwrap();
                let attempt = store
                    .complete_step(
                        id,
                        &Event::Assistant {
                            text: String::new(),
                            raw: json!({}),
                            message: message.clone(),
                        },
                    )
                    .unwrap();
                let run = store.tool_start(id, &attempt, &call).unwrap();
                if uncertain_result {
                    let outcome = json!({"_meta":{"herDelivery":"unknown"}});
                    let result =
                        ChatMessage::tool(ToolResponse::from_tool_call(&call, outcome.to_string()));
                    store.tool_result(id, &run, &result, &outcome).unwrap();
                }
                crate::backup::create(&context, &|| Ok(())).unwrap()
            };
            let plan = preview(&context, &archive, false).unwrap();
            execute_with(
                &context,
                &archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "fixture",
                &mut FakeControl::default(),
            )
            .unwrap();

            let turns = turn_ledger::read_turns(&context).unwrap();
            let turn = turns.iter().find(|t| t.id == id).unwrap();
            assert_eq!(turn.state, State::Paused);
            assert_eq!(
                turn.pause_reason, "send-unresolved",
                "known turn: {known_turn}, uncertain result: {uncertain_result}"
            );
            let harness = Harness::open(&context).unwrap();
            assert!(matches!(harness.status(id).unwrap(), Some(Status::Running)));
            assert_eq!(
                crate::console::handle_turns_resolve(
                    &context,
                    &json!({"turnId":id,"action":"retry"}).to_string()
                )
                .unwrap_err()
                .0,
                409
            );
            assert_eq!(
                crate::console::handle_turns_resolve(
                    &context,
                    &json!({"turnId":id,"action":"retry","confirm":true}).to_string()
                )
                .unwrap()["ok"],
                true
            );
            crate::harness::resolve_interrupted(&context, id).unwrap();
            Recorder::attach(&context, id, key).applied().unwrap();
            assert!(matches!(
                harness.status(id).unwrap(),
                Some(Status::Cancelled)
            ));

            // Reconciliation/resolution preserves canonical facts and tool state;
            // neither a result nor a send may be fabricated while closing local authority.
            let db =
                rusqlite::Connection::open(context.data_dir().join("conversations.db")).unwrap();
            let payload: String = db
                .query_row(
                    "SELECT payload FROM events WHERE turn_id=?1 AND kind='assistant'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&payload).unwrap()["message"],
                serde_json::to_value(&message).unwrap()
            );
            let (state, result): (String, Option<String>) = db
                .query_row(
                    "SELECT state,result FROM tool_runs WHERE turn_id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            if uncertain_result {
                assert_eq!(state, "uncertain");
                assert_eq!(
                    serde_json::from_str::<Value>(&result.unwrap()).unwrap(),
                    json!({"_meta":{"herDelivery":"unknown"}})
                );
            } else {
                assert_eq!(state, "running");
                assert!(result.is_none());
            }
            let results: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE turn_id=?1 AND kind='tool_result'",
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(results, i64::from(uncertain_result));
            assert!(crate::send_outbox::read_records(&context)
                .unwrap()
                .is_empty());
        }
    }

    fn continuation_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    /// The admitted turn's task owns the conversation store handle and the turn owner lock until
    /// that task ends, so the runtime is shut down with a bounded wait before the fixture root
    /// (and every file inside it) is allowed to disappear; the removal itself stays fatal.
    fn harness_continuation(backup_while_running: bool, write_during_snapshot: bool) {
        let runtime = continuation_runtime();
        let fixture = runtime
            .block_on(harness_restore_continuation(backup_while_running, write_during_snapshot));
        runtime.shutdown_timeout(Duration::from_secs(30));
        drop(fixture);
    }

    #[test]
    fn harness_conversation_continues_after_runtime_restore() {
        harness_continuation(false, false);
    }

    #[test]
    fn restored_empty_completion_keeps_its_ledger_reason() {
        use crate::harness::{store::Store, Limits, ModelRoute, Status, Tools, TurnRequest};
        use crate::turn_ledger::Recorder;

        let f = Fixture::new();
        let context = f.context();
        let mut cfg = context.load_config().unwrap();
        cfg["harness"] = json!({"model":"fake-chat"});
        fs::write(f.0.join("config/harness-api-key"), "synthetic-restore-key").unwrap();
        let mut turns = Vec::new();
        let archive = {
            let store = Store::open(&context).unwrap();
            for reason in ["observationSleep", "ok"] {
                let key = format!("private:{reason}");
                let turn = Recorder::begin_reserved2(&context, &key, "harness", "atMention", "generation", &[]).unwrap();
                store.admit(&TurnRequest {
                    id: turn.id.clone(), conversation: key, generation: "generation".into(),
                    prompt: "wake".into(), media: Vec::new(), profile: "reserved2".into(),
                    route: ModelRoute::from_runtime(&context, &cfg).unwrap(), deadline: Duration::from_secs(10),
                    tools: Tools::empty(), limits: Limits::from_config(&cfg),
                }).unwrap();
                turns.push((turn, reason));
            }
            f.backup()
        };
        for (turn, reason) in &turns { turn.end("completed", reason).unwrap(); }
        let plan = preview(&context, &archive, false).unwrap();
        execute_with(&context, &archive, false, plan["confirmation"].as_str().unwrap(), "fixture",
            &mut FakeControl::default()).unwrap();
        let store = Store::open(&context).unwrap();
        let db = rusqlite::Connection::open(context.data_dir().join("conversations.db")).unwrap();
        for (turn, reason) in turns {
            let status = store.status(&turn.id).unwrap().unwrap();
            match reason {
                "observationSleep" => assert!(matches!(status, Status::ObservationSleep)),
                _ => assert!(matches!(status, Status::Completed(text) if text.is_empty())),
            }
            let recorded: String = db.query_row(
                "SELECT json_extract(payload,'$.reason') FROM events WHERE turn_id=?1 AND kind='turn_ended'",
                [&turn.id], |row| row.get(0),
            ).unwrap();
            assert_eq!(recorded, reason);
        }
    }

    #[test]
    fn harness_turn_completed_after_backup_does_not_block_restored_conversation() {
        harness_continuation(true, false);
    }

    #[test]
    fn conversation_wal_write_during_backup_verifies_and_restores_consistently() {
        harness_continuation(true, true);
    }

    async fn harness_restore_continuation(
        backup_while_running: bool,
        write_during_snapshot: bool,
    ) -> Fixture {
        use crate::harness::{Harness, ModelRoute, Status, TurnRequest};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let f = Fixture::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (release_tx, mut release_rx) = tokio::sync::oneshot::channel();
        let model = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in ["archived reply", "discarded reply", "continued reply"] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut size = None;
                loop {
                    let mut line = String::new();
                    assert!(socket.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            size = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                }
                let mut body = vec![0; size.unwrap()];
                socket.read_exact(&mut body).await.unwrap();
                requests.push(serde_json::from_slice::<Value>(&body).unwrap());
                if backup_while_running && requests.len() == 1 {
                    (&mut release_rx).await.unwrap();
                }
                let content = json!({"id":"restore-77","object":"chat.completion.chunk","model":"fake-chat","choices":[{"index":0,"delta":{"content":reply},"finish_reason":null}]});
                let end = json!({"id":"restore-77","object":"chat.completion.chunk","model":"fake-chat","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
                let body = format!("data: {content}\n\ndata: {end}\n\ndata: [DONE]\n\n");
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
            requests
        });
        let mut cfg: Value =
            serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
        cfg["harness"] = json!({"model":"fake-chat"});
        fs::write(f.0.join("config/config.json"), cfg.to_string()).unwrap();
        fs::write(
            f.0.join("config/harness-api-key"),
            "synthetic-restore-key-77",
        )
        .unwrap();
        fs::write(
            f.0.join("dependencies.json"),
            json!({"model":endpoint,"dsh":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"})
                .to_string(),
        )
        .unwrap();
        fn request(context: &RuntimeContext, cfg: &Value, id: &str, prompt: &str) -> TurnRequest {
            TurnRequest {
                id: id.into(),
                conversation: "private:fixture".into(),
                generation: "generation-77".into(),
                prompt: prompt.into(),
                media: Vec::new(),
                profile: "chat".into(),
                route: ModelRoute::from_runtime(context, cfg).unwrap(),
                deadline: Duration::from_secs(10),
                tools: crate::harness::Tools::empty(),
                limits: crate::harness::Limits::from_config(cfg),
            }
        }
        // Joining the isolated runtime models process retirement: no SQLite handle or
        // unfinished harness task from the original process can survive replacement.
        let context = f.context();
        let saved = {
            let context = context.clone();
            let cfg = cfg.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let harness = Harness::open(&context).unwrap();
                    let ledger = crate::turn_ledger::Recorder::begin(
                        &context,
                        "private:fixture",
                        "harness",
                        "chat",
                        "generation-77",
                        &[],
                        None,
                    )
                    .unwrap();
                    let mut first = harness
                        .admit(request(
                            &context,
                            &cfg,
                            &ledger.id,
                            "remember archived input",
                        ))
                        .unwrap();
                    let archive = if backup_while_running {
                        assert!(matches!(
                            harness.status(&ledger.id).unwrap(),
                            Some(Status::Running)
                        ));
                        let archive = if write_during_snapshot {
                            use std::cell::RefCell;
                            let padding = rusqlite::Connection::open(context.data_dir().join("conversations.db")).unwrap();
                            // Force multiple snapshot steps, then make the actual turn's
                            // completion commit in WAL between two of those steps.
                            padding.execute_batch("PRAGMA wal_autocheckpoint=0; CREATE TABLE backup_padding(value BLOB); INSERT INTO backup_padding VALUES(zeroblob(8388608)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
                            let total: u64 = padding
                                .query_row("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()", [], |r| r.get::<_, i64>(0))
                                .unwrap()
                                .try_into()
                                .unwrap();
                            let release = RefCell::new(Some(release_tx));
                            let archive = crate::backup::create(&context, &|| {
                                if release.borrow().is_some() {
                                    let partial = match fs::read_dir(context.runtime_root().join("backups")) {
                                        Ok(entries) => entries.filter_map(Result::ok)
                                            .map(|e| e.path().join("conversations.db"))
                                            .filter_map(|p| fs::metadata(p).ok())
                                            .any(|m| m.len() > 0 && m.len() < total),
                                        // The first cancellation check precedes destination creation.
                                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                                        Err(error) => panic!("backup staging could not be observed: {error}"),
                                    };
                                    if partial {
                                        release.borrow_mut().take().unwrap().send(()).unwrap();
                                        let deadline = Instant::now() + Duration::from_secs(10);
                                        while matches!(harness.status(&ledger.id).unwrap(), Some(Status::Running)) {
                                            assert!(Instant::now() < deadline, "turn did not commit during the partial snapshot");
                                            std::thread::sleep(Duration::from_millis(5));
                                        }
                                        assert!(matches!(harness.status(&ledger.id).unwrap(), Some(Status::Completed(text)) if text == "archived reply"));
                                        println!("conversation turn committed while its online snapshot was partial");
                                    }
                                }
                                Ok(())
                            }).unwrap();
                            assert!(release.borrow().is_none(), "backup did not overlap the conversation writer");
                            crate::backup::verify_archive(&archive, &|| Ok(())).unwrap();
                            drop(padding);
                            archive
                        } else {
                            let archive = crate::backup::create(&context, &|| Ok(())).unwrap();
                            release_tx.send(()).unwrap();
                            archive
                        };
                        assert_eq!(first.wait().await.unwrap(), "archived reply");
                        ledger
                            .end("completed", "fixture finished after backup")
                            .unwrap();
                        archive
                    } else {
                        assert_eq!(first.wait().await.unwrap(), "archived reply");
                        ledger
                            .end("completed", "fixture finished before backup")
                            .unwrap();
                        crate::backup::create(&context, &|| Ok(())).unwrap()
                    };
                    let mut discarded = harness
                        .admit(request(
                            &context,
                            &cfg,
                            "discarded",
                            "discard this later input",
                        ))
                        .unwrap();
                    assert_eq!(discarded.wait().await.unwrap(), "discarded reply");
                    (archive, ledger.id)
                })
            })
            .join()
            .unwrap()
        };
        let (saved, saved_id) = saved;
        let plan = preview(&context, &saved, false).unwrap();
        execute_with(
            &context,
            &saved,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture",
            &mut FakeControl::default(),
        )
        .unwrap();
        let harness = Harness::open(&context).unwrap();
        assert!(
            matches!(harness.status(&saved_id).unwrap(), Some(Status::Completed(text))
                if text == if backup_while_running && !write_during_snapshot { "" } else { "archived reply" })
        );
        assert!(harness.status("discarded").unwrap().is_none());
        let mut next = harness
            .admit(request(
                &context,
                &cfg,
                "continued",
                "continue archived chat",
            ))
            .unwrap();
        assert_eq!(next.wait().await.unwrap(), "continued reply");
        let requests = tokio::time::timeout(Duration::from_secs(10), model)
            .await
            .unwrap()
            .unwrap();
        let messages = requests[2]["messages"].as_array().unwrap();
        assert!(messages
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == "remember archived input"));
        assert_eq!(
            messages
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"] == "archived reply"),
            !backup_while_running || write_during_snapshot,
            "restore must not invent an assistant fact absent from the snapshot"
        );
        assert_eq!(
            messages.last().unwrap()["content"],
            "continue archived chat"
        );
        assert!(!serde_json::to_string(messages).unwrap().contains("discard"));
        f
    }

    #[test]
    fn legacy_archive_and_rollback_restore_conversation_database_presence() {
        for (archive_has_conversations, unhealthy) in [(false, false), (false, true), (true, true)]
        {
            let f = Fixture::new();
            if !archive_has_conversations {
                fs::remove_file(f.0.join("data/conversations.db")).unwrap();
            }
            let archive = f.backup();
            if archive_has_conversations {
                // The current runtime never opened the harness. Rollback must remove
                // conversation storage introduced by a failed restore.
                fs::remove_file(f.0.join("data/conversations.db")).unwrap();
            } else {
                rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap()
                        .execute_batch("CREATE TABLE probe(value TEXT); INSERT INTO probe VALUES('current conversation');").unwrap();
            }
            let plan = preview(&f.context(), &archive, false).unwrap();
            if !archive_has_conversations {
                assert!(plan["removes"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("data/conversations.db")));
            }
            let mut control = FakeControl {
                unhealthy,
                ..Default::default()
            };
            let result = execute_with(
                &f.context(),
                &archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "fixture",
                &mut control,
            );
            assert_eq!(result.is_err(), unhealthy);
            let should_exist = unhealthy && !archive_has_conversations;
            assert_eq!(f.0.join("data/conversations.db").exists(), should_exist);
            if should_exist {
                assert_eq!(conversation(&f), "current conversation");
            }
            for suffix in ["-wal", "-shm", "-journal"] {
                assert!(!f.0.join(format!("data/conversations.db{suffix}")).exists());
            }
        }
    }

    #[test]
    fn rollback_failure_audit_keeps_recovery_status_and_archive_outside_truncated_reason() {
        let f = Fixture::new();
        let archive = f.backup();
        mutate(&f);
        let context = f.context();
        let plan = preview(&context, &archive, false).unwrap();
        let mut control = FakeControl {
            unhealthy: true,
            health_error: Some(format!(
                "fixture health failure: {}",
                "component probe failed without progress; ".repeat(20)
            )),
            fail_rollback_stop: true,
            ..Default::default()
        };
        let error = execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "rollback-failure-admin",
            &mut control,
        )
        .unwrap_err();
        assert!(
            error.contains("rollback failed: fixture rollback stop failed"),
            "{error}"
        );
        assert_eq!(control.alerts.len(), 1);
        assert!(control.alerts[0].contains("rollback failed"));
        let text = fs::read_to_string(f.0.join("data/audit/audit.jsonl")).unwrap();
        let event: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(event["by"], "rollback-failure-admin");
        assert_eq!(event["result"], "failed");
        assert_eq!(event["rollbackStatus"], "failed", "{event}");
        let id = event["preRestoreArchive"]
            .as_str()
            .expect("separate recovery archive identifier");
        assert!(
            !id.contains(['/', '\\', ':']),
            "archive id must survive path scrubbing"
        );
        let recovery = f.0.join("backups").join(id);
        assert_ne!(recovery, archive);
        crate::backup::verify_archive(&recovery, &|| Ok(())).unwrap();
        let detail = event["detail"].as_str().unwrap();
        assert!(
            detail.chars().count() <= 300,
            "diagnostic text remains bounded"
        );
        assert!(
            !detail.contains("rollback failed"),
            "long original verdict demonstrates why structured recovery fields are necessary"
        );
    }

    fn console_refusal_audit(case: &str) {
        use crate::lifecycle::{Acquire, OwnerGate, LIVE_LOCK};
        let f = Fixture::new();
        let context = f.context();
        let archive = f.backup();
        let plan = preview(&context, &archive, true).unwrap();
        let mut confirmation = plan["confirmation"].as_str().unwrap();
        let _busy = (case == "busy").then(|| operation_gate(&context).unwrap());
        if case == "stale" {
            confirmation = "stale-confirmation";
        }
        let _foreign_owner = if case == "preflight" {
            crate::lifecycle::validate_owner_gate_paths(context.data_dir()).unwrap();
            match OwnerGate::new(context.data_dir().join("logs").join(LIVE_LOCK)).acquire(
                "foreign",
                crate::lifecycle::current_identity().unwrap(),
                None,
                crate::parity_clock::now_ms(),
                Duration::ZERO,
            ) {
                Acquire::Acquired(owner) => Some(owner),
                other => panic!("fixture owner acquisition failed: {other:?}"),
            }
        } else {
            None
        };
        if case == "spawn" {
            // Unit test images live in deps/, without the packaged CLI twin. Exercise
            // the real OS spawn failure without changing any installed executable.
            let twin = std::env::current_exe()
                .unwrap()
                .with_file_name(if cfg!(windows) {
                    "her-cli.exe"
                } else {
                    "her-cli"
                });
            assert!(
                !twin.exists(),
                "fixture requires an unpackaged test executable"
            );
        }
        let error = queue(&context, &archive, true, confirmation).unwrap_err();
        match case {
            "busy" => assert!(error.contains("update or another restore"), "{error}"),
            "stale" => assert!(error.contains("confirmation"), "{error}"),
            "preflight" => assert!(error.contains("live owner"), "{error}"),
            "spawn" => assert!(
                !error.contains("confirmation") && !error.contains("owner"),
                "{error}"
            ),
            _ => unreachable!(),
        }
        assert!(!f.0.join("data/lifecycle/desired-state.json").exists());
        let text = fs::read_to_string(f.0.join("data/audit/audit.jsonl")).unwrap_or_default();
        let entries: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let event = entries
            .iter()
            .find(|event| event["action"] == "backup.restore")
            .unwrap_or_else(|| panic!("{case} console refusal must be audited: {text}"));
        assert_eq!(event["by"], "console:administrator");
        assert_eq!(
            event["archive"],
            json!(crate::subprocess::external_path(&archive).unwrap()),
            "the audit names the selected archive in its ordinary filesystem spelling"
        );
        assert_eq!(event["scope"], "memory");
        assert_eq!(event["result"], "failed");
        assert!(!event["detail"].as_str().unwrap().is_empty());
        assert_eq!(
            entries.len(),
            1,
            "one audit record per refused console request"
        );
    }
    #[test]
    fn console_busy_refusal_is_audited() {
        console_refusal_audit("busy");
    }
    #[test]
    fn console_stale_refusal_is_audited() {
        console_refusal_audit("stale");
    }
    #[test]
    fn console_preflight_refusal_is_audited() {
        console_refusal_audit("preflight");
    }
    #[test]
    fn console_spawn_refusal_is_audited() {
        console_refusal_audit("spawn");
    }

    #[test]
    fn damaged_changed_unconfirmed_and_busy_restores_never_stop_the_bridge_and_are_audited() {
        let f = Fixture::new();
        let archive = f.backup();
        let plan = preview(&f.context(), &archive, true).unwrap();
        let confirmation = plan["confirmation"].as_str().unwrap();
        let mut control = FakeControl::default();
        let gate = operation_gate(&f.context()).unwrap();
        assert!(execute_with(
            &f.context(),
            &archive,
            true,
            confirmation,
            "busy-admin",
            &mut control
        )
        .unwrap_err()
        .contains("update or another restore"));
        drop(gate);
        let restore_gate = f
            .context()
            .open_locked_file(RuntimeArea::Data, "locks/restore.lock")
            .unwrap();
        assert!(execute_with(
            &f.context(),
            &archive,
            true,
            confirmation,
            "busy-admin",
            &mut control
        )
        .unwrap_err()
        .contains("another restore"));
        drop(restore_gate);
        assert!(execute_with(
            &f.context(),
            &archive,
            false,
            confirmation,
            "wrong-scope",
            &mut control
        )
        .unwrap_err()
        .contains("confirmation"));
        assert!(execute_with(
            &f.context(),
            &archive,
            true,
            "",
            "unconfirmed-admin",
            &mut control
        )
        .unwrap_err()
        .contains("confirmation"));
        let other = Fixture::new();
        assert!(execute_with(
            &other.context(),
            &archive,
            true,
            confirmation,
            "wrong-runtime",
            &mut control
        )
        .unwrap_err()
        .contains("confirmation"));
        assert!(!other.0.join("data/lifecycle/desired-state.json").exists());
        fs::write(&archive, b"damaged").unwrap();
        assert!(execute_with(
            &f.context(),
            &archive,
            true,
            confirmation,
            "damaged-admin",
            &mut control
        )
        .is_err());
        assert_eq!(control.stops, 0);
        assert_eq!(memory(&f), "old memory");
        assert!(!f.0.join("data/lifecycle/desired-state.json").exists());
        let audit = fs::read_to_string(f.0.join("data/audit/audit.jsonl")).unwrap();
        for by in [
            "busy-admin",
            "wrong-scope",
            "unconfirmed-admin",
            "damaged-admin",
        ] {
            assert!(audit.contains(by));
        }
    }

    #[test]
    fn ordinary_path_drops_the_verbatim_prefix_or_keeps_it_visibly() {
        assert_eq!(ordinary_path(Path::new(r"\\?\C:\x\backups\a.zip")), r"C:\x\backups\a.zip");
        assert_eq!(ordinary_path(Path::new(r"\\?\UNC\srv\share\a.zip")), r"\\srv\share\a.zip");
        assert_eq!(ordinary_path(Path::new(r"\\?\GLOBALROOT\x")), r"\\?\GLOBALROOT\x");
    }

    fn setup_owner_chat_fixture(f: &Fixture) {
        let mut cfg: Value =
            serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
        cfg["ownerQQ"] = json!(7001);
        fs::write(f.0.join("config/config.json"), cfg.to_string()).unwrap();
        fs::write(
            f.0.join("data/social-v2.json"),
            json!({"conversations": {"private:7001": {"agentToken": "tok-216"}}}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn approval_snapshot_rollback_restores_an_empty_library_inventory() {
        let f = Fixture::new();
        let library = f.0.join("data/personas.json");
        let evolution = f.0.join("data/evolution.db");
        fs::write(&library, r#"{"lastManualApproval":"fixture-approval"}"#).unwrap();
        rusqlite::Connection::open(&evolution)
            .unwrap()
            .execute_batch(
                "CREATE TABLE persona_suggestions(status TEXT, payload_json TEXT);
             INSERT INTO persona_suggestions VALUES('publishing', '{\"publication\":{\"token\":\"fixture-approval\",\"previous\":\"fixture-base\"}}');",
            )
            .unwrap();
        let archive = f.backup();
        fs::remove_file(&library).unwrap();
        fs::remove_file(&evolution).unwrap();
        fs::write(
            f.0.join("config/config.json"),
            json!({
                "consoleToken":"fixture","backup":{"includeState":false}
            })
            .to_string(),
        )
        .unwrap();
        let ctx = f.context();
        let plan = preview(&ctx, &archive, false).unwrap();
        assert_eq!(plan["includesState"], true);
        let mut control = FakeControl {
            on_stop: Some(Box::new(|context, stops| {
                if stops == 1 {
                    // The final state file disappears after startup and preview.
                    fs::remove_file(context.data_dir().join("social-v2.json")).unwrap();
                }
                Ok(())
            })),
            unhealthy: true,
            ..Default::default()
        };
        let error = execute_with(
            &ctx,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "approval-admin",
            &mut control,
        )
        .unwrap_err();
        assert!(error.contains("pre-restore backup restored"), "{error}");
        assert!(!evolution.exists());
        assert!(
            !library.exists(),
            "rollback retained the forward library without its reservation"
        );
    }

    #[test]
    fn approval_snapshot_partial_restore_keeps_a_late_publication() {
        let f = Fixture::new();
        fs::write(
            f.0.join("config/config.json"),
            json!({
                "consoleToken":"fixture","backup":{"includeState":false}
            })
            .to_string(),
        )
        .unwrap();
        let archive = f.backup();
        let ctx = f.context();
        let plan = preview(&ctx, &archive, false).unwrap();
        assert_eq!(plan["includesState"], false);
        let generation = console_auth::restore_generation(&ctx).unwrap();
        let mut control = FakeControl {
            on_stop: Some(Box::new(|context, stops| {
                if stops == 1 {
                    fs::write(
                        context.data_dir().join("personas.json"),
                        r#"{"published":true}"#,
                    )
                    .unwrap();
                    rusqlite::Connection::open(context.data_dir().join("evolution.db"))
                        .unwrap()
                        .execute_batch(
                            "CREATE TABLE persona_suggestions(status TEXT, payload_json TEXT);
                           INSERT INTO persona_suggestions VALUES('publishing', '{\"publication\":{\"token\":\"fixture-approval\",\"previous\":\"fixture-base\"}}');",
                        )
                        .unwrap();
                }
                Ok(())
            })),
            ..Default::default()
        };
        let result = execute_with(
            &ctx,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "approval-admin",
            &mut control,
        );
        let error = result.expect_err("partial restore erased an outstanding approval");
        assert!(error.contains("Restore refused after stopping"), "{error}");
        assert_eq!((control.writes, control.restarts), (0, 1));
        assert_eq!(console_auth::restore_generation(&ctx).unwrap(), generation);
        let path = ctx.data_dir().join("evolution.db");
        assert!(path.is_file());
        assert_eq!(
            fs::read_to_string(ctx.data_dir().join("personas.json")).unwrap(),
            r#"{"published":true}"#
        );
        assert_eq!(
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row("SELECT status FROM persona_suggestions", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "publishing"
        );
        let memory = preview(&ctx, &archive, true).unwrap();
        execute_with(
            &ctx,
            &archive,
            true,
            memory["confirmation"].as_str().unwrap(),
            "approval-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        assert!(ctx.data_dir().join("evolution.db").is_file());
    }

    #[test]
    fn pre_restore_backup_runs_after_quiesce_and_captures_late_writes_for_rollback() {
        for memory_only in [true, false] {
            let f = Fixture::new();
            setup_owner_chat_fixture(&f);
            set_quiet(&f, 4000);
            let archive = f.backup();
            mutate(&f);
            set_quiet(&f, 5000);
            let plan = preview(&f.context(), &archive, memory_only).unwrap();
            let mut control = FakeControl {
                unhealthy: true,
                on_stop: Some(Box::new(move |context, stops| {
                    if stops == 1 {
                        // Before quiescence finishes, the exclusive writer restore gate is not held yet.
                        let _shared = context
                            .open_shared_locked_file(RuntimeArea::Data, WRITER_RESTORE_GATE)
                            .expect("writer restore gate must be free during stop");
                        drop(_shared);
                        let conn = crate::memory::open_ready_for_runtime(context)?;
                        conn.execute(
                            "UPDATE probe SET value='late memory before quiesce'",
                            [],
                        )
                        .map_err(|e| e.to_string())?;
                        if !memory_only {
                            crate::memory_actions::tool_action(
                                context,
                                "settings-set",
                                &json!({
                                    "key": "private:7001",
                                    "token": "tok-216",
                                    "settingKey": "socialV2.reply.wakeQuietMs",
                                    "value": 6123
                                }),
                            )?;
                        }
                    }
                    Ok(())
                })),
                on_after_snapshot: Some(Box::new(|context| {
                    // When the pre-restore snapshot runs, the exclusive writer restore gate is held.
                    assert_eq!(
                        context
                            .open_shared_locked_file(RuntimeArea::Data, WRITER_RESTORE_GATE)
                            .unwrap_err(),
                        "runtime file is already locked"
                    );
                    Ok(())
                })),
                ..Default::default()
            };
            let error = execute_with(
                &f.context(),
                &archive,
                memory_only,
                plan["confirmation"].as_str().unwrap(),
                "late-write-admin",
                &mut control,
            )
            .unwrap_err();
            assert!(error.contains("pre-restore backup restored"), "{error}");
            assert_eq!(
                memory(&f),
                "late memory before quiesce",
                "rollback must preserve late memory writes made before quiesce completed"
            );
            assert_eq!(
                quiet(&f),
                Some(if memory_only { 5000 } else { 6123 }),
                "full rollback must preserve late chat settings writes before quiesce completed"
            );
        }
    }

    #[test]
    fn memory_only_restore_succeeds_with_corrupt_or_missing_conversations_and_settings() {
        for case in ["corrupt", "missing"] {
            let f = Fixture::new();
            set_quiet(&f, 4200);
            let archive = f.backup();
            mutate(&f);
            let conv_path = f.0.join("data/conversations.db");
            let settings_path = f.0.join("data/settings.db");
            let journal_path = f.0.join("data/settings.db-journal");
            if case == "corrupt" {
                fs::write(&conv_path, b"corrupt conversations bytes").unwrap();
                fs::write(&settings_path, b"corrupt settings bytes").unwrap();
                fs::write(&journal_path, b"leftover journal").unwrap();
            } else {
                fs::remove_file(&conv_path).unwrap();
                fs::remove_file(&settings_path).unwrap();
            }

            let plan = preview(&f.context(), &archive, true).unwrap();
            let result = execute_with(
                &f.context(),
                &archive,
                true,
                plan["confirmation"].as_str().unwrap(),
                "fixture-admin",
                &mut FakeControl::default(),
            )
            .unwrap();
            assert_eq!(memory(&f), "old memory");

            let pre = Path::new(result["preRestoreBackup"].as_str().unwrap());
            let manifest = crate::backup::verify_archive(pre, &|| Ok(())).unwrap();
            assert_eq!(
                manifest.files.keys().cloned().collect::<Vec<_>>(),
                vec!["memory.db"],
                "memory-only pre-restore snapshot must contain memory.db only"
            );
            assert!(
                preview(&f.context(), pre, false).is_err(),
                "full restore must reject a memory.db-only archive"
            );
            assert!(preview(&f.context(), pre, true).is_ok());

            if case == "corrupt" {
                assert_eq!(fs::read(&conv_path).unwrap(), b"corrupt conversations bytes");
                assert_eq!(fs::read(&settings_path).unwrap(), b"corrupt settings bytes");
                assert_eq!(fs::read(&journal_path).unwrap(), b"leftover journal");

                // Full-scope restore must still refuse damaged databases.
                rusqlite::Connection::open(f.0.join("data/memory.db"))
                    .unwrap()
                    .execute("UPDATE probe SET value='current memory'", [])
                    .unwrap();
                let full_plan = preview(&f.context(), &archive, false).unwrap();
                let mut full_control = FakeControl::default();
                let error = execute_with(
                    &f.context(),
                    &archive,
                    false,
                    full_plan["confirmation"].as_str().unwrap(),
                    "fixture-admin",
                    &mut full_control,
                )
                .unwrap_err();
                assert!(
                    error.contains("conversation") || error.contains("settings"),
                    "{error}"
                );
                assert_eq!(full_control.writes, 0);
                assert_eq!(memory(&f), "current memory");
            } else {
                assert!(!conv_path.exists());
                assert!(!settings_path.exists());
            }
        }
    }

    #[test]
    fn archive_backup_settings_validation_uses_archive_settings_db_overlay() {
        let f = Fixture::new();
        let context = f.context();
        crate::settings::apply(&context, "backup.time", &json!("04:30"), "admin", "console")
            .unwrap();
        let archive = f.backup();

        // Archive config.json alone has an invalid backup.time ("99:99"), but its own settings.db
        // overlay supplies "04:30". Meanwhile the live runtime holds a different value ("06:00").
        let mut invalid_cfg: Value =
            serde_json::from_slice(&fs::read(f.0.join("config/config.json")).unwrap()).unwrap();
        invalid_cfg["backup"] = json!({"time": "99:99"});
        let overlaid = rewrite_archive(
            &archive,
            "overlaid-backup.zip",
            "config.json",
            &serde_json::to_vec(&invalid_cfg).unwrap(),
        );
        crate::settings::apply(&context, "backup.time", &json!("06:00"), "admin", "console")
            .unwrap();

        let plan = preview(&context, &overlaid, false).unwrap();
        execute_with(
            &context,
            &overlaid,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        assert_eq!(
            context.load_config().unwrap()["backup"]["time"],
            json!("04:30"),
            "full restore must validate and apply the archive's own settings.db overlay"
        );

        // Removing settings.db from that archive must fail validation even though the live
        // runtime's settings.db currently holds a valid backup.time ("04:30").
        let mut source = zip::ZipArchive::new(fs::File::open(&overlaid).unwrap()).unwrap();
        let mut entries = Vec::new();
        for index in 0..source.len() {
            let mut entry = source.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            if name == "settings.db" {
                continue;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            entries.push((name, bytes));
        }
        drop(source);
        if let Some((_, manifest)) = entries.iter_mut().find(|(name, _)| name == "manifest.json") {
            let mut value: Value = serde_json::from_slice(manifest).unwrap();
            value["files"].as_object_mut().unwrap().remove("settings.db");
            *manifest = serde_json::to_vec(&value).unwrap();
        }
        let without_store = overlaid.with_file_name("no-settings-invalid-backup.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&without_store).unwrap());
        for (name, bytes) in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&bytes).unwrap();
        }
        writer.finish().unwrap();

        let error = preview(&context, &without_store, false).unwrap_err();
        assert!(
            error.contains("backup.time"),
            "live settings.db must never mask invalid archive config.json: {error}"
        );
    }

    #[test]
    fn restore_gate_blocks_and_defers_unstopped_memory_and_chat_settings_writers() {
        use std::sync::mpsc;

        // 1. Active memory-only restore defers concurrent unstopped memory.db writers/openers
        //    until replacement finishes, then lets them proceed on the restored state.
        let f = Fixture::new();
        setup_owner_chat_fixture(&f);
        let context = f.context();
        let cfg = context.load_config().unwrap();
        set_quiet(&f, 4000);
        let archive = f.backup();
        set_quiet(&f, 5000);
        let plan = preview(&context, &archive, true).unwrap();
        let confirmation = plan["confirmation"].as_str().unwrap().to_string();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut control = FakeControl {
            on_after_snapshot: Some(Box::new(move |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(())
            })),
            ..Default::default()
        };

        std::thread::scope(|scope| {
            let restore_ctx = context.clone();
            let restore_archive = archive.clone();
            let restore_handle = scope.spawn(move || {
                execute_with(
                    &restore_ctx,
                    &restore_archive,
                    true,
                    &confirmation,
                    "gate-admin",
                    &mut control,
                )
            });

            entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let (mem_id_tx, mem_id_rx) = std::sync::mpsc::channel();
            let mem_ctx = context.clone();
            let mem_writer = scope.spawn(move || {
                mem_id_tx.send(std::thread::current().id()).unwrap();
                crate::memory_actions::tool_action(
                    &mem_ctx,
                    "write",
                    &json!({
                        "key": "private:7001",
                        "token": "tok-216",
                        "content": "deferred memory write"
                    }),
                )
            });
            let (settings_id_tx, settings_id_rx) = std::sync::mpsc::channel();
            let settings_ctx = context.clone();
            let settings_writer = scope.spawn(move || {
                settings_id_tx.send(std::thread::current().id()).unwrap();
                crate::memory_actions::tool_action(
                    &settings_ctx,
                    "settings-set",
                    &json!({
                        "key": "private:7001",
                        "token": "tok-216",
                        "settingKey": "socialV2.reply.wakeQuietMs",
                        "value": 6543
                    }),
                )
            });
            let (opener_id_tx, opener_id_rx) = std::sync::mpsc::channel();
            let store_ctx = context.clone();
            let store_cfg = cfg.clone();
            let direct_opener = scope.spawn(move || {
                opener_id_tx.send(std::thread::current().id()).unwrap();
                crate::memory::open_store(&store_ctx, &store_cfg).map(|_| ())
            });

            let mem_id = mem_id_rx.recv_timeout(Duration::from_secs(4)).unwrap();
            let settings_id = settings_id_rx.recv_timeout(Duration::from_secs(4)).unwrap();
            let opener_id = opener_id_rx.recv_timeout(Duration::from_secs(4)).unwrap();
            wait_until_writer_gate_contended(&[mem_id, settings_id, opener_id]);
            assert!(
                !mem_writer.is_finished(),
                "memory tool writer must block while restore holds the writer gate"
            );
            assert!(
                !settings_writer.is_finished(),
                "chat settings writer must block while restore holds the writer gate"
            );
            assert!(
                !direct_opener.is_finished(),
                "direct memory store opener must block while restore holds the writer gate"
            );

            release_tx.send(()).unwrap();
            restore_handle.join().unwrap().unwrap();
            let mem_res = mem_writer.join().unwrap();
            assert!(mem_res.is_ok(), "mem_writer failed: {mem_res:?}");
            let settings_res = settings_writer.join().unwrap();
            assert!(settings_res.is_ok(), "settings_writer failed: {settings_res:?}");
            let direct_res = direct_opener.join().unwrap();
            assert!(direct_res.is_ok(), "direct_opener failed: {direct_res:?}");
        });

        assert_eq!(quiet(&f), Some(6543));
        let search = crate::memory_actions::tool_action(
            &context,
            "search",
            &json!({"key": "private:7001", "token": "tok-216", "query": "deferred"}),
        )
        .unwrap();
        assert_eq!(search["count"], 1, "{search}");

        // 1b. Full restore also holds WRITER_RESTORE_GATE during snapshot/replacement and keeps
        //     RECOVERY_INTENT refusing unstopped writers/openers during Verifying until
        //     finish_recovery clears the intent.
        set_quiet(&f, 5000);
        let full_archive = f.backup();
        set_quiet(&f, 6543);
        let full_plan = preview(&context, &full_archive, false).unwrap();
        let full_conf = full_plan["confirmation"].as_str().unwrap().to_string();
        let (f_entered_tx, f_entered_rx) = mpsc::channel();
        let (f_release_tx, f_release_rx) = mpsc::channel();
        let (h_entered_tx, h_entered_rx) = mpsc::channel();
        let (h_release_tx, h_release_rx) = mpsc::channel();
        let mut full_control = FakeControl {
            on_after_snapshot: Some(Box::new(move |_| {
                f_entered_tx.send(()).unwrap();
                f_release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(())
            })),
            on_health: Some(Box::new(move |_| {
                h_entered_tx.send(()).unwrap();
                h_release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(())
            })),
            ..Default::default()
        };
        std::thread::scope(|scope| {
            let restore_ctx = context.clone();
            let restore_archive = full_archive.clone();
            let restore_handle = scope.spawn(move || {
                execute_with(
                    &restore_ctx,
                    &restore_archive,
                    false,
                    &full_conf,
                    "gate-admin",
                    &mut full_control,
                )
            });
            f_entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let (verify_id_tx, verify_id_rx) = std::sync::mpsc::channel();
            let mem_ctx = context.clone();
            let during_verify = scope.spawn(move || {
                verify_id_tx.send(std::thread::current().id()).unwrap();
                crate::memory_actions::tool_action(
                    &mem_ctx,
                    "write",
                    &json!({
                        "key": "private:7001",
                        "token": "tok-216",
                        "content": "blocked during verify"
                    }),
                )
            });
            let verify_id = verify_id_rx.recv_timeout(Duration::from_secs(4)).unwrap();
            wait_until_writer_gate_contended(&[verify_id]);
            assert!(!during_verify.is_finished(), "must block on writer_gate_exclusive");
            f_release_tx.send(()).unwrap();
            h_entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let during_err = during_verify.join().unwrap().unwrap_err();
            assert_eq!(during_err, RECOVERY_REASON);
            h_release_tx.send(()).unwrap();
            restore_handle.join().unwrap().unwrap();
        });
        assert_eq!(quiet(&f), Some(5000));
        assert!(crate::memory_actions::tool_action(
            &context,
            "write",
            &json!({
                "key": "private:7001",
                "token": "tok-216",
                "content": "allowed after finish_recovery"
            }),
        )
        .is_ok());
        assert_eq!(quiet(&f), Some(5000));
        crate::memory_actions::tool_action(
            &context,
            "settings-set",
            &json!({
                "key": "private:7001",
                "token": "tok-216",
                "settingKey": "socialV2.reply.wakeQuietMs",
                "value": 6543
            }),
        )
        .unwrap();

        // 2. When restore holds the writer gate past the bounded wait, writers refuse cleanly
        //    without mutating memory.db or settings.db.
        let exclusive = context
            .open_locked_file(RuntimeArea::Data, WRITER_RESTORE_GATE)
            .unwrap();
        std::thread::scope(|scope| {
            let mem_err = scope.spawn(|| {
                crate::memory_actions::tool_action(
                    &context,
                    "write",
                    &json!({
                        "key": "private:7001",
                        "token": "tok-216",
                        "content": "refused memory write"
                    }),
                )
                .unwrap_err()
            });
            let settings_err = scope.spawn(|| {
                crate::memory_actions::tool_action(
                    &context,
                    "settings-set",
                    &json!({
                        "key": "private:7001",
                        "token": "tok-216",
                        "settingKey": "socialV2.reply.wakeQuietMs",
                        "value": 7777
                    }),
                )
                .unwrap_err()
            });
            let open_err = scope.spawn(|| {
                crate::memory::open_store(&context, &cfg)
                    .err()
                    .expect("open_store must refuse while restore gate is held")
            });
            assert!(mem_err.join().unwrap().contains("restore is in progress"));
            assert!(settings_err.join().unwrap().contains("restore is in progress"));
            assert!(open_err.join().unwrap().contains("restore is in progress"));
        });
        drop(exclusive);
        assert_eq!(quiet(&f), Some(6543));

        // 3. An unstopped shared writer holding the gate past the restore wait refuses the
        //    restore cleanly after stopping without modifying any runtime database.
        let shared = writer_gate_shared(&context).unwrap().unwrap();
        let plan = preview(&context, &archive, true).unwrap();
        let mut refused_control = FakeControl::default();
        let err = execute_with(
            &context,
            &archive,
            true,
            plan["confirmation"].as_str().unwrap(),
            "gate-admin",
            &mut refused_control,
        )
        .unwrap_err();
        drop(shared);
        assert!(err.contains("Restore refused after stopping"), "{err}");
        assert_eq!(refused_control.stops, 1);
        assert_eq!(refused_control.writes, 0);
        assert_eq!(refused_control.restarts, 1);
    }

    #[test]
    fn ticket385_restore_preserves_live_ledger_across_v2_archive() {
        use crate::harness::store::Store;
        use crate::turn_ledger::{self, Recorder};
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let f = Fixture::new();
        let context = f.context();
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        {
            let _store = Store::open(&context).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            conn.execute_batch(
                "DROP TABLE verbatim_messages;
                 DROP TABLE verbatim_receipts;
                 DROP TABLE verbatim_state;
                 DROP TABLE verbatim_fts;
                 DROP TABLE IF EXISTS turn_ledger_notes;
                 DROP TABLE IF EXISTS turn_ledger_attempts;
                 DROP TABLE IF EXISTS turn_ledger_turns;
                 DROP TABLE IF EXISTS turn_ledger_replacements;
                 DROP TABLE IF EXISTS turn_ledger_resets;
                 DROP TABLE IF EXISTS turn_ledger_held;
                 DROP TABLE IF EXISTS turn_ledger_ended_holds;
                 DROP TABLE IF EXISTS recovery_reported;
                 DROP TABLE IF EXISTS turn_ledger_meta;
                 INSERT INTO sessions(id, conversation, generation) VALUES('sess-v2', 'private:1', 'gen-v2');
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        fs::write(
            f.0.join("data/recovery-reported.json"),
            r#"["group:1|message:archived-reported"]"#,
        )
        .unwrap();
        let archive = f.backup();

        // Live destination upgrades with live turns and live recovery_reported.
        fs::remove_file(f.0.join("data/recovery-reported.json")).unwrap();
        {
            let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            conn.execute("DELETE FROM sessions WHERE id='sess-v2'", []).unwrap();
        }
        let live_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-live", &[], None).unwrap();
        live_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:live-reported"));

        let plan = preview(&context, &archive, false).unwrap();
        execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();

        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "live turn must survive v2 restore: {turns:?}");
        assert!(!f.0.join("data/recovery-reported.json").exists(), "extracted recovery-reported.json must be removed");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let archived_sess: i64 = conn.query_row("SELECT COUNT(*) FROM sessions WHERE id='sess-v2'", [], |r| r.get(0)).unwrap();
        assert_eq!(archived_sess, 1, "archive conversation facts must be restored");
        let reported_live: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-reported')", [], |r| r.get(0)).unwrap();
        let reported_arch: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:archived-reported')", [], |r| r.get(0)).unwrap();
        assert!(reported_live && reported_arch, "recovery_reported must union live and archived entries: live={reported_live} arch={reported_arch}");
    }

    #[test]
    fn ticket385_restore_preserves_live_ledger_when_archive_lacks_conversations_db() {
        use crate::turn_ledger::{self, Recorder};
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let f = Fixture::new();
        let context = f.context();
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        let archive = f.backup();

        let live_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-live", &[], None).unwrap();
        live_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:live-no-db"));

        let plan = preview(&context, &archive, false).unwrap();
        execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();

        assert!(f.0.join("data/conversations.db").exists(), "live ledger must keep v3 conversations.db");
        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "live turn must survive restore without conversations.db");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let reported: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-no-db')", [], |r| r.get(0)).unwrap();
        assert!(reported, "live recovery_reported must survive restore without conversations.db");
    }


    #[test]
    fn verbatim_state_excluded_restore_rejects_a_clear_mismatch_in_either_direction() {
        let f = Fixture::with_inbound(json!({"groups":[41]}));
        let context = f.context();
        let config = f.0.join("config/config.json");
        let mut cfg: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        cfg["backup"] = json!({"includeState":false});
        fs::write(config, cfg.to_string()).unwrap();
        let key = "group:41";
        let social = f.0.join("data/social-v2.json");
        let db = f.0.join("data/conversations.db");
        let receive = |event: &str| {
            crate::social_state::record_reserved2_incoming(
                &context,
                &cfg,
                key,
                event,
                json!({"text":event,"time":42}),
            )
            .unwrap()
        };
        assert_eq!(receive("old"), 1);
        let old_social = fs::read(&social).unwrap();
        let before = f.backup();
        let confirmed = preview(&context, &before, false).unwrap();
        assert_eq!(confirmed["includesState"], false);
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/session/clear-history",
            Some(&json!({"key":key,"confirm":true})),
        );
        assert_eq!(status, 200, "{body}");
        let cleared = f.backup();
        let cleared_social = fs::read(&social).unwrap();
        let mut control = FakeControl::default();
        let result = execute_with(
            &context,
            &before,
            false,
            confirmed["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut control,
        );
        assert!(
            result.is_err(),
            "a state-excluded restore would undo the clear"
        );
        assert!(result.unwrap_err().contains("backup that includes state"));
        assert_eq!((control.stops, control.writes), (0, 0));
        assert_eq!(fs::read(&social).unwrap(), cleared_social);
        assert!(preview(&context, &before, true).is_ok());

        let apply = |archive: &Path| {
            let plan = preview(&context, archive, false).unwrap();
            execute_with(
                &context,
                archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "fixture-admin",
                &mut FakeControl::default(),
            )
            .unwrap();
        };
        // A matching clear epoch leaves newer social state in place and still advances the floor.
        assert_eq!(receive("new"), 2);
        let matching = fs::read(&social).unwrap();
        apply(&cleared);
        assert_eq!(fs::read(&social).unwrap(), matching);
        assert_eq!(receive("later"), 3);

        // A legacy destination with a projection has no SQL proof of the same clear.
        fs::remove_file(&db).unwrap();
        fs::write(&social, &old_social).unwrap();
        let refused = preview(&context, &cleared, false);
        assert!(
            refused.is_err(),
            "an old projection must not accompany a restored clear"
        );
        assert!(refused.unwrap_err().contains("backup that includes state"));
        assert_eq!(fs::read(&social).unwrap(), old_social);
        assert!(!db.exists());
        // With no surviving projection there is nothing to conflict with a restored boundary.
        fs::write(&social, "{}").unwrap();
        apply(&cleared);
        assert_eq!(receive("fresh"), 2);
    }

    #[test]
    fn verbatim_older_full_restore_preserves_live_floor_identity_and_archived_text_only() {
        use crate::harness::store::verbatim::read::{Detail, Reader};
        let f = Fixture::with_inbound(json!({"groups":[41,42]}));
        let context = f.context();
        let cfg = json!({});
        let key = "group:41";
        let peer = "group:42";
        let receive = |key: &str, event: &str, id: Option<&str>, text: &str| {
            crate::social_state::record_mimic_incoming(
                &context,
                &cfg,
                &crate::social_state::mode_stamp(&context).unwrap(),
                key,
                event,
                json!({"messageId":id,"text":text,"time":42,"userId":"41"}),
                None,
            )
            .unwrap()
        };
        for scope in [key, peer] {
            assert_eq!(receive(scope, "first", Some("8"), "river"), Some(1));
        }
        let rows = |scope: &str| {
            Reader::open(&context, scope, &cfg)
                .unwrap()
                .range(1, 20, 20)
                .unwrap()
                .messages
        };
        let archived = rows(key);
        let backup = f.backup();
        let restore = |memory_only| {
            let plan = preview(&context, &backup, memory_only).unwrap();
            execute_with(
                &context,
                &backup,
                memory_only,
                plan["confirmation"].as_str().unwrap(),
                "fixture-admin",
                &mut FakeControl::default(),
            )
            .unwrap();
        };
        assert_eq!(receive(key, "idless", None, "branch"), Some(2));
        assert_eq!(receive(key, "more", Some("9"), "newer"), Some(3));
        let live = rows(key);
        restore(true);
        assert_eq!(
            rows(key),
            live,
            "memory-only restore must not change conversation state"
        );
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/session/clear-history",
            Some(&json!({"key":key,"confirm":true})),
        );
        assert_eq!(status, 200, "{body}");
        assert!(rows(key).is_empty());
        assert_eq!(receive(key, "post", None, "postclear"), Some(4));
        restore(false);
        assert_eq!(
            rows(key),
            archived,
            "a full restore can bring back earlier exact text and citations"
        );
        assert_eq!(rows(peer).len(), 1);
        let reopened = f.context();
        let r = Reader::open(&reopened, key, &cfg).unwrap();
        assert!(r.search("branch", 20).unwrap().messages.is_empty());
        assert!(r.search("postclear", 20).unwrap().messages.is_empty());
        assert_eq!(
            receive(key, "fresh", None, "new"),
            Some(5),
            "never reuse the newer destination's sequence numbers"
        );
        for (event, id) in [("more", Some("9")), ("idless", None), ("post", None)] {
            assert!(
                receive(key, event, id, "branch").is_none(),
                "live receipts must remain retired"
            );
        }
        assert_eq!(receive(peer, "peer-next", None, "new"), Some(2));
        assert!(matches!(r.transport("9").unwrap(), Detail::Unavailable(_)));
        assert!(matches!(r.sequence(2).unwrap(), Detail::Unavailable(_)));
        let after = rows(key);
        assert_eq!(after.len(), 2);
        assert!(live.iter().all(|old| old.source != after[1].source));
        let again = f.context();
        assert_eq!(
            Reader::open(&again, key, &cfg)
                .unwrap()
                .range(1, 8, 20)
                .unwrap()
                .messages,
            after
        );
    }

    #[test]
    fn full_restore_clear_denies_originals_missing_from_an_intermediate_archive() {
        use crate::harness::store::verbatim::read::{Detail, Reader};
        let f = Fixture::with_inbound(json!({"groups":[41,42]}));
        let context = f.context();
        let cfg = json!({});
        let key = "group:41";
        let peer = "group:42";
        let receive = |scope: &str, event: &str| {
            crate::social_state::record_reserved2_incoming(
                &context,
                &cfg,
                scope,
                event,
                json!({"text":event,"time":42,"userId":"41"}),
            )
            .unwrap()
        };
        assert_eq!(receive(key, "earliest"), 1);
        let before_original = f.backup();
        assert_eq!(receive(key, "later cleared original"), 2);
        assert_eq!(receive(peer, "peer's first original"), 1);
        assert_eq!(receive(peer, "peer's later original"), 2);
        let with_original = f.backup();
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/session/clear-history",
            Some(&json!({"key":key,"confirm":true})),
        );
        assert_eq!(status, 200, "{body}");

        f.restore_full(&before_original);
        assert!(matches!(
            Reader::open(&context, key, &cfg).unwrap().sequence(2).unwrap(),
            Detail::Unavailable(_)
        ));
        f.restore_full(&with_original);

        let original = Reader::open(&context, key, &cfg).unwrap();
        assert!(matches!(
            original.sequence(2).unwrap(),
            Detail::Found(row) if row.text == "later cleared original"
        ));
        assert!(
            original.excluded(2).unwrap(),
            "a missing row lost the live Clear denial between full restores"
        );
        assert!(!Reader::open(&context, peer, &cfg)
            .unwrap()
            .excluded(2)
            .unwrap());
        assert_eq!(receive(key, "new original"), 3);
        assert!(!original.excluded(3).unwrap());
    }

    #[test]
    fn full_restore_clear_denies_legacy_replies_without_denying_reused_sequences() {
        use crate::harness::store::{reply_page, Store};
        let f = Fixture::with_inbound(json!({"groups":[41]}));
        let context = f.context();
        let key = "group:41";
        let peer = "group:42";
        let generation = "fixture-generation";
        drop(Store::open(&context).unwrap());
        crate::social_state::record_reserved2_incoming(
            &context,
            &json!({}),
            key,
            "seed",
            json!({"text":"seed","time":40,"userId":"41"}),
        )
        .unwrap();
        let before_reply = f.backup();
        // A legacy completed reply has no admission event with a learning revision.
        let legacy_reply = |scope: &str, id: &str, text: &str| {
            let db = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            db.execute(
                "INSERT INTO sessions(id,conversation,generation) VALUES(?1,?2,?3)",
                rusqlite::params![id, scope, generation],
            )
            .unwrap();
            db.execute(
                "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms)
                 VALUES(?1,?1,?2,'chat','completed',41)",
                rusqlite::params![id, scope],
            )
            .unwrap();
            db.execute(
                "INSERT INTO events(session_id,turn_id,kind,payload,created_ms)
                 VALUES(?1,?1,'assistant',?2,42)",
                rusqlite::params![id, json!({"text":text}).to_string()],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        let page = |scope| reply_page(&context, scope, (0, 0), Some(generation), 10).unwrap();
        let cleared_seq = legacy_reply(key, "old-turn", "cleared reply");
        let peer_seq = legacy_reply(peer, "peer-turn", "peer reply");
        assert_eq!(page(key), [(42, cleared_seq, "cleared reply".to_string())]);
        let with_reply = f.backup();
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/session/clear-history",
            Some(&json!({"key":key,"confirm":true})),
        );
        assert_eq!(status, 200, "{body}");
        assert!(page(key).is_empty(), "Clear must fence the live reply");

        f.restore_full(&before_reply);
        let new_seq = legacy_reply(key, "new-turn", "fresh reply");
        assert_eq!(new_seq, cleared_seq);
        assert_eq!(page(key), [(42, new_seq, "fresh reply".to_string())]);
        f.restore_full(&with_reply);

        assert_eq!(page(peer), [(42, peer_seq, "peer reply".to_string())]);
        assert!(
            page(key).is_empty(),
            "a full restore made a cleared legacy reply available to Digest"
        );
    }

    #[test]
    fn verbatim_backup_refuses_a_social_snapshot_crossing_a_clear() {
        let f = Fixture::with_inbound(json!({"groups":[41]}));
        let context = f.context();
        let key = "group:41";
        crate::social_state::record_reserved2_incoming(
            &context,
            &json!({}),
            key,
            "first",
            json!({"messageId":"8","text":"river","time":42}),
        )
        .unwrap();
        let crossed = std::cell::Cell::new(false);
        let backup = crate::backup::create(&context, &|| {
            if !crossed.get()
                && fs::read_dir(f.0.join("backups"))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".her-backup-")
                            && entry.path().join("memory.db").is_file()
                    })
            {
                crossed.set(true);
                let (status, body) = crate::console::admin_request(
                    &context,
                    "POST",
                    "/api/session/clear-history",
                    Some(&json!({"key":key,"confirm":true})),
                );
                assert_eq!(status, 200, "{body}");
            }
            Ok(())
        });
        assert!(
            crossed.get(),
            "the clear must run after the social snapshot"
        );
        assert!(
            backup.is_err(),
            "must not publish pre-clear social text beside post-clear SQL"
        );
        let clean = f.backup();
        assert!(clean.is_file());
        let mut interrupted = crate::conversation_state::read_document(&context).unwrap();
        interrupted["pendingHistoryClear"] = json!({"key":key,"epoch":"pending"});
        fs::write(f.0.join("data/social-v2.json"), interrupted.to_string()).unwrap();
        assert!(crate::backup::create(&context, &|| Ok(())).is_err());
    }

    #[test]
    fn verbatim_legacy_archive_over_a_v3_destination_keeps_live_projection_and_ledger() {
        use crate::harness::store::verbatim::read::Reader;
        use crate::turn_ledger::{read_turns, Recorder};
        let f = Fixture::with_inbound(json!({"private":[41]}));
        let context = f.context();
        let key = "private:41";
        let social = f.0.join("data/social-v2.json");
        let db_path = f.0.join("data/conversations.db");
        let write_projection = |seq: i64| {
            fs::write(
                &social,
                json!({"conversations":{key:{"lastUnreadSeq":seq}}}).to_string(),
            )
            .unwrap()
        };
        write_projection(5);
        let first = Recorder::begin(&context, key, "harness", "first", "early", &[], None).unwrap();
        first.end("completed", "done").unwrap();
        // The prior ledger schema and its migration marker, without v4 tables or FTS.
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "DROP TABLE verbatim_messages; DROP TABLE verbatim_receipts;
            DROP TABLE verbatim_state; DROP TABLE verbatim_fts; PRAGMA user_version=3;",
        )
        .unwrap();
        drop(db);
        let archive = f.backup();
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute(
            "UPDATE turn_ledger_turns SET reason='newer' WHERE id=?1",
            [&first.id],
        )
        .unwrap();
        drop(db);
        write_projection(42);
        fs::write(f.0.join("data/turn-ledger.jsonl"), "malformed legacy file").unwrap();
        assert_eq!(read_turns(&context).unwrap()[0].reason, "newer");
        let cfg = json!({});
        assert!(
            Reader::open(&context, key, &cfg)
                .unwrap()
                .range(1, 2, 2)
                .unwrap()
                .availability
                .uncaptured
        );
        let plan = preview(&context, &archive, false).unwrap();
        execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        let reopened = f.context();
        assert_eq!(read_turns(&reopened).unwrap()[0].reason, "newer");
        let seq = crate::social_state::record_reserved2_incoming(
            &reopened,
            &cfg,
            key,
            "new",
            json!({"text":"fresh","time":42,"userId":"41"}),
        )
        .unwrap();
        assert_eq!(
            seq, 43,
            "the migrated v3 destination has an independent projection floor"
        );
        let w = Reader::open(&reopened, key, &cfg)
            .unwrap()
            .range(40, 43, 4)
            .unwrap();
        assert!(w.availability.uncaptured);
        assert_eq!(w.messages.len(), 1);
        assert_eq!(w.earliest, Some(43));
    }

    #[test]
    fn verbatim_restore_never_relinks_a_different_source_at_the_same_number() {
        use crate::harness::store::verbatim::read::{Detail, Reader};
        let f = Fixture::with_inbound(json!({"groups":[41]}));
        let context = f.context();
        let key = "group:41";
        let cfg = json!({});
        let receive = |event: &str, id: Option<&str>, text: &str| {
            crate::social_state::record_mimic_incoming(
                &context,
                &cfg,
                &crate::social_state::mode_stamp(&context).unwrap(),
                key,
                event,
                json!({"messageId":id,"text":text,"time":42,"userId":"41"}),
                None,
            )
            .unwrap()
        };
        let row = || {
            let Detail::Found(m) = Reader::open(&context, key, &cfg)
                .unwrap()
                .transport("8")
                .unwrap()
            else {
                panic!("missing message")
            };
            m
        };
        receive("archive-id", Some("8"), "archived").unwrap();
        let archived = row();
        let backup = f.backup();
        // An independent lineage has the same sequence and transport but different admission.
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        fs::write(f.0.join("data/social-v2.json"), "{}").unwrap();
        receive("live-id", Some("8"), "live").unwrap();
        let live = row();
        assert_eq!(live.seq, archived.seq);
        assert_ne!(live.source, archived.source);
        receive("live-second", Some("9"), "second").unwrap();
        let plan = preview(&context, &backup, false).unwrap();
        execute_with(
            &context,
            &backup,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        assert_eq!(row(), archived);
        assert!(
            receive("live-id", None, "live").is_none(),
            "a transport collision must not erase the discarded branch's admission identity"
        );
        assert!(receive("live-second", Some("9"), "second").is_none());
        assert_eq!(receive("new", None, "next"), Some(3));
        assert_eq!(row(), archived);
    }

    #[test]
    fn verbatim_full_restore_does_not_republish_a_post_backup_confirmation_awaiting_projection() {
        use crate::harness::store::verbatim::read::Reader;
        use crate::recorded_send::{recover_history, History, Proof, Recorded};
        let f = Fixture::with_inbound(json!({"groups":[41]}));
        let context = f.context();
        let key = "group:41";
        let cfg = json!({});
        crate::social_state::record_reserved2_incoming(
            &context,
            &cfg,
            key,
            "old",
            json!({"text":"archived","time":42}),
        )
        .unwrap();
        let backup = f.backup();
        let mem = crate::onebot::MemoryOneBot::new();
        let ob = crate::onebot::OneBot::in_memory(mem.clone());
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "41",
        };
        {
            let batch = Recorded::begin(
                &context,
                crate::turn_ledger::now_ms,
                43,
                json!({"key":key,"purpose":"reply","messages":["pending"]}),
            )
            .unwrap();
            let blocker = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
            let settled = batch.settle(
                0,
                batch.attempt(0, None).unwrap(),
                Ok(json!({})),
                &history,
                Proof::Text("pending"),
                &[],
            );
            assert!(settled.record_error.is_none());
        }
        let records = crate::send_outbox::read_records(&context).unwrap();
        let plan = preview(&context, &backup, false).unwrap();
        execute_with(
            &context,
            &backup,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        recover_history(&context, &records).unwrap();
        let r = Reader::open(&context, key, &cfg).unwrap();
        assert!(
            r.search("pending", 20).unwrap().messages.is_empty(),
            "a discarded branch cannot be reimported from its operational outbox"
        );
        assert_eq!(r.search("archived", 20).unwrap().messages.len(), 1);
        assert!(mem.calls().is_empty());
    }

    #[test]
    fn ticket385_restore_preserves_live_ledger_across_v3_archive() {
        use crate::turn_ledger::{self, Recorder};
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let f = Fixture::new();
        let context = f.context();
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        let stale_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-stale", &[], None).unwrap();
        stale_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:archived-stale"));
        let archive = f.backup();

        // Replace live turn ledger with newer authoritative state.
        {
            let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            conn.execute_batch("DELETE FROM turn_ledger_turns; DELETE FROM recovery_reported;").unwrap();
        }
        let live_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-live", &[], None).unwrap();
        live_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:live-authoritative"));

        let plan = preview(&context, &archive, false).unwrap();
        execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();

        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "live turn missing: {turns:?}");
        assert!(!turns.iter().any(|t| t.id == stale_turn.id), "stale archive turn must not overwrite live ledger: {turns:?}");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let has_live: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-authoritative')", [], |r| r.get(0)).unwrap();
        let has_stale: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:archived-stale')", [], |r| r.get(0)).unwrap();
        assert!(has_live && !has_stale, "v3 restore must keep live recovery_reported and discard stale archive rows");
    }

    #[test]
    fn ticket385_rollback_preserves_live_ledger_and_removes_extracted_reported() {
        use crate::turn_ledger::{self, Recorder};
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let f = Fixture::new();
        let context = f.context();
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        let stale_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-arch", &[], None).unwrap();
        stale_turn.end("completed", "ok").unwrap();
        fs::write(
            f.0.join("data/recovery-reported.json"),
            r#"["group:1|message:extracted-reported"]"#,
        )
        .unwrap();
        let archive = f.backup();

        fs::remove_file(f.0.join("data/recovery-reported.json")).unwrap();
        {
            let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            conn.execute_batch("DELETE FROM turn_ledger_turns; DELETE FROM recovery_reported;").unwrap();
        }
        let live_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-live", &[], None).unwrap();
        live_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:live-rollback"));

        let plan = preview(&context, &archive, false).unwrap();
        let result = execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl {
                unhealthy: true,
                ..Default::default()
            },
        );
        assert!(result.is_err());

        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "rollback must preserve live turn: {turns:?}");
        assert!(!turns.iter().any(|t| t.id == stale_turn.id), "rollback must not leak archive turn: {turns:?}");
        assert!(!f.0.join("data/recovery-reported.json").exists(), "rollback must remove extracted recovery-reported.json");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let has_live: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-rollback')", [], |r| r.get(0)).unwrap();
        assert!(has_live, "rollback must preserve live recovery_reported");
        drop(conn);

        // Also test direct ReplaceMode::Rollback against a rollback archive with stale ledger + recovery-reported.json.
        let live_snapshot = turn_ledger::snapshot_live(&context).unwrap();
        publish_recovery_intent(
            &context,
            &RecoveryIntent {
                v: 1,
                phase: RestorePhase::Forward,
                forward_config: [0; 32],
                rollback_config: [0; 32],
                rollback_archive: [0; 32],
                destination_token: [0; 32],
                live_ledger_snapshot: [0; 32],
            },
        )
        .unwrap();
        let prepared = Prepared::open(&context, &archive, false).unwrap();
        let pair = RestorePair {
            token: "fixture".into(),
            config: fs::read(f.0.join("config/config.json")).unwrap(),
        };
        assert!(stop_and_replace(
            &context,
            "fixture-admin",
            &prepared,
            ReplaceMode::Rollback { pair: Some((&pair, &live_snapshot)) },
            &mut FakeControl::default(),
        )
        .is_ok());
        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "direct rollback must preserve live turn: {turns:?}");
        assert!(!turns.iter().any(|t| t.id == stale_turn.id), "direct rollback must replace stale archive turn: {turns:?}");
        assert!(!f.0.join("data/recovery-reported.json").exists(), "direct rollback must remove extracted recovery-reported.json");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let has_live_after: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-rollback')", [], |r| r.get(0)).unwrap();
        assert!(has_live_after, "direct rollback must preserve live recovery_reported");
    }

    #[test]
    fn item15_interrupted_restore_after_apply_preserves_live_ledger_across_recover() {
        use crate::turn_ledger::{self, Recorder};
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        let f = Fixture::new();
        let context = f.context();
        fs::remove_file(f.0.join("data/conversations.db")).unwrap();
        let stale_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-stale", &[], None).unwrap();
        stale_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:archived-stale"));
        let archive = f.backup();

        {
            let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
            conn.execute_batch("DELETE FROM turn_ledger_turns; DELETE FROM recovery_reported;").unwrap();
        }
        let live_turn = Recorder::begin(&context, "group:1", "harness", "atMention", "e-live", &[], None).unwrap();
        live_turn.end("completed", "ok").unwrap();
        assert!(turn_ledger::first_reported_in(&seen, &context, "group:1|message:live-authoritative"));

        let prepared = Prepared::open(&context, &archive, false).unwrap();
        let mut pre_restore_archive = None;
        let mut previous_path = None;
        let mut rollback = None;
        let crash_res = stop_and_replace(
            &context,
            "fixture-admin",
            &prepared,
            ReplaceMode::Forward {
                memory_only: false,
                pre_restore_archive: &mut pre_restore_archive,
                previous_path: &mut previous_path,
                rollback: &mut rollback,
            },
            &mut FakeControl {
                fail_after_apply: true,
                ..Default::default()
            },
        );
        assert!(matches!(crash_res, Err(Step::Failed(_))), "expected simulated crash after apply");
        assert!(recovery_pending(&context), "interrupted restore must leave recovery intent pending");

        let recovered = recover_with(&context, &mut FakeControl::default()).unwrap();
        assert_eq!(recovered["result"], "rolled-back");

        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == live_turn.id), "live turn missing after --recover: {turns:?}");
        assert!(!turns.iter().any(|t| t.id == stale_turn.id), "stale archive turn leaked after --recover: {turns:?}");
        let conn = rusqlite::Connection::open(f.0.join("data/conversations.db")).unwrap();
        let has_live: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:live-authoritative')", [], |r| r.get(0))
            .unwrap();
        let has_stale: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM recovery_reported WHERE event_key='group:1|message:archived-stale')", [], |r| r.get(0))
            .unwrap();
        assert!(has_live && !has_stale, "--recover must restore live recovery_reported");
        assert!(
            !f.0.join("data/console-restore-recovery/live-ledger-snapshot").exists(),
            "finished recovery must clean up live-ledger-snapshot"
        );
    }

    #[test]
    fn item16_restore_live_snapshot_releases_settings_restore_gate_before_sqlite_begin() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let f = Fixture::new();
        let context = f.context();
        let archive = f.backup();
        let gate_free = std::sync::Arc::new(AtomicBool::new(false));
        let gate_flag = gate_free.clone();
        crate::turn_ledger::RESTORE_LIVE_SNAPSHOT_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |ctx| {
                let acquired = crate::settings::restore_gate(ctx).is_ok();
                gate_flag.store(acquired, Ordering::SeqCst);
            }));
        });
        let plan = preview(&context, &archive, false).unwrap();
        execute_with(
            &context,
            &archive,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        assert!(
            gate_free.load(Ordering::SeqCst),
            "settings::restore_gate must be released before restore_live_snapshot waits on conversations.db"
        );
    }

    #[test]
    fn issue106_operation_gate_retries_brief_contention_and_fails_immediately_on_hard_link() {
        let f = Fixture::new();
        let context = f.context();

        // Brief (~60ms) hold on update-restore.lock must succeed within retry window.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let ctx_holder = context.clone();
        let holder = std::thread::spawn(move || {
            let gate = ctx_holder
                .open_locked_file(RuntimeArea::Data, "locks/update-restore.lock")
                .unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            drop(gate);
        });
        locked_rx.recv().unwrap();
        let gate = operation_gate(&context)
            .expect("brief probe contention must not refuse restore operation_gate");
        holder.join().unwrap();
        drop(gate);

        // Persistent hold (>500ms) refuses with the operation contention error.
        let held = context
            .open_locked_file(RuntimeArea::Data, "locks/update-restore.lock")
            .unwrap();
        let started = Instant::now();
        let err = operation_gate(&context).unwrap_err();
        assert_eq!(err, "an update or another restore is running");
        assert!(started.elapsed() >= Duration::from_millis(450));
        drop(held);

        // Hard-linked lock must fail immediately with non-lock error (never masked or retried).
        let locks_dir = context.data_dir().join("locks");
        let lock_file = locks_dir.join("update-restore.lock");
        let _ = fs::remove_file(&lock_file);
        let victim = context.data_dir().join("victim.dat");
        fs::write(&victim, b"victim").unwrap();
        fs::hard_link(&victim, &lock_file).unwrap();
        let started = Instant::now();
        let err = operation_gate(&context).unwrap_err();
        assert_eq!(err, "runtime path is unavailable");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "hard-link refusal must not retry: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn full_restore_restores_evolution_db_and_clears_sidecars() {
        let f = Fixture::new();
        let ctx = f.context();
        let old_archive = f.backup();

        crate::evolution_ledger::record_entry(
            &ctx,
            crate::evolution_ledger::NewLedgerEntry {
                created_at_ms: Some(1_700_000_000_000),
                round: None,
                tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                target_kind: "persona".into(),
                target_id: "p1".into(),
                problem_tag: "tone".into(),
                status: crate::evolution_ledger::LedgerStatus::Accepted,
                edit_summary: "before-restore".into(),
                edit_fingerprint: "fp-before".into(),
                rationale: "r1".into(),
                predicted_outcome: "p1".into(),
                observed_outcome: "o1".into(),
                model_route: "route-a".into(),
                model_id: "model-a".into(),
                version_before: Some(1),
                version_after: Some(2),
                suggestion_id: Some("ps1".into()),
                gate_summary: None,
            },
        )
        .unwrap();
        let archive_with_evo = f.backup();

        crate::evolution_ledger::record_entry(
            &ctx,
            crate::evolution_ledger::NewLedgerEntry {
                created_at_ms: Some(1_700_000_001_000),
                round: None,
                tier: crate::evolution_ledger::LedgerTier::Tier1Persona,
                target_kind: "persona".into(),
                target_id: "p1".into(),
                problem_tag: "tone".into(),
                status: crate::evolution_ledger::LedgerStatus::Accepted,
                edit_summary: "after-backup".into(),
                edit_fingerprint: "fp-after".into(),
                rationale: "r2".into(),
                predicted_outcome: "p2".into(),
                observed_outcome: "o2".into(),
                model_route: "route-a".into(),
                model_id: "model-a".into(),
                version_before: Some(2),
                version_after: Some(3),
                suggestion_id: Some("ps2".into()),
                gate_summary: None,
            },
        )
        .unwrap();
        let plan = preview(&ctx, &archive_with_evo, false).unwrap();
        let mut control = FakeControl {
            on_after_snapshot: Some(Box::new(|ctx| {
                for suffix in ["-wal", "-shm", "-journal"] {
                    fs::write(
                        ctx.runtime_root().join(format!("data/evolution.db{suffix}")),
                        b"stale evolution sidecar",
                    )
                    .unwrap();
                }
                Ok(())
            })),
            ..Default::default()
        };
        execute_with(
            &ctx,
            &archive_with_evo,
            false,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut control,
        )
        .unwrap();

        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(
                !f.0.join(format!("data/evolution.db{suffix}")).exists(),
                "full restore must clear stale evolution.db{suffix} sidecar"
            );
        }
        let entries = crate::evolution_store::load_ledger_all(&ctx).unwrap().0;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].edit_summary, "before-restore");

        // Older archive created without evolution.db restores cleanly too.
        let old_plan = preview(&ctx, &old_archive, false).unwrap();
        execute_with(
            &ctx,
            &old_archive,
            false,
            old_plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();
        assert!(!f.0.join("data/evolution.db").exists());
    }

    #[test]
    fn prepared_open_rejects_oversized_config_json() {
        let f = Fixture::new();
        let ctx = f.context();
        let base_archive = f.backup();

        let mut source = zip::ZipArchive::new(fs::File::open(&base_archive).unwrap()).unwrap();
        let mut entries = Vec::new();
        for i in 0..source.len() {
            let mut entry = source.by_index(i).unwrap();
            let name = entry.name().unwrap().to_string();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            entries.push((name, data));
        }
        let mut big_cfg = br#"{"consoleToken":"fixture","backup":{},"rustGroups":["fixture"],"mcpRustBridge":true}"#.to_vec();
        big_cfg.resize(4 * 1024 * 1024 + 1, b' ');
        entries.iter_mut().find(|(n, _)| n == "config.json").unwrap().1 = big_cfg.clone();
        let (_, manifest_raw) = entries.iter_mut().find(|(n, _)| n == "manifest.json").unwrap();
        let mut manifest: serde_json::Value = serde_json::from_slice(manifest_raw).unwrap();
        manifest["files"]["config.json"] = json!({
            "size": big_cfg.len(),
            "sha256": format!("{:x}", sha2::Sha256::digest(&big_cfg)),
        });
        *manifest_raw = serde_json::to_vec(&manifest).unwrap();

        let oversized = f.0.join("oversized-config.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&oversized).unwrap());
        for (name, data) in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, &data).unwrap();
        }
        writer.finish().unwrap();

        let err = preview(&ctx, &oversized, false)
            .expect_err("oversized config.json in archive must be rejected");
        assert!(err.contains("size limit"), "unexpected error: {err}");
    }

    #[test]
    fn wave_c_empty_destination_v3_archive_preserves_projection_floors_without_prior_state() {
        let scenarios: Vec<(&str, Value, i64)> = vec![
            (
                "read-through-only",
                json!({ "agentToken": "tok-v3-rt", "lastReadThroughSeq": 9 }),
                9,
            ),
            (
                "unread-rows-only",
                json!({
                    "agentToken": "tok-v3-unr",
                    "unread": [{ "seq": 11, "sender": "Alice", "userId": "1001", "text": "hi", "time": 1000 }]
                }),
                11,
            ),
            (
                "recent-messages-only",
                json!({
                    "agentToken": "tok-v3-rec",
                    "recentMessages": [{ "seq": 13, "sender": "Bob", "userId": "1002", "text": "hey", "time": 1001 }]
                }),
                13,
            ),
        ];

        for (label, conv_doc, expected_floor) in scenarios {
            let key = "group:88";
            let src = Fixture::with_inbound(json!({"groups":[88]}));
            let src_ctx = src.context();
            fs::write(
                src.0.join("data/social-v2.json"),
                json!({ "conversations": { key: conv_doc } }).to_string(),
            )
            .unwrap();
            let seed = crate::turn_ledger::Recorder::begin(
                &src_ctx,
                key,
                "harness",
                "seed",
                "early",
                &[],
                None,
            )
            .unwrap();
            seed.end("completed", "done").unwrap();
            {
                let db = rusqlite::Connection::open(src.0.join("data/conversations.db")).unwrap();
                db.execute_batch(
                    "DROP TABLE verbatim_messages; DROP TABLE verbatim_receipts;
                     DROP TABLE verbatim_state; DROP TABLE verbatim_fts; PRAGMA user_version=3;",
                )
                .unwrap();
            }
            let archive = src.backup();

            // Completely empty destination: fresh Fixture without conversations.db or social-v2.json rows for `key`.
            let dst = Fixture::new();
            let dst_ctx = dst.context();
            let db_file = dst.0.join("data/conversations.db");
            if db_file.exists() {
                fs::remove_file(&db_file).unwrap();
            }
            fs::write(dst.0.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

            let plan = preview(&dst_ctx, &archive, false).unwrap();
            execute_with(
                &dst_ctx,
                &archive,
                false,
                plan["confirmation"].as_str().unwrap(),
                "fixture-admin",
                &mut FakeControl::default(),
            )
            .unwrap();

            let reopened = dst.context();
            let db = rusqlite::Connection::open(reopened.runtime_root().join("data/conversations.db"))
                .unwrap();
            let (high_water, uncaptured): (i64, i64) = db
                .query_row(
                    "SELECT high_water, uncaptured_through FROM verbatim_state WHERE conversation=?1",
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(high_water, expected_floor, "{label}: high_water mismatch");
            assert_eq!(uncaptured, expected_floor, "{label}: uncaptured_through mismatch");

            let cfg = json!({"consoleToken":"fixture","allow":{"groups":[88],"private":[]}});
            let seq = crate::social_state::record_reserved2_incoming(
                &reopened,
                &cfg,
                key,
                "post-v3",
                json!({"sender":"Carol","userId":"1003","text":"after","time":2000,"isSelf":false}),
            )
            .unwrap();
            assert_eq!(seq, expected_floor + 1, "{label}: next seq must follow restored floor");
        }
    }

    #[test]
    fn wave_e_forward_memory_only_restore_preserves_ambiguity_union() {
        let src = Fixture::new();
        let src_ctx = src.context();
        let fp_archive = vec![0x11u8; 32];
        crate::memory::legacy_impressions::merge_ambiguity_fingerprints(
            &src_ctx,
            std::slice::from_ref(&fp_archive),
        )
        .unwrap();
        let archive = src.backup();

        let dst = Fixture::new();
        let dst_ctx = dst.context();
        let fp_live = vec![0x22u8; 32];
        crate::memory::legacy_impressions::merge_ambiguity_fingerprints(
            &dst_ctx,
            std::slice::from_ref(&fp_live),
        )
        .unwrap();

        let plan = preview(&dst_ctx, &archive, true).unwrap();
        execute_with(
            &dst_ctx,
            &archive,
            true,
            plan["confirmation"].as_str().unwrap(),
            "fixture-admin",
            &mut FakeControl::default(),
        )
        .unwrap();

        let mut merged =
            crate::memory::legacy_impressions::read_ambiguity_fingerprints(&dst_ctx).unwrap();
        merged.sort();
        assert_eq!(merged, vec![fp_archive, fp_live]);
    }

    include!("restore_settings_tests.rs");
}
