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
       her-cli eval shadow --synthetic-score-checks --json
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
    let binding = settings_binding(root)?;
    crate::backup::with_offline_settings(root, |db| {
        let Some(conn) = db else {
            return crate::settings::verify_archive_store(&doc, binding.as_deref(), None);
        };
        if !crate::settings::check_store_schema(conn)? {
            return Err("offline settings store has no schema".into());
        }
        crate::settings::verify_archive_store(&doc, binding.as_deref(), Some(conn))?;

        // Production can recover a refused value from audit or the file. An
        // offline comparison must instead reject a partial or substituted view.
        validate_offline_rows(conn)?;
        let values = crate::settings::read_archive_values(conn)?;
        crate::settings::overlay_policy_checked(&mut doc, &values)?;
        if values
            .iter()
            .any(|(setting, value)| doc.pointer(setting.pointer) != Some(value))
        {
            return Err("config.json cannot hold the offline settings overlay".into());
        }
        Ok(())
    })?;
    Ok(doc)
}

fn settings_binding(root: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let error = "offline settings binding is unreadable";
    let path = resolve_contained_path(
        root,
        "data",
        crate::settings::POLICY_BINDING,
        PathIntent::ReadOptionalFile,
    )
    .map_err(|_| error)?;
    let Some(file) = crate::guarded_file::open_no_follow_regular(&path, true)
        .map_err(|_| error)?
    else {
        return Ok(None);
    };
    // One byte beyond the fixed digest lets verify_archive_store reject excess input.
    let mut bytes = Vec::new();
    file.take(65).read_to_end(&mut bytes).map_err(|_| error)?;
    Ok(Some(bytes))
}

fn validate_offline_rows(conn: &rusqlite::Connection) -> Result<(), String> {
    let invalid = "offline settings row is unreadable or invalid";
    let mut statement = conn
        .prepare("SELECT key, value FROM settings")
        .map_err(|_| invalid)?;
    let mut rows = statement.query([]).map_err(|_| invalid)?;
    while let Some(row) = rows.next().map_err(|_| invalid)? {
        let key: String = row.get(0).map_err(|_| invalid)?;
        let Some(setting) = crate::settings::find(&key).filter(|s| !s.secret) else {
            continue;
        };
        let raw: String = row.get(1).map_err(|_| invalid)?;
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid)?;
        if setting.normalize(&value).is_none()
            && !(value.is_null() && setting.default_value().is_null())
        {
            return Err(invalid.into());
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        tests::{runtime_fixture, FixtureRoot},
        RuntimeContext,
    };
    use crate::settings::StoreProbe;
    use serde_json::json;

    fn fixture() -> FixtureRoot {
        let mut root = runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-offline-settings-")),
            &json!({
                "consoleToken":"fixture-offline-key",
                "memory":{"inject":{"relatedTopK":1}},
                "socialV2":{"voice":{"enabled":false}},
                "harness":{"firstRoute":"old"}
            }),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        root.0 = validate_eval_root(&root.0).unwrap();
        let file = load_effective_config_readonly(&root.0).unwrap();
        assert_eq!(file["memory"]["inject"]["relatedTopK"], 1);
        root
    }

    fn seeded(root: &Path) -> StoreProbe {
        crate::settings::create_store(&RuntimeContext::from_root(root).unwrap()).unwrap();
        let probe = StoreProbe::at(root);
        probe.insert_value("memory.inject.relatedTopK", "4");
        probe.insert_value("socialV2.voice.enabled", "false");
        probe.insert_value("harness.firstRoute", "null");
        probe.insert_value("harness.apiKey", r#"["unused","private-fixture-key"]"#);
        probe.insert_value("future.fixture", "true");
        probe
    }

    fn inventory(root: &Path) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
        fs::read_dir(root.join("data"))
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| (entry.file_name(), fs::read(entry.path()).unwrap()))
            .collect()
    }

    #[test]
    fn r6_offline_settings_only_an_optional_absent_store_uses_the_file() {
        let root = fixture();
        let before = inventory(&root.0);
        let file = load_effective_config_readonly(&root.0).unwrap();
        assert_eq!(file["memory"]["inject"]["relatedTopK"], 1);
        assert!(inventory(&root.0) == before);
        for name in [
            "settings.db",
            "settings.db-wal",
            "settings.db-shm",
            "settings.db-journal",
        ] {
            crate::memory::FAIL_SIDECAR_STAT.set(Some(name));
            assert!(
                load_effective_config_readonly(&root.0).is_err(),
                "unknown metadata for {name}"
            );
            assert_eq!(crate::memory::FAIL_SIDECAR_STAT.take(), None);
        }
        fs::write(
            root.0.join("data").join(crate::settings::POLICY_BINDING),
            "a".repeat(64),
        )
        .unwrap();
        assert!(
            load_effective_config_readonly(&root.0).is_err(),
            "required settings silently treated as absent"
        );
    }

    #[test]
    fn r6_offline_settings_refuses_corruption_unknown_schema_and_failed_sql() {
        let mut skipped = Vec::new();
        for (label, sql) in [
            ("missing-table", "CREATE TABLE unrelated(x INTEGER);"),
            (
                "unsupported",
                "CREATE TABLE settings(key TEXT,value TEXT); PRAGMA user_version=4;",
            ),
            (
                "wrong-shape",
                "CREATE TABLE settings(key TEXT,value TEXT); PRAGMA user_version=1;",
            ),
            ("empty", ""),
            ("corrupt", "invalid database bytes"),
        ] {
            let root = fixture();
            let probe = StoreProbe::at(&root.0);
            if label == "corrupt" {
                fs::write(probe.path(), sql).unwrap();
            } else {
                probe.build(sql);
            }
            let before = inventory(&root.0);
            let result = load_effective_config_readonly(&root.0);
            assert!(inventory(&root.0) == before);
            if !result.is_err_and(|message| message.contains("settings")) {
                skipped.push(label);
            }
        }
        assert!(
            skipped.is_empty(),
            "offline settings used stale configuration for {skipped:?}"
        );
    }

    #[test]
    fn r6_offline_settings_rejects_invalid_registered_values_and_row_errors() {
        let root = fixture();
        let probe = seeded(&root.0);
        let loaded = load_effective_config_readonly(&root.0).unwrap();
        assert_eq!(loaded["memory"]["inject"]["relatedTopK"], 4);
        assert!(loaded["harness"]["firstRoute"].is_null());
        assert!(loaded["harness"].get("apiKey").is_none() && loaded.get("future").is_none());
        let mut skipped = Vec::new();
        for (label, sql) in [
            ("bad JSON", "UPDATE settings SET value='broken-row-marker' WHERE key='memory.inject.relatedTopK'"),
            ("out of bounds", "UPDATE settings SET value='99' WHERE key='memory.inject.relatedTopK'"),
            ("row decode", "UPDATE settings SET value=X'FF' WHERE key='memory.inject.relatedTopK'"),
        ] {
            probe.edit(sql);
            let before = inventory(&root.0);
            let result = load_effective_config_readonly(&root.0);
            assert!(inventory(&root.0) == before);
            if let Err(error) = result {
                assert!(error.contains("settings"));
                assert!(!error.contains("broken-row-marker") && !error.contains("private-fixture-key"));
            } else { skipped.push(label); }
        }
        assert!(
            skipped.is_empty(),
            "offline settings used a partial overlay for {skipped:?}"
        );
    }

    #[test]
    fn r6_offline_settings_replays_committed_wal_without_touching_its_index() {
        let root = fixture();
        let probe = seeded(&root.0);
        let writer = probe.open();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0; PRAGMA wal_checkpoint(TRUNCATE);
             BEGIN IMMEDIATE;
             UPDATE settings SET value='5' WHERE key='memory.inject.relatedTopK';
             UPDATE settings SET value='true' WHERE key='socialV2.voice.enabled';
             COMMIT;",
            )
            .unwrap();
        let before = inventory(&root.0);
        for file in ["settings.db", "settings.db-wal", "settings.db-shm"] {
            assert!(!before[std::ffi::OsStr::new(file)].is_empty());
        }
        let cfg = load_effective_config_readonly(&root.0).unwrap();
        assert_eq!(cfg["memory"]["inject"]["relatedTopK"], 5);
        assert_eq!(cfg["socialV2"]["voice"]["enabled"], true);
        assert!(
            inventory(&root.0) == before,
            "offline settings modified a live WAL or its shared-memory index"
        );
        drop(writer);
    }
}
