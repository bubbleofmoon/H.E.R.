//! Runtime path and dependency selection for the bridge.
//!
//! An explicit runtime root confines console, live bridge, and MCP file access to a selected
//! runtime tree. The path resolver is request-scoped: callers pass `&RuntimeContext` through every
//! operation rather than keeping a mutable process global, which also makes two contexts safe to
//! use concurrently in one process.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use crate::guarded_file::{is_link, no_follow};

#[cfg(any(test, all(debug_assertions, feature = "parity-clock")))]
pub(crate) mod submission_trace;

const REQUIRED_DEPENDENCIES: [&str; 2] = ["model", "onebot"];
const OPTIONAL_DEPENDENCIES: [&str; 4] = ["dsh", "onebot_ws", "relay", "voice"];
#[cfg(test)]
thread_local! {
    pub(crate) static ON_SETTINGS_CONTENTION: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static ON_AUTHORITY_CONTENTION: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static AUTHORITY_WRITE_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> = std::cell::RefCell::new(None);
    #[cfg(windows)]
    pub(crate) static BEFORE_CANONICALIZE: std::cell::RefCell<Option<Box<dyn FnMut(&Path) -> std::io::Result<()>>>> =
        const { std::cell::RefCell::new(None) };
    static ROOT_RESOLUTION_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}
#[cfg(test)]
thread_local! {
    /// Values the configuration overlay applies on this thread, at a JSON pointer, as stored settings would be.
    static CONFIG_OVERLAY_TEST_VALUES: std::cell::RefCell<Vec<(String, Value)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A stable logical path area. `relative` passed to `resolve_path` must contain only normal
/// components; callers should use these areas instead of assembling runtime-root paths themselves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeArea {
    Config,
    Data,
    Resources,
    DshUser,
    /// DSH's working folder for supervisor-launched DSH (selected runtimes only, retained until #127).
    #[cfg(test)]
    DshWork,
    Memory,
    Logs,
}

/// Expected final-node behavior for a resolved path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathIntent {
    ReadFile,
    ReadOptionalFile,
    ReadDirectory,
    WriteFile,
    CreateDirectory,
}

/// Whether a confined one-shot write may already have replaced its destination.
enum PublicationFailure {
    Unpublished(&'static str),
    Uncertain(&'static str),
}

/// Why the configuration loader returned no configuration document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigReadError {
    /// `config.json` is missing, refused by the path checks, unreadable or not UTF-8 (the read's own message).
    Unavailable(&'static str),
    /// `config.json` is not JSON.
    Invalid,
}

/// A change stamp of the stored `config.json`: equal stamps mean the loader reads the same file, so a cache of a
/// value derived from the configuration is keyed on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfigStamp {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestOneShots(
    std::sync::Arc<
        std::sync::Mutex<
            Vec<(crate::harness::one_shot::Job, std::sync::Arc<dyn crate::harness::one_shot::OneShot>)>,
        >,
    >,
);

#[cfg(test)]
impl std::fmt::Debug for TestOneShots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestOneShots").finish()
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeContext {
    runtime_root: PathBuf,
    retry_file_reads: bool,
    config_file: PathBuf,
    data_dir: PathBuf,
    resources_dir: PathBuf,
    console_port: Option<u16>,
    dependencies: BTreeMap<String, String>,
    config: Option<Value>,
    pub(crate) browser_anchors: std::sync::Arc<crate::console_auth::BrowserAnchors>,
    pub(crate) console_authority: Option<crate::console_auth::ConsoleAuthority>,
    /// Only the shadow evaluator can construct this binding for its throwaway runtime.
    pub(crate) shadow: Option<std::sync::Arc<crate::eval::shadow::ShadowCapture>>,
    /// Only an offline persona evaluator can attach a disposable scenario.
    pub(crate) scenario: Option<std::sync::Weak<crate::faithfulness::ScenarioContext>>,
    #[cfg(test)]
    pub(crate) test_one_shots: TestOneShots,
    #[cfg(test)]
    pub(crate) checkpoint_trace:
        std::sync::Weak<crate::harness::store::extraction::CheckpointTrace>,
}

/// A transport authority lock for this specific runtime handle.
pub(crate) struct AuthorityGuard<'a> {
    _lock: fs::File,
    context: &'a RuntimeContext,
}

impl AuthorityGuard<'_> {
    pub(crate) fn write_social_once(
        &self,
        _social: &crate::conversation_state::Gate,
        contents: &[u8],
    ) -> Result<(), String> {
        self.context.write_data_once(crate::conversation_state::FILE, contents)
    }

    pub(crate) fn stage_mode_once<'a>(&'a self, contents: &'a [u8]) -> Result<StagedMode<'a>, String> {
        let (target, staged) = self.context.stage_data_once(MODE_FILE, contents)?;
        Ok(StagedMode {
            context: self.context,
            target,
            staged,
            contents,
        })
    }
}

const MODE_FILE: &str = "mode.json";

/// The borrow keeps transport authority held until the staged mode is consumed.
pub(crate) struct StagedMode<'a> {
    context: &'a RuntimeContext,
    target: PathBuf,
    staged: crate::guarded_file::Staged,
    contents: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModePublication {
    NotReplaced,
    Confirmed,
    ConfirmedAfterError,
    Unverified,
}

impl StagedMode<'_> {
    pub(crate) fn publish(self) -> ModePublication {
        use crate::guarded_file::{read_bounded_no_follow, sync_parent, CommitFailure};
        use self::ModePublication::{Confirmed, ConfirmedAfterError, NotReplaced, Unverified};

        let Self {
            context,
            target,
            staged,
            contents,
        } = self;
        let matches_contents = |path: &Path| {
            read_bounded_no_follow(path, contents.len() as u64, true)
                .is_ok_and(|bytes| bytes.as_deref() == Some(contents))
        };
        // The mode temp spans social publication. Check the staged bytes again
        // before the single rename, including the selected file's link policy.
        let mut check_target = || {
            context.validate_data_target_once(MODE_FILE, &target, PathIntent::WriteFile)
        };
        if check_target().is_err() || !matches_contents(staged.temp()) {
            return NotReplaced;
        }
        let outcome = staged.commit_with_status(&mut check_target);
        let installed = || {
            context
                .validate_data_target_once(MODE_FILE, &target, PathIntent::ReadFile)
                .is_ok()
                && matches_contents(&target)
        };
        match outcome {
            Err(CommitFailure::NotReplaced(_)) => NotReplaced,
            Ok(()) if installed() => Confirmed,
            // Only retry the durability barrier for this exact replacement.
            // A changed or unreadable file cannot authorize local settlement.
            Err(CommitFailure::Replaced(_))
                if installed() && sync_parent(&target).is_ok() && installed() =>
            {
                ConfirmedAfterError
            }
            _ => Unverified,
        }
    }
}

// Thread-local and compiled only for unit tests: each fixture controls its own append.
#[cfg(test)]
thread_local! {
    pub(crate) static APPEND_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str, &[u8]) -> Result<(), String>>>> = std::cell::RefCell::new(None);
    pub(crate) static APPEND_IO_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str) -> std::io::Result<()>>>> = std::cell::RefCell::new(None);
    pub(crate) static MODE_READ_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(std::time::Duration)>>> = std::cell::RefCell::new(None);
    pub(crate) static OPTIONAL_TEXT_READS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn append_io_test_hook(stage: &str) -> std::io::Result<()> {
    APPEND_IO_TEST_HOOK.with(|hook| match hook.borrow_mut().as_mut() {
        Some(hook) => hook(stage),
        None => Ok(()),
    })
}

#[cfg(test)]
pub(crate) fn append_test_hook(stage: &str, bytes: &[u8]) -> Result<(), String> {
    APPEND_TEST_HOOK.with(|hook| match hook.borrow_mut().as_mut() {
        Some(hook) => hook(stage, bytes),
        None => Ok(()),
    })
}

/// True when a non-empty file does not end in a newline, i.e. its last line was cut short.
/// Append-only JSONL writers start a new line first so a torn tail stays its own line.
pub(crate) fn ends_mid_line(file: &mut fs::File) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// Parse an append-only JSONL evidence file. A line whose parse fails only because the input ended early
/// (serde_json `Category::Eof`: a truncated prefix of a record, left by a crash mid-append; the next append
/// terminates it) is skipped with a warning naming `file` and the line. Any other malformed line is an error:
/// the file is evidence. A last line without a newline that parses is a whole record and is kept.
pub(crate) fn parse_evidence_jsonl(text: &str, file: &str, damaged: &str) -> Result<Vec<serde_json::Value>, String> {
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(record) => records.push(record),
            Err(error) if error.classify() == serde_json::error::Category::Eof => {
                eprintln!("[ledger] warning: {file} line {}: truncated record skipped ({} bytes)", index + 1, line.len());
            }
            Err(error) => return Err(format!("{damaged}：{error}")),
        }
    }
    Ok(records)
}

impl RuntimeContext {
    /// A deadline-bound operation owns retries across its entire call chain. Preserve all
    /// containment and authority checks, but never start a per-file sharing-conflict wait.
    pub(crate) fn without_read_retries(&self) -> Self {
        let mut scoped = self.clone();
        scoped.retry_file_reads = false;
        scoped
    }

    pub(crate) fn retries_file_reads(&self) -> bool {
        self.retry_file_reads
    }

    /// A disposable evaluation must never fall through to the process cache,
    /// even if a retained context outlives the evaluator. Each cache is a leaf
    /// lock. Perform only in-memory updates inside it, then log or notify.
    pub(crate) fn with_cache<T: Default, R>(
        &self,
        process: &std::sync::OnceLock<std::sync::Mutex<T>>,
        local: impl FnOnce(&crate::faithfulness::ScenarioCaches) -> &std::sync::Mutex<T>,
        update: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let owner;
        let cache = match &self.scenario {
            Some(weak) => {
                owner = weak.upgrade()?;
                local(&owner.caches)
            }
            None => process.get_or_init(Default::default),
        };
        let mut data = cache.lock().unwrap_or_else(|error| error.into_inner());
        Some(update(&mut data))
    }

    /// Resolve the CLI/environment runtime selection; fails closed if no runtime root is selected.
    pub fn from_process_args(args: &[String]) -> Result<Self, &'static str> {
        let environment_root = std::env::var_os("HER_RUNTIME_ROOT").map(PathBuf::from);
        Self::from_process_args_with_environment(args, environment_root)
    }

    fn from_process_args_with_environment(
        args: &[String],
        environment_root: Option<PathBuf>,
    ) -> Result<Self, &'static str> {
        if environment_root.is_none() && !args.iter().any(|arg| arg == "--runtime-root") {
            return Err("runtime root is required: pass --runtime-root <absolute path> or set HER_RUNTIME_ROOT");
        }
        let (root, port) = Self::parse_isolated_startup_args(args, environment_root)?;
        let context = if args.iter().any(|arg| arg == "--console-serve") {
            Self::for_console_recovery(&root)?
        } else {
            Self::isolated(&root)?
        };
        if args.iter().skip(1).any(|arg| arg == "--live")
            && context.dependency_url("onebot_ws").is_none()
        {
            return Err("isolated live runtime requires a selected OneBot WebSocket endpoint");
        }
        Ok(context.with_console_port(port))
    }

    // Keep this as the single isolated dispatch gate. Live cannot fall through into legacy
    // startup unless selected-root inputs and its explicit group set are valid.
    fn parse_isolated_startup_args(args: &[String], mut root: Option<PathBuf>) -> Result<(PathBuf, u16), &'static str> {
        let mut startup_mode = None;
        let mut port = None;
        let mut live_groups: Option<&str> = None;
        let mut no_reconnect = false;
        let mut index = 1;
        while index < args.len() {
            match args[index].as_str() {
                "--runtime-root" => {
                    if root.is_some() { return Err("runtime root was selected more than once"); }
                    root = Some(PathBuf::from(args
                        .get(index + 1)
                        .filter(|value| !value.starts_with("--") && !value.trim().is_empty())
                        .ok_or("runtime root value is missing")?));
                    index += 1;
                }
                "--console-serve" | "--mcp-serve" | "--mcp-web-search-serve" | "--mcp-host-serve" | "--live"
                    if startup_mode.is_none() =>
                {
                    startup_mode = Some(args[index].as_str());
                }
                "--console-serve" | "--mcp-serve" | "--mcp-web-search-serve" | "--mcp-host-serve" | "--live" => {
                    return Err("isolated startup mode was selected more than once");
                }
                "--console-port" if port.is_none() => {
                    let value = args
                        .get(index + 1)
                        .filter(|value| !value.starts_with("--"))
                        .ok_or("isolated runtime requires an explicit non-zero console port")?;
                    let parsed = value
                        .parse::<u16>()
                        .ok()
                        .filter(|value| *value != 0)
                        .ok_or("isolated runtime requires an explicit non-zero console port")?;
                    port = Some(parsed);
                    index += 1;
                }
                "--console-port" => return Err("console port was selected more than once"),
                "--live-groups" if live_groups.is_none() => {
                    live_groups = Some(
                        args.get(index + 1)
                            .filter(|value| !value.starts_with("--"))
                            .map(String::as_str)
                            .ok_or("isolated live runtime requires a non-empty canonical --live-groups list")?,
                    );
                    index += 1;
                }
                "--live-groups" => return Err("live groups were selected more than once"),
                "--no-reconnect" if !no_reconnect => no_reconnect = true,
                "--no-reconnect" => return Err("--no-reconnect was selected more than once"),
                _ => return Err("isolated runtime arguments are not supported by this startup mode"),
            }
            index += 1;
        }

        match startup_mode {
            Some("--live") => {
                let value = live_groups.ok_or(
                    "isolated live runtime requires a non-empty canonical --live-groups list",
                )?;
                validate_canonical_live_groups(value)?;
            }
            Some("--console-serve" | "--mcp-serve" | "--mcp-web-search-serve" | "--mcp-host-serve") if live_groups.is_none() && !no_reconnect => {}
            Some("--console-serve" | "--mcp-serve" | "--mcp-web-search-serve" | "--mcp-host-serve") => {
                return Err("--live-groups and --no-reconnect are only valid with --live");
            }
            Some(_) => unreachable!("startup modes are restricted above"),
            None => return Err("runtime root requires exactly one console, MCP, or live startup mode"),
        }
        Ok((root.ok_or("runtime root value is missing")?,
            port.ok_or("isolated runtime requires an explicit non-zero console port")?))
    }

    fn isolated_with_recovery(root: &Path, allow_pending_restore: bool) -> Result<Self, &'static str> {
        if !root.is_absolute() {
            return Err("runtime root is unavailable: --runtime-root must be an absolute path");
        }
        crate::install_root::check_runtime(root, false)
            .map_err(|_| "development runtime root is under the production install root")?;
        let root_metadata =
            fs::symlink_metadata(root).map_err(|_| "runtime root is unavailable")?;
        if is_link(&root_metadata) || !root_metadata.is_dir() {
            return Err("runtime root is unavailable");
        }
        #[cfg(test)]
        ROOT_RESOLUTION_TEST_HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() { hook(); }
        });
        let root = fs::canonicalize(root).map_err(|_| "runtime root is unavailable")?;
        // Recheck the resolved identity before config/data lookup. An ancestor may have been
        // redirected since the parsed-path check (accident boundary, not attacker isolation).
        crate::install_root::check_runtime(&root, false)
            .map_err(|_| "development runtime root is under the production install root")?;
        if !root.is_dir() {
            return Err("runtime root is unavailable");
        }

        let pending = allow_pending_restore && !matches!(
            resolve_contained_path(&root, "data", crate::restore::RECOVERY_INTENT, PathIntent::ReadOptionalFile)
                .and_then(|path| {
                    crate::guarded_fs::open_protected_file(&path)
                        .map_err(|_| "runtime path is unavailable".to_string())
                }),
            Ok(None)
        );
        let config_file = if pending {
            contained_path(&root, "config", true)?.join("config.json")
        } else {
            contained_path(&root, "config/config.json", false)?
        };
        let data_dir = contained_path(&root, "data", true)?;
        let resources_dir = contained_path(&root, "resources", true)?;
        let dependencies_file = contained_path(&root, "dependencies.json", false)?;
        let dependency_text = fs::read_to_string(&dependencies_file)
            .map_err(|_| "runtime dependencies are unavailable")?;
        let dependency_value: Value =
            serde_json::from_str(dependency_text.trim_start_matches('\u{feff}'))
                .map_err(|_| "runtime dependencies are invalid")?;
        let dependency_object = dependency_value
            .as_object()
            .filter(|object| {
                (REQUIRED_DEPENDENCIES.len()
                    ..=REQUIRED_DEPENDENCIES.len() + OPTIONAL_DEPENDENCIES.len())
                    .contains(&object.len())
                    && REQUIRED_DEPENDENCIES
                        .iter()
                        .all(|name| object.contains_key(*name))
                    && object.keys().all(|name| {
                        REQUIRED_DEPENDENCIES.contains(&name.as_str())
                            || OPTIONAL_DEPENDENCIES.contains(&name.as_str())
                    })
            })
            .ok_or("runtime dependencies are invalid")?;
        let mut dependencies = BTreeMap::new();
        for name in REQUIRED_DEPENDENCIES {
            let raw = dependency_object.get(name).and_then(Value::as_str);
            let url = if name == "model" {
                raw.filter(|url| is_model_endpoint(url))
                    .ok_or("runtime model dependency must be a loopback HTTP or HTTPS endpoint")?
            } else {
                raw.filter(|url| is_loopback_http_endpoint(url))
                    .ok_or("runtime dependencies must use local test endpoints")?
            };
            dependencies.insert(name.to_string(), url.to_string());
        }
        // Tolerate an optional legacy "dsh" key in dependencies.json without validating or storing it.
        if let Some(value) = dependency_object.get("relay") {
            let endpoint = value.as_str().filter(|url| is_loopback_http_endpoint(url))
                .ok_or("runtime relay dependency must use a local endpoint")?;
            dependencies.insert("relay".to_string(), endpoint.to_string());
        }
        if let Some(value) = dependency_object.get("voice") {
            let endpoint = value.as_str().filter(|url| is_loopback_http_endpoint(url))
                .ok_or("runtime voice dependency must use a local endpoint")?;
            dependencies.insert("voice".to_string(), endpoint.to_string());
        }
        if let Some(value) = dependency_object.get("onebot_ws") {
            let url = value
                .as_str()
                .filter(|url| is_loopback_websocket_endpoint(url))
                .ok_or("runtime WebSocket dependency must use a local test endpoint")?;
            dependencies.insert("onebot_ws".to_string(), url.to_string());
        }

        let mut context = Self {
            runtime_root: root.clone(),
            retry_file_reads: true,
            config_file,
            data_dir,
            resources_dir,
            console_port: None,
            dependencies,
            config: None,
            browser_anchors: Default::default(),
            console_authority: None,
            shadow: None,
            scenario: None,
            #[cfg(test)]
            test_one_shots: Default::default(),
            #[cfg(test)]
            checkpoint_trace: Default::default(),
        };
        context.config = if pending {
            None
        } else {
            let config_text =
                fs::read_to_string(&context.config_file).map_err(|_| "runtime config is unavailable")?;
            let raw_config: Value = serde_json::from_str(config_text.trim_start_matches('\u{feff}'))
                .map_err(|_| "runtime config is invalid")?;
            // A legacy archive may contain an obsolete backup time shadowed by a valid setting.
            // Validate that effective value without rewriting the stored bootstrap document.
            let (config, _) = crate::config::canonical_config(&raw_config)
                .or_else(|_| crate::config::canonical_config(&context.overlay_config_checked(raw_config)?))
                .map_err(|_| "runtime config is invalid")?;
            crate::backup::Settings::from_config(&root, &config)
                .map_err(|_| "backup destination is invalid or inside install-root releases, deps or runtime")?;
            // An empty `consoleToken` means a generated token kept in `data/console-token` (JS
            // `loadOrCreateConsoleToken`); with neither the console would have no credential.
            let configured = config
                .get("consoleToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .is_some();
            let from_file = || {
                contained_path(&root, "data/console-token", false)
                    .ok()
                    .and_then(|path| fs::read_to_string(path).ok())
                    .is_some_and(|token| !token.trim().is_empty())
            };
            if !config.is_object() || !(configured || from_file()) {
                return Err("runtime config is invalid");
            }

            let state_file = contained_path(&root, &format!("data/{}", crate::conversation_state::FILE), false)?;
            crate::conversation_state::validate_startup_document(&state_file)?;

            Some(config)
        };

        Ok(context)
    }

    fn isolated(root: &Path) -> Result<Self, &'static str> {
        Self::isolated_with_recovery(root, false)
    }

    pub(crate) fn from_root(root: &Path) -> Result<Self, &'static str> {
        Self::isolated(root)
    }

    pub(crate) fn for_console_recovery(root: &Path) -> Result<Self, &'static str> {
        Self::isolated_with_recovery(root, true)
    }

    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn resources_dir(&self) -> &Path {
        &self.resources_dir
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub fn with_console_port(mut self, port: u16) -> Self {
        self.console_port = Some(port);
        self
    }

    pub fn console_port(&self) -> Option<u16> {
        self.console_port
    }

    /// Re-reads the selected runtime's configuration and dependency endpoints from its root while preserving
    /// request-scoped test overrides on this context.
    pub(crate) fn refreshed(&self) -> Result<Self, &'static str> {
        let mut next = Self::from_root(self.runtime_root())?;
        next.console_port = self.console_port;
        next.shadow = self.shadow.clone();
        next.scenario = self.scenario.clone();
        #[cfg(test)]
        {
            next.test_one_shots = self.test_one_shots.clone();
            next.checkpoint_trace = self.checkpoint_trace.clone();
        }
        Ok(next)
    }

    #[cfg(test)]
    pub(crate) fn set_test_one_shot(
        &self,
        job: crate::harness::one_shot::Job,
        model: std::sync::Arc<dyn crate::harness::one_shot::OneShot>,
    ) {
        let mut models = self.test_one_shots.0.lock().unwrap_or_else(|p| p.into_inner());
        models.retain(|(existing, _)| *existing != job);
        models.push((job, model));
    }

    #[cfg(test)]
    pub(crate) fn test_one_shot(
        &self,
        job: crate::harness::one_shot::Job,
    ) -> Option<std::sync::Arc<dyn crate::harness::one_shot::OneShot>> {
        self.test_one_shots
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(existing, _)| *existing == job)
            .map(|(_, model)| model.clone())
    }

    /// Resolve an internal relative path under the selected runtime area. Existing symlinks,
    /// junctions/reparse points, non-directory parents, and paths outside the pinned root fail
    /// closed. `WriteFile` creates missing parent directories one component at a time and allows
    /// a missing leaf; it never creates or follows a leaf link.
    pub fn resolve_path(
        &self,
        area: RuntimeArea,
        relative: &str,
        intent: PathIntent,
    ) -> Result<PathBuf, &'static str> {
        self.resolve_path_checked(area, relative, intent).map_err(|_| "runtime path is unavailable")
    }

    pub(crate) fn resolve_path_detailed(&self, area: RuntimeArea, relative: &str, intent: PathIntent) -> Result<PathBuf, String> {
        self.resolve_path_checked(area, relative, intent).map_err(PathResolutionError::diagnostic)
    }

    pub(crate) fn resolve_path_checked(
        &self,
        area: RuntimeArea,
        relative: &str,
        intent: PathIntent,
    ) -> Result<PathBuf, PathResolutionError> {
        let base = match area {
            RuntimeArea::Config => "config",
            RuntimeArea::Data | RuntimeArea::Memory | RuntimeArea::Logs => "data",
            RuntimeArea::Resources => "resources",
            RuntimeArea::DshUser => "user/dsh",
            #[cfg(test)]
            RuntimeArea::DshWork => "dsh/work",
        };
        resolve_contained_path_inner(&self.runtime_root, base, relative, intent)
    }

    fn resolve_read_path_once(
        &self,
        area: RuntimeArea,
        relative: &str,
        intent: PathIntent,
    ) -> Result<PathBuf, ReadAttemptError> {
        let map_err = |error: String| {
            if transient_read_resolve(cfg!(windows), &error) {
                ReadAttemptError::Retry
            } else {
                ReadAttemptError::Fatal("runtime path is unavailable")
            }
        };
        let path = self.resolve_path_detailed(area, relative, intent).map_err(map_err)?;
        // Re-resolve immediately before opening to catch a replaced parent/leaf between a prior
        // authorization check and this read. The std filesystem API cannot pin every ancestor
        // handle across Windows junction replacement, so callers still need a trusted runtime root.
        let checked = self.resolve_path_detailed(area, relative, intent).map_err(map_err)?;
        if checked != path {
            return Err(ReadAttemptError::Fatal("runtime path is unavailable"));
        }
        Ok(path)
    }

    fn read_bytes_once(
        &self,
        area: RuntimeArea,
        relative: &str,
        optional: bool,
    ) -> Result<Option<Vec<u8>>, ReadAttemptError> {
        let intent = if optional { PathIntent::ReadOptionalFile } else { PathIntent::ReadFile };
        let path = self.resolve_read_path_once(area, relative, intent)?;
        if optional {
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) if transient_read_io(cfg!(windows), &error) => {
                    return Err(ReadAttemptError::Retry);
                }
                Err(_) => return Err(ReadAttemptError::Fatal("runtime path is unavailable")),
                Ok(metadata) if !is_link(&metadata) && metadata.is_file() => {}
                Ok(_) => return Err(ReadAttemptError::Fatal("runtime path is unavailable")),
            }
        }
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) if transient_read_io(cfg!(windows), &error) => Err(ReadAttemptError::Retry),
            Err(_) => Err(ReadAttemptError::Fatal("runtime path is unavailable")),
        }
    }

    fn read_bytes_retrying(
        &self,
        area: RuntimeArea,
        relative: &str,
        optional: bool,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        self.read_bytes_retrying_for(
            area,
            relative,
            optional,
            READ_CONFLICT_WAIT,
            std::time::Duration::from_millis(5),
        )
    }

    fn read_bytes_retrying_for(
        &self,
        area: RuntimeArea,
        relative: &str,
        optional: bool,
        wait: std::time::Duration,
        step: std::time::Duration,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        let deadline = std::time::Instant::now() + wait;
        loop {
            match self.read_bytes_once(area, relative, optional) {
                Ok(bytes) => return Ok(bytes),
                Err(ReadAttemptError::Retry)
                    if self.retry_file_reads && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(step);
                }
                Err(ReadAttemptError::Retry) => return Err("runtime path is unavailable"),
                Err(ReadAttemptError::Fatal(error)) => return Err(error),
            }
        }
    }

    pub fn read_file(&self, area: RuntimeArea, relative: &str) -> Result<Vec<u8>, &'static str> {
        self.read_bytes_retrying(area, relative, false)?
            .ok_or("runtime path is unavailable")
    }

    pub fn read_text(&self, area: RuntimeArea, relative: &str) -> Result<String, &'static str> {
        String::from_utf8(self.read_file(area, relative)?).map_err(|_| "runtime file is invalid")
    }

    /// Read an optional selected-root text file. A missing leaf or parent is `Ok(None)`; an
    /// invalid parent, reparse point, non-file leaf, or failed read stays an error. This never
    /// creates directories or consults an ambient location.
    pub fn read_optional_text(
        &self,
        area: RuntimeArea,
        relative: &str,
    ) -> Result<Option<String>, &'static str> {
        self.read_optional_text_for_wait(
            area,
            relative,
            READ_CONFLICT_WAIT,
            std::time::Duration::from_millis(5),
        )
    }

    /// `read_optional_text` with an explicit Windows transient sharing/lock conflict retry budget.
    pub(crate) fn read_optional_text_for_wait(
        &self,
        area: RuntimeArea,
        relative: &str,
        wait: std::time::Duration,
        step: std::time::Duration,
    ) -> Result<Option<String>, &'static str> {
        #[cfg(test)]
        OPTIONAL_TEXT_READS.with(|trace| {
            if let Some(reads) = trace.borrow_mut().as_mut() {
                reads.push(relative.to_owned());
            }
        });
        let result = self
            .read_bytes_retrying_for(area, relative, true, wait, step)?
            .map(|bytes| String::from_utf8(bytes).map_err(|_| "runtime file is invalid"))
            .transpose();
        #[cfg(test)]
        if relative == "mode.json" {
            MODE_READ_TEST_HOOK.with(|hook| {
                if let Some(cb) = hook.borrow_mut().as_mut() {
                    cb(wait);
                }
            });
        }
        result
    }

    /// Read an optional selected-root text file once without sleeping.
    pub(crate) fn read_optional_text_no_wait(
        &self,
        area: RuntimeArea,
        relative: &str,
    ) -> Result<Option<String>, OptionalTextNoWaitError> {
        #[cfg(test)]
        OPTIONAL_TEXT_READS.with(|trace| {
            if let Some(reads) = trace.borrow_mut().as_mut() {
                reads.push(relative.to_owned());
            }
        });
        match self.read_bytes_once(area, relative, true) {
            Ok(Some(bytes)) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| OptionalTextNoWaitError::Fatal("runtime file is invalid")),
            Ok(None) => Ok(None),
            Err(ReadAttemptError::Retry) => {
                Err(OptionalTextNoWaitError::Retry("runtime path is unavailable"))
            }
            Err(ReadAttemptError::Fatal(error)) => Err(OptionalTextNoWaitError::Fatal(error)),
        }
    }

    /// `read_optional_text` for callers that may wait up to `APPEND_CONFLICT_WAIT` for a leaf
    /// ledger I/O lock: on Windows a file another process appends under its exclusive whole-file
    /// OS lock (such as `send-outbox.jsonl`) is mandatory-locked for each write, and a concurrent
    /// read fails with a sharing/lock violation (32/33), which is retried for
    /// `APPEND_CONFLICT_WAIT` per call. Every attempt re-resolves and re-checks the path, as the
    /// append path does. A failed read names the OS error (`class=read/file kind=… os=…`), never a
    /// path. `send_chain()` / `BatchClaim` callers may wait here, while store-style gates
    /// (`social-v2.lock`, `settings-store.lock`, `closed-agent.lock`, `conversations.db`
    /// `BEGIN IMMEDIATE`) and scheduler/cancellation paths must never be held across it and must
    /// keep using one-shot `read_optional_text`.
    pub(crate) fn read_optional_text_waiting(
        &self,
        area: RuntimeArea,
        relative: &str,
    ) -> Result<Option<String>, String> {
        let path = self
            .resolve_path(area, relative, PathIntent::ReadOptionalFile)
            .map_err(str::to_string)?;
        let unavailable = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "runtime path is unavailable");
        let deadline = std::time::Instant::now() + APPEND_CONFLICT_WAIT;
        let bytes = wait_io(deadline, || {
            if self.resolve_path(area, relative, PathIntent::ReadOptionalFile).ok().as_ref() != Some(&path) {
                return Err(unavailable());
            }
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Ok(metadata) if !is_link(&metadata) && metadata.is_file() => fs::read(&path).map(Some),
                Err(error) => Err(error),
                _ => Err(unavailable()),
            }
        })
        .map_err(|error| format!("runtime path is unavailable ({})", runtime_io_error("read/file", &error)))?;
        bytes
            .map(|bytes| String::from_utf8(bytes).map_err(|_| "runtime file is invalid".to_string()))
            .transpose()
    }

    /// The length of an optional selected-root file (`Ok(0)` when absent), with the guards of
    /// `read_optional_text`.
    pub fn optional_file_len(&self, area: RuntimeArea, relative: &str) -> Result<u64, &'static str> {
        let path = self.resolve_path(area, relative, PathIntent::ReadOptionalFile)?;
        if self.resolve_path(area, relative, PathIntent::ReadOptionalFile)? != path {
            return Err("runtime path is unavailable");
        }
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Ok(metadata) if !is_link(&metadata) && metadata.is_file() => Ok(metadata.len()),
            _ => Err("runtime path is unavailable"),
        }
    }

    /// Append a complete caller-provided record to a selected-root file without truncating it.
    /// The caller owns record framing (for example, adding a trailing newline). A whole-file OS
    /// lock serializes cooperating appenders across threads and processes for the full record
    /// write. Isolated paths are resolved before and after opening so a pre-existing leaf or
    /// ancestor reparse point is rejected. `append` and `create` are one open operation. This uses
    /// `std::fs::File::lock` (stable since Rust 1.89):
    /// <https://doc.rust-lang.org/std/fs/struct.File.html#method.lock>
    pub fn append_bytes(
        &self,
        area: RuntimeArea,
        relative: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.append_bytes_inner(area, relative, bytes, false, None)
    }

    /// Append and flush a record before returning, while retaining the append lock.
    pub fn append_bytes_durable(
        &self,
        area: RuntimeArea,
        relative: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.append_bytes_inner(area, relative, bytes, true, None)
    }

    fn append_bytes_inner(
        &self,
        area: RuntimeArea,
        relative: &str,
        bytes: &[u8],
        durable: bool,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), String> {
        let target = self
            .resolve_path(area, relative, PathIntent::WriteFile)
            .map_err(str::to_string)?;
        if self
            .resolve_path(area, relative, PathIntent::WriteFile)
            .map_err(str::to_string)?
            != target
        {
            return Err("runtime path is unavailable".to_string());
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).append(true).create(true);
        no_follow(&mut options);
        let mut file = append_io(deadline, || {
            #[cfg(test)]
            append_io_test_hook("open")?;
            // Revalidate containment for each open, including after a sharing conflict.
            if self.resolve_path(area, relative, PathIntent::WriteFile).ok().as_ref() != Some(&target) {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "runtime path is unavailable"));
            }
            options.open(&target)
        }).map_err(|error| format!("cannot append runtime file: {}", runtime_io_error("append/open", &error)))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("cannot verify runtime file: {}", runtime_io_error("append/metadata", &error)))?;
        if !metadata.is_file()
            || is_link(&metadata)
            || self
                .resolve_path(area, relative, PathIntent::WriteFile)
                .map_err(str::to_string)?
                != target
        {
            return Err("runtime path is unavailable".to_string());
        }
        lock_append_file(&file, deadline)
            .map_err(|error| format!("cannot lock runtime append file: {}", runtime_io_error("append/lock", &error)))?;
        #[cfg(test)]
        if durable && relative == crate::send_outbox::ISOLATED_OUTBOX_FILE {
            append_test_hook("locked", bytes)?;
        }
        // A crash can leave a partial last line; the next record must not be glued onto it.
        let broken = append_io(deadline, || ends_mid_line(&mut file))
            .map_err(|error| format!("cannot inspect runtime append file: {}", runtime_io_error("append/tail", &error)))?;
        let write = if broken {
            let mut framed = Vec::with_capacity(bytes.len() + 1);
            framed.push(b'\n');
            framed.extend_from_slice(bytes);
            write_append_all(&mut file, &framed, deadline)
        } else {
            write_append_all(&mut file, bytes, deadline)
        };
        write.map_err(|error| format!("cannot append runtime file: {}", runtime_io_error("append/write", &error)))?;
        if durable {
            #[cfg(test)]
            if relative == crate::send_outbox::ISOLATED_OUTBOX_FILE {
                append_test_hook("sync", bytes)?;
            }
            append_io(deadline, || file.sync_all())
                .map_err(|error| format!("cannot sync runtime append file: {}", runtime_io_error("append/sync", &error)))?;
        }
        Ok(())
    }

    /// Create a selected-root file exclusively. Existing files, links, or directories fail in the
    /// atomic `create_new` open; callers can use this for lock acquisition without an
    /// exists-then-create race. Parent directories are created through the contained resolver.
    pub fn create_new_file(
        &self,
        area: RuntimeArea,
        relative: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        let target = self
            .resolve_path(area, relative, PathIntent::WriteFile)
            .map_err(str::to_string)?;
        if self
            .resolve_path(area, relative, PathIntent::WriteFile)
            .map_err(str::to_string)?
            != target
        {
            return Err("runtime path is unavailable".to_string());
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        no_follow(&mut options);
        let mut file = options
            .open(&target)
            .map_err(|error| format!("cannot exclusively create runtime file: {error}"))?;
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                drop(file);
                let cleanup = self.remove_file(area, relative).err();
                return Err(format!(
                    "cannot verify runtime file: {error}{}",
                    cleanup
                        .map(|message| format!("; cleanup failed: {message}"))
                        .unwrap_or_default()
                ));
            }
        };
        let path_matches = self
            .resolve_path(area, relative, PathIntent::ReadFile)
            .map(|checked| checked == target)
            .unwrap_or(false);
        if !metadata.is_file()
            || is_link(&metadata)
            || !path_matches
        {
            drop(file);
            let _ = self.remove_file(area, relative);
            return Err("runtime path is unavailable".to_string());
        }
        if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let cleanup = self.remove_file(area, relative).err();
            return Err(format!(
                "cannot initialize runtime file: {error}{}",
                cleanup
                    .map(|message| format!("; cleanup failed: {message}"))
                    .unwrap_or_default()
            ));
        }
        Ok(())
    }

    /// Open a persistent selected-root gate/marker file and take a nonblocking OS lock.
    ///
    /// Callers must keep the returned handle alive for the ownership period and must not unlink
    /// or atomically replace this file. The OS releases the lock when its handle/process closes,
    /// so a crashed owner can be recovered by opening the same persistent file; marker validation
    /// and updates must happen only while holding the returned handle. This uses
    /// `std::fs::File::try_lock` (stable since Rust 1.89):
    /// <https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock>
    pub fn open_locked_file(&self, area: RuntimeArea, relative: &str) -> Result<fs::File, String> {
        self.open_file_lock(area, relative, false)
    }

    /// Shared ownership uses the same selected-root path and handle validation as exclusive gates.
    pub fn open_shared_locked_file(
        &self,
        area: RuntimeArea,
        relative: &str,
    ) -> Result<fs::File, String> {
        self.open_file_lock(area, relative, true)
    }

    fn open_file_lock(
        &self,
        area: RuntimeArea,
        relative: &str,
        shared: bool,
    ) -> Result<fs::File, String> {
        let target = self.resolve_path_detailed(area, relative, PathIntent::WriteFile)?;
        if self.resolve_path_detailed(area, relative, PathIntent::WriteFile)? != target {
            return Err("runtime path is unavailable".to_string());
        }
        let file = crate::guarded_file::open_gate(&target, crate::guarded_file::Gate::Create)
            .map_err(|error| match error {
                crate::guarded_file::GateError::Open(error) => runtime_io_error("lock/open", &error),
                _ => "runtime path is unavailable".to_string(),
            })?;
        let metadata = file
            .metadata()
            .map_err(|error| runtime_io_error("lock/metadata", &error))?;
        let path_matches = self
            .resolve_path_detailed(area, relative, PathIntent::ReadFile)
            .map(|checked| checked == target)
            .unwrap_or(false);
        if !metadata.is_file() || is_link(&metadata) || !path_matches {
            return Err("runtime path is unavailable".to_string());
        }
        match if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        } {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                #[cfg(test)]
                if relative == "locks/settings-store.lock" {
                    if let Some(release) = ON_SETTINGS_CONTENTION.take() {
                        release();
                    }
                }
                #[cfg(test)]
                if relative == "locks/authority.lock" {
                    if let Some(release) = ON_AUTHORITY_CONTENTION.take() {
                        release();
                    }
                }
                return Err("runtime file is already locked".to_string());
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(runtime_io_error("lock/acquire", &error));
            }
        }
        let still_selected = self
            .resolve_path_detailed(area, relative, PathIntent::ReadFile)
            .map(|checked| checked == target)
            .unwrap_or(false);
        let locked_metadata = file
            .metadata()
            .map_err(|error| runtime_io_error("lock/metadata", &error))?;
        if !still_selected
            || is_link(&locked_metadata)
            || !locked_metadata.is_file()
            || crate::guarded_file::file_link_count(&file).ok() != Some(1)
        {
            return Err("runtime path is unavailable".to_string());
        }
        Ok(file)
    }


    pub(crate) fn try_authority_gate(&self) -> Result<AuthorityGuard<'_>, String> {
        let file = self.open_locked_file(RuntimeArea::Data, "locks/authority.lock")?;
        Ok(AuthorityGuard {
            _lock: file,
            context: self,
        })
    }

    /// Coordinate authority publication with selected sticker request transmission.
    pub(crate) fn authority_gate(&self) -> Result<AuthorityGuard<'_>, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match self.try_authority_gate() {
                Err(error) if error == "runtime file is already locked" && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                outcome => return outcome,
            }
        }
    }

    /// Same-directory temp file plus atomic replace. A process-wide sequence only names temporary
    /// files; the runtime selection itself remains an explicit argument on every call.
    pub fn write_atomic(
        &self,
        area: RuntimeArea,
        relative: &str,
        contents: &[u8],
    ) -> Result<(), String> {
        self.write_atomic_from(area, relative, &mut &contents[..], None)
    }

    /// Stream a payload through the confined replacement boundary. Full restore already holds authority.
    pub(crate) fn write_atomic_from(
        &self,
        area: RuntimeArea,
        relative: &str,
        input: &mut dyn std::io::Read,
        authority: Option<&AuthorityGuard<'_>>,
    ) -> Result<(), String> {
        if authority.is_some_and(|guard| !std::ptr::eq(guard.context, self)) {
            return Err("transport authority is held for a different runtime".to_string());
        }
        let (target, staged) = self.stage_atomic_from(area, relative, input)
            .map_err(|failure| failure.to_string())?;
        // Social writers already own social-v2.lock. Transport authority comes after it.
        let authority_file = matches!((area, relative),
            (RuntimeArea::Config, "config.json") |
            (RuntimeArea::Data, crate::conversation_state::FILE | "mode.json" | "current-role.json"));
        let _authority = if authority_file && authority.is_none() {
            #[cfg(test)]
            AUTHORITY_WRITE_TEST_HOOK.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() { hook(); }
            });
            Some(self.authority_gate()?)
        } else { None };
        staged.commit(&mut || self.revalidate_atomic_target(area, relative, &target))
            .map_err(|failure| failure.to_string())?;
        self.resolve_path_detailed_retrying(area, relative, PathIntent::ReadFile)?;
        Ok(())
    }

    fn validate_atomic_temp(
        staged: &crate::guarded_file::Staged,
    ) -> Result<(), crate::guarded_file::Failure> {
        use crate::guarded_file::Failure;
        let temp = fs::symlink_metadata(staged.temp()).map_err(|error| Failure::Io {
            class: "temp/metadata",
            error,
        })?;
        if is_link(&temp) || !temp.is_file() {
            return Err(Failure::Refused("runtime path is unavailable".to_string()));
        }
        Ok(())
    }

    /// Persona writers hold social authority. Keep the ordinary plain-file
    /// checks, with one attempt at each resolution and replacement.
    pub(crate) fn write_personas_once(&self, contents: &[u8]) -> Result<(), String> {
        self.write_data_once(crate::persona::FILE, contents)
    }

    /// A reminder writer owns the schedule lock and cannot wait on sharing conflicts.
    pub(crate) fn write_schedule_once(&self, contents: &[u8]) -> Result<(), String> {
        self.write_data_once(crate::schedule::STORE_FILE, contents)
    }

    /// Legacy cleanup already holds restore then social. Contention must defer the
    /// whole cleanup so neither gate spans a wait for transport authority.
    pub(crate) fn write_social_once(
        &self,
        social: &crate::conversation_state::Gate,
        contents: &[u8],
    ) -> Result<(), String> {
        self.try_authority_gate()?.write_social_once(social, contents)
    }

    /// Mode and role writers already hold social authority.
    /// Contention on transport authority must return without sleeping.
    pub(crate) fn write_role_once(&self, contents: &[u8]) -> Result<(), String> {
        let _authority = self.try_authority_gate()?;
        self.write_data_once("current-role.json", contents)
    }

    fn write_data_once(&self, file: &str, contents: &[u8]) -> Result<(), String> {
        self.write_data_once_with(file, contents, |_, detail| detail)
    }

    pub(crate) fn write_revocations_once(&self, contents: &[u8]) -> Result<(), String> {
        let file = crate::social_state::PENDING_REVOCATIONS;
        self.write_data_once_with(file, contents, |failure, _| match failure {
            PublicationFailure::Unpublished(stage) => format!("data/{file} not written ({stage})"),
            PublicationFailure::Uncertain(stage) => format!("data/{file} publication uncertain ({stage})"),
        })
    }

    pub(crate) fn write_feedback_once(&self, contents: &[u8]) -> Result<(), OnceWriteError> {
        let file = crate::feedback::FILE;
        let resolve_err = |error: String| {
            if transient_read_resolve(cfg!(windows), &error) {
                OnceWriteError::Retry
            } else {
                OnceWriteError::Fatal
            }
        };
        let target = self
            .resolve_path_detailed(RuntimeArea::Data, file, PathIntent::WriteFile)
            .map_err(resolve_err)?;
        self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            .map_err(resolve_err)?;
        let staged = crate::guarded_file::stage_once(&target, &mut &contents[..]).map_err(|e| {
            match e {
                crate::guarded_file::Failure::Io { error, .. }
                    if transient_read_io(cfg!(windows), &error) =>
                {
                    OnceWriteError::Retry
                }
                _ => OnceWriteError::Fatal,
            }
        })?;
        self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            .map_err(resolve_err)?;
        Self::validate_atomic_temp(&staged).map_err(|_| OnceWriteError::Fatal)?;
        staged
            .commit(&mut || {
                self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            })
            .map_err(|e| match e {
                crate::guarded_file::Failure::Io { class, error }
                    if class != "dir/sync" && transient_read_io(cfg!(windows), &error) =>
                {
                    OnceWriteError::Retry
                }
                crate::guarded_file::Failure::Refused(msg)
                    if transient_read_resolve(cfg!(windows), &msg) =>
                {
                    OnceWriteError::Retry
                }
                _ => OnceWriteError::Fatal,
            })?;
        self.resolve_path_detailed(RuntimeArea::Data, file, PathIntent::ReadFile)
            .map_err(|_| OnceWriteError::Fatal)?;
        Ok(())
    }

    fn write_data_once_with(
        &self,
        file: &str,
        contents: &[u8],
        error: impl Fn(PublicationFailure, String) -> String,
    ) -> Result<(), String> {
        use PublicationFailure::{Uncertain, Unpublished};
        let (target, staged) = self.stage_data_once_with(file, contents, &error)?;
        staged
            .commit(&mut || {
                self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            })
            .map_err(|e| {
                let phase = match e {
                    crate::guarded_file::Failure::Io {
                        class: "dir/sync", ..
                    } => Uncertain("dir/sync"),
                    _ => Unpublished("replace"),
                };
                error(phase, e.to_string())
            })?;
        self.resolve_path_detailed(RuntimeArea::Data, file, PathIntent::ReadFile)
            .map_err(|e| error(Uncertain("revalidate"), e))?;
        Ok(())
    }

    fn stage_data_once(
        &self,
        file: &str,
        contents: &[u8],
    ) -> Result<(PathBuf, crate::guarded_file::Staged), String> {
        self.stage_data_once_with(file, contents, |_, detail| detail)
    }

    fn stage_data_once_with(
        &self,
        file: &str,
        contents: &[u8],
        error: impl Fn(PublicationFailure, String) -> String,
    ) -> Result<(PathBuf, crate::guarded_file::Staged), String> {
        use PublicationFailure::Unpublished;
        let target = self
            .resolve_path_detailed(RuntimeArea::Data, file, PathIntent::WriteFile)
            .map_err(|e| error(Unpublished("resolve"), e))?;
        self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            .map_err(|e| error(Unpublished("resolve"), e))?;
        let staged = crate::guarded_file::stage_once(&target, &mut &contents[..])
            .map_err(|e| error(Unpublished("stage"), e.to_string()))?;
        self.validate_data_target_once(file, &target, PathIntent::WriteFile)
            .map_err(|e| error(Unpublished("resolve"), e))?;
        Self::validate_atomic_temp(&staged)
            .map_err(|e| error(Unpublished("temp"), e.to_string()))?;
        Ok((target, staged))
    }

    fn validate_data_target_once(
        &self,
        file: &str,
        target: &Path,
        intent: PathIntent,
    ) -> Result<(), String> {
        if self.resolve_path_detailed(RuntimeArea::Data, file, intent)? != target {
            return Err("runtime path changed class=leaf".to_string());
        }
        Ok(())
    }

    pub(crate) fn stage_atomic_from(
        &self,
        area: RuntimeArea,
        relative: &str,
        input: &mut dyn std::io::Read,
    ) -> Result<(PathBuf, crate::guarded_file::Staged), crate::guarded_file::Failure> {
        use crate::guarded_file::Failure;
        let target = self.resolve_path_detailed_retrying(area, relative, PathIntent::WriteFile)
            .map_err(Failure::Refused)?;
        self.revalidate_atomic_target(area, relative, &target).map_err(Failure::Refused)?;
        let staged = if matches!((area, relative), (RuntimeArea::Data, "settings.db"
            | crate::console_auth::RESTORE_GENERATION_FILE | crate::console_auth::TOKEN_FILE
            | crate::console_auth::ROTATION_FILE | crate::console_auth::DESKTOP_GRANTS_FILE))
            || (area == RuntimeArea::Data && relative.starts_with("console-restore-recovery/"))
        {
            crate::guarded_fs::stage_protected_file(
                &target,
                input,
                crate::guarded_fs::AclPolicy::OwnerSystemAdmins,
            )
        } else {
            crate::guarded_file::stage(&target, input, None)
        }?;
        self.revalidate_atomic_target(area, relative, &target).map_err(Failure::Refused)?;
        Self::validate_atomic_temp(&staged)?;
        Ok((target, staged))
    }

    fn resolve_path_detailed_retrying(
        &self,
        area: RuntimeArea,
        relative: &str,
        intent: PathIntent,
    ) -> Result<PathBuf, String> {
        let deadline = std::time::Instant::now() + READ_CONFLICT_WAIT;
        loop {
            match self.resolve_path_detailed(area, relative, intent) {
                Ok(path) => return Ok(path),
                Err(error)
                    if transient_read_resolve(cfg!(windows), &error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn revalidate_atomic_target(
        &self, area: RuntimeArea, relative: &str, target: &Path,
    ) -> Result<(), String> {
        if self.resolve_path_detailed_retrying(area, relative, PathIntent::WriteFile)? != target {
            return Err("runtime path changed class=leaf".to_string());
        }
        Ok(())
    }

    pub fn remove_file(&self, area: RuntimeArea, relative: &str) -> Result<(), String> {
        let path = self
            .resolve_path(area, relative, PathIntent::ReadFile)
            .map_err(str::to_string)?;
        let checked = self
            .resolve_path(area, relative, PathIntent::ReadFile)
            .map_err(str::to_string)?;
        if checked != path {
            return Err("runtime path is unavailable".to_string());
        }
        fs::remove_file(path).map_err(|e| format!("cannot remove runtime file: {e}"))
    }

    pub(crate) fn read_protected_data_file(
        &self,
        name: &str,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        let path = self.resolve_path(RuntimeArea::Data, name, PathIntent::ReadOptionalFile)?;
        crate::guarded_fs::read_protected_file_with_recheck(&path, limit, || {
            self.resolve_path(RuntimeArea::Data, name, PathIntent::ReadFile)
                .map_err(str::to_string)
        })
    }

    pub(crate) fn remove_protected_data_file(&self, name: &str) -> Result<(), String> {
        let path = self.resolve_path(RuntimeArea::Data, name, PathIntent::ReadOptionalFile)?;
        crate::guarded_fs::remove_protected_file_with(&path, || {
            self.remove_file(RuntimeArea::Data, name)
        })
    }

    pub(crate) fn rename_file_once(
        &self,
        area: RuntimeArea,
        from: &str,
        to: &str,
    ) -> Result<(), OnceRenameError> {
        let resolve = |relative: &str, intent: PathIntent| -> Result<PathBuf, OnceRenameError> {
            self.resolve_path_detailed(area, relative, intent)
                .map_err(|error| {
                    if transient_read_resolve(cfg!(windows), &error) {
                        OnceRenameError::Retry
                    } else {
                        OnceRenameError::Fatal
                    }
                })
        };
        let source = resolve(from, PathIntent::ReadFile)?;
        let target = resolve(to, PathIntent::WriteFile)?;
        let recheck_source = resolve(from, PathIntent::ReadFile)?;
        let recheck_target = resolve(to, PathIntent::WriteFile)?;
        if recheck_source != source || recheck_target != target {
            return Err(OnceRenameError::Fatal);
        }
        match fs::symlink_metadata(&target) {
            Ok(_) => return Err(OnceRenameError::AlreadyExists),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if transient_read_io(cfg!(windows), &error) => {
                return Err(OnceRenameError::Retry);
            }
            Err(_) => return Err(OnceRenameError::Fatal),
        }
        match rename_no_replace(&source, &target) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    || (cfg!(windows) && error.raw_os_error() == Some(183)) =>
            {
                Err(OnceRenameError::AlreadyExists)
            }
            Err(error) if transient_read_io(cfg!(windows), &error) => Err(OnceRenameError::Retry),
            Err(_) => Err(OnceRenameError::Fatal),
        }
    }

    pub fn rename_file(
        &self,
        area: RuntimeArea,
        from: &str,
        to: &str,
    ) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut expected_paths: Option<(PathBuf, PathBuf)> = None;
        loop {
            let resolve = |relative: &str, intent: PathIntent| -> Result<PathBuf, (bool, String)> {
                self.resolve_path_detailed(area, relative, intent)
                    .map_err(|error| (transient_read_resolve(cfg!(windows), &error), error))
            };
            let source = match resolve(from, PathIntent::ReadFile) {
                Ok(path) => path,
                Err((true, _)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(_) => return Err("runtime path is unavailable".to_string()),
            };
            let target = match resolve(to, PathIntent::WriteFile) {
                Ok(path) => path,
                Err((true, _)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(_) => return Err("runtime path is unavailable".to_string()),
            };
            let recheck_source = match resolve(from, PathIntent::ReadFile) {
                Ok(path) => path,
                Err((true, _)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(_) => return Err("runtime path is unavailable".to_string()),
            };
            let recheck_target = match resolve(to, PathIntent::WriteFile) {
                Ok(path) => path,
                Err((true, _)) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(_) => return Err("runtime path is unavailable".to_string()),
            };
            if recheck_source != source || recheck_target != target {
                return Err("runtime path is unavailable".to_string());
            }
            if let Some((ref expected_source, ref expected_target)) = expected_paths {
                if &source != expected_source || &target != expected_target {
                    return Err("runtime path is unavailable".to_string());
                }
            } else {
                expected_paths = Some((source.clone(), target.clone()));
            }
            match fs::symlink_metadata(&target) {
                Ok(_) => return Err("runtime destination already exists".to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error)
                    if transient_read_io(cfg!(windows), &error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(error) => return Err(format!("cannot inspect runtime destination: {error}")),
            }
            match rename_no_replace(&source, &target) {
                Ok(()) => return Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        || (cfg!(windows) && error.raw_os_error() == Some(183)) =>
                {
                    return Err("runtime destination already exists".to_string());
                }
                Err(error)
                    if transient_read_io(cfg!(windows), &error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => return Err(format!("cannot rename runtime file: {error}")),
            }
        }
    }

    pub fn dependency_url(&self, name: &str) -> Option<&str> {
        let url = self.dependencies.get(name)?.as_str();
        if let Some(binding) = &self.scenario {
            // A refresh must not redirect an offline turn or a queued notice.
            if !binding.upgrade()?.owns_dependency(name, url) {
                return None;
            }
        }
        Some(url)
    }

    /// The console credential this runtime authorizes with (JS `startConsoleServer` and
    /// `readConsoleToken`): the configured `consoleToken`, or the generated token kept only in
    /// `data/console-token`. Used for console authentication, the MCP and wake-snapshot clients
    /// and secret redaction; never written back.
    pub fn effective_console_token(&self, cfg: &Value) -> String {
        let configured = cfg.get("consoleToken").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !configured.is_empty() {
            return configured.to_string();
        }
        self.read_optional_text(RuntimeArea::Data, "console-token")
            .ok()
            .flatten()
            .map(|token| token.trim().to_string())
            .unwrap_or_default()
    }

    /// The configuration before normalization: the stored `config/config.json` (a leading UTF-8 BOM accepted) with
    /// the settings overlay applied. Every reader of configuration values goes through this or `load_config`, which
    /// normalizes it; only writers and backup archives read the stored file directly.
    pub fn load_config_document(&self) -> Result<Value, ConfigReadError> {
        let document = self.read_config_document()?;
        // Document readers can inspect non-objects. The normalized configuration rejects them.
        if !document.is_object() {
            return Ok(document);
        }
        self.overlay_config_checked(document)
            .map_err(|_| ConfigReadError::Unavailable(crate::settings::STORAGE_ERROR))
    }

    /// Deadline-bounded variant of [`RuntimeContext::load_config_document`] for Wake reads.
    pub(crate) fn load_config_document_within(
        &self,
        deadline: std::time::Instant,
    ) -> Result<Value, ConfigReadError> {
        if std::time::Instant::now() >= deadline {
            return Err(ConfigReadError::Unavailable("wake briefing read budget expired"));
        }
        let document = self.read_config_document_now()?;
        if !document.is_object() {
            return Ok(document);
        }
        self.overlay_config_checked_within(document, deadline)
            .map_err(|_| ConfigReadError::Unavailable(crate::settings::STORAGE_ERROR))
    }

    fn read_config_document_now(&self) -> Result<Value, ConfigReadError> {
        let text = self
            .read_optional_text_for_wait(
                RuntimeArea::Config,
                "config.json",
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
            )
            .map_err(ConfigReadError::Unavailable)?
            .ok_or(ConfigReadError::Unavailable(
                "runtime config is unavailable",
            ))?;
        Self::parse_config_document(&text)
    }

    pub(crate) fn load_config_document_now(
        &self,
        deadline: std::time::Instant,
        voice_conversation: Option<&str>,
    ) -> Result<Value, ConfigReadError> {
        self.load_config_document_now_with_menu(deadline, voice_conversation, None)
            .map(|(document, _)| document)
    }

    pub(crate) fn load_config_document_now_with_menu(
        &self,
        deadline: std::time::Instant,
        voice_conversation: Option<&str>,
        learning_conversation: Option<&str>,
    ) -> Result<(Value, Option<crate::settings::LearningScope>), ConfigReadError> {
        let mut document = self.read_config_document_now()?;
        let learning = if document.is_object() {
            crate::settings::overlay_checked_now(
                self, &mut document, deadline, voice_conversation, learning_conversation,
            )
            .map_err(|_| ConfigReadError::Unavailable(crate::settings::STORAGE_ERROR))?
        } else {
            None
        };
        Ok((document, learning))
    }

    fn read_config_document(&self) -> Result<Value, ConfigReadError> {
        let text = self
            .read_text(RuntimeArea::Config, "config.json")
            .map_err(ConfigReadError::Unavailable)?;
        Self::parse_config_document(&text)
    }

    fn parse_config_document(text: &str) -> Result<Value, ConfigReadError> {
        let document: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|_| ConfigReadError::Invalid)?;
        crate::settings::warn_legacy_sticker_enabled(&document);
        Ok(document)
    }

    /// Every policy consumer needs the complete view. A store error cannot silently restore
    /// bootstrap defaults after the corresponding settings have moved out of the file.
    pub(crate) fn overlay_config_checked(&self, mut file: Value) -> Result<Value, String> {
        crate::settings::overlay_checked(self, &mut file)?;
        Ok(apply_settings_overlay(file))
    }

    pub(crate) fn overlay_config_checked_within(
        &self,
        mut file: Value,
        deadline: std::time::Instant,
    ) -> Result<Value, String> {
        crate::settings::overlay_checked_within(self, &mut file, deadline)?;
        Ok(apply_settings_overlay(file))
    }

    /// The restore owner retries the migration after publishing its terminal outcome.
    pub(crate) fn migrate_settings_from_config_json(&self) -> Result<bool, String> {
        if crate::restore::recovery_pending(self) {
            return Ok(false);
        }
        if !crate::settings::migration_needed(self)? {
            return Ok(true);
        }
        let _gate = crate::config_tx::acquire_config_gate(self).map_err(|(_, error)| error)?;
        if crate::restore::recovery_pending(self) {
            return Ok(false);
        }
        crate::settings::migrate_settings_under_config_gate(self)?;
        Ok(true)
    }

    /// The change stamp of the stored `config.json` (`ConfigStamp`); the path checks of the loader apply. It does not
    /// see the settings store: no value under a registry setting's pointer is cached on it (registry test).
    pub fn config_stamp(&self) -> Result<ConfigStamp, &'static str> {
        let path = self.resolve_path(RuntimeArea::Config, "config.json", PathIntent::ReadFile)?;
        let metadata = fs::metadata(path).map_err(|_| "runtime config metadata is unavailable")?;
        Ok(ConfigStamp { len: metadata.len(), modified: metadata.modified().ok() })
    }

    pub fn load_config(&self) -> Result<Value, &'static str> {
        self.load_config_in_mode(None)
    }

    /// Store writers that already checked the mode use that same snapshot for
    /// the owner override. Reading it again can wait under the writer gate.
    pub(crate) fn load_config_in_mode(&self, selected: Option<crate::config::Mode>) -> Result<Value, &'static str> {
        self.normalized_in_mode(&self.config_for_normalization()?, selected)
    }

    fn config_for_normalization(&self) -> Result<Value, &'static str> {
        self.load_config_document().map_err(|error| match error {
            ConfigReadError::Invalid => "runtime config is invalid",
            ConfigReadError::Unavailable(message) => message,
        })
    }

    /// Console credentials are independent of the live owner override. Verify
    /// the stored configuration and settings without waiting on a mode switch.
    pub(crate) fn load_console_proof_config(&self) -> Result<Value, &'static str> {
        self.validated_config(&self.config_for_normalization()?)
    }

    /// Load the effective view with the detailed store error for the local operator.
    pub(crate) fn load_config_requiring_settings(&self) -> Result<Value, String> {
        let document = self.read_config_document().map_err(|error| match error {
            ConfigReadError::Invalid => "runtime config is invalid",
            ConfigReadError::Unavailable(message) => message,
        })?;
        let document = self.overlay_config_checked(document)?;
        self.normalized_config(&document).map_err(str::to_owned)
    }

    /// #154: the configuration `load_config` returns once `raw` is the stored `config.json` and `changes`
    /// (`settings::preview`) are stored, computed before anything is written, because an access change records the
    /// policy it writes first: `raw` with the stored values applied, then each change at its registry pointer
    /// (`settings::place_changes`), normalized as `load_config_document` does.
    pub(crate) fn effective_config_with(
        &self,
        raw: &Value,
        changes: &[(&'static crate::settings::Setting, Option<Value>)],
    ) -> Result<Value, &'static str> {
        let mut document = self
            .overlay_config_checked(raw.clone())
            .map_err(|_| crate::settings::STORAGE_ERROR)?;
        crate::settings::place_changes(&mut document, changes);
        self.normalized_config(&document)
    }

    /// The normalization `load_config` applies to the overlaid configuration document of a selected runtime.
    pub(crate) fn normalized_config(&self, raw: &Value) -> Result<Value, &'static str> {
        self.normalized_in_mode(raw, None)
    }

    fn validated_config(&self, raw: &Value) -> Result<Value, &'static str> {
        if !raw.is_object() {
            return Err("runtime config is invalid");
        }
        // `consoleToken` stays as configured ("" for a generated token, JS): readers that
        // authenticate use `effective_console_token`.
        let (mut config, _) = crate::config::canonical_config(raw)
            .map_err(|_| "runtime config is invalid")?;
        crate::settings::resolve_config(&mut config);
        crate::backup::Settings::from_config(self.runtime_root(), &config)
            .map_err(|_| "backup destination is invalid or inside install-root releases, deps or runtime")?;
        Ok(config)
    }

    /// Apply the effective policy to an already overlaid document. Admission
    /// passes the mode whose exact stamp it rechecks under the social gate.
    pub(crate) fn normalized_in_mode(
        &self,
        raw: &Value,
        selected: Option<crate::config::Mode>,
    ) -> Result<Value, &'static str> {
        let mut config = self.validated_config(raw)?;
        // The live closed-agent process mirrors DSH's qq-mode owner override here so the
        // console and the turn worker enforce the same current administrator policy.
        let mode = match selected {
            Some(mode) => Some(mode),
            None => self
                .read_optional_text(RuntimeArea::Data, "mode.json")?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("mode").and_then(Value::as_str).and_then(crate::config::Mode::parse)),
        };
        if mode == Some(crate::config::Mode::ClosedAgent) {
            if let Some(doc) = self
                .read_optional_text(RuntimeArea::Data, "closed-agent-owner.json")?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            {
                crate::config::overlay_closed_agent_owner(&doc, &mut config)?;
            }
        }
        crate::settings::complete_timing(&mut config);
        crate::voice_delivery::warn_configured_voice_duration(&config);
        crate::settings::resolve_live_batch(&mut config);
        crate::voice_delivery::sanitize_loaded_emotion_refs(self, &mut config);
        Ok(config)
    }

    pub fn read_social_state(&self) -> Result<Value, String> {
        crate::conversation_state::read_document(self)
    }

    pub fn health_metadata(&self) -> Value {
        let dependency_names: Vec<&str> = self.dependencies.keys().map(String::as_str).collect();
        json!({
            "mode": "isolated",
            "configLoaded": self.config.is_some() || (!crate::restore::recovery_pending(self) && self.load_config().is_ok()),
            "dataConfigured": true,
            "resourcesConfigured": self.resources_dir().is_dir(),
            "dependencyNames": dependency_names,
        })
    }
}

/// Outside unit tests the settings store's overlay is the whole overlay.
#[cfg(not(test))]
fn apply_settings_overlay(file: Value) -> Value {
    file
}

/// Applies this thread's `with_config_overlay` values over the file and the stored settings.
#[cfg(test)]
fn apply_settings_overlay(mut file: Value) -> Value {
    CONFIG_OVERLAY_TEST_VALUES.with(|values| {
        for (pointer, value) in values.borrow().iter() {
            if let Some(slot) = file.pointer_mut(pointer) {
                *slot = value.clone();
            }
        }
    });
    file
}

/// Runs `run` while the configuration overlay applies `value` at `pointer` on this thread, as a stored setting would
/// be. The pointer names a member the stored file already has.
#[cfg(test)]
pub(crate) fn with_config_overlay<T>(pointer: &str, value: Value, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CONFIG_OVERLAY_TEST_VALUES.with(|values| values.borrow_mut().clear());
        }
    }
    CONFIG_OVERLAY_TEST_VALUES.with(|values| values.borrow_mut().push((pointer.to_string(), value)));
    let _reset = Reset;
    run()
}

fn validated_components(relative: &str) -> Result<Vec<&std::ffi::OsStr>, &'static str> {
    if relative.is_empty() {
        return Ok(Vec::new());
    }
    let path = Path::new(relative);
    let components: Vec<_> = path.components().collect();
    if components.is_empty() {
        return Err("runtime path is unavailable");
    }
    components
        .into_iter()
        .map(|component| match component {
            Component::Normal(name) => Ok(name),
            _ => Err("runtime path is unavailable"),
        })
        .collect()
}

fn is_ntfs_deleted_path(path: &Path) -> bool {
    let mut saw_extend = false;
    for component in path.components() {
        let Some(name) = (match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        }) else {
            saw_extend = false;
            continue;
        };
        if saw_extend && name.eq_ignore_ascii_case("$Deleted") {
            return true;
        }
        saw_extend = name.eq_ignore_ascii_case("$Extend");
    }
    false
}

/// Retain the final canonicalization error so SQLite sidecar checks can distinguish an unlink
/// from a rejected path without parsing diagnostics.
pub(crate) enum PathResolutionError {
    LeafMetadata(std::io::Error),
    Canonicalize(std::io::Error),
    Other(String),
}

impl PathResolutionError {
    fn diagnostic(self) -> String {
        match self {
            Self::LeafMetadata(error) => runtime_io_error("leaf/metadata", &error),
            Self::Canonicalize(error) => runtime_io_error("path/canonicalize", &error),
            Self::Other(message) => message,
        }
    }
}

impl From<String> for PathResolutionError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for PathResolutionError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

pub(crate) fn resolve_contained_path(
    pinned_root: &Path,
    area_relative: &str,
    relative: &str,
    intent: PathIntent,
) -> Result<PathBuf, String> {
    resolve_contained_path_inner(pinned_root, area_relative, relative, intent)
        .map_err(PathResolutionError::diagnostic)
}

pub(crate) fn resolve_contained_path_inner(
    pinned_root: &Path,
    area_relative: &str,
    relative: &str,
    intent: PathIntent,
) -> Result<PathBuf, PathResolutionError> {
    if relative.is_empty()
        && matches!(
            intent,
            PathIntent::ReadFile | PathIntent::ReadOptionalFile | PathIntent::WriteFile
        )
    {
        return Err("runtime path policy rejected class=path".into());
    }
    let root_meta = fs::symlink_metadata(pinned_root).map_err(|e| runtime_io_error("root/metadata", &e))?;
    if is_link(&root_meta) || !root_meta.is_dir() || fs::canonicalize(pinned_root).ok().as_deref() != Some(pinned_root) {
        return Err("runtime path policy rejected class=path".into());
    }
    let root_components = validated_components(area_relative)?;
    let leaf_components = validated_components(relative)?;
    let leaf_is_area_root = leaf_components.is_empty();
    let root_component_count = root_components.len();
    let mut candidate = pinned_root.to_path_buf();
    let mut all_components = root_components;
    all_components.extend(leaf_components);
    let create_directories = matches!(intent, PathIntent::WriteFile | PathIntent::CreateDirectory);
    for (index, component) in all_components.iter().enumerate() {
        candidate.push(component);
        let is_final = index + 1 == all_components.len();
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                if is_link(&metadata) {
                    return Err("runtime path policy rejected class=path".into());
                }
                let want_dir = !is_final || leaf_is_area_root || matches!(intent, PathIntent::ReadDirectory | PathIntent::CreateDirectory);
                if want_dir && !metadata.is_dir() || !want_dir && !metadata.is_file() {
                    return Err("runtime path has non-file leaf or non-directory parent".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_directories && !is_final => {
                fs::create_dir(&candidate).or_else(|create_error| {
                    if create_error.kind() == std::io::ErrorKind::AlreadyExists { Ok(()) } else { Err(create_error) }
                }).map_err(|e| runtime_io_error("parent/create", &e))?;
                let metadata = fs::symlink_metadata(&candidate).map_err(|e| runtime_io_error("parent/metadata", &e))?;
                if is_link(&metadata) || !metadata.is_dir() {
                    return Err("runtime path policy rejected class=path".into());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && is_final && intent == PathIntent::WriteFile => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && intent == PathIntent::ReadOptionalFile
                    && index >= root_component_count =>
            {
                for remaining in all_components.iter().skip(index + 1) {
                    candidate.push(remaining);
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && is_final && intent == PathIntent::CreateDirectory => {
                fs::create_dir(&candidate).or_else(|create_error| {
                    if create_error.kind() == std::io::ErrorKind::AlreadyExists { Ok(()) } else { Err(create_error) }
                }).map_err(|e| runtime_io_error("directory/create", &e))?;
                let metadata = fs::symlink_metadata(&candidate).map_err(|e| runtime_io_error("parent/metadata", &e))?;
                if is_link(&metadata) || !metadata.is_dir() {
                    return Err("runtime path policy rejected class=path".into());
                }
            }
            Err(error) if is_final => return Err(PathResolutionError::LeafMetadata(error)),
            Err(error) => return Err(runtime_io_error("parent/metadata", &error).into()),
        }
    }
    let canonical = if matches!(intent, PathIntent::WriteFile | PathIntent::ReadOptionalFile)
        && !candidate.exists()
    {
        candidate.clone()
    } else {
        #[cfg(all(test, windows))]
        BEFORE_CANONICALIZE.with(|slot| {
            if let Some(step) = slot.borrow_mut().as_mut() {
                step(&candidate).map_err(PathResolutionError::Canonicalize)?;
            }
            Ok::<(), PathResolutionError>(())
        })?;
        fs::canonicalize(&candidate).map_err(PathResolutionError::Canonicalize)?
    };
    if !canonical.starts_with(pinned_root) {
        if cfg!(windows) && is_ntfs_deleted_path(&canonical) {
            return Err(PathResolutionError::Canonicalize(
                std::io::Error::from_raw_os_error(303),
            ));
        }
        return Err("runtime path policy rejected class=path".into());
    }
    let root_meta = fs::symlink_metadata(pinned_root).map_err(|e| runtime_io_error("root/metadata", &e))?;
    if is_link(&root_meta) || fs::canonicalize(pinned_root).ok().as_deref() != Some(pinned_root) {
        return Err("runtime path policy rejected class=path".into());
    }
    Ok(canonical)
}

pub(crate) fn runtime_io_error(class: &str, error: &std::io::Error) -> String {
    format!("class={class} kind={:?} os={:?}", error.kind(), error.raw_os_error())
}

pub(crate) const APPEND_CONFLICT_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Pure Windows retry policy, also exercised with injected OS errors on other hosts.
/// Retry only a single I/O operation that has not committed bytes, never a whole record.
#[cfg(any(windows, test))]
pub(crate) fn retry_append_io<T>(
    deadline: std::time::Instant,
    operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    retry_conflict_io("[turn-ledger] append", "append/conflict", deadline, operation)
}

/// The retry loop behind `retry_append_io` and `wait_io`; `what` and `class` only name the operation in the
/// content-free exhaustion diagnostic.
#[cfg(any(windows, test))]
fn retry_conflict_io<T>(
    what: &str,
    class: &str,
    deadline: std::time::Instant,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    loop {
        match operation() {
            Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    eprintln!("{what} conflict retry budget exhausted: {}", runtime_io_error(class, &error));
                    return Err(error);
                }
                #[cfg(test)]
                append_io_test_hook("sleep")?;
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
                if std::time::Instant::now() >= deadline {
                    eprintln!("{what} conflict retry budget exhausted: {}", runtime_io_error(class, &error));
                    return Err(error);
                }
            }
            result => return result,
        }
    }
}

/// The waiting read's retry: Windows sharing/lock violations (32/33) only, until `deadline`; every other
/// error, and every other host, is a single attempt.
fn wait_io<T>(
    deadline: std::time::Instant,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    #[cfg(any(windows, test))]
    {
        // Tests can exercise the Windows policy through the real caller on a Unix host.
        #[cfg(test)]
        let windows_policy = cfg!(windows) || APPEND_IO_TEST_HOOK.with(|hook| hook.borrow().is_some());
        #[cfg(not(test))]
        let windows_policy = true;
        if windows_policy {
            return retry_conflict_io("[runtime] read", "read/conflict", deadline, operation);
        }
    }
    let _ = deadline;
    operation()
}

pub(crate) fn append_io<T>(
    deadline: Option<std::time::Instant>,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    #[cfg(any(windows, test))]
    if let Some(deadline) = deadline {
        // Tests can exercise Windows policy through the real caller on a Unix host.
        #[cfg(test)]
        let windows_policy = cfg!(windows) || APPEND_IO_TEST_HOOK.with(|hook| hook.borrow().is_some());
        #[cfg(not(test))]
        let windows_policy = true;
        if windows_policy { return retry_append_io(deadline, operation); }
    }
    let _ = deadline;
    operation()
}

pub(crate) fn lock_append_file(file: &fs::File, deadline: Option<std::time::Instant>) -> std::io::Result<()> {
    #[cfg(windows)]
    if deadline.is_some() {
        // Only retrying turn-ledger writes replace the base blocking lock with bounded polling.
        return append_io(deadline, || file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => std::io::Error::from_raw_os_error(33),
            fs::TryLockError::Error(error) => error,
        }));
    }
    let _ = deadline;
    file.lock()
}

pub(crate) fn write_append_all(
    file: &mut impl Write,
    mut bytes: &[u8],
    deadline: Option<std::time::Instant>,
) -> std::io::Result<()> {
    if deadline.is_none() { return file.write_all(bytes); }
    while !bytes.is_empty() {
        match append_io(deadline, || file.write(bytes)) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

enum ReadAttemptError {
    Retry,
    Fatal(&'static str),
}

pub(crate) enum OptionalTextNoWaitError {
    Retry(&'static str),
    Fatal(&'static str),
}

pub(crate) enum OnceWriteError {
    Retry,
    Fatal,
}

pub(crate) enum OnceRenameError {
    AlreadyExists,
    Retry,
    Fatal,
}

const READ_CONFLICT_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

fn transient_read_io(windows: bool, error: &std::io::Error) -> bool {
    windows
        && (error.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(error.raw_os_error(), Some(5 | 32 | 33 | 303)))
}

fn transient_read_resolve(windows: bool, error: &str) -> bool {
    windows
        && (error.starts_with("class=leaf/metadata ")
            || error.starts_with("class=path/canonicalize "))
        && (error.contains("kind=PermissionDenied")
            || error.contains("os=Some(5)")
            || error.contains("os=Some(32)")
            || error.contains("os=Some(33)")
            || error.contains("os=Some(303)"))
}

#[cfg(windows)]
fn rename_no_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileRenameInfo, SetFileInformationByHandle, DELETE, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // Exclusive DELETE sharing ensures two callers never hold renameable handles to one file.
    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(source)?;
    let target_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    let name_bytes = target_wide
        .len()
        .checked_mul(2)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename target too long"))?;
    let header_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = (header_offset + (target_wide.len() + 1) * 2)
        .max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut buf = vec![0usize; total_bytes.div_ceil(std::mem::size_of::<usize>())];
    // SAFETY: `buf` is usize-aligned and sized for `FILE_RENAME_INFO` plus `target_wide` and NUL.
    unsafe {
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).Anonymous.ReplaceIfExists = false;
        (*info).RootDirectory = std::ptr::null_mut();
        (*info).FileNameLength = name_bytes;
        let dst = buf.as_mut_ptr().cast::<u8>().add(header_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(target_wide.as_ptr(), dst, target_wide.len());
        if SetFileInformationByHandle(
            file.as_raw_handle() as _,
            FileRenameInfo,
            buf.as_ptr().cast(),
            total_bytes as u32,
        ) != 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(not(windows))]
fn rename_no_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(source, target)
}

fn contained_path(root: &Path, relative: &str, directory: bool) -> Result<PathBuf, &'static str> {
    let root_metadata = fs::symlink_metadata(root).map_err(|_| "runtime layout is incomplete")?;
    if is_link(&root_metadata) || !root_metadata.is_dir() {
        return Err("runtime layout is incomplete");
    }
    let canonical_root = fs::canonicalize(root).map_err(|_| "runtime layout is incomplete")?;
    if canonical_root != root {
        return Err("runtime layout is incomplete");
    }

    let components: Vec<_> = Path::new(relative).components().collect();
    if components.is_empty() {
        return Err("runtime layout is incomplete");
    }
    let mut candidate = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err("runtime layout is incomplete");
        };
        candidate.push(name);
        let metadata =
            fs::symlink_metadata(&candidate).map_err(|_| "runtime layout is incomplete")?;
        if is_link(&metadata) {
            return Err("runtime layout is incomplete");
        }
        let is_final = index + 1 == components.len();
        let wrong_type = if is_final {
            if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        } else {
            !metadata.is_dir()
        };
        if wrong_type {
            return Err("runtime layout is incomplete");
        }
    }

    let canonical = fs::canonicalize(&candidate).map_err(|_| "runtime layout is incomplete")?;
    if !canonical.starts_with(&canonical_root) {
        return Err("runtime layout is incomplete");
    }
    let metadata = fs::metadata(&canonical).map_err(|_| "runtime layout is incomplete")?;
    if directory && !metadata.is_dir() || !directory && !metadata.is_file() {
        return Err("runtime layout is incomplete");
    }
    Ok(canonical)
}

pub(crate) fn is_loopback_http_endpoint(url: &str) -> bool {
    crate::loopback_http::LoopbackEndpoint::parse(url).is_ok()
}

/// Validates `"model"` in `dependencies.json`: either a literal loopback HTTP endpoint (bare
/// origin or clean path) or an HTTPS endpoint without userinfo, query, fragment, dot segments,
/// double slashes, encoded slashes, port 0, or unspecified IP hosts.
pub(crate) fn is_model_endpoint(url: &str) -> bool {
    if url.is_empty()
        || url.trim() != url
        || url
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let after_scheme = match parsed.scheme() {
        "http" => match url.strip_prefix("http://") {
            Some(rest) => rest,
            None => return false,
        },
        "https" => match url.strip_prefix("https://") {
            Some(rest) => rest,
            None => return false,
        },
        _ => return false,
    };
    let raw_path = after_scheme.find('/').map(|idx| &after_scheme[idx..]);
    let authority = &after_scheme[..after_scheme.len() - raw_path.map_or(0, str::len)];
    if authority.is_empty() || authority.contains('@') || authority.ends_with(':') {
        return false;
    }
    if let Some(path) = raw_path {
        if path.contains("//") {
            return false;
        }
        let lower = path.to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%5c") {
            return false;
        }
        let inner = path.strip_prefix('/').unwrap_or(path);
        let inner = inner.strip_suffix('/').unwrap_or(inner);
        if !inner.is_empty()
            && inner.split('/').any(|seg| {
                seg.is_empty()
                    || seg == "."
                    || seg == ".."
                    || seg.eq_ignore_ascii_case("%2e")
                    || seg.eq_ignore_ascii_case("%2e%2e")
                    || seg.eq_ignore_ascii_case(".%2e")
                    || seg.eq_ignore_ascii_case("%2e.")
            })
        {
            return false;
        }
    }
    match parsed.scheme() {
        "http" => {
            let origin = &url[..url.len() - raw_path.map_or(0, str::len)];
            crate::loopback_http::LoopbackEndpoint::parse(origin).is_ok()
        }
        "https" => {
            if parsed.port() == Some(0) {
                return false;
            }
            match parsed.host() {
                Some(url::Host::Domain(domain)) => !domain.is_empty(),
                Some(url::Host::Ipv4(ip)) => !ip.is_unspecified(),
                Some(url::Host::Ipv6(ip)) => !ip.is_unspecified(),
                None => false,
            }
        }
        _ => false,
    }
}

/// Normalizes a validated model endpoint URL by stripping trailing slashes while preserving
/// explicit path prefixes (such as `/compatible-mode/v1`) and host case sensitivity.
pub(crate) fn canonical_model_endpoint(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

/// Returns the OpenAI-compatible base URL (no trailing slash) for a validated `"model"` entry:
/// preserves explicit non-root path prefixes (e.g. `/compatible-mode/v1` or `/v1`) and appends
/// `/v1` only to bare origins.
pub(crate) fn model_openai_base_url(model_url: &str) -> String {
    let trimmed = canonical_model_endpoint(model_url);
    let has_explicit_path = url::Url::parse(model_url)
        .ok()
        .is_some_and(|parsed| !parsed.path().is_empty() && parsed.path() != "/");
    if has_explicit_path {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// Sweep stale HER atomic-write temporary files across this runtime's write directories.
pub(crate) fn sweep_stale_temps(context: &RuntimeContext) -> usize {
    let mut removed = 0usize;
    let config_dir = context.config_file().parent().unwrap_or(context.runtime_root());
    let data_dir = context.data_dir();
    let resources_dir = context.resources_dir();
    for dir in [
        context.runtime_root().to_path_buf(),
        config_dir.to_path_buf(),
        data_dir.to_path_buf(),
        data_dir.join("lifecycle"),
        data_dir.join("tasks"),
        data_dir.join("logs"),
        data_dir.join("console-restore-recovery"),
        resources_dir.to_path_buf(),
        resources_dir.join("roles"),
    ] {
        removed += crate::guarded_file::sweep_stale_temps(&dir);
    }
    removed
}

/// Returns the OpenAI-compatible base URL with a trailing `/` for `genai::resolver::Endpoint`
/// so relative `chat/completions` joins append to the final segment.
pub(crate) fn model_openai_endpoint(model_url: &str) -> String {
    format!("{}/", model_openai_base_url(model_url))
}

/// Validate a single canonical live conversation key from either the CLI or a rollout array.
pub(crate) fn validate_canonical_live_group(entry: &str) -> Result<(), &'static str> {
    let (kind, id) = entry
        .split_once(':')
        .ok_or("isolated live groups must use canonical group:<id> or private:<id> entries")?;
    if !matches!(kind, "group" | "private")
        || id.is_empty()
        || !id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("isolated live groups must use canonical group:<id> or private:<id> entries");
    }
    let parsed = id
        .parse::<i64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or("isolated live identifiers must be positive canonical i64 decimal values")?;
    if parsed.to_string() != id {
        return Err("isolated live groups must not contain non-canonical or duplicate entries");
    }
    Ok(())
}

pub(crate) fn validate_canonical_live_groups(value: &str) -> Result<(), &'static str> {
    use std::collections::BTreeSet;

    if value.is_empty() {
        return Err("isolated live runtime requires a non-empty canonical --live-groups list");
    }
    let mut seen = BTreeSet::new();
    for entry in value.split(',') {
        validate_canonical_live_group(entry)?;
        if !seen.insert(entry) {
            return Err("isolated live groups must not contain non-canonical or duplicate entries");
        }
    }
    Ok(())
}

pub(crate) fn is_loopback_websocket_endpoint(url: &str) -> bool {
    let Some(authority) = url.strip_prefix("ws://") else {
        return false;
    };
    if authority
        .chars()
        .any(|ch| matches!(ch, '/' | '?' | '#' | '@' | '\\'))
    {
        return false;
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, rest)) = bracketed.split_once(']') else {
            return false;
        };
        let Some(port) = rest.strip_prefix(':') else {
            return false;
        };
        (host, port)
    } else {
        let Some((host, port)) = authority.split_once(':') else {
            return false;
        };
        (host, port)
    };
    if !port.parse::<u16>().map(|value| value != 0).unwrap_or(false) {
        return false;
    }
    host.parse::<IpAddr>()
        .map(|address| address.is_loopback())
        .unwrap_or(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct FixtureRoot(pub(crate) PathBuf);

    impl Drop for FixtureRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Build the layout required by RuntimeContext, with a synthetic console credential.
    pub(crate) fn runtime_fixture(root: PathBuf, config: &Value, dependencies: &Value) -> FixtureRoot {
        assert!(config["consoleToken"].as_str().is_some_and(|token| !token.trim().is_empty()));
        let root = crate::install_root::development_root(root);
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::create_dir(&root).unwrap();
        let fixture = FixtureRoot(root);
        for dir in ["config", "data", "resources"] {
            fs::create_dir(fixture.0.join(dir)).unwrap();
        }
        fs::write(
            fixture.0.join("config/config.json"),
            serde_json::to_vec_pretty(config).unwrap(),
        )
        .unwrap();
        fs::write(fixture.0.join("data/social-v2.json"), b"{}").unwrap();
        fs::write(
            fixture.0.join("dependencies.json"),
            serde_json::to_vec(dependencies).unwrap(),
        )
        .unwrap();
        fixture
    }

    static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn hf134_control_and_diagnostic_appends_do_not_retry() {
        let root = fixture_root("hf134-control-fast");
        let context = RuntimeContext::from_root(&root).unwrap();
        let operations: Vec<Box<dyn Fn() -> Result<(), String>>> = vec![
            Box::new(|| context.append_bytes(RuntimeArea::Data, "logs/rbridge-live.jsonl", b"{}\n")),
        ];
        for operation in operations {
            let opens = std::rc::Rc::new(std::cell::Cell::new(0));
            let sleeps = std::rc::Rc::new(std::cell::Cell::new(0));
            let (seen_opens, seen_sleeps) = (opens.clone(), sleeps.clone());
            APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "sleep" { seen_sleeps.set(seen_sleeps.get() + 1); }
                if stage == "open" {
                    seen_opens.set(seen_opens.get() + 1);
                    if seen_opens.get() == 1 { return Err(std::io::Error::from_raw_os_error(33)); }
                }
                Ok(())
            })));
            let result = operation();
            APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
            assert!(result.is_err(), "diagnostic writes return the first error");
            assert_eq!(opens.get(), 1);
            assert_eq!(sleeps.get(), 0);
        }
        cleanup(&root);
    }

    #[test]
    fn hf134_append_retry_stops_at_deadline_and_returns_other_errors_immediately() {
        for (code, deadline) in [
            (32, std::time::Instant::now()),
            (33, std::time::Instant::now()),
            (5, std::time::Instant::now() + std::time::Duration::from_secs(1)),
        ] {
            let mut calls = 0;
            let error = retry_append_io(deadline, || {
                calls += 1;
                Err::<(), _>(std::io::Error::from_raw_os_error(code))
            }).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(code));
            assert_eq!(calls, 1);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn hf134_non_windows_append_does_not_treat_broken_pipe_as_sharing() {
        let mut calls = 0;
        let error = append_io(Some(std::time::Instant::now() + APPEND_CONFLICT_WAIT), || {
            calls += 1;
            Err::<(), _>(std::io::Error::from_raw_os_error(32))
        }).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32));
        assert_eq!(calls, 1);
    }

    #[test]
    fn hf134_append_keeps_successful_prefixes_on_short_sharing_and_interrupted_writes() {
        struct ShortWriter(Vec<u8>, usize);
        impl Write for ShortWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.1 += 1;
                match self.1 {
                    2 => return Err(std::io::Error::from_raw_os_error(32)),
                    3 => return Err(std::io::Error::from_raw_os_error(33)),
                    4 => return Err(std::io::ErrorKind::Interrupted.into()),
                    _ => {}
                }
                let written = bytes.len().min(3);
                self.0.extend_from_slice(&bytes[..written]);
                Ok(written)
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let mut writer = ShortWriter(Vec::new(), 0);
        APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(|_| Ok(()))));
        let result = write_append_all(&mut writer, b"completed\n", Some(std::time::Instant::now() + APPEND_CONFLICT_WAIT));
        APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        result.unwrap();
        assert_eq!(writer.0, b"completed\n");
    }

    #[test]
    fn ticket385_turn_ledger_completes_under_concurrent_wal_writer() {
        let root = fixture_root("t385-wal-concurrent");
        let context = RuntimeContext::from_root(&root).unwrap();
        let turn = crate::turn_ledger::Recorder::begin(
            &context, "group:1", "dsh", "message", "epoch", &[], None,
        ).unwrap();
        turn.attempt("rpc-385", "session-385").unwrap();
        let db_path = root.join("data/conversations.db");
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            let mut writer = rusqlite::Connection::open(db_path).unwrap();
            writer.busy_timeout(std::time::Duration::from_millis(5000)).unwrap();
            let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            tx.commit().unwrap();
        });
        locked_rx.recv().unwrap();
        turn.end("completed", "synthetic completion").unwrap();
        release.join().unwrap();
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, crate::turn_ledger::State::Completed);
        assert!(!root.join("data/turn-ledger.jsonl").exists());
        cleanup(&root);
    }

    #[test]
    fn ticket385_turn_ledger_sqlite_failure_is_content_free() {
        let root = fixture_root("t385-sqlite-error");
        let context = RuntimeContext::from_root(&root).unwrap();
        let turn = crate::turn_ledger::Recorder::begin(
            &context, "group:1", "dsh", "message", "epoch", &[], None,
        ).unwrap();
        let orig_version: i64 = {
            let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
            let orig: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            db.execute_batch("PRAGMA user_version = 99;").unwrap();
            orig
        };
        let error = turn.end("completed", "private completion contents").unwrap_err();
        assert!(!error.contains("private completion contents") && !error.contains(&root.to_string_lossy().to_string()), "{error}");
        {
            let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
            db.execute_batch(&format!("PRAGMA user_version = {orig_version};")).unwrap();
        }
        turn.end("completed", "verified completion").unwrap();
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, crate::turn_ledger::State::Completed);
        cleanup(&root);
    }

    #[test]
    fn hf134_outbox_sharing_contention_fails_fast_without_sleep() {
        let root = fixture_root("hf134-outbox-fast");
        let context = RuntimeContext::from_root(&root).unwrap();
        let opens = std::rc::Rc::new(std::cell::Cell::new(0));
        let sleeps = std::rc::Rc::new(std::cell::Cell::new(0));
        let (seen_opens, seen_sleeps) = (opens.clone(), sleeps.clone());
        APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "sleep" { seen_sleeps.set(seen_sleeps.get() + 1); }
            if stage == "open" {
                seen_opens.set(seen_opens.get() + 1);
                if seen_opens.get() == 1 { return Err(std::io::Error::from_raw_os_error(32)); }
            }
            Ok(())
        })));
        let result = crate::send_outbox::append_record(&context, &json!({"k":"attempt","batch":"synthetic","idx":0}));
        APPEND_IO_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        cleanup(&root);
        assert!(result.is_err(), "outbox sharing contention must return the first error");
        assert_eq!(opens.get(), 1);
        assert_eq!(sleeps.get(), 0);
    }


    #[cfg(windows)]
    #[test]
    fn canonical_runtime_recheck_refuses_ancestor_redirected_into_install_root() {
        if let Some(base) = std::env::var_os("HER_04_CANONICAL_FIXTURE") {
            let base = PathBuf::from(base);
            let selected = base.join("selected");
            let install = base.join("production");
            let original = base.join("original");
            let runtime = selected.join("runtime");
            ROOT_RESOLUTION_TEST_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                fs::rename(&selected, &original).unwrap();
                create_hidden_junction(&selected, &install).unwrap();
            })));
            assert_eq!(RuntimeContext::from_root(&runtime).err(),
                Some("development runtime root is under the production install root"));
            assert!(!base.join("production/runtime/data/logs").exists());
            return;
        }
        let base = fixture_root("canonical-production-recheck");
        fs::create_dir_all(base.join("selected/runtime")).unwrap();
        fs::create_dir_all(base.join("production/runtime")).unwrap();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
        let output = cmd.args(["--exact", "runtime::tests::canonical_runtime_recheck_refuses_ancestor_redirected_into_install_root", "--nocapture"])
            .env("HER_04_CANONICAL_FIXTURE", &base)
            .env("HER_INSTALL_ROOT", base.join("production"))
            .output().unwrap();
        cleanup(&base);
        assert!(output.status.success(), "{output:?}");
    }

    #[cfg(windows)]
    #[test]
    fn review_atomic_replace_sharing_failure_is_bounded_and_does_not_change_state() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = fixture_root("review-sharing-bound");
        let context = RuntimeContext::from_root(&root).unwrap();
        let path = root.join("data/social-v2.json");
        let original = fs::read(&path).unwrap();
        let reader = OpenOptions::new().read(true).share_mode(1 | 2).open(&path).unwrap();
        let started = std::time::Instant::now();
        let error = context.write_atomic(RuntimeArea::Data, "social-v2.json", b"{}").unwrap_err();
        println!("sharing-fault: {error}");
        assert!(error.contains("class=leaf/replace") && error.contains("kind=") && error.contains("os=Some("), "I/O cause must survive: {error}");
        assert!(started.elapsed() >= std::time::Duration::from_secs(1));
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "a permanent lock must not hang the state gate");
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!fs::read_dir(root.join("data")).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
        drop(reader);
        cleanup(&root);
    }

    /// Ticket 24 decision B: an empty `consoleToken` falls back to the hardened `data/console-token`
    /// (JS `loadOrCreateConsoleToken`); with neither the runtime refuses to start.
    #[test]
    fn ticket24_empty_config_token_falls_back_to_the_token_file() {
        let root = fixture_root("t24-token-file");
        fs::write(root.join("config/config.json"), r#"{"consoleToken":""}"#).unwrap();
        assert!(RuntimeContext::from_root(&root).is_err(), "no token anywhere must refuse to start");
        fs::write(root.join("data/console-token"), "   \n").unwrap();
        assert!(RuntimeContext::from_root(&root).is_err(), "a blank token file is no token");
        fs::write(root.join("data/console-token"), "file-console-token-abcdefghijabcdef\n").unwrap();
        let context = RuntimeContext::from_root(&root).expect("the token file supplies the console token");
        let cfg = context.load_config().unwrap();
        assert_eq!(cfg["consoleToken"], "", "the configuration keeps \"\" (JS): the file token is never injected");
        assert_eq!(context.effective_console_token(&cfg), "file-console-token-abcdefghijabcdef");
        fs::write(root.join("config/config.json"), r#"{"consoleToken":"config-console-token-abcdefghij"}"#).unwrap();
        let cfg = context.load_config().unwrap();
        assert_eq!(context.effective_console_token(&cfg), "config-console-token-abcdefghij", "a configured token wins");
        cleanup(&root);
    }

    #[test]
    fn staged_mode_rejects_a_same_length_preset_change_before_replacement() {
        let fixture = runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("staged-mode-")),
            &json!({"consoleToken":"fixture-token"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let target = context.data_dir().join(MODE_FILE);
        let original = br#"{"mode":"mimic","revision":"before"}"#;
        let requested = br#"{"mode":"closed-agent","closedAgentPreset":"p1","revision":"after"}"#;
        let changed = br#"{"mode":"closed-agent","closedAgentPreset":"p2","revision":"after"}"#;
        assert_eq!(requested.len(), changed.len());
        assert_ne!(requested, changed);
        fs::write(&target, original).unwrap();

        let authority = context.try_authority_gate().unwrap();
        let staged = authority.stage_mode_once(requested).unwrap();
        let temp = staged.staged.temp().to_path_buf();
        assert_eq!(fs::read(&temp).unwrap(), requested);
        fs::write(&temp, changed).unwrap();
        assert_eq!(fs::read(&temp).unwrap(), changed);
        assert!(matches!(staged.publish(), ModePublication::NotReplaced));
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(!temp.try_exists().unwrap());

        let intact = authority.stage_mode_once(requested).unwrap();
        let temp = intact.staged.temp().to_path_buf();
        assert!(matches!(intact.publish(), ModePublication::Confirmed));
        assert_eq!(fs::read(&target).unwrap(), requested);
        assert!(!temp.try_exists().unwrap());
    }

    #[test]
    fn selected_atomic_writes_sync_the_file_and_the_folder() {
        let root = fixture_root("guarded-durability");
        let context = RuntimeContext::from_root(&root).unwrap();
        let steps = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
        let seen = steps.clone();
        crate::guarded_file::STEP_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(move |step: &'static str| -> std::io::Result<()> {
            seen.borrow_mut().push(step);
            Ok(())
        })));
        let result = context.write_atomic(RuntimeArea::Data, "probe.json", b"{}");
        crate::guarded_file::STEP_HOOK.with(|hook| *hook.borrow_mut() = None);
        result.unwrap();
        assert_eq!(*steps.borrow(), ["temp/sync", "leaf/replace", "dir/sync"]);
        assert_eq!(fs::read(root.join("data/probe.json")).unwrap(), b"{}");
        cleanup(&root);
    }

    fn fixture_root(label: &str) -> PathBuf {
        // Synthetic runtime data stays under this worktree's backups tree. Chinese characters and
        // spaces exercise the same wide-path behavior used by Windows deployments.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../backups/ticket 03 路径 fixtures")
            .join(format!("{label}-{}-{}", std::process::id(), FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed)));
        let root = crate::install_root::development_root(root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("resources")).unwrap();
        fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token"}"#).unwrap();
        fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        ).unwrap();
        root
    }

    fn cleanup(root: &Path) {
        let _ = fs::remove_dir_all(root);
    }

    fn wait_for_worker(mut child: std::process::Child) -> std::process::Output {
        let started = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(30);
        loop {
            match child.try_wait().expect("poll runtime worker") {
                Some(_) => return child.wait_with_output().expect("collect runtime worker output"),
                None if started.elapsed() < timeout => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                None => {
                    let _ = child.kill();
                    let output = child.wait_with_output().expect("collect timed-out worker output");
                    panic!(
                        "runtime worker exceeded {timeout:?}: stdout={} stderr={}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }
    }

    fn run_locked_file_worker(test_name: &str, root: &Path) -> std::process::Output {
        let mut command = crate::subprocess::command_without_console(
            std::env::current_exe().expect("test executable path"),
        );
        let child = command
            .args(["--ignored", "--exact", test_name])
            .env("HER_LOCK_WORKER_ROOT", root)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn runtime lock worker");
        wait_for_worker(child)
    }

    #[cfg(windows)]
    fn create_hidden_junction(link: &Path, target: &Path) -> Result<(), String> {
        use std::os::windows::process::CommandExt;

        // Pass each `mklink` token as its own argument. A pre-quoted command string is
        // re-quoted by `std::process::Command` on Windows before `cmd /c` parses it, which
        // makes paths with spaces unreliable and can fail before the reparse-point assertion.
        let output = std::process::Command::new("cmd.exe")
            .arg("/d")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .creation_flags(0x08000000)
            .output()
            .map_err(|error| format!("cannot launch junction fixture helper: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "junction fixture command failed with {:?}; stdout={:?} (raw={:02X?}); stderr={:?} (raw={:02X?})",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                output.stdout,
                String::from_utf8_lossy(&output.stderr),
                output.stderr,
            ))
        }
    }

    #[test]
    fn isolated_optional_reads_do_not_create_missing_paths_and_reject_reparse_ancestors() {
        let root = fixture_root("optional-read");
        let outside = root.with_extension("external");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("usage.json"), "outside sentinel").unwrap();
        let context = RuntimeContext::isolated(&root).unwrap();

        assert_eq!(
            context
                .read_optional_text(RuntimeArea::Data, "missing/nested.json")
                .unwrap(),
            None
        );
        assert!(!root.join("data/missing").exists());

        let link = root.join("data/external-user-dir");
        #[cfg(windows)]
        create_hidden_junction(&link, &outside).expect("create hidden synthetic junction");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(context
            .read_optional_text(RuntimeArea::Data, "external-user-dir/usage.json")
            .is_err());
        assert_eq!(fs::read_to_string(outside.join("usage.json")).unwrap(), "outside sentinel");

        #[cfg(windows)]
        fs::remove_dir(&link).unwrap();
        #[cfg(unix)]
        fs::remove_file(&link).unwrap();
        cleanup(&root);
        cleanup(&outside);
    }

    #[test]
    fn append_after_a_crash_torn_last_line_starts_a_new_line_in_every_ledger() {
        use serde_json::json;
        let root = fixture_root("torn-ledgers");
        let context = RuntimeContext::isolated(&root).unwrap();
        let torn = "{\"k\":\"intent\",\"batch\":\"b0\"}\n{\"k\":\"att";
        let record = json!({"k": "confirmed", "batch": "b1", "t": 7});
        let ledgers: [(&str, Box<dyn Fn() -> Result<(), String>>); 2] = [
            ("send-outbox.jsonl", Box::new(|| crate::send_outbox::append_record(&context, &record))),
            ("token-usage-rust.jsonl", Box::new(|| crate::ledger::append_record_for_runtime(&context, &record))),
        ];
        for (file, append) in &ledgers {
            fs::write(root.join("data").join(file), torn).unwrap();
            append().unwrap();
            append().unwrap();
            let text = fs::read_to_string(root.join("data").join(file)).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 4, "{file}: torn line stays its own line, no blank line is added: {text:?}");
            assert_eq!(lines[1], "{\"k\":\"att", "{file}: the torn fragment is kept as it was");
            for line in &lines[2..] {
                assert_eq!(serde_json::from_str::<serde_json::Value>(line).unwrap(), record, "{file}: {text:?}");
            }
        }
        // A file that already ends in a newline, and an absent file, get no extra line.
        for (file, append) in &ledgers {
            fs::remove_file(root.join("data").join(file)).unwrap();
            append().unwrap();
            append().unwrap();
            let text = fs::read_to_string(root.join("data").join(file)).unwrap();
            assert_eq!(text.lines().count(), 2, "{file}: {text:?}");
            assert!(!text.contains("\n\n"), "{file}: {text:?}");
        }
        cleanup(&root);
    }

    #[test]
    fn legacy_ledger_append_after_a_torn_last_line_starts_a_new_line() {
        let dir = fixture_root("torn-legacy");
        let path = dir.join("data/token-usage-legacy-test.jsonl");
        fs::write(&path, "{\"k\":\"turn\"}\n{\"k\":\"tu").unwrap();
        crate::ledger::append_record_to(path.to_str().unwrap(), &serde_json::json!({"k": "next"})).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\"k\":\"turn\"}\n{\"k\":\"tu\n{\"k\":\"next\"}\n");
        cleanup(&dir);
    }

    #[test]
    fn isolated_append_preserves_records_and_keeps_two_roots_independent() {
        let root_a = fixture_root("append-a");
        let root_b = fixture_root("append-b");
        let context_a = RuntimeContext::isolated(&root_a).unwrap();
        let context_b = RuntimeContext::isolated(&root_b).unwrap();
        context_a
            .append_bytes(RuntimeArea::Logs, "logs/records.jsonl", b"seed\n")
            .unwrap();

        let mut workers = Vec::new();
        for (context, marker) in [(context_a.clone(), "A"), (context_b.clone(), "B")] {
            for worker in 0..4 {
                let context = context.clone();
                let marker = marker.to_string();
                workers.push(std::thread::spawn(move || {
                    for record in 0..40 {
                        let line = format!("{marker}-{worker:02}-{record:04}\n");
                        context
                            .append_bytes(RuntimeArea::Logs, "logs/records.jsonl", line.as_bytes())
                            .unwrap();
                    }
                }));
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }

        let read_lines = |root: &Path| {
            fs::read_to_string(root.join("data/logs/records.jsonl"))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let lines_a = read_lines(&root_a);
        let lines_b = read_lines(&root_b);
        assert_eq!(lines_a.len(), 161);
        assert_eq!(lines_b.len(), 160);
        assert_eq!(lines_a[0], "seed");
        assert!(lines_a[1..].iter().all(|line| line.starts_with("A-")));
        assert!(lines_b.iter().all(|line| line.starts_with("B-")));
        assert_eq!(lines_a[1..].iter().collect::<std::collections::HashSet<_>>().len(), 160);
        assert_eq!(lines_b.iter().collect::<std::collections::HashSet<_>>().len(), 160);

        cleanup(&root_a);
        cleanup(&root_b);
    }

    #[test]
    #[ignore = "spawned only by isolated_append_serializes_large_records_across_processes"]
    fn append_subprocess_worker() {
        let root = std::env::var_os("HER_APPEND_WORKER_ROOT")
            .expect("parent test supplies the synthetic runtime root");
        let marker = std::env::var("HER_APPEND_WORKER_MARKER")
            .expect("parent test supplies a one-byte record marker")
            .into_bytes();
        assert_eq!(marker.len(), 1);
        let count = std::env::var("HER_APPEND_WORKER_COUNT")
            .expect("parent test supplies the record count")
            .parse::<usize>()
            .unwrap();
        let size = std::env::var("HER_APPEND_WORKER_SIZE")
            .expect("parent test supplies the record size")
            .parse::<usize>()
            .unwrap();
        let context = RuntimeContext::isolated(Path::new(&root)).unwrap();
        let mut record = vec![marker[0]; size];
        record.push(b'\n');
        for _ in 0..count {
            context
                .append_bytes(RuntimeArea::Logs, "logs/process-records.jsonl", &record)
                .unwrap();
        }
    }

    #[test]
    #[ignore = "spawned only by runtime_lock_rejects_live_cross_process_owner"]
    fn locked_file_contention_worker() {
        let root = std::env::var_os("HER_LOCK_WORKER_ROOT")
            .expect("parent test supplies the synthetic runtime root");
        let context = RuntimeContext::isolated(Path::new(&root)).unwrap();
        let error = context
            .open_locked_file(RuntimeArea::Data, "locks/session-owner.json")
            .expect_err("a live owner's file lock must not be reclaimed");
        assert!(error.contains("already locked"), "unexpected lock error: {error}");
    }

    #[test]
    #[ignore = "spawned only by runtime_lock_recovers_after_process_exit"]
    fn locked_file_crash_worker() {
        let root = std::env::var_os("HER_LOCK_WORKER_ROOT")
            .expect("parent test supplies the synthetic runtime root");
        let context = RuntimeContext::isolated(Path::new(&root)).unwrap();
        let mut file = context
            .open_locked_file(RuntimeArea::Data, "locks/session-owner.json")
            .expect("child process acquires the gate");
        file.set_len(0).unwrap();
        file.write_all(b"crashed-owner-marker\n").unwrap();
        file.sync_all().unwrap();
        std::mem::forget(file);
        // Exit without Rust Drop so the OS must release the handle and its lock.
        std::process::exit(0);
    }

    #[test]
    fn runtime_lock_rejects_live_cross_process_owner() {
        let root = fixture_root("live-file-lock");
        let context = RuntimeContext::isolated(&root).unwrap();
        let owner = context
            .open_locked_file(RuntimeArea::Data, "locks/session-owner.json")
            .expect("first owner acquires the persistent gate");
        let output = run_locked_file_worker("runtime::tests::locked_file_contention_worker", &root);
        assert!(
            output.status.success(),
            "competing worker failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.join("data/locks/session-owner.json").is_file());
        drop(owner);

        let recovered = context
            .open_locked_file(RuntimeArea::Data, "locks/session-owner.json")
            .expect("dropping a live owner's handle releases the OS lock");
        drop(recovered);
        assert!(root.join("data/locks/session-owner.json").is_file());
        cleanup(&root);
    }

    #[test]
    fn runtime_lock_recovers_after_process_exit_without_unlinking_gate() {
        use std::io::Read as _;
        use std::io::Seek;

        let root = fixture_root("crash-file-lock");
        let output = run_locked_file_worker("runtime::tests::locked_file_crash_worker", &root);
        assert!(
            output.status.success(),
            "crash worker failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let context = RuntimeContext::isolated(&root).unwrap();
        let mut recovered = context
            .open_locked_file(RuntimeArea::Data, "locks/session-owner.json")
            .expect("OS releases crashed process lock without an application TTL");
        recovered.seek(std::io::SeekFrom::Start(0)).unwrap();
        let mut marker = String::new();
        recovered.read_to_string(&mut marker).unwrap();
        assert_eq!(marker, "crashed-owner-marker\n");
        drop(recovered);
        assert!(root.join("data/locks/session-owner.json").is_file());
        cleanup(&root);
    }

    #[test]
    fn isolated_append_serializes_large_records_across_processes() {
        use std::process::Stdio;

        const PROCESS_COUNT: usize = 4;
        const RECORDS_PER_PROCESS: usize = 6;
        const RECORD_SIZE: usize = 128 * 1024;

        let root = fixture_root("append-processes");
        let executable = std::env::current_exe().expect("test executable path");
        let mut children = Vec::new();
        for marker in ["A", "B", "C", "D"] {
            let mut command = crate::subprocess::command_without_console(&executable);
            let child = command
                .args([
                    "--ignored",
                    "--exact",
                    "runtime::tests::append_subprocess_worker",
                ])
                .env("HER_APPEND_WORKER_ROOT", &root)
                .env("HER_APPEND_WORKER_MARKER", marker)
                .env("HER_APPEND_WORKER_COUNT", RECORDS_PER_PROCESS.to_string())
                .env("HER_APPEND_WORKER_SIZE", RECORD_SIZE.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn synthetic append worker");
            children.push(child);
        }
        for child in children {
            let output = wait_for_worker(child);
            assert!(
                output.status.success(),
                "append worker failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let bytes = fs::read(root.join("data/logs/process-records.jsonl")).unwrap();
        let records = bytes
            .split(|byte| *byte == b'\n')
            .filter(|record| !record.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(records.len(), PROCESS_COUNT * RECORDS_PER_PROCESS);
        let mut markers = std::collections::HashMap::<u8, usize>::new();
        for record in records {
            assert_eq!(record.len(), RECORD_SIZE, "record was truncated or interleaved");
            let marker = record[0];
            assert!(record.iter().all(|byte| *byte == marker), "record bytes interleaved");
            *markers.entry(marker).or_default() += 1;
        }
        assert_eq!(markers.get(&b'A'), Some(&RECORDS_PER_PROCESS));
        assert_eq!(markers.get(&b'B'), Some(&RECORDS_PER_PROCESS));
        assert_eq!(markers.get(&b'C'), Some(&RECORDS_PER_PROCESS));
        assert_eq!(markers.get(&b'D'), Some(&RECORDS_PER_PROCESS));
        cleanup(&root);
    }

    #[test]
    fn isolated_create_new_file_is_atomic_exclusive_and_rejects_unsafe_paths() {
        let root = fixture_root("create-new");
        let context = RuntimeContext::isolated(&root).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut workers = Vec::new();
        for index in 0..8 {
            let context = context.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                let marker = format!("owner-{index}");
                context
                    .create_new_file(RuntimeArea::Data, "locks/claim.lock", marker.as_bytes())
                    .map(|_| marker)
            }));
        }
        let winners = workers
            .into_iter()
            .filter_map(|worker| worker.join().unwrap().ok())
            .collect::<Vec<_>>();
        assert_eq!(winners.len(), 1, "create_new must admit exactly one caller");
        assert_eq!(
            fs::read_to_string(root.join("data/locks/claim.lock")).unwrap(),
            winners[0]
        );
        assert!(context
            .create_new_file(RuntimeArea::Data, "locks/claim.lock", b"replacement")
            .is_err());
        assert_eq!(
            fs::read_to_string(root.join("data/locks/claim.lock")).unwrap(),
            winners[0]
        );
        assert!(context
            .append_bytes(RuntimeArea::Data, "../outside.json", b"bad")
            .is_err());
        assert!(context
            .create_new_file(RuntimeArea::Data, "../outside.lock", b"bad")
            .is_err());

        cleanup(&root);
    }

    #[test]
    fn append_and_create_reject_data_area_replacement_with_external_junction() {
        let root = fixture_root("append-junction");
        let outside = root.with_extension("append-outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("sentinel.txt"), "outside sentinel").unwrap();
        let context = RuntimeContext::isolated(&root).unwrap();
        let original_data = root.join("data-original");
        fs::rename(root.join("data"), &original_data).unwrap();
        let data_path = root.join("data");
        #[cfg(windows)]
        create_hidden_junction(&data_path, &outside).expect("create hidden synthetic junction");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &data_path).unwrap();

        assert!(context
            .append_bytes(RuntimeArea::Data, "logs/escaped.jsonl", b"must not escape\n")
            .is_err());
        assert!(context
            .create_new_file(RuntimeArea::Data, "locks/escaped.lock", b"must not escape")
            .is_err());
        assert!(context
            .open_locked_file(RuntimeArea::Data, "locks/escaped-owner.json")
            .is_err());
        assert_eq!(fs::read_to_string(outside.join("sentinel.txt")).unwrap(), "outside sentinel");
        assert!(!outside.join("logs/escaped.jsonl").exists());
        assert!(!outside.join("locks/escaped.lock").exists());
        assert!(!outside.join("locks/escaped-owner.json").exists());

        #[cfg(windows)]
        fs::remove_dir(&data_path).unwrap();
        #[cfg(unix)]
        fs::remove_file(&data_path).unwrap();
        fs::rename(original_data, root.join("data")).unwrap();
        cleanup(&root);
        cleanup(&outside);
    }

    #[test]
    fn optional_onebot_websocket_preserves_three_key_roots_and_health_names() {
        let root = fixture_root("onebot-websocket-schema");

        let legacy_shape = RuntimeContext::from_root(&root)
            .expect("the existing three-key dependency fixture remains valid");
        assert_eq!(
            legacy_shape.dependency_url("onebot"),
            Some("http://127.0.0.1:43103")
        );
        assert_eq!(legacy_shape.dependency_url("onebot_ws"), None);
        assert_eq!(
            legacy_shape.health_metadata()["dependencyNames"],
            json!(["model", "onebot"])
        );

        fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103","onebot_ws":"ws://127.0.0.1:43104"}"#,
        )
        .unwrap();
        let with_websocket = RuntimeContext::from_root(&root)
            .expect("a literal loopback WebSocket dependency with an explicit port is valid");
        assert_eq!(
            with_websocket.dependency_url("onebot_ws"),
            Some("ws://127.0.0.1:43104")
        );
        assert_eq!(
            with_websocket.health_metadata()["dependencyNames"],
            json!(["model", "onebot", "onebot_ws"])
        );
        assert!(!with_websocket.health_metadata().to_string().contains("43104"));

        fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103","onebot_ws":"ws://[::1]:43104"}"#,
        )
        .unwrap();
        let ipv6_websocket = RuntimeContext::from_root(&root)
            .expect("bracketed IPv6 loopback WebSocket dependencies are valid");
        assert_eq!(
            ipv6_websocket.dependency_url("onebot_ws"),
            Some("ws://[::1]:43104")
        );

        cleanup(&root);
    }

    #[test]
    fn optional_onebot_websocket_rejects_nonlocal_or_malformed_urls() {
        let root = fixture_root("onebot-websocket-invalid");
        for endpoint in [
            "http://127.0.0.1:43104",
            "wss://127.0.0.1:43104",
            "ws://localhost:43104",
            "ws://192.0.2.1:43104",
            "ws://127.0.0.1",
            "ws://127.0.0.1:0",
            "ws://127.0.0.1:65536",
            "ws://127.0.0.1:port",
            "ws://127.0.0.1:43104/path",
            "ws://127.0.0.1:43104?query",
            "ws://127.0.0.1:43104#fragment",
            "ws://user@127.0.0.1:43104",
            "ws://::1:43104",
        ] {
            fs::write(
                root.join("dependencies.json"),
                json!({
                    "dsh": "http://127.0.0.1:43101",
                    "model": "http://127.0.0.1:43102",
                    "onebot": "http://127.0.0.1:43103",
                    "onebot_ws": endpoint,
                })
                .to_string(),
            )
            .unwrap();
            assert!(
                RuntimeContext::from_root(&root).is_err(),
                "invalid onebot_ws endpoint was accepted: {endpoint}"
            );
        }
        cleanup(&root);
    }

    #[test]
    fn isolated_dependency_schema_rejects_unknown_keys() {
        let root = fixture_root("onebot-websocket-unknown-key");
        fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103","onebot_ws":"ws://127.0.0.1:43104","extra":"http://127.0.0.1:43105"}"#,
        )
        .unwrap();
        assert!(RuntimeContext::from_root(&root).is_err());
        cleanup(&root);
    }

    #[test]
    fn model_dependency_accepts_https_and_loopback_paths_while_siblings_stay_loopback() {
        let root = fixture_root("model-endpoint-rules");
        for valid in [
            "http://127.0.0.1:43102",
            "http://[::1]:43102",
            "http://127.0.0.1:43102/compatible-mode/v1",
            "http://[::1]:43102/v1",
            "https://api.example.com",
            "https://api.example.com:8443",
            "https://api.example.com/compatible-mode/v1",
            "https://api.example.com/v1/",
        ] {
            fs::write(
                root.join("dependencies.json"),
                json!({
                    "dsh": "http://127.0.0.1:43101",
                    "model": valid,
                    "onebot": "http://127.0.0.1:43103",
                })
                .to_string(),
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root)
                .unwrap_or_else(|err| panic!("valid model endpoint {valid} was rejected: {err}"));
            assert_eq!(context.dependency_url("model"), Some(valid));
        }
        for invalid in [
            "http://api.example.com/v1",
            "http://192.0.2.1:8317",
            "http://localhost:8317",
            "https://user:pass@api.example.com/v1",
            "https://api.example.com/v1?a=1",
            "https://api.example.com/v1#x",
            "https://api.example.com/v1/../v2",
            "https://api.example.com/./v1",
            "https://api.example.com//v1",
            "https://api.example.com/%2f",
            "https://api.example.com/%5C",
            "https://api.example.com:0/v1",
            "https://0.0.0.0/v1",
            "https://api.example.com/v1 ",
            "https://api.example.com/v1\u{00A0}",
            "https://api.example.com/v1\\x",
            "https://@api.example.com/v1",
            "https:///api.example.com/v1",
            "https://api.example.com:/v1",
        ] {
            fs::write(
                root.join("dependencies.json"),
                json!({
                    "dsh": "http://127.0.0.1:43101",
                    "model": invalid,
                    "onebot": "http://127.0.0.1:43103",
                })
                .to_string(),
            )
            .unwrap();
            assert!(
                RuntimeContext::from_root(&root).is_err(),
                "invalid model endpoint was accepted: {invalid}"
            );
        }
        for (field, bad_url) in [
            ("onebot", "https://api.example.com/v1"),
            ("onebot", "http://127.0.0.1:43103/path"),
            ("relay", "https://api.example.com/v1"),
            ("relay", "http://127.0.0.1:43105/path"),
        ] {
            let mut value = json!({
                "dsh": "http://127.0.0.1:43101",
                "model": "http://127.0.0.1:43102",
                "onebot": "http://127.0.0.1:43103",
            });
            value[field] = json!(bad_url);
            fs::write(root.join("dependencies.json"), value.to_string()).unwrap();
            assert!(
                RuntimeContext::from_root(&root).is_err(),
                "sibling {field} must still reject non-loopback or path URL: {bad_url}"
            );
        }
        assert_eq!(model_openai_base_url("http://127.0.0.1:8317"), "http://127.0.0.1:8317/v1");
        assert_eq!(model_openai_base_url("http://127.0.0.1:8317/"), "http://127.0.0.1:8317/v1");
        assert_eq!(model_openai_base_url("https://api.example.com"), "https://api.example.com/v1");
        assert_eq!(model_openai_base_url("https://api.example.com/"), "https://api.example.com/v1");
        assert_eq!(model_openai_base_url("https://api.example.com/v1"), "https://api.example.com/v1");
        assert_eq!(model_openai_base_url("https://api.example.com/v1/"), "https://api.example.com/v1");
        assert_eq!(
            model_openai_base_url("https://api.example.com/compatible-mode/v1"),
            "https://api.example.com/compatible-mode/v1"
        );
        assert_eq!(
            model_openai_base_url("https://api.example.com/compatible-mode/v1/"),
            "https://api.example.com/compatible-mode/v1"
        );
        assert_eq!(
            model_openai_base_url("http://127.0.0.1:43102/compatible-mode/v1"),
            "http://127.0.0.1:43102/compatible-mode/v1"
        );
        assert_eq!(
            model_openai_endpoint("https://api.example.com"),
            "https://api.example.com/v1/"
        );
        assert_eq!(
            model_openai_endpoint("https://api.example.com/compatible-mode/v1"),
            "https://api.example.com/compatible-mode/v1/"
        );
        assert_eq!(
            model_openai_endpoint("https://api.example.com/compatible-mode/v1/"),
            "https://api.example.com/compatible-mode/v1/"
        );
        cleanup(&root);
    }

    #[test]
    fn voice_dependency_endpoint_accepts_loopback_and_rejects_non_loopback() {
        let root = fixture_root("voice-endpoint");
        for valid in ["http://127.0.0.1:43106", "http://[::1]:43106"] {
            fs::write(
                root.join("dependencies.json"),
                json!({
                    "model": "http://127.0.0.1:43102",
                    "onebot": "http://127.0.0.1:43103",
                    "voice": valid,
                })
                .to_string(),
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root)
                .unwrap_or_else(|err| panic!("valid voice endpoint {valid} was rejected: {err}"));
            assert_eq!(context.dependency_url("voice"), Some(valid));
        }
        for invalid in [
            "https://api.example.com/v1",
            "http://localhost:43106",
            "http://192.0.2.1:43106",
            "http://127.0.0.1:43106/path",
            "http://127.0.0.1:43106?a=1",
            "http://127.0.0.1:0",
        ] {
            fs::write(
                root.join("dependencies.json"),
                json!({
                    "model": "http://127.0.0.1:43102",
                    "onebot": "http://127.0.0.1:43103",
                    "voice": invalid,
                })
                .to_string(),
            )
            .unwrap();
            assert!(
                RuntimeContext::from_root(&root).is_err(),
                "invalid voice endpoint must be rejected: {invalid}"
            );
        }
        cleanup(&root);
    }

    #[test]
    fn isolated_context_selection_rejects_early_legacy_probe_dispatch() {
        let root = fixture_root("dispatch-guard");
        let args = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--console-serve".to_string(),
            "--console-port".to_string(),
            "43150".to_string(),
            "--send-probe".to_string(),
        ];

        // This exercises selection only; it never invokes main or any legacy probe branch.
        assert!(
            RuntimeContext::from_process_args_with_environment(&args, None).is_err(),
            "isolated startup must reject arguments that can dispatch to a legacy probe"
        );
        cleanup(&root);
    }

    #[test]
    fn isolated_context_selection_requires_one_console_mode_and_explicit_nonzero_port() {
        let root = fixture_root("dispatch-allowlist");
        let valid = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--console-serve".to_string(),
            "--console-port".to_string(),
            "43151".to_string(),
        ];
        let context = RuntimeContext::from_process_args_with_environment(&valid, None)
            .expect("an isolated console invocation with an explicit port is valid");
        assert_eq!(context.console_port(), Some(43151));

        let valid_mcp = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--mcp-serve".to_string(),
            "--console-port".to_string(),
            "43152".to_string(),
        ];
        let mcp_context = RuntimeContext::from_process_args_with_environment(&valid_mcp, None)
            .expect("an isolated MCP invocation with an explicit non-zero port is valid");
        assert_eq!(mcp_context.console_port(), Some(43152));

        let mut mixed_mode = valid.clone();
        mixed_mode.push("--mcp-serve".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&mixed_mode, None).is_err());

        let mut mcp_with_legacy_probe = valid_mcp.clone();
        mcp_with_legacy_probe.push("--send-probe".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&mcp_with_legacy_probe, None).is_err());

        let mcp_without_port = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--mcp-serve".to_string(),
        ];
        assert!(RuntimeContext::from_process_args_with_environment(&mcp_without_port, None).is_err());

        let no_startup_mode = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--console-port".to_string(),
            "43153".to_string(),
        ];
        assert!(RuntimeContext::from_process_args_with_environment(&no_startup_mode, None).is_err());

        let mut missing_port = valid.clone();
        missing_port.pop();
        assert!(RuntimeContext::from_process_args_with_environment(&missing_port, None).is_err());

        let mut zero_port = valid.clone();
        *zero_port.last_mut().unwrap() = "0".to_string();
        assert!(RuntimeContext::from_process_args_with_environment(&zero_port, None).is_err());

        let mut duplicate_port = valid.clone();
        duplicate_port.extend([
            "--console-port".to_string(),
            "43152".to_string(),
        ]);
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_port, None).is_err());
        cleanup(&root);
    }

    #[test]
    fn isolated_load_config_rejects_invalid_documents_and_recovers_per_root() {
        let root_a = fixture_root("config-reload-a");
        let root_b = fixture_root("config-reload-b");
        let context_a = RuntimeContext::isolated(&root_a).unwrap();
        let context_b = RuntimeContext::isolated(&root_b).unwrap();
        let config_a = root_a.join("config/config.json");

        for invalid in ["{ malformed", "null", "[]", "7", "\"scalar\""] {
            fs::write(&config_a, invalid).unwrap();
            assert_eq!(
                context_a.load_config(),
                Err("runtime config is invalid"),
                "isolated config must reject invalid JSON and non-object roots: {invalid}"
            );
            assert_eq!(
                context_b.load_config().unwrap()["consoleToken"],
                "fixture-token",
                "a malformed A config must not affect B"
            );
        }

        fs::write(
            &config_a,
            r#"{"consoleToken":"repaired-a","ownerQQ":9001}"#,
        )
        .unwrap();
        assert_eq!(context_a.load_config().unwrap()["consoleToken"], "repaired-a");
        assert_eq!(
            context_b.load_config().unwrap()["consoleToken"],
            "fixture-token",
            "repairing A must not alter B"
        );

        cleanup(&root_a);
        cleanup(&root_b);
    }

    #[test]
    fn an_invalid_turn_cap_override_never_fails_config_loading() {
        let root = fixture_root("turn-budget-config");
        let context = RuntimeContext::isolated(&root).unwrap();
        // Saves refuse these; a file that has one anyway keeps the bot running on the derived cap.
        for invalid in [json!(454999), json!(-1), json!(500000.5), json!("515000"), json!(null), json!(i64::MAX)] {
            fs::write(root.join("config/config.json"), json!({"consoleToken":"fixture-token",
                "socialV2":{"wake":{"turnHardCapMs":invalid}}}).to_string()).unwrap();
            let config = context.load_config().unwrap_or_else(|e| panic!("turnHardCapMs={invalid} failed loading: {e}"));
            assert_eq!(crate::wake_cfg_of(&config).turn_hard_cap_ms, 515000, "turnHardCapMs={invalid}");
        }
        // cap = max(120000, observation + max_quiet + 5000 + 90000); max_quiet = max(minQuietAfterNewMs, min(120000, wait.maxMs)).
        for (social, expected) in [
            (json!({"wake":{"turnHardCapMs":455000}}),455000),
            (json!({"wake":{"preSleepWaitMs":450000}}),665000),
            (json!({"wake":{"preSleepWaitMs":0}}),215000),
            (json!({"wake":{"preSleepWaitEnabled":false}}),215000),
            (json!({"wait":{"maxMs":60000}}),455000),
            (json!({"wait":{"minQuietAfterNewMs":150000}}),545000),
        ] {
            fs::write(root.join("config/config.json"), json!({"consoleToken":"fixture-token",
                "socialV2":social}).to_string()).unwrap();
            let config = context.load_config().unwrap();
            assert_eq!(crate::wake_cfg_of(&config).turn_hard_cap_ms,expected, "{social}");
        }
        cleanup(&root);
    }

    #[test]
    fn isolated_live_selector_requires_canonical_groups_and_selected_websocket() {
        fn live_args(root: Option<&Path>, groups: &str, port: &str) -> Vec<String> {
            let mut args = vec!["her.exe".to_string()];
            if let Some(root) = root {
                args.extend(["--runtime-root".to_string(), root.to_string_lossy().into_owned()]);
            }
            args.extend([
                "--live".to_string(),
                "--live-groups".to_string(),
                groups.to_string(),
                "--console-port".to_string(),
                port.to_string(),
            ]);
            args
        }
        fn write_dependencies(root: &Path, websocket: Option<&str>) {
            let mut value = serde_json::json!({
                "dsh": "http://127.0.0.1:43101",
                "model": "http://127.0.0.1:43102",
                "onebot": "http://127.0.0.1:43103",
            });
            if let Some(websocket) = websocket {
                value["onebot_ws"] = serde_json::json!(websocket);
            }
            fs::write(root.join("dependencies.json"), value.to_string()).unwrap();
        }

        let root = fixture_root("live-selector");
        write_dependencies(&root, Some("ws://127.0.0.1:43104"));
        let valid = live_args(Some(&root), "group:123,private:456", "43154");
        let context = RuntimeContext::from_process_args_with_environment(&valid, None)
            .expect("explicit live mode, canonical groups, port and selected WS are accepted");
        assert_eq!(context.console_port(), Some(43154));
        assert_eq!(context.dependency_url("onebot"), Some("http://127.0.0.1:43103"));
        assert_eq!(context.dependency_url("onebot_ws"), Some("ws://127.0.0.1:43104"));
        let expected_root = fs::canonicalize(&root).unwrap();
        assert_eq!(context.runtime_root(), expected_root.as_path());

        // The same selector accepts flags in either order and accepts a root from the environment.
        let mut reversed = vec![
            "her.exe".to_string(),
            "--live-groups".to_string(),
            "group:123,private:456".to_string(),
            "--console-port".to_string(),
            "43157".to_string(),
            "--live".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        let reversed_context = RuntimeContext::from_process_args_with_environment(&reversed, None)
            .expect("argument order does not change the selected mode or root");
        assert_eq!(reversed_context.runtime_root(), expected_root.as_path());
        assert_eq!(reversed_context.console_port(), Some(43157));
        let mut live_no_reconnect = reversed.clone();
        let live_flag = live_no_reconnect.iter().position(|arg| arg == "--live").unwrap();
        live_no_reconnect.insert(live_flag, "--no-reconnect".to_string());
        let no_reconnect_context = RuntimeContext::from_process_args_with_environment(&live_no_reconnect, None)
            .expect("one --no-reconnect before --live is valid for an isolated live invocation");
        assert_eq!(no_reconnect_context.console_port(), Some(43157));
        reversed.pop();
        reversed.pop();
        let env_context = RuntimeContext::from_process_args_with_environment(&reversed, Some(root.clone()))
            .expect("HER_RUNTIME_ROOT selection supports the same isolated live arguments");
        assert_eq!(env_context.runtime_root(), expected_root.as_path());

        for maximum in ["group:9223372036854775807", "private:9223372036854775807"] {
            let args = live_args(Some(&root), maximum, "43154");
            assert!(
                RuntimeContext::from_process_args_with_environment(&args, None).is_ok(),
                "i64::MAX should remain a serviceable canonical target: {maximum}"
            );
        }
        for overflow in [
            "group:9223372036854775808",
            "private:9223372036854775808",
            "group:18446744073709551615",
            "private:18446744073709551615",
            "group:18446744073709551616",
            "private:18446744073709551616",
        ] {
            let args = live_args(Some(&root), overflow, "43154");
            assert!(
                RuntimeContext::from_process_args_with_environment(&args, None).is_err(),
                "unserviceable i64 overflow target was accepted: {overflow}"
            );
        }

        for invalid in [
            "",
            "123",
            "group:0",
            "group:01",
            "group:+1",
            "group:1 ",
            "group:1,",
            "group:1, group:2",
            "user:1",
            "group:1,group:1",
        ] {
            let args = live_args(Some(&root), invalid, "43154");
            assert!(
                RuntimeContext::from_process_args_with_environment(&args, None).is_err(),
                "non-canonical or duplicate live list was accepted: {invalid:?}"
            );
        }

        let mut missing_groups = valid.clone();
        let groups_flag = missing_groups.iter().position(|arg| arg == "--live-groups").unwrap();
        missing_groups.drain(groups_flag..groups_flag + 2);
        assert!(RuntimeContext::from_process_args_with_environment(&missing_groups, None).is_err());
        let mut missing_port = valid.clone();
        let port_flag = missing_port.iter().position(|arg| arg == "--console-port").unwrap();
        missing_port.drain(port_flag..port_flag + 2);
        assert!(RuntimeContext::from_process_args_with_environment(&missing_port, None).is_err());
        let mut zero_port = valid.clone();
        let port_value = zero_port.iter().position(|arg| arg == "--console-port").unwrap() + 1;
        zero_port[port_value] = "0".to_string();
        assert!(RuntimeContext::from_process_args_with_environment(&zero_port, None).is_err());
        let mut duplicate_port = valid.clone();
        duplicate_port.extend(["--console-port".to_string(), "43158".to_string()]);
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_port, None).is_err());

        let mut mixed_console = valid.clone();
        mixed_console.push("--console-serve".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&mixed_console, None).is_err());
        let mut mixed_mcp = valid.clone();
        mixed_mcp.push("--mcp-serve".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&mixed_mcp, None).is_err());
        let mut duplicate_live = valid.clone();
        duplicate_live.push("--live".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_live, None).is_err());
        let mut duplicate_groups = valid.clone();
        duplicate_groups.extend(["--live-groups".to_string(), "group:789".to_string()]);
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_groups, None).is_err());
        let mut duplicate_no_reconnect = valid.clone();
        duplicate_no_reconnect.extend(["--no-reconnect".to_string(), "--no-reconnect".to_string()]);
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_no_reconnect, None).is_err());

        let mut duplicate_root = valid.clone();
        duplicate_root.extend(["--runtime-root".to_string(), root.to_string_lossy().into_owned()]);
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_root, None).is_err());
        assert!(RuntimeContext::from_process_args_with_environment(&valid, Some(root.clone())).is_err());
        let duplicate_console_mode = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--console-serve".to_string(),
            "--console-serve".to_string(),
            "--console-port".to_string(),
            "43159".to_string(),
        ];
        assert!(RuntimeContext::from_process_args_with_environment(&duplicate_console_mode, None).is_err());

        let console = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--console-serve".to_string(),
            "--console-port".to_string(),
            "43160".to_string(),
        ];
        for option in ["--no-reconnect", "--live-groups"] {
            let mut args = console.clone();
            args.push(option.to_string());
            if option == "--live-groups" {
                args.push("group:123".to_string());
            }
            assert!(RuntimeContext::from_process_args_with_environment(&args, None).is_err());
        }
        let mcp_no_reconnect = vec![
            "her.exe".to_string(),
            "--runtime-root".to_string(),
            root.to_string_lossy().into_owned(),
            "--mcp-serve".to_string(),
            "--console-port".to_string(),
            "43161".to_string(),
            "--no-reconnect".to_string(),
        ];
        assert!(RuntimeContext::from_process_args_with_environment(&mcp_no_reconnect, None).is_err());
        let mut mcp_live_groups = mcp_no_reconnect;
        mcp_live_groups.pop();
        mcp_live_groups.extend(["--live-groups".to_string(), "group:123".to_string()]);
        assert!(RuntimeContext::from_process_args_with_environment(&mcp_live_groups, None).is_err());

        // These flags dispatch through legacy probes before the live service loop in main.rs.
        for early_probe in [
            "--send-probe", "--ask", "--price-probe", "--role-probe",
            "--prompt-wrapped", "--rpc-probe", "--slang-parse-test", "--selftest-401",
            "--ab-probe", "--failover-probe", "--sticker-sync", "--wake-replay",
            "--build-prompt", "--dsh-dump", "--dsh-watch", "--dsh-probe", "--dsh-demo",
            "--question-probe", "--split-probe", "--sensitive-probe", "--backend-ask",
            "--backends", "--replay", "--live-all", "--ab-full", "--shadow-turn",
        ] {
            let mut args = valid.clone();
            args.push(early_probe.to_string());
            assert!(
                RuntimeContext::from_process_args_with_environment(&args, None).is_err(),
                "legacy early dispatch flag was accepted in isolated live mode: {early_probe}"
            );
        }

        for websocket in [
            "wss://127.0.0.1:43104",
            "ws://example.invalid:43104",
            "ws://127.0.0.1:0",
            "ws://127.0.0.1",
            "ws://127.0.0.1:43104/path",
        ] {
            write_dependencies(&root, Some(websocket));
            let args = live_args(Some(&root), "group:123", "43154");
            assert!(
                RuntimeContext::from_process_args_with_environment(&args, None).is_err(),
                "invalid or non-loopback selected onebot_ws was accepted: {websocket}"
            );
        }

        write_dependencies(&root, Some("ws://127.0.0.1:43104"));
        let no_ws_root = fixture_root("live-selector-missing-ws");
        let no_ws = live_args(Some(&no_ws_root), "group:123", "43155");
        assert!(
            RuntimeContext::from_process_args_with_environment(&no_ws, None).is_err(),
            "isolated live must fail closed without selected onebot_ws"
        );
        let mut no_reconnect_console = console;
        no_reconnect_console.push("--no-reconnect".to_string());
        assert!(RuntimeContext::from_process_args_with_environment(&no_reconnect_console, None).is_err());
        cleanup(&root);
        cleanup(&no_ws_root);
    }

    #[test]
    fn missing_runtime_root_is_refused() {
        for args in [
            vec!["her.exe".to_string()],
            vec!["her.exe".into(), "--console-serve".into(), "--console-port".into(), "43160".into()],
            vec!["her.exe".into(), "--mcp-serve".into(), "--console-port".into(), "43160".into()],
            vec!["her.exe".into(), "--mcp-web-search-serve".into(), "--console-port".into(), "43160".into()],
            vec!["her.exe".into(), "--mcp-host-serve".into(), "--console-port".into(), "43160".into()],
            vec!["her.exe".into(), "--live".into(), "--live-groups".into(), "group:123".into(), "--console-port".into(), "43160".into()],
            vec!["her.exe".into(), "--send-probe".into()],
        ] {
            let error = RuntimeContext::from_process_args_with_environment(&args, None).unwrap_err();
            assert!(error.contains("--runtime-root"), "{args:?}: {error}");
        }
    }

    #[test]
    fn isolated_resolver_creates_parents_and_keeps_two_contexts_separate_concurrently() {
        let root_a = fixture_root("a");
        let root_b = fixture_root("b");
        let ctx_a = RuntimeContext::isolated(&root_a).unwrap();
        let ctx_b = RuntimeContext::isolated(&root_b).unwrap();

        let a = std::thread::spawn(move || {
            for n in 0..40 {
                ctx_a.write_atomic(RuntimeArea::Data, "nested/state.json", format!(r#"{{"owner":"a","n":{n}}}"#).as_bytes()).unwrap();
                let value: Value = serde_json::from_slice(&ctx_a.read_file(RuntimeArea::Data, "nested/state.json").unwrap()).unwrap();
                assert_eq!(value["owner"], "a");
            }
            ctx_a
        });
        let b = std::thread::spawn(move || {
            for n in 0..40 {
                ctx_b.write_atomic(RuntimeArea::Data, "nested/state.json", format!(r#"{{"owner":"b","n":{n}}}"#).as_bytes()).unwrap();
                let value: Value = serde_json::from_slice(&ctx_b.read_file(RuntimeArea::Data, "nested/state.json").unwrap()).unwrap();
                assert_eq!(value["owner"], "b");
            }
            ctx_b
        });
        let _ctx_a = a.join().unwrap();
        let _ctx_b = b.join().unwrap();
        let value_a: Value = serde_json::from_slice(&fs::read(root_a.join("data/nested/state.json")).unwrap()).unwrap();
        let value_b: Value = serde_json::from_slice(&fs::read(root_b.join("data/nested/state.json")).unwrap()).unwrap();
        assert_eq!(value_a["owner"], "a");
        assert_eq!(value_b["owner"], "b");
        cleanup(&root_a);
        cleanup(&root_b);
    }

    #[test]
    fn isolated_resolver_rejects_traversal_and_detects_replaced_root() {
        let root = fixture_root("root-revalidate");
        let context = RuntimeContext::isolated(&root).unwrap();
        assert!(context.resolve_path(RuntimeArea::Data, "../outside.json", PathIntent::WriteFile).is_err());
        let moved = root.with_extension("moved");
        fs::rename(&root, &moved).unwrap();
        assert!(context.read_file(RuntimeArea::Data, "social-v2.json").is_err());
        cleanup(&moved);
    }

    #[test]
    fn isolated_optional_reads_do_not_create_missing_paths_and_reject_leaf_links() {
        let root = fixture_root("optional-read");
        let outside = root.with_extension("outside");
        fs::write(&outside, "outside sentinel").unwrap();
        let context = RuntimeContext::isolated(&root).unwrap();

        assert_eq!(
            context
                .read_optional_text(RuntimeArea::Data, "missing/nested.json")
                .unwrap(),
            None
        );
        assert!(!root.join("data/missing").exists());

        let link = root.join("data/optional-link.json");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link);
        if linked.is_ok() {
            assert!(context
                .read_optional_text(RuntimeArea::Data, "optional-link.json")
                .is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside sentinel");
        }

        cleanup(&root);
        let _ = fs::remove_file(outside);
    }

    #[test]
    fn isolated_resolver_rejects_existing_leaf_symlink_when_platform_allows_creation() {
        let root = fixture_root("leaf-link");
        let outside = root.with_extension("outside");
        fs::write(&outside, "outside").unwrap();
        let link = root.join("data/linked.json");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link);
        if linked.is_ok() {
            let context = RuntimeContext::isolated(&root).unwrap();
            assert!(context.read_file(RuntimeArea::Data, "linked.json").is_err());
            assert!(context.write_atomic(RuntimeArea::Data, "linked.json", b"replacement").is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        }
        cleanup(&root);
        let _ = fs::remove_file(outside);
    }

    #[cfg(windows)]
    #[test]
    fn rename_file_retries_transient_sharing_hold_and_refuses_existing_destination() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = fixture_root("rename-transient-sharing");
        let context = RuntimeContext::from_root(&root).unwrap();
        context
            .write_atomic(RuntimeArea::Data, "armed.json", b"{\"ok\":true}")
            .unwrap();
        let armed_path = root.join("data/armed.json");
        let claimed_path = root.join("data/claimed.json");
        let holder = OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&armed_path)
            .unwrap();
        let direct = fs::rename(&armed_path, &claimed_path).unwrap_err();
        assert!(crate::guarded_file::transient(&direct), "{direct:?}");
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(holder);
        });
        context
            .rename_file(RuntimeArea::Data, "armed.json", "claimed.json")
            .unwrap();
        release.join().unwrap();
        assert!(!armed_path.exists());
        assert_eq!(
            context.read_text(RuntimeArea::Data, "claimed.json").unwrap(),
            "{\"ok\":true}"
        );

        context
            .write_atomic(RuntimeArea::Data, "armed.json", b"{\"second\":true}")
            .unwrap();
        let error = context
            .rename_file(RuntimeArea::Data, "armed.json", "claimed.json")
            .unwrap_err();
        assert_eq!(error, "runtime destination already exists");
        cleanup(&root);
    }

    #[cfg(windows)]
    #[test]
    fn rename_file_allows_only_one_winner_across_concurrent_callers() {
        use std::sync::{Arc, Barrier};
        let root = fixture_root("rename-concurrent-winner");
        let context = RuntimeContext::from_root(&root).unwrap();
        for round in 0..25 {
            context
                .write_atomic(RuntimeArea::Data, "armed.json", format!("{{\"round\":{round}}}").as_bytes())
                .unwrap();
            let barrier = Arc::new(Barrier::new(8));
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let (ctx, b) = (context.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        ctx.rename_file(RuntimeArea::Data, "armed.json", "claimed.json").is_ok()
                    })
                })
                .collect();
            let winners = workers
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|won| *won)
                .count();
            assert_eq!(winners, 1, "round {round} had {winners} winners");
            context.remove_file(RuntimeArea::Data, "claimed.json").unwrap();
        }
        cleanup(&root);
    }

    #[test]
    fn windows_read_conflict_policy_never_retries_missing_or_policy_failures() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let sharing = std::io::Error::from_raw_os_error(32);
        let delete_pending = std::io::Error::from_raw_os_error(303);
        assert!(transient_read_io(true, &denied));
        assert!(transient_read_io(true, &sharing));
        assert!(transient_read_io(true, &delete_pending));
        assert!(!transient_read_io(true, &missing));
        assert!(!transient_read_io(false, &denied));
        assert!(!transient_read_io(false, &sharing));
        assert!(!transient_read_io(false, &delete_pending));

        assert!(transient_read_resolve(
            true,
            "class=leaf/metadata kind=PermissionDenied os=Some(5)"
        ));
        assert!(transient_read_resolve(
            true,
            "class=path/canonicalize kind=Uncategorized os=Some(32)"
        ));
        assert!(transient_read_resolve(
            true,
            "class=path/canonicalize kind=Uncategorized os=Some(303)"
        ));
        assert!(!transient_read_resolve(
            true,
            "class=leaf/metadata kind=NotFound os=Some(2)"
        ));
        assert!(!transient_read_resolve(true, "runtime path policy rejected class=path"));
        assert!(!transient_read_resolve(
            true,
            "runtime path has non-file leaf or non-directory parent"
        ));
        assert!(!transient_read_resolve(
            false,
            "class=leaf/metadata kind=PermissionDenied os=Some(5)"
        ));
        assert!(!transient_read_resolve(
            false,
            "class=path/canonicalize kind=Uncategorized os=Some(303)"
        ));
    }

    #[test]
    fn ntfs_deleted_path_matches_only_consecutive_extend_deleted_components() {
        assert!(is_ntfs_deleted_path(Path::new("/$Extend/$Deleted/file-id")));
        assert!(is_ntfs_deleted_path(Path::new("C:/$extend/$deleted/abc123")));
        #[cfg(windows)]
        assert!(is_ntfs_deleted_path(Path::new(r"\\?\C:\$Extend\$Deleted\abc123")));
        assert!(!is_ntfs_deleted_path(Path::new("/$Extend/other/$Deleted/abc123")));
        assert!(!is_ntfs_deleted_path(Path::new("/$Extend/$DeletedExtra/abc123")));
        assert!(!is_ntfs_deleted_path(Path::new("/runtime/data/settings.db-wal")));
    }

    #[test]
    fn dsh_retired_runtime_boots_without_dsh_dependency() {
        let root = fixture_root("dsh-retired-no-dsh-dep");
        fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root)
            .expect("selected runtime must boot without a dsh entry in dependencies.json");
        assert!(context.dependency_url("dsh").is_none());
        assert_eq!(context.dependency_url("model"), Some("http://127.0.0.1:43102"));
        assert_eq!(context.dependency_url("onebot"), Some("http://127.0.0.1:43103"));

        // Existing configs carrying a legacy optional "dsh" field still boot cleanly without validating or storing it.
        fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"legacy-unvalidated","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#,
        )
        .unwrap();
        let legacy_ctx = RuntimeContext::from_root(&root)
            .expect("legacy dsh field must be ignored without validation");
        assert!(legacy_ctx.dependency_url("dsh").is_none());
        cleanup(&root);
    }

    #[test]
    fn open_locked_file_refuses_hard_linked_gate() {
        let root = fixture_root("hard-linked-gate");
        let context = RuntimeContext::from_root(&root).unwrap();
        fs::create_dir_all(root.join("data/locks")).unwrap();
        let victim = root.join("data/victim.db");
        fs::write(&victim, b"victim-db").unwrap();
        let lock = root.join("data/locks/sample.lock");
        fs::hard_link(&victim, &lock).unwrap();

        assert_eq!(
            context
                .open_locked_file(RuntimeArea::Data, "locks/sample.lock")
                .unwrap_err(),
            "runtime path is unavailable"
        );
        assert_eq!(
            context
                .open_shared_locked_file(RuntimeArea::Data, "locks/sample.lock")
                .unwrap_err(),
            "runtime path is unavailable"
        );

        let authority = root.join("data/locks/authority.lock");
        fs::hard_link(&victim, &authority).unwrap();
        let started = std::time::Instant::now();
        let err = context.authority_gate().err().expect("hard-linked authority gate must fail");
        assert_eq!(err, "runtime path is unavailable");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "authority_gate must fail immediately without retry: {:?}",
            started.elapsed()
        );

        assert_eq!(fs::read(&victim).unwrap(), b"victim-db");
        let probe = fs::File::open(&victim).unwrap();
        assert!(probe.try_lock().is_ok());
        drop(probe);
        cleanup(&root);
    }
}
