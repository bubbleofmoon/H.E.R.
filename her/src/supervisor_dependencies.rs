//! Dependency startup belongs to the supervisor. Children deliberately outlive it.
use crate::lifecycle::{self, DesiredStore, Effective};
use crate::process_identity::{self as identity, Match, ProcessIdentity};
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

#[path = "supervisor_relay.rs"]
mod relay;
#[path = "supervisor_voice.rs"]
mod voice;
#[path = "dependency_upgrade.rs"]
pub(crate) mod upgrades;

const STATUS: &str = "lifecycle/dependencies.json";
const RELAY_REFUSAL: &str = "lifecycle/relay-probe-refusal.json";
const RELAY_PROBE_BUDGET: Duration = Duration::from_secs(3);
const VOICE_PROBE_BUDGET: Duration = Duration::from_secs(3);
const RELAY_PROBE_FAILURE_THRESHOLD: u64 = 3;

pub(super) enum ProbeError {
    Connect(std::io::ErrorKind),
    Request(String),
}

impl ProbeError {
    pub(super) fn reason(self, label: &str) -> String {
        match self {
            Self::Connect(_) => format!("{label} health connection failed"),
            Self::Request(reason) => reason,
        }
    }
}

/// Connects to a literal loopback TCP endpoint, writes an HTTP/1.1 GET request within `deadline`,
/// and delegates response reading/validation to `read_response`.
fn probe_loopback_http_get(
    label: &str,
    endpoint: SocketAddr,
    path: &str,
    deadline: Instant,
    extra_headers: impl FnOnce() -> Result<String, String>,
    read_response: impl FnOnce(
        &mut std::net::TcpStream,
        &dyn Fn() -> Result<Duration, String>,
    ) -> Result<(), String>,
) -> Result<(), ProbeError> {
    let connect_timeout = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(ProbeError::Connect(std::io::ErrorKind::TimedOut))?;
    // Strict literal loopback IP connection without proxies or DNS resolution.
    let stream = std::net::TcpStream::connect_timeout(&endpoint, connect_timeout)
        .map_err(|err| ProbeError::Connect(err.kind()))?;
    probe_connected_get(stream, label, endpoint, path, deadline, extra_headers, read_response)
        .map_err(ProbeError::Request)
}

fn probe_connected_get(
    mut stream: std::net::TcpStream,
    label: &str,
    endpoint: SocketAddr,
    path: &str,
    deadline: Instant,
    extra_headers: impl FnOnce() -> Result<String, String>,
    read_response: impl FnOnce(
        &mut std::net::TcpStream,
        &dyn Fn() -> Result<Duration, String>,
    ) -> Result<(), String>,
) -> Result<(), String> {
    let extra = extra_headers()?;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| format!("{label} health request timed out"))
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {endpoint}\r\n{extra}Connection: close\r\n\r\n"
    );
    let mut pending = request.as_bytes();
    while !pending.is_empty() {
        stream
            .set_write_timeout(Some(remaining()?))
            .map_err(|_| format!("{label} health timeout is unavailable"))?;
        match std::io::Write::write(&mut stream, pending) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) | Ok(0) => return Err(format!("{label} health request failed")),
            Ok(count) => pending = &pending[count..],
        }
    }
    read_response(&mut stream, &remaining)
}

/// A dependency's pinned version from runtime config: `None` when unpinned. A pin is one exact
/// release version (`1.14.22`, `0.2.1-rc.2`); ranges, tags and build metadata are refused.
pub fn pinned_version(cfg: &Value, name: &str) -> Result<Option<String>, String> {
    static EXACT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let exact = EXACT.get_or_init(|| {
        regex::Regex::new(
            r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$",
        )
        .unwrap()
    });
    match cfg["dependencies"][name].get("version") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(version))
            if exact.is_match(version)
                && version.split_once('-').is_none_or(|(_, prerelease)| {
                    prerelease.split('.').all(|id| {
                        !(id.len() > 1
                            && id.starts_with('0')
                            && id.bytes().all(|b| b.is_ascii_digit()))
                    })
                }) =>
        {
            Ok(Some(version.clone()))
        }
        _ => Err(format!(
            "pinned {} version must be one exact release version",
            match name {
                "relay" => "relay",
                "voice" => "voice",
                _ => "SnowLuma",
            }
        )),
    }
}

/// Validate a pin for startup or health judgment. Process retirement uses the configured
/// identity even when the pin is no longer eligible to run.
pub(crate) fn runnable_pin(cfg: &Value, name: &str) -> Result<Option<String>, String> {
    pinned_version(cfg, name)
}

struct Clock {
    epoch: i64,
    started: Instant,
    #[cfg(feature = "parity-clock")]
    fixture_now: std::cell::Cell<Option<i64>>,
}
impl Clock {
    fn new() -> Self {
        Self {
            epoch: crate::parity_clock::now_ms(),
            started: Instant::now(),
            #[cfg(feature = "parity-clock")]
            fixture_now: std::cell::Cell::new(None),
        }
    }
    fn now(&self, _context: &RuntimeContext) -> i64 {
        #[cfg(feature = "parity-clock")]
        if std::env::var_os("HER_TEST_DEPENDENCY_CLOCK").is_some() {
            for _ in 0..10 {
                if let Ok(Some(value)) =
                    _context.read_optional_text(RuntimeArea::Data, "lifecycle/dependency-clock")
                {
                    if let Ok(now) = value.trim().parse::<i64>() {
                        self.fixture_now.set(Some(now));
                        return now;
                    }
                }
                // A fixture clock replacement never switches timers to host time.
                if let Some(now) = self.fixture_now.get() {
                    return now;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("fixture dependency clock is unavailable");
        }
        self.epoch
            .saturating_add(self.started.elapsed().as_millis() as i64)
    }
}

fn probe_failure_field(name: &str) -> Option<&'static str> {
    match name {
        "relay" => Some("relayProbeFailures"),
        "voice" => Some("voiceProbeFailures"),
        _ => None,
    }
}

fn remember(states: &mut Value, name: &str, state: &str, found: &ProcessIdentity, now: i64) {
    if states[name]["identity"] != json!(found) {
        states[name]["healthySince"] = Value::Null;
        states[name]["refusalSince"] = Value::Null;
        states[name]["startedAt"] = json!(now);
        states[name]["ready"] = json!(false);
        if let Some(field) = probe_failure_field(name) {
            states[name][field] = Value::Null;
        }
    }
    states[name]["state"] = json!(state);
    states[name]["identity"] = json!(found);
}

fn backoff_ms(step: u64) -> i64 {
    match step {
        1 => 5_000,
        2 => 30_000,
        _ => 60_000,
    }
}

fn restore_timers(states: &mut Value, name: &str, now: i64) {
    if let Some(field) = probe_failure_field(name) {
        states[name][field] = Value::Null;
    }
    // Preserve bounded durations from the last observation, not the previous process's
    // wall-clock anchor. Downtime cannot prove continuous health or refusal.
    let observed = states[name]["timerAt"].as_i64().unwrap_or(now);
    if let Some(deadline) = states[name]["restartAt"].as_i64() {
        let remaining = deadline.saturating_sub(observed).clamp(
            0,
            backoff_ms(states[name]["restartStep"].as_u64().unwrap_or(0)),
        );
        states[name]["restartAt"] = json!(now.saturating_add(remaining));
    }
    for (field, bound) in [
        ("healthySince", 600_000),
        ("refusalSince", 120_000),
        ("startedAt", 90_000),
        ("wrapperSince", 30_000),
    ] {
        if let Some(since) = states[name][field].as_i64() {
            let elapsed = observed.saturating_sub(since).clamp(0, bound);
            states[name][field] = json!(now.saturating_sub(elapsed));
        }
    }
    if let Some(failures) = states[name]["failures"].as_array() {
        let valid: Vec<_> = failures
            .iter()
            .filter_map(Value::as_i64)
            .filter(|at| *at <= now && now.saturating_sub(*at) <= 600_000)
            .collect();
        states[name]["failures"] = json!(valid);
    }
}

fn failed(states: &mut Value, name: &str, now: i64) {
    let step = states[name]["restartStep"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(1);
    let delay = backoff_ms(step);
    states[name]["state"] = json!("backoff");
    states[name]["reason"] = json!(format!("{name} exited; waiting to restart"));
    states[name]["restartStep"] = json!(step);
    states[name]["restartAt"] = json!(now.saturating_add(delay));
    states[name]["healthySince"] = Value::Null;
    states[name]["refusalSince"] = Value::Null;
    let mut failures: Vec<i64> = states[name]["failures"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .filter(|at| *at <= now && now.saturating_sub(*at) <= 600_000)
        .collect();
    failures.push(now);
    states[name]["failures"] = json!(failures);
}

fn healthy(states: &mut Value, name: &str, now: i64) {
    let since = states[name]["healthySince"].as_i64().unwrap_or(now);
    states[name]["healthySince"] = json!(since);
    states[name]["fingerprint"] = Value::Null;
    states[name]["refusalSince"] = Value::Null;
    states[name]["ready"] = json!(true);
    if states[name]["state"] == "refused" {
        states[name]["state"] = json!("adopted");
    }
    if now.saturating_sub(since) >= 600_000 {
        states[name]["restartStep"] = json!(0);
        states[name]["failures"] = json!([]);
        states[name]["outageAlerted"] = json!(false);
    }
}

fn read_states(context: &RuntimeContext) -> Result<Value, String> {
    let text = context
        .read_optional_text(RuntimeArea::Data, STATUS)
        .map_err(|_| "dependency state is unreadable; no process changed")?;
    let value: Value = match text {
        None => json!({}),
        Some(text) => serde_json::from_str(&text)
            .map_err(|_| "dependency state is invalid; no process changed")?,
    };
    if !value
        .as_object()
        .is_some_and(|entries| entries.values().all(Value::is_object))
    {
        return Err("dependency state is invalid; no process changed".into());
    }
    Ok(value)
}

fn liveness(found: &ProcessIdentity) -> identity::Liveness {
    let observed = identity::check_identity(found);
    if matches!(observed, identity::Liveness::Unknown(_)) {
        // A Windows process being reaped may temporarily deny a new handle.
        // Retry observation only; a persistent denial still authorizes no action.
        std::thread::sleep(Duration::from_millis(50));
        identity::check_identity(found)
    } else {
        observed
    }
}

struct Dependency {
    name: &'static str,
    program: PathBuf,
    script: Option<PathBuf>,
    cwd: PathBuf,
    endpoint: SocketAddr,
    autoload_hook: bool,
    relay: Option<relay::Settings>,
    voice: Option<voice::Settings>,
}

impl Dependency {
    fn script(&self) -> Result<&Path, String> {
        self.script
            .as_deref()
            .ok_or_else(|| "dependency script entry has not been prepared".into())
    }

    fn pinned_arguments(&self) -> Option<&[String]> {
        self.relay
            .as_ref()
            .map(|settings| settings.arguments.as_slice())
            .or_else(|| {
                self.voice
                    .as_ref()
                    .map(|settings| settings.arguments.as_slice())
            })
    }
}

fn process_match(process: &identity::Process, dependency: &Dependency) -> Result<Match, String> {
    if let Some(arguments) = dependency.pinned_arguments() {
        let label = dependency.name;
        let program = identity::matches(process, &dependency.program, None);
        if !matches!(program, Match::Matches) {
            return Ok(program);
        }
        if process.args.get(1..) != Some(arguments) {
            return Ok(Match::Mismatch(format!("{label} arguments differ")));
        }
        let cwd = std::fs::canonicalize(&process.cwd)
            .map_err(|_| format!("{label} working directory cannot be inspected"))?;
        if cwd != dependency.cwd {
            return Ok(Match::Mismatch(format!("{label} working directory differs")));
        }
        Ok(Match::Matches)
    } else {
        Ok(identity::matches(
            process,
            &dependency.program,
            Some(dependency.script()?),
        ))
    }
}

fn names(cfg: &Value) -> Vec<&'static str> {
    let mut names = Vec::new();
    if crate::onebot::GatewayKind::from_config(cfg).is_snowluma() {
        names.push("snowluma");
    }
    if !cfg["dependencies"]["relay"].is_null() {
        names.push("relay");
    }
    if !cfg["dependencies"]["voice"].is_null() {
        names.push("voice");
    }
    names
}

struct Entry {
    pid: u32,
    #[allow(dead_code)]
    parent: u32,
    name: String,
}

struct Scan {
    found: Vec<ProcessIdentity>,
}

/// Names a skipped process once per pid, not on every one-second reconcile pass.
fn skipped_unreadable(name: &str, pid: u32, reason: &str) {
    static SEEN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !seen.contains(&pid) {
        seen.push(pid);
        crate::safe_eprintln!(
            "[dependencies] {name}: skipped pid {pid}, its image cannot be read ({reason}); treated as a foreign process"
        );
    }
}

/// What `matching` does with a process whose image the OS refuses to show. Only the start path
/// skips it: a dependency this supervisor started runs under its own account and is always
/// readable, so an unreadable image is foreign. Stop and upgrade judgment must still refuse,
/// because an inaccessible process could be the dependency they are about to act on.
#[derive(Clone, Copy, PartialEq)]
enum Unreadable {
    Skip,
    Refuse,
}

fn matching(dependency: &Dependency, unreadable: Unreadable) -> Result<Scan, String> {
    let mut found = Vec::new();
    let entries = os::processes()?;
    let name = dependency
        .program
        .file_name()
        .ok_or("dependency program has no filename")?
        .to_string_lossy();
    for entry in &entries {
        if !entry.name.eq_ignore_ascii_case(&name) {
            continue;
        }
        let instance = match identity::identity_of(entry.pid) {
            Ok(instance) => instance,
            Err(error) => {
                let mut retry = None;
                if unreadable == Unreadable::Skip && identity::is_access_denied(&error) {
                    // A process being reaped may briefly deny a new handle; look once more.
                    std::thread::sleep(Duration::from_millis(50));
                    retry = Some(identity::identity_of(entry.pid));
                }
                match retry {
                    Some(Ok(instance)) => instance,
                    Some(Err(second)) if identity::is_access_denied(&second) => {
                        skipped_unreadable(dependency.name, entry.pid, &second);
                        continue;
                    }
                    _ => {
                        return Err(format!("{}: cannot inspect elevated or access-restricted dependency (pid {}); no process changed",dependency.name,entry.pid));
                    }
                }
            }
        };
        let Some(instance) = instance else { continue };
        let image = identity::Process {
            identity: instance,
            cwd: String::new(),
            args: Vec::new(),
        };
        match identity::matches(&image, &dependency.program, None) {
            Match::Mismatch(_) => continue,
            Match::Matches => {}
            _ => {
                return Err(format!(
                    "{}: cannot inspect dependency program; no process changed",
                    dependency.name
                ))
            }
        }
        let process = match identity::identify(entry.pid) {
            Ok(Some(process)) => process,
            Ok(None) => continue,
            Err(_) => return Err(format!("{}: cannot inspect elevated or access-restricted dependency (pid {}); no process changed",dependency.name,entry.pid)),
        };
        match process_match(&process, dependency)? {
            Match::Matches
                if matches!(
                    identity::check_identity(&process.identity),
                    identity::Liveness::Matches
                ) =>
            {
                found.push(process.identity)
            }
            Match::Unknown(_) => {
                return Err(format!(
                    "{}: cannot inspect dependency script; no process changed",
                    dependency.name
                ))
            }
            _ => {}
        }
    }
    Ok(Scan { found })
}

fn wanted(context: &RuntimeContext) -> bool {
    matches!(lifecycle::effective(&DesiredStore::new(context.data_dir().join("lifecycle")).read(), crate::parity_clock::now_ms()),
        Effective::Act { wants, .. } if wants.jobs)
}

fn same_desired(context: &RuntimeContext, expected: &lifecycle::DesiredRead) -> bool {
    DesiredStore::new(context.data_dir().join("lifecycle")).read() == *expected && wanted(context)
}

fn absolute(value: Option<&str>) -> Result<PathBuf, String> {
    let path = PathBuf::from(
        value
            .filter(|s| !s.is_empty())
            .ok_or("dependency startup path is missing")?,
    );
    if !path.is_absolute() {
        return Err("dependency startup paths must be absolute".into());
    }
    // Validate the external spelling before any child is started.
    crate::subprocess::external_path(&path)?;
    Ok(path)
}

fn configuration(
    context: &RuntimeContext,
    cfg: &Value,
    name: &'static str,
) -> Result<Dependency, String> {
    let legacy = &cfg["tasks"]["start-all"];
    let endpoint = match name {
        "snowluma" => "onebot",
        "relay" => "relay",
        "voice" => "voice",
        _ => return Err("unknown dependency".into()),
    };
    let url = url::Url::parse(
        context
            .dependency_url(endpoint)
            .ok_or("dependency endpoint is missing")?,
    )
    .map_err(|_| "dependency endpoint is invalid")?;
    let ip: IpAddr = match url.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => ip.into(),
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => ip.into(),
        _ => return Err("dependency endpoint must use a loopback IP address".into()),
    };
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("dependency endpoint must be a plain loopback HTTP origin".into());
    }
    let port = url
        .port_or_known_default()
        .filter(|p| *p != 0)
        .ok_or("dependency port is invalid")?;
    if ["onebot", "relay", "voice"]
        .into_iter()
        .filter(|other| *other != endpoint)
        .filter_map(|other| context.dependency_url(other))
        .filter_map(|text| url::Url::parse(text).ok())
        .any(|other| other.port_or_known_default() == Some(port))
    {
        return Err("dependency ports must be distinct".into());
    }
    if name == "relay" {
        return relay::configuration(context, cfg, SocketAddr::new(ip, port));
    }
    if name == "voice" {
        return voice::configuration(context, cfg, SocketAddr::new(ip, port));
    }
    let value = &cfg["dependencies"][name];
    let _ = pinned_version(cfg, name)?;
    let (program, script, cwd) = if !value.is_null() {
        (
            absolute(value["program"].as_str())?,
            Some(absolute(value["script"].as_str())?),
            absolute(value["workingDirectory"].as_str())?,
        )
    } else {
        let folder = absolute(legacy["snowLumaDirectory"].as_str())?;
        (
            folder.join(if cfg!(windows) { "node.exe" } else { "node" }),
            Some(folder.join("index.mjs")),
            folder,
        )
    };
    for path in [&program, &cwd].into_iter().chain(script.as_ref()) {
        if !path.as_os_str().is_empty() {
            crate::install_root::check_runtime(path, false)?;
        }
    }
    if !program.is_file()
        || !script.as_ref().is_some_and(|script| script.is_file())
        || !cwd.is_dir()
    {
        return Err(format!(
            "{name} configured program, script or working directory is unavailable"
        ));
    }
    Ok(Dependency {
        name,
        program,
        script,
        cwd,
        endpoint: SocketAddr::new(ip, port),
        autoload_hook: name == "snowluma" && crate::onebot::GatewayKind::from_config(cfg).is_snowluma(),
        relay: None,
        voice: None,
    })
}

pub(super) fn regular_tree_path(label: &str, path: &Path) -> Result<(), String> {
    crate::install_root::check_runtime(path, false).map_err(|_| format!("{label} path is protected"))?;
    for ancestor in path.ancestors() {
        let meta =
            std::fs::symlink_metadata(ancestor).map_err(|_| format!("{label} path is unavailable"))?;
        if crate::guarded_file::is_link(&meta) {
            return Err(format!("{label} paths must not be redirected"));
        }
    }
    Ok(())
}

pub(super) fn pinned_version_folder(
    context: &RuntimeContext,
    cfg: &Value,
    name: &str,
) -> Result<PathBuf, String> {
    let version =
        pinned_version(cfg, name)?.ok_or_else(|| format!("{name} requires an exact pinned version"))?;
    let folder = dependency_directory(context, cfg)?
        .join(name)
        .join(version);
    regular_tree_path(name, &folder)?;
    std::fs::canonicalize(folder).map_err(|_| format!("{name} version folder is unavailable"))
}

pub(super) fn contained_path(
    name: &str,
    folder: &Path,
    raw: Option<&str>,
    directory: bool,
) -> Result<PathBuf, String> {
    let path = absolute(raw).map_err(|_| format!("{name} requires absolute configured paths"))?;
    regular_tree_path(name, &path)?;
    let path =
        std::fs::canonicalize(path).map_err(|_| format!("{name} configured path is unavailable"))?;
    if !path.starts_with(folder) || (!directory && path == folder) {
        return Err(format!(
            "{name} files must stay inside its pinned dependency folder"
        ));
    }
    let meta =
        std::fs::metadata(&path).map_err(|_| format!("{name} configured path is unavailable"))?;
    if if directory {
        !meta.is_dir()
    } else {
        !meta.is_file()
    } {
        return Err(format!("{name} configured path has the wrong type"));
    }
    Ok(path)
}

pub(super) fn validated_arguments(
    name: &str,
    value: &Value,
    folder: &Path,
    cwd: &Path,
    allow_any_url: bool,
) -> Result<Vec<String>, String> {
    use std::path::Component;
    let arguments = value["arguments"]
        .as_array()
        .ok_or_else(|| format!("{name} arguments must be an array of strings"))?
        .iter()
        .map(|arg| {
            arg.as_str()
                .filter(|arg| !arg.chars().any(char::is_control))
                .map(str::to_string)
                .ok_or_else(|| format!("{name} arguments must be strings without control characters"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for argument in &arguments {
        let operand = if argument.starts_with('-') {
            argument
                .split_once('=')
                .map_or(argument.as_str(), |(_, value)| value)
        } else {
            argument.as_str()
        };
        if operand.contains("://") {
            if allow_any_url || crate::runtime::is_loopback_http_endpoint(operand) {
                continue;
            }
            return Err(format!(
                "{name} arguments must only use loopback HTTP endpoints"
            ));
        }
        let path = Path::new(operand);
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(format!(
                "{name} arguments must not traverse parent directories"
            ));
        }
        if path.is_absolute() || path.components().count() > 1 || cwd.join(path).exists() {
            let candidate = cwd.join(path);
            let mut existing = candidate.as_path();
            loop {
                match std::fs::symlink_metadata(existing) {
                    Ok(_) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        existing = existing
                            .parent()
                            .ok_or_else(|| format!("{name} argument path is unavailable"))?;
                    }
                    Err(_) => return Err(format!("{name} argument path is unavailable")),
                }
            }
            regular_tree_path(name, existing)?;
            if !std::fs::canonicalize(existing)
                .map_err(|_| format!("{name} argument path is unavailable"))?
                .starts_with(folder)
            {
                return Err(format!(
                    "{name} argument files must stay inside its pinned dependency folder"
                ));
            }
        }
    }
    Ok(arguments)
}

pub(crate) fn probe_relay(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: Instant,
) -> Result<(), String> {
    let deadline = deadline.min(Instant::now() + RELAY_PROBE_BUDGET);
    let dependency = configuration(context, cfg, "relay")?;
    dependency
        .relay
        .as_ref()
        .ok_or("relay configuration is unavailable")?
        .probe(dependency.endpoint, deadline)
        .map_err(|err| err.reason("relay"))
}

pub(crate) fn probe_voice(
    context: &RuntimeContext,
    cfg: &Value,
    deadline: Instant,
) -> Result<(), String> {
    let deadline = deadline.min(Instant::now() + VOICE_PROBE_BUDGET);
    let dependency = configuration(context, cfg, "voice")?;
    dependency
        .voice
        .as_ref()
        .ok_or("voice configuration is unavailable")?
        .probe(dependency.endpoint, deadline)
        .map_err(|err| err.reason("voice"))
}

fn dependency_directory(context: &RuntimeContext, cfg: &Value) -> Result<PathBuf, String> {
    Ok(match cfg["dependencies"].get("directory") {
        None | Some(Value::Null) => {
            default_dependency_directory(&crate::install_root::InstallRoot::configured()?, context)?
        }
        Some(value) => absolute(value.as_str())?,
    })
}

/// Production keeps dependencies beside the runtime: <install root>/deps, for that root's own runtime only.
pub(crate) fn default_dependency_directory(
    install: &crate::install_root::InstallRoot,
    context: &RuntimeContext,
) -> Result<PathBuf, String> {
    let runtime = context.runtime_root();
    if std::fs::canonicalize(install.root().join("runtime")).ok().as_deref() != Some(runtime) {
        return Err("dependencies.directory is not configured for the dependency install".into());
    }
    Ok(install.root().join("deps"))
}

/// Validate each dependency independently before startup.
fn prepare(
    context: &RuntimeContext,
    cfg: &Value,
    name: &'static str,
    _states: &mut Value,
) -> Result<Option<Dependency>, String> {
    runnable_pin(cfg, name)?;
    let dependency = configuration(context, cfg, name)?;
    if let Some(settings) = &dependency.relay {
        relay::restrict(&settings.folder)?;
        settings.check_arguments()?;
    }
    Ok(Some(dependency))
}

fn inspected(pid: u32, dependency: &Dependency) -> Result<ProcessIdentity, String> {
    let process = identity::identify(pid).map_err(|_| format!("{}: cannot inspect elevated or access-restricted dependency (pid {pid}); no process changed", dependency.name))?
        .ok_or("dependency process exited during inspection")?;
    match process_match(&process, dependency)? {
        Match::Matches
            if matches!(
                identity::check_identity(&process.identity),
                identity::Liveness::Matches
            ) =>
        {
            Ok(process.identity)
        }
        Match::Unknown(_) => Err(format!(
            "{}: cannot inspect dependency program and script; no process changed",
            dependency.name
        )),
        _ => Err(format!(
            "{}: port {} taken by an unknown process (pid {pid}); left alone",
            dependency.name,
            dependency.endpoint.port()
        )),
    }
}

fn holder(dependency: &Dependency) -> Result<Option<ProcessIdentity>, String> {
    let pids = os::listeners(dependency.endpoint.port())?;
    match pids.as_slice() {
        [] => Ok(None),
        [pid] => inspected(*pid, dependency).map(Some),
        _ => Err(format!(
            "{}: port {} taken by an unknown process (multiple owners); left alone",
            dependency.name,
            dependency.endpoint.port()
        )),
    }
}

fn publish(context: &RuntimeContext, states: &Value) -> Result<(), String> {
    context.write_atomic(RuntimeArea::Data, STATUS, states.to_string().as_bytes())
}

fn ensure(
    context: &RuntimeContext,
    dependency: &Dependency,
    states: &mut Value,
    clock: &Clock,
    desired: &lifecycle::DesiredRead,
) -> Result<(), String> {
    if !same_desired(context, desired) {
        return Err("desired state does not permit dependency startup".into());
    }
    if let Some(found) = holder(dependency)? {
        remember(
            states,
            dependency.name,
            "adopted",
            &found,
            clock.now(context),
        );
        return Ok(());
    }
    let scan = matching(dependency, Unreadable::Skip)?;
    if let Some(found) = scan.found.into_iter().next() {
        remember(
            states,
            dependency.name,
            "adopted",
            &found,
            clock.now(context),
        );
        return Ok(());
    }
    states[dependency.name]["wrapperSince"] = Value::Null;
    let gate_path = context
        .resolve_path(
            RuntimeArea::Data,
            "lifecycle/lifecycle.lock",
            PathIntent::WriteFile,
        )
        .map_err(str::to_string)?;
    let desired_gate = lifecycle::lock_with_wait(&gate_path, Duration::from_secs(5))?;
    if !same_desired(context, desired) {
        return Err("desired state no longer permits dependency startup".into());
    }
    // Listener ownership can change while acquiring the desired-state gate.
    if let Some(found) = holder(dependency)? {
        remember(
            states,
            dependency.name,
            "adopted",
            &found,
            clock.now(context),
        );
        return publish(context, states);
    }
    let log = |suffix: &str| -> Result<std::fs::File, String> {
        let path = context
            .resolve_path(
                RuntimeArea::Data,
                &format!("logs/dependency-{}.{suffix}.log", dependency.name),
                PathIntent::WriteFile,
            )
            .map_err(str::to_string)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|_| "dependency log is unavailable".into())
    };
    let mut command = crate::subprocess::command_without_console(crate::subprocess::external_path(
        &dependency.program,
    )?);
    if let Some(args) = dependency.pinned_arguments() {
        command.args(args);
    } else {
        command.arg(crate::subprocess::external_path(dependency.script()?)?);
    }
    command
        .current_dir(crate::subprocess::external_path(&dependency.cwd)?)
        .stdin(Stdio::null())
        .stdout(log("out")?)
        .stderr(log("err")?);
    if dependency.relay.is_some() {
        // Upstream output may contain keys or login data. Only HER lifecycle metadata is retained.
        command.stdout(Stdio::null()).stderr(Stdio::null());
    } else if dependency.autoload_hook {
        command.env("SNOWLUMA_HOOK_AUTOLOAD", "1");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A dependency has its own session, never the task executor's kill-on-close group.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let mut child = command.spawn().map_err(|e| {
        failed(states, dependency.name, clock.now(context));
        format!("{} could not start: {}", dependency.name, e.kind())
    })?;
    let found = identity::identity_of(child.id());
    // Retain/reap only our child; dropping the supervisor does not kill dependencies.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let found = found?.ok_or_else(|| {
        failed(states, dependency.name, clock.now(context));
        "started dependency exited before identity could be recorded".to_string()
    })?;
    remember(
        states,
        dependency.name,
        "started",
        &found,
        clock.now(context),
    );
    publish(context, states)?;
    drop(desired_gate);
    Ok(())
}

fn listening(dependency: &Dependency) -> Result<bool, String> {
    let timeout = Duration::from_millis(if cfg!(windows) { 5_000 } else { 500 });
    match std::net::TcpStream::connect_timeout(&dependency.endpoint, timeout) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => Ok(false),
        Err(_) => Err(format!(
            "{}: selected port observation is unknown; no process changed",
            dependency.name
        )),
    }
}

enum PortHealth {
    Ready,
    TcpRefusal,
    ProbeFailed(Option<String>),
}

fn check_port(states: &mut Value, dependency: &Dependency) -> Result<PortHealth, String> {
    if let Some(settings) = &dependency.relay {
        return classify_relay_probe(
            states,
            settings.probe(dependency.endpoint, Instant::now() + RELAY_PROBE_BUDGET),
        );
    }
    if let Some(settings) = &dependency.voice {
        return classify_voice_probe(
            states,
            settings.probe(dependency.endpoint, Instant::now() + VOICE_PROBE_BUDGET),
        );
    }
    listening(dependency).map(|listening| {
        if listening {
            PortHealth::Ready
        } else {
            PortHealth::TcpRefusal
        }
    })
}

fn classify_probe(
    states: &mut Value,
    name: &str,
    failure_field: &str,
    result: Result<(), ProbeError>,
) -> Result<PortHealth, String> {
    let state = &mut states[name];
    match result {
        Ok(()) => {
            state[failure_field] = Value::Null;
            Ok(PortHealth::Ready)
        }
        Err(ProbeError::Connect(
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut,
        )) => Ok(PortHealth::TcpRefusal),
        Err(ProbeError::Connect(_)) => {
            Err(format!("{name}: selected port observation is unknown; no process changed"))
        }
        Err(ProbeError::Request(reason)) => {
            let failures = state[failure_field]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1)
                .min(RELAY_PROBE_FAILURE_THRESHOLD);
            state[failure_field] = json!(failures);
            Ok(PortHealth::ProbeFailed(
                (failures >= RELAY_PROBE_FAILURE_THRESHOLD).then_some(reason),
            ))
        }
    }
}

fn classify_relay_probe(
    states: &mut Value,
    result: Result<(), ProbeError>,
) -> Result<PortHealth, String> {
    classify_probe(states, "relay", "relayProbeFailures", result)
}

fn classify_voice_probe(
    states: &mut Value,
    result: Result<(), ProbeError>,
) -> Result<PortHealth, String> {
    classify_probe(states, "voice", "voiceProbeFailures", result)
}

// Only the dependency worker holding the launch gate reads or writes this file.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct RelayRefusals {
    observation: Option<Value>,
    notices: Vec<Value>,
}

impl RelayRefusals {
    fn read(context: &RuntimeContext) -> Result<Self, String> {
        match context
            .read_optional_text(RuntimeArea::Data, RELAY_REFUSAL)
            .map_err(str::to_string)?
        {
            Some(text) => {
                serde_json::from_str(&text).map_err(|_| "invalid pending relay refusal".into())
            }
            None => Ok(Self::default()),
        }
    }

    fn save(&self, context: &RuntimeContext) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        context.write_atomic(RuntimeArea::Data, RELAY_REFUSAL, &bytes)
    }

    // Delivery is independent of the lifecycle gate. A busy gate can delay publication of
    // the dependency snapshot without discarding a completed send or a known pre-send refusal.
    fn deliver(&mut self, context: &RuntimeContext, cfg: &Value) {
        if let Err(error) = self.try_deliver(context, cfg) {
            crate::safe_eprintln!("[dependencies] pending relay refusal: {error}");
        }
    }

    fn try_deliver(&mut self, context: &RuntimeContext, cfg: &Value) -> Result<(), String> {
        let mut index = 0;
        let mut gateway_available = true;
        while index < self.notices.len() {
            let mut notice = self.notices[index].clone();
            let mut save = |next: &Value| -> Result<(), String> {
                self.notices[index] = next.clone();
                self.save(context)
            };
            log_relay_notice(context, &mut notice, &mut save)?;
            if gateway_available {
                deliver_notice(context, cfg, &mut notice, save)?;
            }
            if notice["status"] == "pending" {
                gateway_available = false;
                index += 1;
            } else {
                self.notices.remove(index);
                self.save(context)?;
            }
        }
        Ok(())
    }
}

// The launch gate serializes this write-ahead record. A busy lifecycle gate or a new
// desired revision can postpone its transfer to the dependency snapshot.
fn stage_relay_refusal(
    context: &RuntimeContext,
    states: &mut Value,
    reason: &str,
    now: i64,
) -> Result<bool, String> {
    let relay = &mut states["relay"];
    if relay["fingerprint"] == reason {
        relay["state"] = json!("refused");
        relay["reason"] = json!(reason);
        return Ok(false);
    }
    dependency_pause(context, "relay", "after-failed-probe")?;
    let pending = json!({"state":"refused", "reason":reason, "identity":relay["identity"],
        "refusalSince":relay["refusalSince"], "timerAt":now});
    let mut refusals = RelayRefusals::read(context)?;
    refusals.observation = Some(pending);
    refusals
        .notices
        .push(json!({"state":"refused", "reason":reason, "status":"pending", "key":"relay"}));
    refusals.save(context)?;
    Ok(true)
}

// Only parity fixtures can pause reconciliation to synchronize with a disposable dependency.
fn dependency_pause(context: &RuntimeContext, name: &str, stage: &str) -> Result<(), String> {
    #[cfg(feature = "parity-clock")]
    if std::env::var_os("HER_TEST_DEPENDENCY_CLOCK").is_some() {
        let point = format!("{name} {stage}");
        let control = "lifecycle/dependency-reconcile-pause";
        let paused = || {
            context
                .read_optional_text(RuntimeArea::Data, control)
                .map_err(str::to_string)
                .map(|value| value.as_deref() == Some(point.as_str()))
        };
        if paused()? {
            context.write_atomic(
                RuntimeArea::Data,
                "lifecycle/dependency-reconcile-reached",
                point.as_bytes(),
            )?;
            let deadline = Instant::now() + Duration::from_secs(30);
            while paused()? {
                if Instant::now() >= deadline {
                    return Err("dependency reconcile fixture pause timed out".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let _ = (context, name, stage);
    Ok(())
}

fn stop_hung(
    context: &RuntimeContext,
    dependency: &Dependency,
    found: &ProcessIdentity,
    states: &mut Value,
    clock: &Clock,
    desired: &lifecycle::DesiredRead,
) -> Result<bool, String> {
    let path = context
        .resolve_path(
            RuntimeArea::Data,
            "lifecycle/lifecycle.lock",
            PathIntent::WriteFile,
        )
        .map_err(str::to_string)?;
    let _desired_gate = lifecycle::lock_with_wait(&path, Duration::from_secs(5))?;
    if !same_desired(context, desired) {
        return Ok(false);
    }
    if holder(dependency)?.is_some_and(|owner| !identity::same_identity(&owner, found)) {
        return Err(format!(
            "{} listener changed before hang recovery; left alone",
            dependency.name
        ));
    }
    let inspected = inspected(found.pid, dependency)?;
    if !identity::same_identity(&inspected, found) {
        return Err(format!(
            "{} identity changed before hang recovery; left alone",
            dependency.name
        ));
    }
    // Only refusal of the configured address authorizes a stop. A listening relay or voice
    // helper also has to answer its HTTP health recheck.
    if listening(dependency)? {
        if let Some(settings) = &dependency.relay {
            let recheck = settings.probe(
                dependency.endpoint,
                Instant::now() + Duration::from_millis(500),
            );
            match classify_relay_probe(states, recheck)? {
                PortHealth::Ready => {}
                PortHealth::ProbeFailed(Some(reason)) => {
                    stage_relay_refusal(context, states, &reason, clock.now(context))?;
                    return Ok(false);
                }
                _ => return Ok(false),
            }
        } else if let Some(settings) = &dependency.voice {
            let recheck = settings.probe(
                dependency.endpoint,
                Instant::now() + Duration::from_millis(500),
            );
            match classify_voice_probe(states, recheck)? {
                PortHealth::Ready => {}
                PortHealth::ProbeFailed(Some(reason)) => {
                    mark_voice_probe_refused(context, states, &reason);
                    return Ok(false);
                }
                _ => return Ok(false),
            }
        }
        healthy(states, dependency.name, clock.now(context));
        return Ok(true);
    }
    match identity::kill_verified(found) {
        identity::KillOutcome::Killed | identity::KillOutcome::Gone => {
            failed(states, dependency.name, clock.now(context));
            states[dependency.name]["reason"] =
                json!("dependency hung: selected port refused for two minutes; waiting to restart");
            Ok(false)
        }
        other => Err(format!(
            "{} hung dependency could not be stopped: {other:?}; no restart",
            dependency.name
        )),
    }
}

/// Caller holds the lifecycle gate and has already validated the stopped revision.
pub(crate) fn stop(context: &RuntimeContext) -> Result<(), String> {
    if !matches!(DesiredStore::new(context.data_dir().join("lifecycle")).read(), lifecycle::DesiredRead::Present(record) if record.state == lifecycle::DesiredState::Stopped)
    {
        return Err("explicit stopped desired state is required for dependency stop".into());
    }
    let cfg = context.load_config()?;
    if cfg.get("dependencies").is_none()
        && cfg["tasks"]["start-all"].get("snowLumaDirectory").is_none()
    {
        return Ok(());
    }
    let dependencies = names(&cfg)
        .into_iter()
        .map(|name| configuration(context, &cfg, name))
        .collect::<Result<Vec<_>, String>>()?;
    let mut states = read_states(context)?;
    let mut targets = Vec::new();
    // Inspect both dependencies before terminating either, including non-listeners.
    for dependency in &dependencies {
        let listener = holder(dependency)?;
        let scan = matching(dependency, Unreadable::Refuse)?;
        let mut found = scan.found;
        if let Some(listener) = listener {
            if !found
                .iter()
                .any(|recorded| identity::same_identity(recorded, &listener))
            {
                found.push(listener);
            }
        }
        for instance in found {
            targets.push((dependency, instance));
        }
    }
    for (dependency, instance) in targets {
        match liveness(&instance) {
            identity::Liveness::Gone | identity::Liveness::Mismatch(_) => continue,
            identity::Liveness::Unknown(_) => {
                return Err(format!(
                    "{} cannot inspect elevated or access-restricted dependency; stop refused",
                    dependency.name
                ))
            }
            identity::Liveness::Matches => {}
        }
        let verified = inspected(instance.pid, dependency)?;
        if !identity::same_identity(&verified, &instance) {
            return Err("dependency identity changed before stop".into());
        }
        match identity::kill_verified(&instance) {
            identity::KillOutcome::Killed | identity::KillOutcome::Gone => {}
            other => {
                return Err(format!(
                    "{} dependency stop refused: {other:?}",
                    dependency.name
                ))
            }
        }
        states[dependency.name] = json!({"state":"stopped","identity":instance});
        publish(context, &states)?;
    }
    // An already-dead dependency is intentionally stopped too; do not resume its outage.
    for dependency in &dependencies {
        states[dependency.name] =
            json!({"state":"stopped","identity":states[dependency.name]["identity"].clone()});
    }
    publish(context, &states)
}

/// One supervisor-owned worker reconciles dependency state and persisted restart deadlines.
pub fn start(context: RuntimeContext) {
    upgrades::start(context.clone());
    std::thread::spawn(move || {
        let clock = Clock::new();
        let mut restored = std::collections::BTreeSet::new();
        loop {
            let recovered = match upgrades::apply_pending(&context) {
                Ok(idle) => idle,
                Err(error) => { crate::safe_eprintln!("[dependency-upgrade] {error}"); false }
            };
            if wanted(&context) {
                let blocked = if recovered { Ok(None) } else { upgrades::blocked(&context) };
                if let Ok(blocked) = blocked {
                    reconcile(&context, &clock, &mut restored, blocked);
                }
            } else {
                // Resume by re-adopting survivors and restoring timers from observed time.
                restored.clear();
            }
            std::thread::sleep(Duration::from_millis(if cfg!(feature = "parity-clock") {
                100
            } else {
                1_000
            }));
        }
    });
}

fn reconcile_one(
    context: &RuntimeContext,
    cfg: &Value,
    dependency: &Dependency,
    states: &mut Value,
    clock: &Clock,
    fresh: bool,
    desired: &lifecycle::DesiredRead,
) -> Result<bool, String> {
    let name = dependency.name;
    let now = clock.now(context);
    if states[name]["state"] == "stopped" {
        states[name]["identity"] = Value::Null;
        states[name]["state"] = json!("pending");
    }
    if states[name]["state"] == "backoff" {
        if now
            < states[name]["restartAt"]
                .as_i64()
                .ok_or("dependency restart deadline is invalid")?
        {
            return Ok(false);
        }
        states[name]["identity"] = Value::Null;
        states[name]["state"] = json!("pending");
    } else if let Ok(found) =
        serde_json::from_value::<ProcessIdentity>(states[name]["identity"].clone())
    {
        match liveness(&found) {
            identity::Liveness::Gone | identity::Liveness::Mismatch(_) => {
                failed(states, name, clock.now(context));
                return Ok(false);
            }
            identity::Liveness::Unknown(_) => return Err(format!("{name}: cannot inspect elevated or access-restricted dependency; no process changed")),
            identity::Liveness::Matches => {
                if fresh { states[name]["state"] = json!("adopted"); }
            }
        }
    }
    if let Some(found) = holder(dependency)? {
        if !serde_json::from_value::<ProcessIdentity>(states[name]["identity"].clone())
            .is_ok_and(|recorded| identity::same_identity(&found, &recorded))
        {
            remember(states, name, "adopted", &found, clock.now(context));
        }
    }
    if !states[name]["identity"].is_object() {
        ensure(context, dependency, states, clock, desired)?;
    }
    if !wanted(context) {
        return Ok(false);
    }
    let Ok(found) = serde_json::from_value::<ProcessIdentity>(states[name]["identity"].clone())
    else {
        return Ok(false);
    };
    let verified = inspected(found.pid, dependency)?;
    if !identity::same_identity(&found, &verified) {
        return Err(format!(
            "{name} identity changed during monitoring; left alone"
        ));
    }
    dependency_pause(context, name, "before-probe")?;
    let port = check_port(states, dependency)?;
    if matches!(port, PortHealth::Ready) {
        healthy(states, name, clock.now(context));
        return Ok(true);
    }
    let now = clock.now(context);
    let since = states[name]["refusalSince"].as_i64().unwrap_or(now);
    states[name]["refusalSince"] = json!(since);
    states[name]["healthySince"] = Value::Null;
    let hung = now.saturating_sub(since) >= 120_000;
    if let PortHealth::ProbeFailed(Some(reason)) = &port {
        if name == "relay" {
            if stage_relay_refusal(context, states, reason, now)? && hung {
                // Publish the refusal before the locked recheck can change the state to backoff.
                let previous = states.clone();
                if !checkpoint(context, cfg, states, name, None, desired, &previous)? {
                    return Ok(false);
                }
                RelayRefusals::read(context)?.deliver(context, cfg);
            }
        } else if name == "voice" {
            mark_voice_probe_refused(context, states, reason);
        }
    }
    if hung {
        dependency_pause(context, name, "before-stop-lock")?;
        return stop_hung(context, dependency, &found, states, clock, desired);
    }
    if matches!(port, PortHealth::ProbeFailed(_)) {
        return Ok(false);
    }
    if states[name]["ready"] != true
        && now.saturating_sub(states[name]["startedAt"].as_i64().unwrap_or(now)) >= 90_000
    {
        states[name]["state"] = json!("refused");
        states[name]["reason"] = json!(format!(
            "{name} did not listen within 90 seconds; left running"
        ));
    }
    Ok(false)
}

fn mark_voice_probe_refused(context: &RuntimeContext, states: &mut Value, reason: &str) {
    states["voice"]["state"] = json!("refused");
    states["voice"]["reason"] = json!(reason);
    log_refusal(context, "voice", reason);
}

// Persist outage notices before attempting delivery through the recovering gateway.
fn checkpoint(
    context: &RuntimeContext,
    cfg: &Value,
    states: &mut Value,
    name: &str,
    error: Option<&str>,
    desired: &lifecycle::DesiredRead,
    previous: &Value,
) -> Result<bool, String> {
    let path = context
        .resolve_path(
            RuntimeArea::Data,
            "lifecycle/lifecycle.lock",
            PathIntent::WriteFile,
        )
        .map_err(str::to_string)?;
    let _desired_gate = lifecycle::lock_with_wait(&path, Duration::from_secs(5))?;
    // A stop may have published newer dependency state after this pass read it.
    if !same_desired(context, desired) {
        return Ok(false);
    }
    let mut refusals = if name == "relay" {
        RelayRefusals::read(context)?
    } else {
        RelayRefusals::default()
    };
    let observation = refusals.observation.take();
    if let Some(record) = &observation {
        let relay = &mut states["relay"];
        relay["pendingProbeRefusal"] = json!({"state":record["state"], "reason":record["reason"]});
        relay["fingerprint"] = record["reason"].clone();
        if relay["identity"] == record["identity"]
            && !matches!(relay["state"].as_str(), Some("backoff" | "stopped"))
        {
            for field in ["state", "reason", "refusalSince", "timerAt"] {
                relay[field] = record[field].clone();
            }
            relay["relayProbeFailures"] = json!(RELAY_PROBE_FAILURE_THRESHOLD);
            relay["healthySince"] = Value::Null;
        }
    } else if name == "relay" && refusals.notices.is_empty() {
        if let Some(relay) = states["relay"].as_object_mut() {
            relay.remove("pendingProbeRefusal");
        }
    }
    let mut pending_created = false;
    let notice = if states[name]["state"] == "backoff" {
        if states[name]["failures"]
            .as_array()
            .is_some_and(|times| times.len() >= 3)
            && states[name]["outageAlerted"] != true
        {
            states[name]["outageAlerted"] = json!(true);
            let first = states[name]["failures"][0].as_i64().unwrap_or(0);
            states[name]["outageNotice"] = json!({
                "key": format!("{name}-outage-{first}"),
                "reason": format!("{name} failed 3 times within 10 minutes; retrying with restart backoff"),
                "status": "pending"
            });
            pending_created = true;
            None
        } else {
            None
        }
    } else if let Some(reason) = error.filter(|_| observation.is_none()) {
        states[name]["state"] = json!("refused");
        states[name]["reason"] = json!(reason);
        states[name]["healthySince"] = Value::Null;
        states[name]["refusalSince"] = Value::Null;
        // Independent of the alert fingerprint, which an earlier build may already have persisted.
        log_refusal(context, name, reason);
        if states[name]["fingerprint"] != reason {
            states[name]["fingerprint"] = json!(reason);
            Some((name.to_string(), reason.to_string()))
        } else {
            None
        }
    } else {
        None
    };
    if states[name]["state"] != "refused" {
        // The refusal episode is over: a later refusal, even for the same reason, logs again.
        forget_refusals(name);
    }
    if states != previous {
        publish(context, states)?;
    }
    if observation.is_some() {
        refusals.save(context)?;
    }
    if pending_created {
        record_notice(
            context,
            &states[name]["outageNotice"],
            crate::run_record::Outcome::Failed,
            "pending administrator notice; awaiting SnowLuma",
        );
    }
    if states[name]["outageNotice"]["status"] == "pending" {
        let mut outage = states[name]["outageNotice"].clone();
        deliver_notice(context, cfg, &mut outage, |notice| {
            states[name]["outageNotice"] = notice.clone();
            publish(context, states)
        })?;
    }
    if let Some((key, reason)) = notice {
        alert(context, cfg, &key, &reason);
    }
    Ok(true)
}

fn record_notice(
    context: &RuntimeContext,
    notice: &Value,
    outcome: crate::run_record::Outcome,
    delivery: &str,
) {
    crate::recovery_log::record(
        context,
        crate::run_record::Trigger::Timer,
        crate::run_record::Component::Alert,
        &format!("dependency-{}", notice["key"].as_str().unwrap_or("outage")),
        outcome,
        &format!(
            "{}; {delivery}",
            notice["reason"].as_str().unwrap_or("dependency outage")
        ),
    );
}

fn deliver_notice(
    context: &RuntimeContext,
    cfg: &Value,
    notice: &mut Value,
    mut save: impl FnMut(&Value) -> Result<(), String>,
) -> Result<(), String> {
    if notice["status"] != "pending" {
        // An interrupted attempt has an unknown outcome and must never be repeated.
        return Ok(());
    }
    let Some(owner) = crate::admin_alert::owner_id(cfg) else {
        return Ok(());
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    if !crate::dependency_watch::probe_status(context, cfg, Some(deadline))
        .is_ok_and(|body| body["status"] == "ok" && body["data"]["online"] == true)
    {
        return Ok(());
    }
    let ob = crate::console::media_onebot(context, cfg)?;
    let key = notice["key"].as_str().ok_or("invalid outage notice")?;
    let scope = context.runtime_root().to_string_lossy();
    if !crate::admin_alert::admit_notice(
        context,
        cfg,
        &scope,
        &format!("dependency-{key}"),
        crate::parity_clock::now_ms(),
    )
    .is_send()
    {
        return Ok(());
    }
    let reason = notice["reason"].as_str().ok_or("invalid outage notice")?;
    let body =
        crate::admin_alert::prepare_body(reason, |text| crate::activity::redact(context, text));
    // A replacement after this checkpoint cannot distinguish an unsent request from a lost reply.
    notice["status"] = json!("attempting");
    save(notice)?;
    let (status, outcome, detail) =
        match ob.send_one_outcome(&crate::onebot::Target::Private(owner), &body, None, None) {
            Ok(_) => (
                "sent",
                crate::run_record::Outcome::Ok,
                "sent to the administrator",
            ),
            Err(crate::onebot::SendError::NotCommitted(_)) => (
                "pending",
                crate::run_record::Outcome::Failed,
                "pre-send refusal; awaiting retry",
            ),
            Err(crate::onebot::SendError::Unknown(_)) => (
                "unknown",
                crate::run_record::Outcome::Unknown,
                "delivery outcome unknown; never retried",
            ),
        };
    notice["status"] = json!(status);
    save(notice)?;
    record_notice(context, notice, outcome, detail);
    Ok(())
}

// Persist the append offset first. After an interrupted acknowledgment only the tail
// from that offset can contain this receipt, even if the supervisor has been replaced.
fn log_relay_notice(
    context: &RuntimeContext,
    notice: &mut Value,
    mut save: impl FnMut(&Value) -> Result<(), String>,
) -> Result<(), String> {
    if notice["logged"] == true {
        return Ok(());
    }
    use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
    let path = context
        .resolve_path(
            RuntimeArea::Data,
            "logs/dependency-relay.err.log",
            PathIntent::WriteFile,
        )
        .map_err(str::to_string)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(path)
        .map_err(|error| format!("relay refusal log unavailable: {error}"))?;
    if notice["logOffset"].is_null() {
        notice["logOffset"] = json!(file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?);
        notice["logAt"] = json!(crate::parity_clock::now_ms());
        save(notice)?;
    }
    let reason = notice["reason"]
        .as_str()
        .ok_or("missing relay refusal reason")?;
    let line = format!("[{}] refused: {reason}", notice["logAt"]);
    file.seek(SeekFrom::Start(
        notice["logOffset"]
            .as_u64()
            .ok_or("invalid refusal log offset")?,
    ))
    .map_err(|e| e.to_string())?;
    let mut written = false;
    for existing in BufReader::new(&file).lines() {
        if existing.map_err(|e| e.to_string())? == line {
            written = true;
            break;
        }
    }
    if !written {
        writeln!(file, "{line}").map_err(|e| e.to_string())?;
        file.sync_data().map_err(|e| e.to_string())?;
        crate::safe_eprintln!("[dependencies] {reason}");
    }
    notice["logged"] = json!(true);
    save(notice)?;
    Ok(())
}

/// Read-only delivery diagnostics for the shared health verdict. Notices do not change health.
pub(crate) fn outage_notices(context: &RuntimeContext) -> Vec<Value> {
    let Ok(states) = read_states(context) else {
        return Vec::new();
    };
    ["snowluma", "relay", "voice"]
        .into_iter()
        .filter_map(|name| {
            let mut notice = states[name]["outageNotice"].as_object()?.clone();
            notice.insert("dependency".into(), json!(name));
            if notice
                .get("status")
                .is_some_and(|status| status == "attempting")
            {
                notice.insert("status".into(), json!("unknown"));
            }
            Some(Value::Object(notice))
        })
        .collect()
}

fn reconcile(
    context: &RuntimeContext,
    clock: &Clock,
    restored: &mut std::collections::BTreeSet<&'static str>,
    blocked: Option<&str>,
) {
    let desired = DesiredStore::new(context.data_dir().join("lifecycle")).read();
    let Ok(cfg) = context.load_config() else {
        return;
    };
    let mut states = match read_states(context) {
        Ok(states) => states,
        Err(reason) => {
            crate::safe_eprintln!("[dependencies] {reason}");
            return;
        }
    };
    let result = (|| {
        if cfg.get("dependencies").is_none()
            && cfg["tasks"]["start-all"].get("snowLumaDirectory").is_none()
        {
            return Ok(());
        }
        let _launch_gate = match os::launch_gate(context) {
            Ok(gate) => gate,
            Err(err) => {
                // An active dependency upgrade holds launch_gate under update-restore.lock;
                // yield quietly instead of publishing a spurious configuration refusal.
                let update_restore_lock = context.data_dir().join("locks/update-restore.lock");
                if blocked.is_some()
                    || upgrades::blocked(context).ok().flatten().is_some()
                    || crate::release_store::gate_contended(&update_restore_lock)
                {
                    return Ok(());
                }
                return Err(err);
            }
        };
        let mut refusals = RelayRefusals::read(context)?;
        refusals.deliver(context, &cfg);
        // Replay a contended threshold before another observation or a backoff transition.
        if refusals.observation.is_some() {
            let previous = states.clone();
            if !checkpoint(
                context,
                &cfg,
                &mut states,
                "relay",
                None,
                &desired,
                &previous,
            )? {
                return Ok(());
            }
        }
        let mut predecessors_ready = true;
        // Anchor timer restoration for every dependency to one shared pass timestamp so a
        // fixture clock advance right after an earlier dependency's checkpoint cannot skew later ones.
        let pass_now = clock.now(context);
        for name in names(&cfg) {
            if blocked == Some(name) { continue; }
            if !same_desired(context, &desired) {
                break;
            }
            // Startup is ordered; established dependencies continue healing independently.
            if !predecessors_ready
                && !states[name]["identity"].is_object()
                && states[name]["restartStep"].as_u64().unwrap_or(0) == 0
            {
                continue;
            }
            let previous = states.clone();
            let fresh = !restored.contains(name);
            if fresh {
                restore_timers(&mut states, name, pass_now);
            }
            let ready =
                prepare(context, &cfg, name, &mut states).and_then(|dependency| match dependency {
                    Some(dependency) => reconcile_one(
                        context,
                        &cfg,
                        &dependency,
                        &mut states,
                        clock,
                        fresh,
                        &desired,
                    ),
                    None => Ok(false),
                });
            if ready.is_err()
                && states[name]["state"] != "backoff"
                && serde_json::from_value::<ProcessIdentity>(states[name]["identity"].clone())
                    .is_ok_and(|found| {
                        matches!(
                            liveness(&found),
                            identity::Liveness::Gone | identity::Liveness::Mismatch(_)
                        )
                    })
            {
                failed(&mut states, name, clock.now(context));
            }
            states[name]["timerAt"] = json!(clock.now(context));
            if !checkpoint(
                context,
                &cfg,
                &mut states,
                name,
                ready.as_ref().err().map(String::as_str),
                &desired,
                &previous,
            )? {
                break;
            }
            restored.insert(name);
            predecessors_ready &= matches!(ready, Ok(true));
        }
        Ok::<_, String>(())
    })();
    if let Err(reason) = result {
        // A failed checkpoint may have changed only the in-memory snapshot.
        let Ok(mut states) = read_states(context) else {
            return;
        };
        let previous = states.clone();
        if let Err(error) = checkpoint(
            context,
            &cfg,
            &mut states,
            "configuration",
            Some(&reason),
            &desired,
            &previous,
        ) {
            crate::safe_eprintln!("[dependencies] {error}");
        }
    }
}

/// Reasons already written to a dependency's err log during its current refusal episode. They are
/// kept until the dependency leaves the refused state, so no reason logs twice within an episode.
static LOGGED_REFUSALS: std::sync::Mutex<std::collections::BTreeMap<String, Vec<String>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn dependency_log(
    context: &RuntimeContext,
    stem: &str,
    suffix: &str,
) -> Result<std::fs::File, String> {
    let path = context
        .resolve_path(
            RuntimeArea::Data,
            &format!("logs/dependency-{stem}.{suffix}.log"),
            PathIntent::WriteFile,
        )
        .map_err(str::to_string)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|_| "dependency log is unavailable".into())
}

/// A refused start never spawns the dependency, so its own log would otherwise not exist. Each
/// refusal episode appends one line per distinct reason, not one per reconcile pass. A reason is
/// remembered only after its line was written, so a failed write is retried on the next pass.
fn log_refusal(context: &RuntimeContext, name: &str, reason: &str) {
    use std::io::Write;
    let logged = |map: &std::collections::BTreeMap<String, Vec<String>>| {
        map.get(name)
            .is_some_and(|reasons| reasons.iter().any(|seen| seen == reason))
    };
    if logged(&LOGGED_REFUSALS.lock().unwrap_or_else(|p| p.into_inner())) {
        return;
    }
    let line = format!("[{}] refused: {reason}\n", crate::parity_clock::now_ms());
    match dependency_log(context, name, "err")
        .and_then(|mut file| file.write_all(line.as_bytes()).map_err(|e| e.to_string()))
    {
        Ok(()) => {
            let mut map = LOGGED_REFUSALS.lock().unwrap_or_else(|p| p.into_inner());
            map.entry(name.to_string())
                .or_default()
                .push(reason.to_string());
        }
        Err(error) => {
            crate::safe_eprintln!("[dependencies] refusal of {name} could not be logged: {error}");
        }
    }
}

fn forget_refusals(name: &str) {
    LOGGED_REFUSALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(name);
}

fn alert(context: &RuntimeContext, cfg: &Value, name: &str, reason: &str) {
    crate::safe_eprintln!("[dependencies] {reason}");
    crate::admin_alert::notify_notice(context, cfg, reason, &format!("dependency-{name}"));
    crate::recovery_log::record(
        context,
        crate::run_record::Trigger::Timer,
        crate::run_record::Component::Process,
        &format!("dependency-{name}"),
        crate::run_record::Outcome::Failed,
        reason,
    );
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    pub fn processes() -> Result<Vec<Entry>, String> {
        use windows_sys::Win32::Foundation::{GetLastError, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err("dependency process table is unavailable".into());
        }
        let result = (|| {
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut next = unsafe { Process32FirstW(snapshot, &mut entry) };
            let mut entries = Vec::new();
            while next != 0 {
                let length = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                entries.push(Entry {
                    pid: entry.th32ProcessID,
                    parent: entry.th32ParentProcessID,
                    name: String::from_utf16_lossy(&entry.szExeFile[..length]),
                });
                next = unsafe { Process32NextW(snapshot, &mut entry) };
            }
            if unsafe { GetLastError() } != 18 {
                return Err("dependency process table is incomplete".into());
            }
            Ok(entries)
        })();
        unsafe {
            CloseHandle(snapshot);
        }
        result
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            table: *mut c_void,
            size: *mut u32,
            order: i32,
            family: u32,
            class: u32,
            reserved: u32,
        ) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attributes: *const c_void, owner: i32, name: *const u16) -> HANDLE;
        fn ReleaseMutex(handle: HANDLE) -> i32;
        fn WaitForSingleObject(handle: HANDLE, timeout: u32) -> u32;
    }
    pub struct Gate(HANDLE);
    impl Drop for Gate {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
    pub fn launch_gate(context: &RuntimeContext) -> Result<Gate, String> {
        use sha2::{Digest, Sha256};
        let root = crate::subprocess::external_path(context.runtime_root())?
        .replace('/', "\\")
        .to_lowercase();
        let hash = format!("{:x}", Sha256::digest(root.as_bytes())).to_uppercase();
        let name: Vec<u16> = format!("Global\\QQBot-StartAll-{hash}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // The established per-runtime name also serializes competing supervisor instances.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err("dependency launch mutex is unavailable".into());
        }
        match unsafe { WaitForSingleObject(handle, 0) } {
            0 | 128 => Ok(Gate(handle)),
            _ => {
                unsafe {
                    CloseHandle(handle);
                }
                Err("a start operation for this runtime is already running".into())
            }
        }
    }
    pub fn listeners(port: u16) -> Result<Vec<u32>, String> {
        let mut pids = std::collections::BTreeSet::new();
        for (family, stride, port_offset, pid_offset) in
            [(2, 24usize, 8usize, 20usize), (23, 56, 20, 52)]
        {
            let mut size = 0;
            let first =
                unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, family, 3, 0) }; // OWNER_PID_LISTENER
            if first != 122 && first != 0 {
                return Err("cannot inspect dependency listener ownership".into());
            }
            let mut table = Vec::<u32>::new();
            let mut complete = false;
            for _ in 0..4 {
                if size > 32 * 1024 * 1024 {
                    break;
                }
                table.resize((size as usize).div_ceil(4), 0);
                let status = unsafe {
                    GetExtendedTcpTable(table.as_mut_ptr() as _, &mut size, 0, family, 3, 0)
                };
                if status == 0 {
                    complete = true;
                    break;
                }
                if status != 122 {
                    break;
                }
            }
            if !complete || table.is_empty() {
                return Err("cannot inspect dependency listener ownership".into());
            }
            let bytes =
                unsafe { std::slice::from_raw_parts(table.as_ptr() as *const u8, table.len() * 4) };
            let count = table[0] as usize;
            if count > (bytes.len().saturating_sub(4)) / stride {
                return Err("dependency listener table is incomplete".into());
            }
            for i in 0..count {
                let row = &bytes[4 + i * stride..4 + (i + 1) * stride];
                let actual = u16::from_be_bytes([row[port_offset], row[port_offset + 1]]);
                if actual == port {
                    pids.insert(u32::from_ne_bytes(
                        row[pid_offset..pid_offset + 4].try_into().unwrap(),
                    ));
                }
            }
        }
        Ok(pids.into_iter().collect())
    }
}

#[cfg(unix)]
mod os {
    use super::*;
    pub fn processes() -> Result<Vec<Entry>, String> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir("/proc")
            .map_err(|_| "dependency process table is unavailable")?
            .flatten()
        {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some(end) = stat.rfind(')') else { continue };
            let Some(parent) = stat[end + 1..]
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
            else {
                continue;
            };
            let name = std::fs::read_link(entry.path().join("exe"))
                .ok()
                .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                .or_else(|| {
                    std::fs::read_to_string(entry.path().join("comm"))
                        .ok()
                        .map(|s| s.trim().to_string())
                })
                .unwrap_or_default();
            entries.push(Entry { pid, parent, name });
        }
        Ok(entries)
    }
    pub fn launch_gate(context: &RuntimeContext) -> Result<std::fs::File, String> {
        let path = context
            .resolve_path(
                RuntimeArea::Data,
                "lifecycle/dependencies.lock",
                PathIntent::WriteFile,
            )
            .map_err(str::to_string)?;
        lifecycle::lock_with_wait(&path, Duration::ZERO)
    }
    fn listening_inodes(port: u16) -> Result<std::collections::BTreeSet<String>, String> {
        let mut inodes = std::collections::BTreeSet::new();
        for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let text = std::fs::read_to_string(file)
                .map_err(|_| "cannot inspect dependency listener ownership")?;
            for row in text.lines().skip(1) {
                let fields: Vec<_> = row.split_whitespace().collect();
                if fields.len() > 9
                    && fields[3] == "0A"
                    && fields[1]
                        .rsplit(':')
                        .next()
                        .and_then(|s| u16::from_str_radix(s, 16).ok())
                        == Some(port)
                {
                    inodes.insert(format!("socket:[{}]", fields[9]));
                }
            }
        }
        Ok(inodes)
    }

    fn listener_owners(inodes: &std::collections::BTreeSet<String>) -> Result<Vec<u32>, String> {
        let mut pids = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir("/proc")
            .map_err(|_| "cannot inspect process table")?
            .flatten()
        {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                if std::fs::read_link(fd.path())
                    .ok()
                    .is_some_and(|p| inodes.contains(&p.to_string_lossy().to_string()))
                {
                    pids.insert(pid);
                }
            }
        }
        Ok(pids.into_iter().collect())
    }

    pub fn listeners(port: u16) -> Result<Vec<u32>, String> {
        listeners_with(port, listener_owners)
    }

    fn listeners_with(
        port: u16,
        owners: impl FnOnce(&std::collections::BTreeSet<String>) -> Result<Vec<u32>, String>,
    ) -> Result<Vec<u32>, String> {
        let inodes = listening_inodes(port)?;
        if inodes.is_empty() {
            return Ok(Vec::new());
        }
        let pids = owners(&inodes)?;
        if pids.is_empty() {
            // The socket may close while /proc is scanned. Only a fresh absence proves
            // the port free; a current or replacement unmapped listener stays unknown.
            if listening_inodes(port)?.is_empty() {
                return Ok(Vec::new());
            }
            return Err("dependency port is taken by an unknown process; left alone".into());
        }
        Ok(pids)
    }

    #[cfg(all(test, target_os = "linux"))]
    mod native_tests {
        use super::*;
        use std::net::TcpListener;

        #[test]
        fn a_listener_that_disappears_during_owner_inspection_is_absent() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let result = listeners_with(port, |inodes| {
                assert!(
                    !inodes.is_empty(),
                    "the real listener must be in the TCP snapshot"
                );
                drop(listener);
                Ok(Vec::new())
            });
            assert_eq!(result.unwrap(), Vec::<u32>::new());
        }

        #[test]
        fn an_unmapped_live_listener_is_still_refused() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(listeners_with(port, |_| Ok(Vec::new())).is_err());
            assert!(!listening_inodes(port).unwrap().is_empty());
        }

        #[test]
        fn a_replaced_listener_without_an_owner_is_still_refused() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut replacement = None;
            let result = listeners_with(address.port(), |_| {
                drop(listener);
                replacement = Some(TcpListener::bind(address).unwrap());
                Ok(Vec::new())
            });
            assert!(result.is_err());
            assert!(!listening_inodes(address.port()).unwrap().is_empty());
        }
    }
}

#[cfg(test)]
mod refusal_log_tests {
    use super::*;

    struct Root(PathBuf);
    impl Root {
        fn new(name: &str) -> Self {
            let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-refusal-log-{name}-{}-{}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            for path in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(path)).unwrap();
            }
            std::fs::write(
                root.join("config/config.json"),
                r#"{"consoleToken":"refusal-log-fixture"}"#,
            )
            .unwrap();
            std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            Self(root)
        }
        fn context(&self) -> RuntimeContext {
            RuntimeContext::from_root(&self.0).unwrap()
        }
        fn log(&self, name: &str) -> PathBuf {
            self.0.join(format!("data/logs/dependency-{name}.err.log"))
        }
        fn lines(&self, name: &str) -> usize {
            std::fs::read_to_string(self.log(name))
                .unwrap_or_default()
                .lines()
                .count()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn refusal_log_keeps_every_reason_for_the_whole_episode() {
        let root = Root::new("episode");
        let context = root.context();
        let name = "unit-episode";
        for number in 0..17 {
            log_refusal(&context, name, &format!("reason {number}"));
        }
        // The first reason again, after sixteen others, is still the same episode.
        log_refusal(&context, name, "reason 0");
        assert_eq!(root.lines(name), 17);
        forget_refusals(name);
        log_refusal(&context, name, "reason 0");
        assert_eq!(root.lines(name), 18);
    }

    #[test]
    fn refusal_log_retries_a_failed_write_on_the_next_pass() {
        let root = Root::new("retry");
        let context = root.context();
        let name = "unit-retry";
        // A directory at the log's path makes the append fail.
        std::fs::create_dir_all(root.log(name)).unwrap();
        log_refusal(&context, name, "unavailable");
        std::fs::remove_dir(root.log(name)).unwrap();
        log_refusal(&context, name, "unavailable");
        assert_eq!(root.lines(name), 1);
    }

    #[test]
    fn names_omits_snowluma_when_gateway_kind_is_onebot11() {
        let ob11 = json!({"gateway": {"kind": "onebot11"}});
        assert_eq!(names(&ob11), Vec::<&str>::new());
        let ob11_with_relay = json!({"gateway": {"kind": "onebot11"}, "dependencies": {"relay": {}}});
        assert_eq!(names(&ob11_with_relay), vec!["relay"]);
        let default_cfg = json!({});
        assert_eq!(names(&default_cfg), vec!["snowluma"]);
    }

    #[test]
    fn voice_configuration_and_distinct_port_validation() {
        let with_all = json!({"dependencies": {"relay": {}, "voice": {}}});
        assert_eq!(names(&with_all), vec!["snowluma", "relay", "voice"]);
        let ob11_voice = json!({"gateway": {"kind": "onebot11"}, "dependencies": {"voice": {}}});
        assert_eq!(names(&ob11_voice), vec!["voice"]);

        let bad_pin = pinned_version(&json!({"dependencies": {"voice": {"version": "^0.1.0"}}}), "voice")
            .unwrap_err();
        assert!(bad_pin.contains("pinned voice version"), "{bad_pin}");

        let root = Root::new("voice-cfg");
        let deps_dir = root.0.join("deps");
        let voice_dir = deps_dir.join("voice/0.1.0");
        let model_dir = voice_dir.join("models");
        std::fs::create_dir_all(&model_dir).unwrap();
        let program = voice_dir.join(if cfg!(windows) { "voice.exe" } else { "voice" });
        std::fs::write(&program, b"stub").unwrap();
        let outside = root.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        let cfg = json!({
            "consoleToken": "voice-cfg-fixture",
            "dependencies": {
                "directory": deps_dir,
                "voice": {
                    "program": program,
                    "arguments": ["--port", "43106"],
                    "workingDirectory": voice_dir,
                    "version": "0.1.0",
                    "modelDirectory": model_dir,
                }
            }
        });

        for (other, port) in [("onebot", 43103u16), ("relay", 43105u16)] {
            let mut deps_json = json!({
                "model": "http://127.0.0.1:43102",
                "onebot": "http://127.0.0.1:43103",
                "relay": "http://127.0.0.1:43105",
                "voice": format!("http://127.0.0.1:{port}"),
            });
            deps_json[other] = json!(format!("http://127.0.0.1:{port}"));
            std::fs::write(root.0.join("dependencies.json"), deps_json.to_string()).unwrap();
            let context = root.context();
            let err = configuration(&context, &cfg, "voice")
                .err()
                .expect("colliding port must be rejected");
            assert_eq!(err, "dependency ports must be distinct");
        }

        std::fs::write(
            root.0.join("dependencies.json"),
            json!({
                "model": "http://127.0.0.1:43102",
                "onebot": "http://127.0.0.1:43103",
                "relay": "http://127.0.0.1:43105",
                "voice": "http://127.0.0.1:43106",
            })
            .to_string(),
        )
        .unwrap();
        let context = root.context();
        let valid = configuration(&context, &cfg, "voice").expect("valid voice config");
        assert_eq!(valid.name, "voice");
        assert_eq!(valid.endpoint.port(), 43106);

        let mut no_model = cfg.clone();
        no_model["dependencies"]["voice"]
            .as_object_mut()
            .unwrap()
            .remove("modelDirectory");
        assert!(configuration(&context, &no_model, "voice").is_ok());

        let mut bad_model = cfg.clone();
        bad_model["dependencies"]["voice"]["modelDirectory"] = json!(outside);
        assert!(configuration(&context, &bad_model, "voice").is_err());

        let mut bad_arg_traversal = cfg.clone();
        bad_arg_traversal["dependencies"]["voice"]["arguments"] = json!(["../secret"]);
        assert!(configuration(&context, &bad_arg_traversal, "voice").is_err());

        let mut bad_arg_url = cfg.clone();
        bad_arg_url["dependencies"]["voice"]["arguments"] = json!(["https://evil.example.com"]);
        assert!(configuration(&context, &bad_arg_url, "voice").is_err());
    }
}
