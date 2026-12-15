//! Local-only offline Eval set CLI (`gauntlet`, `sweep`, `ab`) for Track 11 (#535).
//! Read-only evaluation paths never mutate `--runtime-root` and strictly refuse non-loopback
//! cloud endpoints on real `Eval set` exports.

pub mod ab;
pub mod dream_rsi;
pub mod gauntlet;
pub mod shadow;

use crate::runtime::{resolve_contained_path, PathIntent};
use std::fs;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
usage: her-cli eval gauntlet --runtime-root <root> [--input <file>] [--playbook <file>] [--source-kind synthetic|real] [--endpoint <loopback-url>] [--json]
       her-cli eval sweep --runtime-root <root> [--sweep all|wake|timing|memory] [--seed <u64>] [--json]
       her-cli eval ab list --runtime-root <root> [--json]
       her-cli eval ab create --runtime-root <root> --prompt <text> --a <text> --b <text> [--a-label <label>] [--b-label <label>] [--title <title>] [--seed <u64>] [--json]
       her-cli eval ab vote --runtime-root <root> --session <id> --vote <left|right|tie> [--json]
       her-cli eval ab reveal --runtime-root <root> --session <id> [--json]
       her-cli eval shadow --runtime-root <root> --history <file.jsonl> [--persona <file.json>] [--thresholds <file.json>] [--turns <N=200>] [--private-target <N=80>] [--group-target <N=120>] [--spot-check-out <file.json>] [--paired --gold-labels <file.json> [--provenance <synthetic|private>] [--synthetic-fixture-embeddings <file.json>] [--replay-id <id>]] [--json]";

/// Validates that an endpoint is strictly `http://` loopback (`127.0.0.1`, `[::1]`, or `localhost`
/// with explicit non-zero port and clean path) using `local_egress::ensure_loopback_only_endpoint`.
pub(crate) fn validate_local_endpoint(raw: &str) -> Result<String, String> {
    crate::local_egress::ensure_loopback_only_endpoint(raw)?;
    Ok(raw.to_string())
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

pub(crate) fn load_effective_config_readonly(root: &Path) -> Result<serde_json::Value, String> {
    let mut doc = read_optional_json_at(root, "config", "config.json")?
        .unwrap_or_else(|| serde_json::json!({}));
    if !doc.is_object() {
        return Err("config.json must be a JSON object".to_string());
    }
    if let Some(conn) = crate::memory::open_sqlite_read_only(root, "data", "settings.db")? {
        if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM settings") {
            let mut pairs = Vec::new();
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for row in rows.flatten() {
                    let Some(setting) = crate::settings::find(&row.0).filter(|s| !s.secret) else {
                        continue;
                    };
                    if let Some(val) =
                        serde_json::from_str::<serde_json::Value>(&row.1)
                            .ok()
                            .and_then(|v| {
                                setting.normalize(&v).or_else(|| {
                                    (v.is_null() && setting.default_value().is_null())
                                        .then_some(serde_json::Value::Null)
                                })
                            })
                    {
                        pairs.push((setting, val));
                    }
                }
            }
            crate::settings::overlay_values(&mut doc, &pairs);
        }
    }
    Ok(doc)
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
        "shadow" => shadow::run_cli(rest),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}
