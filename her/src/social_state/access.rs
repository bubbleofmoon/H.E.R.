//! Freeze all policy targets in one record, then apply the verified local boundaries.
use super::*;
use crate::turn_ledger::access::{self as ledger, Boundary, Hold, TurnId};
use serde::{Deserialize, Serialize};

const INVALID: &str = "invalid access repair evidence";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Memory {
    incarnation: Option<String>,
    row: Option<(i64, String)>,
}

#[derive(Default)]
struct MemoryView {
    incarnation: Option<String>,
    rows: BTreeMap<String, (i64, String)>,
}

impl MemoryView {
    fn read(context: &RuntimeContext) -> Result<Self, String> {
        if !crate::memory::db_exists_for_runtime(context)? {
            return Ok(Self::default());
        }
        let db = crate::memory::open_read_only_for_runtime(context)?;
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|_| INVALID)?;
        if version < 7 {
            if db.table_exists(Some("main"), "affinity_scope_generations").map_err(|_| INVALID)? {
                return Err(INVALID.into());
            }
            drop(db);
            let path = crate::memory::db_path_for_runtime(context)?;
            let digest = crate::memory::db_file_fingerprint_at(&path)?;
            return Ok(Self {
                incarnation: Some(format!("legacy-{digest:x?}")),
                rows: BTreeMap::new(),
            });
        }
        let incarnation = crate::memory::read_db_incarnation_readonly(&db)?.ok_or(INVALID)?;
        let mut q = db
            .prepare("SELECT canonical_scope,generation,state FROM affinity_scope_generations")
            .map_err(|_| INVALID)?;
        let rows = q
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
            .map_err(|_| INVALID)?
            .collect::<Result<_, _>>()
            .map_err(|_| INVALID)?;
        Ok(Self {
            incarnation: Some(incarnation),
            rows,
        })
    }

    fn baseline(&self, key: &str) -> Memory {
        Memory {
            incarnation: self.incarnation.clone(),
            row: self.rows.get(key).cloned(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    original_epoch: Option<String>,
    turns: Vec<TurnId>,
    holds: Vec<Hold>,
    affinity: Memory,
    #[serde(default)]
    memory_nonce: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frozen {
    operation: String,
    ledger_id: String,
    keys: BTreeMap<String, Target>,
    policy_holds: Option<Vec<Hold>>,
    selection_complete: bool,
}

fn canonical(key: &str) -> bool {
    canonical_key(key).as_deref() == Some(key)
}

fn epoch(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

type Epochs = BTreeMap<String, Option<String>>;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Presence {
    Missing,
    Present,
    Unknown,
}

/// Before publication we hold the interaction and social gates. Inspect
/// confined names once, without opening SQLite or waiting for any lock.
fn presence(context: &RuntimeContext, name: &str) -> Presence {
    match context.resolve_path_checked(RuntimeArea::Data, name, PathIntent::ReadFile) {
        Ok(_) => Presence::Present,
        Err(crate::runtime::PathResolutionError::LeafMetadata(error))
            if error.kind() == std::io::ErrorKind::NotFound => Presence::Missing,
        Err(_) => Presence::Unknown,
    }
}

fn sqlite_presence(context: &RuntimeContext) -> Presence {
    let sqlite = presence(context, crate::harness::store::DB);
    if sqlite == Presence::Missing
        && ["conversations.db-wal", "conversations.db-shm", "conversations.db-journal"]
            .iter().any(|name| presence(context, name) != Presence::Missing)
    {
        Presence::Unknown
    } else {
        sqlite
    }
}

/// Take while interaction is held, before social. No database handle
/// survives the check and no writer has to reacquire the interaction gate.
pub(crate) struct LedgerObservation {
    sqlite: Presence,
    unfinished: bool,
    holds: Option<Vec<Hold>>,
    turn_order: Option<i64>,
}

impl LedgerObservation {
    pub(super) fn capture(context: &RuntimeContext) -> Self {
        let sqlite = sqlite_presence(context);
        let unfinished = sqlite == Presence::Present
            && crate::harness::store::Store::unfinished_for_access(context);
        let (holds, turn_order) = if sqlite == Presence::Missing {
            (Some(Vec::new()), Some(0))
        } else if sqlite == Presence::Present && !unfinished {
            match ledger::read_only_prior(context) {
                Ok(Some((holds, order))) => (Some(holds), Some(order)),
                _ => (None, None),
            }
        } else {
            (None, None)
        };
        Self { sqlite, unfinished, holds, turn_order }
    }
}

fn losing_access(entry: &Value, mode: Mode, key: &str) -> bool {
    let before = &entry["before"];
    let after = &entry["after"];
    (mode == Mode::ClosedAgent && owner_of(before) != owner_of(after))
        || participation_lost(before, after, mode, key)
}

/// This first observation survives loss of the selection publication.
/// It can veto initialization or replacement, never grant early retirement.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorInventory {
    sqlite: Presence,
    legacy: Presence,
    epochs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holds: Option<Vec<Hold>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_order: Option<i64>,
}

impl PriorInventory {
    fn parse(entry: &Value) -> Result<Option<Self>, String> {
        let Some(raw) = entry.get("priorInventoryV1") else { return Ok(None) };
        let prior: Self = serde_json::from_value(raw.clone()).map_err(|_| INVALID)?;
        let mode = entry["mode"].as_str().and_then(Mode::parse).ok_or(INVALID)?;
        if !entry["id"].as_str().is_some_and(|id| ledger::valid_id(id, "revoke-"))
            || entry["why"].as_str().is_none_or(|why| why.trim().is_empty())
            || ["repairV1", "pendingLedgerV1", "requiresExistingLedger", "requiresLegacyLedger",
                "observedEpochsV1", "deferredEpochsV1"]
                .iter().any(|field| entry.get(*field).is_some())
            || prior.epochs.iter().any(|(key, value)| {
                !canonical(key) || !epoch(value) || !losing_access(entry, mode, key)
            })
            || prior.holds.as_ref().is_some_and(|items| {
                !valid_holds(items) || items.iter().any(|(key, _, _)| !losing_access(entry, mode, key))
            })
            || prior.turn_order.is_some_and(|n| n < 0)
        {
            return Err(INVALID.into());
        }
        Ok(Some(prior))
    }
}

pub(super) fn record_prior_inventory(
    context: &RuntimeContext,
    entry: &mut Value,
    mode: Mode,
    observation: LedgerObservation,
) -> Result<(), SocialError> {
    let sqlite = sqlite_presence(context);
    if observation.unfinished || sqlite != observation.sqlite {
        return Err(SocialError::Unavailable(
            "conversation storage initialization is unsettled, retry the access change".into(),
        ));
    }
    let legacy = presence(context, crate::turn_ledger::LEGACY_LEDGER_FILE);
    // No policy has been published yet. Refuse an unverifiable baseline
    // while the caller can still retry without a durable repair obligation.
    let unavailable = || SocialError::Unavailable("prior social inventory unavailable".into());
    let mut epochs = ConversationState::for_runtime(&context.without_read_retries())
        .read_document()
        .map_err(|_| unavailable())?
        .session_generations()
        .map_err(|_| unavailable())?;
    epochs.retain(|key, _| canonical(key) && losing_access(entry, mode, key));
    let holds = observation
        .holds
        .map(|mut items| {
            items.retain(|(key, _, _)| canonical(key) && losing_access(entry, mode, key));
            items
        })
        .filter(|items| valid_holds(items));
    entry["priorInventoryV1"] = serde_json::to_value(PriorInventory {
        sqlite,
        legacy,
        epochs,
        holds,
        turn_order: observation.turn_order,
    })
    .map_err(|_| SocialError::Unavailable(INVALID.into()))?;
    PriorInventory::parse(entry).map_err(|_| SocialError::Unavailable(INVALID.into()))?;
    Ok(())
}

fn checked_targets(entry: &Value) -> Result<BTreeSet<String>, String> {
    let saved = BTreeSet::from_iter(entry_targets(entry));
    if entry["targets"].as_array().is_none_or(|keys| keys.len() != saved.len())
        || saved.iter().any(|key| !canonical(key))
    {
        return Err(INVALID.into());
    }
    Ok(saved)
}

fn check_epochs(entry: &Value, epochs: &Epochs) -> Result<(), String> {
    let saved = checked_targets(entry)?;
    if epochs.keys().ne(saved.iter())
        || epochs.values().flatten().any(|value| !epoch(value))
    {
        return Err(INVALID.into());
    }
    Ok(())
}

/// Historical observations can reject a replacement. They never authorize
/// token invalidation on their own, even when the prior token still matches.
fn observed_epochs(entry: &Value) -> Result<Option<Epochs>, String> {
    if PriorInventory::parse(entry)?.is_some() {
        return Ok(None);
    }
    let sqlite = entry.get("requiresExistingLedger");
    let legacy = entry.get("requiresLegacyLedger");
    let observed = entry.get("observedEpochsV1");
    let fresh = entry.get("pendingLedgerV1").is_some();
    let deferred = entry.get("deferredEpochsV1");
    if [sqlite, legacy].into_iter().flatten().any(|v| v.as_bool() != Some(true))
        || (sqlite.is_some() && fresh)
        || deferred.is_some_and(|flag| {
            flag.as_bool() != Some(true) || fresh || (sqlite.is_none() && legacy.is_none())
                || !entry["targets"].is_array() || !entry["id"].is_string()
                || !entry["mode"].is_string() || !entry["why"].is_string()
        })
        || ((sqlite.is_some() || legacy.is_some()) && entry.get("repairV1").is_some())
    {
        return Err(INVALID.into());
    }
    if fresh || (sqlite.is_none() && legacy.is_none()) {
        return if observed.is_none() { Ok(None) } else { Err(INVALID.into()) };
    }
    let epochs = match observed {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| INVALID)?,
        None if deferred.is_some() => {
            checked_targets(entry)?;
            return Ok(None);
        }
        // A prior SQLite-only marker supplies no evidence for a live token.
        None if legacy.is_none() => entry_targets(entry).into_iter().map(|k| (k, None)).collect(),
        None => return Err(INVALID.into()),
    };
    check_epochs(entry, &epochs)?;
    Ok(Some(epochs))
}

/// A just-published policy can prove the issued credentials even when it
/// cannot yet identify ledger work. No ledger identity or empty work list
/// can be inferred from this record.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PendingLedger {
    original_epochs: Epochs,
}

impl PendingLedger {
    fn parse(entry: &Value) -> Result<Option<Self>, String> {
        let Some(value) = entry.get("pendingLedgerV1") else {
            return Ok(None);
        };
        let marker: Self = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
        let mode = entry["mode"].as_str().and_then(Mode::parse).ok_or(INVALID)?;
        check_epochs(entry, &marker.original_epochs)?;
        if entry.get("repairV1").is_some()
            || !entry["id"].as_str().is_some_and(|id| ledger::valid_id(id, "revoke-"))
            || entry["why"].as_str().is_none_or(|reason| reason.trim().is_empty())
            || marker.original_epochs.keys().any(|key| !losing_access(entry, mode, key))
        {
            return Err(INVALID.into());
        }
        Ok(Some(marker))
    }

    /// Only a durable local marker can authorize this step. Keep the
    /// interaction lock, take social then transport authority without waits.
    fn invalidate(&self, context: &RuntimeContext, entry_id: &str) -> Result<(), String> {
        let unavailable = "session invalidation unavailable";
        let gate = crate::conversation_state::try_acquire(context).map_err(|_| unavailable)?;
        let mut doc = ConversationState::for_runtime(&context.without_read_retries())
            .read_document()
            .map_err(|_| unavailable)?;
        let mut changed = false;
        for (key, original) in &self.original_epochs {
            let (Some(epoch), Some(mut conv)) = (original, doc.conversation(key)) else {
                continue;
            };
            if invalidate_epoch(&mut conv, epoch) {
                if let Some(new_epoch) = conv.generation() {
                    conv.set_field(
                        "revocationFence",
                        json!({ "id": entry_id, "epoch": new_epoch }),
                    );
                }
                doc.set_conversation(key, conv);
                changed = true;
            }
        }
        if changed {
            let bytes = crate::conversation_state::console_document_bytes(&doc.into_value())
                .map_err(|_| unavailable)?;
            context.write_social_once(&gate, &bytes).map_err(|_| unavailable)?;
        }
        Ok(())
    }

    fn unavailable(&self, context: &RuntimeContext, entry_id: &str) -> String {
        let keys = self.original_epochs.keys().cloned().collect::<Vec<_>>().join(", ");
        let detail = self
            .invalidate(context, entry_id)
            .err()
            .unwrap_or_else(|| "access ledger unavailable".into());
        if keys.is_empty() { detail } else { format!("{keys}: {detail}") }
    }
}

fn invalidate_epoch(conv: &mut Conversation, epoch: &str) -> bool {
    if !conv.matches_generation(epoch) {
        return false;
    }
    conv.rotate_token();
    conv.wake_lifecycle_mut().set_bootstrap_sent(false);
    conv.remove_field("engineHandover");
    true
}

pub(crate) enum PendingCheckError {
    Transient(String),
    Fatal(String),
}

impl PendingCheckError {
    pub(crate) fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::Transient(message) | Self::Fatal(message) => message,
        }
    }
}

fn read_record_no_wait(context: &RuntimeContext) -> Result<Value, PendingCheckError> {
    let text = match context.read_optional_text_no_wait(RuntimeArea::Data, PENDING_REVOCATIONS) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(json!({ "pending": [] })),
        Err(crate::runtime::OptionalTextNoWaitError::Retry(error)) => {
            return Err(PendingCheckError::Transient(format!(
                "data/{PENDING_REVOCATIONS} is unreadable: {error}"
            )));
        }
        Err(crate::runtime::OptionalTextNoWaitError::Fatal(error)) => {
            return Err(PendingCheckError::Fatal(format!(
                "data/{PENDING_REVOCATIONS} is unreadable: {error}"
            )));
        }
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|record| record.get("pending").is_some_and(Value::is_array))
        .ok_or_else(|| {
            PendingCheckError::Fatal(format!(
                "data/{PENDING_REVOCATIONS} is not a pending-revocation record; repair or remove it"
            ))
        })
}

fn restore_source_matches_epoch(
    entry: &Value,
    restored: &Imported,
    stops: &[(String, String)],
    key: &str,
    rotating_epoch: &str,
) -> bool {
    if restored.source.epochs.get(key).map(String::as_str) != Some(rotating_epoch) {
        return false;
    }
    let Some(source) = restored.source.inventory.as_ref() else {
        return false;
    };
    let Ok(observed) = observed_epochs(entry) else {
        return false;
    };
    if let Some(obs) = &observed {
        if obs.get(key).and_then(Option::as_deref) != Some(rotating_epoch)
            || obs
                .iter()
                .any(|(k, ep)| restored.source.epochs.get(k) != ep.as_ref())
        {
            return false;
        }
    }
    let deferred = entry.get("deferredEpochsV1").is_some();
    let delayed = awaiting_target(entry, key);
    if deferred || delayed {
        let has_stop = stops.iter().any(|(k, _)| k == key);
        let live_matches = restored.source.live.get(key).is_some_and(|proof| {
            proof.epoch == rotating_epoch
                && stops.iter().any(|(k, session)| k == key && session == &proof.session)
        });
        if has_stop && !live_matches {
            return false;
        }
    }
    !((delayed || deferred || observed.is_some())
        && source.turns.iter().any(|(k, _, ep)| k == key && ep != rotating_epoch))
}

fn entry_mode_no_wait(
    context: &RuntimeContext,
    entry: &Value,
) -> Result<Option<Mode>, PendingCheckError> {
    match entry.get("mode") {
        Some(raw) => Ok(raw.as_str().and_then(Mode::parse)),
        None => {
            let text =
                match context.read_optional_text_no_wait(RuntimeArea::Data, "mode.json") {
                    Ok(text) => text,
                    Err(crate::runtime::OptionalTextNoWaitError::Retry(error)) => {
                        return Err(PendingCheckError::Transient(format!(
                            "data/mode.json is unreadable: {error}"
                        )));
                    }
                    Err(crate::runtime::OptionalTextNoWaitError::Fatal(error)) => {
                        return Err(PendingCheckError::Fatal(format!(
                            "data/mode.json is unreadable: {error}"
                        )));
                    }
                };
            validate_mode_text(text.as_deref())
                .map(|stamp| Some(stamp.mode))
                .map_err(|error| PendingCheckError::Fatal(error.to_string()))
        }
    }
}

pub(crate) enum PendingEpochMatch {
    None,
    Revoked { pending_ledger_id: Option<String> },
}

pub(crate) fn pending_revokes_epoch(
    context: &RuntimeContext,
    key: &str,
    rotating_epoch: &str,
) -> Result<PendingEpochMatch, PendingCheckError> {
    let Some(key) = canonical_key(key) else {
        return Ok(PendingEpochMatch::None);
    };
    if !epoch(rotating_epoch) {
        return Ok(PendingEpochMatch::None);
    }
    let record = read_record_no_wait(context)?;
    let stops = stop_pairs(&record).map_err(PendingCheckError::Fatal)?;
    validate_binding(&record).map_err(PendingCheckError::Fatal)?;
    let pending = pending_entries(&record).map_err(PendingCheckError::Fatal)?;
    let restored = imported(&record).map_err(PendingCheckError::Fatal)?;
    for entry in &pending {
        if let Ok(Some(frozen)) = Frozen::parse(entry) {
            let matched = match restored.as_ref().and_then(|r| r.duties.get(&frozen.operation)) {
                Some(duty) => {
                    duty.keys
                        .get(&key)
                        .and_then(|t| t.original_epoch.as_deref())
                        == Some(rotating_epoch)
                }
                None => match frozen.keys.get(&key) {
                    Some(target) => target.original_epoch.as_deref() == Some(rotating_epoch),
                    None => match restored.as_ref() {
                        Some(r) => {
                            let targeted = if entry_targets(entry).iter().any(|t| t == &key) {
                                true
                            } else if !frozen.selection_complete {
                                entry_mode_no_wait(context, entry)?
                                    .is_some_and(|mode| losing_access(entry, mode, &key))
                            } else {
                                false
                            };
                            targeted
                                && restore_source_matches_epoch(
                                    entry,
                                    r,
                                    &stops,
                                    &key,
                                    rotating_epoch,
                                )
                        }
                        None => false,
                    },
                },
            };
            if matched {
                return Ok(PendingEpochMatch::Revoked {
                    pending_ledger_id: None,
                });
            }
            continue;
        }
        if let Ok(Some(marker)) = PendingLedger::parse(entry) {
            if marker.original_epochs.get(&key).and_then(Option::as_deref) == Some(rotating_epoch) {
                return Ok(PendingEpochMatch::Revoked {
                    pending_ledger_id: restored
                        .is_none()
                        .then(|| entry["id"].as_str().map(str::to_owned))
                        .flatten(),
                });
            }
            continue;
        }
        if let Ok(Some(prior)) = PriorInventory::parse(entry) {
            if prior.epochs.get(&key).map(String::as_str) == Some(rotating_epoch) {
                return Ok(PendingEpochMatch::Revoked {
                    pending_ledger_id: restored
                        .is_none()
                        .then(|| entry["id"].as_str().map(str::to_owned))
                        .flatten(),
                });
            }
            continue;
        }
        if let Some(r) = &restored {
            let targeted = if entry_targets(entry).iter().any(|t| t == &key) {
                true
            } else {
                entry_mode_no_wait(context, entry)?
                    .is_some_and(|mode| losing_access(entry, mode, &key))
            };
            if targeted && restore_source_matches_epoch(entry, r, &stops, &key, rotating_epoch) {
                return Ok(PendingEpochMatch::Revoked {
                    pending_ledger_id: None,
                });
            }
        }
    }
    Ok(PendingEpochMatch::None)
}

pub(super) fn prepare_outage(
    entry: &mut Value,
    inventory: &RevocationInventory,
    fresh: bool,
) -> Result<(), String> {
    if entry.get("repairV1").is_some() {
        return Ok(());
    }
    let prior = PriorInventory::parse(entry)?;
    let first = entry.get("pendingLedgerV1").is_none()
        && entry.get("requiresExistingLedger").is_none()
        && entry.get("requiresLegacyLedger").is_none();
    if let Some(mut hint) = prior {
        let mut selected = BTreeSet::from_iter(entry_targets(entry));
        selected.extend(hint.epochs.keys().cloned());
        entry["targets"] = json!(selected);
        if first && !inventory.requires_existing_ledger && !inventory.requires_legacy_ledger {
            return Ok(());
        }
        let immediate = first
            && fresh
            && inventory.sessions_unavailable
            && inventory.requires_existing_ledger;
        if !immediate {
            // Preserve prior holds and turn_order across subsequent ledger outages
            // so a legitimate cancel-rotation can still reconcile once readable.
            if inventory.requires_existing_ledger && hint.sqlite == Presence::Missing {
                hint.sqlite = Presence::Unknown;
            }
            if inventory.requires_legacy_ledger && hint.legacy == Presence::Missing {
                hint.legacy = Presence::Unknown;
            }
            entry["priorInventoryV1"] = serde_json::to_value(hint).map_err(|_| INVALID)?;
            PriorInventory::parse(entry)?;
            return Ok(());
        }
        // Only a fresh outage with unreadable sessions upgrades into pendingLedgerV1.
        let mut epochs: Epochs = BTreeMap::new();
        for key in entry_targets(entry) {
            let original = hint.epochs.get(&key).cloned();
            epochs.entry(key).or_insert(original);
        }
        entry.as_object_mut().ok_or(INVALID)?.remove("priorInventoryV1");
        if inventory.requires_legacy_ledger || hint.legacy != Presence::Missing {
            entry["requiresLegacyLedger"] = json!(true);
        }
        entry["pendingLedgerV1"] = json!(PendingLedger { original_epochs: epochs });
        PendingLedger::parse(entry)?;
        return Ok(());
    }
    if first && !inventory.requires_existing_ledger && !inventory.requires_legacy_ledger {
        return Ok(());
    }
    let immediate = entry.get("pendingLedgerV1").is_some();
    // An interrupted historical change has no pre-commit observation.
    // Keep the source requirement and selection while social is unreadable.
    // Capture the first complete social inventory once under admission exclusion.
    let deferred = entry.get("deferredEpochsV1").is_some()
        || (first && inventory.epochs.is_none());
    let waiting = deferred && entry.get("observedEpochsV1").is_none();
    let mut epochs: Epochs = match entry.get("pendingLedgerV1") {
        Some(raw) => serde_json::from_value::<PendingLedger>(raw.clone()).map_err(|_| INVALID)?.original_epochs,
        None => match entry.get("observedEpochsV1") {
            Some(raw) => serde_json::from_value(raw.clone()).map_err(|_| INVALID)?,
            None => BTreeMap::new(),
        },
    };
    // The first successful inventory can add ledger-only keys. Never
    // capture a token from a later inventory as the original credential.
    let issued = inventory.epochs.as_ref();
    for key in entry_targets(entry) {
        let original = issued.filter(|_| first || waiting).and_then(|map| map.get(&key)).cloned();
        epochs.entry(key).or_insert(original);
    }
    if inventory.requires_legacy_ledger {
        entry["requiresLegacyLedger"] = json!(true);
    }
    if immediate {
        entry["pendingLedgerV1"] = json!(PendingLedger { original_epochs: epochs });
        PendingLedger::parse(entry)?;
    } else {
        if inventory.requires_existing_ledger {
            entry["requiresExistingLedger"] = json!(true);
        }
        if deferred {
            entry["deferredEpochsV1"] = json!(true);
        }
        if !waiting || issued.is_some() {
            entry["observedEpochsV1"] = json!(epochs);
        }
        observed_epochs(entry)?;
    }
    Ok(())
}

fn valid_holds(holds: &[Hold]) -> bool {
    let mut unique = HashSet::new();
    holds.iter().all(|(key,event,_)| canonical(key) && !event.trim().is_empty() && unique.insert((key,event)))
}

fn valid_turns(turns: &[TurnId]) -> bool {
    let mut unique = HashSet::new();
    turns.iter().all(|(key,id,_)| canonical(key) && !id.trim().is_empty() && unique.insert(id))
}

impl Frozen {
    fn parse(entry: &Value) -> Result<Option<Self>, String> {
        let Some(value) = entry.get("repairV1") else {
            return Ok(None);
        };
        let frozen: Self = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
        let saved = entry_targets(entry);
        if !ledger::valid_id(&frozen.operation, "access-")
            || !ledger::valid_id(&frozen.ledger_id, "ledger-")
            || frozen.policy_holds.as_ref().is_some_and(|holds| !valid_holds(holds))
            || frozen.keys.iter().any(|(key,target)| {
                !saved.contains(key) || !canonical(key)
                    || target.original_epoch.as_ref().is_some_and(|v| !epoch(v))
                    || target.affinity.row.as_ref().is_some_and(|(n,state)| *n <= 0 || !matches!(state.as_str(), "active" | "revoking"))
                    || !valid_turns(&target.turns)
                    || target.turns.iter().any(|(k,_,_)| k != key)
                    || !valid_holds(&target.holds)
                    || target.holds.iter().any(|(k,_,_)| k != key)
            })
        {
            return Err(INVALID.into());
        }
        Ok(Some(frozen))
    }
}

pub(super) fn validate(pending: &[Value]) -> Result<(), String> {
    let mut operations = HashSet::new();
    for entry in pending {
        observed_epochs(entry)?;
        if (PendingLedger::parse(entry)?.is_some() || entry.get("priorInventoryV1").is_some()) && pending.len() != 1 {
            return Err(INVALID.into());
        }
        if let Some(frozen) = Frozen::parse(entry)? {
            if !operations.insert(frozen.operation) {
                return Err(INVALID.into());
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct LedgerRequirements {
    pub(crate) existing: bool,
    pub(crate) legacy: bool,
    pub(crate) binding: Option<String>,
}

/// Cold writers and restores retaining this document must check the
/// same live sources. Read once without locking or retrying under a gate.
pub(crate) fn ledger_requirements(context: &RuntimeContext) -> Result<LedgerRequirements, String> {
    let record = read_record(&context.without_read_retries())?;
    let pending = pending_entries(&record)?;
    stop_pairs(&record)?;
    validate_binding(&record)?;
    // A previous full restore bound the archived operations to the
    // destination ledger. Their source IDs do not identify this store.
    let destination = record.pointer("/restoreAccessV1/destinationLedger").and_then(Value::as_str);
    let mut required = LedgerRequirements {
        binding: destination.map(str::to_owned),
        ..Default::default()
    };
    for entry in pending {
        let prior = PriorInventory::parse(&entry)?;
        required.existing |= entry.get("requiresExistingLedger").is_some()
            || entry.get("pendingLedgerV1").is_some()
            || prior.as_ref().is_some_and(|hint| hint.sqlite != Presence::Missing);
        required.legacy |= entry.get("requiresLegacyLedger").is_some()
            || prior.is_some_and(|hint| hint.legacy != Presence::Missing);
        if destination.is_none() {
            if let Some(id) = entry.pointer("/repairV1/ledgerId").and_then(Value::as_str) {
                if required.binding.as_deref().is_some_and(|other| other != id) {
                    return Err(INVALID.into());
                }
                required.binding = Some(id.to_owned());
            }
        }
    }
    Ok(required)
}

/// An existing pre-ledger store can migrate. A bound ledger must have
/// completed migration already.
pub(crate) fn legacy_evidence_required(context: &RuntimeContext, version: i64) -> Result<bool, String> {
    let required = ledger_requirements(context)?;
    if required.binding.is_some()
        || (required.existing && !(1..crate::harness::store::LEDGER_VERSION).contains(&version))
    {
        return Err("existing access ledger required".into());
    }
    Ok(required.legacy)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Imported {
    binding: String,
    destination_ledger: String,
    source: Source,
    duties: BTreeMap<String, Frozen>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchivedSession {
    epoch: String,
    session: String,
}

#[derive(Serialize, Deserialize)]
struct Source {
    inventory: Option<ledger::Inventory>,
    epochs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    live: BTreeMap<String, ArchivedSession>,
}

fn awaiting_target(entry: &Value, key: &str) -> bool {
    entry["repairV1"]["selectionComplete"] == false
        && entry["repairV1"]["keys"].as_object().is_some_and(|keys| !keys.contains_key(key))
}

fn deferred_target(pending: &[Value], key: &str, epoch: &str) -> bool {
    pending.iter().any(|entry| {
        (entry["deferredEpochsV1"] == true || awaiting_target(entry, key))
            && entry["targets"].as_array().is_some_and(|keys| keys.iter().any(|item| item == key))
            && entry.get("observedEpochsV1").is_none_or(|epochs| epochs[key].as_str() == Some(epoch))
    })
}

impl Source {
    fn capture(
        context: &RuntimeContext,
        has_conversations: bool,
        pending: &[Value],
        stops: &[(String, String)],
    ) -> Result<Self, String> {
        let epochs = ConversationState::for_runtime(&context.without_read_retries())
            .read_optional_document()
            .map_err(|_| INVALID)?
            .session_generations()?;
        let wanted = stops.iter().filter_map(|(key, _)| {
            let epoch = epochs.get(key)?;
            deferred_target(pending, key, epoch).then(|| (key.clone(), epoch.clone()))
        }).collect::<BTreeMap<_, _>>();
        let archived = if has_conversations { ledger::archived(context, &wanted)? } else { None };
        let mut live = BTreeMap::new();
        let inventory = if let Some(archive) = archived {
            for (key, session) in archive.live {
                if stops.iter().any(|(k, id)| k == &key && id == &session) {
                    let epoch = wanted.get(&key).ok_or(INVALID)?.clone();
                    live.insert(key, ArchivedSession { epoch, session });
                }
            }
            Some(archive.inventory)
        } else {
            None
        };
        Ok(Self { inventory, epochs, live })
    }

    fn validate_sessions(&self, record: &Value) -> Result<(), String> {
        if self.live.is_empty() {
            return Ok(());
        }
        let pending = record["pending"].as_array().ok_or(INVALID)?;
        let stops = stop_pairs(record)?;
        let mut ids = HashSet::new();
        if self.inventory.is_none() || self.live.iter().any(|(key, proof)| {
            !canonical(key) || !epoch(&proof.epoch)
                || self.epochs.get(key) != Some(&proof.epoch)
                || proof.session.trim().is_empty() || !ids.insert(&proof.session)
                || !deferred_target(pending, key, &proof.epoch)
                || !stops.iter().any(|(k, id)| k == key && id == &proof.session)
        }) {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

fn imported(record: &Value) -> Result<Option<Imported>, String> {
    let Some(value) = record.get("restoreAccessV1") else {
        return Ok(None);
    };
    let restored: Imported = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
    restored.source.validate_sessions(record)?;
    if !ledger::valid_id(&restored.binding, "restore-")
        || !ledger::valid_id(&restored.destination_ledger, "ledger-")
        || restored.source.epochs.iter().any(|(key,v)| !canonical(key) || !epoch(v))
        || restored.source.inventory.as_ref().is_some_and(|i|
            !ledger::valid_id(&i.ledger,"ledger-") || !valid_turns(&i.turns) || !valid_holds(&i.holds))
        || restored.duties.iter().any(|(op, duty)| {
            op != &duty.operation
                || duty.ledger_id != restored.destination_ledger
                || !record["pending"].as_array().is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry["repairV1"]["operation"].as_str() == Some(op))
                })
        })
    {
        return Err(INVALID.into());
    }
    for entry in record["pending"].as_array().ok_or(INVALID)? {
        let Some(original) = Frozen::parse(entry)? else { continue };
        let Some(duty) = restored.duties.get(&original.operation) else { continue };
        if duty.keys.iter().any(|(key,target)| {
            original.keys.get(key).is_none_or(|source| {
                (target.original_epoch.is_some() && source.original_epoch != target.original_epoch)
                    || !target.turns.iter().all(|t| source.turns.contains(t))
                    || !target.holds.iter().all(|h| source.holds.contains(h))
            })
        }) || duty.policy_holds.as_ref().is_some_and(|holds| {
            original.policy_holds.as_ref().is_none_or(|source| !holds.iter().all(|h| source.contains(h)))
        }) {
            return Err(INVALID.into());
        }
    }
    Ok(Some(restored))
}

/// The verified archive files are installed and writers stopped. Capture
/// their provenance before the destination ledger is put back in place.
pub(crate) fn bind_archive(
    context: &RuntimeContext,
    snapshot: &mut crate::turn_ledger::LiveSnapshot,
    has_conversations: bool,
) -> Result<(), String> {
    let _gate = crate::closed_agent::lock(context)?;
    let mut record = read_record(&context.without_read_retries())?;
    let stops = stop_pairs(&record)?;
    validate_binding(&record)?;
    let pending = pending_entries(&record)?;
    if pending.is_empty() {
        return Ok(());
    }
    let source = match imported(&record)? {
        Some(previous) => previous.source,
        None => Source::capture(context, has_conversations, &pending, &stops)?,
    };
    let restore = Imported {
        source,
        binding: crate::turn_ledger::mint_id("restore-"),
        destination_ledger: ledger::destination(&mut snapshot.access)?,
        duties: BTreeMap::new(),
    };
    record["restoreAccessV1"] = serde_json::to_value(restore).map_err(|_| INVALID)?;
    record
        .as_object_mut()
        .ok_or(INVALID)?
        .remove("memoryRestoreV1");
    imported(&record)?.ok_or(INVALID)?;
    publish_record(context, &record)
}

pub(super) fn validate_binding(record:&Value) -> Result<(),String> {
    if record.get("restoreAccessV1").is_some() || record.get("memoryRestoreV1").is_some() {
        if record["pending"].as_array().is_none_or(Vec::is_empty) {
            return Err(INVALID.into());
        }
        imported(record)?;
        memory_binding(record)?;
    }
    Ok(())
}

pub(super) fn candidates(
    context: &RuntimeContext,
    record: &Value,
    stops: &[(String, String)],
) -> Result<RevocationInventory, String> {
    let Some(restore) = imported(record)? else {
        return Ok(candidate_keys(context, stops));
    };
    let mut result = RevocationInventory::default();
    result
        .owner_bound
        .extend(restore.source.epochs.keys().cloned());
    result
        .owner_bound
        .extend(stops.iter().map(|(k, _)| k.clone()));
    result.keys.extend(result.owner_bound.iter().cloned());
    result.live = restore.source.live.into_iter().map(|(key, proof)| (key, proof.session)).collect();
    result.epochs = Some(restore.source.epochs);
    if let Some(source) = restore.source.inventory {
        result
            .keys
            .extend(source.turns.into_iter().map(|(k, _, _)| k));
    } else {
        result.failures.push("archive inventory unavailable".into());
    }
    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryBinding {
    phase: String,
    nonce: String,
    parent: Option<String>,
    operations: BTreeSet<String>,
    baselines: BTreeMap<String, BTreeMap<String, Memory>>,
}

fn operations(record: &Value) -> Result<BTreeMap<String, Frozen>, String> {
    let mut result = BTreeMap::new();
    if let Some(restore) = imported(record)? {
        return Ok(restore.duties);
    }
    for entry in pending_entries(record)? {
        if let Some(frozen) = Frozen::parse(&entry)? {
            result.insert(frozen.operation.clone(), frozen);
        }
    }
    Ok(result)
}

fn memory_binding(record: &Value) -> Result<Option<MemoryBinding>, String> {
    let Some(value) = record.get("memoryRestoreV1") else {
        return Ok(None);
    };
    let binding: MemoryBinding = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
    let ops = operations(record)?;
    if binding.phase != "ready"
        || !ledger::valid_id(&binding.nonce, "memory-")
        || binding.parent.as_deref() != record["restoreAccessV1"]["binding"].as_str()
        || binding.operations != ops.keys().cloned().collect()
        || binding.baselines.iter().any(|(op, keys)| {
            ops.get(op)
                .is_none_or(|plan| keys.keys().any(|key| !plan.keys.contains_key(key)))
        })
    {
        return Err(INVALID.into());
    }
    Ok(Some(binding))
}

fn effective_memory<'a>(
    binding: Option<&'a MemoryBinding>,
    operation: &str,
    key: &str,
    target: &'a Target,
) -> Result<&'a Memory, String> {
    let Some(binding) = binding else {
        return Ok(&target.affinity);
    };
    if let Some(baseline) = binding
        .baselines
        .get(operation)
        .and_then(|map| map.get(key))
    {
        return Ok(baseline);
    }
    if target.memory_nonce.as_ref() != Some(&binding.nonce) {
        return Err(INVALID.into());
    }
    Ok(&target.affinity)
}

fn consistent(baseline: &Memory, now: &Memory) -> bool {
    baseline.incarnation == now.incarnation
        && (baseline == now
            || matches!(
                (&baseline.row,&now.row), (Some((before,_)),Some((after,_))) if after > before
            ))
}

/// A memory-only pre-restore ZIP excludes runtime JSON. Keep the original
/// document with this attempt, never copy a candidate's overwrite to rollback.
#[derive(Clone)]
pub(crate) struct MemoryHandoff {
    prior: Value,
    nonce: String,
}

pub(crate) fn prepare_memory(
    context: &RuntimeContext,
    preparing: bool,
) -> Result<Option<MemoryHandoff>, String> {
    let _gate = crate::closed_agent::lock(context)?;
    let prior = read_record(&context.without_read_retries())?;
    let ops = operations(&prior)?;
    if ops.is_empty() {
        return Ok(None);
    }
    let nonce = crate::turn_ledger::mint_id("memory-");
    if preparing {
        let mut record = prior.clone();
        record["memoryRestoreV1"] = json!({
            "phase":"preparing","nonce":nonce,"operations":ops.keys().collect::<Vec<_>>(),
            "parent":prior["restoreAccessV1"]["binding"]
        });
        if let Err(error) = publish_record(context, &record) {
            // Replacement has not started. Undo only our own exact marker if
            // publishing it succeeded but its durability check failed.
            let actual = read_record(&context.without_read_retries())?;
            if actual == record {
                publish_record(context, &prior)?;
            } else if actual != prior {
                return Err(INVALID.into());
            }
            return Err(error);
        }
    }
    Ok(Some(MemoryHandoff { prior, nonce }))
}

pub(crate) struct RollbackCheck {
    prior: Value,
    // Captured from the verified rollback member after installation but
    // before restore rotates its identity. Do not compare floors across DBs.
    verified: Option<MemoryView>,
}

pub(crate) fn check_rollback(
    context: &RuntimeContext,
    handoff: Option<&MemoryHandoff>,
) -> Result<Option<RollbackCheck>, String> {
    let _gate = crate::closed_agent::lock(context)?;
    let current = read_record(&context.without_read_retries())?;
    let prior = match handoff {
        Some(previous) => {
            if current["pending"] != previous.prior["pending"]
                || current["restoreAccessV1"] != previous.prior["restoreAccessV1"]
                || current["memoryRestoreV1"]["nonce"] != previous.nonce
            {
                return Err(INVALID.into());
            }
            previous.prior.clone()
        }
        None => current,
    };
    let ops = operations(&prior)?;
    if ops.is_empty() {
        return Ok(None);
    }
    let view = MemoryView::read(context)?;
    let verified = memory_binding(&prior).is_ok_and(|binding| {
        ops.iter().all(|(op, plan)| {
            plan.keys.iter().all(|(key, target)| {
                effective_memory(binding.as_ref(), op, key, target)
                    .is_ok_and(|baseline| consistent(baseline, &view.baseline(key)))
            })
        })
    });
    Ok(Some(RollbackCheck {
        prior,
        verified: verified.then_some(view),
    }))
}

pub(crate) fn finish_memory(
    context: &RuntimeContext,
    handoff: Option<&MemoryHandoff>,
    rollback: Option<RollbackCheck>,
) -> Result<(), String> {
    if handoff.is_none() && rollback.is_none() {
        return Ok(());
    }
    let _gate = crate::closed_agent::lock(context)?;
    let current = read_record(&context.without_read_retries())?;
    let (mut record, nonce, checked) = match rollback {
        Some(check) => {
            let Some(view) = check.verified else {
                if current != check.prior {
                    publish_record(context, &check.prior)?;
                }
                crate::safe_println!(
                    "[restore] prior access repair still has a memory identity conflict"
                );
                return Ok(());
            };
            (
                check.prior,
                crate::turn_ledger::mint_id("memory-"),
                Some(view),
            )
        }
        None => {
            let handoff = handoff.ok_or(INVALID)?;
            if handoff.prior["pending"] != current["pending"]
                || handoff.prior["restoreAccessV1"] != current["restoreAccessV1"]
                || (handoff.prior != current
                    && current["memoryRestoreV1"]["nonce"] != handoff.nonce)
            {
                return Err(INVALID.into());
            }
            (handoff.prior.clone(), handoff.nonce.clone(), None)
        }
    };
    let memory = MemoryView::read(context)?;
    let ops = operations(&record)?;
    let previous = if checked.is_some() {
        memory_binding(&record)?
    } else {
        None
    };
    let mut binding = MemoryBinding {
        phase: "ready".into(),
        nonce,
        parent: record["restoreAccessV1"]["binding"]
            .as_str()
            .map(str::to_owned),
        operations: ops.keys().cloned().collect(),
        baselines: BTreeMap::new(),
    };
    for (operation, plan) in ops {
        let mut keys = BTreeMap::new();
        for (key, target) in plan.keys {
            let mut baseline = memory.baseline(&key);
            if let Some(view) = &checked {
                if view.baseline(&key).row != baseline.row {
                    return Err(INVALID.into());
                }
                baseline.row = effective_memory(previous.as_ref(), &operation, &key, &target)?
                    .row
                    .clone();
            }
            keys.insert(key, baseline);
        }
        binding.baselines.insert(operation, keys);
    }
    record["memoryRestoreV1"] = serde_json::to_value(binding).map_err(|_| INVALID)?;
    publish_record(context, &record)
}

fn session_conflict(
    key: &str,
    candidates: &RevocationInventory,
    stops: &[(String, String)],
) -> bool {
    let mut earlier = stops.iter().filter(|(k, _)| k == key).peekable();
    earlier.peek().is_some()
        && !earlier.any(|(_, session)| candidates.live.get(key) == Some(session))
}

pub(super) fn apply(
    context: &RuntimeContext,
    record: &mut Value,
    candidates: &RevocationInventory,
    stops: &[(String, String)],
    fresh: bool,
) -> Result<Vec<String>, String> {
    let mut restored = imported(record)?;
    let binding = memory_binding(record)?;
    let pending = record["pending"].as_array_mut().ok_or(INVALID)?;
    let complete = candidates.failures.is_empty();
    let first = pending.first().ok_or(INVALID)?;
    let outage = PendingLedger::parse(first)?;
    let first_id = first["id"].as_str().map(str::to_owned);
    let (prior_outage, prior_holds, prior_turn_order) = if outage.is_none() {
        match PriorInventory::parse(first)? {
            Some(prior) => {
                checked_targets(first)?;
                let original_epochs = entry_targets(first)
                    .into_iter()
                    .map(|key| {
                        let value = prior.epochs.get(&key).cloned();
                        (key, value)
                    })
                    .collect();
                (Some(PendingLedger { original_epochs }), prior.holds, prior.turn_order)
            }
            None => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let published = outage.as_ref().filter(|_| restored.is_none());
    if let Some(marker) = published.filter(|_| !complete) {
        return Err(marker.unavailable(context, first_id.as_deref().unwrap_or_default()));
    }
    if candidates.requires_existing_ledger || candidates.requires_legacy_ledger {
        return Err("access ledger unavailable".into());
    }
    if prior_outage.is_some() && !complete {
        return Err("access epochs unavailable".into());
    }
    let fresh_marker = outage.as_ref().or(prior_outage.as_ref());
    let observations = pending.iter().map(observed_epochs).collect::<Result<Vec<_>, _>>()?;
    let conflict = "access repair conflicts with replacement work";
    for (entry, observed) in pending.iter().zip(&observations) {
        let deferred = entry.get("deferredEpochsV1").is_some();
        let Some(prior) = observed else {
            if deferred {
                return Err("access epochs unavailable".into());
            }
            continue;
        };
        let current = candidates.epochs.as_ref().ok_or("access epochs unavailable")?;
        if !complete || prior.iter().any(|(key, epoch)| current.get(key) != epoch.as_ref()) {
            return Err(conflict.into());
        }
        // A late observation cannot supersede an earlier session identity.
        if deferred && prior.iter().any(|(key, epoch)| {
            epoch.is_some() && session_conflict(key, candidates, stops)
        }) {
            return Err(conflict.into());
        }
    }
    let bound = restored.is_some() || pending.iter().any(|entry| entry.get("repairV1").is_some());
    // A vanished ledger can look empty to both readers. The guarded writer
    // still refuses creation. A published local credential fence survives it.
    let inv = ledger::inventory(context, bound).map_err(|_| match published {
        Some(marker) => marker.unavailable(context, first_id.as_deref().unwrap_or_default()),
        None => "access ledger unavailable".to_owned(),
    })?;
    let memory = MemoryView::read(context).map_err(|_| "affinity inventory unavailable")?;
    let doc = ConversationState::for_runtime(context)
        .read_document()
        .map_err(|_| "social inventory unavailable")?;
    if restored
        .as_ref()
        .is_some_and(|r| r.destination_ledger != inv.ledger)
    {
        return Err(INVALID.into());
    }
    let source = match &restored {
        Some(r) => r
            .source
            .inventory
            .as_ref()
            .ok_or("archived access inventory unavailable")?,
        None => &inv,
    };
    let mut plans = Vec::new();
    let mut reset_policies = Vec::new();
    let mut unique = BTreeMap::new();
    for (entry, observed) in pending.iter_mut().zip(observations) {
        let mode = entry["mode"]
            .as_str()
            .and_then(Mode::parse)
            .ok_or(INVALID)?;
        let policy_reset = unlisted_reset_policy(&entry["before"], &entry["after"], mode);
        let policy = policy_reset.is_some();
        let mut frozen = Frozen::parse(entry)?.unwrap_or_else(|| Frozen {
            operation: crate::turn_ledger::mint_id("access-"),
            ledger_id: source.ledger.clone(),
            keys: BTreeMap::new(),
            policy_holds: policy_reset.as_ref().map(|reset_policy| {
                source
                    .holds
                    .iter()
                    .filter(|(key, _, _)| !scope_admitted(reset_policy, mode, key))
                    .cloned()
                    .collect()
            }),
            selection_complete: false,
        });
        reset_policies.push(policy_reset);
        if (restored.is_none() && frozen.ledger_id != inv.ledger)
            || policy != frozen.policy_holds.is_some()
        {
            return Err(INVALID.into());
        }
        let mut plan = if let Some(r) = &restored {
            r.duties
                .get(&frozen.operation)
                .cloned()
                .unwrap_or_else(|| Frozen {
                    ledger_id: inv.ledger.clone(),
                    operation: frozen.operation.clone(),
                    keys: BTreeMap::new(),
                    policy_holds: frozen.policy_holds.as_ref().map(|items| {
                        items
                            .iter()
                            .filter(|h| inv.holds.contains(h))
                            .cloned()
                            .collect()
                    }),
                    selection_complete: false,
                })
        } else {
            frozen.clone()
        };
        for key in entry_targets(entry) {
            let current = match doc.session_generation(&key) {
                Ok(value) => value,
                // The selection is already durable. Leave this key out of
                // the frozen work until it can be read. Valid siblings can
                // still commit their own receipts in this pass.
                Err(_) if !complete && restored.is_none() && !frozen.keys.contains_key(&key) => continue,
                Err(_) => return Err("invalid session inventory".into()),
            };
            let delayed = awaiting_target(entry, &key);
            let original_epoch = if let Some(marker) = fresh_marker {
                let prior = marker.original_epochs.get(&key).ok_or(INVALID)?.clone();
                let observed_epoch = if restored.is_none() {
                    current.clone()
                } else {
                    candidates
                        .epochs
                        .as_ref()
                        .and_then(|epochs| epochs.get(&key))
                        .cloned()
                };
                if restored.is_some() && prior_outage.is_some() && prior != observed_epoch {
                    return Err(conflict.into());
                }
                let prior_rotated =
                    restored.is_none() && prior_outage.is_some() && prior != observed_epoch;
                if prior_rotated {
                    if observed_epoch.is_none() {
                        return Err(conflict.into());
                    }
                    let hold_conflict = match &prior_holds {
                        Some(recorded) => source.holds.iter().any(|h| h.0 == key && !recorded.contains(h)),
                        None => source.holds.iter().any(|h| h.0 == key),
                    };
                    let (Some(orig), Some(order)) = (prior.as_deref(), prior_turn_order) else {
                        return Err(conflict.into());
                    };
                    if candidates.live.contains_key(&key)
                        || hold_conflict
                        || ledger::has_replacement_turn(
                            context,
                            &inv.ledger,
                            &key,
                            orig,
                            order,
                        )?
                    {
                        return Err(conflict.into());
                    }
                } else if restored.is_none() && prior != observed_epoch {
                    let fence_matches = observed_epoch.as_deref().is_some_and(|now_ep| {
                        doc.conversation(&key).is_some_and(|conv| {
                            conv.field("revocationFence").is_some_and(|fence| {
                                fence["id"].as_str() == entry["id"].as_str()
                                    && fence["epoch"].as_str() == Some(now_ep)
                            })
                        })
                    });
                    if prior.is_none()
                        || observed_epoch.is_none()
                        || candidates.live.contains_key(&key)
                        || !fence_matches
                    {
                        return Err(conflict.into());
                    }
                }
                prior
            } else {
                match &restored {
                    Some(r) => r.source.epochs.get(&key).cloned(),
                    None => current,
                }
            };
            // Check a previously unreadable target against its original
            // source before intersecting it with destination authority.
            if (delayed && original_epoch.is_some() && session_conflict(&key, candidates, stops))
                || observed.as_ref().is_some_and(|epochs| epochs.get(&key) != Some(&original_epoch))
                || ((delayed || outage.is_some() || entry.get("observedEpochsV1").is_some()) && source.turns.iter().any(|(k, _, epoch)| {
                    k == &key && original_epoch.as_ref().is_some_and(|old| old != epoch)
                }))
            {
                return Err(conflict.into());
            }
            // A delayed key can become readable after the policy cutoff.
            // Keep its original holds so the ledger rejects any later input.
            let key_holds = frozen.policy_holds.as_deref()
                .filter(|_| reset_policies.last().and_then(Option::as_ref).is_some_and(|p| !scope_admitted(p, mode, &key)))
                .unwrap_or(source.holds.as_slice());
            let original = frozen.keys.entry(key.clone()).or_insert_with(|| Target {
                original_epoch,
                turns: source
                    .turns
                    .iter()
                    .filter(|t| t.0 == key)
                    .cloned()
                    .collect(),
                holds: key_holds
                    .iter()
                    .filter(|h| h.0 == key)
                    .cloned()
                    .collect(),
                affinity: memory.baseline(&key),
                memory_nonce: binding.as_ref().map(|b| b.nonce.clone()),
            });
            if restored.is_some()
                && original
                    .turns
                    .iter()
                    .any(|t| inv.turns.iter().any(|now| now.1 == t.1 && now != t))
            {
                return Err(INVALID.into());
            }
            let target = plan.keys.entry(key.clone()).or_insert_with(|| {
                let mut t = original.clone();
                if restored.is_some() {
                    let epoch = doc.conversation(&key).and_then(|conv| conv.generation());
                    t.original_epoch = t.original_epoch.filter(|old| Some(old) == epoch.as_ref());
                    t.turns.retain(|turn| inv.turns.contains(turn));
                    t.holds.retain(|h| inv.holds.contains(h));
                    t.affinity = memory.baseline(&key);
                    t.memory_nonce = binding.as_ref().map(|b| b.nonce.clone());
                }
                t
            });
            let mut effective = target.clone();
            effective.affinity =
                effective_memory(binding.as_ref(), &plan.operation, &key, target)?.clone();
            if !consistent(&effective.affinity, &memory.baseline(&key)) {
                return Err("affinity evidence changed".into());
            }
            let why = entry["why"].as_str().ok_or(INVALID)?.to_owned();
            let (other, _) = unique
                .entry(key)
                .or_insert_with(|| (effective.clone(), why));
            if *other != effective {
                return Err(INVALID.into());
            }
        }
        frozen.selection_complete |= complete;
        plan.selection_complete = frozen.selection_complete;
        // The verified binding replaces both kinds of outage evidence in
        // the same publication. Until then the original marker survives.
        let fields = entry.as_object_mut().ok_or(INVALID)?;
        fields.remove("priorInventoryV1");
        fields.remove("pendingLedgerV1");
        fields.remove("requiresExistingLedger");
        fields.remove("requiresLegacyLedger");
        fields.remove("observedEpochsV1");
        fields.remove("deferredEpochsV1");
        entry["repairV1"] = serde_json::to_value(&frozen).map_err(|_| INVALID)?;
        plans.push(plan);
    }
    if let Some(r) = &mut restored {
        // The verified frozen duties now replace the deferred observations
        // in this same publication. A failed write retains the source proof.
        r.source.live.clear();
        for plan in &plans {
            r.duties.insert(plan.operation.clone(), plan.clone());
        }
        record["restoreAccessV1"] = serde_json::to_value(r).map_err(|_| INVALID)?;
    }
    publish_record(context, record)?;
    let entry_ids: HashSet<String> = record["pending"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect();
    let mut boundaries = Vec::new();
    for ((entry, frozen), reset_policy) in record["pending"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .zip(&plans)
        .zip(&reset_policies)
    {
        // A policy reset also ends held inputs for every matching key.
        // Until selection is complete only verified key receipts may commit.
        if let Some(holds) = frozen.policy_holds.as_ref().filter(|_| frozen.selection_complete) {
            boundaries.push(Boundary {
                operation: &frozen.operation,
                scope: "*policy",
                entry,
                policy: reset_policy.as_ref(),
                holds,
                reset: restored.is_none(),
                safe: true,
            });
        }
        for (key, target) in &frozen.keys {
            boundaries.push(Boundary {
                operation: &frozen.operation,
                scope: key,
                entry,
                policy: None,
                holds: &target.holds,
                reset: restored.is_none() || target.original_epoch.is_some(),
                safe: restored.is_none()
                    || target.original_epoch.is_none()
                    || (crate::inbound::pending_for_clear(context, key).is_ok_and(|events| events.is_empty())
                        && target.original_epoch
                        == doc.conversation(key).and_then(|conv| conv.generation())
                        && inv
                            .turns
                            .iter()
                            .filter(|t| t.0 == *key)
                            .all(|t| target.turns.contains(t))),
            });
        }
    }
    let cutoffs = ledger::commit(context, &inv.ledger, &boundaries)
        .map_err(|_| "ledger boundaries unavailable")?;
    invalidate_targets(context, &unique, &entry_ids)?;
    let mut fence = Vec::new();
    for (key, (target, why)) in &unique {
        let seq = cutoffs.get(key).copied();
        if seq.is_none() && (restored.is_none() || target.original_epoch.is_some()) {
            return Err(INVALID.into());
        }
        for turn in &target.turns {
            ledger::settle(context, turn, seq, why).map_err(|_| "turn settlement incomplete")?;
        }
        if !fresh && (restored.is_none() || target.original_epoch.is_some()) {
            let now = memory.baseline(key);
            let baseline = &target.affinity;
            if baseline.incarnation != now.incarnation {
                return Err("affinity store changed".into());
            }
            match (&baseline.row, &now.row) {
                (None, None) => {}
                (Some((before, _)), Some((after, _))) if after > before => {}
                (Some(_), Some((_, state))) if now == *baseline => {
                    if state == "active" {
                        fence.push(key.clone());
                    }
                }
                _ => return Err("affinity evidence changed".into()),
            }
        }
    }
    if !fresh {
        let verified = MemoryView::read(context)?;
        for (key, (target, _)) in &unique {
            if !consistent(&target.affinity, &verified.baseline(key)) {
                return Err("affinity evidence changed".into());
            }
        }
        finish_affinity(context, &fence)?;
    }
    Ok(unique.into_keys().collect())
}

fn invalidate_targets(
    context: &RuntimeContext,
    unique: &BTreeMap<String, (Target, String)>,
    entry_ids: &HashSet<String>,
) -> Result<(), String> {
    let unavailable = "session invalidation unavailable";
    if unique.values().all(|(target, _)| target.original_epoch.is_none()) {
        return Ok(());
    }
    let gate = crate::conversation_state::try_acquire(context).map_err(|_| unavailable)?;
    let mut doc = ConversationState::for_runtime(&context.without_read_retries())
        .read_document()
        .map_err(|_| unavailable)?;
    let mut changed = false;
    for (key, (target, _)) in unique {
        let (Some(epoch), Some(mut conv)) = (&target.original_epoch, doc.conversation(key)) else {
            continue;
        };
        let mut conv_changed = invalidate_epoch(&mut conv, epoch);
        if conv
            .field("revocationFence")
            .and_then(|fence| fence["id"].as_str())
            .is_some_and(|id| entry_ids.contains(id))
        {
            conv.remove_field("revocationFence");
            conv_changed = true;
        }
        if conv_changed {
            doc.set_conversation(key, conv);
            changed = true;
        }
    }
    if changed {
        let bytes = crate::conversation_state::console_document_bytes(&doc.into_value())
            .map_err(|_| unavailable)?;
        context.write_social_once(&gate, &bytes).map_err(|_| unavailable)?;
    }
    Ok(())
}
