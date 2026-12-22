//! Persona library: `<data>/personas.json` is owned here and nowhere else (storage, numbered
//! versions, approval and assignment). Contract: `docs/agents/prompts-modes.md` (Personas).

use crate::runtime::{RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::sync::Mutex;

pub const FILE: &str = "personas.json";
const GATE_FILE: &str = "locks/personas.lock";
const GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// UTF-16 units per text field (core, notes, compact).
const TEXT_MAX: usize = 20_000;
const NAME_MAX: usize = 40;
const NAMES_MAX: usize = 10;
const FAILURE_LINE_MAX: usize = 160;
/// Versions kept per persona.
const VERSIONS_MAX: usize = 50;
/// Estimated tokens (`briefing::estimate_tokens`) a newly approved core and compact form may use.
pub const CORE_TOKENS_MAX: usize = 1500;
pub const COMPACT_TOKENS_MAX: usize = 300;
/// Marker separating locked basic identity in `core` from the bounded (~200-token) evolving section.
pub(crate) const EVOLVING_CORE_MARKER: &str = "【自我补充】";
/// Estimated token cap for the evolving section of `core`.
pub(crate) const EVOLVING_CORE_TOKENS_MAX: usize = 200;
/// Default `traits.neediness` when omitted or when no persona is assigned.
pub(crate) const DEFAULT_NEEDINESS: u8 = 1;
/// The fields a save compares with the latest version.
const CONTENT: [&str; 8] = ["name", "core", "notes", "compact", "names", "traits", "editMode", "autoRules"];
/// Parts auto edits may change. Name, failure line and rule set are owner-edited.
const PARTS: [&str; 5] = ["core", "notes", "compact", "names", "traits"];
/// Lock order: `social-v2.lock` (authority) -> `personas.lock` -> `evolution.db`.
/// Never acquire `social-v2.lock` while holding `personas.lock`, and never hold across `.await`.
static GATE: Mutex<()> = Mutex::new(());

/// Leaf lock guarding the per-runtime `personas.json` wake-names cache.
/// Lock order: `social-v2.lock -> personas.lock -> WAKE_NAMES_CACHE` (pure leaf: never acquires
/// any other lock, performs I/O, or awaits while held).
static WAKE_NAMES_CACHE: Mutex<Option<std::collections::HashMap<std::path::PathBuf, WakeNamesSlot>>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LibraryStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

#[derive(Clone, Default)]
struct WakeNamesIndex {
    default: Option<String>,
    overrides: std::collections::HashMap<String, String>,
    by_persona: std::collections::HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct WakeNamesSlot {
    generation: u64,
    cached: Option<(LibraryStamp, WakeNamesIndex)>,
}

impl WakeNamesIndex {
    fn from_doc(raw: &Value) -> Self {
        if !has_valid_library_shape(raw) {
            return Self::default();
        }
        let default = raw["default"].as_str().map(str::to_string);
        let overrides = raw["overrides"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| value.as_str().map(|id| (key.clone(), id.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let by_persona = raw["personas"]
            .as_object()
            .map(|all| {
                all.iter()
                    .filter(|(_, entry)| entry.is_object())
                    .filter_map(|(id, entry)| active(entry).map(|found| (id.clone(), active_wake_names(found))))
                    .collect()
            })
            .unwrap_or_default();
        Self { default, overrides, by_persona }
    }

    fn for_key(&self, key: &str) -> Vec<String> {
        let Some(id) = self.overrides.get(key).or(self.default.as_ref()) else {
            return Vec::new();
        };
        self.by_persona.get(id).cloned().unwrap_or_default()
    }
}

fn has_valid_library_shape(doc: &Value) -> bool {
    doc["format"] == 1
        && doc["personas"].is_object()
        && doc["overrides"].is_object()
        && doc["nextId"].is_u64()
}

fn active_wake_names(found: &Value) -> Vec<String> {
    let listed: Vec<&str> = match found["names"].as_array() {
        Some(names) => names.iter().filter_map(Value::as_str).collect(),
        None => found["name"].as_str().into_iter().collect(),
    };
    listed
        .into_iter()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

fn library_stamp(context: &RuntimeContext) -> Result<Option<LibraryStamp>, ()> {
    let path = context
        .resolve_path(RuntimeArea::Data, FILE, crate::runtime::PathIntent::ReadOptionalFile)
        .map_err(|_| ())?;
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(meta) if !crate::guarded_file::is_link(&meta) && meta.is_file() => Ok(Some(LibraryStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })),
        Ok(_) | Err(_) => Err(()),
    }
}

#[cfg(test)]
pub(crate) fn retains_runtime_for_test(context: &crate::runtime::RuntimeContext) -> bool {
    WAKE_NAMES_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|map| map.contains_key(context.runtime_root()))
}

fn invalidate_wake_names_cache(context: &RuntimeContext) {
    if context.scenario.is_some() {
        return;
    }
    let mut guard = WAKE_NAMES_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let cache = guard.get_or_insert_with(std::collections::HashMap::new);
    let slot = cache.entry(context.runtime_root().to_path_buf()).or_default();
    slot.generation = slot.generation.wrapping_add(1);
    slot.cached = None;
}

type Failure = (u16, String);

/// Checked by every write before the library lock is taken; the returned guard is held until the
/// write commits (the console: configuration gate + fresh credential; `/persona`: gate + fresh owner).
pub type Authority<'a> = &'a dyn Fn() -> Result<Option<crate::conversation_state::Gate>, (u16, String)>;

pub(crate) fn no_authority() -> Result<Option<crate::conversation_state::Gate>, (u16, String)> {
    Ok(None)
}

#[cfg(test)]
pub(crate) fn open_authority() -> Result<Option<crate::conversation_state::Gate>, (u16, String)> {
    Ok(None)
}

pub(crate) fn guard_group_write(
    context: &RuntimeContext,
    origin_key: Option<&str>,
    source: Option<&str>,
) -> Result<(), Failure> {
    let cfg = context
        .load_config()
        .map_err(|_| fail(503, "configuration is unavailable"))?;
    if (origin_key.is_some_and(|k| k.starts_with("group:")) || source == Some("group"))
        && crate::rules::no_group_rewrite_owner_or_persona_enabled(&cfg)
    {
        return Err(fail(403, "group sessions cannot modify personas"));
    }
    Ok(())
}

fn fail(status: u16, message: &str) -> Failure {
    (status, message.to_string())
}

fn now() -> i64 {
    crate::parity_clock::now_ms() as i64
}

fn empty() -> Value {
    json!({"format": 1, "nextId": 1, "default": null, "overrides": {}, "importedRolesAt": null, "personas": {}})
}

/// The stored library; a missing file is an empty library. A damaged file is refused, never repaired.
pub fn load(context: &RuntimeContext) -> Result<Value, Failure> {
    Ok(decode_library(context.read_optional_text(RuntimeArea::Data, FILE))?.unwrap_or_else(empty))
}

fn decode_library(text: Result<Option<String>, &'static str>) -> Result<Option<Value>, Failure> {
    let text = text.map_err(|_| fail(503, "persona library is unavailable"))?;
    let Some(text) = text else { return Ok(None) };
    let doc: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map_err(|_| fail(503, "persona library is damaged"))?;
    if !has_valid_library_shape(&doc) {
        return Err(fail(503, "persona library is damaged"));
    }
    Ok(Some(doc))
}

/// Only available inside the authorized library writer. A manual decision uses
/// the same writer for validation, publication and receipt settlement.
pub(crate) struct LibraryWriter<'a> {
    context: &'a RuntimeContext,
    pub(crate) doc: Value,
}

impl LibraryWriter<'_> {
    pub(crate) fn sync_parent(&self) -> Result<(), Failure> {
        let path = self
            .context
            .resolve_path_detailed(
                RuntimeArea::Data,
                FILE,
                crate::runtime::PathIntent::ReadFile,
            )
            .map_err(|_| fail(503, "persona library is unavailable"))?;
        crate::guarded_file::sync_parent(&path)
            .map_err(|_| fail(503, "persona library is unavailable"))
    }

    pub(crate) fn publish(&self) -> Result<(), Failure> {
        let bytes = serde_json::to_vec_pretty(&self.doc)
            .map_err(|_| fail(500, "persona library could not be encoded"))?;
        let result = self.context.write_personas_once(&bytes);
        // A post-replacement check can fail after the new document became visible.
        invalidate_wake_names_cache(self.context);
        result.map_err(|_| fail(500, "persona library could not be written"))
    }
}

/// Order is fresh social authority, process mutex, personas.lock, then only
/// nonblocking evolution transactions. Release every guard before retry or rebrief.
pub(crate) fn with_library_writer<T>(
    context: &RuntimeContext,
    authority: Authority<'_>,
    change: impl FnOnce(&mut LibraryWriter<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let deadline = std::time::Instant::now() + GATE_WAIT;
    loop {
        {
            let _authority = authority()?;
            let process = match GATE.try_lock() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if process.is_some() {
                match context.open_locked_file(RuntimeArea::Data, GATE_FILE) {
                    Ok(_file) => {
                        let doc = decode_library(context.read_optional_text_for_wait(
                            RuntimeArea::Data,
                            FILE,
                            std::time::Duration::ZERO,
                            std::time::Duration::ZERO,
                        ))?;
                        return change(&mut LibraryWriter {
                            context,
                            doc: doc.unwrap_or_else(empty),
                        });
                    }
                    Err(error) if error == "runtime file is already locked" => {}
                    Err(_) => return Err(fail(503, "persona library is unavailable")),
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(fail(503, "persona library is busy"));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn mutate<T>(context: &RuntimeContext, authority: Authority<'_>, change: impl FnOnce(&mut Value) -> Result<T, Failure>) -> Result<T, Failure> {
    with_library_writer(context, authority, |writer| {
        let out = change(&mut writer.doc)?;
        writer.publish()?;
        Ok(out)
    })
}

fn persona<'a>(doc: &'a Value, id: &str) -> Result<&'a Value, Failure> {
    doc["personas"].get(id).filter(|p| p.is_object()).ok_or_else(|| fail(404, "persona not found"))
}

fn version(persona: &Value, number: u64) -> Option<&Value> {
    persona["versions"].as_array()?.iter().find(|v| v["version"].as_u64() == Some(number))
}

fn latest(persona: &Value) -> Option<&Value> {
    persona["versions"].as_array()?.last()
}

/// A stored version with what rendering needs: a number, a name and a non-empty core.
fn complete(v: &Value) -> bool {
    v["version"].is_u64()
        && v["name"].as_str().is_some_and(|n| !n.trim().is_empty())
        && v["core"].as_str().is_some_and(|c| !c.trim().is_empty())
}

/// Why a version's core or compact form is over its approval budget, or `None` when both fit.
fn over_budget(v: &Value) -> Option<String> {
    let core = crate::briefing::estimate_tokens(v["core"].as_str().unwrap_or(""));
    if core > CORE_TOKENS_MAX {
        return Some(format!("core uses {core} estimated tokens; at most {CORE_TOKENS_MAX}"));
    }
    let compact = crate::briefing::estimate_tokens(v["compact"].as_str().unwrap_or(""));
    if compact > COMPACT_TOKENS_MAX {
        return Some(format!("compact uses {compact} estimated tokens; at most {COMPACT_TOKENS_MAX}"));
    }
    None
}

/// The version in effect: `activeVersion`, only when that record is approved and complete. Every
/// reader (prompt, assignment, auto-approval, names) resolves through here, so a bad stored record
/// is skipped and never rendered; the file itself is never rewritten to repair it.
fn active(persona: &Value) -> Option<&Value> {
    version(persona, persona["activeVersion"].as_u64()?).filter(|v| v["approved"] == true && complete(v))
}

/// The active version's name, else the latest version's.
fn current_name(persona: &Value) -> &str {
    active(persona).or_else(|| latest(persona)).and_then(|v| v["name"].as_str()).unwrap_or("")
}

fn name_taken(doc: &Value, name: &str, except: Option<&str>) -> bool {
    doc["personas"]
        .as_object()
        .is_some_and(|all| all.iter().any(|(id, p)| Some(id.as_str()) != except && current_name(p) == name))
}

fn next_id(doc: &mut Value) -> String {
    let n = doc["nextId"].as_u64().unwrap_or(1);
    doc["nextId"] = json!(n + 1);
    format!("p{n}")
}

fn id_of(body: &Value) -> Result<String, Failure> {
    body["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string).ok_or_else(|| fail(400, "id is required"))
}

fn text(value: &Value, field: &str, required: bool) -> Result<String, Failure> {
    let raw = match value {
        Value::String(raw) => raw.as_str(),
        Value::Null if !required => "",
        Value::Null => return Err(fail(400, &format!("{field} is required"))),
        _ => return Err(fail(400, &format!("{field} must be text"))),
    };
    let normalized = crate::initial_prompts::normalize_text(raw);
    if required && normalized.is_empty() {
        return Err(fail(400, &format!("{field} is required")));
    }
    if crate::text_util::utf16_len(&normalized) > TEXT_MAX {
        return Err(fail(400, &format!("{field} is too long")));
    }
    Ok(normalized)
}

fn short_name(value: &Value, field: &str) -> Result<String, Failure> {
    let name = text(value, field, true)?;
    if name.contains('\n') || crate::text_util::utf16_len(&name) > NAME_MAX {
        return Err(fail(400, &format!("{field} must be one line of at most 40 characters")));
    }
    Ok(name)
}

fn default_rules() -> Value {
    json!({"parts": ["notes"], "perWeek": 3, "monthlyDriftPause": true, "notify": true})
}

fn rules(value: &Value) -> Result<Value, Failure> {
    let Value::Object(map) = value else {
        return if value.is_null() { Ok(default_rules()) } else { Err(fail(400, "autoRules must be an object")) };
    };
    let mut out = default_rules();
    for (key, item) in map {
        match key.as_str() {
            "parts" => {
                let parts = item
                    .as_array()
                    .filter(|parts| parts.iter().all(|p| p.as_str().is_some_and(|p| PARTS.contains(&p))))
                    .ok_or_else(|| fail(400, "autoRules.parts may name core, notes, compact, names or traits"))?;
                out["parts"] = Value::Array(parts.clone());
            }
            "perWeek" => {
                let n = item.as_u64().filter(|n| *n <= 20).ok_or_else(|| fail(400, "autoRules.perWeek must be 0-20"))?;
                out["perWeek"] = json!(n);
            }
            "monthlyDriftPause" | "notify" => {
                let on = item.as_bool().ok_or_else(|| fail(400, &format!("autoRules.{key} must be true or false")))?;
                out[key.as_str()] = json!(on);
            }
            _ => return Err(fail(400, &format!("autoRules.{key} is not a rule"))),
        }
    }
    Ok(out)
}

fn literal_failure_line(value: &Value) -> Result<Option<&str>, Failure> {
    let line = match value {
        Value::Null => return Ok(None),
        Value::String(text) => text,
        _ => return Err(fail(400, "failureLine must be text or null")),
    };
    if line.trim().is_empty() {
        return Ok(None);
    }
    if line.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || crate::text_util::utf16_len(line) > FAILURE_LINE_MAX
    {
        return Err(fail(400, "failureLine must be one line of at most 160 UTF-16 units"));
    }
    Ok(Some(line))
}

fn pick<'a>(body: &'a Value, base: &'a Value, field: &str) -> &'a Value {
    if body.get(field).is_some() { &body[field] } else { &base[field] }
}

/// A new, unapproved version: `base` (the latest version, or nothing) overlaid with `body`.
fn build(base: &Value, body: &Value, number: u64, source: &str) -> Result<Value, Failure> {
    let name = short_name(pick(body, base, "name"), "name")?;
    let core = text(pick(body, base, "core"), "core", true)?;
    let notes = text(pick(body, base, "notes"), "notes", false)?;
    let compact = text(pick(body, base, "compact"), "compact", false)?;
    let names = match pick(body, base, "names") {
        Value::Null => vec![name.clone()],
        Value::Array(items) if items.len() <= NAMES_MAX => {
            items.iter().map(|item| short_name(item, "names")).collect::<Result<Vec<_>, _>>()?
        }
        _ => return Err(fail(400, "names must be a list of up to 10 names")),
    };
    let traits = match pick(body, base, "traits") {
        Value::Null => json!({"neediness": DEFAULT_NEEDINESS}),
        Value::Object(map)
            if map.len() == 1 && map.get("neediness").and_then(Value::as_u64).is_some_and(|n| n <= 3) =>
        {
            json!({"neediness": map["neediness"].clone()})
        }
        _ => return Err(fail(400, "traits.neediness must be 0-3")),
    };
    let edit_mode = match pick(body, base, "editMode") {
        Value::Null => "auto".to_string(),
        Value::String(mode) if mode == "auto" || mode == "manual" => mode.clone(),
        _ => return Err(fail(400, "editMode must be auto or manual")),
    };
    let auto_rules = rules(pick(body, base, "autoRules"))?;
    let failure_line = literal_failure_line(pick(body, base, "failureLine"))?;
    Ok(json!({
        "version": number, "createdAt": now(), "source": source, "approved": false, "approvedAt": null,
        "name": name, "core": core, "notes": notes, "compact": compact, "names": names,
        "traits": traits, "editMode": edit_mode, "autoRules": auto_rules, "failureLine": failure_line
    }))
}

/// Appends `next`; it is in effect at once when its core and compact equal the active version's.
fn settle(entry: &mut Value, mut next: Value) -> u64 {
    let number = next["version"].as_u64().unwrap_or(0);
    let same = active(entry).is_some_and(|a| a["core"] == next["core"] && a["compact"] == next["compact"]);
    if same {
        next["approved"] = json!(true);
        next["approvedAt"] = json!(now());
        select_version(entry, number);
    }
    match entry["versions"].as_array_mut() {
        Some(list) => list.push(next),
        None => entry["versions"] = json!([next]),
    }
    prune(entry);
    number
}

/// Keeps at most `VERSIONS_MAX` versions: the oldest unapproved go first, then the oldest approved;
/// keep the active version, its one-step undo target and the newest version.
fn prune(entry: &mut Value) {
    let undo = active(entry).and_then(|v| v["previousActiveVersion"].as_u64());
    let active = entry["activeVersion"].as_u64();
    let Some(list) = entry["versions"].as_array_mut() else { return };
    while list.len() > VERSIONS_MAX {
        let newest = list.last().and_then(|v| v["version"].as_u64());
        let keep = |v: &Value| v["version"].as_u64().is_some_and(|n| {
            Some(n) == active || Some(n) == newest || Some(n) == undo
        });
        let Some(index) = list.iter().position(|v| !keep(v) && v["approved"] != true).or_else(|| list.iter().position(|v| !keep(v))) else { break };
        list.remove(index);
    }
}

pub fn list(context: &RuntimeContext) -> Result<Value, Failure> {
    let doc = load(context)?;
    let mut personas: Vec<Value> = doc["personas"]
        .as_object()
        .map(|all| {
            all.values()
                .filter(|p| p.is_object())
                .map(|p| {
                    let pending: Vec<Value> = p["versions"]
                        .as_array()
                        .map(|vs| vs.iter().filter(|v| v["approved"] != true).map(|v| v["version"].clone()).collect())
                        .unwrap_or_default();
                    json!({"id": p["id"], "name": current_name(p), "activeVersion": p["activeVersion"],
                        "latestVersion": latest(p).map(|v| v["version"].clone()).unwrap_or(Value::Null),
                        "pendingVersions": pending})
                })
                .collect()
        })
        .unwrap_or_default();
    personas.sort_by_key(|p| p["id"].as_str().and_then(|id| id.strip_prefix('p')).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0));
    Ok(json!({"ok": true, "default": doc["default"], "overrides": doc["overrides"],
        "importedRolesAt": doc["importedRolesAt"],
        "rebriefDue": doc["rebriefDue"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "personas": personas}))
}

/// One persona with every version; each version also reports its estimated `coreTokens` and
/// `compactTokens` (computed here, never stored) against the approval `budgets`.
pub fn item(context: &RuntimeContext, id: &str) -> Result<Value, Failure> {
    let doc = load(context)?;
    let mut found = persona(&doc, id)?.clone();
    if let Some(fields) = found.as_object_mut() {
        fields.remove("suggestionActivation");
    }
    if let Some(versions) = found["versions"].as_array_mut() {
        for v in versions.iter_mut().filter(|v| v.is_object()) {
            let core = crate::briefing::estimate_tokens(v["core"].as_str().unwrap_or(""));
            let compact = crate::briefing::estimate_tokens(v["compact"].as_str().unwrap_or(""));
            v["coreTokens"] = json!(core);
            v["compactTokens"] = json!(compact);
        }
    }
    Ok(json!({"ok": true, "persona": found, "budgets": {"coreTokens": CORE_TOKENS_MAX, "compactTokens": COMPACT_TOKENS_MAX}}))
}

pub fn create(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    guard_group_write(context, body["originKey"].as_str(), body["source"].as_str())?;
    mutate(context, authority, |doc| {
        let next = build(&Value::Null, body, 1, "console")?;
        if name_taken(doc, next["name"].as_str().unwrap_or(""), None) {
            return Err(fail(409, "persona name already exists"));
        }
        let id = next_id(doc);
        doc["personas"][id.as_str()] = json!({"id": id.clone(), "activeVersion": null, "versions": [next]});
        Ok(json!({"ok": true, "id": id, "version": 1}))
    })
}

pub fn update(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    guard_group_write(context, body["originKey"].as_str(), body["source"].as_str())?;
    let id = id_of(body)?;
    mutate(context, authority, |doc| {
        let found = persona(doc, &id)?;
        let base = latest(found).cloned().unwrap_or(Value::Null);
        let next = build(&base, body, base["version"].as_u64().unwrap_or(0) + 1, "console")?;
        // Saving what the latest version already says adds no version.
        if !base.is_null() && CONTENT.iter().all(|field| next[*field] == base[*field])
            && literal_failure_line(&base["failureLine"])? == next["failureLine"].as_str()
        {
            return Ok(json!({"ok": true, "id": id, "version": base["version"], "activeVersion": found["activeVersion"], "unchanged": true}));
        }
        if name_taken(doc, next["name"].as_str().unwrap_or(""), Some(&id)) {
            return Err(fail(409, "persona name already exists"));
        }
        let entry = doc["personas"].get_mut(id.as_str()).ok_or_else(|| fail(404, "persona not found"))?;
        let number = settle(entry, next);
        Ok(json!({"ok": true, "id": id, "version": number, "activeVersion": entry["activeVersion"]}))
    })
}

/// Approves a version and puts it in effect; approving an older version rolls back.
pub fn approve(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    let id = id_of(body)?;
    let number = body["version"].as_u64().ok_or_else(|| fail(400, "version is required"))?;
    mutate(context, authority, |doc| {
        let target = version(persona(doc, &id)?, number).ok_or_else(|| fail(404, "version not found"))?;
        if !complete(target) {
            return Err(fail(409, "version is damaged"));
        }
        // A first approval must fit the persona budgets; putting an approved version back (rollback,
        // an imported card) is not checked again.
        if target["approved"] != true {
            if let Some(error) = over_budget(target) {
                return Err(fail(409, &error));
            }
        }
        // Approval and rollback put this version's name in effect, so it must stay unique.
        if name_taken(doc, target["name"].as_str().unwrap_or(""), Some(&id)) {
            return Err(fail(409, "persona name already exists"));
        }
        let entry = doc["personas"].get_mut(id.as_str()).ok_or_else(|| fail(404, "persona not found"))?;
        let at = now();
        let list = entry["versions"].as_array_mut().ok_or_else(|| fail(503, "persona library is damaged"))?;
        let found = list.iter_mut().find(|v| v["version"].as_u64() == Some(number)).ok_or_else(|| fail(404, "version not found"))?;
        if found["approved"] != true {
            found["approved"] = json!(true);
            found["approvedAt"] = json!(at);
        }
        select_version(entry, number);
        Ok(json!({"ok": true, "id": id, "activeVersion": number}))
    })
}

pub fn duplicate(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    let id = id_of(body)?;
    mutate(context, authority, |doc| {
        let source = persona(doc, &id)?;
        let from = active(source).or_else(|| latest(source)).cloned().ok_or_else(|| fail(409, "persona has no versions"))?;
        let mut patch = json!({"name": body["name"], "names": Value::Null});
        if let Some(names) = body.get("names") {
            patch["names"] = names.clone();
        }
        let mut next = build(&from, &patch, 1, "duplicate")?;
        if name_taken(doc, next["name"].as_str().unwrap_or(""), None) {
            return Err(fail(409, "persona name already exists"));
        }
        let approved = from["approved"] == true;
        if approved {
            next["approved"] = json!(true);
            next["approvedAt"] = json!(now());
        }
        let new_id = next_id(doc);
        doc["personas"][new_id.as_str()] = json!({"id": new_id.clone(),
            "activeVersion": if approved { json!(1) } else { Value::Null }, "versions": [next]});
        Ok(json!({"ok": true, "id": new_id, "version": 1}))
    })
}

pub fn delete(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    let id = id_of(body)?;
    mutate(context, authority, |doc| {
        persona(doc, &id)?;
        let assigned = doc["default"].as_str() == Some(id.as_str())
            || doc["overrides"].as_object().is_some_and(|o| o.values().any(|v| v.as_str() == Some(id.as_str())));
        if assigned {
            return Err(fail(409, "persona is assigned; clear its assignments first"));
        }
        if let Some(all) = doc["personas"].as_object_mut() {
            all.remove(&id);
        }
        Ok(json!({"ok": true, "id": id}))
    })
}

pub fn assign(context: &RuntimeContext, body: &Value, authority: Authority<'_>) -> Result<Value, Failure> {
    let (target, wanted) = assignment(body)?;
    let keys: Vec<_> = crate::social_state::live_sessions(context)
        .map_err(|error| (503, error))?
        .into_keys()
        .collect();
    // Every conversation whose persona changed, plus any whose earlier re-brief failed, is due:
    // `rebriefDue` {key: stamp} survives a failed or interrupted re-brief, so any later assignment
    // (repeating the same one included) re-runs it.
    let (result, due, stamp, before_assignments, after_assignments) = mutate(context, authority, |doc| {
        let before_assignments = AssignmentSnapshot::from_doc(doc);
        let old_default = doc["default"].as_str().map(str::to_string);
        let old_target = target.as_deref().and_then(|key| effective_id(doc, key));
        let before: Vec<Option<String>> = keys.iter().map(|key| effective_id(doc, key)).collect();
        apply_assignment(doc, target.as_deref(), wanted.as_deref())?;
        let assigned_at = now();
        if target.is_none() {
            let new_default = doc["default"].as_str().map(str::to_string);
            if new_default != old_default {
                let had_prior = old_default.is_some() || doc["defaultHadPrior"] == true;
                if old_default.is_some() {
                    doc["defaultHadPrior"] = json!(true);
                }
                if had_prior && new_default.is_some() {
                    doc["defaultReassignedAt"] = json!(assigned_at);
                }
            }
        } else if let Some(key) = target.as_deref() {
            let new_target = effective_id(doc, key);
            if new_target != old_target {
                let had_prior = old_target.is_some() || doc["hadPriorPersona"][key] == true;
                if old_target.is_some() {
                    if !doc["hadPriorPersona"].is_object() {
                        doc["hadPriorPersona"] = json!({});
                    }
                    doc["hadPriorPersona"][key] = json!(true);
                }
                if had_prior && new_target.is_some() {
                    if !doc["reassignedAt"].is_object() {
                        doc["reassignedAt"] = json!({});
                    }
                    doc["reassignedAt"][key] = json!(assigned_at);
                }
            }
        }
        let view: &Value = doc;
        let after_assignments = AssignmentSnapshot::from_doc(view);
        let mut due: Vec<String> = keys
            .iter()
            .zip(before)
            .filter(|(key, old)| effective_id(view, key) != *old)
            .map(|(key, _)| key.clone())
            .collect();
        let waiting: Vec<String> = view["rebriefDue"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
        for key in waiting {
            if !due.contains(&key) {
                due.push(key);
            }
        }
        let stamp = view["rebriefSeq"].as_u64().unwrap_or(0) + 1;
        let result = json!({"default": view["default"], "overrides": view["overrides"]});
        doc["rebriefSeq"] = json!(stamp);
        if !doc["rebriefDue"].is_object() {
            doc["rebriefDue"] = json!({});
        }
        for key in &due {
            doc["rebriefDue"][key.as_str()] = json!(stamp);
        }
        Ok((result, due, stamp, before_assignments, after_assignments))
    })?;
    // The library lock and the authority guard are released before the social gate is taken.
    clear_switched_drop_names(context, &before_assignments, &after_assignments)?;
    let mut rebriefed = Vec::new();
    let mut failed = Vec::new();
    let mut settled = Vec::new();
    for key in due {
        match rebrief(context, &key) {
            Ok(true) => {
                rebriefed.push(key.clone());
                settled.push(key);
            }
            // No completed wake for the active epoch: the next wake starts a fresh briefing anyway.
            Ok(false) => settled.push(key),
            Err(error) => failed.push(json!({"conversation": key, "error": error})),
        }
    }
    if !settled.is_empty() {
        // Best effort: an entry left behind is re-briefed once more by the next assignment. Only
        // this assignment's stamp is removed, never a newer assignment's.
        let _ = mutate(context, authority, |doc| {
            if let Some(waiting) = doc["rebriefDue"].as_object_mut() {
                waiting.retain(|key, value| !(settled.contains(key) && value.as_u64() == Some(stamp)));
            }
            Ok(())
        });
    }
    Ok(json!({"ok": true, "default": result["default"], "overrides": result["overrides"],
        "rebriefed": rebriefed, "rebriefFailed": failed}))
}

/// The next wake compares its installed identity with the approved persona and starts a
/// full briefing generation on a change. Here we count only completed, current sessions.
fn rebrief(context: &RuntimeContext, key: &str) -> Result<bool, String> {
    let _social = crate::conversation_state::acquire(context).map_err(|(_, e)| e)?;
    let Some(token) = crate::conversation_state::read_agent_token(context, key)? else {
        return Ok(false);
    };
    crate::harness::has_briefing(context, key, &crate::social_state::generation(&token))
}

/// `{default: id|null}` or `{conversation: key, persona: id|null}`.
fn assignment(body: &Value) -> Result<(Option<String>, Option<String>), Failure> {
    let target = match (body.get("default"), body.get("conversation")) {
        (Some(_), None) => None,
        (None, Some(conversation)) => Some(
            conversation
                .as_str()
                .and_then(crate::initial_prompts::canonical_key)
                .ok_or_else(|| fail(400, "conversation must be group:<id> or private:<id>"))?,
        ),
        _ => return Err(fail(400, "give either default or conversation")),
    };
    let wanted = match if target.is_some() { &body["persona"] } else { &body["default"] } {
        Value::Null => None,
        Value::String(id) => Some(id.clone()),
        _ => return Err(fail(400, "persona must be an id or null")),
    };
    Ok((target, wanted))
}

fn apply_assignment(doc: &mut Value, target: Option<&str>, wanted: Option<&str>) -> Result<(), Failure> {
    if let Some(id) = wanted {
        if active(persona(doc, id)?).is_none() {
            return Err(fail(409, "persona has no approved version"));
        }
    }
    match (target, wanted) {
        (None, _) => doc["default"] = json!(wanted),
        (Some(key), Some(id)) => doc["overrides"][key] = json!(id),
        (Some(key), None) => {
            if let Some(overrides) = doc["overrides"].as_object_mut() {
                overrides.remove(key);
            }
        }
    }
    Ok(())
}

fn effective_id(doc: &Value, key: &str) -> Option<String> {
    doc["overrides"].get(key).and_then(Value::as_str).or_else(|| doc["default"].as_str()).map(str::to_string)
}

struct AssignmentSnapshot {
    default: Option<String>,
    overrides: std::collections::HashMap<String, String>,
}

impl AssignmentSnapshot {
    fn from_doc(doc: &Value) -> Self {
        let default = doc["default"].as_str().map(str::to_string);
        let overrides = doc["overrides"]
            .as_object()
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|id| (k.clone(), id.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        Self { default, overrides }
    }

    fn effective(&self, key: &str) -> Option<&str> {
        self.overrides
            .get(key)
            .map(String::as_str)
            .or(self.default.as_deref())
    }
}

fn has_non_empty_drop_names(conv: &crate::conversation_state::Conversation) -> bool {
    conv.wake_config().is_some_and(|wc| {
        wc.triggers()
            .drop_names_raw()
            .as_array()
            .is_some_and(|items| !items.is_empty())
    })
}

fn clear_switched_drop_names(
    context: &RuntimeContext,
    before: &AssignmentSnapshot,
    after: &AssignmentSnapshot,
) -> Result<(), Failure> {
    let state = crate::conversation_state::ConversationState::for_runtime(context);
    let preview = state.read_optional_document()?;
    let needs_clear = preview.conversations().any(|(key, conv)| {
        before.effective(key) != after.effective(key) && has_non_empty_drop_names(&conv)
    });
    if !needs_clear {
        return Ok(());
    }
    state.update_document(|doc| {
        for key in doc.conversation_keys() {
            if before.effective(&key) == after.effective(&key) {
                continue;
            }
            let Some(mut conv) = doc.conversation(&key) else {
                continue;
            };
            if !has_non_empty_drop_names(&conv) {
                continue;
            }
            conv.wake_config_mut()
                .mutate_triggers(|tr| tr.set_drop_names_raw(json!([])));
            doc.set_conversation(key, conv);
        }
        Ok(())
    })
}

/// The active assignment and approved identity used to detect a new briefing generation.
pub(crate) fn briefing_identity(context: &RuntimeContext, key: &str) -> Option<String> {
    let doc = load(context).ok()?;
    let id = effective_id(&doc, key)?;
    let version = active(doc["personas"].get(&id)?)?;
    Some(approved_identity(&id, version))
}

// Fingerprint stored fields, before rendering trims the name and compact form.
fn approved_identity(id: &str, version: &Value) -> String {
    use sha2::{Digest, Sha256};
    let identity = json!([id, version["name"], version["core"], version["compact"]]);
    format!("{:x}", Sha256::digest(identity.to_string()))
}

/// Literal owner-authored text from the conversation's current approved persona version.
pub(crate) fn failure_line(context: &RuntimeContext, key: &str) -> Option<String> {
    let doc = load(context).ok()?;
    let id = effective_id(&doc, key)?;
    let version = active(doc["personas"].get(&id)?)?;
    literal_failure_line(&version["failureLine"]).ok().flatten().map(str::to_owned)
}

/// Companion modes (`chat`, `reserved2`) use personas; `closed-agent` uses `prompt.mode.closedAgent`.
pub(crate) fn applies(context: &RuntimeContext) -> bool {
    crate::social_state::mode_checked(context).is_ok_and(|mode| mode.is_companion())
}

/// Active approved persona details for `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActivePersona {
    pub id: String,
    pub name: String,
    pub core: String,
    pub compact: Option<String>,
    pub names: Vec<String>,
}

/// Resolution of the conversation's persona library state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersonaLookup {
    /// Outside companion modes, or no persona is assigned to this conversation.
    Unassigned,
    /// An assigned persona resolved to an approved, complete active version.
    Active(ActivePersona),
    /// A persona is assigned (or the library could not be read/parsed), and no approved active version loaded.
    Unavailable { id: Option<String>, reason: String },
}

/// Formats `【人设】<name>\n<body>\n\n` with UTF-16 truncation at `limit`.
pub(crate) fn format_block(name: &str, body: &str, limit: usize) -> String {
    let body = crate::text_util::truncate_text(body, limit as i64);
    format!("【人设】{name}\n{body}\n\n")
}

#[cfg(test)]
static WAKE_NAMES_PARSES: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn wake_names_parse_count(context: &RuntimeContext) -> usize {
    let root = context.runtime_root();
    WAKE_NAMES_PARSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|path| path.as_path() == root)
        .count()
}

/// Resolves the active approved persona (or unavailability) for `key`.
pub(crate) fn lookup(context: &RuntimeContext, key: &str) -> PersonaLookup {
    if !applies(context) {
        return PersonaLookup::Unassigned;
    }
    lookup_assigned(context, key, |_, _| {})
}

/// Capture generation, rendered identity and wake names from the same approved
/// version. Publication still re-reads the library to catch assignment changes.
pub(crate) fn briefing_persona(context: &RuntimeContext, key: &str) -> (Option<String>, PersonaLookup) {
    if !applies(context) {
        return (briefing_identity(context, key), PersonaLookup::Unassigned);
    }
    let mut identity = None;
    let selected = lookup_assigned(context, key, |id, version| {
        identity = Some(approved_identity(id, version));
    });
    (identity, selected)
}

fn lookup_assigned(
    context: &RuntimeContext,
    key: &str,
    on_approved: impl FnOnce(&str, &Value),
) -> PersonaLookup {
    let text = match context.read_optional_text(RuntimeArea::Data, FILE) {
        Ok(Some(text)) => text,
        Ok(None) => return PersonaLookup::Unassigned,
        Err(_) => {
            return PersonaLookup::Unavailable {
                id: None,
                reason: "persona library is unavailable".to_string(),
            }
        }
    };
    let raw: Value = match serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) {
        Ok(doc) => doc,
        Err(_) => {
            return PersonaLookup::Unavailable {
                id: None,
                reason: "persona library is damaged".to_string(),
            }
        }
    };
    if !has_valid_library_shape(&raw) {
        return match effective_id(&raw, key) {
            Some(id) => PersonaLookup::Unavailable {
                id: Some(id),
                reason: "persona library is damaged".to_string(),
            },
            None => PersonaLookup::Unassigned,
        };
    }
    let Some(id) = effective_id(&raw, key) else {
        return PersonaLookup::Unassigned;
    };
    let Some(entry) = raw["personas"].get(&id).filter(|p| p.is_object()) else {
        return PersonaLookup::Unavailable {
            id: Some(id),
            reason: "assigned persona not found".to_string(),
        };
    };
    let Some(found) = active(entry) else {
        return PersonaLookup::Unavailable {
            id: Some(id),
            reason: "assigned persona has no approved active version".to_string(),
        };
    };
    on_approved(&id, found);
    let name = found["name"].as_str().unwrap_or("").trim().to_string();
    let core = found["core"].as_str().unwrap_or("").to_string();
    let compact = found["compact"]
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let names = active_wake_names(found);
    PersonaLookup::Active(ActivePersona {
        id,
        name,
        core,
        compact,
        names,
    })
}

/// Owner-approved compact persona text for `key`, or `None` when blank, unapproved, missing, or outside companion modes.
#[cfg(test)]
pub(crate) fn active_compact(context: &RuntimeContext, _cfg: &Value, key: &str) -> Option<String> {
    match lookup(context, key) {
        PersonaLookup::Active(persona) => persona.compact,
        PersonaLookup::Unassigned | PersonaLookup::Unavailable { .. } => None,
    }
}

/// Active persona forms of address (`name` followed by any additional wake `names`), deduplicated.
pub(crate) fn active_forms_of_address(context: &RuntimeContext, key: &str) -> Vec<String> {
    let PersonaLookup::Active(persona) = lookup(context, key) else {
        return Vec::new();
    };
    let mut forms = Vec::new();
    if !persona.name.is_empty() {
        forms.push(persona.name);
    }
    for name in persona.names {
        if !forms.contains(&name) {
            forms.push(name);
        }
    }
    forms
}

/// Active persona's neediness trait (`0..=3`), falling back to `DEFAULT_NEEDINESS` (`1`) when
/// unassigned, unreadable, or outside companion modes.
pub(crate) fn active_neediness(context: &RuntimeContext, _cfg: &Value, key: &str) -> u8 {
    if !applies(context) {
        return DEFAULT_NEEDINESS;
    }
    let Ok(doc) = load(context) else {
        return DEFAULT_NEEDINESS;
    };
    let Some(found) = effective_id(&doc, key)
        .and_then(|id| doc["personas"].get(&id).and_then(active))
    else {
        return DEFAULT_NEEDINESS;
    };
    found["traits"]["neediness"]
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .filter(|n| *n <= 3)
        .unwrap_or(DEFAULT_NEEDINESS)
}

/// The wake words the conversation's persona declares (`wake_words.rs`): the active version's `names`,
/// or its name when a version has no list; empty outside companion modes, without an assigned persona
/// or with a damaged library. Cached per runtime keyed by `personas.json` stamp (`len`, `modified`)
/// and invalidated on library writes.
pub(crate) fn wake_names(context: &RuntimeContext, key: &str) -> Vec<String> {
    if !applies(context) {
        return Vec::new();
    }
    if context.scenario.is_some() {
        return load(context)
            .map(|doc| WakeNamesIndex::from_doc(&doc).for_key(key))
            .unwrap_or_default();
    }
    let Ok(Some(stamp)) = library_stamp(context) else {
        invalidate_wake_names_cache(context);
        return Vec::new();
    };
    let root = context.runtime_root().to_path_buf();
    let gen_before = {
        let mut guard = WAKE_NAMES_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        let cache = guard.get_or_insert_with(std::collections::HashMap::new);
        let slot = cache.entry(root.clone()).or_default();
        if let Some((cached_stamp, index)) = &slot.cached {
            if *cached_stamp == stamp {
                return index.for_key(key);
            }
        }
        slot.generation
    };
    let Ok(Some(text)) = context.read_optional_text(RuntimeArea::Data, FILE) else {
        invalidate_wake_names_cache(context);
        return Vec::new();
    };
    #[cfg(test)]
    WAKE_NAMES_PARSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(root.clone());
    let index = serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text))
        .map(|raw| WakeNamesIndex::from_doc(&raw))
        .unwrap_or_default();
    if library_stamp(context) == Ok(Some(stamp)) {
        let mut guard = WAKE_NAMES_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        let cache = guard.get_or_insert_with(std::collections::HashMap::new);
        let slot = cache.entry(root).or_default();
        if slot.generation == gen_before {
            slot.cached = Some((stamp, index.clone()));
        }
    }
    index.for_key(key)
}

pub(crate) fn effective_id_in_doc(doc: &Value, key: &str) -> Option<String> {
    effective_id(doc, key)
}

pub(crate) fn active_id_for_conversation(context: &RuntimeContext, key: &str) -> Option<String> {
    let doc = load(context).ok()?;
    effective_id(&doc, key)
}

/// Minimum timestamp (`ms`) a legacy/unstamped message on `key` must have to be attributed to
/// `persona_id`, when `key` was previously assigned to a different persona.
pub(crate) fn reassigned_floor(doc: &Value, key: &str, persona_id: &str) -> Option<i64> {
    if effective_id(doc, key).as_deref() != Some(persona_id) {
        return None;
    }
    let has_override = doc["overrides"].get(key).and_then(Value::as_str).is_some();
    let conv_ts = doc["reassignedAt"].get(key).and_then(Value::as_i64);
    if has_override {
        conv_ts
    } else {
        [conv_ts, doc["defaultReassignedAt"].as_i64()]
            .into_iter()
            .flatten()
            .max()
    }
}

pub(crate) fn active_version_record(doc: &Value, id: &str) -> Option<Value> {
    let entry = doc["personas"].get(id).filter(|p| p.is_object())?;
    active(entry).cloned()
}

pub(crate) fn normalized_rules_or_default(version: &Value) -> Value {
    rules(&version["autoRules"]).unwrap_or_else(|_| default_rules())
}

pub(crate) fn normalized_edit_mode(version: &Value) -> &'static str {
    if version["editMode"].as_str() == Some("manual") {
        "manual"
    } else {
        "auto"
    }
}

/// Baseline approved version for rolling 30-day drift measurement: latest approved version at or
/// before `cutoff_ms`, falling back to the earliest approved version.
pub(crate) fn baseline_version_for_drift(entry: &Value, cutoff_ms: i64) -> Option<Value> {
    let versions = entry["versions"].as_array()?;
    let at_or_before = versions
        .iter()
        .rfind(|v| {
            v["approved"] == true
                && complete(v)
                && v["createdAt"].as_i64().is_some_and(|ts| ts <= cutoff_ms)
        });
    if let Some(found) = at_or_before {
        return Some(found.clone());
    }
    versions
        .iter()
        .find(|v| v["approved"] == true && complete(v))
        .cloned()
}

/// Updates `editMode` and/or `autoRules` on persona `id` without altering `core`/`compact`, so the
/// active version advances immediately when an active version exists.
pub(crate) fn update_auto_rules(
    context: &RuntimeContext,
    body: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    guard_group_write(context, body["originKey"].as_str(), body["source"].as_str())?;
    let id = id_of(body)?;
    mutate(context, authority, |doc| {
        let found = persona(doc, &id)?;
        let base = active(found).or_else(|| latest(found)).cloned().ok_or_else(|| fail(409, "persona has no versions"))?;
        let mut patch = json!({});
        if let Some(mode) = body.get("editMode") {
            patch["editMode"] = mode.clone();
        }
        if let Some(auto_rules) = body.get("autoRules") {
            patch["autoRules"] = auto_rules.clone();
        }
        let next = build(&base, &patch, latest(found).and_then(|v| v["version"].as_u64()).unwrap_or(0) + 1, "console")?;
        if CONTENT.iter().all(|field| next[*field] == base[*field])
            && literal_failure_line(&base["failureLine"])? == next["failureLine"].as_str()
        {
            return Ok(json!({
                "ok": true,
                "id": id,
                "version": base["version"],
                "activeVersion": found["activeVersion"],
                "editMode": next["editMode"],
                "autoRules": next["autoRules"],
                "unchanged": true
            }));
        }
        if name_taken(doc, next["name"].as_str().unwrap_or(""), Some(&id)) {
            return Err(fail(409, "persona name already exists"));
        }
        let entry = doc["personas"].get_mut(id.as_str()).ok_or_else(|| fail(404, "persona not found"))?;
        let edit_mode = next["editMode"].clone();
        let auto_rules = next["autoRules"].clone();
        let number = settle(entry, next);
        Ok(json!({
            "ok": true,
            "id": id,
            "version": number,
            "activeVersion": entry["activeVersion"],
            "editMode": edit_mode,
            "autoRules": auto_rules,
            "unchanged": false
        }))
    })
}

/// Appends a candidate version built on top of `expected_base_version` with `source` (`"auto"` or
/// `"manual-suggestion"`). When `auto_activate` is false, `activeVersion` remains untouched until
/// faithfulness verification completes.
pub(crate) fn create_candidate_version(
    context: &RuntimeContext,
    persona_id: &str,
    expected_base_version: u64,
    patched_fields: &Value,
    source: &str,
    auto_activate: bool,
    authority: Authority<'_>,
) -> Result<(u64, Value), Failure> {
    mutate(context, authority, |doc| {
        append_candidate(
            doc,
            persona_id,
            expected_base_version,
            patched_fields,
            source,
            auto_activate,
        )
    })
}

pub(crate) fn append_candidate(
    doc: &mut Value,
    persona_id: &str,
    expected_base_version: u64,
    patched_fields: &Value,
    source: &str,
    auto_activate: bool,
) -> Result<(u64, Value), Failure> {
    let found = persona(doc, persona_id)?;
    let current_active =
        active(found).ok_or_else(|| fail(409, "persona has no approved active version"))?;
    if current_active["version"].as_u64() != Some(expected_base_version) {
        return Err(fail(409, "persona active version changed concurrently"));
    }
    let next_num = latest(found)
        .and_then(|v| v["version"].as_u64())
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| fail(503, "persona version is unavailable"))?;
    let mut next = build(current_active, patched_fields, next_num, source)?;
    if let Some(error) = over_budget(&next) {
        return Err(fail(409, &error));
    }
    if name_taken(doc, next["name"].as_str().unwrap_or(""), Some(persona_id)) {
        return Err(fail(409, "persona name already exists"));
    }
    if auto_activate {
        next["approved"] = json!(true);
        next["approvedAt"] = json!(now());
        next["previousActiveVersion"] = json!(expected_base_version);
    }
    let entry = doc["personas"]
        .get_mut(persona_id)
        .ok_or_else(|| fail(404, "persona not found"))?;
    if auto_activate {
        select_version(entry, next_num);
    }
    match entry["versions"].as_array_mut() {
        Some(list) => list.push(next.clone()),
        None => entry["versions"] = json!([next.clone()]),
    }
    prune(entry);
    Ok((next_num, next))
}

/// Activates or reverts a candidate auto version after faithfulness verification.
pub(crate) fn finalize_auto_candidate(
    context: &RuntimeContext,
    persona_id: &str,
    candidate_version: u64,
    expected_base_version: u64,
    decision: Result<&str, &str>,
    authority: Authority<'_>,
) -> Result<u64, Failure> {
    mutate(context, authority, |doc| {
        let found = persona(doc, persona_id)?;
        let target = version(found, candidate_version).ok_or_else(|| fail(404, "version not found"))?;
        if decision.is_ok() {
            if !complete(target) {
                return Err(fail(409, "version is damaged"));
            }
            if let Some(error) = over_budget(target) {
                return Err(fail(409, &error));
            }
            if name_taken(doc, target["name"].as_str().unwrap_or(""), Some(persona_id)) {
                return Err(fail(409, "persona name already exists"));
            }
            if found["activeVersion"].as_u64() != Some(expected_base_version) {
                return Err(fail(409, "persona active version changed concurrently"));
            }
        }
        let entry = doc["personas"].get_mut(persona_id).ok_or_else(|| fail(404, "persona not found"))?;
        let at = now();
        let list = entry["versions"].as_array_mut().ok_or_else(|| fail(503, "persona library is damaged"))?;
        let candidate = list
            .iter_mut()
            .find(|v| v["version"].as_u64() == Some(candidate_version))
            .ok_or_else(|| fail(404, "version not found"))?;
        match decision {
            Ok(application) => {
                candidate["approved"] = json!(true);
                candidate["approvedAt"] = json!(at);
                candidate["previousActiveVersion"] = json!(expected_base_version);
                select_version(entry, candidate_version);
                record_activation(entry, application, candidate_version, expected_base_version)?;
                Ok(candidate_version)
            }
            Err(reason) => {
                candidate["approved"] = json!(false);
                candidate["approvedAt"] = Value::Null;
                candidate["faithfulnessFailed"] = json!(true);
                candidate["revertReason"] = json!(reason);
                if entry["activeVersion"].as_u64() == Some(candidate_version) {
                    select_version(entry, expected_base_version);
                }
                Ok(expected_base_version)
            }
        }
    })
}

/// A choice, including choosing the same version again, ends the previous activation.
pub(crate) fn select_version(entry: &mut Value, number: u64) {
    entry["activeVersion"] = json!(number);
    if let Some(fields) = entry.as_object_mut() {
        fields.remove("suggestionActivation");
    }
}

fn approved_version<'a>(entry: &'a Value, number: u64, error: &str) -> Result<&'a Value, Failure> {
    let versions = entry["versions"].as_array().ok_or_else(|| fail(409, error))?;
    let mut matches = versions.iter().filter(|v| v["version"].as_u64() == Some(number));
    let record = matches.next().ok_or_else(|| fail(409, error))?;
    if matches.next().is_some() || !complete(record) || record["approved"] != true {
        return Err(fail(409, error));
    }
    Ok(record)
}

fn activation_proof<'a>(
    entry: &'a Value,
    application: &str,
    applied: u64,
    previous: u64,
) -> Result<(String, &'a str), Failure> {
    if entry["activeVersion"].as_u64() != Some(applied) {
        return Err(fail(409, "persona active version changed"));
    }
    let target = approved_version(entry, applied, "active version is ambiguous or damaged")?;
    if previous == 0 || previous >= applied || target["previousActiveVersion"].as_u64() != Some(previous) {
        return Err(fail(409, "suggestion predecessor is inconsistent"));
    }
    let predecessor = approved_version(entry, previous, "previous version is missing, unapproved or damaged")?;
    let name = predecessor["name"].as_str().ok_or_else(|| fail(409, "previous name is unavailable"))?;
    let proof = crate::console::sha256_hex(&json!([entry["id"], application, target, predecessor]).to_string());
    Ok((proof, name))
}

pub(crate) fn record_activation(
    entry: &mut Value, application: &str, applied: u64, previous: u64,
) -> Result<(), Failure> {
    let (proof, _) = activation_proof(entry, application, applied, previous)?;
    entry["suggestionActivation"] = json!(proof);
    Ok(())
}

pub(crate) fn undo_target(
    doc: &Value, id: &str, application: &str, applied: u64, previous: u64,
) -> Result<String, Failure> {
    let entry = persona(doc, id)?;
    let (proof, name) = activation_proof(entry, application, applied, previous)?;
    let stored = entry["suggestionActivation"].as_str()
        .ok_or_else(|| fail(409, "suggestion activation is unavailable or was superseded"))?;
    if proof != stored || entry["id"] != id {
        return Err(fail(409, "suggestion activation proof is inconsistent"));
    }
    if name_taken(doc, name, Some(id)) {
        return Err(fail(409, "previous persona name is already in use"));
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    fn fixture(label: &str) -> (std::path::PathBuf, crate::runtime::RuntimeContext) {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../backups/ticket 19 persona fixtures")
            .join(format!("library-{label}-{}-{}", std::process::id(), crate::parity_clock::now_ms()));
        let root = crate::install_root::development_root(root);
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token","ownerQQ":1,"socialV2":{"wake":{}}}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{"group:1":{"agentToken":"fixture-epoch"}}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#).unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    fn open() -> super::Authority<'static> {
        &super::open_authority
    }

    fn new_id(created: Value) -> String {
        created["id"].as_str().unwrap().to_string()
    }

    #[test]
    fn persona_writes_commit_only_while_the_authority_holds() {
        let (root, context) = fixture("authority");
        let revoked = || Err((401, "console credential was revoked".to_string()));
        assert_eq!(super::create(&context, &json!({"name": "甲", "core": "核心。"}), &revoked).unwrap_err().0, 401);
        let revoked_context = crate::console_front::revoked_admin_context(&context);
        let (status, _, body) = crate::console_persona::route(
            crate::console_front::AdminCaller::new(&revoked_context),
            "POST",
            "/api/personas/create",
            &std::collections::HashMap::new(),
            r#"{"name":"甲","core":"核心。"}"#,
        );
        assert_eq!(status, 401, "{body}");
        assert!(!root.join("data/personas.json").exists(), "nothing was written");
        let _ = new_id(super::create(&context, &json!({"name": "甲", "core": "核心。"}), open()).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_an_approved_complete_version_can_be_assigned_or_approved() {
        let (root, context) = fixture("validation");
        std::fs::write(root.join("data/personas.json"), r#"{"format":1,"nextId":2,"default":null,"overrides":{},"importedRolesAt":null,"personas":{"p1":{"id":"p1","activeVersion":2,"versions":[{"version":1,"approved":true,"name":"甲","core":"甲的核心。"},{"version":2,"approved":false,"name":"甲","core":"草稿。"},{"version":3,"approved":false,"name":"甲"}]}}}"#).unwrap();
        assert_eq!(super::assign(&context, &json!({"default": "p1"}), open()).unwrap_err().0, 409, "an unapproved active version is not in effect");
        assert_eq!(super::approve(&context, &json!({"id": "p1", "version": 3}), open()).unwrap_err().0, 409, "a version without a core is never put in effect");
        super::approve(&context, &json!({"id": "p1", "version": 1}), open()).unwrap();
        assert_eq!(super::assign(&context, &json!({"default": "p1"}), open()).unwrap()["default"], "p1");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn approval_and_rollback_refuse_a_name_another_persona_uses() {
        let (root, context) = fixture("unique");
        let a = new_id(super::create(&context, &json!({"name": "甲", "core": "甲的核心。"}), open()).unwrap());
        super::approve(&context, &json!({"id": a, "version": 1}), open()).unwrap();
        // A pending rename to 乙: the core changes too, so it waits for approval.
        assert_eq!(super::update(&context, &json!({"id": a, "name": "乙", "core": "改名后的核心。"}), open()).unwrap()["activeVersion"], 1);
        let b = new_id(super::create(&context, &json!({"name": "乙", "core": "乙的核心。"}), open()).unwrap());
        super::approve(&context, &json!({"id": b, "version": 1}), open()).unwrap();
        assert_eq!(super::approve(&context, &json!({"id": a, "version": 2}), open()).unwrap_err().0, 409);
        let names: Vec<Value> = super::list(&context).unwrap()["personas"].as_array().unwrap().iter().map(|p| p["name"].clone()).collect();
        assert_eq!(names, vec![json!("甲"), json!("乙")]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_identical_save_adds_no_version_and_at_most_fifty_versions_are_kept() {
        let (root, context) = fixture("versions");
        let id = new_id(super::create(&context, &json!({"name": "甲", "core": "核心。"}), open()).unwrap());
        super::approve(&context, &json!({"id": id, "version": 1}), open()).unwrap();
        assert_eq!(super::update(&context, &json!({"id": id, "notes": "笔记。"}), open()).unwrap()["version"], 2);
        let again = super::update(&context, &json!({"id": id, "notes": "笔记。"}), open()).unwrap();
        assert_eq!((again["version"].clone(), again["unchanged"].clone()), (json!(2), json!(true)));
        // v2 is active (a notes-only edit is in effect at once); 60 core drafts wait for approval.
        for n in 0..60 {
            super::update(&context, &json!({"id": id, "core": format!("草稿{n}。")}), open()).unwrap();
        }
        let item = super::item(&context, &id).unwrap();
        let numbers: Vec<u64> = item["persona"]["versions"].as_array().unwrap().iter().filter_map(|v| v["version"].as_u64()).collect();
        assert_eq!(numbers.len(), 50);
        assert_eq!(item["persona"]["activeVersion"], 2);
        assert_eq!((numbers[0], numbers[1], numbers[2], numbers[49]), (1, 2, 15, 62), "the oldest drafts went first: {numbers:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn assignment_ignores_historical_sessions_and_refuses_unreadable_live_inventory() {
        let (root, context) = fixture("live-assignment");
        let root = crate::runtime::tests::FixtureRoot(root);
        let id = new_id(super::create(&context, &json!({"name":"甲","core":"核心。"}), open()).unwrap());
        super::approve(&context, &json!({"id":id,"version":1}), open()).unwrap();
        crate::harness::store::seed_session(&context, "group:1", "retired", "old-token");
        std::fs::write(root.0.join("data/sessions.json"), b"{broken").unwrap();
        std::fs::create_dir_all(root.0.join("data/locks/sessions.lock")).unwrap();
        let assigned = super::assign(&context, &json!({"default": id}), open()).unwrap();
        assert_eq!(assigned["rebriefed"], json!([]));
        assert_eq!(assigned["rebriefFailed"], json!([]));
        assert_eq!(std::fs::read(root.0.join("data/sessions.json")).unwrap(), b"{broken");
        std::fs::write(root.0.join("data/conversations.db"), b"invalid inventory").unwrap();
        let refused = super::assign(&context, &json!({"default": null}), open()).unwrap_err();
        assert_eq!(refused.0, 503);
        assert_eq!(super::list(&context).unwrap()["default"], id);
    }

    fn seed_delivered_briefing(context: &crate::runtime::RuntimeContext, mut record: Value) {
        use crate::briefing_delivery::{delivered, hold, plan};

        let wake = plan(&record);
        assert!(wake.full);
        assert!(hold(&mut record, &wake, "wake", "revision", &Default::default(), &[]));
        record["fullSeq"] = json!(1);
        assert!(delivered(&mut record, "wake", 1));
        crate::harness::store::seed_completed_briefing(context, &record);
    }

    #[test]
    fn rebrief_refuses_a_busy_inventory_without_waiting_under_the_social_gate() {
        let (root, context) = fixture("rebrief-busy");
        let root = crate::runtime::tests::FixtureRoot(root);
        let epoch = crate::social_state::generation("fixture-epoch");
        let record = crate::briefing_delivery::fresh("group:1", &epoch);
        crate::harness::store::seed_completed_briefing(&context, &record);
        assert!(!super::rebrief(&context, "group:1").unwrap());
        seed_delivered_briefing(&context, record);
        let db = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE").unwrap();
        let start = std::time::Instant::now();
        let result = super::rebrief(&context, "group:1");
        let elapsed = start.elapsed();
        db.execute_batch("ROLLBACK").unwrap();
        drop(db);
        assert!(result.is_err());
        assert!(elapsed < std::time::Duration::from_secs(2), "rebrief queued under the social gate for {elapsed:?}");
        assert!(super::rebrief(&context, "group:1").unwrap());
    }

    #[test]
    fn a_failed_rebrief_stays_due_and_repeating_the_assignment_retries_it() {
        let (root, context) = fixture("rebrief");
        let id = new_id(super::create(&context, &json!({"name": "甲", "core": "核心。"}), open()).unwrap());
        super::approve(&context, &json!({"id": id, "version": 1}), open()).unwrap();
        let epoch = crate::social_state::generation("fixture-epoch");
        let record = crate::briefing_delivery::fresh("group:1", &epoch);
        seed_delivered_briefing(&context, record);
        // The social gate stays busy longer than a re-brief waits: the assignment is saved, its re-brief fails.
        let held = crate::social_state::acquire_gate(&context).unwrap();
        let first = super::assign(&context, &json!({"default": id}), open()).unwrap();
        drop(held);
        assert_eq!(first["rebriefFailed"][0]["conversation"], "group:1", "{first}");
        assert_eq!(super::list(&context).unwrap()["rebriefDue"], json!(["group:1"]));
        assert!(crate::harness::has_briefing(&context, "group:1", &epoch).unwrap());
        // The same assignment changes nothing, yet re-runs the re-brief that is still due.
        let again = super::assign(&context, &json!({"default": id}), open()).unwrap();
        assert_eq!(again["rebriefed"], json!(["group:1"]), "{again}");
        assert_eq!(crate::social_state::token(&context, "group:1").unwrap().as_deref(), Some("fixture-epoch"));
        assert_eq!(super::list(&context).unwrap()["rebriefDue"], json!([]));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn approval_refuses_a_core_or_compact_over_its_budget_but_allows_a_rollback() {
        let (root, context) = fixture("budget");
        let at = |core: usize, compact: usize| json!({"name": "甲", "core": "长".repeat(core), "compact": "短".repeat(compact)});
        let id = new_id(super::create(&context, &at(super::CORE_TOKENS_MAX + 1, 10), open()).unwrap());
        let refused = super::approve(&context, &json!({"id": id, "version": 1}), open()).unwrap_err();
        assert_eq!(refused.0, 409);
        assert!(refused.1.contains("1501") && refused.1.contains("1500"), "{}", refused.1);
        super::update(&context, &json!({"id": id, "core": "长".repeat(super::CORE_TOKENS_MAX)}), open()).unwrap();
        assert_eq!(super::approve(&context, &json!({"id": id, "version": 2}), open()).unwrap()["activeVersion"], 2, "exactly the budget is allowed");
        super::update(&context, &json!({"id": id, "compact": "短".repeat(super::COMPACT_TOKENS_MAX + 1)}), open()).unwrap();
        assert_eq!(super::approve(&context, &json!({"id": id, "version": 3}), open()).unwrap_err().0, 409);
        super::update(&context, &json!({"id": id, "compact": "短".repeat(super::COMPACT_TOKENS_MAX)}), open()).unwrap();
        assert_eq!(super::approve(&context, &json!({"id": id, "version": 4}), open()).unwrap()["activeVersion"], 4);
        // ASCII counts one token per four characters: 6000 letters are 1500 tokens, 6001 are 1501.
        assert_eq!(crate::briefing::estimate_tokens(&"a".repeat(6000)), 1500);
        assert_eq!(crate::briefing::estimate_tokens(&"a".repeat(6001)), 1501);
        // An already approved version over the budget (an imported card) can be put back in effect.
        std::fs::write(root.join("data/personas.json"), json!({"format": 1, "nextId": 2, "default": null, "overrides": {}, "importedRolesAt": 1,
            "personas": {"p1": {"id": "p1", "activeVersion": 2, "versions": [
                {"version": 1, "approved": true, "name": "乙", "core": "长".repeat(2000)},
                {"version": 2, "approved": true, "name": "乙", "core": "短。"}]}}}).to_string()).unwrap();
        assert_eq!(super::approve(&context, &json!({"id": "p1", "version": 1}), open()).unwrap()["activeVersion"], 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_api_defaults_names_to_the_name_and_keeps_an_explicit_empty_list() {
        let (root, context) = fixture("names-default");
        let names = |id: &str| super::load(&context).unwrap()["personas"][id]["versions"][0]["names"].clone();
        let blank = new_id(super::create(&context, &json!({"name": "甲", "core": "核心。"}), open()).unwrap());
        assert_eq!(names(&blank), json!(["甲"]), "no names given: the persona's name");
        let none = new_id(super::create(&context, &json!({"name": "乙", "core": "核心。", "names": []}), open()).unwrap());
        assert_eq!(names(&none), json!([]), "an explicit empty list stays empty");
        super::update(&context, &json!({"id": none, "core": "新核心。"}), open()).unwrap();
        assert_eq!(super::load(&context).unwrap()["personas"][none.as_str()]["versions"][1]["names"], json!([]), "an update without names keeps the list");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn duplicate_does_not_copy_source_names_unless_supplied() {
        let (root, context) = fixture("duplicate-names");
        let src_id = new_id(
            super::create(
                &context,
                &json!({"name": "小鲸鱼", "core": "核心。", "names": ["小鲸鱼", "鲸鱼"]}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": src_id, "version": 1}), open()).unwrap();

        let dup_default = new_id(
            super::duplicate(&context, &json!({"id": src_id, "name": "小鲸鱼二号"}), open()).unwrap(),
        );
        let dup_custom = new_id(
            super::duplicate(
                &context,
                &json!({"id": src_id, "name": "小鲸鱼三号", "names": ["三号", "阿鲸"]}),
                open(),
            )
            .unwrap(),
        );
        let dup_empty = new_id(
            super::duplicate(
                &context,
                &json!({"id": src_id, "name": "小鲸鱼四号", "names": []}),
                open(),
            )
            .unwrap(),
        );

        let doc = super::load(&context).unwrap();
        assert_eq!(
            doc["personas"][dup_default.as_str()]["versions"][0]["names"],
            json!(["小鲸鱼二号"]),
            "omitting names on duplicate must not copy source persona names"
        );
        assert_eq!(
            doc["personas"][dup_custom.as_str()]["versions"][0]["names"],
            json!(["三号", "阿鲸"]),
            "explicit names on duplicate are kept"
        );
        assert_eq!(
            doc["personas"][dup_empty.as_str()]["versions"][0]["names"],
            json!([]),
            "explicit empty names on duplicate stay empty"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn wake_names_caches_by_mtime_and_invalidates_on_writes() {
        let (root, context) = fixture("wake-names-cache");
        let p1 = new_id(
            super::create(
                &context,
                &json!({"name": "小鲸鱼", "core": "核心。", "names": ["小鲸鱼", "鲸鱼"]}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": p1, "version": 1}), open()).unwrap();
        let p2 = new_id(
            super::create(
                &context,
                &json!({"name": "会计", "core": "核心。", "names": ["会计"]}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": p2, "version": 1}), open()).unwrap();
        super::assign(&context, &json!({"default": p1}), open()).unwrap();

        assert_eq!(super::wake_names_parse_count(&context), 0);
        for _ in 0..3 {
            assert_eq!(
                super::wake_names(&context, "group:1"),
                vec!["小鲸鱼".to_string(), "鲸鱼".to_string()]
            );
        }
        for _ in 0..2 {
            assert_eq!(
                super::wake_names(&context, "group:2"),
                vec!["小鲸鱼".to_string(), "鲸鱼".to_string()]
            );
        }
        assert_eq!(
            super::wake_names_parse_count(&context),
            1,
            "unchanged personas.json must hit cache across repeated calls and conversations"
        );

        // In-process assignment invalidates cache even within the same filesystem timestamp tick.
        super::assign(
            &context,
            &json!({"conversation": "group:2", "persona": p2}),
            open(),
        )
        .unwrap();
        assert_eq!(super::wake_names(&context, "group:2"), vec!["会计".to_string()]);
        assert_eq!(super::wake_names(&context, "group:2"), vec!["会计".to_string()]);
        assert_eq!(super::wake_names_parse_count(&context), 2);

        // In-process immediate names edit invalidates cache too.
        super::update(
            &context,
            &json!({"id": p2, "names": ["会计师", "算盘"]}),
            open(),
        )
        .unwrap();
        assert_eq!(
            super::wake_names(&context, "group:2"),
            vec!["会计师".to_string(), "算盘".to_string()]
        );
        assert_eq!(
            super::wake_names(&context, "group:2"),
            vec!["会计师".to_string(), "算盘".to_string()]
        );
        assert_eq!(super::wake_names_parse_count(&context), 3);

        // External write with updated mtime invalidates cache.
        let mut raw = super::load(&context).unwrap();
        raw["personas"][p1.as_str()]["versions"][0]["names"] = json!(["小鲸"]);
        let path = root.join("data/personas.json");
        let prev_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(prev_mtime + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(super::wake_names(&context, "group:1"), vec!["小鲸".to_string()]);
        assert_eq!(super::wake_names(&context, "group:1"), vec!["小鲸".to_string()]);
        assert_eq!(super::wake_names_parse_count(&context), 4);

        // Switching mode to closed-agent suppresses wake names even with unchanged personas.json.
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        assert!(super::wake_names(&context, "group:1").is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn assign_clears_drop_names_only_for_switched_conversations() {
        let (root, context) = fixture("assign-clears-drop-names");
        let p1 = new_id(
            super::create(
                &context,
                &json!({"name": "甲", "core": "甲核心。", "names": ["共享名", "甲"]}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": p1, "version": 1}), open()).unwrap();
        let p2 = new_id(
            super::create(
                &context,
                &json!({"name": "乙", "core": "乙核心。", "names": ["共享名", "乙"]}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": p2, "version": 1}), open()).unwrap();

        super::assign(&context, &json!({"default": p1}), open()).unwrap();
        super::assign(
            &context,
            &json!({"conversation": "group:2", "persona": p1}),
            open(),
        )
        .unwrap();

        std::fs::write(
            root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "t1",
                        "wakeConfig": {
                            "mode": "diving",
                            "infinite": true,
                            "triggers": {"atMention": true, "keywords": ["海"], "dropNames": ["共享名"]}
                        }
                    },
                    "group:2": {
                        "agentToken": "t2",
                        "wakeConfig": {
                            "mode": "diving",
                            "infinite": true,
                            "triggers": {"atMention": true, "keywords": ["潮"], "dropNames": ["共享名"]}
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Switching default p1 -> p2 switches group:1 (no override) while group:2 keeps override p1.
        super::assign(&context, &json!({"default": p2}), open()).unwrap();
        let view1 = crate::wake_words::view(&context, "group:1").unwrap();
        assert_eq!(
            view1["dropNames"],
            json!([]),
            "switching effective persona must clear triggers.dropNames"
        );
        assert_eq!(view1["keywords"], json!(["海"]));
        assert_eq!(view1["effective"], json!(["共享名", "乙", "海"]));

        let view2 = crate::wake_words::view(&context, "group:2").unwrap();
        assert_eq!(
            view2["dropNames"],
            json!(["共享名"]),
            "conversations whose effective persona stayed p1 must keep dropNames"
        );

        // Re-applying the same assignment does not clear newly dropped names.
        crate::conversation_state::ConversationState::for_runtime(&context)
            .update("group:1", |conv| {
                conv.wake_config_mut()
                    .mutate_triggers(|tr| tr.set_drop_names_raw(json!(["乙"])));
                Ok(())
            })
            .unwrap();
        super::assign(&context, &json!({"default": p2}), open()).unwrap();
        assert_eq!(
            crate::wake_words::view(&context, "group:1").unwrap()["dropNames"],
            json!(["乙"]),
            "unchanged effective persona must preserve dropNames"
        );

        // Removing group:2's override switches it from p1 -> p2 and clears its dropNames.
        super::assign(
            &context,
            &json!({"conversation": "group:2", "persona": null}),
            open(),
        )
        .unwrap();
        let view2_after = crate::wake_words::view(&context, "group:2").unwrap();
        assert_eq!(view2_after["dropNames"], json!([]));
        assert_eq!(view2_after["keywords"], json!(["潮"]));
        assert_eq!(view2_after["effective"], json!(["共享名", "乙", "潮"]));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_item_reports_estimated_tokens_per_version() {
        let (root, context) = fixture("tokens");
        let id = new_id(super::create(&context, &json!({"name": "甲", "core": "小鲸鱼abcd", "compact": "鲸"}), open()).unwrap());
        let item = super::item(&context, &id).unwrap();
        let first = &item["persona"]["versions"][0];
        assert_eq!((first["coreTokens"].clone(), first["compactTokens"].clone()), (json!(4), json!(1)));
        assert_eq!(item["budgets"], json!({"coreTokens": 1500, "compactTokens": 300}));
        assert!(super::load(&context).unwrap()["personas"][id.as_str()]["versions"][0].get("coreTokens").is_none(), "counts are not stored");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_published_default_persona_is_within_budgets_and_approvable() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/persona/xiaojingyu-v1.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("the owner-approved default persona is published at her/tests/fixtures/persona/xiaojingyu-v1.json: {error}"));
        assert!(!text.starts_with('\u{FEFF}') && !text.contains('\r'), "UTF-8 without BOM, LF line endings");
        let body: Value = serde_json::from_str(&text).expect("the published persona is JSON");
        let keys: Vec<&String> = body.as_object().expect("the create body is an object").keys().collect();
        assert!(keys.iter().all(|k| super::CONTENT.contains(&k.as_str())), "only create-body fields: {keys:?}");
        let names = body["names"].as_array().map(Vec::len).unwrap_or(0);
        assert!((1..=10).contains(&names), "it declares 1 to 10 wake names, not {names}");
        let (root, context) = fixture("published");
        let id = new_id(super::create(&context, &body, open()).unwrap());
        assert_eq!(super::approve(&context, &json!({"id": id, "version": 1}), open()).unwrap()["activeVersion"], 1, "within the core and compact budgets");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn compact_edits_require_owner_approval_and_active_compact_tracks_approved_nonblank() {
        let (root, context) = fixture("compact-approval");
        let cfg = json!({});
        assert_eq!(super::active_compact(&context, &cfg, "group:1"), None);

        let id = new_id(
            super::create(
                &context,
                &json!({"name": "甲", "core": "核心。", "compact": "   ", "names": ["甲", "小甲"]}),
                open(),
            )
            .unwrap(),
        );
        // Unapproved v1 is not in effect even when assigned fails or before approval.
        assert_eq!(super::active_compact(&context, &cfg, "group:1"), None);
        super::approve(&context, &json!({"id": id, "version": 1}), open()).unwrap();
        super::assign(&context, &json!({"default": id}), open()).unwrap();
        assert_eq!(
            super::active_compact(&context, &cfg, "group:1"),
            None,
            "blank compact stays None"
        );
        assert_eq!(
            super::active_forms_of_address(&context, "group:1"),
            vec!["甲".to_string(), "小甲".to_string()]
        );

        // Changing compact creates an unapproved v2; activeVersion remains 1 and active_compact stays None.
        let v2 = super::update(&context, &json!({"id": id, "compact": "精简一。"}), open()).unwrap();
        assert_eq!((v2["version"].clone(), v2["activeVersion"].clone()), (json!(2), json!(1)));
        assert_eq!(super::active_compact(&context, &cfg, "group:1"), None);

        // Notes-only change still leaves core/compact matched against active v1 (so v3 is immediate with compact="   ").
        // Now approve v2 so compact="精简一。" becomes active.
        super::approve(&context, &json!({"id": id, "version": 2}), open()).unwrap();
        assert_eq!(
            super::active_compact(&context, &cfg, "group:1"),
            Some("精简一。".to_string())
        );

        // Editing compact again creates unapproved v3; active_compact still returns v2 until v3 is approved.
        let v3 = super::update(&context, &json!({"id": id, "compact": "精简二。"}), open()).unwrap();
        assert_eq!((v3["version"].clone(), v3["activeVersion"].clone()), (json!(3), json!(2)));
        assert_eq!(
            super::active_compact(&context, &cfg, "group:1"),
            Some("精简一。".to_string())
        );

        // Over-budget compact (> 300 tokens) is refused 409 on approve.
        let v4 = super::update(
            &context,
            &json!({"id": id, "compact": "短".repeat(super::COMPACT_TOKENS_MAX + 1)}),
            open(),
        )
        .unwrap();
        assert_eq!(
            super::approve(&context, &json!({"id": id, "version": v4["version"]}), open())
                .unwrap_err()
                .0,
            409
        );
        assert_eq!(
            super::active_compact(&context, &cfg, "group:1"),
            Some("精简一。".to_string())
        );

        super::approve(&context, &json!({"id": id, "version": 3}), open()).unwrap();
        assert_eq!(
            super::active_compact(&context, &cfg, "group:1"),
            Some("精简二。".to_string())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lookup_distinguishes_unassigned_from_unavailable_assigned_persona() {
        let (root, context) = fixture("lookup-states");
        assert_eq!(super::lookup(&context, "group:1"), super::PersonaLookup::Unassigned);

        // Assigned persona with unapproved activeVersion -> Unavailable.
        std::fs::write(
            root.join("data/personas.json"),
            r#"{"format":1,"nextId":2,"default":"p1","overrides":{},"importedRolesAt":null,"personas":{"p1":{"id":"p1","activeVersion":1,"versions":[{"version":1,"approved":false,"name":"甲","core":"核心。","compact":"精简。"}]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            super::lookup(&context, "group:1"),
            super::PersonaLookup::Unavailable { id: Some(ref id), .. } if id == "p1"
        ));

        // Damaged format without assignment -> Unassigned; with assignment -> Unavailable.
        std::fs::write(
            root.join("data/personas.json"),
            r#"{"format":99,"personas":{"p1":{"id":"p1"}}}"#,
        )
        .unwrap();
        assert_eq!(super::lookup(&context, "group:1"), super::PersonaLookup::Unassigned);

        std::fs::write(
            root.join("data/personas.json"),
            r#"{"format":99,"default":"p1","personas":{"p1":{"id":"p1"}}}"#,
        )
        .unwrap();
        assert!(matches!(
            super::lookup(&context, "group:1"),
            super::PersonaLookup::Unavailable { id: Some(ref id), .. } if id == "p1"
        ));

        // Unparseable JSON -> Unavailable.
        std::fs::write(root.join("data/personas.json"), "{bad json").unwrap();
        assert!(matches!(
            super::lookup(&context, "group:1"),
            super::PersonaLookup::Unavailable { id: None, .. }
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn active_neediness_reads_assigned_trait_and_falls_back_safely() {
        let (root, context) = fixture("neediness");
        assert_eq!(
            super::active_neediness(&context, &json!({}), "group:1"),
            super::DEFAULT_NEEDINESS,
            "unassigned persona falls back to DEFAULT_NEEDINESS"
        );

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/persona/xiaojingyu-v1.json");
        let body: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(body["traits"]["neediness"], json!(2));
        let default_id = new_id(super::create(&context, &body, open()).unwrap());
        super::approve(&context, &json!({"id": default_id, "version": 1}), open()).unwrap();
        super::assign(&context, &json!({"default": default_id}), open()).unwrap();
        assert_eq!(
            super::active_neediness(&context, &json!({}), "group:1"),
            2,
            "published default persona xiaojingyu-v1 sets neediness = 2"
        );

        let zero_id = new_id(
            super::create(
                &context,
                &json!({"name": "静", "core": "安静的人设。", "traits": {"neediness": 0}}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": zero_id, "version": 1}), open()).unwrap();
        super::assign(&context, &json!({"conversation": "group:2", "persona": zero_id}), open()).unwrap();
        assert_eq!(super::active_neediness(&context, &json!({}), "group:2"), 0);

        let three_id = new_id(
            super::create(
                &context,
                &json!({"name": "粘", "core": "粘人的人设。", "traits": {"neediness": 3}}),
                open(),
            )
            .unwrap(),
        );
        super::approve(&context, &json!({"id": three_id, "version": 1}), open()).unwrap();
        super::assign(&context, &json!({"conversation": "private:7", "persona": three_id}), open()).unwrap();
        assert_eq!(super::active_neediness(&context, &json!({}), "private:7"), 3);

        // Non-companion mode always falls back to DEFAULT_NEEDINESS
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let closed_ctx = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        assert_eq!(
            super::active_neediness(&closed_ctx, &json!({}), "private:7"),
            super::DEFAULT_NEEDINESS
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
