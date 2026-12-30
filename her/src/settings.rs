//! Live settings: the registry of owner-tunable settings and the settings store `data/settings.db`.
//!
//! Layout: `kinds/` holds one file per setting kind, each a struct implementing `SettingKind` (parse a value, default,
//! read a `config.json` value, refusal text, page view, chat wording); a `Setting` holds its kind as `&'static dyn
//! SettingKind`, so no code matches on a kind. `registry/` holds one table per settings group, joined in a fixed order by
//! `registry()`. `store.rs` holds the store. This file holds `Setting` and the re-exports callers name as
//! `crate::settings::X`. Text settings check denied terms through `model_text_policy::denied_terms`.
//!
//! The store is its own SQLite file with its own forward-only schema version (`PRAGMA user_version`); a newer version
//! is refused. It opens no other database. The configuration loader applies stored values over `config.json`
//! (`overlay`, called from `RuntimeContext::overlay_config`); `apply`, `reset` and `undo` change one value with one
//! audit row each, under the store gate (`write_store`), for the console routes and for the owner's chat settings tools
//! (`chat_setting`, `config_tx::settings_action`); `console_changes` and `apply_changes` store the registry settings a
//! console configuration page changes (#177), and `keep_file_members` keeps every console write of `config.json` off
//! the registry members. Startup transfers eligible values through `migrate_settings_under_config_gate`, keeping a
//! private original, committing the SQLite values and audit rows, then stripping their file members. Explicit writes
//! seed eligible values in their own transaction but leave unrelated policy in the file. Writers take the configuration
//! gate, transport authority for policy changes, then the store gate.
//! The registry owns each setting's default and bounds: a reader reads its setting through `Setting::read` (or
//! `integer`, `text`, `switch`) on the loader's document, never with a default of its own. Backups copy the
//! store through `backup_source`; a restore names it through `store_path`.
//!
//! Endpoint credentials (`registry/secrets.rs`) keep a key for one endpoint. They are administrator-only and read through
//! `secret_value`. Ordinary overlays and seeding exclude them. History holds a fixed marker on both sides
//! of every change and refuses undo. Reset clears the stored credential and lets an explicit compatibility source apply.
//! The administrator password keeps a PHC string and uses its own transaction for first-run and reset. Settings exposes
//! only its presence, and the configuration loader has no password value to apply.
//!
//! Security settings (#154, `registry/access.rs`: the allow and deny lists, the owner, the outbound guard switches)
//! change only with an explicit confirmation (`confirm_field`, `check_confirmation`) on every route that changes one;
//! a change of a list or the owner is an access change (`Setting::access`), revoked as a whitelist write is
//! (`config_tx::commit_access_setting_change`). Outside startup, a security setting is seeded only by a write of itself, so another
//! setting never takes the access lists over from `config.json`.
//!
//! Scopes (#218): a setting of `registry()` is global. A setting of `conversation_registry()` (`ConversationSetting`)
//! keeps one value per conversation in the store only (schema version 2, `store/conversation.rs`): never overlaid,
//! never seeded from or written back into `config.json`; a conversation without a value uses its global setting.
//! `edit_conversation` changes it for one admitted conversation (`conversation_admitted`),
//! `undo` and `history` take its audit rows (scope: the conversation's key), and a write that changes an access setting
//! clears, in the same transaction, the values of every conversation it leaves unadmitted. Harness turn
//! admission reads `conversation.route` and `harness.firstRoute` through `harness::routes::selected`.
//! A setting whose default is none stores none on a reset (`Setting::storable`).

mod kinds;
#[cfg(test)]
mod probe;
mod registry;
mod store;

#[cfg(test)]
std::thread_local! {
    pub(crate) static REDACTION_DEADLINES: std::cell::RefCell<Option<Vec<Option<std::time::Instant>>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static PROMPT_AUDIT_DEADLINE: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

use serde_json::Value;

pub(crate) use kinds::{
    daily_parts, is_confined_ref_path_syntax, is_valid_tts_emotion, SettingKind,
};
#[cfg(test)]
pub(crate) use probe::{AuditRow, StoreProbe};
pub(crate) use registry::{reply, send, wake as wake_timing};
pub(crate) use registry::{
    ADMINISTRATOR_PASSWORD, HARNESS_API_KEY, WEB_SEARCH_API_KEY, WEB_SEARCH_API_KEYS_DEEPSEEK,
    WEB_SEARCH_API_KEYS_TAVILY,
};
pub(crate) use store::{LearningScope, visual_input, visual_input_for, VisualPolicy, VisualPermission, VisualRead};
pub(crate) use registry::{REMINDER_CONVERSATION_CAP, REMINDER_HORIZON, REMINDER_REPEAT_FLOOR, REMINDER_TOTAL_CAP};
pub(crate) use registry::{
    checks_schedule, daily, material_item_limit, BACKUP_CLOCK, BACKUP_TIME, DIGEST_CHECK_MINUTE, DIGEST_CHECK_PHASE, DIGEST_CLOCK, DIGEST_TIME, TIME_ZONE,
    RELATED_TOP_K,
    LEARNING_MODE,
    TEMPORARY,
    AUTO_FLUSH_ENABLED,
    AUTO_FLUSH_CONTEXT_PCT,
    AUTO_FLUSH_MAX_SESSIONS,
    AUTO_FLUSH_MIN_INTERVAL,
    DIGEST_MAX_INPUT_CHARS,
    DIGEST_DAILY_TOKEN_CAP,
    CARDS_PRIVATE_APPROVAL,
    CARDS_MAX_TOKENS,
    LAYER_IDENTITY,
    LAYER_RELATIONSHIP,
    LAYER_CONVERSATION,
    LAYER_MATERIAL,
    chat_registry, chat_setting, conversation_registry, find, find_conversation, registry,
    AUTOMATIC_VISUAL_INPUT, CONVERSATION_ROUTE, CONVERSATION_SEARCH, DIGEST_MODEL, DIGEST_TIMEOUT_SECS, HARNESS_API_BASE_URL,
    HARNESS_CONTEXT_TOKENS, HARNESS_DECISION_ROUTE, HARNESS_DECISION_TIMEOUT_MS,
    HARNESS_FIRST_ROUTE, HARNESS_HISTORY_SHARE,
    PREPARATION_ENABLED, PREPARATION_EXCLUSIVE, PREPARATION_DAILY_TOKEN_CAP,
    HARNESS_MODEL, INTERCEPT_NOTIFY, HARNESS_ROUTES, HARNESS_SUMMARIES,
    OUTBOUND_GUARD, OWNER, REQUIRE_PASSWORD_LOCALLY, WEB_SEARCH_MODEL, WEB_SEARCH_PROVIDER_ORDER,
    WEB_SEARCH_AUTOMATION, WEB_SEARCH_MODE, WEB_SEARCH_PROVIDER,
    tool_enabled,
    RULE_ADMIT_AI, RULE_CRISIS, RULE_CRISIS_ALERT, RULE_ENCOURAGE_OTHER_RELATIONSHIPS,
    RULE_NO_ACT_AS_OWNER, RULE_NO_GROUP_ADMIN, RULE_NO_GROUP_REWRITE_OWNER_OR_PERSONA,
    RULE_NO_LEAKS, RULE_PUSH_BACK,
    tool_switches, CONVERSATION_VOICE_TRANSCRIPTION, CONVERSATION_VOICE_TTS, VOICE_AUTO_READBACK,
    QUOTA_BACKOFF_BASE_MS, QUOTA_BACKOFF_DAILY_TOKENS_CAP, QUOTA_BACKOFF_MAX_MS,
    QUOTA_BACKOFF_SLEEP_MULTIPLIER,
    VOICE_ENABLED, VOICE_MAX_BYTES, VOICE_MAX_HOUR, VOICE_MAX_MINUTE, VOICE_MAX_SECONDS,
    VOICE_STT_ENABLED, VOICE_STT_EMOTION_ENABLED, VOICE_STT_HELPER, VOICE_STT_MAX_BYTES,
    VOICE_STT_MAX_SECONDS, VOICE_STT_TIMEOUT_MS, VOICE_TTS_ENABLED, VOICE_TTS_EMOTION_REFS, VOICE_TTS_ENDPOINT, VOICE_TTS_MAX_CHARS,
    VOICE_TTS_PROMPT_LANG, VOICE_TTS_PROMPT_TEXT, VOICE_TTS_REF_AUDIO, VOICE_TTS_TEXT_LANG,
    VOICE_TTS_TIMEOUT_MS,
    COLLECT_BYTES, COLLECT_ENABLED,
    COLLECT_HOUR, COLLECT_MINUTE, COLLECT_REMARK, MEDIA_BYTES, MEDIA_COUNT, MEDIA_PIXELS, STICKERS_ENABLED,
    STICKERS_IN_PROMPT, STICKERS_LIST, STICKERS_PROMPT_COUNT, STICKERS_TTL, warn_legacy_sticker_enabled, ALERT_HOURLY_CAP, ALERT_KEY_WINDOW,
    GATEWAY_KIND, GATEWAY_SILENCE_WARN,
    CONVERSATION_FORWARD_LONG_REPLIES,
};
#[cfg(test)]
pub(crate) use store::OVERLAY_SNAPSHOT_SQL_HOOK;

#[cfg(test)]
pub(crate) use store::{
    create_store, read_store_until, secret_value, FAIL_AFTER_CLEAR, FAIL_BEFORE_AUDIT,
    FAIL_MIGRATION, FAIL_SECOND_WAL_TRUNCATE, FAIL_UNDO_LOOK, NEWER_SCHEMA_ERROR,
    BEFORE_FRESH_SCHEMA_CHECK, PANIC_BEFORE_COMMIT, WAL_SWITCH_BUSY,
};
/// File audits still mask these retired fields and keep their current value or absence on undo.
pub(crate) const RETIRED_HARNESS_POINTERS: [&str; 2] = ["/harness/maxSteps", "/harness/maxTokens"];

/// Literal credentials in legacy configuration. Bootstrap endpoint URLs are not credentials.
pub(crate) fn bootstrap_credential_pointers() -> impl Iterator<Item = &'static str> {
    registry()
        .filter(|setting| setting.secret)
        .map(|setting| setting.pointer)
        .chain([
            "/consoleToken",
            "/gateway/accessToken",
            "/gateway/wsAccessToken",
            "/snowluma/accessToken",
            "/snowluma/wsAccessToken",
        ])
}

#[cfg(test)]
pub(crate) use store::{apply_conversation, reset_conversation};

pub(crate) use store::{
    apply, apply_changes, apply_checked, apply_schedule, edit_conversation,
    archive_effective_model_endpoint, archive_known_secrets, archive_model_endpoint_override,
    backup_source, bootstrap_credentials,
    canonical_conversation, check_store_schema, classify_archive_model_endpoint_override,
    check_expected_timing, complete_timing, console_changes,
    conversation_admitted, conversation_value, conversation_value_checked, conversation_value_checked_now, conversation_view,
    direct_change_error, learning_allowed, learning_allowed_now, temporary, learning_scope_within,
    harness_credential, has_endpoint_credentials,
    has_stored_setting, history, holds_any,
    inspect_store, keep_file_members, keep_pointer, keep_registry_values, last_good_text, wake_text_fallback, migrate_store_v2,
    migrate_settings_under_config_gate, migration_needed, models_snapshot, open_store_for_write, ordinary_registry_pointers,
    overlay_checked, overlay_checked_now, overlay_checked_within, overlay_policy_checked, wake_voice_enabled, persist_snowluma_settings, place_changes, preview, read_archive_scrubbed_hashes,
    read_archive_secrets, read_archive_values, read_store, read_store_snapshot_until,
    record_setting_change,
    redact_route_array_with_hashes, registry_free, registry_free_for, reset, reset_checked, rule_receipt, rule_snapshot, resolve_config, resolve_live_batch, resolve_model_endpoint_and_key, resolve_model_endpoint_and_key_now,
    restore_gate, route_redaction_material, route_redaction_material_within,
    schema_version_checked, scrub_archived_config_endpoint,
    scrub_restored_settings_db,
    secret_row_with_revision_checked, security_restore, snowluma_overrides, store_mark,
    store_path, store_schema_version,
    stored_secrets, stored_setting_row, stored_setting_row_checked, undo_with_timing, view,
    apply_policy_changes, apply_policy_undo, policy_undo_changes, PolicyChange, PolicyReceipt,
    original_settings_config, scrub_config_endpoint, verify_archive_store, POLICY_BINDING,
    Applied, Change, InspectError, ModelEndpointSource, StoreInspection, WriteChecks,
    StoredEndpointOverride, CONVERSATION_ERROR, STORAGE_ERROR, STORE_SIDECARS, TIMING_CONFLICT, WAL_SWITCH_WAIT, REVISION_CONFLICT,
};

#[cfg(test)]
pub(crate) use store::undo;

/// #154: a request's `confirm` member: missing is false, a boolean is itself, anything else is 400.
pub(crate) fn confirm_field(body: &Value) -> Result<bool, (u16, String)> {
    match body.get("confirm") {
        None => Ok(false),
        Some(Value::Bool(confirm)) => Ok(*confirm),
        Some(_) => Err((400, "confirm must be true or false".to_string())),
    }
}

/// #154: a change of a security setting (`Setting::confirmed`) needs `"confirm": true`. Without it the change is 409,
/// naming the first such setting of `changed`, before anything is written; a change of no security setting needs none.
pub(crate) fn check_confirmation(confirm: bool, changed: &[&Setting]) -> Result<(), (u16, String)> {
    match changed.iter().find(|setting| setting.confirmed()) {
        Some(setting) if !confirm => Err((
            409,
            format!("{} is a security setting: send the change again with \"confirm\": true", setting.key),
        )),
        _ => Ok(()),
    }
}

/// One registry entry.
pub(crate) struct Setting {
    /// The registry key, as the console names it.
    pub key: &'static str,
    /// Where the value lives in the configuration document (a JSON pointer of plain member names).
    pub pointer: &'static str,
    /// The value type and bounds (`kinds`): how a value is checked, read, refused and shown.
    pub kind: &'static dyn SettingKind,
    /// When a change takes effect: `live`, `next wake` or `restart`; `not read yet` for a setting that is stored and
    /// listed but that no reader uses yet (the turn engine settings, #218).
    pub applies: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// Whether the owner's private chat may read and change it through `settings_get` / `settings_set`, under
    /// `chat_name`. Never set for a secret or a text setting (registry tests).
    pub chat: bool,
    /// Whether the setting is stored and consumed as an endpoint credential.
    pub secret: bool,
}

impl Setting {
    /// The value as stored and read, or `None` when this setting does not accept it.
    pub(crate) fn normalize(&self, value: &Value) -> Option<Value> {
        self.kind.normalize(value)
    }

    /// A value the store keeps for this setting: a valid value, or `Null` when that is the default (a model id
    /// without one), which a reset stores so the read is "not configured" whatever `config.json` says. A text default
    /// is a valid value, the empty text included.
    fn storable(&self, value: &Value) -> Option<Value> {
        self.normalize(value).or_else(|| (value.is_null() && self.default_value().is_null()).then_some(Value::Null))
    }

    /// The default; `Null` can mean unconfigured or use a fallback.
    pub(crate) fn default_value(&self) -> Value {
        self.kind.default_value()
    }

    /// What the next use reads from `document` (the loader's document with stored values applied, or any
    /// configuration value): the value at the pointer (`found_in`) as the setting's kind reads it, else the default.
    pub(crate) fn read(&self, document: &Value) -> Value {
        self.found_in(document).and_then(|found| self.kind.read(found)).unwrap_or_else(|| self.default_value())
    }

    /// The member of `document` this setting reads: the pointer's, or, while that is missing or null, the kind's alias
    /// member (`SettingKind::alias`: `allow.group` for `allow.groups`, the precedence `config::canonical_config` reads).
    pub(crate) fn found_in<'a>(&self, document: &'a Value) -> Option<&'a Value> {
        let found = document.pointer(self.pointer);
        match self.kind.alias() {
            Some(alias) if found.is_none_or(Value::is_null) => document.pointer(alias).or(found),
            _ => found,
        }
    }

    /// `read` of a switch: whether it is on; readers ask it only of switches (registry test).
    pub(crate) fn switch(&self, document: &Value) -> bool {
        self.read(document) == Value::Bool(true)
    }

    /// #154 / #22: a security or red-line setting: every change of it needs an explicit confirmation (`check_confirmation`).
    pub(crate) fn confirmed(&self) -> bool {
        self.group == registry::SECURITY_GROUP || crate::rules::is_red_line_rule(self.key)
    }

    /// #154: an access setting (an allow or deny list, the owner): a change revokes like a whitelist write.
    pub(crate) fn access(&self) -> bool {
        self.kind.access()
    }

    /// A service change can retire work without changing the grants that protect scoped settings.
    pub(crate) fn affects_participation(&self) -> bool {
        self.access() || self.key == registry::ROLLOUT_GROUPS.key
    }

    /// `read` of an integer setting; readers ask it only of integer settings (registry test).
    pub(crate) fn integer(&self, document: &Value) -> i64 {
        self.read(document).as_i64().unwrap_or_default()
    }

    pub(crate) fn probability(&self, document: &Value) -> f64 {
        self.read(document).as_f64().unwrap_or_default()
    }

    /// The resolved string of a string-valued setting, if present.
    pub(crate) fn text(&self, document: &Value) -> Option<String> {
        self.read(document).as_str().map(str::to_string)
    }

    /// Why `value`, which this setting refused, was refused.
    fn refusal(&self, value: &Value) -> String {
        self.kind.refusal(self.key, value)
    }

    /// The dotted path the owner's chat tools use, with the kind's retained spelling when it has one.
    pub(crate) fn chat_name(&self) -> String {
        self.kind.chat_pointer().unwrap_or(self.pointer).trim_start_matches('/').replace('/', ".")
    }

    /// Why a chat value was refused, under the chat's name.
    pub(crate) fn chat_requirement(&self) -> String {
        self.kind.chat_requirement(&self.chat_name())
    }
}

/// #218: one setting kept per conversation (`conversation_registry()`): the store keeps one value per conversation,
/// never in `config.json`, and a conversation without one uses `global`, the global setting whose kind, default and
/// bounds it shares. It is never chat-visible.
pub(crate) struct ConversationSetting {
    /// The key the console and the audit name it by; never a key of `registry()` (registry test).
    pub key: &'static str,
    /// The global setting a conversation without its own value uses.
    pub global: &'static Setting,
    pub label: &'static str,
    pub hint: &'static str,
}

impl ConversationSetting {
    /// The value as stored, or `None` when the global setting's kind does not accept it.
    pub(crate) fn normalize(&self, value: &Value) -> Option<Value> {
        self.global.normalize(value)
    }

    /// Why `value`, which this setting refused, was refused, under this setting's key.
    fn refusal(&self, value: &Value) -> String {
        self.global.kind.refusal(self.key, value)
    }
}
