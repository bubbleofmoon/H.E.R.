//! Transactional configuration, live-setting, access-revocation, and audit-diff commits.
//!
//! Lock order (outermost to innermost, matching `restore.rs:373-378`):
//! 0. Shared restore.lock for access changes and audit undo, including pre-edit repair.
//! 1. `locks/console-credential.lock` (`console_auth::credential_mutation_gate` — full restore,
//!    offline password CLI, `/api/console/token` rotation)
//! 2. `locks/restore-writers.lock` (shared, taken by `memory_actions` before entering `config_tx`
//!    for chat settings writes; exclusive during `restore`)
//! 3. `closed_agent::lock` (`locks/closed-agent.lock`, for access changes and audit undo)
//! 4. `config_gate` (`locks/social-v2.lock`, via `conversation_state::acquire_config_gate` or
//!    `social_state::acquire_gate`)
//! 5. `locks/authority.lock` (`RuntimeContext::authority_gate`, held across `store_gate` during
//!    policy publication, undo, and `config.json` / authority file writes)
//! 6. `store_gate` (`locks/settings-store.lock`, acquired inside `settings::*` writes and released
//!    before post-commit `social-v2.json` wake reconciliation)

use crate::conversation_state::{ConversationState, Gate};
use crate::runtime::{RuntimeArea, RuntimeContext};
use crate::settings::{self, PolicyChange, PolicyReceipt, Setting};
use crate::social_state::{
    self, begin_checked_access_change, canonical_key, config_write_error, default_stopper,
    finish_access_change, finish_access_change_with, finish_pending_before_change,
    finish_pending_before_change_with, forget_access_change, js_id_list, js_string_or,
    live_restart, normalize_owner, normalized_id, policy_list, raw_config_for_write,
    raw_config_object, reconcile_default_wake_configs, SessionStopper, SocialError, StopTracker,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// A request’s file snapshots and committed policy revisions, captured under the config gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigDiff {
    pub(crate) before: String,
    pub(crate) after: String,
    pub(crate) settings_changes: Vec<PolicyChange>,
}

impl ConfigDiff {
    fn policy(changes: Vec<PolicyChange>) -> Option<Self> {
        (!changes.is_empty()).then_some(Self {
            before: String::new(),
            after: String::new(),
            settings_changes: changes,
        })
    }

    fn merge(mut self, next: Self) -> Self {
        if self.before == self.after {
            self.before = next.before;
            self.after = next.after;
        } else if next.before != next.after {
            self.after = next.after;
        }
        self.settings_changes.extend(next.settings_changes);
        self
    }
}

pub(crate) fn merge_diffs(
    first: Option<ConfigDiff>,
    second: Option<ConfigDiff>,
) -> Option<ConfigDiff> {
    match (first, second) {
        (None, other) => other,
        (other, None) => other,
        (Some(first), Some(second)) => Some(first.merge(second)),
    }
}

/// Successful transactional commit value together with any published `config.json` audit diff.
#[derive(Clone, Debug)]
pub(crate) struct CommitOutcome<T> {
    pub(crate) value: T,
    pub(crate) config_diff: Option<ConfigDiff>,
}

/// Transactional commit error, retaining any already-published `config.json` diff for audit
/// and any settings already committed to `settings.db` before a subsequent write failed.
#[derive(Clone, Debug)]
pub(crate) struct CommitError {
    pub(crate) status: u16,
    pub(crate) message: String,
    pub(crate) config_diff: Option<ConfigDiff>,
    pub(crate) committed: Option<Box<serde_json::Map<String, Value>>>,
}

impl CommitError {
    pub(crate) fn plain(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            config_diff: None,
            committed: None,
        }
    }

    pub(crate) fn with_diff(
        status: u16,
        message: impl Into<String>,
        config_diff: Option<ConfigDiff>,
    ) -> Self {
        Self {
            status,
            message: message.into(),
            config_diff,
            committed: None,
        }
    }

    pub(crate) fn with_committed(mut self, committed: serde_json::Map<String, Value>) -> Self {
        if !committed.is_empty() {
            let summary = committed
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.message = format!("{}; committed in settings store: {summary}", self.message);
            self.committed = Some(Box::new(committed));
        }
        self
    }

    pub(crate) fn from_social(error: SocialError) -> Self {
        let (status, message) = error.into_http();
        Self::plain(status, message)
    }

    pub(crate) fn into_http(self) -> (u16, String) {
        (self.status, self.message)
    }
}

impl From<(u16, String)> for CommitError {
    fn from((status, message): (u16, String)) -> Self {
        Self::plain(status, message)
    }
}

impl From<SocialError> for CommitError {
    fn from(error: SocialError) -> Self {
        Self::from_social(error)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ConfigBase {
    Canonical,
    RawObject,
}

pub(crate) fn acquire_config_gate(context: &RuntimeContext) -> Result<Option<Gate>, (u16, String)> {
    crate::conversation_state::acquire_config_gate(context)
}

pub(crate) fn acquire_gate(context: &RuntimeContext) -> Result<Gate, SocialError> {
    social_state::acquire_gate(context)
}

fn read_config_before(context: &RuntimeContext) -> Result<String, CommitError> {
    context
        .read_optional_text(RuntimeArea::Config, "config.json")
        .map(Option::unwrap_or_default)
        .map_err(|e| {
            CommitError::plain(
                503,
                format!("cannot read config.json before the write: {e}"),
            )
        })
}

fn read_raw_for_edit(context: &RuntimeContext, base: ConfigBase) -> Result<Value, (u16, String)> {
    match base {
        ConfigBase::Canonical => raw_config_for_write(context).map_err(SocialError::into_http),
        ConfigBase::RawObject => {
            let text = context
                .read_text(RuntimeArea::Config, "config.json")
                .map_err(|_| (500, "读不到 config.json".to_string()))?;
            let value: Value = serde_json::from_str(&text)
                .map_err(|_| (500, "config.json 不是合法 JSON，已拒绝写入".to_string()))?;
            if !value.is_object() {
                return Err((500, "config.json 不是合法 JSON，已拒绝写入".to_string()));
            }
            Ok(value)
        }
    }
}

/// Sole product publication path for selected `config.json` writes.
pub(crate) fn write_selected_config_text(
    context: &RuntimeContext,
    text: &str,
) -> Result<ConfigDiff, String> {
    write_selected_config_text_with_authority(context, text, None)
}

pub(crate) fn write_selected_config_text_with_authority(
    context: &RuntimeContext,
    text: &str,
    authority: Option<&crate::runtime::AuthorityGuard<'_>>,
) -> Result<ConfigDiff, String> {
    let mut doc: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
        .map_err(|_| "runtime config is invalid".to_string())?;
    if !doc.is_object() {
        return Err("runtime config is invalid".to_string());
    }
    let before = context
        .read_optional_text(RuntimeArea::Config, "config.json")
        .map_err(|e| format!("cannot read config.json before the write: {e}"))?;
    let current: Value = match before.as_deref() {
        Some(raw) => serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|_| "runtime config is invalid".to_string())?,
        None => json!({}),
    };
    let kept =
        settings::keep_file_members(&current, &mut doc).map_err(settings::direct_change_error)?;
    let scrubbed = settings::scrub_config_endpoint(context, &mut doc)?;
    // A bootstrap edit must still leave a usable policy, including database-only settings.
    let effective = context.overlay_config_checked(doc.clone())?;
    let backup = doc.get("backup").is_some();
    if backup {
        // Validate the effective schedule, preserving only the time already in the file.
        let mut normalized = crate::config::backup_config(&effective)?;
        if let Some(time) = doc.pointer("/backup/time") {
            normalized["time"] = time.clone();
        } else if let Some(fields) = normalized.as_object_mut() {
            fields.remove("time");
        }
        doc["backup"] = normalized;
    }
    let normalized = (backup || scrubbed || kept)
        .then(|| serde_json::to_string_pretty(&doc))
        .transpose()
        .map_err(|error| error.to_string())?;
    let text = normalized.as_deref().unwrap_or(text);
    context.write_atomic_from(
        RuntimeArea::Config,
        "config.json",
        &mut text.as_bytes(),
        authority,
    )?;
    Ok(ConfigDiff {
        before: before.unwrap_or_default(),
        after: text.to_string(),
        settings_changes: Vec::new(),
    })
}

pub(crate) fn write_config_json(
    context: &RuntimeContext,
    value: &Value,
) -> Result<Option<ConfigDiff>, String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| format!("序列化失败：{e}"))?;
    write_selected_config_text(context, &text).map(Some)
}

pub(crate) fn commit_config_edit<T>(
    context: &RuntimeContext,
    base: ConfigBase,
    edit: impl FnOnce(&mut Value) -> Result<T, (u16, String)>,
) -> Result<CommitOutcome<T>, CommitError> {
    let _gate = acquire_config_gate(context)?;
    let mut cfg = read_raw_for_edit(context, base)?;
    let value = edit(&mut cfg)?;
    let config_diff = write_config_json(context, &cfg).map_err(|error| match base {
        ConfigBase::Canonical => CommitError::from(config_write_error()),
        ConfigBase::RawObject => CommitError::plain(500, error),
    })?;
    Ok(CommitOutcome { value, config_diff })
}

pub(crate) struct PageConfigWrite<T> {
    pub(crate) file: Value,
    pub(crate) base_for_changes: Value,
    pub(crate) carried: Value,
    pub(crate) confirm: bool,
    pub(crate) check_canonical_before_store: bool,
    pub(crate) keep_stored_always: bool,
    pub(crate) prior_wake: Option<Value>,
    pub(crate) keep_error_fmt: fn(&str) -> (u16, String),
    pub(crate) isolated_write_error_503: bool,
    pub(crate) wake_error_prefix: &'static str,
    pub(crate) finish: Box<dyn FnOnce(&RuntimeContext, &Value) -> Result<T, (u16, String)>>,
}

pub(crate) fn commit_page_config<T>(
    context: &RuntimeContext,
    prepare: impl FnOnce(&RuntimeContext) -> Result<PageConfigWrite<T>, (u16, String)>,
) -> Result<CommitOutcome<T>, CommitError> {
    let _gate = acquire_config_gate(context)?;
    let pre_store_before = read_config_before(context)?;
    let mut plan = prepare(context)?;
    let changes = crate::settings::console_changes(context, &plan.base_for_changes, &plan.carried)?;
    confirm_changes(plan.confirm, &changes)?;
    // A scalar in the page edit could hide an existing database-only value. Check the
    // proposed shape before committing any sibling edits, without copying values into it.
    let effective = context
        .overlay_config_checked(plan.base_for_changes.clone())
        .map_err(|e| (503, e))?;
    settings::keep_registry_values(&effective, &mut plan.file.clone())
        .map_err(plan.keep_error_fmt)?;
    let has_changes = !changes.is_empty();
    if has_changes && plan.check_canonical_before_store {
        raw_config_for_write(context)?;
    }
    let committed_settings: serde_json::Map<String, Value> = changes
        .iter()
        .filter(|(s, _)| !s.secret)
        .map(|(s, v)| (s.key.to_string(), v.clone()))
        .collect();
    settings::apply_changes(context, changes, "administrator", "console")?;
    if has_changes || plan.keep_stored_always {
        let latest = raw_config_object(context)
            .map_err(|err| CommitError::from(err).with_committed(committed_settings.clone()))?;
        crate::settings::keep_registry_values(&latest, &mut plan.file).map_err(|key| {
            CommitError::from((plan.keep_error_fmt)(key)).with_committed(committed_settings.clone())
        })?;
    }
    let mut config_diff = write_config_json(context, &plan.file).map_err(|error| {
        let base = if plan.isolated_write_error_503 {
            CommitError::from(config_write_error())
        } else {
            CommitError::plain(500, error)
        };
        base.with_committed(committed_settings.clone())
    })?;
    if let Some(diff) = &mut config_diff {
        diff.before = pre_store_before;
    }
    if let Some(before_wake) = &plan.prior_wake {
        reconcile_default_wake_configs(context, Some(before_wake)).map_err(|err| {
            let (status, message) = err.into_http();
            CommitError::with_diff(
                status,
                format!("{}{message}", plan.wake_error_prefix),
                config_diff.clone(),
            )
            .with_committed(committed_settings.clone())
        })?;
    }
    let value = (plan.finish)(context, &plan.file).map_err(|(status, message)| {
        CommitError::with_diff(status, message, config_diff.clone())
            .with_committed(committed_settings)
    })?;
    Ok(CommitOutcome { value, config_diff })
}

pub(crate) fn refresh_default_wake_configs(context: &RuntimeContext) -> Result<(), SocialError> {
    if ConversationState::for_runtime(context)
        .read_document()
        .map_err(SocialError::from_http)?
        .is_empty_conversations()
    {
        return context
            .load_config_requiring_settings()
            .map(drop)
            .map_err(SocialError::Unavailable);
    }
    let _gate = acquire_config_gate(context).map_err(SocialError::from_http)?;
    reconcile_default_wake_configs(context, None)
}

fn scrub_snowluma_error(
    context: &RuntimeContext,
    doc: &Value,
    extra_secrets: &[&str],
    message: &str,
) -> String {
    let mut secrets = crate::model_view::collect_secrets(context, doc);
    for secret in extra_secrets {
        if !secret.is_empty() && !secrets.iter().any(|s| s == secret) {
            secrets.push((*secret).to_string());
        }
    }
    secrets.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    crate::model_view::scrub_secrets(message, &secrets)
}

pub(crate) fn persist_snowluma_endpoint(
    context: &RuntimeContext,
    access_token: &str,
    ws_access_token: Option<&str>,
    ws_url: Option<&str>,
    http_url: Option<&str>,
) -> Result<Vec<&'static str>, String> {
    let _gate = acquire_config_gate(context).map_err(|(_, message)| message)?;
    let authority = context.authority_gate()?;
    let mut doc = raw_config_for_write(context).map_err(|e| e.message().to_string())?;
    let existing_overrides = crate::settings::snowluma_overrides(context)?;
    let mut changed: Vec<&'static str> = Vec::new();
    let mut db_needs_write = false;
    let distinct_ws_token = ws_access_token.filter(|v| !v.is_empty() && *v != access_token);
    {
        let root = doc
            .as_object_mut()
            .ok_or_else(|| "runtime config is invalid".to_string())?;
        let snowluma = root
            .entry("snowluma".to_string())
            .or_insert_with(|| json!({}));
        let Some(snowluma) = snowluma.as_object_mut() else {
            return Err("config.json snowluma is not an object".to_string());
        };
        for (name, pointer, value) in [
            ("accessToken", "/snowluma/accessToken", Some(access_token)),
            ("wsUrl", "/snowluma/wsUrl", ws_url),
            ("httpUrl", "/snowluma/httpUrl", http_url),
        ] {
            let Some(value) = value.filter(|v| !v.is_empty()) else {
                continue;
            };
            let stored = existing_overrides
                .iter()
                .find(|(p, _)| *p == pointer)
                .and_then(|(_, v)| v.as_deref());
            if stored != Some(value) {
                db_needs_write = true;
            }
            if snowluma.get(name).and_then(Value::as_str) != Some(value) {
                snowluma.insert(name.to_string(), json!(value));
                changed.push(name);
            }
        }
        let stored_ws_tok = existing_overrides
            .iter()
            .find(|(p, _)| *p == "/snowluma/wsAccessToken")
            .map(|(_, v)| v.as_deref());
        match distinct_ws_token {
            Some(ws_tok) => {
                if stored_ws_tok != Some(Some(ws_tok)) {
                    db_needs_write = true;
                }
                if snowluma.get("wsAccessToken").and_then(Value::as_str) != Some(ws_tok) {
                    snowluma.insert("wsAccessToken".to_string(), json!(ws_tok));
                    changed.push("wsAccessToken");
                }
            }
            None => {
                let had_db_ws_tok = matches!(stored_ws_tok, Some(Some(_)));
                let had_cfg_ws_tok = snowluma
                    .get("wsAccessToken")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
                if had_db_ws_tok || (had_cfg_ws_tok && stored_ws_tok != Some(None)) {
                    db_needs_write = true;
                }
                if had_cfg_ws_tok && snowluma.remove("wsAccessToken").is_some() {
                    changed.push("wsAccessToken");
                }
            }
        }
    }
    if !db_needs_write && changed.is_empty() {
        return Ok(changed);
    }

    let extra_secrets: [&str; 2] = [access_token, distinct_ws_token.unwrap_or("")];

    // Step 1 (Authoritative): commit healed SnowLuma credentials/endpoints into `settings.db`.
    if db_needs_write {
        if let Err(error) = crate::settings::persist_snowluma_settings(
            context,
            access_token,
            distinct_ws_token,
            ws_url,
            http_url,
        ) {
            return Err(scrub_snowluma_error(context, &doc, &extra_secrets, &error));
        }
    }

    #[cfg(any(test, feature = "parity-clock"))]
    if std::env::var("HER_TEST_FAIL_SNOWLUMA_MIRROR").as_deref() == Ok("exit") {
        std::process::exit(87);
    }

    if changed.is_empty() {
        return Ok(changed);
    }

    // Step 2 (Mirror): write updated `config.json` without rolling back Step 1 on mirror failure.
    let text = match serde_json::to_string_pretty(&doc) {
        Ok(pretty) => format!("{pretty}\n"),
        Err(error) => {
            let scrubbed = scrub_snowluma_error(context, &doc, &extra_secrets, &error.to_string());
            crate::safe_eprintln!(
                "[snowluma] ⚠️ settings.db committed, but config.json mirror serialize failed: {scrubbed}"
            );
            crate::recovery_log::record(
                context,
                crate::run_record::Trigger::Recovery,
                crate::run_record::Component::Snowluma,
                "token-heal-mirror",
                crate::run_record::Outcome::Failed,
                &scrubbed,
            );
            return Ok(Vec::new());
        }
    };
    if let Err(error) = write_selected_config_text_with_authority(context, &text, Some(&authority))
    {
        let scrubbed = scrub_snowluma_error(context, &doc, &extra_secrets, &error);
        crate::safe_eprintln!(
            "[snowluma] ⚠️ settings.db committed, but config.json mirror write failed: {scrubbed}"
        );
        crate::recovery_log::record(
            context,
            crate::run_record::Trigger::Recovery,
            crate::run_record::Component::Snowluma,
            "token-heal-mirror",
            crate::run_record::Outcome::Failed,
            &scrubbed,
        );
        return Ok(Vec::new());
    }
    Ok(changed)
}

/// Reconciles `config.json` from authoritative `settings.db` SnowLuma entries on `live` startup
/// before the first gateway dial, repairing any diverged mirror after a crash between Step 1 and Step 2.
pub(crate) fn reconcile_snowluma_mirror(context: &RuntimeContext) -> Result<bool, String> {
    if crate::settings::snowluma_overrides(context)?.is_empty() {
        return Ok(false);
    }
    let _gate = acquire_config_gate(context).map_err(|(_, message)| message)?;
    let authority = context.authority_gate()?;
    let overrides = crate::settings::snowluma_overrides(context)?;
    if overrides.is_empty() {
        return Ok(false);
    }
    let mut doc = raw_config_for_write(context).map_err(|e| e.message().to_string())?;
    if !crate::onebot::GatewayKind::from_config(&context.load_config_requiring_settings()?)
        .is_snowluma()
    {
        return Ok(false);
    }
    let mut changed = false;
    {
        let root = doc
            .as_object_mut()
            .ok_or_else(|| "runtime config is invalid".to_string())?;
        if overrides.iter().any(|(_, v)| v.is_some()) || root.get("snowluma").is_some() {
            let snowluma = root
                .entry("snowluma".to_string())
                .or_insert_with(|| json!({}));
            let Some(snowluma) = snowluma.as_object_mut() else {
                return Err("config.json snowluma is not an object".to_string());
            };
            for (pointer, value) in &overrides {
                let Some((_, field)) = pointer.rsplit_once('/') else {
                    continue;
                };
                match value {
                    Some(value) => {
                        if snowluma.get(field).and_then(Value::as_str) != Some(value.as_str()) {
                            snowluma.insert(field.to_string(), json!(value));
                            changed = true;
                        }
                    }
                    None => {
                        if snowluma.remove(field).is_some() {
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    if !changed {
        return Ok(false);
    }
    let extra_secrets: Vec<&str> = overrides
        .iter()
        .filter(|(p, _)| *p == "/snowluma/accessToken" || *p == "/snowluma/wsAccessToken")
        .filter_map(|(_, v)| v.as_deref())
        .collect();
    let text = serde_json::to_string_pretty(&doc)
        .map(|pretty| format!("{pretty}\n"))
        .map_err(|e| scrub_snowluma_error(context, &doc, &extra_secrets, &e.to_string()))?;
    write_selected_config_text_with_authority(context, &text, Some(&authority))
        .map_err(|e| scrub_snowluma_error(context, &doc, &extra_secrets, &e))?;
    Ok(true)
}

pub(crate) fn rotate_console_token(
    context: &RuntimeContext,
    token: &str,
    configured: bool,
) -> Result<ConfigDiff, CommitError> {
    let _credential = crate::console_auth::credential_mutation_gate(context)
        .map_err(|e| CommitError::plain(503, e))?;
    let _gate = acquire_gate(context)?;
    crate::console_auth::rotate_console_token(context, token, configured)
}

/// Never restore credentials or the separately managed SnowLuma bootstrap from an audit blob.
pub(crate) fn audit_credential_pointers() -> impl Iterator<Item = &'static str> {
    settings::bootstrap_credential_pointers().chain(["/snowluma/wsUrl", "/snowluma/httpUrl"])
}

pub(crate) fn commit_security(
    context: &RuntimeContext,
    body: &Value,
    confirm: bool,
    finish: impl FnOnce(&Value) -> Result<Value, (u16, String)>,
) -> Result<CommitOutcome<Value>, CommitError> {
    let _gate = acquire_gate(context)?;
    let raw = raw_config_object(context)?;
    let changes = settings::console_changes(context, &raw, &json!({"security": body}))?;
    confirm_changes(confirm, &changes)?;
    let config_diff = if changes.is_empty() {
        None
    } else {
        let authority = context.authority_gate().map_err(SocialError::Unavailable)?;
        let receipt = settings::apply_policy_changes(
            context,
            changes,
            "administrator",
            "console",
            &authority,
        )?;
        let diff = ConfigDiff::policy(receipt.changes);
        if let Some(error) = receipt.cleanup_error {
            return Err(CommitError::with_diff(503, error, diff));
        }
        diff
    };
    let value = context
        .load_config_requiring_settings()
        .map_err(|error| (503, error))
        .and_then(|effective| finish(&effective))
        .map_err(|(status, error)| CommitError::with_diff(status, error, config_diff.clone()))?;
    Ok(CommitOutcome { value, config_diff })
}

fn confirm_changes<T>(confirm: bool, changes: &[(&Setting, T)]) -> Result<(), (u16, String)> {
    let settings: Vec<_> = changes.iter().map(|(setting, _)| *setting).collect();
    settings::check_confirmation(confirm, &settings)
}

fn collect_scope_candidates(
    store: &crate::memory::MemoryStore,
    before: &Value,
    after: &Value,
    extra: &[&str],
) -> Result<Vec<String>, String> {
    let mut keys = store
        .known_affinity_scopes()
        .map_err(|e| format!("memory.db affinity scopes unreadable: {e}"))?;
    for cfg in [before, after] {
        for (root, kind, prefix) in [
            ("allow", "group", "group"),
            ("allow", "private", "private"),
            ("deny", "group", "group"),
            ("deny", "private", "private"),
        ] {
            for id in policy_list(cfg, root, kind).unwrap_or_default() {
                keys.push(format!("{prefix}:{id}"));
            }
        }
        if let Some(served) = cfg.pointer("/rollout/rustGroups").and_then(Value::as_array) {
            for item in served {
                if let Some(k) = item.as_str().and_then(canonical_key) {
                    keys.push(k);
                }
            }
        }
        if let Some(owner) = crate::config::owner_id(cfg) {
            keys.push(owner.conversation_key());
        }
    }
    for raw in extra {
        if let Some(k) = canonical_key(raw) {
            keys.push(k);
        }
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

pub(crate) struct AffinityScopeSync {
    store: crate::memory::MemoryStore,
    revoked: Vec<String>,
    readmitted: Vec<String>,
}

impl AffinityScopeSync {
    pub(crate) fn prepare(
        context: &RuntimeContext,
        cfg: &Value,
        mode: crate::config::Mode,
        before: &Value,
        after: &Value,
        extra: &[&str],
    ) -> Result<Option<Self>, String> {
        Self::prepare_for_modes(context, cfg, mode, mode, before, after, extra)
    }

    pub(crate) fn prepare_for_modes(
        context: &RuntimeContext,
        cfg: &Value,
        old_mode: crate::config::Mode,
        new_mode: crate::config::Mode,
        before: &Value,
        after: &Value,
        extra: &[&str],
    ) -> Result<Option<Self>, String> {
        if !crate::memory::db_exists_for_runtime(context)? {
            return Ok(None);
        }
        if !after.is_object() || after.as_object().is_none_or(serde_json::Map::is_empty) {
            return Ok(None);
        }
        let store = crate::memory::open_store_under_gate(context, cfg, None)?;
        let candidates = collect_scope_candidates(&store, before, after, extra)?;
        let mut revoked = Vec::new();
        let mut readmitted = Vec::new();
        for key in candidates {
            let was = social_state::participation_admitted(before, old_mode, &key);
            let now = social_state::participation_admitted(after, new_mode, &key);
            if (was && !now)
                || (old_mode == new_mode
                    && social_state::participation_lost(before, after, old_mode, &key))
            {
                revoked.push(key);
            } else if !was && now {
                readmitted.push(key);
            }
        }
        Ok(Some(Self {
            store,
            revoked,
            readmitted,
        }))
    }

    pub(crate) fn mark_revoking_before_publish(&self) -> Result<(), String> {
        let refs: Vec<&str> = self.revoked.iter().map(String::as_str).collect();
        self.store
            .mark_scopes_revoking(&refs)
            .map(|_| ())
            .map_err(|err| format!("cannot mark revoked scopes in memory.db: {err}"))
    }

    pub(crate) fn rollback_revoking(&self) -> Result<(), String> {
        let refs: Vec<&str> = self.revoked.iter().map(String::as_str).collect();
        self.store
            .mark_scopes_active(&refs)
            .map(|_| ())
            .map_err(|err| format!("cannot restore revoked scopes in memory.db: {err}"))
    }

    pub(crate) fn mark_readmitted_after_publish(&self) -> Result<(), String> {
        let refs: Vec<&str> = self.readmitted.iter().map(String::as_str).collect();
        self.store
            .mark_scopes_active(&refs)
            .map(|_| ())
            .map_err(|err| format!("cannot mark readmitted scopes active in memory.db: {err}"))
    }
}

/// Record revocation intent and fence stale affinity writers before publishing an access change.
/// The config gate protects this sequence. Session retirement runs after it is released.
struct PendingAccess {
    record: Option<String>,
    affinity: Option<AffinityScopeSync>,
}

impl PendingAccess {
    fn prepare(
        context: &RuntimeContext,
        before: &Value,
        after: &Value,
        reason: &str,
        extra: &[&str],
        observation: social_state::access::LedgerObservation,
    ) -> Result<Self, CommitError> {
        let mode = social_state::mode_stamp_now(context)?.mode;
        let affinity = AffinityScopeSync::prepare(context, before, mode, before, after, extra)
            .map_err(SocialError::Unavailable)?;
        let record = begin_checked_access_change(context, before, after, reason, observation)?;
        if let Some(sync) = &affinity {
            sync.mark_revoking_before_publish().map_err(|mut error| {
                if let Err(cleanup) = forget_access_change(context, &record) {
                    error.push_str(&format!(
                        "; the recorded revocation stays pending: {cleanup}"
                    ));
                }
                CommitError::plain(503, error)
            })?;
        }
        Ok(Self { record, affinity })
    }

    fn abort(
        &self,
        context: &RuntimeContext,
        mut error: CommitError,
        published: bool,
    ) -> CommitError {
        if published {
            error
                .message
                .push_str("; publication is uncertain, so its revocation stays pending");
            return error;
        }
        if let Some(sync) = &self.affinity {
            if let Err(rollback) = sync.rollback_revoking() {
                error
                    .message
                    .push_str(&format!("; {rollback}; revocation stays pending"));
                return error;
            }
        }
        if let Err(cleanup) = forget_access_change(context, &self.record) {
            error.message.push_str(&format!(
                "; the recorded revocation stays pending: {cleanup}"
            ));
        }
        error
    }

    fn store_failed(
        &self,
        context: &RuntimeContext,
        error: (u16, String),
        changes: &[(&'static Setting, Option<Value>)],
    ) -> CommitError {
        // A failed COMMIT can be ambiguous. Retain the recorded fence if the store is unreadable.
        let published = settings::holds_any(context, changes).unwrap_or(true);
        self.abort(context, error.into(), published)
    }

    fn published(self, diff: &Option<ConfigDiff>) -> Result<Option<String>, CommitError> {
        if let Some(sync) = &self.affinity {
            sync.mark_readmitted_after_publish()
                .map_err(|error| CommitError::with_diff(503, error, diff.clone()))?;
        }
        Ok(self.record)
    }
}

pub(crate) fn commit_setting_write(
    context: &RuntimeContext,
    authority: crate::persona::Authority<'_>,
    commit: impl FnOnce() -> Result<Value, (u16, String)>,
) -> Result<Value, (u16, String)> {
    let _gate = authority()?;
    let mut reply = commit()?;
    if let Some(setting) = reply["setting"]
        .as_str()
        .filter(|_| reply["changed"] != false)
    {
        if crate::settings::wake_timing::refreshes_default_plan(setting)
            && reconcile_default_wake_configs(context, None).is_err()
        {
            reply["wakeRefreshError"] =
                json!("Settings saved. The default wake plans could not be refreshed.");
        }
    }
    Ok(reply)
}

pub(crate) fn commit_access_setting_change(
    context: &RuntimeContext,
    authority: crate::persona::Authority<'_>,
    change: &crate::settings::Change<'_>,
    commit: impl FnOnce() -> Result<Value, (u16, String)>,
) -> Result<Value, (u16, String)> {
    let _restore_gate = crate::restore::access_lease(context)
        .map_err(SocialError::Unavailable)
        .map_err(SocialError::into_http)?;
    let interaction = crate::closed_agent::lock(context)
        .map_err(SocialError::Unavailable)
        .map_err(SocialError::into_http)?;
    let observation = finish_pending_before_change(context, &interaction).map_err(SocialError::into_http)?;
    let (before, after, mut reply, pending) = {
        let _gate = authority()?;
        let effective_before = context
            .load_config_requiring_settings()
            .map_err(|e| (503, e))?;
        let raw = raw_config_object(context).map_err(SocialError::into_http)?;
        let previewed = settings::preview(context, change)?;
        let effective_after = context
            .effective_config_with(&raw, &previewed)
            .map_err(|e| (503, e.to_string()))?;
        let access = PendingAccess::prepare(
            context,
            &effective_before,
            &effective_after,
            "access-revoked",
            &[],
            observation,
        )
        .map_err(CommitError::into_http)?;
        let reply = commit()
            .map_err(|error| access.store_failed(context, error, &previewed).into_http())?;
        let pending = access.published(&None).map_err(CommitError::into_http)?;
        (effective_before, effective_after, reply, pending)
    };
    let (revoked, failures) = finish_access_change(
        context,
        &interaction,
        &before,
        &after,
        "access-revoked",
        pending,
    );
    drop(interaction);
    if !failures.is_empty() {
        return Err((
            500,
            format!(
                "the setting was saved, but the immediate revocation did not finish: {}",
                failures.join("; ")
            ),
        ));
    }
    reply["revoked"] = json!(revoked);
    Ok(reply)
}

struct AccessResult {
    document: Value,
    effective: Value,
    changed: Vec<&'static str>,
    revoked: Vec<String>,
}

fn commit_access_lists(
    context: &RuntimeContext,
    confirm: bool,
    scope: Option<&str>,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
    prepare: impl FnOnce(&Value) -> Result<Value, CommitError>,
) -> Result<CommitOutcome<AccessResult>, CommitError> {
    let _restore = crate::restore::access_lease(context).map_err(SocialError::Unavailable)?;
    let interaction = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    let mut repair = context.clone();
    repair.console_authority = None;
    let observation = finish_pending_before_change_with(&repair, &interaction, tracker, stopper)?;
    let (before, mut value, pending, config_diff, cleanup_error) = {
        let _gate = acquire_gate(context)?;
        let raw = raw_config_object(context)?;
        let mut document = context
            .overlay_config_checked(raw.clone())
            .map_err(SocialError::Unavailable)?;
        let before = context
            .normalized_config(&document)
            .map_err(|e| CommitError::plain(503, e))?;
        // Only submit named fields. In particular, a list edit cannot copy a closed-agent owner
        // override or replace an unmentioned list that is still using a legacy spelling.
        let carried = prepare(&document)?;
        let mut changes = settings::console_changes(context, &raw, &carried)?;
        if carried.get("ownerQQ").is_some_and(Value::is_null)
            && !settings::OWNER.read(&document).is_null()
        {
            changes.push((&settings::OWNER, Value::Null));
        }
        confirm_changes(confirm, &changes)?;
        let changed = changes.iter().map(|(setting, _)| setting.key).collect();
        if changes.is_empty() {
            return Ok(CommitOutcome {
                value: AccessResult {
                    document,
                    effective: before,
                    changed,
                    revoked: Vec::new(),
                },
                config_diff: None,
            });
        }
        let previewed: Vec<_> = changes
            .iter()
            .map(|(setting, value)| (*setting, Some(value.clone())))
            .collect();
        settings::place_changes(&mut document, &previewed);
        let effective = context
            .normalized_config(&document)
            .map_err(|e| CommitError::plain(503, e))?;
        let access = PendingAccess::prepare(
            context,
            &before,
            &effective,
            "access-revoked",
            scope.as_slice(),
            observation,
        )?;
        #[cfg(test)]
        fire_before_access_publish(scope.unwrap_or("whitelist"));
        let receipt = {
            let authority = context
                .authority_gate()
                .map_err(|error| access.abort(context, CommitError::plain(503, error), false))?;
            settings::apply_policy_changes(context, changes, "administrator", "console", &authority)
        }
        .map_err(|error| access.store_failed(context, error, &previewed))?;
        let config_diff = ConfigDiff::policy(receipt.changes);
        let pending = access.published(&config_diff)?;
        let value = AccessResult {
            document,
            effective,
            changed,
            revoked: Vec::new(),
        };
        (before, value, pending, config_diff, receipt.cleanup_error)
    };
    let (revoked, failures) = finish_access_change_with(
        context,
        &interaction,
        &before,
        &value.effective,
        "access-revoked",
        pending,
        tracker,
        stopper,
    );
    drop(interaction);
    if !failures.is_empty() {
        let message = if scope.is_some() {
            format!(
                "conversation scope saved, but the immediate revocation did not finish: {}",
                failures.join("; ")
            )
        } else {
            format!("白名单已保存，但立即撤销未完成：{}", failures.join("；"))
        };
        return Err(CommitError::with_diff(500, message, config_diff));
    }
    if let Some(error) = cleanup_error {
        return Err(CommitError::with_diff(503, error, config_diff));
    }
    value.revoked = revoked;
    Ok(CommitOutcome { value, config_diff })
}

pub(crate) fn commit_whitelist(
    context: &RuntimeContext,
    body: &Value,
) -> Result<CommitOutcome<Value>, CommitError> {
    commit_whitelist_with(context, body, StopTracker::global(), default_stopper())
}

pub(crate) fn commit_whitelist_with(
    context: &RuntimeContext,
    body: &Value,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
) -> Result<CommitOutcome<Value>, CommitError> {
    let confirm = settings::confirm_field(body)?;
    let CommitOutcome { value, config_diff } =
        commit_access_lists(context, confirm, None, tracker, stopper, |_| {
            let mut carried = json!({});
            for root in ["allow", "deny"] {
                for kind in ["private", "groups"] {
                    if let Some(ids) =
                        js_id_list(body.get(root).and_then(|section| section.get(kind)))
                    {
                        carried[root][kind] = ids;
                    }
                }
            }
            if let Some(owner) = body.get("ownerQQ") {
                carried["ownerQQ"] = normalize_owner(Some(owner))?;
            }
            Ok(carried)
        })?;
    let mut file = value.document;
    for root in ["allow", "deny"] {
        if file[root].is_null() {
            file[root] = json!({"private": [], "groups": []});
        }
    }
    let retired = value.revoked;
    let ids = |kind: &str| {
        policy_list(&file, "allow", kind)
            .unwrap_or_default()
            .join(",")
    };
    let groups = ids("group");
    let private = ids("private");
    crate::safe_println!(
        "[console] 控制台已更新访问名单（群聊: {}，私聊: {}，管理端: {}）{}",
        if groups.is_empty() { "无" } else { &groups },
        if private.is_empty() { "无" } else { &private },
        crate::config::owner_id(&file)
            .map(|id| id.as_str().to_string())
            .unwrap_or_else(|| "未设置".to_string()),
        if retired.is_empty() {
            String::new()
        } else {
            format!("；已立即撤销 {}", retired.join(","))
        }
    );
    Ok(CommitOutcome {
        value: json!({
            "ok": true,
            "allow": file["allow"],
            "deny": file["deny"],
            "ownerQQ": file["ownerQQ"],
        }),
        config_diff,
    })
}

pub(crate) fn commit_conversation_scope(
    context: &RuntimeContext,
    body: &Value,
) -> Result<CommitOutcome<Value>, CommitError> {
    commit_conversation_scope_with(context, body, StopTracker::global(), default_stopper())
}

pub(crate) fn commit_conversation_scope_with(
    context: &RuntimeContext,
    body: &Value,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
) -> Result<CommitOutcome<Value>, CommitError> {
    let confirm = crate::settings::confirm_field(body)?;
    let key = canonical_key(&js_string_or(body.get("conversation"), "")).ok_or_else(|| {
        SocialError::BadInput("conversation must be group:<id> or private:<id>".to_string())
    })?;
    let admit = match body.get("action").and_then(Value::as_str) {
        Some("admit") => true,
        Some("remove") => false,
        _ => {
            return Err(SocialError::BadInput("action must be admit or remove".to_string()).into());
        }
    };
    let (kind, id) = key.split_once(':').expect("canonical keys carry a colon");
    let field = if kind == "group" { "groups" } else { "private" };
    let listed_same = |value: &Value| {
        normalized_id(value)
            .and_then(|listed| canonical_key(&format!("{kind}:{listed}")))
            .is_some_and(|listed| listed == key)
    };
    let served_same = |value: &Value| {
        value
            .as_str()
            .and_then(canonical_key)
            .is_some_and(|served| served == key)
    };
    let CommitOutcome { value, config_diff } =
        commit_access_lists(context, confirm, Some(&key), tracker, stopper, |file| {
            #[cfg(test)]
            {
                let hook = social_state::SCOPE_AFTER_READ
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(hook) = hook {
                    hook(&key);
                }
            }
            let Some(mut served) = file
                .pointer("/rollout/rustGroups")
                .and_then(Value::as_array)
                .cloned()
            else {
                return Err(SocialError::Conflict(
                    concat!(
                        "rollout.rustGroups is not configured: ",
                        "the supervisor serves only that explicit list"
                    )
                    .to_string(),
                )
                .into());
            };
            let deny_list = crate::settings::find(&format!("deny.{field}"))
                .expect("the registry holds the deny lists");
            let denied_ids = deny_list.read(file);
            let wanted = id.parse::<u64>().ok();
            if admit
                && denied_ids.as_array().is_some_and(|ids| {
                    ids.iter()
                        .any(|denied| denied.as_u64().is_some_and(|denied| Some(denied) == wanted))
                })
            {
                return Err(SocialError::Conflict(format!(
                    "{key} is in deny.{field}; remove it from the deny list first"
                ))
                .into());
            }
            let allow_list = crate::settings::find(&format!("allow.{field}"))
                .expect("the registry holds the allow lists");
            let mut listed = allow_list
                .read(file)
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut carried = json!({});
            if admit != listed.iter().any(&listed_same) {
                listed.retain(|value| !listed_same(value));
                if admit {
                    listed.push(json!(id
                        .parse::<i64>()
                        .expect("canonical ids are safe integers")));
                }
                carried["allow"][field] = Value::Array(listed);
            }
            if admit != served.iter().any(&served_same) {
                served.retain(|value| !served_same(value));
                if admit {
                    served.push(json!(key));
                }
                carried["rollout"]["rustGroups"] = Value::Array(served);
            }
            Ok(carried)
        })?;
    let after = value.effective;
    let target: Vec<String> = after
        .pointer("/rollout/rustGroups")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let restart = live_restart(context, &target);
    let gaps = crate::watchdog::rollout_scope_gaps(&after);
    let reply = json!({
        "ok": true,
        "conversation": key,
        "action": if admit { "admit" } else { "remove" },
        "changed": value.changed,
        "revoked": value.revoked,
        "liveRestart": restart,
        "scope": { "notAllowed": gaps.not_allowed, "notServed": gaps.not_served },
    });
    Ok(CommitOutcome {
        value: reply,
        config_diff,
    })
}

pub(crate) fn change_conversation_scope(
    context: &RuntimeContext,
    conversation: &str,
    action: &str,
) -> Result<Value, SocialError> {
    change_conversation_scope_waiting_with(
        context,
        conversation,
        action,
        Duration::from_secs(10),
        StopTracker::global(),
        default_stopper(),
    )
}

pub(crate) fn change_conversation_scope_waiting_with(
    context: &RuntimeContext,
    conversation: &str,
    action: &str,
    limit: Duration,
    tracker: &Arc<StopTracker>,
    stopper: &Arc<dyn SessionStopper>,
) -> Result<Value, SocialError> {
    let body = json!({
        "conversation": conversation,
        "action": action,
        "confirm": true,
    });
    let result = commit_conversation_scope_with(context, &body, tracker, stopper)
        .map(|outcome| outcome.value)
        .map_err(|err| SocialError::from_http(err.into_http()));
    let stopped = tracker.wait(limit);
    result.map(|mut reply| {
        if !stopped {
            reply["sessionStops"] = json!("unfinished: check the retired sessions' tasks");
        }
        reply
    })
}

#[cfg(test)]
thread_local! {
    static BEFORE_ACCESS_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce(&str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn fire_before_access_publish(scope: &str) {
    if let Some(hook) = BEFORE_ACCESS_PUBLISH.with(|slot| slot.borrow_mut().take()) {
        hook(scope);
    }
}

#[cfg(test)]
thread_local! {
    static ISOLATED_UNDO_WRITE_FAIL: std::cell::RefCell<Option<(String, String)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn take_undo_write_error(
    slot: &'static std::thread::LocalKey<std::cell::RefCell<Option<(String, String)>>>,
    file: &str,
) -> Option<String> {
    slot.with(|cell| {
        let mut borrow = cell.borrow_mut();
        if borrow.as_ref().is_some_and(|(target, _)| target == file) {
            borrow.take().map(|(_, error)| error)
        } else {
            None
        }
    })
}

struct PreparedIsolatedUndo {
    file: String,
    area: RuntimeArea,
    relative: &'static str,
    snapshot: Option<String>,
    text: String,
}

impl PreparedIsolatedUndo {
    fn write(
        &self,
        context: &RuntimeContext,
        authority: &crate::runtime::AuthorityGuard<'_>,
    ) -> Result<Option<ConfigDiff>, String> {
        #[cfg(test)]
        if let Some(error) = take_undo_write_error(&ISOLATED_UNDO_WRITE_FAIL, &self.file) {
            return Err(error);
        }
        if self.file == "config/config.json" {
            write_selected_config_text_with_authority(context, &self.text, Some(authority))
                .map(Some)
        } else {
            context.write_atomic(self.area, self.relative, self.text.as_bytes())?;
            Ok(None)
        }
    }

    fn rollback(
        &self,
        context: &RuntimeContext,
        authority: &crate::runtime::AuthorityGuard<'_>,
    ) -> Result<(), String> {
        // A failed sync may have happened after the atomic replacement. Include the last
        // attempted target, leaving a file alone if its original bytes are still there.
        if context.read_optional_text(self.area, self.relative)? == self.snapshot {
            return Ok(());
        }
        match &self.snapshot {
            Some(snapshot) => context.write_atomic_from(
                self.area,
                self.relative,
                &mut snapshot.as_bytes(),
                Some(authority),
            ),
            None => context.remove_file(self.area, self.relative),
        }
    }
}

pub(crate) fn commit_audit_undo(
    context: &RuntimeContext,
    body: &str,
) -> Result<CommitOutcome<Value>, CommitError> {
    let req: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
    let id = req.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id.is_empty() {
        return Err(CommitError::plain(400, "需要 id"));
    }
    let confirm = crate::settings::confirm_field(&req)?;
    let entry = crate::console::audit_recent(context, 500)
        .map_err(|e| CommitError::plain(503, e))?
        .into_iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(id))
        .ok_or_else(|| CommitError::plain(404, format!("找不到审计记录 {id}")))?;
    let files = entry
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| CommitError::plain(400, "invalid audit file list"))?;
    // V1 inferred security changes from two complete config documents. A v2 bootstrap
    // backup cannot supply policy defaults, even if the receipt is empty.
    let policy = match entry.get("version") {
        None if entry.get("settingsChanges").is_none() => None,
        Some(version) if version == 1 && entry.get("settingsChanges").is_none() => None,
        Some(version) if version == 2 => {
            let rows = entry["settingsChanges"]
                .as_array()
                .filter(|rows| rows.iter().all(|row| row.get("priorRevision").is_some()))
                .ok_or_else(|| CommitError::plain(400, "invalid audit settings changes"))?;
            Some(
                rows.iter()
                    .map(|row| serde_json::from_value::<PolicyChange>(row.clone()))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| CommitError::plain(400, "invalid audit settings changes"))?,
            )
        }
        _ => return Err(CommitError::plain(409, "unsupported audit format")),
    };
    if entry.get("path").and_then(Value::as_str) == Some("/api/console/token") {
        return Err(CommitError::plain(
            409,
            "控制台访问令牌的修改不能撤销（会恢复被替换的旧令牌）；如需更换请重新设置令牌",
        ));
    }
    if files.is_empty() && policy.as_ref().is_none_or(Vec::is_empty) {
        return Err(CommitError::plain(
            409,
            format!("审计记录 {id} 没有改动文件或设置，没有可恢复的内容"),
        ));
    }
    commit_isolated_audit_undo(context, id, confirm, files, policy)
}

fn validate_isolated_audit_backups(
    context: &RuntimeContext,
    files: &[Value],
) -> Result<Vec<(String, String)>, CommitError> {
    let mut pending: Vec<(String, String)> = Vec::with_capacity(files.len());
    for f in files {
        let file = f.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let backup = f.get("backup").and_then(|v| v.as_str()).unwrap_or("");
        if !["config/config.json", "data/role-map.json"].contains(&file) {
            return Err(CommitError::plain(
                400,
                format!("拒绝恢复未声明的文件：{file}"),
            ));
        }
        if pending.iter().any(|(existing, _)| existing == file) {
            return Err(CommitError::plain(
                400,
                format!("审计记录包含重复的目标文件：{file}"),
            ));
        }
        if !crate::console::audit_backup_allowed(context, backup) {
            return Err(CommitError::plain(
                400,
                format!("拒绝恢复 audit-blobs 之外的文件：{backup}"),
            ));
        }
        let old = context
            .read_text(RuntimeArea::Data, backup)
            .map_err(|e| CommitError::plain(500, format!("读备份失败 {backup}: {e}")))?;
        let parsed =
            serde_json::from_str::<Value>(old.trim_start_matches('\u{feff}')).map_err(|_| {
                CommitError::plain(500, format!("备份内容不是合法 JSON，拒绝写入：{backup}"))
            })?;
        // Canonical validation belongs to effective_config_with under the gate. Stored
        // values can legitimately supersede an obsolete file value in a legacy backup.
        if file == "config/config.json" && !parsed.is_object() {
            return Err(CommitError::plain(
                500,
                format!("备份不是可加载的运行配置，拒绝写入：{backup}"),
            ));
        }
        pending.push((file.to_string(), old));
    }
    Ok(pending)
}

fn matches_legacy_registry_free(current: &str, expected: &str) -> bool {
    const ADDED_BATCHES: &[&[&str]] = &[
        // #237 route-list addition (targeted pre-upgrade case)
        &["/harness/routes"],
        // #560 / #193 / #527 recent ordinary registry additions
        &[
            "/harness/contextTokens",
            "/harness/historyShare",
            "/harness/maxTokens",
            "/harness/summaries",
            "/voice/autoReadback",
            "/voice/stt/enabled",
            "/voice/stt/helper",
            "/voice/stt/maxBytes",
            "/voice/stt/maxSeconds",
            "/voice/stt/timeoutMs",
            "/voice/tts/enabled",
            "/voice/tts/endpoint",
            "/voice/tts/maxChars",
            "/voice/tts/promptLang",
            "/voice/tts/promptText",
            "/voice/tts/refAudio",
            "/voice/tts/textLang",
            "/voice/tts/timeoutMs",
        ],
        // #23 / #26 / #22 / #458 / #443 additions
        &[
            "/gateway/kind",
            "/harness/apiBaseUrl",
            "/memory/autoFlush/contextPct",
            "/memory/autoFlush/enabled",
            "/memory/autoFlush/maxSessionsPerDay",
            "/memory/autoFlush/minIntervalMinutes",
            "/memory/cards/maxTokens",
            "/memory/cards/privateApproval",
            "/memory/digest/dailyTokenCap",
            "/memory/digest/maxInputChars",
            "/memory/inject/relatedTopK",
            "/memory/layers/conversationTokens",
            "/memory/layers/identityTokens",
            "/memory/layers/materialItems",
            "/memory/layers/materialTokens",
            "/memory/layers/relationshipTokens",
            "/rules/boundary/encourageOtherRelationships",
            "/rules/boundary/pushBack",
            "/rules/triggered/admitAi",
            "/rules/triggered/crisis",
            "/rules/triggered/crisisAlert",
        ],
        // #162 / #34 additions
        &[
            "/harness/firstRoute",
            "/reminders/maxAheadDays",
            "/reminders/maxPerConversation",
            "/reminders/maxTotal",
            "/reminders/minRepeatMinutes",
        ],
    ];
    let current_pointers = crate::settings::ordinary_registry_pointers();
    // Check excluding `/harness/routes` alone first, then cumulative historical batches.
    let mut excluded: Vec<&str> = Vec::new();
    for (idx, batch) in ADDED_BATCHES.iter().enumerate() {
        excluded.extend_from_slice(batch);
        let pointers = current_pointers
            .iter()
            .copied()
            .filter(|ptr| !excluded.contains(ptr));
        if crate::console::config_registry_free_sha_for(current, pointers).as_deref()
            == Some(expected)
        {
            return true;
        }
        // Pre-#527 registries also stripped `/engineDefault`.
        if idx >= 1 {
            let pointers_with_legacy_engine = current_pointers
                .iter()
                .copied()
                .filter(|ptr| !excluded.contains(ptr))
                .chain(std::iter::once("/engineDefault"));
            if crate::console::config_registry_free_sha_for(current, pointers_with_legacy_engine)
                .as_deref()
                == Some(expected)
            {
                return true;
            }
        }
    }
    false
}

fn config_matches_audit_digest(f: &Value, current: &str) -> bool {
    let after_sha_matches = || {
        f.get("afterSha").and_then(Value::as_str)
            == Some(crate::console::sha256_hex(current).as_str())
    };
    let Some(expected) = f.get("afterRegistryFreeSha").and_then(Value::as_str) else {
        return after_sha_matches();
    };
    if let Some(recorded_pointers) = f
        .get("afterRegistryPointers")
        .and_then(Value::as_array)
        .filter(|arr| arr.iter().all(Value::is_string))
    {
        let pointers = recorded_pointers.iter().filter_map(Value::as_str);
        return crate::console::config_registry_free_sha_for(current, pointers).as_deref()
            == Some(expected)
            || crate::console::config_registry_free_sha(current).as_deref() == Some(expected)
            || after_sha_matches();
    }
    crate::console::config_registry_free_sha(current).as_deref() == Some(expected)
        || after_sha_matches()
        || matches_legacy_registry_free(current, expected)
}

fn same_legacy_policy(recorded: &Value, effective: &Value) -> bool {
    // An unusable but nonempty allow list must never compare equal to an unrestricted empty list.
    for root in ["allow", "deny"] {
        for kind in ["group", "private"] {
            if policy_list(recorded, root, kind).unwrap_or_default()
                != policy_list(effective, root, kind).unwrap_or_default()
            {
                return false;
            }
        }
    }
    settings::registry()
        .filter(|setting| setting.confirmed())
        .all(|setting| {
            if setting.key == "rollout.rustGroups" {
                setting.found_in(recorded) == setting.found_in(effective)
            } else {
                setting.read(recorded) == setting.read(effective)
            }
        })
}

fn matches_config_after(
    context: &RuntimeContext,
    target: &Value,
    current: &str,
    effective: &Value,
    legacy: bool,
) -> Result<bool, CommitError> {
    let parse = |text: &str| {
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
            .map_err(|_| CommitError::plain(503, "runtime config is invalid"))
    };
    let raw = parse(current)?;
    let policy_matches = |doc: &Value| !legacy || same_legacy_policy(doc, effective);
    if config_matches_audit_digest(target, current) && policy_matches(&raw) {
        return Ok(true);
    }

    // Migration can remove both policy pointers and their original aliases. Authenticate the
    // pre-strip bytes with the old digest, then independently compare today's bootstrap and
    // effective policy. Never publish the private copy or use it as a source of restored values.
    let Some(original) =
        settings::original_settings_config(context).map_err(SocialError::Unavailable)?
    else {
        return Ok(false);
    };
    if !config_matches_audit_digest(target, &original) {
        return Ok(false);
    }
    let original = parse(&original)?;
    let bootstrap = |doc: &Value| {
        let pointers = settings::registry()
            .filter(|setting| !setting.secret)
            .flat_map(|setting| std::iter::once(setting.pointer).chain(setting.kind.alias()))
            .chain(settings::RETIRED_HARNESS_POINTERS);
        settings::registry_free_for(doc, pointers)
    };
    Ok(bootstrap(&raw) == bootstrap(&original) && policy_matches(&original))
}

fn snapshot_isolated_undo_targets(
    context: &RuntimeContext,
    files: &[Value],
    pending: Vec<(String, String)>,
    effective: &Value,
    legacy: bool,
) -> Result<Vec<PreparedIsolatedUndo>, CommitError> {
    let mut targets = Vec::with_capacity(pending.len());
    for (f, (file, text)) in files.iter().zip(pending) {
        let (area, relative) =
            crate::console::isolated_audit_file(&file).expect("declared file checked above");
        let snapshot = context
            .read_optional_text(area, relative)
            .map_err(|_| CommitError::plain(503, "selected runtime audit target is unavailable"))?;
        let current = snapshot.as_deref().unwrap_or_default();
        let unchanged = if file == "config/config.json" {
            matches_config_after(context, f, current, effective, legacy)?
        } else {
            f.get("afterSha").and_then(Value::as_str)
                == Some(crate::console::sha256_hex(current).as_str())
        };
        if !unchanged {
            return Err(CommitError::plain(
                409,
                format!(
                    "{file} 在这条审计记录之后又被修改过，撤销会覆盖之后的变更；请先撤销更新的记录"
                ),
            ));
        }
        targets.push(PreparedIsolatedUndo {
            file,
            area,
            relative,
            snapshot,
            text,
        });
    }
    Ok(targets)
}

fn keep_audit_members(
    current: &Value,
    effective: &Value,
    restored: &mut Value,
) -> Result<Vec<&'static str>, CommitError> {
    let blocked = |key: &str| {
        CommitError::plain(
            409,
            format!("the backup cannot keep the current value of {key}; nothing was undone"),
        )
    };
    // Catch scalar parent collisions for database-only settings without copying them into the file.
    settings::keep_registry_values(effective, &mut restored.clone()).map_err(blocked)?;
    let mut kept = settings::keep_registry_values(current, restored).map_err(blocked)?;
    kept.retain(|key| !settings::find(key).is_some_and(|setting| setting.confirmed()));
    for pointer in audit_credential_pointers() {
        if !settings::keep_pointer(current, restored, pointer) {
            return Err(blocked(pointer));
        }
    }
    Ok(kept)
}

enum PolicyUndo {
    Legacy(Vec<(&'static Setting, Value)>),
    Revisions(Vec<PolicyChange>),
}

impl PolicyUndo {
    fn preview(
        &self,
        context: &RuntimeContext,
    ) -> Result<Vec<(&'static Setting, Option<Value>)>, CommitError> {
        match self {
            Self::Legacy(changes) => Ok(changes
                .iter()
                .map(|(setting, value)| (*setting, Some(value.clone())))
                .collect()),
            Self::Revisions(changes) if changes.is_empty() => Ok(Vec::new()),
            Self::Revisions(changes) => Ok(settings::policy_undo_changes(context, changes)?),
        }
    }

    fn apply(
        self,
        context: &RuntimeContext,
        authority: &crate::runtime::AuthorityGuard<'_>,
    ) -> Result<PolicyReceipt, (u16, String)> {
        match self {
            Self::Legacy(changes) => settings::apply_policy_changes(
                context,
                changes,
                "administrator",
                "audit-undo",
                authority,
            ),
            Self::Revisions(changes) => {
                settings::apply_policy_undo(context, &changes, "administrator", authority)
            }
        }
    }
}

struct UndoPublication {
    config_diff: Option<ConfigDiff>,
    pending: Option<String>,
    cleanup_error: Option<String>,
}

/// File writes are reversible until the single policy transaction commits. Hold transport
/// authority through both publications and rollback so no send observes a transient policy.
fn publish_audit_undo(
    context: &RuntimeContext,
    targets: &[PreparedIsolatedUndo],
    policy: PolicyUndo,
    previewed: &[(&'static Setting, Option<Value>)],
    access: PendingAccess,
) -> Result<UndoPublication, CommitError> {
    let authority = context
        .authority_gate()
        .map_err(|error| access.abort(context, CommitError::plain(503, error), false))?;
    let mut config_diff = None;
    let mut attempted = 0;
    let mut store_attempted = false;
    let result = (|| -> Result<Option<PolicyReceipt>, CommitError> {
        for target in targets {
            attempted += 1;
            let diff = target.write(context, &authority).map_err(|error| {
                CommitError::plain(500, format!("写回失败 {}: {error}", target.file))
            })?;
            config_diff = merge_diffs(config_diff.take(), diff);
        }
        if previewed.is_empty() {
            return Ok(None);
        }
        store_attempted = true;
        Ok(Some(policy.apply(context, &authority)?))
    })();
    let receipt = match result {
        Ok(receipt) => receipt,
        Err(mut error) => {
            let mut uncertain =
                store_attempted && settings::holds_any(context, previewed).unwrap_or(true);
            if !uncertain {
                for target in targets[..attempted].iter().rev() {
                    match target.rollback(context, &authority) {
                        Ok(()) if target.file == "config/config.json" => config_diff = None,
                        Ok(()) => {}
                        Err(rollback) => {
                            error.message.push_str(&format!(
                                "；回滚已写文件失败：{} ({rollback})",
                                target.file
                            ));
                            uncertain = true;
                        }
                    }
                }
            }
            drop(authority);
            error.config_diff = config_diff;
            return Err(access.abort(context, error, uncertain));
        }
    };
    drop(authority);
    let cleanup_error = receipt.and_then(|receipt| {
        config_diff = merge_diffs(config_diff.take(), ConfigDiff::policy(receipt.changes));
        receipt.cleanup_error
    });
    let pending = access.published(&config_diff)?;
    Ok(UndoPublication {
        config_diff,
        pending,
        cleanup_error,
    })
}

fn commit_isolated_audit_undo(
    context: &RuntimeContext,
    id: &str,
    confirm: bool,
    files: &[Value],
    changes: Option<Vec<PolicyChange>>,
) -> Result<CommitOutcome<Value>, CommitError> {
    let backups = validate_isolated_audit_backups(context, files)?;
    let _restore_gate =
        crate::restore::access_lease(context).map_err(SocialError::Unavailable)?;
    let interaction = crate::closed_agent::lock(context).map_err(SocialError::Unavailable)?;
    let observation = finish_pending_before_change(context, &interaction)?;
    let (before, after, restored, settings_kept, publication, wake_error) = {
        let _gate = acquire_gate(context)?;
        let current = raw_config_object(context)?;
        let effective = context
            .overlay_config_checked(current.clone())
            .map_err(SocialError::Unavailable)?;
        let before = context
            .normalized_config(&effective)
            .map_err(|e| CommitError::plain(503, e))?;
        let mut targets =
            snapshot_isolated_undo_targets(context, files, backups, &effective, changes.is_none())?;
        let config = targets
            .iter_mut()
            .find(|target| target.file == "config/config.json");
        let mut restored_config = match &config {
            Some(target) => serde_json::from_str(target.text.trim_start_matches('\u{feff}'))
                .map_err(|_| CommitError::plain(500, "备份内容不是合法 JSON"))?,
            None => current.clone(),
        };
        let policy = match changes {
            Some(changes) => PolicyUndo::Revisions(changes),
            None if config.is_some() => PolicyUndo::Legacy(settings::security_restore(
                context,
                &current,
                &restored_config,
            )?),
            None => PolicyUndo::Legacy(Vec::new()),
        };
        let previewed = policy.preview(context)?;
        confirm_changes(confirm, &previewed)?;
        let has_config = config.is_some();
        let settings_kept = if let Some(target) = config {
            let kept = keep_audit_members(&current, &effective, &mut restored_config)?;
            target.text = serde_json::to_string_pretty(&restored_config)
                .map_err(|e| CommitError::plain(500, e.to_string()))?;
            kept
        } else {
            Vec::new()
        };
        let after = context
            .effective_config_with(&restored_config, &previewed)
            .map_err(|e| CommitError::plain(503, format!("读取恢复后的配置失败：{e}")))?;
        let access = if has_config || !previewed.is_empty() {
            PendingAccess::prepare(context, &before, &after, "audit-undo", &[], observation)?
        } else {
            PendingAccess {
                record: None,
                affinity: None,
            }
        };
        let publication = publish_audit_undo(context, &targets, policy, &previewed, access)?;
        let wake_error = if before["socialV2"]["wake"] != after["socialV2"]["wake"] {
            reconcile_default_wake_configs(context, Some(&before)).err()
        } else {
            None
        };
        let restored: Vec<_> = targets.into_iter().map(|target| target.file).collect();
        (
            before,
            after,
            restored,
            settings_kept,
            publication,
            wake_error,
        )
    };
    let UndoPublication {
        config_diff,
        pending,
        cleanup_error,
    } = publication;
    let (revoked, failures) = if pending.is_some() {
        finish_access_change(
            context,
            &interaction,
            &before,
            &after,
            "audit-undo",
            pending,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    drop(interaction);
    if !failures.is_empty() {
        return Err(CommitError::with_diff(
            500,
            format!(
                "已撤销修改，但立即撤销访问权限未完成：{}",
                failures.join("；")
            ),
            config_diff,
        ));
    }
    if let Some(error) = cleanup_error {
        return Err(CommitError::with_diff(503, error, config_diff));
    }
    if let Some(error) = wake_error {
        let (status, error) = error.into_http();
        return Err(CommitError::with_diff(
            status,
            format!(
                "configuration restored but inherited wake plans could not be refreshed: {error}"
            ),
            config_diff,
        ));
    }
    Ok(CommitOutcome {
        value: json!({
            "ok": true,
            "id": id,
            "restored": restored,
            "revoked": revoked,
            "settingsKept": settings_kept,
        }),
        config_diff,
    })
}

/// 允许通过对话修改的配置项（白名单，前缀/全路径精确匹配）。
pub(crate) const SETTINGS_WRITABLE: [&str; 3] = [
    "socialV2.context.wakeMaxChars",
    "socialV2.context.wakeRecentLimit",
    "role.maxInjectChars",
];

const SETTINGS_READONLY_HINT: &str =
    "名单白名单、主人账号、引擎与网关地址、控制台令牌及各类本地路径仅允许在本地界面改动";

const SETTINGS_SECRET_MARKER: &str = "(已隐藏)";

pub(crate) const SETTINGS_READ_REFUSED: &str =
    "当前工具只准查阅允许借对话修改的配置项；若要查看清单请不传项名调用读取接口";

pub(crate) const SETTINGS_STORE_UNAVAILABLE: &str = "设置存储暂时不可用，这次没有改动";

fn settings_applies_note(applies: &str) -> &'static str {
    match applies {
        "live" => "已立即生效",
        "next wake" => "下次唤醒时生效",
        _ => "重启后生效",
    }
}

/// A secret config path: everything under `security.*`, and every path with a segment (lower case,
/// `-` and `_` removed) that ends in token(s), secret(s), password, passwd, apikey(s), key(s) or
/// credential(s).
pub(crate) fn setting_is_secret(path: &str) -> bool {
    if path
        .split('.')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("security"))
    {
        return true;
    }
    path.split('.').any(|segment| {
        let segment: String = segment
            .chars()
            .filter(|c| *c != '-' && *c != '_')
            .collect::<String>()
            .to_lowercase();
        [
            "token",
            "tokens",
            "secret",
            "secrets",
            "password",
            "passwd",
            "apikey",
            "apikeys",
            "key",
            "keys",
            "credential",
            "credentials",
        ]
        .iter()
        .any(|suffix| segment.ends_with(suffix))
    })
}

pub(crate) fn redact_setting(path: &str, value: Value) -> Value {
    if setting_is_secret(path) {
        return json!(SETTINGS_SECRET_MARKER);
    }
    match value {
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(name, member)| {
                    let redacted = redact_setting(&format!("{path}.{name}"), member);
                    (name, redacted)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redact_setting(path, item))
                .collect(),
        ),
        other => other,
    }
}

pub(crate) fn is_setting_writable(path: &str) -> bool {
    let p = path.trim();
    if p.is_empty() {
        return false;
    }
    let lower = p.to_lowercase();
    for bad in [
        "allow",
        "token",
        "secret",
        "password",
        "path",
        "ownerqq",
        "dbpath",
        "consoletoken",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    if p.starts_with("snowluma.") || p.starts_with("gateway.") {
        return false;
    }
    SETTINGS_WRITABLE.contains(&p)
}

fn read_setting_path(cfg: &Value, path: &str) -> Option<Value> {
    if let Some(value) = path.split('.').try_fold(cfg, |cur, key| cur.get(key)) {
        return Some(value.clone());
    }
    let (group, default) = match path {
        "socialV2.context.wakeMaxChars" => ("context", json!(6000)),
        "socialV2.context.wakeRecentLimit" => ("context", json!(4)),
        "role.maxInjectChars" => return Some(json!(6000)),
        _ => return None,
    };
    if cfg.get("socialV2").and_then(|v| v.get(group)).is_none() {
        Some(default)
    } else {
        None
    }
}

fn validate_writable_setting(path: &str, value: &Value) -> Result<i64, String> {
    let (min, max) = match path {
        "socialV2.context.wakeMaxChars" => (500_i64, 20_000_i64),
        "socialV2.context.wakeRecentLimit" => (0_i64, 20_i64),
        "role.maxInjectChars" => (1_000_i64, 20_000_i64),
        _ => return Err(format!("{path} 不支持修改")),
    };
    value
        .as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{path} 必须是 {min} 到 {max} 的整数"))
}

fn write_setting_path(context: &RuntimeContext, path: &str, value: &Value) -> Result<(), String> {
    let validated = json!(validate_writable_setting(path, value)?);
    let mut file = read_raw_for_edit(context, ConfigBase::RawObject)
        .map_err(|_| "selected runtime config is unavailable".to_string())?;
    if !file.is_object() {
        return Err("selected runtime config is invalid".to_string());
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut node = &mut file;
    for (i, k) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            if let Some(obj) = node.as_object_mut() {
                obj.insert(k.to_string(), validated.clone());
            }
            break;
        }
        let obj = node
            .as_object_mut()
            .ok_or_else(|| format!("{path} 的路径中段不是对象"))?;
        if !obj.get(*k).map(|v| v.is_object()).unwrap_or(false) {
            obj.insert(k.to_string(), json!({}));
        }
        node = obj
            .get_mut(*k)
            .ok_or_else(|| format!("{path} 的路径段 {k} 写入失败"))?;
    }
    let _diff = write_config_json(context, &file)?;
    Ok(())
}

/// `settings-get` / `settings-set` for a caller that already proved owner-private authority.
pub(crate) fn settings_action(
    action: &str,
    b: &Value,
    cfg: &Value,
    context: &RuntimeContext,
) -> Result<Value, (u16, String)> {
    if action == "settings-get" {
        let path = b
            .get("settingKey")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if path.is_empty() {
            let mut all = serde_json::Map::new();
            for p in SETTINGS_WRITABLE {
                if let Some(v) = read_setting_path(cfg, p) {
                    all.insert(p.to_string(), redact_setting(p, v));
                }
            }
            let mut writable: Vec<String> =
                SETTINGS_WRITABLE.iter().map(|p| p.to_string()).collect();
            for setting in crate::settings::chat_registry() {
                let name = setting.chat_name();
                all.insert(name.clone(), redact_setting(&name, setting.read(cfg)));
                writable.push(name);
            }
            return Ok(json!({
                "ok": true,
                "settings": all,
                "writable": writable,
                "readonly": SETTINGS_READONLY_HINT,
            }));
        }
        if setting_is_secret(&path) {
            return Err((403, SETTINGS_READ_REFUSED.to_string()));
        }
        if let Some(setting) = crate::settings::chat_setting(&path) {
            let value = redact_setting(&path, setting.read(cfg));
            return Ok(json!({"ok": true, "key": path, "writable": true, "value": value}));
        }
        if !SETTINGS_WRITABLE.contains(&path.as_str()) {
            return Err((403, SETTINGS_READ_REFUSED.to_string()));
        }
        let mut result = json!({
            "ok": true,
            "key": path,
            "writable": is_setting_writable(&path),
        });
        if let Some(value) = read_setting_path(cfg, &path) {
            result["value"] = redact_setting(&path, value);
        }
        return Ok(result);
    }
    let path = b
        .get("settingKey")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if let Some(setting) =
        crate::settings::chat_setting(&path).filter(|_| !setting_is_secret(&path))
    {
        let value = b.get("value").cloned().unwrap_or(Value::Null);
        let applied = crate::settings::apply(context, setting.key, &value, "owner", "chat")
            .map_err(|(status, _)| {
                if status == 400 {
                    (400, setting.chat_requirement())
                } else {
                    (503, SETTINGS_STORE_UNAVAILABLE.to_string())
                }
            })?;
        let reply = json!({
            "ok": true,
            "key": path,
            "value": applied.value,
            "changed": applied.changed,
            "hot": setting.applies != "restart",
            "note": settings_applies_note(setting.applies),
        });
        return Ok(reply);
    }
    if !is_setting_writable(&path) {
        return Err((
            403,
            "禁止在对话中更改此项（仅允许调整 settings_get 列出的配置；白名单、访问令牌及路径类须本地修改）"
                .to_string(),
        ));
    }
    let value = b.get("value").cloned().unwrap_or(Value::Null);
    write_setting_path(context, &path, &value).map_err(|e| (400, e))?;
    crate::safe_eprintln!("[console] settings 改了 {path} -> {value}");
    Ok(json!({
        "ok": true,
        "key": path,
        "value": value,
        "hot": true,
        "note": "已立即生效",
    }))
}

/// Chat settings transaction invoked from `memory_actions` holding `locks/restore-writers.lock`
/// (shared) and `config_gate` (`locks/social-v2.lock`). Reconciles inherited wake plans under the
/// same `config_gate` when a wake-timing setting changes.
pub(crate) fn commit_chat_settings(
    action: &str,
    b: &Value,
    cfg: &Value,
    context: &RuntimeContext,
    held_gate: Option<&Gate>,
) -> Result<CommitOutcome<Value>, CommitError> {
    let _local_gate = if held_gate.is_none() && action == "settings-set" {
        acquire_config_gate(context)?
    } else {
        None
    };
    let before_text = (action == "settings-set")
        .then(|| read_config_before(context))
        .transpose()?;
    let mut reply = settings_action(action, b, cfg, context)?;
    let config_diff = match before_text {
        Some(before) => {
            let after = read_config_before(context)?;
            (after != before).then_some(ConfigDiff {
                before,
                after,
                settings_changes: Vec::new(),
            })
        }
        None => None,
    };
    if action == "settings-set"
        && reply["changed"] == true
        && reply["key"]
            .as_str()
            .and_then(crate::settings::chat_setting)
            .is_some_and(|s| crate::settings::wake_timing::refreshes_default_plan(s.key))
        && reconcile_default_wake_configs(context, None).is_err()
    {
        reply["note"] = json!(format!(
            "{}；设置已保存，这次未能同步默认唤醒计划",
            reply["note"].as_str().unwrap_or("")
        ));
    }
    Ok(CommitOutcome {
        value: reply,
        config_diff,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let safe: String = label
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let dir = crate::install_root::development_root(std::env::temp_dir().join(format!(
                "her-config-tx-{}-{}-{safe}",
                std::process::id(),
                crate::parity_clock::now_ms()
            )));
            let _ = std::fs::remove_dir_all(&dir);
            for sub in ["config", "data", "resources", "logs", "user/dsh"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(label: &str, cfg: Value) -> (TestDir, RuntimeContext) {
        let root = TestDir::new(label);
        let mut config = cfg;
        if config.get("consoleToken").is_none() {
            config["consoleToken"] = json!("fixture-config-tx-token-abcdefgh");
        }
        std::fs::write(
            root.0.join("config/config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            r#"{"paused":false,"conversations":{}}"#,
        )
        .unwrap();
        std::fs::write(
            root.0.join("dependencies.json"),
            json!({
                "dsh": "http://127.0.0.1:1",
                "model": "http://127.0.0.1:1",
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        (root, context)
    }

    #[test]
    fn write_selected_config_text_returns_exact_before_and_after_diff() {
        let (root, context) = fixture(
            "diff-exact",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "notes": "before"
            }),
        );
        let before = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
        let mut next: Value = serde_json::from_str(&before).unwrap();
        next["notes"] = json!("after");
        let after_text = serde_json::to_string_pretty(&next).unwrap();

        let diff = write_selected_config_text(&context, &after_text).unwrap();
        assert_eq!(diff.before, before);
        assert_eq!(diff.after, after_text);
        assert_eq!(
            std::fs::read_to_string(root.0.join("config/config.json")).unwrap(),
            after_text
        );
    }

    #[test]
    fn commit_page_config_records_only_the_bootstrap_edit() {
        let (root, context) = fixture(
            "page-diff-pre-store",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "socialV2": { "initialPromptMaxChars": 3000 }
            }),
        );
        let initial = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();

        let outcome = commit_page_config(&context, |ctx| {
            let base = raw_config_object(ctx).map_err(SocialError::into_http)?;
            let mut next = base.clone();
            next["socialV2"]["initialPromptMaxChars"] = json!(5000);
            let carried = json!({ "socialV2": { "reply": { "wakeQuietMs": 4500 } } });
            Ok(PageConfigWrite {
                file: next,
                base_for_changes: base,
                carried,
                confirm: false,
                check_canonical_before_store: true,
                keep_stored_always: false,
                prior_wake: None,
                keep_error_fmt: |key| (400, format!("cannot hold {key}")),
                isolated_write_error_503: false,
                wake_error_prefix: "",
                finish: Box::new(|_, file| Ok(file.clone())),
            })
        })
        .unwrap();

        let diff = outcome.config_diff.expect("page commit returns diff");
        assert_eq!(diff.before, initial);
        let after_json: Value = serde_json::from_str(&diff.after).unwrap();
        assert_eq!(after_json["socialV2"]["initialPromptMaxChars"], 5000);
        assert!(after_json.pointer("/socialV2/reply/wakeQuietMs").is_none());
        assert_eq!(
            context.load_config_document().unwrap()["socialV2"]["reply"]["wakeQuietMs"],
            4500
        );
        assert!(
            diff.settings_changes.is_empty(),
            "ordinary settings use settings history"
        );
    }

    #[test]
    fn concurrent_lock_ordering_holds_config_gate_before_store_gate() {
        let (_root, context) = fixture(
            "lock-order",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42, 43], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42", "group:43"] }
            }),
        );
        let gate = acquire_gate(&context).unwrap();
        let outcome = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                commit_conversation_scope(
                    &context,
                    &json!({ "conversation": "group:43", "action": "remove", "confirm": true }),
                )
            });
            std::thread::sleep(Duration::from_millis(250));
            assert!(
                !worker.is_finished(),
                "config_tx must wait on held config_gate"
            );
            let store_gate =
                context.open_locked_file(RuntimeArea::Data, "locks/settings-store.lock");
            assert!(
                store_gate.is_ok(),
                "config_tx must not hold store_gate while waiting on config_gate"
            );
            drop(store_gate);
            drop(gate);
            worker.join().unwrap()
        });
        let outcome = outcome.unwrap();
        assert_eq!(
            outcome.value["changed"],
            json!(["allow.groups", "rollout.rustGroups"])
        );
        assert!(outcome.config_diff.is_some());

        // Held closed_agent lock blocks access commits before touching config_gate or store_gate.
        let interaction = crate::closed_agent::lock(&context).unwrap();
        let blocked = commit_whitelist(
            &context,
            &json!({ "allow": { "groups": [] }, "confirm": true }),
        );
        drop(interaction);
        assert_eq!(blocked.unwrap_err().status, 503);
    }

    #[test]
    fn failed_store_commit_cleans_up_pending_revocation_and_leaves_config_untouched() {
        let (root, context) = fixture(
            "rollback-store-fail",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42"] }
            }),
        );
        let before = std::fs::read(root.0.join("config/config.json")).unwrap();
        // Seed store first so FAIL_BEFORE_AUDIT triggers inside write_store_with.
        let _ = commit_page_config(&context, |ctx| {
            let base = raw_config_object(ctx).map_err(SocialError::into_http)?;
            Ok(PageConfigWrite {
                file: base.clone(),
                base_for_changes: base,
                carried: json!({ "socialV2": { "reply": { "wakeQuietMs": 4500 } } }),
                confirm: false,
                check_canonical_before_store: true,
                keep_stored_always: false,
                prior_wake: None,
                keep_error_fmt: |key| (400, key.to_string()),
                isolated_write_error_503: false,
                wake_error_prefix: "",
                finish: Box::new(|_, _| Ok(json!({"ok": true}))),
            })
        })
        .unwrap();
        assert_eq!(
            std::fs::read(root.0.join("config/config.json")).unwrap(),
            before
        );

        crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(true));
        let failed = commit_conversation_scope(
            &context,
            &json!({ "conversation": "group:42", "action": "remove", "confirm": true }),
        );
        crate::settings::FAIL_BEFORE_AUDIT.with(|fail| fail.set(false));

        assert_eq!(failed.unwrap_err().status, 503);
        assert_eq!(
            std::fs::read(root.0.join("config/config.json")).unwrap(),
            before,
            "failed store commit must leave config.json unchanged"
        );
        let pending_file = root.0.join("data").join(social_state::PENDING_REVOCATIONS);
        let pending: Value = if pending_file.exists() {
            serde_json::from_slice(&std::fs::read(&pending_file).unwrap()).unwrap()
        } else {
            json!({ "pending": [] })
        };
        assert_eq!(
            pending["pending"],
            json!([]),
            "uncommitted store failure must clean up its pending revocation"
        );
    }

    #[test]
    fn commit_chat_settings_reconciles_wake_plans_and_guards_secrets() {
        let (_root, context) = fixture(
            "chat-wake-sync",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [101], "private": [7001] }
            }),
        );
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                json!({
                    "conversations": {
                        "group:101": {
                            "wakeConfig": {
                                "confirmedBy": "default",
                                "batchWindowMs": 3000
                            }
                        }
                    }
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let gate = acquire_gate(&context).unwrap();
        let cfg = context.load_config().unwrap();
        let outcome = commit_chat_settings(
            "settings-set",
            &json!({ "settingKey": "socialV2.wake.batchWindowMs", "value": 4500 }),
            &cfg,
            &context,
            Some(&gate),
        )
        .unwrap();
        drop(gate);
        assert_eq!(outcome.value["changed"], true);
        assert!(
            outcome.config_diff.is_none(),
            "the chat setting did not edit config.json"
        );
        assert_eq!(
            context.load_config_document().unwrap()["socialV2"]["wake"]["batchWindowMs"],
            4500
        );
        let state = context.read_social_state().unwrap();
        assert_eq!(
            state["conversations"]["group:101"]["wakeConfig"]["batchWindowMs"],
            4500
        );

        for secret in [
            "webSearch.apiKey",
            "harness.apiKey",
            "security.outboundGuard",
        ] {
            assert!(setting_is_secret(secret), "{secret}");
            assert_eq!(
                settings_action(
                    "settings-get",
                    &json!({"settingKey": secret}),
                    &cfg,
                    &context
                )
                .unwrap_err()
                .0,
                403
            );
        }

        // Verify background scope/endpoint writes leave zero console audit log side effects.
        let (root_cli, ctx_cli) = fixture(
            "cli-no-audit-side-effect",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42"] }
            }),
        );
        let synced = Arc::new(AtomicBool::new(true));
        struct NoopStopper(Arc<AtomicBool>);
        impl SessionStopper for NoopStopper {
            fn stop_and_archive(
                &self,
                _context: &RuntimeContext,
                _cfg: &Value,
                _key: &str,
                _session_id: &str,
            ) -> Result<(), String> {
                if self.0.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("stopped".into())
                }
            }
        }
        let tracker = Arc::new(StopTracker::new());
        let stopper: Arc<dyn SessionStopper> = Arc::new(NoopStopper(synced));
        let _ = change_conversation_scope_waiting_with(
            &ctx_cli,
            "group:42",
            "remove",
            Duration::from_secs(2),
            &tracker,
            &stopper,
        )
        .unwrap();
        assert!(!root_cli.0.join("data/audit/audit.jsonl").exists());
    }

    #[test]
    fn commit_audit_undo_rejects_stale_and_restores_matching_config_diff() {
        let (root, context) = fixture(
            "audit-undo-tx",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "notes": "before-undo"
            }),
        );
        let original = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
        let mut updated: Value = serde_json::from_str(&original).unwrap();
        updated["notes"] = json!("after-edit");
        let diff =
            write_selected_config_text(&context, &serde_json::to_string_pretty(&updated).unwrap())
                .unwrap();

        std::fs::create_dir_all(root.0.join("data/audit/blobs/tx-1")).unwrap();
        std::fs::write(
            root.0.join("data/audit/blobs/tx-1/config.json"),
            &diff.before,
        )
        .unwrap();
        let entry = json!({
            "id": "tx-1",
            "ts": 1000,
            "method": "POST",
            "path": "/api/socialV2/config",
            "status": 200,
            "files": [{
                "file": "config/config.json",
                "backup": "audit/blobs/tx-1/config.json",
                "afterSha": crate::console::sha256_hex(&diff.after),
                "afterRegistryFreeSha": crate::console::config_registry_free_sha(&diff.after),
            }]
        });
        std::fs::write(root.0.join("data/audit/audit.jsonl"), format!("{entry}\n")).unwrap();

        // Concurrent modification after the recorded SHA must be refused with 409.
        updated["notes"] = json!("newer-edit");
        write_selected_config_text(&context, &serde_json::to_string_pretty(&updated).unwrap())
            .unwrap();
        let stale = commit_audit_undo(&context, &json!({ "id": "tx-1" }).to_string()).unwrap_err();
        assert_eq!(stale.status, 409);

        // Restoring matching `afterRegistryFreeSha` succeeds and returns the undo ConfigDiff.
        let matching: Value = serde_json::from_str(&diff.after).unwrap();
        write_selected_config_text(&context, &serde_json::to_string_pretty(&matching).unwrap())
            .unwrap();
        let undo = commit_audit_undo(&context, &json!({ "id": "tx-1" }).to_string()).unwrap();
        assert_eq!(undo.value["ok"], true);
        let undo_diff = undo.config_diff.expect("audit undo returns ConfigDiff");
        assert_eq!(undo_diff.before, diff.after);
        assert_eq!(undo_diff.after, diff.before);
        assert_eq!(
            std::fs::read_to_string(root.0.join("config/config.json")).unwrap(),
            diff.before
        );
    }

    struct UndoWriteFailGuard;

    impl Drop for UndoWriteFailGuard {
        fn drop(&mut self) {
            ISOLATED_UNDO_WRITE_FAIL.with(|slot| *slot.borrow_mut() = None);
        }
    }

    fn seed_multi_file_audit(
        root: &TestDir,
        id: &str,
        role_map_backup: &str,
        role_map_current: Option<&str>,
        config_backup: &str,
        config_current: &str,
        role_map_first: bool,
    ) {
        let blob_dir = root.0.join("data/audit/blobs").join(id);
        std::fs::create_dir_all(&blob_dir).unwrap();
        std::fs::write(blob_dir.join("role-map.json"), role_map_backup).unwrap();
        std::fs::write(blob_dir.join("config.json"), config_backup).unwrap();
        match role_map_current {
            Some(text) => std::fs::write(root.0.join("data/role-map.json"), text).unwrap(),
            None => {
                let _ = std::fs::remove_file(root.0.join("data/role-map.json"));
            }
        }
        std::fs::write(root.0.join("config/config.json"), config_current).unwrap();
        let role_entry = json!({
            "file": "data/role-map.json",
            "backup": format!("audit/blobs/{id}/role-map.json"),
            "afterSha": crate::console::sha256_hex(role_map_current.unwrap_or("")),
        });
        let cfg_entry = json!({
            "file": "config/config.json",
            "backup": format!("audit/blobs/{id}/config.json"),
            "afterSha": crate::console::sha256_hex(config_current),
            "afterRegistryFreeSha": crate::console::config_registry_free_sha(config_current),
        });
        let files = if role_map_first {
            json!([role_entry, cfg_entry])
        } else {
            json!([cfg_entry, role_entry])
        };
        let entry = json!({
            "id": id,
            "ts": 1000,
            "method": "POST",
            "path": "/api/socialV2/config",
            "status": 200,
            "files": files,
        });
        std::fs::write(root.0.join("data/audit/audit.jsonl"), format!("{entry}\n")).unwrap();
    }

    #[test]
    fn commit_audit_undo_multi_file_409_refusal_leaves_earlier_role_map_untouched() {
        // Case 1: keep_registry_values conflict (409) when role-map is listed before config.
        let (root_keep, ctx_keep) = fixture(
            "audit-undo-409-keep",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "socialV2": { "reply": { "wakeQuietMs": 8000 } }
            }),
        );
        let cfg_current = std::fs::read_to_string(root_keep.0.join("config/config.json")).unwrap();
        let mut cfg_backup_val: Value = serde_json::from_str(&cfg_current).unwrap();
        cfg_backup_val["socialV2"] = json!({ "reply": false });
        let cfg_backup = serde_json::to_string_pretty(&cfg_backup_val).unwrap();
        let role_current = r#"{"default":"current-role"}"#;
        let role_backup = r#"{"default":"restored-role"}"#;
        seed_multi_file_audit(
            &root_keep,
            "tx-keep-409",
            role_backup,
            Some(role_current),
            &cfg_backup,
            &cfg_current,
            true,
        );
        let err =
            commit_audit_undo(&ctx_keep, &json!({ "id": "tx-keep-409" }).to_string()).unwrap_err();
        assert_eq!(err.status, 409);
        assert!(err.message.contains("reply.wakeQuietMs"), "{}", err.message);
        assert_eq!(
            std::fs::read_to_string(root_keep.0.join("data/role-map.json")).unwrap(),
            role_current,
            "earlier role-map.json must stay untouched when config fails with 409"
        );
        assert_eq!(
            std::fs::read_to_string(root_keep.0.join("config/config.json")).unwrap(),
            cfg_current
        );

        // Case 2: missing security confirmation (409) when role-map is listed before config.
        let (root_sec, ctx_sec) = fixture(
            "audit-undo-409-confirm",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] }
            }),
        );
        let sec_current = std::fs::read_to_string(root_sec.0.join("config/config.json")).unwrap();
        let mut sec_backup_val: Value = serde_json::from_str(&sec_current).unwrap();
        sec_backup_val["allow"]["groups"] = json!([42, 43]);
        let sec_backup = serde_json::to_string_pretty(&sec_backup_val).unwrap();
        seed_multi_file_audit(
            &root_sec,
            "tx-confirm-409",
            role_backup,
            Some(role_current),
            &sec_backup,
            &sec_current,
            true,
        );
        let err = commit_audit_undo(&ctx_sec, &json!({ "id": "tx-confirm-409" }).to_string())
            .unwrap_err();
        assert_eq!(err.status, 409);
        assert!(err.message.contains("allow.groups"), "{}", err.message);
        assert_eq!(
            std::fs::read_to_string(root_sec.0.join("data/role-map.json")).unwrap(),
            role_current,
            "earlier role-map.json must stay untouched when confirmation is missing"
        );
        assert_eq!(
            std::fs::read_to_string(root_sec.0.join("config/config.json")).unwrap(),
            sec_current
        );
    }

    #[test]
    fn commit_audit_undo_multi_file_later_write_failure_rolls_back_first_file() {
        let _guard = UndoWriteFailGuard;

        // Order A: role-map written first (existing), config fails second -> role-map restored.
        let (root_a, ctx_a) = fixture(
            "audit-undo-rb-role",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "notes": "current"
            }),
        );
        let cfg_current = std::fs::read_to_string(root_a.0.join("config/config.json")).unwrap();
        let mut cfg_backup_val: Value = serde_json::from_str(&cfg_current).unwrap();
        cfg_backup_val["notes"] = json!("restored");
        let cfg_backup = serde_json::to_string_pretty(&cfg_backup_val).unwrap();
        let role_current = r#"{"default":"current-role"}"#;
        let role_backup = r#"{"default":"restored-role"}"#;
        seed_multi_file_audit(
            &root_a,
            "tx-rb-role",
            role_backup,
            Some(role_current),
            &cfg_backup,
            &cfg_current,
            true,
        );
        ISOLATED_UNDO_WRITE_FAIL.with(|slot| {
            *slot.borrow_mut() = Some((
                "config/config.json".into(),
                "injected config failure".into(),
            ))
        });
        let err =
            commit_audit_undo(&ctx_a, &json!({ "id": "tx-rb-role" }).to_string()).unwrap_err();
        assert_eq!(err.status, 500);
        assert!(
            err.message.contains("injected config failure"),
            "{}",
            err.message
        );
        assert!(err.config_diff.is_none());
        assert_eq!(
            std::fs::read_to_string(root_a.0.join("data/role-map.json")).unwrap(),
            role_current,
            "first written role-map.json must roll back to its pre-undo bytes"
        );
        assert_eq!(
            std::fs::read_to_string(root_a.0.join("config/config.json")).unwrap(),
            cfg_current
        );

        // Order A2: role-map absent before undo, written first, config fails second -> removed.
        seed_multi_file_audit(
            &root_a,
            "tx-rb-remove",
            role_backup,
            None,
            &cfg_backup,
            &cfg_current,
            true,
        );
        ISOLATED_UNDO_WRITE_FAIL.with(|slot| {
            *slot.borrow_mut() = Some((
                "config/config.json".into(),
                "injected config failure".into(),
            ))
        });
        let err =
            commit_audit_undo(&ctx_a, &json!({ "id": "tx-rb-remove" }).to_string()).unwrap_err();
        assert_eq!(err.status, 500);
        assert!(
            !root_a.0.join("data/role-map.json").exists(),
            "role-map.json that did not exist before undo must be removed on rollback"
        );

        // Order B: config written first (with wake change), role-map fails second -> config rolled
        // back and wake reconciliation skipped.
        let (root_b, ctx_b) = fixture(
            "audit-undo-rb-cfg",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "socialV2": { "wake": { "recommendedPoke": false } },
                "notes": "current"
            }),
        );
        let plan_before = crate::wake::default_wake_plan(&ctx_b.load_config().unwrap());
        assert_eq!(plan_before["triggers"]["poke"], false);
        ctx_b
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                json!({
                    "paused": false,
                    "conversations": { "group:42": { "wakeConfig": plan_before } }
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let cfg_b_current = std::fs::read_to_string(root_b.0.join("config/config.json")).unwrap();
        let mut cfg_b_backup_val: Value = serde_json::from_str(&cfg_b_current).unwrap();
        cfg_b_backup_val["socialV2"]["wake"]["recommendedPoke"] = json!(true);
        cfg_b_backup_val["notes"] = json!("restored");
        let cfg_b_backup = serde_json::to_string_pretty(&cfg_b_backup_val).unwrap();
        seed_multi_file_audit(
            &root_b,
            "tx-rb-cfg",
            role_backup,
            Some(role_current),
            &cfg_b_backup,
            &cfg_b_current,
            false,
        );
        ISOLATED_UNDO_WRITE_FAIL.with(|slot| {
            *slot.borrow_mut() = Some((
                "data/role-map.json".into(),
                "injected role-map failure".into(),
            ))
        });
        let err = commit_audit_undo(&ctx_b, &json!({ "id": "tx-rb-cfg" }).to_string()).unwrap_err();
        assert_eq!(err.status, 500);
        assert!(
            err.message.contains("injected role-map failure"),
            "{}",
            err.message
        );
        assert!(
            err.config_diff.is_none(),
            "rolled-back config.json must not report a published ConfigDiff"
        );
        assert_eq!(
            std::fs::read_to_string(root_b.0.join("config/config.json")).unwrap(),
            cfg_b_current,
            "first written config.json must roll back to its pre-undo bytes"
        );
        assert_eq!(
            std::fs::read_to_string(root_b.0.join("data/role-map.json")).unwrap(),
            role_current
        );
        assert_eq!(
            ctx_b.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]
                ["triggers"]["poke"],
            false,
            "wake reconciliation must not run when a later file write fails"
        );
        let pending_file = root_b
            .0
            .join("data")
            .join(social_state::PENDING_REVOCATIONS);
        let pending: Value = if pending_file.exists() {
            serde_json::from_slice(&std::fs::read(&pending_file).unwrap()).unwrap()
        } else {
            json!({ "pending": [] })
        };
        assert_eq!(
            pending["pending"],
            json!([]),
            "rolled-back config.json undo must clear its pending revocation"
        );
    }

    #[test]
    fn commit_audit_undo_multi_file_happy_path_restores_all_files() {
        let live_token = "fixture-config-tx-token-abcdefgh";
        let (root, context) = fixture(
            "audit-undo-multi-happy",
            json!({
                "consoleToken": live_token,
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "socialV2": { "wake": { "recommendedPoke": false } },
                "notes": "after-edit"
            }),
        );
        let plan_before = crate::wake::default_wake_plan(&context.load_config().unwrap());
        assert_eq!(plan_before["triggers"]["poke"], false);
        context
            .write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                json!({
                    "paused": false,
                    "conversations": { "group:42": { "wakeConfig": plan_before } }
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        let cfg_current = std::fs::read_to_string(root.0.join("config/config.json")).unwrap();
        let mut cfg_backup_val: Value = serde_json::from_str(&cfg_current).unwrap();
        cfg_backup_val["consoleToken"] = json!("[redacted]");
        cfg_backup_val["socialV2"]["wake"]["recommendedPoke"] = json!(true);
        cfg_backup_val["notes"] = json!("before-edit");
        let cfg_backup = serde_json::to_string_pretty(&cfg_backup_val).unwrap();
        let role_current = r#"{"default":"after-role"}"#;
        let role_backup = r#"{"default":"before-role"}"#;
        seed_multi_file_audit(
            &root,
            "tx-multi-happy",
            role_backup,
            Some(role_current),
            &cfg_backup,
            &cfg_current,
            true,
        );

        let outcome =
            commit_audit_undo(&context, &json!({ "id": "tx-multi-happy" }).to_string()).unwrap();
        assert_eq!(outcome.value["ok"], true);
        assert_eq!(
            outcome.value["restored"],
            json!(["data/role-map.json", "config/config.json"])
        );
        assert_eq!(
            std::fs::read_to_string(root.0.join("data/role-map.json")).unwrap(),
            role_backup
        );
        let restored_cfg: Value = serde_json::from_str(
            &std::fs::read_to_string(root.0.join("config/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(restored_cfg["notes"], "before-edit");
        assert_eq!(restored_cfg["consoleToken"], live_token);
        assert_eq!(restored_cfg["socialV2"]["wake"]["recommendedPoke"], true);
        let diff = outcome
            .config_diff
            .expect("multi-file undo returns ConfigDiff");
        assert_eq!(diff.before, cfg_current);
        assert_eq!(
            context.read_social_state().unwrap()["conversations"]["group:42"]["wakeConfig"]
                ["triggers"]["poke"],
            true,
            "wake reconciliation runs after all files are written"
        );
    }

    #[test]
    fn affinity_revocation_at_publication_boundary_rejects_pending_scorer() {
        let (_root, context) = fixture(
            "affinity-revoke-boundary",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42"] }
            }),
        );
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let expected_gen = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();
        drop(store);

        let saw_boundary = Arc::new(AtomicBool::new(false));
        let saw_boundary_hook = Arc::clone(&saw_boundary);
        let scorer_ctx = context.clone();
        let scorer_cfg = cfg.clone();
        BEFORE_ACCESS_PUBLISH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |scope| {
                assert_eq!(scope, "group:42");
                saw_boundary_hook.store(true, Ordering::SeqCst);
                let store =
                    crate::memory::open_store_under_gate(&scorer_ctx, &scorer_cfg, None).unwrap();
                assert_eq!(
                    store.current_admission_generation("group:42").unwrap(),
                    None,
                    "scope must already be revoking before publication"
                );
                let outcome = store
                    .apply_automated_affinity_update(
                        "1001",
                        "group:42",
                        "turn-boundary-1",
                        5,
                        expected_gen,
                        0,
                    )
                    .unwrap();
                assert_eq!(
                    outcome,
                    crate::memory::AffinityUpdateOutcome::Rejected(
                        crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
                    )
                );
            }));
        });

        let outcome = commit_conversation_scope(
            &context,
            &json!({ "conversation": "group:42", "action": "remove", "confirm": true }),
        )
        .unwrap();
        assert!(saw_boundary.load(Ordering::SeqCst));
        assert_eq!(outcome.value["action"], "remove");

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let aff = store
            .for_reader("group:42")
            .affinity_for_person("1001")
            .unwrap();
        assert_eq!(aff.score, 50);
        assert_eq!(aff.version, 0);
        assert_eq!(
            store.scope_update_count("group:42").unwrap(),
            0,
            "rejected scorer must not write person_affinity_updates"
        );
    }

    #[test]
    fn affinity_revoke_and_readmit_while_pending_rejects_stale_scorer() {
        let (_root, context) = fixture(
            "affinity-revoke-readmit",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42"] }
            }),
        );
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let expected_gen = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();
        drop(store);

        // Revoke then re-admit group:42 while async scorer still holds `expected_gen`.
        commit_conversation_scope(
            &context,
            &json!({ "conversation": "group:42", "action": "remove", "confirm": true }),
        )
        .unwrap();
        commit_conversation_scope(
            &context,
            &json!({ "conversation": "group:42", "action": "admit", "confirm": true }),
        )
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let current_gen = store
            .current_admission_generation("group:42")
            .unwrap()
            .expect("re-admitted scope must be active");
        assert!(current_gen > expected_gen);
        let outcome = store
            .apply_automated_affinity_update(
                "1001",
                "group:42",
                "turn-stale-after-readmit",
                4,
                expected_gen,
                0,
            )
            .unwrap();
        assert_eq!(
            outcome,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        let aff = store
            .for_reader("group:42")
            .affinity_for_person("1001")
            .unwrap();
        assert_eq!(aff.score, 50);
        assert_eq!(aff.version, 0);
        assert_eq!(
            store.scope_update_count("group:42").unwrap(),
            0,
            "stale scorer after revoke+readmit must not write person_affinity_updates"
        );
    }

    #[test]
    fn affinity_revocation_rollback_advances_generation_to_active() {
        let (_root, context) = fixture(
            "affinity-revoke-rollback",
            json!({
                "ownerQQ": 7001,
                "allow": { "groups": [42], "private": [7001] },
                "rollout": { "enabled": true, "rustGroups": ["group:42"] }
            }),
        );
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_before = store
            .current_admission_generation("group:42")
            .unwrap()
            .unwrap();
        assert_eq!(gen_before, 1);
        drop(store);

        let value = json!([]);
        let change = crate::settings::Change::Set {
            key: "allow.groups",
            value: &value,
        };
        let err = commit_access_setting_change(
            &context,
            &|| {
                acquire_gate(&context)
                    .map(Some)
                    .map_err(SocialError::into_http)
            },
            &change,
            || Err((503, "simulated store write failure".into())),
        )
        .unwrap_err();
        assert_eq!(err.0, 503);

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let gen_after_rollback = store
            .current_admission_generation("group:42")
            .unwrap()
            .expect("rolled-back revocation must restore active state");
        assert!(
            gen_after_rollback > gen_before,
            "rollback must advance generation beyond {gen_before}, got {gen_after_rollback}"
        );
        let stale = store
            .apply_automated_affinity_update(
                "1001",
                "group:42",
                "turn-stale-pre-rollback",
                3,
                gen_before,
                0,
            )
            .unwrap();
        assert_eq!(
            stale,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        let fresh = store
            .apply_automated_affinity_update(
                "1001",
                "group:42",
                "turn-fresh-post-rollback",
                3,
                gen_after_rollback,
                0,
            )
            .unwrap();
        assert!(matches!(
            fresh,
            crate::memory::AffinityUpdateOutcome::Applied(_)
        ));
    }

    #[test]
    fn implicitly_admitted_scope_with_no_prior_affinity_is_fenced_on_whitelist_revocation() {
        let (_root, context) = fixture(
            "affinity-implicit-admit",
            json!({
                "ownerQQ": 7001,
                "allowAllWhenEmpty": true,
                "allow": { "groups": [], "private": [] }
            }),
        );
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let expected_gen = store
            .current_admission_generation("group:99")
            .unwrap()
            .unwrap();
        drop(store);

        // Restrict allow.groups to [100] -> implicitly admitted group:99 loses access even with no affinity row.
        commit_whitelist(
            &context,
            &json!({ "allow": { "groups": [100], "private": [7001] }, "confirm": true }),
        )
        .unwrap();

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(
            store.current_admission_generation("group:99").unwrap(),
            None,
            "implicitly admitted scope must be fenced upon revocation"
        );
        let outcome = store
            .apply_automated_affinity_update(
                "1001",
                "group:99",
                "turn-implicit-1",
                4,
                expected_gen,
                0,
            )
            .unwrap();
        assert_eq!(
            outcome,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        assert_eq!(store.scope_update_count("group:99").unwrap(), 0);
    }

    #[test]
    fn affinity_a12_joint_authority_across_owner_changes_and_last_mimic_entry() {
        let (root, context) = fixture(
            "a12-joint-affinity-owners",
            json!({
                "ownerQQ": 7001,
                "allowAllWhenEmpty": true,
                "allow": { "groups": [100], "private": [7001] }
            }),
        );
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let expected_gen = store
            .current_admission_generation("group:100")
            .unwrap()
            .unwrap();
        drop(store);

        // Save an independent scoped setting on group:100.
        let route_val = json!("fake-route");
        crate::settings::edit_conversation(
            &context,
            "group:100",
            "conversation.route",
            Some(&route_val),
            "administrator",
            "console",
            None,
        )
        .unwrap();

        // Removing the last explicit Mimic entry while allowAllWhenEmpty:true remains must fence group:100.
        commit_whitelist(
            &context,
            &json!({ "allow": { "groups": [], "private": [7001] }, "confirm": true }),
        )
        .unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        assert_eq!(store.current_admission_generation("group:100").unwrap(), None);
        let outcome = store
            .apply_automated_affinity_update(
                "1001",
                "group:100",
                "turn-a12-last-mimic",
                5,
                expected_gen,
                0,
            )
            .unwrap();
        assert_eq!(
            outcome,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        drop(store);

        // Re-admit group:100 explicitly with service coverage and a scoped setting,
        // then withdraw service coverage only.
        commit_whitelist(
            &context,
            &json!({ "allow": { "groups": [100], "private": [7001] }, "confirm": true }),
        )
        .unwrap();
        crate::settings::edit_conversation(
            &context,
            "group:100",
            "conversation.route",
            Some(&route_val),
            "administrator",
            "console",
            None,
        )
        .unwrap();
        let (svc_add_status, svc_add_body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({
                "setting": "rollout.rustGroups",
                "value": ["group:100"],
                "confirm": true
            })),
        );
        assert_eq!(svc_add_status, 200, "service add failed: {svc_add_body}");
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/settings/set",
            Some(&json!({
                "setting": "rollout.rustGroups",
                "value": [],
                "confirm": true
            })),
        );
        assert_eq!(status, 200, "service-only drop failed: {body}");
        assert!(social_state::inbound_admitted(&context.load_config().unwrap(), "group:100"));
        assert!(!social_state::mimic_admitted(&context.load_config().unwrap(), "group:100"));
        let view = crate::settings::conversation_view(&context, &["group:100".to_string()]).unwrap();
        let row = view["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["conversation"] == "group:100")
            .expect("group:100 row missing from conversation_view");
        assert_eq!(
            row["settings"]["conversation.route"]["value"],
            json!("fake-route"),
            "service-only loss must preserve independent scoped settings"
        );

        // Configured owner A (7001) vs active Admin override owner B (9009) across mode round trip.
        std::fs::write(
            root.0.join("data/closed-agent-owner.json"),
            r#"{"ownerQQ":9009}"#,
        )
        .unwrap();
        let raw = context.load_config_document().unwrap();
        let mimic_view = context
            .normalized_in_mode(&raw, Some(crate::config::Mode::Mimic))
            .unwrap();
        let admin_view = context
            .normalized_in_mode(&raw, Some(crate::config::Mode::ClosedAgent))
            .unwrap();
        assert_eq!(mimic_view["ownerQQ"], json!(7001));
        assert_eq!(admin_view["ownerQQ"], json!(9009));

        social_state::set_mode(&context, "closed-agent", None, None).unwrap();
        social_state::set_mode(&context, "mimic", None, None).unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let after_roundtrip = store
            .apply_automated_affinity_update(
                "1001",
                "group:100",
                "turn-a12-after-roundtrip",
                5,
                expected_gen,
                0,
            )
            .unwrap();
        assert_eq!(
            after_roundtrip,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
    }

    #[test]
    fn implicit_scope_registration_serializes_with_whitelist_revocation_across_publication_interval(
    ) {
        let (_root, context) = fixture(
            "affinity-implicit-serialize",
            json!({
                "ownerQQ": 7001,
                "allowAllWhenEmpty": true,
                "allow": { "groups": [], "private": [] }
            }),
        );
        let cfg = context.load_config().unwrap();
        // Ensure memory.db exists with ZERO rows for group:99.
        drop(crate::memory::open_store(&context, &cfg).unwrap());

        let (tx_pause, rx_pause) = std::sync::mpsc::sync_channel::<()>(1);
        let (tx_resume, rx_resume) = std::sync::mpsc::sync_channel::<()>(1);
        let (tx_contended, rx_contended) = std::sync::mpsc::sync_channel::<()>(1);
        let ctx_bg = context.clone();
        let cfg_bg = cfg.clone();

        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                BEFORE_ACCESS_PUBLISH.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move |scope| {
                        assert_eq!(scope, "whitelist");
                        tx_pause.send(()).unwrap();
                        rx_resume.recv_timeout(Duration::from_secs(10)).unwrap();
                    }));
                });
                commit_whitelist(
                    &context,
                    &json!({ "allow": { "groups": [100], "private": [7001] }, "confirm": true }),
                )
            });

            rx_pause.recv_timeout(Duration::from_secs(10)).unwrap();
            let reader = s.spawn(move || {
                let store = crate::memory::open_store(&ctx_bg, &cfg_bg).unwrap();
                crate::conversation_state::on_gate_contention(move || {
                    let _ = tx_contended.try_send(());
                });
                crate::social_state::capture_affinity_generation(&ctx_bg, &store, "group:99")
                    .unwrap()
            });

            let contended = rx_contended.recv_timeout(Duration::from_secs(10));
            tx_resume.send(()).unwrap();
            contended.expect(
                "capture_affinity_generation must contend on config_gate during whitelist publication",
            );
            writer.join().unwrap().unwrap();
            let captured = reader.join().unwrap();
            assert_eq!(
                captured, None,
                "after serialized revocation completes, implicit scope must not register generation 1"
            );
        });

        let store = crate::memory::open_store(&context, &cfg).unwrap();
        let rejected = store
            .apply_automated_affinity_update("1001", "group:99", "turn-serialized-race", 4, 1, 0)
            .unwrap();
        assert_eq!(
            rejected,
            crate::memory::AffinityUpdateOutcome::Rejected(
                crate::memory::AffinityRejectReason::ScopeRevokingOrGenerationMismatch
            )
        );
        assert_eq!(store.scope_update_count("group:99").unwrap(), 0);
    }

    #[test]
    fn t570_reconcile_respects_the_stored_gateway_selection_after_migration() {
        let (root, context) = fixture("gateway-selection", json!({"gateway":{"kind":"onebot11"}}));
        persist_snowluma_endpoint(&context, "fixture-snow-token", None, None, None).unwrap();
        context.migrate_settings_from_config_json().unwrap();
        let path = root.0.join("config/config.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(doc.pointer("/gateway/kind").is_none());
        doc["snowluma"]["accessToken"] = json!("fixture-stale-bootstrap-token");
        std::fs::write(&path, doc.to_string()).unwrap();
        assert!(
            !reconcile_snowluma_mirror(&context).unwrap(),
            "onebot11 must skip SnowLuma reconciliation"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), doc.to_string());
    }

    #[test]
    fn t570_bootstrap_persistence_keeps_a_seeded_rollout_recoverable() {
        let (root, context) = fixture(
            "gateway-rollout",
            json!({
                "allow":{"groups":[42]}, "rollout":{"rustGroups":["group:42"]}
            }),
        );
        persist_snowluma_endpoint(&context, "fixture-snow-token", None, None, None).unwrap();
        let db = crate::settings::StoreProbe::at(&root.0);
        assert!(db.value("rollout.rustGroups").is_some());
        assert!(
            root.0
                .join("data")
                .join(crate::settings::POLICY_BINDING)
                .is_file(),
            "rollout policy must be bound"
        );
    }

    #[test]
    fn t570_snowluma_endpoint_persists_authoritatively_to_settings_db_with_redacted_audit() {
        let (_root, context) = fixture(
            "snowluma-settings-db",
            json!({
                "snowluma": {
                    "accessToken": "stale-token-570",
                    "wsUrl": "ws://127.0.0.1:3001",
                    "httpUrl": "http://127.0.0.1:3000"
                }
            }),
        );
        let healed_token = "healed-secret-token-570";
        let changed = persist_snowluma_endpoint(
            &context,
            healed_token,
            None,
            Some("ws://127.0.0.1:3011"),
            Some("http://127.0.0.1:3010"),
        )
        .expect("persist_snowluma_endpoint succeeds");
        assert_eq!(changed, vec!["accessToken", "wsUrl", "httpUrl"]);

        let db_path = context.data_dir().join("settings.db");
        assert!(
            db_path.exists(),
            "Step 1 must commit SnowLuma credentials/endpoints into settings.db"
        );
        let conn = rusqlite::Connection::open(&db_path).expect("open settings.db");
        let stored_token: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='snowluma.accessToken'",
                [],
                |row| row.get(0),
            )
            .expect("settings row for snowluma.accessToken");
        assert_eq!(
            serde_json::from_str::<Value>(&stored_token).unwrap(),
            json!(healed_token)
        );

        let stored_ws: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='snowluma.wsUrl'",
                [],
                |row| row.get(0),
            )
            .expect("settings row for snowluma.wsUrl");
        assert_eq!(
            serde_json::from_str::<Value>(&stored_ws).unwrap(),
            json!("ws://127.0.0.1:3011")
        );

        let stored_http: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='snowluma.httpUrl'",
                [],
                |row| row.get(0),
            )
            .expect("settings row for snowluma.httpUrl");
        assert_eq!(
            serde_json::from_str::<Value>(&stored_http).unwrap(),
            json!("http://127.0.0.1:3010")
        );

        let (audit_old, audit_new): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT old_value, new_value FROM settings_audit WHERE key='snowluma.accessToken' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("audit row for snowluma.accessToken");
        assert!(
            audit_old
                .as_deref()
                .is_none_or(|v| !v.contains(healed_token) && !v.contains("stale-token-570")),
            "audit old_value must not leak raw token: {audit_old:?}"
        );
        assert_eq!(
            audit_new.as_deref(),
            Some("\"(已隐藏)\""),
            "audit new_value must use (已隐藏) redaction parity"
        );

        let hashes: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key='__scrubbed.knownSecretHashes'",
                [],
                |row| row.get(0),
            )
            .expect("secret hash metadata recorded in settings.db");
        assert!(
            hashes.contains(&format!("{}", healed_token.len())),
            "{hashes}"
        );
        let has_ws_row: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM settings WHERE key='snowluma.wsAccessToken')",
                [],
                |row| row.get(0),
            )
            .expect("query snowluma.wsAccessToken");
        assert!(
            !has_ws_row,
            "single-token persist must not write snowluma.wsAccessToken"
        );
    }

    #[test]
    fn t570_snowluma_split_credentials_persist_reconcile_and_stay_secret() {
        let (root, context) = fixture(
            "snowluma-split-cred",
            json!({
                "snowluma": {
                    "accessToken": "stale-http-570",
                    "wsAccessToken": "stale-ws-570",
                    "wsUrl": "ws://127.0.0.1:3001",
                    "httpUrl": "http://127.0.0.1:3000"
                },
                "harness": {
                    "routes": [
                        { "id": "r-plain", "model": "gpt-4o" }
                    ]
                }
            }),
        );
        let healed_http = "healed-http-secret-570-alpha";
        let healed_ws = "healed-ws-secret-570-bravo";
        let changed = persist_snowluma_endpoint(
            &context,
            healed_http,
            Some(healed_ws),
            Some("ws://127.0.0.1:3011"),
            Some("http://127.0.0.1:3010"),
        )
        .expect("persist_snowluma_endpoint succeeds");
        assert_eq!(
            changed,
            vec!["accessToken", "wsUrl", "httpUrl", "wsAccessToken"]
        );

        let db_path = context.data_dir().join("settings.db");
        let conn = rusqlite::Connection::open(&db_path).expect("open settings.db");
        for (key, expected) in [
            ("snowluma.accessToken", healed_http),
            ("snowluma.wsAccessToken", healed_ws),
        ] {
            let stored: String = conn
                .query_row("SELECT value FROM settings WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .expect("settings row");
            assert_eq!(
                serde_json::from_str::<Value>(&stored).unwrap(),
                json!(expected)
            );

            let (audit_old, audit_new): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT old_value, new_value FROM settings_audit WHERE key=?1 ORDER BY id DESC LIMIT 1",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("audit row");
            let combined = format!(
                "{} {}",
                audit_old.as_deref().unwrap_or(""),
                audit_new.as_deref().unwrap_or("")
            );
            assert!(
                !combined.contains(healed_http)
                    && !combined.contains(healed_ws)
                    && !combined.contains("stale-http-570")
                    && !combined.contains("stale-ws-570"),
                "settings_audit leaked token for {key}: {combined}"
            );
            assert_eq!(audit_new.as_deref(), Some("\"(已隐藏)\""));
        }
        drop(conn);

        // Secret collectors and settings/history/models surfaces must hide both tokens.
        let stored_secrets = crate::settings::stored_secrets(&context).unwrap();
        assert!(stored_secrets.contains(&healed_http.to_string()));
        assert!(stored_secrets.contains(&healed_ws.to_string()));

        let cfg_loaded = context.load_config().unwrap();
        let collected = crate::model_view::collect_secrets(&context, &cfg_loaded);
        assert!(collected.contains(&healed_http.to_string()));
        assert!(collected.contains(&healed_ws.to_string()));

        let scrubbed = crate::model_view::scrub_secrets(
            &format!("http={healed_http} ws={healed_ws}"),
            &collected,
        );
        assert!(
            !scrubbed.contains(healed_http) && !scrubbed.contains(healed_ws),
            "{scrubbed}"
        );

        let settings_view = crate::settings::view(&context).unwrap().to_string();
        assert!(!settings_view.contains(healed_http) && !settings_view.contains(healed_ws));

        let history_view = crate::settings::history(&context, None, None, None)
            .unwrap()
            .to_string();
        assert!(!history_view.contains(healed_http) && !history_view.contains(healed_ws));
        assert!(!history_view.contains("stale-http-570") && !history_view.contains("stale-ws-570"));

        let models_snap = crate::settings::models_snapshot(&context, |_| Vec::new()).unwrap();
        let snap_secrets = models_snap.endpoint_snapshot.unwrap().all_secrets;
        assert!(snap_secrets.contains(&healed_http.to_string()));
        assert!(snap_secrets.contains(&healed_ws.to_string()));

        // Simulate diverged config.json mirror and verify reconcile_snowluma_mirror restores both.
        let cfg_path = root.0.join("config/config.json");
        let mut stale_doc: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        stale_doc["snowluma"]["accessToken"] = json!("stale-http-570");
        stale_doc["snowluma"]["wsAccessToken"] = json!("stale-ws-570");
        std::fs::write(&cfg_path, stale_doc.to_string()).unwrap();

        assert!(reconcile_snowluma_mirror(&context).expect("reconcile_snowluma_mirror"));
        let repaired = context.load_config().unwrap();
        assert_eq!(
            crate::onebot::access_token_from_config(&repaired),
            healed_http
        );
        assert_eq!(crate::onebot::ws_token_from_config(&repaired), healed_ws);
    }
}
