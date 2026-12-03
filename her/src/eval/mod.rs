//! Local-only offline Eval set CLI (`gauntlet`, `sweep`, `ab`) for Track 11 (#535).
//! Read-only evaluation paths never mutate `--runtime-root` and strictly refuse non-loopback
//! cloud endpoints on real `Eval set` exports.

pub mod ab;
pub mod dream_rsi;
pub mod gauntlet;

use crate::loopback_http::LoopbackEndpoint;
use crate::runtime::{resolve_contained_path, PathIntent};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
usage: her-cli eval gauntlet --runtime-root <root> [--input <file>] [--playbook <file>] [--source-kind synthetic|real] [--endpoint <loopback-url>] [--json]
       her-cli eval sweep --runtime-root <root> [--sweep all|wake|timing|memory] [--seed <u64>] [--json]
       her-cli eval ab list --runtime-root <root> [--json]
       her-cli eval ab create --runtime-root <root> --prompt <text> --a <text> --b <text> [--a-label <label>] [--b-label <label>] [--title <title>] [--seed <u64>] [--json]
       her-cli eval ab vote --runtime-root <root> --session <id> --vote <left|right|tie> [--json]
       her-cli eval ab reveal --runtime-root <root> --session <id> [--json]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalEndpoint {
    pub endpoint: LoopbackEndpoint,
    pub path: String,
}

/// Validates that an endpoint is strictly `http://<loopback-ip>:<non-zero-port>[/<clean-path>]`.
/// Uses `runtime::is_loopback_http_endpoint` and refuses `https://`, hostnames, credentials,
/// queries, fragments, or non-loopback IP addresses.
pub(crate) fn validate_local_endpoint(raw: &str) -> Result<LocalEndpoint, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed != raw
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err("refused invalid or non-loopback endpoint (zero cloud egress policy)".to_string());
    }
    let Some(after_scheme) = raw.strip_prefix("http://") else {
        return Err("refused non-http/https cloud endpoint (loopback http:// only)".to_string());
    };
    let (authority, path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    if authority.is_empty() || authority.contains('?') || authority.contains('#') {
        return Err("refused malformed endpoint authority".to_string());
    }
    let origin = format!("http://{authority}");
    if !crate::runtime::is_loopback_http_endpoint(&origin) {
        return Err(
            "refused non-loopback endpoint (zero cloud egress: literal loopback IP only)"
                .to_string(),
        );
    }
    let endpoint = LoopbackEndpoint::parse(&origin)?;
    if path.contains('?') || path.contains('#') || path.contains("//") {
        return Err("refused endpoint path with query, fragment, or empty segments".to_string());
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return Err("refused endpoint path with encoded separators".to_string());
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("refused endpoint path with dot segments".to_string());
    }
    Ok(LocalEndpoint {
        endpoint,
        path: path.to_string(),
    })
}

/// Validates `--runtime-root` read-only without constructing `RuntimeContext` or creating locks.
pub(crate) fn validate_eval_root(root: &Path) -> Result<PathBuf, String> {
    if !root.is_absolute() {
        return Err("eval runtime root must be an absolute path".to_string());
    }
    crate::install_root::check_runtime(root, false)
        .map_err(|_| "eval runtime selection refused (production root is protected)".to_string())?;
    let meta =
        fs::symlink_metadata(root).map_err(|_| "eval runtime root is unavailable".to_string())?;
    if !meta.is_dir() || crate::guarded_file::is_link(&meta) {
        return Err("eval runtime root is unavailable".to_string());
    }
    let canonical =
        fs::canonicalize(root).map_err(|_| "eval runtime root is unavailable".to_string())?;
    crate::install_root::check_runtime(&canonical, false)
        .map_err(|_| "eval runtime selection refused (production root is protected)".to_string())?;
    Ok(canonical)
}

/// Opens a SQLite database under `root/area/db_name` strictly read-only without creating sidecars.
pub(crate) fn open_sqlite_readonly(
    root: &Path,
    area: &str,
    db_name: &str,
) -> Result<Option<Connection>, String> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = format!("{db_name}{suffix}");
        resolve_contained_path(root, area, &sidecar, PathIntent::ReadOptionalFile)
            .map_err(|_| format!("unreadable database sidecar: {sidecar}"))?;
    }
    let path = resolve_contained_path(root, area, db_name, PathIntent::ReadOptionalFile)
        .map_err(|_| format!("unreadable database path: {db_name}"))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !crate::guarded_file::is_link(&meta) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(format!("database path is unavailable: {db_name}")),
    }
    let wal_path = path.with_file_name(format!("{db_name}-wal"));
    let shm_path = path.with_file_name(format!("{db_name}-shm"));
    let wal_active = matches!(fs::symlink_metadata(&wal_path), Ok(m) if m.len() > 0)
        || fs::symlink_metadata(&shm_path).is_ok();
    let conn = if !wal_active {
        if let Some(raw) = path.to_str() {
            let escaped = raw
                .replace('%', "%25")
                .replace('#', "%23")
                .replace('?', "%3F")
                .replace('\\', "/");
            let uri = if escaped.starts_with('/') {
                format!("file://{escaped}?mode=ro&immutable=1")
            } else {
                format!("file:///{escaped}?mode=ro&immutable=1")
            };
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW
                    | OpenFlags::SQLITE_OPEN_URI,
            )
        } else {
            Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        }
    } else {
        Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    }
    .map_err(|_| format!("cannot open {db_name} read-only"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    Ok(Some(conn))
}

pub(crate) fn read_optional_json_at(
    root: &Path,
    area: &str,
    relative: &str,
) -> Result<Option<serde_json::Value>, String> {
    let path = resolve_contained_path(root, area, relative, PathIntent::ReadOptionalFile)
        .map_err(|_| format!("unreadable path: {relative}"))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !crate::guarded_file::is_link(&meta) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(format!("unreadable file: {relative}")),
    }
    let text = fs::read_to_string(&path).map_err(|_| format!("failed to read {relative}"))?;
    let val = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        .map_err(|_| format!("invalid JSON in {relative}"))?;
    Ok(Some(val))
}

pub fn run_cli(args: &[String]) -> i32 {
    let Some(subcommand) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let rest = &args[1..];
    match subcommand {
        "gauntlet" => gauntlet::run_cli(rest),
        "sweep" => dream_rsi::run_cli(rest),
        "ab" => ab::run_cli(rest),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}
