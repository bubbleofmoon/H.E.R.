//! The turn-engine seam: run one admitted turn — admit, stream, cancel, report facts.
//!
//! The pipeline owns admission authority (turn ledger, agent token, mode and permission checks),
//! prompt composition and delivery. An adapter runs the model work of one admitted turn: it submits
//! the prompt, streams the turn, stops when the turn is cancelled and reports the turn's facts
//! (`Facts`), from which the pipeline writes the turn timing record.
//!
//! Adapters: the harness (`Adapter::Harness`, `harness.rs`) and, in tests, the scripted adapter
//! (`Script`).

use crate::config::Mode;
use crate::conversation_state::ConversationState;
use crate::onebot::OneBot;
use crate::pipeline::Reserved2Budget;
use crate::runtime::{PathIntent, RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
#[cfg(test)]
use std::collections::VecDeque;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

const BUSY: &str = "runtime file is already locked";
const HANDOVER_FIELD: &str = "engineHandover";
pub(crate) type TurnGates = (Option<File>, File);

fn try_gate(context: &RuntimeContext, key: &str) -> Result<File, String> {
    let key = crate::settings::canonical_conversation(key)
        .filter(|canonical| canonical == key)
        .ok_or("invalid conversation key")?;
    context.open_locked_file(RuntimeArea::Data, &format!("locks/engine-{}.lock", key.replace(':', "-")))
}

/// Per-conversation turn serialization gate (`locks/engine-{key}.lock`).
///
/// Lock order (`release.rs` canonical hierarchy):
/// 1. `locks/turn-update.lock` (`release::turn_guard`, acquired first in `admit_turn_adapter`)
/// 2. `locks/engine-{key}.lock` (`turn_gate`, acquired immediately after `turn_guard`)
/// 3. `locks/social-v2.lock` (`social_state` / `ConversationState`) and `conversations.db` (`turn_ledger`),
///    acquired only while holding `turn_gate` (or never while waiting on `turn_gate` / `turn_guard`).
///
/// Never acquired while holding `social-v2.lock`, and never held across `update-restore.lock`.
pub(crate) async fn turn_gate(context: &RuntimeContext, key: &str) -> Result<File, String> {
    loop {
        match try_gate(context, key) {
            Err(error) if error == BUSY => tokio::time::sleep(Duration::from_millis(25)).await,
            result => return result,
        }
    }
}

#[derive(Default, Deserialize)]
struct HistoricHandover {
    engine: Option<String>,
    epoch: Option<String>,
    summary: Option<String>,
}

/// Read-only reader for any pre-retirement `engineHandover` summary of this destination generation.
pub(crate) fn handover_summary(
    context: &RuntimeContext,
    key: &str,
    generation: &str,
) -> Result<Option<String>, String> {
    let conversation = ConversationState::for_runtime(context)
        .read(key)
        .map_err(|(_, error)| error)?;
    let Some(value) = conversation.as_ref().and_then(|c| c.field(HANDOVER_FIELD)) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let record: HistoricHandover =
        serde_json::from_value(value.clone()).map_err(|_| "invalid conversation handover")?;
    Ok(record
        .summary
        .filter(|_| record.engine.as_deref() == Some("harness") && record.epoch.as_deref() == Some(generation)))
}

/// Return a retirement diagnostic when config actively pins a conversation or default engine to a retired CLI backend.
/// Dormant `"backends": {"default": "dsh" | "harness" | "", "list": [...], "mcpRustBridge": true}` returns `None`.
pub(crate) fn retired_cli_pin(cfg: &Value, conversation: &str) -> Option<String> {
    if let Some(id) = cfg
        .pointer("/backends/sessions")
        .and_then(|sessions| sessions.get(conversation))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && !matches!(*id, "dsh" | "harness"))
    {
        return Some(format!(
            "legacy CLI backend \"{id}\" is retired; remove backends.sessions[\"{conversation}\"] to run on Harness"
        ));
    }
    if let Some(id) = cfg
        .pointer("/backends/default")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && !matches!(*id, "dsh" | "harness"))
    {
        return Some(format!(
            "legacy CLI backend \"{id}\" is retired; remove backends.default to run on Harness"
        ));
    }
    None
}

/// The turn engine (`Harness`).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Harness,
}

impl Engine {
    pub fn selected(_context: &RuntimeContext, cfg: &Value, conversation: &str, _mode: Mode) -> Result<Self, String> {
        if let Some(err) = retired_cli_pin(cfg, conversation) {
            return Err(err);
        }
        Ok(Self::Harness)
    }

    #[cfg(test)]
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        match value.as_str() {
            Some("harness") => Ok(Self::Harness),
            _ => Err("unknown conversation engine selection".into()),
        }
    }

    pub(crate) fn supports(self, _mode: Mode) -> bool {
        let Self::Harness = self;
        true
    }

    pub fn id(self) -> &'static str {
        let Self::Harness = self;
        "harness"
    }
}

/// Refusal of a participation mode the harness does not run yet.
pub(crate) const UNSUPPORTED_MODE: &str =
    "harness supports chatonly, owner-private closed-agent and mimic modes only";

pub(crate) const ADMISSION_CHANGED: &str = "turn engine changed before admission";
pub(crate) const ADMISSION_DEFERRED_PREFIX: &str = "admission-deferred:";

/// The adapter that runs one admitted turn.
#[derive(Clone)]
pub(crate) enum Adapter {
    Harness,
    #[cfg(test)]
    Scripted(Script),
}

impl Adapter {
    /// The adapter of the engine selected for `conversation`.
    pub(crate) fn for_engine(engine: Engine) -> Self {
        match engine {
            Engine::Harness => Self::Harness,
        }
    }

    /// The turn ledger's `backend` of its turns.
    pub(crate) fn id(&self) -> &'static str {
        match self {
            Self::Harness => Engine::Harness.id(),
            #[cfg(test)]
            Self::Scripted(_) => "scripted",
        }
    }

    /// The scripted adapter also supports all participation modes.
    pub(crate) fn supports(&self, mode: Mode) -> bool {
        match self {
            Self::Harness => Engine::Harness.supports(mode),
            #[cfg(test)]
            Self::Scripted(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TurnRoute {
    #[default]
    PendingHarness,
    Harness,
    ExpiredBeforeAdmission,
}

#[derive(Default)]
struct ControlState {
    route: TurnRoute,
    admitted_token: Option<String>,
    minted_token: Option<String>,
    cancel_reason: Option<String>,
    media_end: Option<std::time::Instant>,
    media_generation: Option<Option<String>>,
    // A completed or interrupted visual attempt, even one with no surviving images,
    // cannot be reacquired when admission is retried.
    prepared: Option<Vec<Value>>,
    visuals: Option<Arc<crate::media::visual::Batch>>,
}

/// Single turn control and cancellation handle shared between a mode hub and `TurnEngine`.
///
/// Lock order: `state` is always acquired BEFORE `social_state` / `ConversationState` store gates
/// (`locks/social-v2.lock`) and is NEVER held across `.await` or `turn_ledger` locks.
#[derive(Clone)]
pub(crate) struct TurnControl {
    visual: Arc<crate::media::visual::Intake>,
    pub(crate) wake_visuals: crate::media::visual::wake::Channel,
    state: Arc<Mutex<ControlState>>,
    cancel_tx: watch::Sender<bool>,
    _keepalive_rx: watch::Receiver<bool>,
}

impl TurnControl {
    pub(crate) fn new(route: TurnRoute) -> Self {
        let (cancel_tx, keepalive_rx) = watch::channel(false);
        Self {
            visual: Arc::default(),
            wake_visuals: Default::default(),
            state: Arc::new(Mutex::new(ControlState {
                route,
                ..Default::default()
            })),
            cancel_tx,
            _keepalive_rx: keepalive_rx,
        }
    }

    /// A queue retry is the same chat turn. Pin its original deadline and first
    /// readable generation (including absence) before any source can be opened.
    fn media_admission(
        &self, context: &RuntimeContext, key: &str, timeout: Duration,
    ) -> Result<(std::time::Instant, Option<String>, bool), crate::conversation_state::Failure> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let end = *state.media_end.get_or_insert_with(|| std::time::Instant::now() + timeout);
        let generation = match &state.media_generation {
            Some(token) => token.clone(),
            None => {
                let token = media_token_snapshot(context, key)?;
                state.media_generation = Some(token.clone());
                token
            }
        };
        Ok((end, generation, state.prepared.is_some()))
    }

    pub(crate) fn with_visual(visual: crate::media::visual::Intake) -> Self {
        Self { visual: Arc::new(visual), ..Self::default_harness() }
    }

    pub(crate) fn receive_wake_visuals(&self, inbox: crate::media::visual::wake::Inbox) {
        self.wake_visuals.receive(inbox);
    }

    fn save_prepared(&self, parts: Vec<Value>, visuals: Option<Arc<crate::media::visual::Batch>>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.prepared = Some(parts);
        state.visuals = visuals;
    }

    fn take_prepared(&self) -> Vec<Value> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.prepared.take().unwrap_or_default()
    }

    pub(crate) fn default_harness() -> Self {
        Self::new(TurnRoute::PendingHarness)
    }

    pub(crate) fn route(&self) -> TurnRoute {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).route
    }

    pub(crate) fn set_route(&self, route: TurnRoute) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).route = route;
    }

    pub(crate) fn preserve_harness_cap(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(state.route, TurnRoute::PendingHarness) {
            state.route = TurnRoute::ExpiredBeforeAdmission;
        }
    }

    pub(crate) fn admitted_token(&self, fallback: &str) -> String {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admitted_token
            .clone()
            .unwrap_or_else(|| fallback.to_string())
    }

    pub(crate) fn set_admitted_token(&self, token: String) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admitted_token = Some(token);
    }

    pub(crate) fn minted_token(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .minted_token
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_minted_token_for_test(&self, token: Option<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .minted_token = token;
    }

    pub(crate) fn cancel(&self, reason: impl Into<String>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.cancel_reason.is_none() {
                state.cancel_reason = Some(reason.into());
            }
        }
        let _ = self.cancel_tx.send(true);
    }

    pub(crate) fn cancel_reason(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cancel_reason
            .clone()
    }

    pub(crate) fn subscribe_cancel(&self) -> watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.cancel_tx.borrow()
    }

    pub(crate) fn revoke_epoch(
        &self,
        context: &RuntimeContext,
        key: &str,
        expected_token: &str,
    ) -> Result<Option<String>, String> {
        self.revoke_epoch_for_repair(context, key, expected_token, None)
    }

    pub(crate) fn revoke_epoch_for_repair(
        &self,
        context: &RuntimeContext,
        key: &str,
        expected_token: &str,
        repair_turn_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let replacement = crate::social_state::revoke_if_current_for_repair(
            context,
            key,
            expected_token,
            repair_turn_id,
        )?;
        if let Some(token) = &replacement {
            state.minted_token = Some(token.clone());
        }
        Ok(replacement)
    }

    pub(crate) fn rotate_epoch(
        &self,
        context: &RuntimeContext,
        key: &str,
        force: bool,
        before_rotate: Option<Box<dyn FnOnce() + Send>>,
        after_rotate: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<String, String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hook) = before_rotate {
            hook();
        }
        let token = crate::social_state::ensure_or_rotate(context, key, force)?;
        if let Some(hook) = after_rotate {
            hook();
        }
        state.minted_token = Some(token.clone());
        Ok(token)
    }

    pub(crate) fn observe_epoch(
        &self,
        context: &RuntimeContext,
        key: &str,
        dispatch_token: &str,
        recovered_owned: Option<&str>,
        reset_stamp: &Value,
        #[cfg(test)] on_contended: Option<&mut Option<std::sync::mpsc::Sender<()>>>,
    ) -> Result<(Value, bool, Option<String>), String> {
        #[cfg(test)]
        if self.state.try_lock().is_err() {
            if let Some(slot) = on_contended {
                if let Some(hook) = slot.take() {
                    let _ = hook.send(());
                }
            }
        }
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let doc = ConversationState::for_runtime(context)
            .read_optional_document()
            .map_err(|(_, e)| e)?;
        let current = doc
            .conversation(key)
            .and_then(|c| c.token().map(str::to_string))
            .unwrap_or_default();
        let valid = doc.reset_epoch() == *reset_stamp && !current.is_empty();
        let published = state.minted_token.as_deref() == Some(current.as_str());
        let in_turn = valid
            && (dispatch_token == current
                || published
                || recovered_owned.is_some_and(|owned| owned == current));
        Ok((doc.into_value(), in_turn, published.then_some(current)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FailureAttribution {
    ModelReported { summary: String },
    PolicyRefusal { summary: String },
    BridgeFailure { message: String },
    AdmissionChanged,
    AdmissionDeferred(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TurnDisposition {
    Completed {
        observation_sleep: bool,
        chars: usize,
    },
    Held {
        blocking_turn: String,
    },
    Deferred {
        reason: String,
    },
    ExpiredBeforeAdmission,
    Cancelled {
        reason: String,
    },
    Paused {
        reason: String,
        detail: String,
    },
    Failed {
        attribution: FailureAttribution,
        unsubmitted: bool,
        owner_interaction_closed: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnOutcome {
    pub disposition: TurnDisposition,
    pub adapter: &'static str,
    pub turn_id: Option<String>,
    pub admitted_token: Option<String>,
    pub end_kind: Option<String>,
}

impl TurnOutcome {
    pub(crate) fn is_completed(&self) -> bool {
        matches!(self.disposition, TurnDisposition::Completed { .. })
    }

    pub(crate) fn is_observation_sleep(&self) -> bool {
        matches!(
            self.disposition,
            TurnDisposition::Completed {
                observation_sleep: true,
                ..
            }
        )
    }

    pub(crate) fn is_held(&self) -> bool {
        matches!(self.disposition, TurnDisposition::Held { .. })
    }

    pub(crate) fn is_deferred(&self) -> bool {
        matches!(
            self.disposition,
            TurnDisposition::Deferred { .. }
                | TurnDisposition::Failed {
                    attribution: FailureAttribution::AdmissionDeferred(_),
                    ..
                }
        )
    }

    pub(crate) fn is_model_error(&self) -> bool {
        matches!(
            self.disposition,
            TurnDisposition::Failed {
                attribution: FailureAttribution::ModelReported { .. }
                    | FailureAttribution::PolicyRefusal { .. },
                ..
            }
        )
    }

    pub(crate) fn is_unsubmitted(&self) -> bool {
        matches!(
            self.disposition,
            TurnDisposition::Failed {
                unsubmitted: true,
                ..
            } | TurnDisposition::Held { .. }
                | TurnDisposition::Deferred { .. }
                | TurnDisposition::ExpiredBeforeAdmission
        )
    }

    pub(crate) fn error_message(&self) -> Option<&str> {
        match &self.disposition {
            TurnDisposition::Completed { .. } => None,
            TurnDisposition::Held { blocking_turn } => Some(blocking_turn.as_str()),
            TurnDisposition::Deferred { reason } => Some(reason.as_str()),
            TurnDisposition::ExpiredBeforeAdmission => Some("mimic wake reached turnTimeout before admission"),
            TurnDisposition::Cancelled { reason } => Some(reason.as_str()),
            TurnDisposition::Paused { detail, .. } => Some(detail.as_str()),
            TurnDisposition::Failed { attribution, .. } => match attribution {
                FailureAttribution::ModelReported { summary }
                | FailureAttribution::PolicyRefusal { summary } => Some(summary.as_str()),
                FailureAttribution::BridgeFailure { message } => Some(message.as_str()),
                FailureAttribution::AdmissionChanged => Some(ADMISSION_CHANGED),
                FailureAttribution::AdmissionDeferred(message) => Some(message.as_str()),
            },
        }
    }
}

pub(crate) type ChatCheck = Arc<dyn Fn() -> Option<String> + Send + Sync>;

fn media_token_snapshot(context: &RuntimeContext, key: &str) -> Result<Option<String>, crate::conversation_state::Failure> {
    let doc = ConversationState::for_runtime(context).read_optional_document()?;
    Ok(doc.conversation(key).and_then(|conv| conv.token().map(str::to_owned)))
}

// Resets and grant changes may come from another process. Reuse the queue's epoch
// check while an image is stuck, then check again at the admission boundary.
async fn stale_during_preparation(check: Option<ChatCheck>) -> String {
    let Some(check) = check else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let check = Arc::clone(&check);
        match tokio::task::spawn_blocking(move || check()).await {
            Ok(Some(reason)) => return reason,
            Ok(None) => {}
            Err(_) => return format!("{ADMISSION_DEFERRED_PREFIX}会话检查未完成"),
        }
    }
}

pub(crate) enum TurnPayload {
    Chat {
        prompt: crate::chat::Prompt,
        mode: Mode,
        media: Vec<Value>,
        ack: Option<String>,
        before_turn: Option<ChatCheck>,
    },
    Reserved2 {
        harness_prompt: String,
        self_identity: Option<(String, String)>,
        dispatch_token: Option<String>,
        dispatch_deadline: Option<i64>,
        dispatch_wake: Option<(i64, Value)>,
        retries_remaining: Option<bool>,
    },
}

pub(crate) struct TurnRequest {
    pub key: String,
    pub reason: String,
    pub inbound: Vec<String>,
    pub prompt_refs: Vec<Value>,
    pub cfg: Value,
    pub control: TurnControl,
    pub payload: TurnPayload,
}

#[derive(Clone)]
pub(crate) struct TurnEngine {
    context: RuntimeContext,
    ob: OneBot,
    live: bool,
    owner_interactions: Option<Arc<crate::harness::interactions::Mailbox>>,
    use_preview_wake_snapshot: bool,
    #[cfg(test)]
    scripted: Option<Script>,
    #[cfg(test)]
    admission_clock: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    #[cfg(test)]
    cap_clock: Option<Arc<std::sync::atomic::AtomicI64>>,
    #[cfg(test)]
    harness_cap_poll_hook:
        Arc<Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>>,
    #[cfg(test)]
    rotation_locked_hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    #[cfg(test)]
    after_preliminary_admission_hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    #[cfg(test)]
    before_ledger_begin_hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
}

impl TurnEngine {
    pub(crate) fn new(
        context: &RuntimeContext,
        cfg: &Value,
        live: bool,
    ) -> Result<Self, String> {
        crate::social_state::live_sessions(context)?;
        let http_url = context
            .dependency_url("onebot")
            .ok_or_else(|| "runtime OneBot dependency is unavailable".to_string())?
            .to_string();
        let token = crate::onebot::access_token_from_config(cfg);

        let _workspace_dir = context
            .resolve_path(RuntimeArea::Data, "agents", PathIntent::CreateDirectory)
            .map_err(str::to_string)?;

        let ob = OneBot::for_runtime_url(context, &http_url, token)?;

        Ok(Self {
            context: context.clone(),
            ob,
            live,
            owner_interactions: None,
            use_preview_wake_snapshot: false,
            #[cfg(test)]
            scripted: None,
            #[cfg(test)]
            admission_clock: None,
            #[cfg(test)]
            cap_clock: None,
            #[cfg(test)]
            harness_cap_poll_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            rotation_locked_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            after_preliminary_admission_hook: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            before_ledger_begin_hook: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn with_owner_interactions(
        mut self,
        owner_interactions: Option<Arc<crate::harness::interactions::Mailbox>>,
    ) -> Self {
        self.owner_interactions = owner_interactions;
        self
    }

    pub(crate) fn with_preview_wake_snapshot(mut self) -> Self {
        self.use_preview_wake_snapshot = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_scripted(mut self, script: Script) -> Self {
        self.scripted = Some(script);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_admission_clock(
        mut self,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        self.admission_clock = Some(clock);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_cap_clock(
        mut self,
        clock: Option<Arc<std::sync::atomic::AtomicI64>>,
    ) -> Self {
        self.cap_clock = clock;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_harness_cap_poll_hook(
        &self,
        hook: tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>,
    ) {
        *self
            .harness_cap_poll_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_rotation_locked_hook(&self, hook: Box<dyn FnOnce() + Send>) {
        *self
            .rotation_locked_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_after_preliminary_admission_hook(&self, hook: Box<dyn FnOnce() + Send>) {
        *self
            .after_preliminary_admission_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn set_before_ledger_begin_hook(&self, hook: Box<dyn FnOnce() + Send>) {
        *self
            .before_ledger_begin_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    #[cfg(test)]
    pub(crate) fn test_rotate_turn_token(&self, control: &TurnControl, key: &str) -> Result<String, String> {
        let before = self
            .rotation_locked_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        control.rotate_epoch(&self.context, key, true, before, None)
    }

    pub(crate) async fn run(&self, request: TurnRequest) -> TurnOutcome {
        self.run_admitted(request, None).await
    }

    pub(crate) async fn run_admitted(
        &self,
        request: TurnRequest,
        admission: Option<crate::social_state::Admission>,
    ) -> TurnOutcome {
        self.run_inner(request, admission).await
    }

    pub(crate) fn cancel_reserved2_cap(
        context: &RuntimeContext,
        key: &str,
        control: Option<(&str, &TurnControl)>,
    ) -> Result<Option<String>, String> {
        let token = if let Some((expected, ctl)) = control {
            let next = ctl.revoke_epoch(context, key, expected)?;
            ctl.cancel("turnTimeout");
            next
        } else {
            Some(crate::social_state::ensure_or_rotate(context, key, true)?)
        };
        if let Ok(turns) = crate::turn_ledger::read_turns(context) {
            for turn in turns
                .into_iter()
                .filter(|t| t.key == key && t.state.is_open() && t.backend != "harness")
            {
                let _ = crate::turn_ledger::Recorder::attach(context, &turn.id, key)
                    .end("cancelled", "turnTimeout");
            }
        }
        Ok(token)
    }

    pub(crate) fn cancel_with_reason(
        context: &RuntimeContext,
        key: &str,
        reason: &str,
    ) -> Result<Option<String>, String> {
        let token = crate::social_state::ensure_or_rotate(context, key, true)?;
        if let Ok(turns) = crate::turn_ledger::read_turns(context) {
            for turn in turns
                .into_iter()
                .filter(|t| t.key == key && t.state.is_open() && t.backend != "harness")
            {
                let _ = crate::turn_ledger::Recorder::attach(context, &turn.id, key)
                    .end("cancelled", reason);
            }
        }
        Ok(Some(token))
    }

    fn now_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some(clock) = &self.cap_clock {
            return clock.load(std::sync::atomic::Ordering::Acquire);
        }
        crate::turn_ledger::now_ms()
    }

    fn admission_now_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some(clock) = &self.admission_clock {
            return clock();
        }
        self.now_ms()
    }

    fn dispatch_expired(&self, deadline: Option<i64>) -> bool {
        deadline.is_some_and(|at| self.admission_now_ms() >= at)
    }

    fn record_facts(&self, key: &str, turn_id: Option<&str>, facts: &Facts) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let rec = facts.timing_record(key, turn_id, ts);
        let _ = crate::pipeline::append_runtime_log(
            &self.context,
            "logs/turn-timing.jsonl",
            &rec.to_string(),
        );
    }

    async fn admit_turn_adapter(
        &self,
        key: &str,
        mode: Mode,
        control: &TurnControl,
    ) -> Result<(Adapter, Option<TurnGates>, Option<Value>), String> {
        let release = crate::release::turn_guard(&self.context).await?;
        let gate = turn_gate(&self.context, key).await?;
        if control.route() == TurnRoute::ExpiredBeforeAdmission {
            return Err(RESERVED2_CAP_BEFORE_ADMISSION.into());
        }
        let gates = (release, gate);
        #[cfg(test)]
        if let Some(script) = &self.scripted {
            return Ok((Adapter::Scripted(script.clone()), Some(gates), None));
        }
        let cfg = self
            .context
            .load_config()
            .map_err(|error| error.to_string())?;
        let engine = Engine::selected(&self.context, &cfg, key, mode)?;
        let simulation = mode == Mode::Mimic;
        Ok((
            Adapter::for_engine(engine),
            Some(gates),
            simulation.then_some(cfg),
        ))
    }

    async fn run_inner(
        &self,
        request: TurnRequest,
        admission: Option<crate::social_state::Admission>,
    ) -> TurnOutcome {
        let TurnRequest {
            key,
            reason,
            inbound,
            prompt_refs,
            cfg,
            control,
            payload,
        } = request;

        let mut active = ActiveTurn::new(&key, &reason, &cfg, &payload, control.clone());
        active.journal_bound = admission.is_some() || !inbound.is_empty();
        active.admission = admission;

        match payload {
            TurnPayload::Reserved2 {
                harness_prompt,
                self_identity,
                dispatch_token,
                dispatch_deadline,
                dispatch_wake,
                retries_remaining,
            } => {
                active.dispatch_deadline = dispatch_deadline;
                active.dispatch_wake = dispatch_wake;
                active.retries_remaining = retries_remaining;
                self.run_reserved2(
                    &mut active,
                    &cfg,
                    inbound,
                    prompt_refs,
                    &harness_prompt,
                    self_identity,
                    dispatch_token,
                )
                .await
            }
            TurnPayload::Chat {
                prompt,
                mode,
                media,
                ack,
                before_turn,
            } => {
                active.mode = mode;
                active.ack = ack;
                active.chat_prompt = Some(prompt);
                self.run_chat(
                    &mut active,
                    &cfg,
                    inbound,
                    prompt_refs,
                    media,
                    before_turn,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_reserved2(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        inbound: Vec<String>,
        prompt_refs: Vec<Value>,
        harness_prompt: &str,
        self_identity: Option<(String, String)>,
        dispatch_token: Option<String>,
    ) -> TurnOutcome {
        let admission = self
            .admit_turn_adapter(&active.key, Mode::Mimic, &active.control)
            .await;

        let expired_or_route = active.control.route() == TurnRoute::ExpiredBeforeAdmission
            || ((admission.is_ok() || active.control.route() == TurnRoute::PendingHarness)
                && self.dispatch_expired(active.dispatch_deadline));
        if expired_or_route {
            active.control.set_route(TurnRoute::ExpiredBeforeAdmission);
            self.retire_expired_timeout_before_admission(
                &active.key,
                &active.reason,
                dispatch_token.as_deref(),
                active.dispatch_wake.as_ref(),
                active.recorder.is_none(),
            );
            return TurnOutcome {
                disposition: TurnDisposition::ExpiredBeforeAdmission,
                adapter: "harness",
                turn_id: None,
                admitted_token: None,
                end_kind: None,
            };
        }

        let (adapter, _gates, admitted_cfg) = match admission {
            Ok(ok) => ok,
            Err(error) => {
                return TurnOutcome::bridge_failure("harness", None, None, true, error);
            }
        };
        let _admitted_cfg = admitted_cfg.as_ref().unwrap_or(cfg);
        active.control.set_route(TurnRoute::Harness);
        let adapter_id = adapter.id();
        let harness = matches!(&adapter, Adapter::Harness);
        let wake_token = dispatch_token.clone();

        let token = match self.begin_ledger_turn(
            active,
            adapter_id,
            true,
            inbound,
            dispatch_token,
        ) {
            Ok(token) => token,
            Err(LedgerAdmissionError::Held {
                blocking_turn,
                inbound: held_inbound,
            }) => {
                if harness && self.dispatch_expired(active.dispatch_deadline) {
                    if let Err(err) =
                        crate::turn_ledger::record_ended_hold(&self.context, &active.key, &held_inbound)
                    {
                        return TurnOutcome::bridge_failure(
                            adapter_id,
                            None,
                            None,
                            true,
                            format!("{blocking_turn}: {err}"),
                        );
                    }
                    active.control.set_route(TurnRoute::ExpiredBeforeAdmission);
                    self.retire_expired_timeout_before_admission(
                        &active.key,
                        &active.reason,
                        wake_token.as_deref(),
                        active.dispatch_wake.as_ref(),
                        true,
                    );
                    return TurnOutcome {
                        disposition: TurnDisposition::ExpiredBeforeAdmission,
                        adapter: adapter_id,
                        turn_id: None,
                        admitted_token: None,
                        end_kind: None,
                    };
                }
                return TurnOutcome {
                    disposition: TurnDisposition::Held { blocking_turn },
                    adapter: adapter_id,
                    turn_id: None,
                    admitted_token: None,
                    end_kind: None,
                };
            }
            Err(LedgerAdmissionError::Cancelled(reason)) => {
                return TurnOutcome::cancelled(adapter_id, None, None, reason);
            }
            Err(LedgerAdmissionError::Deferred(message)) => {
                return TurnOutcome {
                    disposition: TurnDisposition::Failed {
                        attribution: FailureAttribution::AdmissionDeferred(message),
                        unsubmitted: true,
                        owner_interaction_closed: false,
                    },
                    adapter: adapter_id,
                    turn_id: None,
                    admitted_token: None,
                    end_kind: None,
                };
            }
            Err(LedgerAdmissionError::Failed(error)) => {
                if harness && self.dispatch_expired(active.dispatch_deadline) {
                    active.control.set_route(TurnRoute::ExpiredBeforeAdmission);
                    self.retire_expired_timeout_before_admission(
                        &active.key,
                        &active.reason,
                        wake_token.as_deref(),
                        active.dispatch_wake.as_ref(),
                        true,
                    );
                    return TurnOutcome {
                        disposition: TurnDisposition::ExpiredBeforeAdmission,
                        adapter: adapter_id,
                        turn_id: None,
                        admitted_token: None,
                        end_kind: None,
                    };
                }
                return TurnOutcome::bridge_failure(adapter_id, None, None, true, error);
            }
        };

        active.control.set_admitted_token(token.clone());
        let dispatched_at = active
            .dispatch_wake
            .as_ref()
            .map(|(at, _)| *at)
            .unwrap_or(active.turn_began);
        let cap_ms = crate::wake::turn_budget(cfg).hard_cap_ms;
        let deadline = active
            .dispatch_deadline
            .take()
            .unwrap_or_else(|| dispatched_at.saturating_add(cap_ms));
        let ceiling = deadline
            .saturating_sub(cap_ms)
            .saturating_add(crate::wake::turn_ceiling_ms(cfg))
            .max(deadline);
        active.reserved2_budget = Some(Reserved2Budget {
            deadline,
            cap_ms,
            ceiling,
            began: active.turn_began,
        });

        let prepared = (|| -> Result<(), String> {
            let recorder = active
                .recorder
                .as_ref()
                .ok_or("missing turn recorder")?;
            recorder.set_budget(active.turn_began, deadline, cap_ms, ceiling)?;
            if let Some((at, previous)) = active.dispatch_wake.take() {
                active.claimed_wake = Some((at, previous.clone()));
                let claim = serde_json::json!({ "version": 1, "at": at, "previous": previous });
                active.recorder.as_ref().unwrap().wake_claim(&claim)?;
                crate::social_state::consume_reserved2_deadline(
                    &self.context,
                    &active.key,
                    &token,
                    at,
                    &previous,
                )?;
            }
            Ok(())
        })();

        if let Err(error) = prepared {
            if harness && active.unsubmitted && !active.turn_final && self.admission_expired(active)
            {
                let expired = self.expire_unadmitted_harness(active);
                return TurnOutcome {
                    disposition: TurnDisposition::ExpiredBeforeAdmission,
                    adapter: adapter_id,
                    turn_id: active.turn_id(),
                    admitted_token: Some(token),
                    end_kind: Some(expired),
                };
            }
            self.finish_turn(active, "failed", &error);
            return TurnOutcome::bridge_failure(
                adapter_id,
                active.turn_id(),
                Some(token),
                active.unsubmitted,
                error,
            );
        }

        let harness_prompt = {
            if !prompt_refs.is_empty() {
                active.carried_messages = prompt_refs;
            }
            if harness_prompt.is_empty() {
                if let Some((nick, self_id)) = self_identity.as_ref() {
                    if active.reason == "wakeReminder" {
                        let context = self.context.clone();
                        let key = active.key.clone();
                        let nick = nick.clone();
                        let self_id = self_id.clone();
                        match tokio::task::spawn_blocking(move || {
                            crate::prompt::build_reminder_with_runtime(
                                &context, &key, &nick, &self_id,
                            )
                        })
                        .await
                        {
                            Ok(p) => p,
                            Err(_) => {
                                let error = "wake reminder prompt worker stopped".to_owned();
                                if active.unsubmitted
                                    && !active.turn_final
                                    && self.admission_expired(active)
                                {
                                    let _ = self.expire_unadmitted_harness(active);
                                    return TurnOutcome {
                                        disposition: TurnDisposition::ExpiredBeforeAdmission,
                                        adapter: adapter_id,
                                        turn_id: active.turn_id(),
                                        admitted_token: Some(token),
                                        end_kind: None,
                                    };
                                }
                                self.finish_turn(active, "failed", &error);
                                return TurnOutcome::bridge_failure(
                                    adapter_id,
                                    active.turn_id(),
                                    Some(token),
                                    active.unsubmitted,
                                    error,
                                );
                            }
                        }
                    } else {
                        crate::prompt::identity_line(nick, self_id)
                    }
                } else {
                    String::new()
                }
            } else {
                harness_prompt.to_owned()
            }
        };

        let harness_prompt = crate::pipeline::patch_token_line(&harness_prompt, &token);
        let delivered = if matches!(&adapter, Adapter::Harness) {
            harness_prompt
        } else {
            crate::prompt::wrap_for_delivery_with_runtime(
                &self.context,
                &harness_prompt,
                cfg,
                crate::parity_clock::now_ms(),
            )
        };

        let mut outcome = self
            .execute_admitted(
                active,
                &adapter,
                &delivered,
                Duration::ZERO,
                cfg,
            )
            .await;

        if harness
            && matches!(outcome.disposition, TurnDisposition::Failed { .. })
            && active.unsubmitted
            && !active.turn_final
            && self.admission_expired(active)
        {
            let _ = self.expire_unadmitted_harness(active);
            outcome.disposition = TurnDisposition::ExpiredBeforeAdmission;
        }
        outcome
    }

    async fn run_chat(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        inbound: Vec<String>,
        prompt_refs: Vec<Value>,
        media: Vec<Value>,
        before_turn: Option<ChatCheck>,
    ) -> TurnOutcome {
        let mode = active.mode;
        let timeout = Duration::from_secs(crate::pipeline::turn_timeout_secs(cfg));
        let mut before_turn = before_turn;
        let admission = self.admit_turn_adapter(&active.key, mode, &active.control);
        let mut already_prepared = false;
        let admitted = if !media.is_empty() {
            let key = active.key.clone();
            let context = self.context.clone();
            let (end, original, ready) = match active.control.media_admission(&context, &key, timeout) {
                Ok(snapshot) => snapshot,
                Err(_) => return TurnOutcome::admission_failed(
                    "harness", FailureAttribution::AdmissionDeferred("会话检查未完成".into()),
                ),
            };
            active.chat_deadline = Some(end);
            already_prepared = ready;
            active.media_generation = Some(original.clone());
            let grant = before_turn.take();
            before_turn = Some(Arc::new(move || {
                if let Some(reason) = grant.as_ref().and_then(|check| check()) {
                    return Some(reason);
                }
                match media_token_snapshot(&context, &key) {
                    Ok(token) if token == original => None,
                    Ok(_) => Some("会话令牌已变化，丢弃旧附件".into()),
                    Err(_) => Some(format!("{ADMISSION_DEFERRED_PREFIX}会话检查未完成")),
                }
            }));
            let mut stop = active.control.subscribe_cancel();
            tokio::select! {
                biased;
                _ = stop.wait_for(|cancelled| *cancelled) => {
                    let reason = active.control.cancel_reason().unwrap_or_else(|| "cancelled".into());
                    return TurnOutcome::cancelled("harness", None, None, reason);
                }
                _ = tokio::time::sleep_until(end.into()) => {
                    return TurnOutcome::cancelled("harness", None, None, "turnTimeout".into());
                }
                result = admission => result,
            }
        } else {
            admission.await
        };
        let (adapter, _gates, _) = match admitted {
            Ok(ok) => ok,
            Err(error) => {
                return TurnOutcome::bridge_failure("harness", None, None, true, error);
            }
        };
        let adapter_id = adapter.id();
        let mut stale = active.chat_deadline.and_then(|_| before_turn.as_ref().and_then(|check| check()));
        if let Some(end) = active.chat_deadline.filter(|_| stale.is_none() && !already_prepared) {
            if let Err(reason) = active.media_remaining() {
                return TurnOutcome::cancelled(adapter_id, None, None, reason);
            }
            let cutoff = async {
                stale = Some(stale_during_preparation(before_turn.clone()).await);
            };
            let visual = &active.control.visual;
            let stop = active.control.subscribe_cancel();
            let prepared = if visual.legacy(&self.context, &active.key) {
                crate::media::model_parts(self.context.clone(), cfg, media, end, stop, cutoff)
                    .await.map(|parts| (parts, None))
            } else if let Some(permission) = visual.grant(&active.key, &inbound, active.admission.as_ref()) {
                Box::pin(crate::media::visual::prepare(self.context.clone(), cfg, media, permission, end, stop, cutoff))
                    .await.map(|batch| (Vec::new(), Some(batch)))
            } else {
                Ok((Vec::new(), None))
            };
            match prepared {
                Ok((parts, visuals)) => active.control.save_prepared(parts, visuals),
                Err(_) => {
                    eprintln!("[media] preparation worker stopped");
                    return TurnOutcome::bridge_failure(
                        adapter_id, None, None, true, "图片获取失败".into(),
                    );
                }
            }
            if let Err(reason) = active.media_remaining() {
                return TurnOutcome::cancelled(adapter_id, None, None, reason);
            }
        }
        if let Some(reason) = stale.or_else(|| before_turn.and_then(|check| check())) {
            let attribution = if reason == ADMISSION_CHANGED {
                FailureAttribution::AdmissionChanged
            } else if let Some(msg) = reason.strip_prefix(ADMISSION_DEFERRED_PREFIX) {
                FailureAttribution::AdmissionDeferred(msg.to_string())
            } else if active.chat_deadline.is_some() && crate::pipeline::is_cancellation_error(&reason) {
                return TurnOutcome::cancelled(adapter_id, None, None, reason);
            } else {
                FailureAttribution::BridgeFailure { message: reason }
            };
            return TurnOutcome::admission_failed(adapter_id, attribution);
        }
        if let Err(reason) = active.media_remaining() {
            return TurnOutcome::cancelled(adapter_id, None, None, reason);
        }
        let token = match self.begin_ledger_turn(active, adapter_id, false, inbound, None) {
            Ok(t) => t,
            Err(LedgerAdmissionError::Held { blocking_turn, .. }) => {
                return TurnOutcome {
                    disposition: TurnDisposition::Held { blocking_turn },
                    adapter: adapter_id,
                    turn_id: None,
                    admitted_token: None,
                    end_kind: None,
                };
            }
            Err(LedgerAdmissionError::Cancelled(reason)) => {
                return TurnOutcome::cancelled(adapter_id, None, None, reason);
            }
            Err(LedgerAdmissionError::Deferred(message)) => {
                return TurnOutcome::admission_failed(
                    adapter_id, FailureAttribution::AdmissionDeferred(message),
                );
            }
            Err(LedgerAdmissionError::Failed(message)) => {
                return TurnOutcome::bridge_failure(adapter_id, None, None, true, message);
            }
        };
        if active.chat_deadline.is_some() {
            active.media_parts = active.control.take_prepared();
        }
        active.control.set_admitted_token(token);
        if !prompt_refs.is_empty() {
            active.carried_messages = prompt_refs;
        }
        let at = crate::parity_clock::now_ms();
        let delivered = if let Some(chat_prompt) = active.chat_prompt.as_mut() {
            let prefix =
                crate::prompt::wrap_for_delivery_with_runtime(&self.context, "", cfg, at);
            chat_prompt.prepend_prefix(&prefix);
            chat_prompt.render(&Value::Null)
        } else {
            crate::prompt::wrap_for_delivery_with_runtime(&self.context, "", cfg, at)
        };
        self.execute_admitted(
            active,
            &adapter,
            &delivered,
            timeout,
            cfg,
        )
        .await
    }

    fn begin_ledger_turn(
        &self,
        active: &mut ActiveTurn,
        backend: &str,
        reserved2: bool,
        inbound: Vec<String>,
        dispatch_token: Option<String>,
    ) -> Result<String, LedgerAdmissionError> {
        active.claimed_wake = None;
        active.refusals_recorded.clear();
        active.carried_messages = inbound
            .iter()
            .filter_map(|key| {
                key.rsplit_once("|message:")
                    .map(|(_, id)| serde_json::json!({ "messageId": id }))
            })
            .collect();
        if let Some(ref adm) = active.admission {
            match crate::social_state::validate_admission_now(&self.context, &active.key, Some(adm), 0) {
                crate::social_state::AdmissionVerdict::Valid
                | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
                crate::social_state::AdmissionVerdict::Mismatch(why) => {
                    return Err(LedgerAdmissionError::Cancelled(why.to_string()));
                }
                crate::social_state::AdmissionVerdict::Defer(why) => {
                    return Err(LedgerAdmissionError::Deferred(why));
                }
            }
        }
        #[cfg(test)]
        if let Some(hook) = self
            .after_preliminary_admission_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            hook();
        }
        let _access = crate::social_state::access_admission(&self.context, &active.key)
            .map_err(LedgerAdmissionError::Deferred)?;
        // Policy publication can precede token rotation and the ledger reset. Check
        // the effective grant before recording a hold or initializing a conversation.
        let deadline = active.chat_deadline.unwrap_or_else(|| {
            std::time::Instant::now() + crate::conversation_state::SOCIAL_STATE_GATE_WAIT
        });
        let current = self.context.without_read_retries();
        let raw = current.load_config_document_now(deadline, None)
            .map_err(|_| LedgerAdmissionError::Deferred("会话检查未完成".into()))?;
        let cfg = current.normalized_in_mode(&raw, Some(active.mode))
            .map_err(|_| LedgerAdmissionError::Deferred("会话检查未完成".into()))?;
        if !crate::social_state::participation_admitted(&cfg, active.mode, &active.key) {
            return Err(LedgerAdmissionError::Cancelled("会话已不在服务范围内".into()));
        }
        let expected_resets = active.admission.as_ref().map(|adm| adm.reset_count as usize);
        if let Some(blocking) = crate::turn_ledger::blocking_turn_for(&self.context, &active.key)? {
            use crate::turn_ledger::HeldPublication;
            let stop = active.control.subscribe_cancel();
            let stopped = || *stop.borrow() || active.chat_deadline.is_some_and(|end| std::time::Instant::now() >= end);
            // File and sidecar validation may retry on Windows. Finish it
            // before taking the shared gate and release the gate before close.
            let mut conn = if active.media_generation.is_some() {
                active.media_remaining().map_err(LedgerAdmissionError::Cancelled)?;
                crate::harness::store::try_open_write_connection(&self.context)
                    .map_err(LedgerAdmissionError::Deferred)?
            } else {
                crate::harness::store::open_write_connection(&self.context)?
            };
            let media_gate = if let Some(expected) = active.media_generation.as_ref() {
                active.media_remaining().map_err(LedgerAdmissionError::Cancelled)?;
                let unavailable = |_| LedgerAdmissionError::Deferred("会话检查未完成".into());
                let gate = crate::conversation_state::try_acquire(&self.context).map_err(unavailable)?;
                let current = media_token_snapshot(&self.context.without_read_retries(), &active.key)
                    .map_err(unavailable)?;
                if &current != expected {
                    return Err(LedgerAdmissionError::Cancelled("会话令牌已变化，丢弃旧附件".into()));
                }
                if stopped() {
                    return Err(LedgerAdmissionError::Cancelled("会话已停止或超时".into()));
                }
                Some(gate)
            } else {
                None
            };
            let publication = crate::turn_ledger::record_held_checked(
                &mut conn,
                &active.key,
                &inbound,
                expected_resets,
                media_gate.as_ref().map(|_| &stopped as &dyn Fn() -> bool),
            )
            .map_err(|err| {
                if err == crate::turn_ledger::ADMISSION_RESET_STALE_ERR {
                    LedgerAdmissionError::Cancelled("会话已被重置或授权变更".to_string())
                } else {
                    LedgerAdmissionError::Failed(err)
                }
            })?;
            match publication {
                HeldPublication::Written => {}
                HeldPublication::Deferred(err) => return Err(LedgerAdmissionError::Deferred(err)),
                HeldPublication::Cancelled => return Err(LedgerAdmissionError::Cancelled("会话已停止或超时".into())),
            }
            return Err(LedgerAdmissionError::Held {
                blocking_turn: blocking.id,
                inbound,
            });
        }
        let token = crate::social_state::ensure_or_rotate_admitted(
            &self.context,
            &active.key,
            false,
            active.admission.as_ref(),
            active.media_generation.as_ref(),
        )
        .map_err(|err| match err {
            crate::social_state::SocialError::Conflict(why) => LedgerAdmissionError::Cancelled(why),
            crate::social_state::SocialError::Unavailable(why) => {
                LedgerAdmissionError::Deferred(why)
            }
            other => LedgerAdmissionError::Failed(other.to_string()),
        })?;
        if dispatch_token.is_some_and(|expected| expected != token) {
            return Err(LedgerAdmissionError::Cancelled(
                "queued wake token invalidated".to_string(),
            ));
        }
        #[cfg(test)]
        if let Some(hook) = self
            .before_ledger_begin_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            hook();
        }
        if let Err(reason) = active.media_remaining() {
            return Err(LedgerAdmissionError::Cancelled(reason));
        }
        let epoch = crate::send_outbox::token_epoch(&token);
        let map_begin_err = |err: String| {
            if err == crate::turn_ledger::ADMISSION_RESET_STALE_ERR {
                LedgerAdmissionError::Cancelled("会话已被重置或授权变更".to_string())
            } else {
                LedgerAdmissionError::Failed(err)
            }
        };
        let recorder = if reserved2 {
            crate::turn_ledger::Recorder::begin_reserved2_with_admission(
                &self.context,
                &active.key,
                backend,
                &active.reason,
                &epoch,
                &inbound,
                expected_resets,
            )
            .map_err(map_begin_err)?
        } else {
            crate::turn_ledger::Recorder::begin_with_admission(
                &self.context,
                &active.key,
                backend,
                &active.reason,
                &epoch,
                &inbound,
                None,
                expected_resets,
            )
            .map_err(map_begin_err)?
        };
        active.recorder = Some(recorder);
        active.turn_final = false;
        active.turn_began = crate::turn_ledger::now_ms();
        active.set_turn_token(token.clone());
        Ok(token)
    }

    fn finish_turn(&self, active: &mut ActiveTurn, outcome: &str, reason: &str) -> bool {
        self.finish_attempt(active, outcome, reason, None, true)
    }

    fn finish_attempt(
        &self,
        active: &mut ActiveTurn,
        outcome: &str,
        reason: &str,
        rpc_id: Option<&str>,
        retry: bool,
    ) -> bool {
        if active.turn_final {
            return false;
        }
        let mut budget_sleep = false;
        if let Some(turn) = &active.recorder {
            budget_sleep = outcome == "completed"
                && (crate::social_state::turn_budget_ended(&self.context, &turn.key, &turn.id)
                    || (active.reserved2_budget.is_some()
                        && crate::social_state::turn_wait_limit_reached(
                            &self.context,
                            &turn.key,
                            &turn.id,
                            &active.turn_token,
                        )));
            let reason = if budget_sleep {
                "observationSleep"
            } else {
                reason
            };
            let _ = retry;
            let result = match rpc_id {
                Some(rpc_id) => turn.end_attempt(rpc_id, outcome, reason),
                None => turn.end(outcome, reason),
            };
            if let Err(error) = result {
                eprintln!("[turn] 回合账本写入失败（{outcome}）：{error}；由恢复流程核对");
            } else {
                active.turn_final = true;
            }
        } else {
            active.turn_final = true;
        }
        budget_sleep
    }

    fn rotate_turn_token(&self, active: &mut ActiveTurn) -> Result<(), String> {
        #[cfg(test)]
        let before = self
            .rotation_locked_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        #[cfg(not(test))]
        let before = None;
        let token = active
            .control
            .rotate_epoch(&self.context, &active.key, true, before, None)?;
        active.set_turn_token(token);
        Ok(())
    }

    fn pause_unknown(&self, active: &mut ActiveTurn, reason: &str, detail: &str) {
        if active.chat_deadline.is_some() {
            if let Err(error) = active.control.revoke_epoch(&self.context, &active.key, &active.turn_token) {
                eprintln!("[turn] 暂停附件回合时撤销令牌失败：{error}");
            }
        } else if let Err(error) = self.rotate_turn_token(active) {
            eprintln!("[turn] 暂停回合时换令牌失败：{error}");
        }
        self.record_pause(active, reason, detail);
    }

    fn record_pause(&self, active: &mut ActiveTurn, reason: &str, detail: &str) {
        if let Some(turn) = &active.recorder {
            if let Err(error) = turn.unknown(reason, detail) {
                eprintln!("[turn] 暂停回合写账本失败 ({reason})：{error}");
                return;
            }
        }
        active.turn_final = true;
    }

    fn reconcile_harness_pause(
        &self,
        active: &mut ActiveTurn,
        recorder: &crate::turn_ledger::Recorder,
        reason: &str,
        detail: &str,
    ) {
        if let Ok(Some(row)) = crate::turn_ledger::read_turn(&self.context, &recorder.id) {
            if matches!(row.state, crate::turn_ledger::State::Paused) || !row.state.is_open() {
                active.turn_final = true;
                return;
            }
        }
        self.pause_unknown(active, reason, detail);
    }

    fn paused_unknown_outcome(
        adapter: &'static str,
        recorder_id: String,
        token: String,
        detail: impl Into<String>,
    ) -> TurnOutcome {
        TurnOutcome {
            disposition: TurnDisposition::Paused {
                reason: "send-unresolved".into(),
                detail: detail.into(),
            },
            adapter,
            turn_id: Some(recorder_id),
            admitted_token: Some(token),
            end_kind: None,
        }
    }

    fn finalize_cancellation(
        &self,
        active: &mut ActiveTurn,
        recorder: &crate::turn_ledger::Recorder,
        outcome: &str,
        reason: &str,
    ) {
        let mut persisted = true;
        if let Err(error) = recorder.verified("cancel-requested", reason) {
            eprintln!("[turn] 取消核验写账本失败 ({reason})：{error}");
            persisted = false;
        }
        if let Err(error) = recorder.end_cancellation(outcome, reason) {
            eprintln!("[turn] 取消终态写账本失败 ({outcome}/{reason})：{error}");
            persisted = false;
        }
        if persisted {
            active.turn_final = true;
        }
    }

    fn check_mimic_authority(&self, probe: &TurnProbe, cfg: &Value) -> Result<Value, AuthorityCheckError> {
        let doc = ConversationState::for_runtime(&self.context)
            .read_document()
            .map_err(|(_, e)| AuthorityCheckError::Unavailable(e))?;
        let current_mode = crate::harness::Tools::current_mode(&self.context)
            .map_err(AuthorityCheckError::Unavailable)?;
        let conv_token = doc
            .conversation(&probe.key)
            .and_then(|c| c.token().map(str::to_string));
        if current_mode != Mode::Mimic
            || !crate::social_state::mimic_admitted(cfg, &probe.key)
            || !crate::config::social_v2_enabled(cfg)
            || doc.paused()
            || conv_token.as_deref() != Some(probe.turn_token.as_str())
        {
            return Err(AuthorityCheckError::Revoked(
                "mode, permission or turn generation changed".into(),
            ));
        }
        Ok(doc.into_value())
    }

    fn check_authority_probe(&self, probe: &TurnProbe) -> Result<Value, AuthorityCheckError> {
        let cfg = self
            .context
            .load_config()
            .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
        if probe.mode == Mode::Mimic {
            return self.check_mimic_authority(probe, &cfg);
        }
        let mode = crate::social_state::mode_checked(&self.context)
            .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
        if mode != probe.mode {
            return Err(AuthorityCheckError::Revoked("模式已变化".to_string()));
        }
        if !crate::chat::allowed_in_mode(&cfg, mode, &probe.key) {
            return Err(AuthorityCheckError::Revoked("会话或白名单已变化".to_string()));
        }
        match crate::social_state::token(&self.context, &probe.key) {
            Ok(Some(token))
                if crate::send_outbox::token_epoch(&token) == probe.turn_epoch =>
            {
                Ok(Value::Null)
            }
            Ok(_) => Err(AuthorityCheckError::Revoked(
                "会话令牌已变化（重置、取消或被替代）".to_string(),
            )),
            Err(error) => Err(AuthorityCheckError::Unavailable(error.to_string())),
        }
    }

    fn check_turn_cap_probe(&self, probe: &TurnProbe) -> Result<bool, AuthorityCheckError> {
        let state = self.check_authority_probe(probe)?;
        let now = self.now_ms();
        Ok(probe
            .reserved2_budget
            .is_some_and(|budget| budget.expired_at(now, &state["conversations"][&probe.key])))
    }

    async fn check_authority_status_blocking(
        &self,
        active: &ActiveTurn,
    ) -> Result<Value, AuthorityCheckError> {
        let engine = self.clone();
        let probe = active.probe();
        match tokio::task::spawn_blocking(move || engine.check_authority_probe(&probe)).await {
            Ok(result) => result,
            Err(error) => Err(AuthorityCheckError::Unavailable(format!(
                "authority check join error: {error}"
            ))),
        }
    }

    async fn observed_at_cap_blocking(&self, active: &ActiveTurn, turn: &str) -> bool {
        let context = self.context.clone();
        let key = active.key.clone();
        let budget = active.reserved2_budget;
        let turn = turn.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::social_state::observation_at_cap(&context, &key, &turn, budget)
        })
        .await
        .unwrap_or_else(|error| {
            crate::safe_eprintln!("[wait] observation deadline check failed: {error}");
            false
        })
    }

    async fn check_turn_cap_blocking(
        &self,
        active: &ActiveTurn,
    ) -> Result<bool, AuthorityCheckError> {
        let engine = self.clone();
        let probe = active.probe();
        match tokio::task::spawn_blocking(move || engine.check_turn_cap_probe(&probe)).await {
            Ok(result) => result,
            Err(error) => Err(AuthorityCheckError::Unavailable(format!(
                "authority poll join error: {error}"
            ))),
        }
    }

    fn admission_expired(&self, active: &ActiveTurn) -> bool {
        let now = self.now_ms();
        active.reserved2_budget.is_some_and(|budget| {
            match self.context.read_social_state() {
                Ok(state) => budget.expired_at(now, &state["conversations"][&active.key]),
                Err(_) => now >= budget.deadline,
            }
        })
    }

    fn retire_expired_timeout_before_admission(
        &self,
        key: &str,
        reason: &str,
        token: Option<&str>,
        wake: Option<&(i64, Value)>,
        no_open_turn: bool,
    ) {
        if reason != "timeout" {
            return;
        }
        let Some(token) = token.filter(|t| !t.is_empty()) else {
            return;
        };
        let Some((at, previous)) = wake else {
            return;
        };
        if previous["wakeConfig"]["sleepUntil"].is_string() {
            if let Err(error) = crate::social_state::retire_reserved2_deadline(
                &self.context,
                key,
                token,
                *at,
                previous,
            ) {
                eprintln!("[turn] expired timeout retirement failed: {error}");
                if no_open_turn {
                    let epoch = crate::send_outbox::token_epoch(token);
                    let claim = serde_json::json!({ "version": 1, "at": *at, "previous": previous });
                    let fallback = (|| -> Result<(), String> {
                        let rec = crate::turn_ledger::Recorder::begin_reserved2(
                            &self.context,
                            key,
                            "harness",
                            "timeout",
                            &epoch,
                            &[],
                        )?;
                        rec.wake_claim(&claim)?;
                        if let Err(err) = rec.verified("expired-before-admission", "turnTimeout") {
                            eprintln!(
                                "[turn] expired timeout verified ledger checkpoint failed: {err}"
                            );
                        }
                        rec.end("cancelled", "turnTimeout")
                    })();
                    if let Err(fallback_error) = fallback {
                        eprintln!(
                            "[turn] expired timeout fallback ledger checkpoint failed: {fallback_error}"
                        );
                    }
                }
            }
        }
    }

    fn expire_unadmitted_harness(&self, active: &mut ActiveTurn) -> String {
        active.control.set_route(TurnRoute::ExpiredBeforeAdmission);
        let wake = active.claimed_wake.as_ref().or(active.dispatch_wake.as_ref());
        self.retire_expired_timeout_before_admission(
            &active.key,
            &active.reason,
            Some(active.turn_token.as_str()),
            wake,
            active.recorder.is_none(),
        );
        if let Some(turn) = &active.recorder {
            if let Err(error) = turn.verified("expired-before-admission", "turnTimeout") {
                eprintln!("[turn] expired wake note failed: {error}");
            }
        }
        let repair_turn_id = (active.reason != "timeout")
            .then(|| active.recorder.as_ref().map(|r| r.id.as_str()))
            .flatten();
        if let Err(error) = active.control.revoke_epoch_for_repair(
            &self.context,
            &active.key,
            &active.turn_token,
            repair_turn_id,
        ) {
            eprintln!("[turn] expired wake revocation failed: {error}");
        }
        self.finish_turn(active, "cancelled", "turnTimeout");
        crate::harness::DEADLINE_EXCEEDED.into()
    }

    fn revoke_admitted_turn(&self, active: &ActiveTurn) {
        let repair_turn_id = active.recorder.as_ref().map(|r| r.id.as_str());
        if let Err(error) = active.control.revoke_epoch_for_repair(
            &self.context,
            &active.key,
            &active.turn_token,
            repair_turn_id,
        ) {
            eprintln!("[turn] turn revocation failed: {error}");
        }
    }

    fn alert_backend_failure(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        backend: &str,
        provider: &str,
        model: &str,
        failure: &crate::model_failure::Failure,
        tool_refs: &[Value],
        call: Option<crate::model_failure::RefusalCall<'_>>,
        end_of_turn: bool,
    ) {
        let attribution = if failure.class == "refusal" {
            FailureAttribution::PolicyRefusal {
                summary: failure.summary(),
            }
        } else {
            FailureAttribution::ModelReported {
                summary: failure.summary(),
            }
        };
        if end_of_turn {
            active.last_attribution = Some(attribution);
        }
        if failure.class == "refusal"
            && active
                .refusals_recorded
                .insert((backend.into(), provider.into(), model.into()))
        {
            let mut messages = active.carried_messages.clone();
            crate::model_failure::merge_refs(&mut messages, tool_refs.to_vec());
            let input = crate::model_failure::RefusalInput {
                messages: &messages,
                call,
            };
            crate::model_failure::record_refusal(
                &self.context,
                &active.key,
                backend,
                provider,
                model,
                failure,
                input,
            );
        }
        crate::model_failure::notify(&self.context, cfg, &active.key, backend, provider, model, failure);
    }

    fn turn_has_send_batch(&self, probe: &TurnProbe) -> bool {
        if probe.recorder.is_none() {
            return false;
        }
        let Ok(records) = crate::send_outbox::read_records_waiting(&self.context) else {
            return true;
        };
        records.iter().any(|r| {
            r.get("k").and_then(|v| v.as_str()) == Some("intent")
                && r.get("purpose").and_then(|v| v.as_str()) != Some("ack")
                && r.get("key").and_then(|v| v.as_str()) == Some(probe.key.as_str())
                && r.get("epoch")
                    .and_then(|v| v.as_str())
                    .is_some_and(|e| probe.turn_epochs.iter().any(|x| x == e))
                && r.get("t").and_then(|v| v.as_i64()).unwrap_or(0) >= probe.turn_began
        })
    }

    async fn send_persona_failure_line(
        &self,
        active: &mut ActiveTurn,
        attribution: Option<&FailureAttribution>,
    ) -> bool {
        if active.recorder.is_none()
            || !self.live
            || active.turn_final
            || active.mode == Mode::ClosedAgent
            || active.reason == "wakeReminder"
            || active.silent
            || active.control.is_cancelled()
            || active.media_remaining().is_err()
            || matches!(attribution, Some(FailureAttribution::PolicyRefusal { .. }))
        {
            return false;
        }
        if active.unsubmitted
            && active.mode == Mode::Mimic
            && active.retries_remaining == Some(true)
        {
            return false;
        }
        let engine = self.clone();
        let probe = active.probe();
        let report = tokio::task::spawn_blocking(move || {
            crate::recorded_send::off_worker(|| engine.send_persona_failure_line_probe(&probe))
        })
        .await
        .unwrap_or_else(|err| {
            eprintln!("[turn] persona failure send task failed: {err}");
            crate::chat::SendReport::default()
        });
        if report.unknown {
            self.pause_unknown(
                active,
                "send-unresolved",
                "persona failure line delivery is unverified",
            );
            return true;
        }
        false
    }

    fn send_persona_failure_line_probe(&self, probe: &TurnProbe) -> crate::chat::SendReport {
        let Some(turn) = probe.recorder.as_ref() else {
            return crate::chat::SendReport::default();
        };
        let key = &probe.key;
        let configured_line = || crate::persona::failure_line(&self.context, key);
        let Some(line) = configured_line() else {
            return crate::chat::SendReport::default();
        };
        if self.turn_has_send_batch(probe) {
            return crate::chat::SendReport::default();
        }
        let guard = |stage| {
            let cfg = self.context.load_config().map_err(str::to_string)?;
            if probe.mode == Mode::Mimic {
                if !crate::social_state::mimic_admitted(&cfg, key) {
                    return Err("conversation access changed".into());
                }
                if probe.reserved2_budget.is_some()
                    && self
                        .check_turn_cap_probe(probe)
                        .map_err(AuthorityCheckError::into_message)?
                {
                    return Err("turn budget expired".into());
                }
                crate::console::send_guard(&self.context, &cfg, key, &probe.turn_epoch)
                    .map_err(|(_, reason)| reason)?;
            } else {
                self.check_authority_probe(probe)
                    .map_err(AuthorityCheckError::into_message)?;
                if crate::social_state::silent_blocks_send(&self.context, &cfg, key)
                    .map_err(|error| error.message().to_string())?
                {
                    return Err("silent mode".into());
                }
            }
            let current = crate::turn_ledger::read_turn(&self.context, &turn.id)?
                .ok_or("missing turn ledger entry")?;
            if !current.state.is_open()
                || matches!(current.finalization_claim(), Some(("cancel-requested", _)))
            {
                return Err("turn ended or cancelled".into());
            }
            if configured_line().as_deref() != Some(line.as_str()) {
                return Err("persona failure line changed".into());
            }
            // The durable attempt is itself unresolved until the handoff returns.
            // Test for a different outstanding reply only before our own attempt.
            if stage == crate::chat::SendCheck::BeforeAttempt {
                let records = crate::send_outbox::read_records_waiting(&self.context)?;
                if crate::send_outbox::blocks_persona_failure(
                    &records,
                    key,
                    &probe.turn_epochs,
                    probe.turn_began,
                ) {
                    return Err("conversation already replied or has an unresolved send".into());
                }
            }
            let mut secrets = crate::pipeline::outbound_secrets(&self.context, &cfg);
            if !probe.turn_token.is_empty() && !secrets.contains(&probe.turn_token) {
                secrets.push(probe.turn_token.clone());
            }
            if crate::pipeline::configured_outbound_violation(&cfg, &line, &secrets).is_some() {
                return Err("persona failure line blocked by outbound policy".into());
            }
            probe.check_media_stop()
        };
        crate::chat::send_recorded_with_chain(
            &self.context,
            &self.ob,
            key,
            &probe.turn_epoch,
            crate::send_outbox::PERSONA_FAILURE_SEND,
            &line,
            0,
            &guard,
            || Ok(crate::recorded_send::send_chain()),
        )
    }

    async fn send_chat_text(
        &self,
        active: &ActiveTurn,
        purpose: &str,
        text: &str,
    ) -> crate::chat::SendReport {
        let engine = self.clone();
        let probe = active.probe();
        let purpose = purpose.to_string();
        let text = text.to_string();
        tokio::task::spawn_blocking(move || {
            crate::recorded_send::off_worker(|| engine.send_chat_text_probe(&probe, &purpose, &text))
        })
        .await
        .unwrap_or_else(|err| crate::chat::SendReport {
            error: Some(format!("send worker failed: {err}")),
            ..Default::default()
        })
    }

    fn send_chat_text_probe(
        &self,
        probe: &TurnProbe,
        purpose: &str,
        text: &str,
    ) -> crate::chat::SendReport {
        let key = &probe.key;
        let revoked = std::cell::Cell::new(false);
        let mut report = match self.context.load_config() {
            Ok(cfg) => crate::chat::send_recorded(
                &self.context,
                &self.ob,
                key,
                &probe.turn_epoch,
                purpose,
                text,
                crate::chat::send_delay_ms(&cfg),
                &|| {
                    if let Err(error) = self.check_authority_probe(probe) {
                        revoked.set(!error.is_unavailable());
                        return Err(error.into_message());
                    }
                    probe.check_media_stop().inspect_err(|_| revoked.set(true))
                },
            ),
            Err(error) => crate::chat::SendReport {
                error: Some(error.into()),
                ..Default::default()
            },
        };
        if probe.media_stop.is_some() && report.guard_failure.is_some() && revoked.get() {
            report.guard_failure = Some(crate::chat::GuardFailure::Revoked);
        }
        if let Some(error) = &report.error {
            println!("[chat] {key} 发送未完成：{error}");
        }
        report
    }

    fn log_internal_output(&self, key: &str, text: &str) {
        const MASK_MARKER: &str = "\u{e000}\u{e001}";
        let known = crate::activity::known_session_tokens(&self.context);
        let protected = crate::pipeline::redact_sensitive_text_as(text, &known, MASK_MARKER);
        let rendered = crate::chat::md_to_plain(&protected);
        let rendered = if protected != text {
            rendered.replace(MASK_MARKER, "***")
        } else {
            rendered
        };
        let plain = crate::pipeline::redact_sensitive_text(&rendered, &known);
        if plain.is_empty() || crate::pipeline::is_silent_marker(&plain) {
            return;
        }
        crate::activity::append(
            &self.context,
            &format!(
                "{key} [mimic] 对话端本回合直接输出的这段文本并未外发（仅作内部草稿归档备查）：{}{}",
                crate::activity::slice(&plain, 80),
                if plain.encode_utf16().count() > 80 {
                    "…"
                } else {
                    ""
                }
            ),
        );
    }

    fn log_reply_activity(&self, active: &ActiveTurn, plain: &str) {
        let key = &active.key;
        let safe = crate::activity::mask_session_tokens(
            plain,
            &crate::activity::known_session_tokens(&self.context),
        );
        let plain = safe.as_str();
        let line = format!(
            "{key} agent 回复：{}{}",
            crate::activity::slice(plain, 80),
            if plain.encode_utf16().count() > 80 {
                "…"
            } else {
                ""
            }
        );
        crate::activity::append(&self.context, &line);
    }

    fn alert_blocked_reply(&self, cfg: &Value, key: &str) {
        let guard_cfg = self.context.load_config().unwrap_or_else(|_| cfg.clone());
        if !crate::pipeline::outbound_guard_enabled(&guard_cfg)
            || !crate::settings::INTERCEPT_NOTIFY.switch(&guard_cfg)
        {
            return;
        }
        crate::admin_alert::notify_admin(
            &self.context,
            &guard_cfg,
            "blocked-reply",
            &format!("⚠️ 外发内容触发安全校验（疑似含路径、凭据或会话令牌），已拦截未发。（{key}）"),
        );
        crate::recovery_log::record(
            &self.context,
            crate::run_record::Trigger::Turn,
            crate::run_record::Component::Alert,
            "reply-blocked",
            crate::run_record::Outcome::Skipped,
            &format!("{key}: a reply was stopped by the outbound sentinel"),
        );
    }

    async fn deliver_chat_reply(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        end_kind: &str,
        text: &str,
        send_tool_ok: bool,
    ) -> DeliveryOutcome {
        let key = &active.key.clone();
        if active.silent {
            return DeliveryOutcome::Ok;
        }
        let ctx = self.context.clone();
        let fallback_cfg = cfg.clone();
        let conv_key = key.clone();
        let (reply_cfg, secrets, silent_for_members) =
            match tokio::task::spawn_blocking(move || {
                let reply_cfg = ctx.load_config().unwrap_or(fallback_cfg);
                let mut secrets = crate::pipeline::outbound_secrets(&ctx, &reply_cfg);
                if let Ok(Some(token)) = crate::social_state::token(&ctx, &conv_key) {
                    if !token.is_empty() && !secrets.contains(&token) {
                        secrets.push(token);
                    }
                }
                let silent_for_members = crate::social_state::role_state(&ctx)
                    .ok()
                    .is_some_and(|state| {
                        state.get("mode").and_then(|m| m.as_str()) == Some("silent")
                    })
                    && !crate::chat::is_owner_key(&reply_cfg, &conv_key);
                (reply_cfg, secrets, silent_for_members)
            })
            .await
            {
                Ok(loaded) => loaded,
                Err(err) => {
                    return DeliveryOutcome::Failed(format!("reply check task failed: {err}"));
                }
            };
        let audit = crate::pipeline::outbound_guard_enabled(&reply_cfg)
            && (active.mode != Mode::ClosedAgent || !crate::chat::is_owner_key(&reply_cfg, key));
        match crate::chat::reply_plan_with_audit(end_kind, text, send_tool_ok, &secrets, audit) {
            crate::chat::Reply::Silent(why) => println!("[chat] {key} 不发送（{why}）"),
            crate::chat::Reply::Blocked(why) => {
                let plain = crate::chat::md_to_plain(text);
                let has_token = secrets
                    .iter()
                    .any(|t| !t.is_empty() && plain.contains(t.as_str()));
                crate::activity::append(
                    &self.context,
                    &format!(
                        "{key} 对外发送已被安全规则拦下（含敏感片段{}）",
                        if has_token { "或会话令牌" } else { "" }
                    ),
                );
                let engine = self.clone();
                let alert_cfg = reply_cfg.clone();
                let alert_key = key.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    engine.alert_blocked_reply(&alert_cfg, &alert_key);
                })
                .await;
                println!("[chat] {key} 外发回复未通过安全检查（{why}），已阻断")
            }
            crate::chat::Reply::Stopped => {
                println!("[chat] {key} 回合被中止");
                let report = self.send_chat_text(active, "stopped", "⏹️ 已停止").await;
                return self.chat_delivery_outcome(active, report);
            }
            crate::chat::Reply::Send(plain) => {
                if silent_for_members {
                    crate::activity::append(
                        &self.context,
                        &format!("{key} 处于静默状态，截停在途回复"),
                    );
                    println!("[chat] {key} 处于静默状态，截停在途回复");
                } else {
                    self.log_reply_activity(active, &plain);
                    let purpose = if active.mode == crate::config::Mode::ClosedAgent {
                        "closed-agent"
                    } else {
                        "reply"
                    };
                    let report = self.send_chat_text(active, purpose, &plain).await;
                    return self.chat_delivery_outcome(active, report);
                }
            }
        }
        DeliveryOutcome::Ok
    }

    fn chat_delivery_outcome(&self, active: &mut ActiveTurn, report: crate::chat::SendReport) -> DeliveryOutcome {
        if report.unknown {
            let detail = "reply delivery is unverified";
            self.pause_unknown(active, "send-unresolved", detail);
            return DeliveryOutcome::PausedUnknown(detail.into());
        }
        if report.guard_failure == Some(crate::chat::GuardFailure::Revoked) {
            return DeliveryOutcome::Cancelled(report.error.unwrap_or_else(|| "会话授权已撤回".into()));
        }
        report.error.map_or(DeliveryOutcome::Ok, DeliveryOutcome::Failed)
    }

    fn revoke_media_or_pause(&self, active: &mut ActiveTurn, adapter: &'static str, id: &str) -> Option<TurnOutcome> {
        let Err(error) = active.control.revoke_epoch(&self.context, &active.key, &active.turn_token) else {
            return None;
        };
        eprintln!("[turn] media turn revocation failed: {error}");
        let detail = "media turn revocation is unverified";
        // Do not use an unconditional rotation here. A replacement may already own the session.
        self.record_pause(active, "send-unresolved", detail);
        Some(Self::paused_unknown_outcome(adapter, id.into(), active.turn_token.clone(), detail))
    }

    fn finish_media_stop(&self, active: &mut ActiveTurn, adapter: &'static str, id: String, reason: String) -> TurnOutcome {
        if let Some(paused) = self.revoke_media_or_pause(active, adapter, &id) {
            return paused;
        }
        self.finish_turn(active, "cancelled", &reason);
        TurnOutcome::cancelled(adapter, Some(id), Some(active.turn_token.clone()), reason)
    }

    async fn deliver_reply_outcome(
        &self,
        active: &mut ActiveTurn,
        adapter: &'static str,
        recorder_id: &str,
        cfg: &Value,
        end_kind: &str,
        text: &str,
        send_tool_ok: bool,
    ) -> Option<TurnOutcome> {
        match self
            .deliver_chat_reply(active, cfg, end_kind, text, send_tool_ok)
            .await
        {
            DeliveryOutcome::Ok => None,
            DeliveryOutcome::PausedUnknown(detail) => Some(Self::paused_unknown_outcome(
                adapter,
                recorder_id.to_string(),
                active.turn_token.clone(),
                detail,
            )),
            DeliveryOutcome::Cancelled(reason) => Some(self.finish_media_stop(
                active, adapter, recorder_id.to_string(), reason,
            )),
            DeliveryOutcome::Failed(error) => {
                self.finish_turn(active, "failed", &error);
                Some(TurnOutcome::bridge_failure(
                    adapter,
                    Some(recorder_id.to_string()),
                    Some(active.turn_token.clone()),
                    false,
                    error,
                ))
            }
        }
    }

    async fn execute_admitted(
        &self,
        active: &mut ActiveTurn,
        adapter: &Adapter,
        prompt: &str,
        timeout: Duration,
        #[cfg_attr(not(test), allow(unused_variables))] cfg: &Value,
    ) -> TurnOutcome {
        match adapter {
            Adapter::Harness => {
                let ctx = self.context.clone();
                let fresh = match tokio::task::spawn_blocking(move || ctx.load_config()).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        self.finish_turn(active, "failed", &msg);
                        return TurnOutcome::bridge_failure(
                            adapter.id(),
                            active.turn_id(),
                            Some(active.turn_token.clone()),
                            active.unsubmitted,
                            msg,
                        );
                    }
                    Err(e) => {
                        let msg = format!("harness config worker stopped: {e}");
                        self.finish_turn(active, "failed", &msg);
                        return TurnOutcome::bridge_failure(
                            adapter.id(),
                            active.turn_id(),
                            Some(active.turn_token.clone()),
                            active.unsubmitted,
                            msg,
                        );
                    }
                };
                self.run_harness(active, prompt, timeout, &fresh).await
            }
            #[cfg(test)]
            Adapter::Scripted(script) => {
                self.run_scripted(active, script, prompt, cfg).await
            }
        }
    }

    fn reminder_group_target_uid(&self, key: &str, reason: &str) -> Option<i64> {
        if !key.starts_with("group:") {
            return None;
        }
        let id = reason.strip_prefix(crate::schedule::REMINDER_REASON)?;
        let item = crate::schedule::ScheduleStore::new(&self.context)
            .item(id)
            .ok()
            .flatten()?;
        if item.conversation != key {
            return None;
        }
        item.target_user_id
            .as_deref()?
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&uid| uid > 0)
    }

    async fn run_harness(
        &self,
        active: &mut ActiveTurn,
        prompt: &str,
        timeout: Duration,
        cfg: &Value,
    ) -> TurnOutcome {
        use crate::harness::{Harness, ModelRoute, Status, TurnRequest as HarnessRequest};

        let key = active.key.clone();
        let begun = std::time::Instant::now();
        match self
            .check_turn_cap_blocking(active)
            .await
            .map_err(AuthorityCheckError::into_message)
        {
            Ok(true) => {
                let expired = self.expire_unadmitted_harness(active);
                return TurnOutcome {
                    disposition: TurnDisposition::ExpiredBeforeAdmission,
                    adapter: "harness",
                    turn_id: active.turn_id(),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some(expired),
                };
            }
            Err(err) => {
                self.finish_turn(active, "failed", &err);
                return TurnOutcome::bridge_failure(
                    "harness",
                    active.turn_id(),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    err,
                );
            }
            Ok(false) => {}
        }

        let (route, harness, mut capacity_wait, wake_visuals) = {
            let visuals = (active.mode == Mode::Mimic).then(|| active.control.wake_visuals.clone());
            let context = self.context.clone();
            let config = cfg.clone();
            let conv_key = key.clone();
            let queued = std::time::Instant::now();
            match tokio::task::spawn_blocking(move || {
                let waited = queued.elapsed();
                let route = ModelRoute::for_conversation(&context, &config, &conv_key)?;
                let bound = visuals.and_then(|channel| channel.bind(&context, &conv_key, &route));
                let harness = Harness::open(&context)?;
                Ok::<_, String>((route, harness, waited, bound))
            })
            .await
            {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    self.finish_turn(active, "failed", &e);
                    return TurnOutcome::bridge_failure(
                        "harness",
                        active.turn_id(),
                        Some(active.turn_token.clone()),
                        active.unsubmitted,
                        e,
                    );
                }
                Err(e) => {
                    let msg = format!("harness preparation worker stopped: {e}");
                    self.finish_turn(active, "failed", &msg);
                    return TurnOutcome::bridge_failure(
                        "harness",
                        active.turn_id(),
                        Some(active.turn_token.clone()),
                        active.unsubmitted,
                        msg,
                    );
                }
            }
        };
        let Some(recorder) = active.recorder.clone() else {
            return TurnOutcome::bridge_failure(
                "harness",
                None,
                Some(active.turn_token.clone()),
                active.unsubmitted,
                "harness requires a durable bridge turn".into(),
            );
        };
        let attempt = format!("harness:{}", recorder.id);
        let memory_store = crate::harness::TurnMemoryStore::new();
        let mut delivery = crate::harness::TurnDelivery {
            withheld_visual: active.chat_deadline.is_some() && active.media_parts.is_empty(),
            visuals: active.control.state.lock().unwrap_or_else(|p| p.into_inner()).visuals.take(),
            media_cancel: (active.chat_deadline.is_some() || wake_visuals.is_some()).then(|| active.control.cancel_tx.clone()),
            wake_visuals,
            recorder: Some(recorder.clone()),
            inbound_learning_revision: active.admission.as_ref().and_then(|a| a.learning_revision),
            reserved2_budget: active.reserved2_budget,
            memory_store: Some(memory_store.clone()),
            wake_reason: (active.mode == Mode::Mimic).then(|| active.reason.clone()),
            prompt: Some(
                active
                    .chat_prompt
                    .clone()
                    .map_or(
                        crate::harness::PromptSource::Rendered {
                            snapshot: false,
                            briefing: false,
                            history_slot: None,
                            material_span: None,
                            material_tracked: true,
                            instruction_spans: Vec::new(),
                        },
                        crate::harness::PromptSource::Chat,
                    ),
            ),
            #[cfg(test)]
            cap_clock: self.cap_clock.clone(),
            ..Default::default()
        };

        let recall_status = |path: &her_memory::RecallPath, ns: u64, overrun: bool| {
            serde_json::json!({"path": format!("{path:?}"), "elapsedNs": ns, "overrun": overrun})
        };
        let (prompt, layers) = if active.mode == Mode::Mimic && active.reason != "wakeReminder" {
            let prep = async {
                let wake_started = std::time::Instant::now();
                let (context, config, wake_key, token, reason, prebuilt) = (
                    self.context.without_read_retries(),
                    cfg.clone(),
                    key.clone(),
                    active.turn_token.clone(),
                    active.reason.clone(),
                    prompt.to_owned(),
                );
                let turn = recorder.id.clone();
                let alert_epoch = active.turn_epoch.clone();
                let wake_store = memory_store.clone();
                let prebuilt_identity_line = prebuilt
                    .lines()
                    .find(|line| line.starts_with("【你的身份】"))
                    .map(str::to_string);
                let (wake, record, waited) = crate::briefing::assemble_runtime_wake(
                    crate::briefing::MimicWake {
                        context,
                        cfg: config,
                        key: wake_key,
                        token,
                        turn,
                        alert_epoch,
                        reason,
                        prebuilt,
                        memory_store: wake_store,
                        preview_snapshot: self.use_preview_wake_snapshot,
                    },
                    wake_started,
                )
                .await?;
                capacity_wait += waited;
                active.carried_messages.clear();
                crate::model_failure::merge_refs(
                    &mut active.carried_messages,
                    crate::model_failure::snapshot_refs(&wake.text).unwrap_or_default(),
                );
                let layers = serde_json::json!({
                    "injected": wake.layers.to_json(),
                    "cut": wake.cut.to_json(),
                    "recall": recall_status(&wake.recall_path, wake.wake_elapsed_ns, wake.wake_deadline_exceeded),
                });
                delivery.briefing = record;
                delivery.full_prompt = wake.full_projection();
                delivery.material_fit = Some(wake.material_fit);
                delivery.relationships = wake.relationships;
                delivery.impression_speakers = wake.impression_speakers;
                delivery.relationship_reads = wake.relationship_reads;
                delivery.prompt = Some(crate::harness::PromptSource::Rendered {
                    snapshot: wake.has_snapshot,
                    briefing: true,
                    history_slot: Some(wake.history_slot),
                    material_span: wake.material_span,
                    material_tracked: true,
                    instruction_spans: wake.instruction_spans,
                });
                delivery.self_identity_line = prebuilt_identity_line.or_else(|| {
                    wake.text
                        .lines()
                        .find(|line| line.starts_with("【你的身份】"))
                        .map(str::to_string)
                });
                delivery.recalled = wake.recalled;
                delivery.memory_incarnation = wake.memory_incarnation;
                Ok::<_, crate::briefing::BriefingError>((wake.text, Some(layers)))
            }
            .await;
            match prep {
                Ok(v) => v,
                Err(crate::briefing::BriefingError::IdentityUnavailable(reason)) => {
                    self.finish_turn(active, "cancelled", &reason);
                    return TurnOutcome {
                        disposition: TurnDisposition::Deferred { reason },
                        adapter: "harness",
                        turn_id: Some(recorder.id),
                        admitted_token: Some(active.turn_token.clone()),
                        end_kind: Some("deferred".into()),
                    };
                }
                Err(other) => {
                    let error = other.into_message();
                    if active.unsubmitted && !active.turn_final && self.admission_expired(active) {
                        let _ = self.expire_unadmitted_harness(active);
                        return TurnOutcome {
                            disposition: TurnDisposition::ExpiredBeforeAdmission,
                            adapter: "harness",
                            turn_id: Some(recorder.id),
                            admitted_token: Some(active.turn_token.clone()),
                            end_kind: None,
                        };
                    }
                    self.finish_turn(active, "failed", &error);
                    return TurnOutcome::bridge_failure(
                        "harness",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        active.unsubmitted,
                        error,
                    );
                }
            }
        } else if active.mode == Mode::ChatOnly {
            let mut layers = None;
            let wake_started = std::time::Instant::now();
            let context = self.context.without_read_retries();
            let authorized = matches!(
                crate::harness::profile::Profile::of_conversation(cfg, active.mode, &key),
                Some(
                    crate::harness::profile::Profile::Chat
                        | crate::harness::profile::Profile::OwnerPrivate
                )
            ) && crate::persona::applies(&context)
                && cfg.pointer("/memory/enabled").and_then(Value::as_bool) != Some(false)
                && !key.is_empty()
                && !active.turn_epoch.is_empty();
            if authorized {
                if let Some(mut chat_prompt) = active.chat_prompt.clone() {
                    let config = cfg.clone();
                    let wake_key = key.clone();
                    let generation = active.turn_epoch.clone();
                    let result = crate::briefing::chatonly_recall(
                        context,
                        config,
                        wake_key,
                        generation,
                        chat_prompt.clone(),
                        wake_started,
                    )
                    .await;
                    let outcome = crate::briefing::WakeRecallOutcome::finish_chatonly(
                        &self.context,
                        wake_started,
                        result,
                    );
                    layers = Some(serde_json::json!({
                        "recall": recall_status(&outcome.recall_path, outcome.wake_elapsed_ns, outcome.wake_deadline_exceeded),
                    }));
                    if !outcome.recall_block.is_empty() {
                        delivery.material_fit = Some(outcome.material_fit);
                        chat_prompt.material = outcome.recall_block.clone();
                        delivery.prompt =
                            Some(crate::harness::PromptSource::Chat(chat_prompt.clone()));
                        delivery.recalled = outcome.recalled.clone();
                        delivery.memory_incarnation =
                            outcome.memory_incarnation.clone();
                        delivery.briefing = Some(serde_json::json!({
                            "sid": key,
                            "epoch": active.turn_epoch,
                            "generation": outcome.briefing_generation,
                            "full": false,
                            "chatOnly": true,
                            "persona": outcome.persona,
                            "pending": {
                                "rpcId": recorder.id,
                                "recalled": outcome.recalled,
                                "generation": outcome.briefing_generation,
                                "full": false,
                                "chatOnly": true,
                                "memoryIncarnation": outcome.memory_incarnation,
                            }
                        }));
                    }
                }
            }
            (prompt.to_owned(), layers)
        } else if active.mode == Mode::Mimic {
            delivery.self_identity_line = prompt
                .lines()
                .find(|line| line.starts_with("【你的身份】"))
                .map(str::to_string);
            (
                prompt
                    .lines()
                    .filter(|line| !line.starts_with("【会话令牌】"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                None,
            )
        } else {
            (prompt.to_owned(), None)
        };

        let mut mask_tokens = crate::activity::known_session_tokens(&self.context);
        if !active.turn_token.is_empty() && !mask_tokens.contains(&active.turn_token) {
            mask_tokens.push(active.turn_token.clone());
        }
        let prompt = delivery.transform_prompt(&prompt, |text| {
            crate::activity::mask_session_tokens(text, &mask_tokens)
        });

        let deadline = if let Some(budget) = active.reserved2_budget {
            match self
                .check_turn_cap_blocking(active)
                .await
                .map_err(AuthorityCheckError::into_message)
            {
                Ok(true) => {
                    let _ = self.expire_unadmitted_harness(active);
                    return TurnOutcome {
                        disposition: TurnDisposition::ExpiredBeforeAdmission,
                        adapter: "harness",
                        turn_id: Some(recorder.id),
                        admitted_token: Some(active.turn_token.clone()),
                        end_kind: None,
                    };
                }
                Err(err) => {
                    self.finish_turn(active, "failed", &err);
                    return TurnOutcome::bridge_failure(
                        "harness",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        active.unsubmitted,
                        err,
                    );
                }
                Ok(false) => Duration::from_millis(
                    budget
                        .ceiling
                        .saturating_sub(crate::turn_ledger::now_ms())
                        .max(0) as u64,
                ),
            }
        } else {
            timeout
        };

        let write_learning = if active.journal_bound {
            crate::memory_actions::WriteLearning::Original(delivery.inbound_learning_revision)
        } else {
            crate::memory_actions::WriteLearning::Current
        };
        let tools = match crate::harness::Tools::capture_with_learning(
            &self.context,
            cfg,
            active.mode,
            &key,
            &active.turn_epoch,
            write_learning,
        ) {
            Ok(t) => t
                .with_interactions(self.owner_interactions.clone())
                .with_memory_store(memory_store)
                .with_reminder_target(self.reminder_group_target_uid(&key, &active.reason)),
            Err(e) => {
                self.finish_turn(active, "failed", &e);
                return TurnOutcome::bridge_failure(
                    "harness",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    e,
                );
            }
        };

        let prompt_chars = prompt.chars().count();
        if let Err(e) = recorder.attempt_with_layers(&attempt, "", layers.as_ref()) {
            self.finish_turn(active, "failed", &e);
            return TurnOutcome::bridge_failure(
                "harness",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                active.unsubmitted,
                e,
            );
        }

        let deadline = match active.media_remaining() {
            Ok(Some(remaining)) => remaining,
            Ok(None) => deadline,
            Err(reason) => return self.finish_media_stop(active, "harness", recorder.id, reason),
        };
        // A legacy acquisition can race a scoped primary change. Never commit
        // those normalized bytes if the live selection became a visual route.
        if !active.media_parts.is_empty()
            && (route.routes[0].spec.visual_model() || !active.control.visual.legacy(&self.context, &key))
        {
            active.media_parts.clear();
            delivery.withheld_visual = true;
        }
        let mut turn = match harness.admit_with_delivery(
            HarnessRequest {
                id: recorder.id.clone(),
                conversation: key.clone(),
                generation: active.turn_epoch.clone(),
                prompt,
                media: std::mem::take(&mut active.media_parts),
                profile: match active.mode {
                    Mode::ClosedAgent => active.mode.as_str().to_string(),
                    // Durable harness profiles are independent of the participation mode wire name.
                    Mode::Mimic => crate::harness::MIMIC_PROFILE.into(),
                    Mode::ChatOnly => active.preset_chat.clone(),
                },
                route,
                limits: crate::harness::Limits::from_config(cfg),
                tools,
                deadline,
            },
            delivery,
        ) {
            Ok(t) => t,
            Err(e) => {
                self.finish_turn(active, "failed", &e);
                return TurnOutcome::bridge_failure(
                    "harness",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    e,
                );
            }
        };

        active.unsubmitted = false;
        if let Err(error) = recorder.accepted(&attempt) {
            turn.cancel();
            let _ = turn.wait().await;
            if let Status::Paused { reason, detail } = turn.status() {
                self.reconcile_harness_pause(active, &recorder, &reason, &detail);
            } else {
                self.finish_turn(active, "failed", &error);
            }
            return TurnOutcome::bridge_failure(
                "harness",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                false,
                error,
            );
        }

        let started = std::time::Instant::now();
        if let Some(ack) = active.ack.take().filter(|_| active.media_remaining().is_ok()) {
            let report = self.send_chat_text(active, "ack", &ack).await;
            if report.unknown {
                let detail = "ack delivery is unverified".to_string();
                turn.cancel();
                let _ = turn.wait().await;
                if let Status::Paused { reason, detail } = turn.status() {
                    self.reconcile_harness_pause(active, &recorder, &reason, &detail);
                    return Self::paused_unknown_outcome(
                        "harness",
                        recorder.id,
                        active.turn_token.clone(),
                        detail,
                    );
                }
                self.pause_unknown(active, "send-unresolved", &detail);
                return Self::paused_unknown_outcome(
                    "harness",
                    recorder.id,
                    active.turn_token.clone(),
                    detail,
                );
            }
            if let Some(error) = report.error {
                let detail = format!("ack send failed: {error}");
                turn.cancel();
                let _ = turn.wait().await;
                if let Status::Paused { reason, detail } = turn.status() {
                    self.reconcile_harness_pause(active, &recorder, &reason, &detail);
                    return Self::paused_unknown_outcome(
                        "harness",
                        recorder.id,
                        active.turn_token.clone(),
                        detail,
                    );
                }
                if report.guard_failure == Some(crate::chat::GuardFailure::Revoked) {
                    return self.finish_media_stop(active, "harness", recorder.id, error);
                }
                if active.media_remaining().is_err() {
                    // A definite gateway rejection stays a failure even if Stop raced its receipt.
                    if let Some(paused) = self.revoke_media_or_pause(active, "harness", &recorder.id) {
                        return paused;
                    }
                }
                self.finish_turn(active, "failed", &detail);
                return TurnOutcome::bridge_failure(
                    "harness",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    detail,
                );
            }
        }

        let mut cancel_rx = active.control.subscribe_cancel();
        let mut invalidated = false;
        let mut capped = false;
        let result = if *cancel_rx.borrow() {
            if active.control.cancel_reason().as_deref() == Some("turnTimeout") {
                capped = true;
            }
            turn.cancel();
            turn.wait().await
        } else {
            loop {
                tokio::select! { biased;
                    result = turn.wait() => break result,
                    changed = cancel_rx.changed(), if !*cancel_rx.borrow() => {
                        if changed.is_ok() && *cancel_rx.borrow() {
                            if active.control.cancel_reason().as_deref() == Some("turnTimeout") {
                                capped = true;
                            }
                            turn.cancel();
                            break turn.wait().await;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        #[cfg(test)]
                        {
                            let hook = self
                                .harness_cap_poll_hook
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .take();
                            if let Some(hook) = hook {
                                let (release, wait) = tokio::sync::oneshot::channel();
                                let _ = hook.send(release);
                                let _ = wait.await;
                            }
                        }
                        match self.check_turn_cap_blocking(active).await {
                            Ok(false) => continue,
                            Ok(true) => {
                                if self.observed_at_cap_blocking(active, &recorder.id).await
                                {
                                    turn.mark_observation_sleep();
                                }
                                self.revoke_admitted_turn(active);
                                capped = true;
                            }
                            Err(_) if turn.deadline_revoked() => continue,
                            Err(err) if err.is_unavailable() => {
                                eprintln!(
                                    "[turn] {} authority poll temporarily unavailable: {}",
                                    key,
                                    err.into_message()
                                );
                                continue;
                            }
                            Err(_) => invalidated = true,
                        }
                        turn.cancel();
                        break turn.wait().await;
                    }
                }
            }
        };

        let mut status = turn.status();
        if !capped
            && active.reserved2_budget.is_some()
            && (matches!(status, Status::ObservationSleep)
                || result
                    .as_ref()
                    .is_err_and(|error| error == crate::harness::DEADLINE_EXCEEDED))
        {
            self.revoke_admitted_turn(active);
            capped = true;
        }
        let turn_ms = started.elapsed().as_millis() as i64;
        let settled_cap = match &status {
            Status::ObservationSleep => Some("observationSleep"),
            Status::Failed(_) | Status::Cancelled if capped => {
                status = Status::Failed(crate::harness::DEADLINE_EXCEEDED.into());
                Some("turnTimeout")
            }
            _ => None,
        };

        let model = turn.model();
        let mut facts = Facts::of_harness(
            &status,
            invalidated,
            attempt,
            format!("openai/{model}"),
            prompt_chars,
            turn_ms,
            begun.elapsed().as_millis() as i64,
        );
        facts.segments = turn.timing(begun, capacity_wait);
        self.record_facts(&key, Some(&recorder.id), &facts);

        let result = if let Some(reason) = settled_cap {
            let observation = reason == "observationSleep";
            let outcome = if observation {
                "completed"
            } else {
                "cancelled"
            };
            self.finalize_cancellation(active, &recorder, outcome, reason);
            if observation {
                return TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep: true,
                        chars: 0,
                    },
                    adapter: "harness",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("completed".into()),
                };
            }
            return TurnOutcome::cancelled(
                "harness",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                crate::harness::DEADLINE_EXCEEDED.to_owned(),
            );
        } else {
            result
        };

        match &status {
            Status::Paused { reason, detail } => {
                let (reason, detail) = (reason.clone(), detail.clone());
                self.reconcile_harness_pause(active, &recorder, &reason, &detail);
                return TurnOutcome {
                    disposition: TurnDisposition::Paused { reason, detail },
                    adapter: "harness",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: None,
                };
            }
            Status::Cancelled => {
                self.finish_turn(active, "cancelled", "harness turn cancelled");
            }
            _ => {}
        }

        let model_end = matches!(&result, Err(error) if error.starts_with("model/backend "));
        let failures = turn.route_failures();
        let count = failures.len();
        for (index, failure) in failures.iter().enumerate() {
            if self.context.shadow.is_none() {
                println!(
                    "[failover] {key} harness route {} failed ({})",
                    failure.route, failure.summary
                );
            }
            let classified = crate::model_failure::Failure::classify("", &failure.summary);
            let call = crate::model_failure::RefusalCall {
                turn_id: &recorder.id,
                index: Some(failure.model_call),
                rpc_id: None,
            };
            self.alert_backend_failure(
                active,
                cfg,
                "harness",
                "openai",
                &failure.model,
                &classified,
                &failure.message_refs,
                Some(call),
                model_end && index + 1 == count,
            );
        }
        if count > 0 {
            crate::harness::route_health::alert_if_owed(&self.context, cfg, &key);
        }
        if matches!(&status, Status::Failed(_))
            && turn.route_chain_exhausted()
            && !capped
            && !invalidated
        {
            let attr = active.last_attribution.clone();
            if self.send_persona_failure_line(active, attr.as_ref()).await {
                return Self::paused_unknown_outcome(
                    "harness",
                    recorder.id,
                    active.turn_token.clone(),
                    "persona failure line delivery is unverified",
                );
            }
        }

        let text = match result {
            Ok(text) => text,
            Err(error) => {
                active.owner_interaction_closed = turn.owner_interaction_closed();
                if error == crate::harness::DEADLINE_EXCEEDED && !active.owner_interaction_closed {
                    let classified = crate::model_failure::Failure::classify("", &error);
                    self.alert_backend_failure(
                        active,
                        cfg,
                        "harness",
                        "openai",
                        &model,
                        &classified,
                        &[],
                        None,
                        true,
                    );
                }
                if (invalidated && !turn.deadline_revoked())
                    || matches!(status, Status::Cancelled)
                    || crate::pipeline::is_cancellation_error(&error)
                {
                    let reason = if invalidated {
                        "mode, permission or turn generation changed".to_string()
                    } else {
                        error
                    };
                    self.finish_turn(active, "cancelled", &reason);
                    return TurnOutcome::cancelled(
                        "harness",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        reason,
                    );
                }
                // A failed provider may have finished before Stop reached a later
                // acknowledgement or failure line. Keep the original failure and receipt.
                if active.media_remaining().is_err() {
                    if let Some(paused) = self.revoke_media_or_pause(active, "harness", &recorder.id) {
                        return paused;
                    }
                }
                self.finish_turn(active, "failed", &error);
                let attribution = active.last_attribution.take().unwrap_or(
                    FailureAttribution::BridgeFailure { message: error },
                );
                return TurnOutcome {
                    disposition: TurnDisposition::Failed {
                        attribution,
                        unsubmitted: active.unsubmitted,
                        owner_interaction_closed: active.owner_interaction_closed,
                    },
                    adapter: "harness",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: facts.end_kind,
                };
            }
        };

        // A completed model cannot be cancelled retroactively. Stop during the ACK
        // still fences delivery of its answer, without changing the ACK receipt.
        if let Err(reason) = active.media_remaining() {
            return self.finish_media_stop(active, "harness", recorder.id, reason);
        }
        if !capped {
            match self.check_authority_status_blocking(active).await {
                Ok(_) => {}
                Err(AuthorityCheckError::Unavailable(err)) => {
                    eprintln!("[turn] {key} post-answer authority state unavailable: {err}");
                    self.finish_turn(active, "failed", &err);
                    return TurnOutcome::bridge_failure(
                        "harness",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        err,
                    );
                }
                Err(AuthorityCheckError::Revoked(err)) => {
                    self.finish_turn(active, "cancelled", &err);
                    return TurnOutcome::cancelled(
                        "harness",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        err,
                    );
                }
            }
        }

        let sent_tool_reply = turn.sent_tool_reply();
        if active.mode == Mode::Mimic {
            let trimmed = text.trim();
            let n = trimmed.chars().count();
            let preview = crate::pipeline::internal_output_preview(&self.context, trimmed);
            if crate::social_state::mode_checked(&self.context) == Ok(Mode::Mimic) {
                self.log_internal_output(&key, trimmed);
            }
            let before_reply = last_ai_reply_at(&self.context, &key);
            if self.context.shadow.is_none() {
                println!(
                    "[pipeline] {key}：harness 回合结束（输出 {n} 字，{}）｜{preview}",
                    if before_reply > 0 && sent_tool_reply {
                        "模型自己发过"
                    } else {
                        "模型选择不说"
                    }
                );
            }
            let observation_sleep = self.finish_turn(active, "completed", "ok");
            return TurnOutcome {
                disposition: TurnDisposition::Completed {
                    observation_sleep,
                    chars: n,
                },
                adapter: "harness",
                turn_id: Some(recorder.id),
                admitted_token: Some(active.turn_token.clone()),
                end_kind: Some("completed".into()),
            };
        }

        if let Some(outcome) = self
            .deliver_reply_outcome(active, "harness", &recorder.id, cfg, "completed", &text, sent_tool_reply)
            .await
        {
            return outcome;
        }
        let observation_sleep = self.finish_turn(active, "completed", "ok");
        TurnOutcome {
            disposition: TurnDisposition::Completed {
                observation_sleep,
                chars: text.trim().chars().count(),
            },
            adapter: "harness",
            turn_id: Some(recorder.id),
            admitted_token: Some(active.turn_token.clone()),
            end_kind: Some("completed".into()),
        }
    }

    #[cfg(test)]
    async fn run_scripted(
        &self,
        active: &mut ActiveTurn,
        script: &Script,
        prompt: &str,
        cfg: &Value,
    ) -> TurnOutcome {
        let Some(recorder) = active.recorder.clone() else {
            return TurnOutcome::bridge_failure(
                "scripted",
                None,
                Some(active.turn_token.clone()),
                active.unsubmitted,
                "the scripted adapter requires a durable bridge turn".into(),
            );
        };
        let begun = std::time::Instant::now();
        let turn = script.next_turn();
        let attempt = format!("scripted:{}", recorder.id);
        if !turn.unsubmitted {
            if let Err(err) = recorder.attempt(&attempt, "") {
                self.finish_turn(active, "failed", &err);
                return TurnOutcome::bridge_failure(
                    "scripted",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    err,
                );
            }
            active.unsubmitted = false;
            if let Err(err) = recorder.accepted(&attempt) {
                self.finish_turn(active, "failed", &err);
                return TurnOutcome::bridge_failure(
                    "scripted",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    err,
                );
            }
            if let Err(err) = recorder.started() {
                self.finish_turn(active, "failed", &err);
                return TurnOutcome::bridge_failure(
                    "scripted",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    err,
                );
            }
        }
        script
            .seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((active.key.clone(), prompt.to_string()));
        if !active.control.is_cancelled() {
            if let Some(ack) = active.ack.take() {
                let report = self.send_chat_text(active, "ack", &ack).await;
                if report.unknown {
                    let detail = "ack delivery is unverified".to_string();
                    self.pause_unknown(active, "send-unresolved", &detail);
                    return Self::paused_unknown_outcome(
                        "scripted",
                        recorder.id,
                        active.turn_token.clone(),
                        detail,
                    );
                }
                if let Some(error) = report.error {
                    let detail = format!("ack send failed: {error}");
                    self.finish_turn(active, "failed", &detail);
                    return TurnOutcome::bridge_failure(
                        "scripted",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        detail,
                    );
                }
            }
            if let Some(tx_slot) = &turn.started_tx {
                if let Some(tx) = tx_slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = tx.send(());
                }
            }
        }

        let mut cancel_rx = active.control.subscribe_cancel();
        let mut invalidated = false;
        let mut capped = *cancel_rx.borrow()
            && active.control.cancel_reason().as_deref() == Some("turnTimeout");
        let mut cancelled_externally = *cancel_rx.borrow() && !capped;
        let work = async {
            if !turn.delay.is_zero() {
                tokio::time::sleep(turn.delay).await;
            }
            if let Some(notify) = &turn.release_rx {
                notify.notified().await;
            }
        };
        tokio::pin!(work);
        let started = std::time::Instant::now();
        if !cancelled_externally {
            loop {
                tokio::select! { biased;
                    _ = &mut work => break,
                    changed = cancel_rx.changed(), if !*cancel_rx.borrow() => {
                        if changed.is_ok() && *cancel_rx.borrow() {
                            if active.control.cancel_reason().as_deref() == Some("turnTimeout") {
                                capped = true;
                            } else {
                                cancelled_externally = true;
                            }
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(25)) => {
                        match self.check_turn_cap_blocking(active).await {
                            Ok(false) => continue,
                            Ok(true) => {
                                self.revoke_admitted_turn(active);
                                capped = true;
                                break;
                            }
                            Err(err) if err.is_unavailable() => {
                                eprintln!(
                                    "[turn] {} scripted authority poll temporarily unavailable: {}",
                                    active.key,
                                    err.into_message()
                                );
                                continue;
                            }
                            Err(_) => {
                                invalidated = true;
                                break;
                            }
                        }
                    }
                }
            }
        }

        let count = turn.route_failures.len();
        let is_fail = matches!(turn.result, ScriptResult::Fail { .. });
        for (index, failure) in turn.route_failures.iter().enumerate() {
            let classified = crate::model_failure::Failure::classify("", &failure.summary);
            let call = crate::model_failure::RefusalCall {
                turn_id: &recorder.id,
                index: Some(failure.model_call),
                rpc_id: failure.rpc_id.as_deref(),
            };
            let backend = if failure.route.is_empty() {
                "scripted"
            } else {
                failure.route.as_str()
            };
            self.alert_backend_failure(
                active,
                cfg,
                backend,
                &failure.provider,
                &failure.model,
                &classified,
                &failure.message_refs,
                Some(call),
                is_fail && index + 1 == count,
            );
        }

        let prompt_chars = prompt.chars().count();
        let turn_ms = started.elapsed().as_millis() as i64;
        let total_ms = begun.elapsed().as_millis() as i64;

        if capped || invalidated || cancelled_externally {
            let observation = capped
                && (matches!(turn.result, ScriptResult::ObservationSleep)
                    || self.observed_at_cap_blocking(active, &recorder.id).await);
            if observation {
                let facts = Facts {
                    ok: true,
                    end_kind: Some("completed".into()),
                    cancel_reason: None,
                    attempt,
                    model: Some(turn.model),
                    attempts: 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms,
                    total_ms,
                };
                self.record_facts(&active.key, Some(&recorder.id), &facts);
                self.finalize_cancellation(active, &recorder, "completed", "observationSleep");
                return TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep: true,
                        chars: 0,
                    },
                    adapter: "scripted",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("completed".into()),
                };
            }
            let cancel_reason = if capped {
                "harnessDeadline"
            } else if invalidated {
                "turnInvalidated"
            } else {
                "harnessCancelled"
            };
            let facts = Facts {
                ok: false,
                end_kind: if capped {
                    None
                } else {
                    Some("cancelled".into())
                },
                cancel_reason: Some(cancel_reason),
                attempt,
                model: Some(turn.model),
                attempts: 1,
                prompt_chars,
                segments: Vec::new(),
                turn_ms,
                total_ms,
            };
            self.record_facts(&active.key, Some(&recorder.id), &facts);
            let reason = if capped {
                "turnTimeout".to_string()
            } else if invalidated {
                "mode, permission or turn generation changed".to_string()
            } else {
                active
                    .control
                    .cancel_reason()
                    .unwrap_or_else(|| "cancelled".into())
            };
            self.finalize_cancellation(active, &recorder, "cancelled", &reason);
            return TurnOutcome::cancelled(
                "scripted",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                reason,
            );
        }

        match turn.result {
            ScriptResult::ObservationSleep => {
                let facts = Facts {
                    ok: true,
                    end_kind: Some("completed".into()),
                    cancel_reason: None,
                    attempt,
                    model: Some(turn.model),
                    attempts: 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms,
                    total_ms,
                };
                self.record_facts(&active.key, Some(&recorder.id), &facts);
                self.finalize_cancellation(active, &recorder, "completed", "observationSleep");
                TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep: true,
                        chars: 0,
                    },
                    adapter: "scripted",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("completed".into()),
                }
            }
            ScriptResult::Paused { reason, detail } => {
                let facts = Facts {
                    ok: false,
                    end_kind: None,
                    cancel_reason: None,
                    attempt,
                    model: Some(turn.model),
                    attempts: 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms,
                    total_ms,
                };
                self.record_facts(&active.key, Some(&recorder.id), &facts);
                self.pause_unknown(active, &reason, &detail);
                TurnOutcome {
                    disposition: TurnDisposition::Paused { reason, detail },
                    adapter: "scripted",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: None,
                }
            }
            ScriptResult::Fail {
                message,
                route_chain_exhausted,
            } => {
                let facts = Facts {
                    ok: false,
                    end_kind: Some("error".into()),
                    cancel_reason: None,
                    attempt,
                    model: Some(turn.model.clone()),
                    attempts: 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms,
                    total_ms,
                };
                self.record_facts(&active.key, Some(&recorder.id), &facts);
                let attribution = if message == ADMISSION_CHANGED {
                    FailureAttribution::AdmissionChanged
                } else {
                    let classified = crate::model_failure::Failure::classify("", &message);
                    if let Some(attr) = active.last_attribution.clone() {
                        if route_chain_exhausted
                            && self.send_persona_failure_line(active, Some(&attr)).await
                        {
                            return Self::paused_unknown_outcome(
                                "scripted",
                                recorder.id,
                                active.turn_token.clone(),
                                "persona failure line delivery is unverified",
                            );
                        }
                        attr
                    } else if message.starts_with("model/backend ")
                        || classified.class != "backend"
                        || route_chain_exhausted
                    {
                        self.alert_backend_failure(
                            active,
                            cfg,
                            "scripted",
                            "scripted",
                            &turn.model,
                            &classified,
                            &[],
                            Some(crate::model_failure::RefusalCall {
                                turn_id: &recorder.id,
                                index: Some(1),
                                rpc_id: None,
                            }),
                            true,
                        );
                        let attr = active.last_attribution.clone().unwrap();
                        if route_chain_exhausted
                            && self.send_persona_failure_line(active, Some(&attr)).await
                        {
                            return Self::paused_unknown_outcome(
                                "scripted",
                                recorder.id,
                                active.turn_token.clone(),
                                "persona failure line delivery is unverified",
                            );
                        }
                        attr
                    } else {
                        FailureAttribution::BridgeFailure {
                            message: message.clone(),
                        }
                    }
                };
                self.finish_turn(active, "failed", &message);
                TurnOutcome {
                    disposition: TurnDisposition::Failed {
                        attribution,
                        unsubmitted: active.unsubmitted,
                        owner_interaction_closed: false,
                    },
                    adapter: "scripted",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("error".into()),
                }
            }
            ScriptResult::Answer {
                text,
                end_kind,
                send_tool_ok,
            } => {
                let facts = Facts {
                    ok: true,
                    end_kind: Some(end_kind.into()),
                    cancel_reason: None,
                    attempt,
                    model: Some(turn.model),
                    attempts: 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms,
                    total_ms,
                };
                self.record_facts(&active.key, Some(&recorder.id), &facts);
                if active.mode == Mode::Mimic {
                    let trimmed = text.trim();
                    if crate::social_state::mode_checked(&self.context) == Ok(Mode::Mimic) {
                        self.log_internal_output(&active.key, trimmed);
                    }
                    let observation_sleep = self.finish_turn(active, "completed", "ok");
                    return TurnOutcome {
                        disposition: TurnDisposition::Completed {
                            observation_sleep,
                            chars: trimmed.chars().count(),
                        },
                        adapter: "scripted",
                        turn_id: Some(recorder.id),
                        admitted_token: Some(active.turn_token.clone()),
                        end_kind: Some(end_kind.into()),
                    };
                }
                if let Some(outcome) = self
                    .deliver_reply_outcome(active, "scripted", &recorder.id, cfg, end_kind, &text, send_tool_ok)
                    .await
                {
                    return outcome;
                }
                let observation_sleep = self.finish_turn(active, "completed", "ok");
                TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep,
                        chars: text.trim().chars().count(),
                    },
                    adapter: "scripted",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some(end_kind.into()),
                }
            }
        }
    }
}

const RESERVED2_CAP_BEFORE_ADMISSION: &str = "mimic wake reached turnTimeout before admission";

enum LedgerAdmissionError {
    Failed(String),
    Deferred(String),
    Held {
        blocking_turn: String,
        inbound: Vec<String>,
    },
    Cancelled(String),
}

impl From<String> for LedgerAdmissionError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

enum AuthorityCheckError {
    Revoked(String),
    Unavailable(String),
}

impl AuthorityCheckError {
    fn into_message(self) -> String {
        match self {
            Self::Revoked(msg) | Self::Unavailable(msg) => msg,
        }
    }

    fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

#[derive(Debug)]
enum DeliveryOutcome {
    Ok,
    PausedUnknown(String),
    Cancelled(String),
    Failed(String),
}

#[derive(Clone)]
struct TurnProbe {
    media_stop: Option<(std::time::Instant, watch::Receiver<bool>)>,
    key: String,
    mode: Mode,
    turn_began: i64,
    turn_token: String,
    turn_epoch: String,
    turn_epochs: Vec<String>,
    reserved2_budget: Option<Reserved2Budget>,
    recorder: Option<crate::turn_ledger::Recorder>,
}

impl TurnProbe {
    fn check_media_stop(&self) -> Result<(), String> {
        if self.media_stop.as_ref().is_some_and(|(end, stop)| {
            *stop.borrow() || std::time::Instant::now() >= *end
        }) {
            return Err("会话已停止或超时".into());
        }
        Ok(())
    }
}

struct ActiveTurn {
    key: String,
    mode: Mode,
    reason: String,
    silent: bool,
    preset_chat: String,
    recorder: Option<crate::turn_ledger::Recorder>,
    turn_final: bool,
    turn_began: i64,
    turn_token: String,
    turn_epoch: String,
    turn_epochs: Vec<String>,
    unsubmitted: bool,
    reserved2_budget: Option<Reserved2Budget>,
    dispatch_wake: Option<(i64, Value)>,
    claimed_wake: Option<(i64, Value)>,
    dispatch_deadline: Option<i64>,
    retries_remaining: Option<bool>,
    carried_messages: Vec<Value>,
    refusals_recorded: HashSet<(String, String, String)>,
    owner_interaction_closed: bool,
    last_attribution: Option<FailureAttribution>,
    ack: Option<String>,
    media_parts: Vec<Value>,
    chat_deadline: Option<std::time::Instant>,
    media_generation: Option<Option<String>>,
    chat_prompt: Option<crate::chat::Prompt>,
    admission: Option<crate::social_state::Admission>,
    journal_bound: bool,
    control: TurnControl,
}

impl ActiveTurn {
    fn new(
        key: &str,
        reason: &str,
        cfg: &Value,
        payload: &TurnPayload,
        control: TurnControl,
    ) -> Self {
        let mode = match payload {
            TurnPayload::Chat { mode, .. } => *mode,
            TurnPayload::Reserved2 { .. } => Mode::Mimic,
        };
        Self {
            key: key.to_string(),
            mode,
            reason: reason.to_string(),
            silent: false,
            preset_chat: crate::chat::chat_preset(cfg),
            recorder: None,
            turn_final: true,
            turn_began: 0,
            turn_token: String::new(),
            turn_epoch: String::new(),
            turn_epochs: Vec::new(),
            unsubmitted: true,
            reserved2_budget: None,
            dispatch_wake: None,
            claimed_wake: None,
            dispatch_deadline: None,
            retries_remaining: None,
            carried_messages: Vec::new(),
            refusals_recorded: HashSet::new(),
            owner_interaction_closed: false,
            last_attribution: None,
            ack: None,
            media_parts: Vec::new(),
            chat_deadline: None,
            media_generation: None,
            chat_prompt: None,
            admission: None,
            journal_bound: false,
            control,
        }
    }

    fn media_remaining(&self) -> Result<Option<Duration>, String> {
        let Some(end) = self.chat_deadline else {
            return Ok(None);
        };
        if let Some(reason) = self.control.cancel_reason() {
            return Err(reason);
        }
        let remaining = end.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err("turnTimeout".to_string());
        }
        Ok(Some(remaining))
    }

    fn turn_id(&self) -> Option<String> {
        self.recorder.as_ref().map(|r| r.id.clone())
    }

    fn set_turn_token(&mut self, token: String) {
        self.turn_epoch = crate::send_outbox::token_epoch(&token);
        self.turn_epochs.push(self.turn_epoch.clone());
        self.turn_token = token;
        if let Some(turn) = &self.recorder {
            let _ = turn.epoch(&self.turn_epoch);
        }
    }

    fn probe(&self) -> TurnProbe {
        TurnProbe {
            key: self.key.clone(),
            mode: self.mode,
            turn_began: self.turn_began,
            turn_token: self.turn_token.clone(),
            turn_epoch: self.turn_epoch.clone(),
            turn_epochs: self.turn_epochs.clone(),
            reserved2_budget: self.reserved2_budget,
            recorder: self.recorder.clone(),
            media_stop: self.chat_deadline.map(|end| (end, self.control.subscribe_cancel())),
        }
    }
}

impl TurnOutcome {
    fn admission_failed(adapter: &'static str, attribution: FailureAttribution) -> Self {
        Self {
            disposition: TurnDisposition::Failed {
                attribution,
                unsubmitted: true,
                owner_interaction_closed: false,
            },
            adapter,
            turn_id: None,
            admitted_token: None,
            end_kind: None,
        }
    }

    pub(crate) fn cancelled(
        adapter: &'static str,
        turn_id: Option<String>,
        admitted_token: Option<String>,
        reason: String,
    ) -> Self {
        Self {
            disposition: TurnDisposition::Cancelled { reason },
            adapter,
            turn_id,
            admitted_token,
            end_kind: Some("cancelled".into()),
        }
    }

    fn bridge_failure(
        adapter: &'static str,
        turn_id: Option<String>,
        admitted_token: Option<String>,
        unsubmitted: bool,
        message: String,
    ) -> Self {
        Self {
            disposition: TurnDisposition::Failed {
                attribution: FailureAttribution::BridgeFailure { message },
                unsubmitted,
                owner_interaction_closed: false,
            },
            adapter,
            turn_id,
            admitted_token,
            end_kind: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_ok(chars: usize) -> Self {
        Self {
            disposition: TurnDisposition::Completed {
                observation_sleep: false,
                chars,
            },
            adapter: "harness",
            turn_id: None,
            admitted_token: None,
            end_kind: Some("completed".into()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_err(message: impl Into<String>, unsubmitted: bool) -> Self {
        Self::bridge_failure("harness", None, None, unsubmitted, message.into())
    }

    #[cfg(test)]
    pub(crate) fn test_cancelled(reason: impl Into<String>) -> Self {
        Self::cancelled("harness", None, None, reason.into())
    }
}

fn last_ai_reply_at(context: &RuntimeContext, key: &str) -> i64 {
    ConversationState::for_runtime(context)
        .read_optional_document()
        .ok()
        .and_then(|doc| doc.conversation(key))
        .map(|conv| conv.wake_lifecycle().last_ai_reply_at())
        .unwrap_or(0)
}

/// What one admitted turn reported when it ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Facts {
    /// The turn ended without an engine, model or cancellation failure.
    pub ok: bool,
    /// `completed`, `error`, `aborted`, `cancelled` or `command`; `None` when no end was observed.
    pub end_kind: Option<String>,
    /// Why the turn was cancelled (`docs/agents/sessions-recovery.md`); `None` when it was not.
    pub cancel_reason: Option<&'static str>,
    /// The ledger attempt id of the turn's last submission (`attemptRpcId`).
    pub attempt: String,
    /// `provider/model` that ran the turn.
    pub model: Option<String>,
    /// Ledger attempts of the turn.
    pub attempts: usize,
    pub prompt_chars: usize,
    /// Engine-specific phases in milliseconds, in record order (DSH: `cliMs`, `sessMs`,
    /// `modelMs`, `openMs`, `acceptMs`).
    pub segments: Vec<(&'static str, i64)>,
    /// Milliseconds the model worked on the turn.
    pub turn_ms: i64,
    /// Milliseconds of the whole adapter run.
    pub total_ms: i64,
}

impl Facts {
    /// The facts of a harness turn that ended with `status`. `invalidated`: the pipeline cancelled
    /// it because the conversation's mode, permission or token changed. Harness-native cancel
    /// reasons: `harnessCancelled` (its generation was revoked or reset) and `harnessDeadline`
    /// (the turn budget ran out).
    pub(crate) fn of_harness(
        status: &crate::harness::Status,
        invalidated: bool,
        attempt: String,
        model: String,
        prompt_chars: usize,
        turn_ms: i64,
        total_ms: i64,
    ) -> Self {
        use crate::harness::Status;
        let (end_kind, cancel_reason) = match status {
            Status::Completed(_) | Status::ObservationSleep => (Some("completed"), None),
            Status::Cancelled if invalidated => (Some("cancelled"), Some("turnInvalidated")),
            Status::Cancelled => (Some("cancelled"), Some("harnessCancelled")),
            Status::Failed(reason) if reason == crate::harness::DEADLINE_EXCEEDED => {
                (None, Some("harnessDeadline"))
            }
            Status::Failed(_) => (Some("error"), None),
            Status::Running | Status::Paused { .. } => (None, None),
        };
        Self {
            ok: matches!(status, Status::Completed(_) | Status::ObservationSleep),
            end_kind: end_kind.map(str::to_string),
            cancel_reason,
            attempt,
            model: Some(model),
            attempts: 1,
            prompt_chars,
            segments: Vec::new(),
            turn_ms,
            total_ms,
        }
    }

    /// The `logs/turn-timing.jsonl` record of these facts. `turn` is the bridge turn id (none
    /// without a ledger turn). Field order is the record's: segments sit before `turnMs`.
    pub(crate) fn timing_record(&self, key: &str, turn: Option<&str>, ts: i64) -> Value {
        let mut record = serde_json::json!({
            "ts": ts, "key": key, "ok": self.ok, "endKind": self.end_kind,
            "cancelled": self.cancel_reason.is_some(), "cancelReason": self.cancel_reason,
            "turnId": turn, "attemptRpcId": self.attempt, "model": self.model,
            "attempts": self.attempts, "promptChars": self.prompt_chars,
        });
        for (name, ms) in &self.segments {
            record[*name] = serde_json::json!(ms);
        }
        record["turnMs"] = serde_json::json!(self.turn_ms);
        record["totalMs"] = serde_json::json!(self.total_ms);
        record
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct ScriptRouteFailure {
    pub route: String,
    pub model: String,
    pub provider: String,
    pub summary: String,
    pub model_call: usize,
    pub message_refs: Vec<Value>,
    pub rpc_id: Option<String>,
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) enum ScriptResult {
    Answer {
        text: String,
        end_kind: &'static str,
        send_tool_ok: bool,
    },
    Fail {
        message: String,
        route_chain_exhausted: bool,
    },
    Paused {
        reason: String,
        detail: String,
    },
    ObservationSleep,
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct ScriptTurn {
    pub unsubmitted: bool,
    pub delay: Duration,
    pub started_tx: Option<Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>>,
    pub release_rx: Option<Arc<tokio::sync::Notify>>,
    pub route_failures: Vec<ScriptRouteFailure>,
    pub result: ScriptResult,
    pub model: String,
}

#[cfg(test)]
impl Default for ScriptTurn {
    fn default() -> Self {
        Self {
            unsubmitted: false,
            delay: Duration::ZERO,
            started_tx: None,
            release_rx: None,
            route_failures: Vec::new(),
            result: ScriptResult::Answer {
                text: "[SILENT]".into(),
                end_kind: "completed",
                send_tool_ok: false,
            },
            model: "scripted/fixture".into(),
        }
    }
}

#[cfg(test)]
impl ScriptTurn {
    pub(crate) fn answering(text: &str) -> Self {
        Self {
            result: ScriptResult::Answer {
                text: text.to_string(),
                end_kind: "completed",
                send_tool_ok: false,
            },
            ..Default::default()
        }
    }

    pub(crate) fn failing(message: &str, route_chain_exhausted: bool) -> Self {
        Self {
            result: ScriptResult::Fail {
                message: message.to_string(),
                route_chain_exhausted,
            },
            ..Default::default()
        }
    }

    pub(crate) fn paused(reason: &str, detail: &str) -> Self {
        Self {
            result: ScriptResult::Paused {
                reason: reason.to_string(),
                detail: detail.to_string(),
            },
            ..Default::default()
        }
    }
}

/// The scripted test adapter: supports single-turn and multi-turn sequences, async cancellation
/// and deadline observation, structured route/refusal provenance emission, and paused/unsubmitted
/// outcomes without contacting any live model.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct Script {
    /// (conversation, prompt) of each turn it ran.
    pub seen: Arc<Mutex<Vec<(String, String)>>>,
    turns: Arc<Mutex<VecDeque<ScriptTurn>>>,
    repeat: Option<ScriptTurn>,
}

#[cfg(test)]
impl Script {
    pub(crate) fn answering(text: &str) -> Self {
        let turn = ScriptTurn::answering(text);
        Self {
            seen: Default::default(),
            turns: Arc::new(Mutex::new(VecDeque::new())),
            repeat: Some(turn),
        }
    }

    pub(crate) fn sequence(turns: Vec<ScriptTurn>) -> Self {
        Self {
            seen: Default::default(),
            turns: Arc::new(Mutex::new(VecDeque::from(turns))),
            repeat: None,
        }
    }

    pub(crate) fn seen(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn next_turn(&self) -> ScriptTurn {
        let mut queue = self.turns.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(turn) = queue.pop_front() {
            turn
        } else if let Some(repeat) = &self.repeat {
            repeat.clone()
        } else {
            ScriptTurn::failing("scripted sequence exhausted", false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Status;
    use serde_json::json;

    #[test]
    fn seam_engine_selection_and_adapter_capabilities() {
        assert_eq!(Engine::parse(&json!("harness")), Ok(Engine::Harness));
        assert!(Engine::parse(&json!("dsh")).is_err(), "retired DSH selection fails closed");
        assert!(Engine::parse(&json!("other")).is_err(), "unknown selections fail closed");
        let harness = Adapter::for_engine(Engine::Harness);
        assert_eq!(harness.id(), "harness");
        for mode in [Mode::ChatOnly, Mode::ClosedAgent, Mode::Mimic] {
            assert!(harness.supports(mode), "the harness runs {mode}");
        }
        let scripted = Adapter::Scripted(Script::answering("ok"));
        assert_eq!(scripted.id(), "scripted");
        assert!(
            [Mode::ChatOnly, Mode::ClosedAgent, Mode::Mimic]
                .into_iter()
                .all(|mode| scripted.supports(mode)),
            "the scripted adapter runs every mode"
        );
    }

    #[test]
    fn seam_timing_record_keeps_fields_and_order() {
        let facts = Facts {
            ok: true,
            end_kind: Some("completed".into()),
            cancel_reason: None,
            attempt: "harness:turn-1".into(),
            model: Some("first/model-a".into()),
            attempts: 2,
            prompt_chars: 12,
            segments: vec![("cliMs", 1), ("sessMs", 2), ("modelMs", 3), ("openMs", 4), ("acceptMs", 5)],
            turn_ms: 6,
            total_ms: 21,
        };
        assert_eq!(
            facts.timing_record("group:42", Some("turn-1"), 1700).to_string(),
            r#"{"ts":1700,"key":"group:42","ok":true,"endKind":"completed","cancelled":false,"cancelReason":null,"turnId":"turn-1","attemptRpcId":"harness:turn-1","model":"first/model-a","attempts":2,"promptChars":12,"cliMs":1,"sessMs":2,"modelMs":3,"openMs":4,"acceptMs":5,"turnMs":6,"totalMs":21}"#,
            "the timing record keeps its fields and their order"
        );
        let cancelled = Facts { ok: false, end_kind: None, cancel_reason: Some("harnessCancelled"), ..facts };
        let record = cancelled.timing_record("group:42", None, 1701);
        assert_eq!(
            (record["cancelled"].clone(), record["cancelReason"].clone(), record["endKind"].clone(), record["turnId"].clone()),
            (json!(true), json!("harnessCancelled"), Value::Null, Value::Null),
            "a cancelled turn without a ledger turn"
        );
    }

    #[test]
    fn seam_harness_facts_name_how_the_turn_ended() {
        let facts = |status: &Status, invalidated: bool| {
            Facts::of_harness(status, invalidated, "harness:turn-1".into(), "openai/fake-chat".into(), 5, 3, 4)
        };
        let completed = facts(&Status::Completed("hi".into()), false);
        assert_eq!(
            (completed.ok, completed.end_kind.as_deref(), completed.cancel_reason),
            (true, Some("completed"), None),
            "a completed harness turn"
        );
        assert_eq!(
            (completed.attempt.as_str(), completed.model.as_deref(), completed.attempts, completed.prompt_chars),
            ("harness:turn-1", Some("openai/fake-chat"), 1, 5)
        );
        assert_eq!((completed.turn_ms, completed.total_ms), (3, 4));
        assert!(completed.segments.is_empty(), "harness records carry no DSH phases");
        for (status, invalidated, end_kind, reason) in [
            (Status::Cancelled, true, Some("cancelled"), Some("turnInvalidated")),
            (Status::Cancelled, false, Some("cancelled"), Some("harnessCancelled")),
            (Status::Failed(crate::harness::DEADLINE_EXCEEDED.into()), false, None, Some("harnessDeadline")),
            (Status::Failed("model/backend failure".into()), false, Some("error"), None),
            (Status::Paused { reason: "send-unresolved".into(), detail: "unknown delivery".into() }, false, None, None),
        ] {
            let ended = facts(&status, invalidated);
            assert_eq!(
                (ended.ok, ended.end_kind.as_deref(), ended.cancel_reason),
                (false, end_kind, reason),
                "{status:?} invalidated={invalidated}"
            );
        }
        let record = facts(&Status::Cancelled, false).timing_record("private:8808", Some("turn-1"), 9);
        assert_eq!(
            (record["cancelled"].clone(), record["cancelReason"].clone()),
            (json!(true), json!("harnessCancelled"))
        );
    }

    #[test]
    fn dsh_retired_engine_is_harness_only() {
        assert!(
            Engine::parse(&json!("dsh")).is_err(),
            "retired DSH engine selection must not parse as Engine::Dsh"
        );
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-13-engine-{}", crate::turn_ledger::mint_id(""))),
        );
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({"consoleToken": "synthetic-engine-token", "engine": {"default": "dsh"}});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        assert_eq!(
            Engine::selected(&context, &cfg, "group:1", Mode::ChatOnly),
            Ok(Engine::Harness),
            "retired DSH must resolve every conversation to Harness"
        );
    }

    struct EngineFixture {
        root: std::path::PathBuf,
        context: RuntimeContext,
    }

    impl EngineFixture {
        fn new(tag: &str, mode: &str, config: Value) -> Self {
            let root = crate::install_root::development_root(
                std::env::temp_dir().join(format!("her-344-{tag}-{}", crate::turn_ledger::mint_id(""))),
            );
            for dir in ["config", "data/logs", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            std::fs::write(root.join("config/config.json"), config.to_string()).unwrap();
            std::fs::write(root.join("data/mode.json"), json!({"mode": mode}).to_string()).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self { root, context }
        }

        fn cfg(&self) -> Value {
            self.context.load_config().unwrap()
        }

        fn timings(&self) -> Vec<Value> {
            std::fs::read_to_string(self.root.join("data/logs/turn-timing.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn refusals(&self) -> Vec<Value> {
            std::fs::read_to_string(self.root.join("data/logs/model-refusals.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        fn turns(&self) -> Vec<crate::turn_ledger::Turn> {
            crate::turn_ledger::read_turns(&self.context).unwrap()
        }
    }

    impl Drop for EngineFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn media_deadline_unreadable_generation_defers_instead_of_settling() {
        let fix = EngineFixture::new(
            "media-stop-before-ledger",
            "chat",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let script = Script::answering("must not run");
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script.clone());
        let control = TurnControl::default_harness();
        std::fs::write(fix.root.join("data/social-v2.json"), b"{corrupt").unwrap();
        let outcome = engine.run(TurnRequest {
            key: "group:42".into(),
            reason: "chat".into(),
            inbound: vec!["group:42|message:2".into()],
            prompt_refs: vec![],
            cfg: fix.cfg(),
            control,
            payload: TurnPayload::Chat {
                prompt: "held".into(),
                mode: Mode::ChatOnly,
                media: vec![json!({"kind":"face","faceId":"unknown"})],
                ack: None,
                before_turn: None,
            },
        }).await;
        assert!(matches!(&outcome.disposition, TurnDisposition::Failed {
            attribution: FailureAttribution::AdmissionDeferred(_), unsubmitted: true, ..
        }), "{outcome:?}");
        assert!(script.seen().is_empty());
        assert!(fix.turns().is_empty());
    }

    #[tokio::test]
    async fn media_deadline_stop_before_begin_discards_even_a_prepared_label() {
        let fix = EngineFixture::new(
            "media-stop-before-ledger",
            "chat",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let script = Script::answering("must not run");
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script.clone());
        let control = TurnControl::default_harness();
        let stop = control.clone();
        engine.set_before_ledger_begin_hook(Box::new(move || stop.cancel("replaced")));
        let outcome = engine.run(TurnRequest {
            key: "group:42".into(),
            reason: "chat".into(),
            inbound: vec!["group:42|message:2".into()],
            prompt_refs: vec![],
            cfg: fix.cfg(),
            control,
            payload: TurnPayload::Chat {
                prompt: "held".into(),
                mode: Mode::ChatOnly,
                media: vec![json!({"kind":"face","faceId":"unknown"})],
                ack: None,
                before_turn: None,
            },
        }).await;
        assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { reason } if reason == "replaced"));
        assert!(script.seen().is_empty());
        assert!(fix.turns().is_empty());
    }

    #[tokio::test]
    async fn media_deadline_stops_behind_the_held_engine_gate() {
        for reason in ["stop", "turnTimeout"] {
            let fix = EngineFixture::new(
                "media-queue",
                "chat",
                json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]},
                    "socialV2":{"turnTimeoutSecs":3}}),
            );
            let control = TurnControl::default_harness();
            let script = Script::answering("must not run");
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
                .unwrap().with_scripted(script.clone());
            let _held = try_gate(&fix.context, "group:42").unwrap();
            let turn = engine.run(TurnRequest {
                key: "group:42".into(), reason: "chat".into(),
                inbound: vec!["group:42|message:3".into()], prompt_refs: vec![],
                cfg: fix.cfg(), control: control.clone(),
                payload: TurnPayload::Chat {
                    prompt: "queued".into(), mode: Mode::ChatOnly,
                    media: vec![json!({"file":"held.gif"})], ack: Some("ack".into()),
                    before_turn: None,
                },
            });
            tokio::pin!(turn);
            assert!(tokio::time::timeout(Duration::from_millis(150), &mut turn).await.is_err());
            if reason == "stop" {
                control.cancel(reason);
            }
            let wait = if reason == "stop" { 1 } else { 6 };
            let outcome = tokio::time::timeout(Duration::from_secs(wait), &mut turn).await
                .expect("attachment admission did not stop before gate release");
            assert!(matches!(&outcome.disposition,
                TurnDisposition::Cancelled { reason: actual } if actual == reason), "{outcome:?}");
            assert!(script.seen().is_empty());
            assert!(fix.turns().is_empty());
            assert!(crate::social_state::token(&fix.context, "group:42").unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn media_deadline_real_token_replacement_fences_queued_attachment() {
        let fix = EngineFixture::new(
            "media-replaced", "chat",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let key = "group:42";
        let old = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
        let resets = crate::turn_ledger::try_reset_count(&fix.context, key).unwrap();
        let script = Script::answering("must not run");
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap().with_scripted(script.clone());
        let ctx = fix.context.clone();
        let previous = crate::social_state::generation(&old);
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            crate::social_state::rotate_if_epoch(&ctx, key, &[previous]).unwrap();
        }));
        let outcome = engine.run(TurnRequest {
            key: key.into(), reason: "chat".into(),
            inbound: vec!["group:42|message:4".into()], prompt_refs: vec![],
            cfg: fix.cfg(), control: TurnControl::default_harness(),
            payload: TurnPayload::Chat {
                prompt: "stale".into(), mode: Mode::ChatOnly,
                media: vec![json!({"kind":"face","faceId":"unknown"})],
                ack: None, before_turn: None,
            },
        }).await;
        let current = crate::social_state::token(&fix.context, key).unwrap().unwrap();
        assert_ne!(current, old);
        assert_eq!(crate::turn_ledger::try_reset_count(&fix.context, key).unwrap(), resets);
        assert!(script.seen().is_empty());
        assert!(fix.turns().is_empty());
        assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
    }

    async fn media_peers() -> (EngineFixture, tokio::net::TcpListener, tokio::net::TcpListener) {
        let model = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut fix = EngineFixture::new(
            "media-stop-at-store", "chat",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,
                   "allow":{"groups":[42]},"harness":{"model":"fake-chat"}}),
        );
        std::fs::write(fix.root.join("config/harness-api-key"), "fixture-harness-key").unwrap();
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({"model":format!("http://{}", model.local_addr().unwrap()),
                   "onebot":format!("http://{}", gateway.local_addr().unwrap())}).to_string(),
        ).unwrap();
        fix.context = RuntimeContext::from_root(&fix.root).unwrap();
        (fix, model, gateway)
    }

    fn media_request(fix: &EngineFixture, control: &TurnControl) -> TurnRequest {
        TurnRequest {
            key: "group:42".into(), reason: "atMention".into(),
            inbound: vec![], prompt_refs: vec![],
            cfg: fix.cfg(), control: control.clone(),
            payload: TurnPayload::Chat {
                prompt: "stop before dispatch".into(), mode: Mode::ChatOnly,
                media: vec![json!({"kind":"face","faceId":"unknown"})],
                ack: Some("ack".into()), before_turn: None,
            },
        }
    }

    fn set_fixture_failure_line(fix: &EngineFixture) {
        std::fs::write(
            fix.root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "offline fallback"}
                ]}}
            }).to_string(),
        ).unwrap();
    }

    #[tokio::test]
    async fn media_deadline_guard_rechecks_each_purpose_after_durable_attempt() {
        for (purpose, action) in [
            ("failure", "live"), ("failure", "stop"), ("failure", "rotate"), ("failure", "expired"),
            ("ack", "rotate"), ("reply", "rotate"), ("ack", "unreadable"), ("reply", "unreadable"),
        ] {
            let (fix, _, _) = media_peers().await;
            let control = TurnControl::default_harness();
            let request = media_request(&fix, &control);
            let mut engine = TurnEngine::new(&fix.context, &request.cfg, true).unwrap();
            let peer = crate::onebot::MemoryOneBot::new();
            engine.ob = OneBot::in_memory(peer.clone());
            let mut active = ActiveTurn::new("group:42", "chat", &request.cfg, &request.payload, control.clone());
            assert!(engine.begin_ledger_turn(&mut active, "harness", false, vec![], None).is_ok());
            active.chat_deadline = Some(std::time::Instant::now() + Duration::from_secs(if action == "expired" { 0 } else { 30 }));
            set_fixture_failure_line(&fix);
            let probe = active.probe();
            let ctx = fix.context.clone();
            let epoch = active.turn_epoch.clone();
            let sender = engine.clone();
            let report = tokio::task::spawn_blocking(move || {
                crate::runtime::APPEND_TEST_HOOK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move |stage, bytes| {
                        if stage == "sync" && serde_json::from_slice::<Value>(bytes).unwrap()["k"] == "attempt" {
                            if action == "stop" {
                                control.cancel("stop");
                            } else if action == "rotate" {
                                crate::social_state::rotate_if_epoch(&ctx, "group:42", std::slice::from_ref(&epoch)).unwrap();
                            } else if action == "unreadable" {
                                std::fs::write(ctx.data_dir().join("social-v2.json"), b"{broken").unwrap();
                            }
                        }
                        Ok(())
                    }));
                });
                let result = if purpose == "failure" {
                    sender.send_persona_failure_line_probe(&probe)
                } else {
                    sender.send_chat_text_probe(&probe, purpose, "fixture")
                };
                crate::runtime::APPEND_TEST_HOOK.with(|hook| hook.borrow_mut().take());
                result
            }).await.unwrap();
            assert_eq!(peer.calls().len(), usize::from(action == "live"), "{action} {report:?}");
            assert_eq!(report.confirmed, usize::from(action == "live"), "{action} {report:?}");
            assert!(!report.unknown);
            let rows = crate::send_outbox::read_records(&fix.context).unwrap();
            if action == "expired" {
                assert!(rows.is_empty());
            } else {
                assert_eq!(rows[2]["k"], if action == "live" { "confirmed" } else { "cancelled" });
            }
            if purpose != "failure" {
                let verdict = engine.chat_delivery_outcome(&mut active, report);
                if action == "rotate" {
                    assert!(matches!(verdict, DeliveryOutcome::Cancelled(_)), "{purpose} should be cancelled");
                } else {
                    assert!(matches!(verdict, DeliveryOutcome::Failed(_)), "{purpose} should fail on unreadable state");
                }
            }
        }
    }

    #[tokio::test]
    async fn media_deadline_busy_held_writer_defers_outside_the_social_gate() {
        let (fix, _, _) = media_peers().await;
        let key = "group:42";
        let blocking = crate::turn_ledger::Recorder::begin(
            &fix.context, key, "harness", "chat", "active-ep", &[], None,
        ).unwrap();
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let control = TurnControl::default_harness();
        let request = || {
            let mut req = media_request(&fix, &control);
            req.inbound = vec!["group:42|message:3".into()];
            req
        };
        let writer = crate::harness::store::open_write_connection(&fix.context).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let outcome = engine.run(request()).await;
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(outcome.is_deferred(), "{outcome:?}");
        assert!(crate::turn_ledger::held_events_of(&fix.context, key).unwrap().is_empty());
        let held = engine.run(request()).await;
        assert!(matches!(held.disposition, TurnDisposition::Held { .. }), "{held:?}");
        assert_eq!(crate::turn_ledger::held_events_of(&fix.context, key).unwrap().len(), 1);
        blocking.end("completed", "done").unwrap();
    }

    #[tokio::test]
    async fn media_deadline_held_job_checks_generation_and_stop_before_publication() {
        for rotate in [true, false] {
            let (fix, _, _) = media_peers().await;
            let key = "group:42";
            let old = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
            let blocking = crate::turn_ledger::Recorder::begin(
                &fix.context, key, "harness", "chat", "active-ep", &[], None,
            ).unwrap();
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
            let control = TurnControl::default_harness();
            let mut request = media_request(&fix, &control);
            request.inbound = vec!["group:42|message:3".into()];
            let ctx = fix.context.clone();
            engine.set_after_preliminary_admission_hook(Box::new(move || {
                if rotate {
                    crate::social_state::rotate_if_epoch(&ctx, key, &[crate::social_state::generation(&old)]).unwrap();
                } else {
                    control.cancel("stop");
                }
            }));
            let outcome = engine.run(request).await;
            assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
            assert!(crate::turn_ledger::held_events_of(&fix.context, key).unwrap().is_empty());
            blocking.end("completed", "done").unwrap();
        }
    }

    #[tokio::test]
    async fn historical_repair_rechecks_after_preliminary_admission_before_mint() {
        let (fix, _, _) = media_peers().await;
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let file = fix.root.join("data").join(crate::social_state::PENDING_REVOCATIONS);
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            std::fs::write(file, json!({"pending":[{
                "before":{"allow":{"groups":[42]}},"after":{},"mode":"chat"
            }]}).to_string()).unwrap();
        }));
        let outcome = engine.run(media_request(&fix, &TurnControl::default_harness())).await;
        assert!(outcome.is_deferred(), "{outcome:?}");
        assert!(fix.turns().is_empty());
        assert!(crate::social_state::token(&fix.context, "group:42").unwrap().is_none());
    }

    #[tokio::test]
    async fn media_deadline_unavailable_generation_at_publication_is_ordinary_deferral() {
        let (fix, _, _) = media_peers().await;
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let path = fix.root.join("data/social-v2.json");
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            std::fs::write(path, b"{broken").unwrap();
        }));
        let outcome = engine.run(media_request(&fix, &TurnControl::default_harness())).await;
        assert!(outcome.is_deferred(), "{outcome:?}");
        assert!(fix.turns().is_empty());
    }

    #[tokio::test]
    async fn media_deadline_failed_revocation_keeps_the_ledger_recoverable() {
        let (fix, _, _) = media_peers().await;
        let control = TurnControl::default_harness();
        let request = media_request(&fix, &control);
        let engine = TurnEngine::new(&fix.context, &request.cfg, true).unwrap();
        let mut active = ActiveTurn::new("group:42", "chat", &request.cfg, &request.payload, control);
        active.chat_deadline = Some(std::time::Instant::now() + Duration::from_secs(30));
        assert!(engine.begin_ledger_turn(&mut active, "harness", false, vec![], None).is_ok());
        let id = active.turn_id().unwrap();
        std::fs::write(fix.root.join("data/social-v2.json"), b"{broken").unwrap();
        let result = engine.finish_media_stop(&mut active, "harness", id, "stop".into());
        assert!(matches!(result.disposition, TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"), "{result:?}");
        assert_eq!(fix.turns()[0].pause_reason, "send-unresolved");
    }

    #[tokio::test]
    async fn media_deadline_retry_never_resubmits_a_held_attachment_or_adopts_a_new_generation() {
        for rotate in [true, false] {
            let (fix, _, gateway) = media_peers().await;
            let key = "group:42";
            let token = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
            let control = TurnControl::default_harness();
            let script = Script::answering("done");
            let mut engine = TurnEngine::new(&fix.context, &fix.cfg(), false).unwrap().with_scripted(script.clone());
            // A legitimate reply has its own peer. Any further gateway connection
            // on the held source listener is then an actual duplicate acquisition.
            let replies = crate::onebot::MemoryOneBot::new();
            engine.ob = OneBot::in_memory(replies.clone());
            let request = || {
                let mut req = media_request(&fix, &control);
                let TurnPayload::Chat { media, ack, .. } = &mut req.payload else { unreachable!() };
                *media = vec![json!({"file":"ready.png"}), json!({"file":"held.gif"})];
                *ack = None;
                req
            };
            let mut first = request();
            let unavailable = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let check = unavailable.clone();
            let TurnPayload::Chat { before_turn, .. } = &mut first.payload else { unreachable!() };
            *before_turn = Some(Arc::new(move || {
                check.load(std::sync::atomic::Ordering::Acquire)
                    .then(|| format!("{ADMISSION_DEFERRED_PREFIX}temporary fixture read"))
            }));
            let attempt = engine.run(first);
            tokio::pin!(attempt);
            let serve_first = async {
                use base64::Engine;
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut image, _) = gateway.accept().await.unwrap();
                let mut bytes = [0; 4096];
                assert!(image.read(&mut bytes).await.unwrap() > 0);
                let png = base64::engine::general_purpose::STANDARD.encode(
                    crate::media_normalize::fixtures::still(image::ImageFormat::Png, 2, 2, false),
                );
                let body = json!({"status":"ok","retcode":0,"data":{"base64":png}}).to_string();
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                image.write_all(reply.as_bytes()).await.unwrap();
            };
            tokio::select! {
                result = &mut attempt => panic!("expected first image request: {result:?}"),
                reply = tokio::time::timeout(Duration::from_secs(4), serve_first) => reply.unwrap(),
            }
            let _held = tokio::select! {
                result = &mut attempt => panic!("expected gateway request: {result:?}"),
                peer = tokio::time::timeout(Duration::from_secs(4), gateway.accept()) => peer.unwrap().unwrap(),
            };
            unavailable.store(true, std::sync::atomic::Ordering::Release);
            let deferred = tokio::time::timeout(Duration::from_secs(3), attempt).await.unwrap();
            assert!(deferred.is_deferred(), "{deferred:?}");
            {
                let state = control.state.lock().unwrap();
                let parts = state.prepared.as_ref().expect("preparation survives admission retry");
                assert_eq!(parts.len(), 3, "{parts:?}");
                assert!(parts[0]["text"].as_str().unwrap().starts_with("[图片1]"));
                assert_eq!(parts[1]["type"], "image");
                assert_eq!(parts[2]["text"], "[图片2]（图片获取失败）");
            }
            if rotate {
                crate::social_state::rotate_if_epoch(&fix.context, key, &[crate::social_state::generation(&token)]).unwrap();
            }
            let outcome = tokio::select! {
                biased;
                _ = gateway.accept() => panic!("attachment was acquired again after deferral"),
                outcome = tokio::time::timeout(Duration::from_secs(4), engine.run(request())) => outcome.unwrap(),
            };
            assert_eq!(replies.count("send_group_msg"), usize::from(!rotate));
            if rotate {
                assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
                assert!(script.seen().is_empty() && fix.turns().is_empty());
            } else {
                assert!(outcome.is_completed(), "{outcome:?}");
                assert_eq!(script.seen().len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn media_deadline_provider_respects_a_learning_grant_withdrawn_after_capture() {
        let (fix, model, _) = media_peers().await;
        crate::upstream_capture::test_support::arm(&fix.context, "harness");
        let key = "group:42";
        crate::settings::apply_conversation(
            &fix.context, key, "conversation.temporary", &json!(false), "fixture", "console",
        ).unwrap();
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let mut request = media_request(&fix, &TurnControl::default_harness());
        let TurnPayload::Chat { ack, .. } = &mut request.payload else { unreachable!() };
        *ack = None;
        let ctx = fix.context.clone();
        let (changed, observed) = tokio::sync::oneshot::channel();
        crate::harness::AFTER_MEDIA_CAPTURE.set(Some(Box::new(move || {
            let token = crate::social_state::token(&ctx, key).unwrap().unwrap();
            crate::settings::apply_conversation(
                &ctx, key, "conversation.temporary", &json!(true), "fixture", "console",
            ).unwrap();
            assert!(crate::social_state::holds_token(&ctx, key, &token).unwrap());
            changed.send(()).unwrap();
        })));
        let outcome = tokio::select! {
            biased;
            _ = model.accept() => panic!("submitted a menu with a revoked learning grant"),
            result = tokio::time::timeout(Duration::from_secs(5), engine.run(request)) => result.unwrap(),
        };
        observed.await.unwrap();
        assert_eq!(crate::upstream_capture::test_support::armed_or_claimed(&fix.context), (true, false));
        assert!(crate::upstream_capture::test_support::captured(&fix.context).is_none());
        assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
        assert!(!fix.turns()[0].state.is_open());
    }

    #[tokio::test]
    async fn media_deadline_provider_skips_generation_replaced_before_dispatch() {
        for after_capacity_snapshot in [false, true] {
            let (fix, model, _) = media_peers().await;
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
            let mut request = media_request(&fix, &TurnControl::default_harness());
            let TurnPayload::Chat { ack, .. } = &mut request.payload else { unreachable!() };
            *ack = None;
            let ctx = fix.context.clone();
            let (changed, observed) = tokio::sync::oneshot::channel();
            let rotate = move || {
                crate::social_state::ensure_or_rotate(&ctx, "group:42", true).unwrap();
                changed.send(()).unwrap();
            };
            if after_capacity_snapshot {
                crate::harness::BEFORE_FINAL_CAPACITY.set(Some(Box::new(move |_| rotate())));
            } else {
                crate::harness::AFTER_MEDIA_CAPTURE.set(Some(Box::new(rotate)));
            }
            let outcome = tokio::select! {
                biased;
                _ = model.accept() => panic!("stale attachment submitted after final checks"),
                result = tokio::time::timeout(Duration::from_secs(5), engine.run(request)) => result.unwrap(),
            };
            observed.await.unwrap();
            assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
            assert!(!fix.turns()[0].state.is_open());
        }
    }

    #[tokio::test]
    async fn media_deadline_stop_during_ack_keeps_its_receipt_without_sending_the_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (rejected, provider_failed) in [(false, false), (true, false), (false, true)] {
            let (fix, model, gateway) = media_peers().await;
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
            let control = TurnControl::default_harness();
            let turn = engine.run(media_request(&fix, &control));
            let peers = async {
                let serve_model = async {
                    let (mut stream, _) = model.accept().await.unwrap();
                    let mut buf = vec![0u8; 65536];
                    assert!(stream.read(&mut buf).await.unwrap() > 0);
                    if provider_failed {
                        let body = r#"{"error":{"message":"fixture rejection","type":"invalid_request_error"}}"#;
                        let response = format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        stream.write_all(response.as_bytes()).await.unwrap();
                        return;
                    }
                    let c1 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"response withheld"},"finish_reason":null}]}).to_string();
                    let c2 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
                    let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                };
                let hold_ack = async {
                    let (mut ack, _) = gateway.accept().await.unwrap();
                    let mut buf = [0u8; 8192];
                    assert!(ack.read(&mut buf).await.unwrap() > 0);
                    let id = fix.turns()[0].id.clone();
                    let reader = crate::harness::Harness::open(&fix.context).unwrap();
                    loop {
                        match reader.status(&id).unwrap() {
                            Some(crate::harness::Status::Completed(_)) if !provider_failed => break,
                            Some(crate::harness::Status::Failed(_)) if provider_failed => break,
                            Some(crate::harness::Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
                            state => panic!("expected completed assistant before Stop: {state:?}"),
                        }
                    }
                    control.cancel("stop");
                    let body = if rejected {
                        json!({"status":"failed","retcode":1400,"wording":"rejected"})
                    } else {
                        json!({"status":"ok","retcode":0,"data":{"message_id":4321}})
                    }.to_string();
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    ack.write_all(response.as_bytes()).await.unwrap();
                };
                tokio::join!(serve_model, hold_ack);
            };
            let outcome = tokio::time::timeout(Duration::from_secs(12), async {
                tokio::pin!(turn);
                tokio::select! {
                    _ = peers => {}
                    result = &mut turn => panic!("missed held acknowledgement {result:?}"),
                }
                tokio::select! {
                    biased;
                    _ = gateway.accept() => panic!("extra gateway request after Stop"),
                    _ = model.accept() => panic!("extra model request after Stop"),
                    result = &mut turn => result,
                }
            }).await.unwrap();
            let records = crate::send_outbox::read_records(&fix.context).unwrap();
            assert_eq!(records.len(), 3);
            assert_eq!(records[0]["purpose"], "ack");
            assert_eq!(records[1]["k"], "attempt");
            if rejected {
                assert_eq!(records[2]["k"], "not_committed");
                assert!(matches!(outcome.disposition, TurnDisposition::Failed { .. }), "{outcome:?}");
            } else if provider_failed {
                assert_eq!(records[2]["k"], "confirmed");
                assert!(matches!(outcome.disposition, TurnDisposition::Failed { .. }), "{outcome:?}");
            } else {
                assert_eq!(records[2]["k"], "confirmed");
                assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
            }
            assert!(!crate::social_state::holds_token(&fix.context, "group:42", &control.admitted_token("")).unwrap());
        }
    }

    #[tokio::test]
    async fn media_deadline_stop_after_storage_admission_prevents_provider_and_ack() {
        let (fix, model, gateway) = media_peers().await;
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let control = TurnControl::default_harness();
        let stop = control.clone();
        crate::harness::AFTER_STORE_ADMIT.with(|hook| {
            hook.set(Some(Box::new(move || stop.cancel("stop"))));
        });
        let turn = engine.run(media_request(&fix, &control));
        let outcome = tokio::select! {
            biased;
            _ = gateway.accept() => panic!("ack dispatched after cancellation"),
            _ = model.accept() => panic!("provider contacted after cancellation"),
            result = tokio::time::timeout(Duration::from_secs(10), turn) => result.unwrap(),
        };
        assert_eq!(control.cancel_reason().as_deref(), Some("stop"), "{outcome:?}");
        assert!(matches!(outcome.disposition, TurnDisposition::Cancelled { .. }), "{outcome:?}");
        let original = control.admitted_token("");
        assert!(!original.is_empty());
        assert!(!crate::social_state::holds_token(&fix.context, "group:42", &original).unwrap());
        for peer in [gateway, model] {
            assert_eq!(peer.into_std().unwrap().accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock);
        }
        assert_eq!(fix.turns().len(), 1);
    }

    #[tokio::test]
    async fn media_deadline_cancels_a_blocked_gateway_before_ledger_or_dispatch() {
        for reason in ["stop", "reset", "rotate", "turnTimeout"] {
            let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut fix = EngineFixture::new(
                "media-deadline",
                "chat",
                json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]},
                    "socialV2":{"turnTimeoutSecs": if reason == "turnTimeout" { 3 } else { 180 }}}),
            );
            std::fs::write(
                fix.root.join("dependencies.json"),
                json!({"model":"http://127.0.0.1:1",
                       "onebot":format!("http://{}", gateway.local_addr().unwrap())}).to_string(),
            )
            .unwrap();
            fix.context = RuntimeContext::from_root(&fix.root).unwrap();
            let old = crate::social_state::ensure_or_rotate(&fix.context, "group:42", false).unwrap();
            let script = Script::answering("must not run");
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
                .unwrap()
                .with_scripted(script.clone());
            let control = TurnControl::default_harness();
            let turn = engine.run(TurnRequest {
                key: "group:42".into(),
                reason: "chat".into(),
                inbound: vec!["group:42|message:1".into()],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: control.clone(),
                payload: TurnPayload::Chat {
                    prompt: "held".into(),
                    mode: Mode::ChatOnly,
                    media: vec![json!({"file":"held.gif"}), json!({"file":"later.gif"})],
                    ack: None,
                    before_turn: None,
                },
            });
            tokio::pin!(turn);
            let (stream, _) = tokio::select! {
                result = &mut turn => panic!("missed media gate: {result:?}"),
                peer = tokio::time::timeout(Duration::from_secs(5), gateway.accept()) => {
                    peer.expect("gateway request").unwrap()
                }
            };
            let limit = if reason == "turnTimeout" {
                Duration::from_secs(6)
            } else if reason == "rotate" {
                crate::social_state::rotate_if_epoch(
                    &fix.context, "group:42", &[crate::social_state::generation(&old)],
                ).unwrap();
                Duration::from_secs(3)
            } else {
                control.cancel(reason);
                Duration::from_secs(2)
            };
            let result = tokio::time::timeout(limit, &mut turn).await;
            drop(stream);
            let outcome = result.expect("the turn waited for the blocked gateway");
            if reason == "rotate" {
                assert!(matches!(outcome.disposition,
                    TurnDisposition::Cancelled { .. }), "{outcome:?}");
                assert!(!crate::social_state::holds_token(&fix.context, "group:42", &old).unwrap());
            } else {
                assert!(matches!(
                    &outcome.disposition,
                    TurnDisposition::Cancelled { reason: observed } if observed == reason
                ), "{outcome:?}");
            }
            assert!(script.seen().is_empty());
            assert!(fix.turns().is_empty());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t344_scripted_observes_async_cancellation_and_authority_invalidation() {
        let fix = EngineFixture::new(
            "cancel",
            "chat",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let script = Script::sequence(vec![ScriptTurn {
            started_tx: Some(Arc::new(Mutex::new(Some(started_tx)))),
            release_rx: Some(release),
            result: ScriptResult::Answer {
                text: "never".into(),
                end_kind: "completed",
                send_tool_ok: false,
            },
            ..Default::default()
        }]);
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script);
        let control = TurnControl::default_harness();
        let handle = tokio::spawn({
            let engine = engine.clone();
            let cfg = fix.cfg();
            let control = control.clone();
            async move {
                engine
                    .run(TurnRequest {
                        key: "group:42".into(),
                        reason: "chat".into(),
                        inbound: vec!["group:42|message:1".into()],
                        prompt_refs: vec![],
                        cfg,
                        control,
                        payload: TurnPayload::Chat {
                            prompt: "hello".into(),
                            mode: Mode::ChatOnly,
                            media: vec![],
                            ack: None,
                            before_turn: None,
                        },
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("scripted turn must signal started")
            .unwrap();
        control.cancel("superseded");
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Cancelled { .. }),
            "expected Cancelled disposition, got {outcome:?}"
        );
        let timings = fix.timings();
        assert_eq!(timings.len(), 1);
        assert_eq!(timings[0]["cancelled"], true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t344_scripted_observes_cap_and_observation_sleep() {
        let fix = EngineFixture::new(
            "cap-sleep",
            "reserved2",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let key = "group:42";
        let token = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let script = Script::sequence(vec![ScriptTurn {
            started_tx: Some(Arc::new(Mutex::new(Some(started_tx)))),
            release_rx: Some(release),
            result: ScriptResult::ObservationSleep,
            ..Default::default()
        }]);
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script)
            .with_cap_clock(Some(clock.clone()));
        let control = TurnControl::default_harness();
        let handle = tokio::spawn({
            let engine = engine.clone();
            let cfg = fix.cfg();
            let control = control.clone();
            async move {
                engine
                    .run(TurnRequest {
                        key: key.into(),
                        reason: "atMention".into(),
                        inbound: vec![],
                        prompt_refs: vec![],
                        cfg,
                        control,
                        payload: TurnPayload::Reserved2 {
                            harness_prompt: "wake".into(),
                            self_identity: None,
                            dispatch_token: Some(token),
                            dispatch_deadline: Some(2_000),
                            dispatch_wake: None,
                            retries_remaining: Some(false),
                        },
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("scripted turn must signal started")
            .unwrap();
        let turns = fix.turns();
        let turn_id = turns[0].id.clone();
        let current_tok = crate::social_state::token(&fix.context, key).unwrap().unwrap();
        let _lease = crate::social_state::hold_test_observation_wait(&fix.context, key, &current_tok, &turn_id);
        clock.store(3_000, std::sync::atomic::Ordering::Release);
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.disposition,
            TurnDisposition::Completed {
                observation_sleep: true,
                chars: 0,
            }
        );
        let ended = crate::turn_ledger::read_turn(&fix.context, &turn_id).unwrap().unwrap();
        assert_eq!(ended.state, crate::turn_ledger::State::Completed);
        assert_eq!(ended.outcome_reason, "observationSleep");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t344_scripted_records_refusal_wait_ref_provenance_and_suppresses_failure_line() {
        let fix = EngineFixture::new(
            "refusal-prov",
            "reserved2",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let key = "group:42";
        std::fs::write(
            fix.root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "Should not send on refusal."}
                ]}}
            })
            .to_string(),
        )
        .unwrap();
        let script = Script::sequence(vec![ScriptTurn {
            route_failures: vec![ScriptRouteFailure {
                route: "primary".into(),
                model: "model-a".into(),
                provider: "openai".into(),
                summary: "model/backend refusal (SAFETY)".into(),
                model_call: 2,
                message_refs: vec![json!({"messageId": "tool-9", "seq": 9})],
                rpc_id: None,
            }],
            result: ScriptResult::Fail {
                message: "model/backend refusal (SAFETY)".into(),
                route_chain_exhausted: true,
            },
            ..Default::default()
        }]);
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script);
        let outcome = engine
            .run(TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![json!({"messageId": "wait-7", "seq": 7})],
                cfg: fix.cfg(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;
        assert!(matches!(
            outcome.disposition,
            TurnDisposition::Failed {
                attribution: FailureAttribution::PolicyRefusal { .. },
                unsubmitted: false,
                ..
            }
        ));
        let refusals = fix.refusals();
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0]["errorClass"], "refusal");
        assert_eq!(refusals[0]["errorCode"], "SAFETY");
        assert_eq!(refusals[0]["modelCall"], 2);
        assert_eq!(
            refusals[0]["messages"],
            json!([{"messageId": "wait-7", "seq": 7}, {"messageId": "tool-9", "seq": 9}])
        );
        let outbox = crate::send_outbox::read_records(&fix.context).unwrap();
        assert!(
            !outbox.iter().any(|r| r["purpose"] == crate::send_outbox::PERSONA_FAILURE_SEND),
            "persona failureLine must never fire on policy refusal"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t344_scripted_multi_turn_sequence_distinguishes_attributions_and_outcomes() {
        let fix = EngineFixture::new(
            "seq",
            "reserved2",
            json!({"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}),
        );
        let script = Script::sequence(vec![
            ScriptTurn {
                unsubmitted: true,
                result: ScriptResult::Fail {
                    message: "model/backend timeout (TIMEOUT)".into(),
                    route_chain_exhausted: false,
                },
                ..Default::default()
            },
            ScriptTurn::paused("send-unresolved", "ambiguous delivery"),
            ScriptTurn::answering("all good"),
        ]);
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script);
        let make_req = || TurnRequest {
            key: "group:42".into(),
            reason: "atMention".into(),
            inbound: vec![],
            prompt_refs: vec![],
            cfg: fix.cfg(),
            control: TurnControl::default_harness(),
            payload: TurnPayload::Reserved2 {
                harness_prompt: "wake".into(),
                self_identity: None,
                dispatch_token: None,
                dispatch_deadline: None,
                dispatch_wake: None,
                retries_remaining: Some(true),
            },
        };
        let first = engine.run(make_req()).await;
        assert!(matches!(
            first.disposition,
            TurnDisposition::Failed {
                attribution: FailureAttribution::ModelReported { .. },
                unsubmitted: true,
                ..
            }
        ));
        let second_ctl = TurnControl::default_harness();
        let mut second_req = make_req();
        second_req.control = second_ctl.clone();
        let second = engine.run(second_req).await;
        assert_eq!(
            second.disposition,
            TurnDisposition::Paused {
                reason: "send-unresolved".into(),
                detail: "ambiguous delivery".into(),
            }
        );
        assert!(second_ctl.minted_token().is_some(), "paused turn must publish rotated epoch");
        // Resolve the paused turn so the third turn can be admitted.
        let paused_id = second.turn_id.unwrap();
        crate::turn_ledger::Recorder::attach(&fix.context, &paused_id, "group:42")
            .resolved("abandon")
            .unwrap();
        crate::turn_ledger::Recorder::attach(&fix.context, &paused_id, "group:42")
            .applied()
            .unwrap();
        let third = engine.run(make_req()).await;
        assert_eq!(
            third.disposition,
            TurnDisposition::Completed {
                observation_sleep: false,
                chars: 8,
            }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item7_pre_subscription_cancel_is_durable_and_skips_scripted_started_tx() {
        let control = TurnControl::default_harness();
        control.cancel("superseded-before-subscribe");
        assert!(
            control.is_cancelled(),
            "TurnControl must retain pre-subscription cancellation in watch channel"
        );
        assert!(*control.subscribe_cancel().borrow());

        let fix = EngineFixture::new(
            "pre-sub-cancel",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]}
            }),
        );
        let (started_tx, mut started_rx) = tokio::sync::oneshot::channel();
        let script = Script::sequence(vec![ScriptTurn {
            started_tx: Some(Arc::new(Mutex::new(Some(started_tx)))),
            ..ScriptTurn::answering("should not run")
        }]);
        let scripted_engine = TurnEngine::new(&fix.context, &fix.cfg(), true)
            .unwrap()
            .with_scripted(script);
        let scripted_ctl = TurnControl::default_harness();
        scripted_ctl.cancel("superseded-before-scripted");
        let scripted_outcome = scripted_engine
            .run(TurnRequest {
                key: "group:43".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: scripted_ctl,
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;
        assert!(
            started_rx.try_recv().is_err(),
            "pre-cancelled scripted turn must not signal started_tx"
        );
        assert!(
            matches!(scripted_outcome.disposition, TurnDisposition::Cancelled { .. }),
            "expected Cancelled scripted disposition, got {scripted_outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item12_ambiguous_qq_delivery_pauses_deliver_chat_reply() {
        // Chat automatic reply (deliver_chat_or_reserved_reply) pauses when OneBot transport is ambiguous.
        let ob_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        ob_listener.set_nonblocking(true).unwrap();
        let ob_port = ob_listener.local_addr().unwrap().port();
        let stop_ob = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_ob_flag = stop_ob.clone();
        let ob_srv = std::thread::spawn(move || {
            use std::io::Read;
            while !stop_ob_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match ob_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        drop(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        let fix_c = EngineFixture::new(
            "chat-reply-unknown",
            "chat",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]}
            }),
        );
        std::fs::write(
            fix_c.root.join("dependencies.json"),
            json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{ob_port}")}).to_string(),
        )
        .unwrap();
        let ctx_c = RuntimeContext::from_root(&fix_c.root).unwrap();
        let script = Script::sequence(vec![ScriptTurn::answering("hello chat")]);
        let engine_c = TurnEngine::new(&ctx_c, &ctx_c.load_config().unwrap(), true)
            .unwrap()
            .with_scripted(script);
        let outcome_c = engine_c
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: ctx_c.load_config().unwrap(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("hi"),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        stop_ob.store(true, std::sync::atomic::Ordering::SeqCst);
        ob_srv.join().unwrap();
        assert!(
            matches!(
                outcome_c.disposition,
                TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"
            ),
            "ambiguous OneBot send in deliver_chat_or_reserved_reply must pause, got {outcome_c:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item13_masks_known_tokens_in_chat_mode_harness() {
        use std::io::{Read, Write};
        let other_tok = "other-known-session-token-98765";

        // Chat mode (run_harness) masks known_session_tokens before reaching the model endpoint.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let model_port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_ref = captured_bodies.clone();
        let model_srv = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = vec![0u8; 16384];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        captured_ref
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                        let body = json!({
                            "choices": [{"message": {"role": "assistant", "content": "[SILENT]"}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                        })
                        .to_string();
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        let fix = EngineFixture::new(
            "mask-chat",
            "chat",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-chat"}
            }),
        );
        std::fs::write(fix.root.join("config/harness-api-key"), "fixture-harness-key").unwrap();
        std::fs::write(
            fix.root.join("data/social-v2.json"),
            json!({"conversations": {"group:99": {"agentToken": other_tok}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({"model": format!("http://127.0.0.1:{model_port}"), "onebot": "http://127.0.0.1:1"}).to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), false).unwrap();
        let _ = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: ctx.load_config().unwrap(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from(format!("leak {other_tok}").as_str()),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        model_srv.join().unwrap();
        {
            let bodies = captured_bodies.lock().unwrap();
            assert!(!bodies.is_empty(), "mock model server never received request");
            assert!(
                bodies.iter().all(|b| !b.contains(other_tok)),
                "chat mode run_harness leaked known session token to model: {bodies:?}"
            );
        }
    }

    const SEND_REPORT_TIMEOUT: Duration = Duration::from_millis(200);

    #[derive(Default)]
    struct SendRequests {
        sends: usize,
        logins: usize,
        histories: usize,
        body_len: usize,
        saw_tail: bool,
    }

    fn serve_send_request(
        mut socket: std::net::TcpStream,
        seen: &mut SendRequests,
        confirm_first: bool,
        lose_reply: bool,
    ) -> Result<(), &'static str> {
        use std::io::Write;
        use std::net::Shutdown;

        // On Windows an accepted socket can inherit the listener's nonblocking mode.
        socket.set_nonblocking(false).map_err(|_| "blocking")?;
        let request = crate::console::read_onebot_fixture_request(&mut socket, SEND_REPORT_TIMEOUT)
            .ok_or("invalid-request")?;
        let body = match request.path.as_str() {
            "/send_group_msg" => {
                seen.sends += 1;
                seen.body_len = request.body.len();
                seen.saw_tail = request.body.ends_with("tail");
                if confirm_first && seen.sends == 1 {
                    r#"{"status":"ok","retcode":0,"data":{"message_id":71}}"#
                } else if lose_reply {
                    // The complete request arrived but no receipt will reach the client.
                    return Ok(());
                } else {
                    r#"{"status":"failed","retcode":1400,"wording":"rejected"}"#
                }
            }
            "/get_login_info" => {
                seen.logins += 1;
                r#"{"status":"ok","retcode":0,"data":{"user_id":81}}"#
            }
            "/get_group_msg_history" => {
                seen.histories += 1;
                r#"{"status":"ok","retcode":0,"data":{"messages":[]}}"#
            }
            _ => return Err("unexpected-action"),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .set_write_timeout(Some(SEND_REPORT_TIMEOUT))
            .map_err(|_| "write-timeout")?;
        socket.write_all(response.as_bytes()).map_err(|_| "write")?;
        socket.flush().map_err(|_| "flush")?;
        socket.shutdown(Shutdown::Write).map_err(|_| "shutdown")
    }

    fn send_report_probe(
        chunks: &[&[u8]],
        half_close: bool,
    ) -> (
        Result<(), &'static str>,
        Duration,
        std::net::TcpStream,
        SendRequests,
    ) {
        use std::io::Write;
        use std::net::{Shutdown, TcpListener, TcpStream};

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let accept_deadline = std::time::Instant::now() + Duration::from_secs(2);
        let (socket, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < accept_deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("send-report accept failed: {e}"),
            }
        };
        for chunk in chunks {
            client.write_all(chunk).unwrap();
        }
        if half_close {
            client.shutdown(Shutdown::Write).unwrap();
        }
        let mut seen = SendRequests::default();
        let start = std::time::Instant::now();
        let result = serve_send_request(socket, &mut seen, false, false);
        let elapsed = start.elapsed();
        (result, elapsed, client, seen)
    }

    #[test]
    fn send_report_fragmented_request() {
        let body = format!("{}tail", "x".repeat(8192));
        let header = format!("Length: {}\r\n\r\n", body.len());
        let (result, _, mut client, seen) = send_report_probe(
            &[
                b"POST /send_group_msg HTTP/1.1\r\nContent-",
                header.as_bytes(),
                &body.as_bytes()[..300],
                &body.as_bytes()[300..],
            ],
            false,
        );
        result.unwrap();
        assert_eq!(seen.body_len, body.len(), "short-body");
        assert!(seen.saw_tail, "missing-tail");
        use std::io::Read;
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        let split = reply
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("response-head");
        assert!(reply.starts_with(b"HTTP/1.1 200 OK\r\n"), "response-status");
        let body = std::str::from_utf8(&reply[split + 4..]).expect("response-encoding");
        assert!(
            matches!(
                crate::onebot::classify_send_reply(200, body),
                Err(crate::onebot::SendError::NotCommitted(_))
            ),
            "not-rejected"
        );
    }

    #[test]
    fn send_report_incomplete_and_invalid_requests() {
        use std::io::Read;
        let short = b"POST /send_group_msg HTTP/1.1\r\nContent-Length: 3\r\n\r\nx";
        let (result, elapsed, mut client, _) = send_report_probe(&[short], false);
        assert_eq!(result, Err("invalid-request"));
        assert!(elapsed >= SEND_REPORT_TIMEOUT, "premature-timeout");
        assert_eq!(client.read(&mut [0]).unwrap(), 0, "timeout-response");

        for request in [
            &short[..],
            b"POST /send_group_msg HTTP/1.1\r\nContent-Length: 3\r\n\r\n\xe4",
            b"POST /send_group_msg HTTP/1.1\r\n\r\n",
            b"POST /send_group_msg HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n",
            b"POST /send_group_msg HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            b"GET /send_group_msg HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            b"POST /send_group_msg\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /send_group_msg HTTP/1.1\r\nBadHeader\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /send_group_msg HTTP/1.1\r\nContent-Length: +2\r\n\r\n{}",
            b"POST /send_group_msg HTTP/1.1\r\nX-Bad: a\x01b\r\nContent-Length: 2\r\n\r\n{}",
            format!(
                "POST /send_group_msg HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
                33 << 20
            )
            .as_bytes(),
        ] {
            let (result, _, mut client, _) = send_report_probe(&[request], true);
            assert_eq!(result, Err("invalid-request"));
            assert_eq!(client.read(&mut [0]).unwrap(), 0, "invalid-response");
        }
    }

    #[test]
    fn send_report_propagation_for_ack_reply_and_multipart_inline() {
        use std::sync::mpsc;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        for (case, answer) in [
            ("ack", "[SILENT]".to_string()),
            ("reply", "reply text".to_string()),
            ("multipart", "x".repeat(crate::chat::QQ_PART_LIMIT + 10)),
        ] {
            for lose_reply in [false, true] {
                let multipart = case == "multipart";
                let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                listener.set_nonblocking(true).unwrap();
                let port = listener.local_addr().unwrap().port();
                let fix = EngineFixture::new(
                    case,
                    "chat",
                    json!({
                        "consoleToken": "synthetic-console-token-474", "ownerQQ": 8808,
                        "allow": {"groups": [42]},
                        "sendDelayMs": 0, "socialV2": {"send": {"forwardLongReplies": {"defaultMode": "off"}}},
                    }),
                );
                std::fs::write(
                    fix.root.join("dependencies.json"),
                    json!({
                        "model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")
                    })
                    .to_string(),
                )
                .unwrap();
                let ctx = RuntimeContext::from_root(&fix.root).unwrap();
                let engine = TurnEngine::new(&ctx, &fix.cfg(), true)
                    .unwrap_or_else(|_| panic!("engine-init"))
                    .with_scripted(Script::sequence(vec![ScriptTurn::answering(&answer)]));
                // Disconnect on return or unwind. The scope joins the listener in both cases.
                let (outcome, seen) = std::thread::scope(|scope| {
                    let (stop, stopped) = mpsc::channel::<()>();
                    let server = scope.spawn(move || {
                        let mut seen = SendRequests::default();
                        loop {
                            match listener.accept() {
                                Ok((socket, _)) => {
                                    serve_send_request(socket, &mut seen, multipart, lose_reply)?
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    if matches!(
                                        stopped.recv_timeout(Duration::from_millis(5)),
                                        Err(mpsc::RecvTimeoutError::Disconnected)
                                    ) {
                                        return Ok::<_, &'static str>(seen);
                                    }
                                }
                                Err(_) => return Err("accept"),
                            }
                        }
                    });
                    let outcome = runtime.block_on(engine.run(TurnRequest {
                        key: "group:42".into(),
                        reason: "chat".into(),
                        inbound: vec![],
                        prompt_refs: vec![],
                        cfg: fix.cfg(),
                        control: TurnControl::default_harness(),
                        payload: TurnPayload::Chat {
                            prompt: crate::chat::Prompt::from("hi"),
                            mode: Mode::ChatOnly,
                            media: vec![],
                            ack: (case == "ack").then(|| "thinking".into()),
                            before_turn: None,
                        },
                    }));
                    drop(stop);
                    (outcome, server.join().unwrap().unwrap())
                });
                let idx = usize::from(multipart);
                assert_eq!(seen.sends, idx + 1, "{case}-sends");
                assert_eq!(seen.logins, usize::from(lose_reply), "{case}-login");
                assert_eq!(seen.histories, usize::from(lose_reply), "{case}-history");
                let records = crate::send_outbox::read_records_waiting(&ctx)
                    .unwrap_or_else(|_| panic!("outbox-read"));
                let purpose = if case == "ack" { "ack" } else { "reply" };
                assert!(
                    records.iter().any(|r| r["k"] == "intent"
                        && r["purpose"] == purpose
                        && r["messages"]
                            .as_array()
                            .is_some_and(|items| items.len() == idx + 1)),
                    "{case}-intent"
                );
                let count = |kind: &str, index: usize| {
                    records
                        .iter()
                        .filter(|r| r["k"] == kind && r["idx"] == index)
                        .count()
                };
                assert_eq!(count("attempt", idx), 1, "{case}-attempt");
                if multipart {
                    assert_eq!(count("attempt", 0), 1, "first-attempt");
                    assert_eq!(count("confirmed", 0), 1, "first-confirmation");
                    assert!(
                        records
                            .iter()
                            .any(|r| r["k"] == "confirmed" && r["messageId"] == 71),
                        "first-id"
                    );
                }
                assert_eq!(count("confirmed", idx), 0, "{case}-unexpected-confirmation");
                if lose_reply {
                    assert_eq!(count("unknown", idx), 1, "{case}-unknown");
                    assert!(
                        matches!(outcome.disposition, TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"),
                        "{case}-pause"
                    );
                } else {
                    assert_eq!(count("not_committed", idx), 1, "{case}-refusal");
                    assert!(
                        matches!(outcome.disposition, TurnDisposition::Failed { .. }),
                        "{case}-failure"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_authority_unavailable_during_poll_does_not_cancel_turn() {
        use std::io::{Read, Write};
        let fix = EngineFixture::new("transient-poll", "chat", json!({
            "consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]},
            "harness": {"model": "fake-m"}
        }));
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(fix.root.join("dependencies.json"), json!({"model": format!("http://127.0.0.1:{port}"), "onebot": "http://127.0.0.1:1"}).to_string()).unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-api-key-474").unwrap();
        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let corrupt_root = fix.root.clone();
        let srv = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 8192];
                        let _ = stream.read(&mut buf);
                        std::fs::write(corrupt_root.join("data/mode.json"), "{corrupt").unwrap();
                        std::thread::sleep(Duration::from_millis(250));
                        std::fs::write(corrupt_root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
                        std::thread::sleep(Duration::from_millis(50));
                        let c1 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]}).to_string();
                        let c2 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
                        let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });

        let outcome = engine.run(TurnRequest {
            key: "group:42".into(),
            reason: "chat".into(),
            inbound: vec![],
            prompt_refs: vec![],
            cfg: ctx.load_config().unwrap(),
            control: TurnControl::default_harness(),
            payload: TurnPayload::Chat {
                prompt: crate::chat::Prompt::from("hi"),
                mode: Mode::ChatOnly,
                media: vec![],
                ack: None,
                before_turn: None,
            },
        }).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Completed { .. }),
            "transient mode.json error during poll must not cancel turn: {outcome:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_chat_text_and_persona_failure_offload_blocking_send_on_current_thread_runtime() {
        let fix = EngineFixture::new("offload-current-thread", "chat", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let payload = TurnPayload::Chat {
            prompt: crate::chat::Prompt::from("hi"),
            mode: Mode::ChatOnly,
            media: vec![],
            ack: None,
            before_turn: None,
        };
        let active = ActiveTurn::new("group:42", "chat", &fix.cfg(), &payload, TurnControl::default_harness());

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let releaser = std::thread::spawn(move || {
            let _chain_guard = crate::recorded_send::send_chain();
            let _ = held_tx.send(());
            std::thread::sleep(Duration::from_millis(250));
        });
        held_rx.recv().unwrap();

        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_ref = ticks.clone();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let ticker = tokio::spawn(async move {
            while done_rx.try_recv().is_err() {
                ticks_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let _ = engine.send_chat_text(&active, "reply", "blocked behind send_chain").await;
        let _ = done_tx.send(());
        ticker.await.unwrap();
        releaser.join().unwrap();
        assert!(
            ticks.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "send_chat_text blocked current_thread tokio reactor (ticks={})",
            ticks.load(std::sync::atomic::Ordering::SeqCst)
        );

        let mut active2 = ActiveTurn::new("group:42", "chat", &fix.cfg(), &payload, TurnControl::default_harness());
        let recorder = crate::turn_ledger::Recorder::begin_reserved2(&fix.context, "group:42", "harness", "chat", "ep1", &[]).unwrap();
        active2.recorder = Some(recorder);
        active2.turn_final = false;
        active2.unsubmitted = false;
        std::fs::write(
            fix.root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "offline fallback"}
                ]}}
            })
            .to_string(),
        )
        .unwrap();

        let (held_tx2, held_rx2) = std::sync::mpsc::channel();
        let releaser2 = std::thread::spawn(move || {
            let _chain_guard = crate::recorded_send::send_chain();
            let _ = held_tx2.send(());
            std::thread::sleep(Duration::from_millis(250));
        });
        held_rx2.recv().unwrap();

        let ticks2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks2_ref = ticks2.clone();
        let (done_tx2, mut done_rx2) = tokio::sync::oneshot::channel::<()>();
        let ticker2 = tokio::spawn(async move {
            while done_rx2.try_recv().is_err() {
                ticks2_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        engine.send_persona_failure_line(&mut active2, None).await;
        let _ = done_tx2.send(());
        ticker2.await.unwrap();
        releaser2.join().unwrap();
        assert!(
            ticks2.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "send_persona_failure_line blocked current_thread tokio reactor (ticks={})",
            ticks2.load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[test]
    fn ledger_pause_persistence_failure_does_not_mark_turn_final() {
        let fix = EngineFixture::new("pause-persist-fail", "reserved2", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let payload = TurnPayload::Reserved2 {
            harness_prompt: "hi".into(),
            self_identity: None,
            dispatch_token: None,
            dispatch_deadline: None,
            dispatch_wake: None,
            retries_remaining: Some(false),
        };
        let mut active = ActiveTurn::new("group:42", "atMention", &fix.cfg(), &payload, TurnControl::default_harness());
        let recorder = crate::turn_ledger::Recorder::begin_reserved2(&fix.context, "group:42", "harness", "atMention", "ep1", &[]).unwrap();
        active.recorder = Some(recorder);
        active.turn_final = false;
        // Corrupt conversations.db so turn.unknown fails.
        std::fs::write(fix.root.join("data/conversations.db"), b"not sqlite").unwrap();
        engine.pause_unknown(&mut active, "send-unresolved", "detail");
        assert!(
            !active.turn_final,
            "pause_unknown must not set turn_final=true when ledger persistence fails"
        );
        engine.finish_turn(&mut active, "failed", "detail");
        assert!(
            !active.turn_final,
            "finish_attempt/finish_turn must not set turn_final=true when ledger persistence fails"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persona_failure_line_unknown_returns_paused_instead_of_failed() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let srv = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        if req.contains("get_group_msg_history") || req.contains("get_friend_msg_history") {
                            let body = r#"{"status":"ok","retcode":0,"data":{"messages":[]}}"#;
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                        } else {
                            drop(stream);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });

        let fix = EngineFixture::new("persona-unknown", "chat", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
        std::fs::write(fix.root.join("dependencies.json"), json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
        set_fixture_failure_line(&fix);
        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap()
            .with_scripted(Script::sequence(vec![ScriptTurn::failing("model/backend boom", true)]));
        let outcome = engine.run(TurnRequest {
            key: "group:42".into(), reason: "chat".into(), inbound: vec![], prompt_refs: vec![],
            cfg: ctx.load_config().unwrap(), control: TurnControl::default_harness(),
            payload: TurnPayload::Chat { prompt: crate::chat::Prompt::from("hi"), mode: Mode::ChatOnly, media: vec![], ack: None, before_turn: None },
        }).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"),
            "unknown persona failureLine send must pause turn instead of failing: {outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_answer_unavailable_authority_fails_instead_of_cancelling() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let fix = EngineFixture::new("post-unavail", "chat", json!({
            "consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]},
            "harness": {"model": "fake-m"}
        }));
        std::fs::write(fix.root.join("dependencies.json"), json!({"model": format!("http://127.0.0.1:{port}"), "onebot": "http://127.0.0.1:1"}).to_string()).unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-api-key-474").unwrap();

        let corrupt_root = fix.root.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let srv = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 8192];
                        let _ = stream.read(&mut buf);
                        let c1 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]}).to_string();
                        let c2 = json!({"id":"fake","object":"chat.completion.chunk","model":"fake","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
                        // Corrupt mode.json right before finishing the response so post-answer check observes Unavailable.
                        std::fs::write(corrupt_root.join("data/mode.json"), "{corrupt").unwrap();
                        let sse = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });

        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap();
        let outcome = engine.run(TurnRequest {
            key: "group:42".into(),
            reason: "chat".into(),
            inbound: vec![],
            prompt_refs: vec![],
            cfg: ctx.load_config().unwrap(),
            control: TurnControl::default_harness(),
            payload: TurnPayload::Chat {
                prompt: crate::chat::Prompt::from("hi"),
                mode: Mode::ChatOnly,
                media: vec![],
                ack: None,
                before_turn: None,
            },
        }).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Failed { .. }),
            "post-answer Unavailable authority must fail instead of cancelling: {outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reserved2_harness_turn_shares_one_memory_store_across_recall_tools_and_hit_count() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_body(socket: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                buf.extend_from_slice(&tmp[..n]);
            }
            String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned()
        }

        let console_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let console_port = console_listener.local_addr().unwrap().port();
        let console_srv = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), console_listener.accept())
                .await
                .unwrap()
                .unwrap();
            let _ = read_http_body(&mut socket).await;
            let body = "null";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_port = model_listener.local_addr().unwrap().port();
        let gate_root = std::sync::Arc::new(std::sync::OnceLock::<std::path::PathBuf>::new());
        let gate_root_srv = std::sync::Arc::clone(&gate_root);
        let model_srv = tokio::spawn(async move {
            let mut requests = Vec::new();
            let tool_calls = vec![
                json!({
                    "index": 0,
                    "id": "call-mem-write",
                    "type": "function",
                    "function": {
                        "name": "memory_write",
                        "arguments": json!({"key": "group:42", "token": "", "content": "turn tool added note", "kind": "fact", "subject": "tool-note"}).to_string()
                    }
                }),
                json!({
                    "index": 1,
                    "id": "call-mem-search",
                    "type": "function",
                    "function": {
                        "name": "memory_search",
                        "arguments": json!({"key": "group:42", "token": "", "query": "turn tool added note"}).to_string()
                    }
                }),
            ];
            let sse_1 = {
                let c1 = json!({"id":"fake-352","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":tool_calls},"finish_reason":null}]});
                let c2 = json!({"id":"fake-352","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}});
                let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            let sse_2 = {
                let c1 = json!({"id":"fake-352","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
                let c2 = json!({"id":"fake-352","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":18,"completion_tokens":2,"total_tokens":20}});
                let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
            };
            for response in [sse_1, sse_2] {
                let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                requests.push(read_http_body(&mut socket).await);
                if let Some(root) = gate_root_srv.get() {
                    let lock_path = root.join("data/locks/restore-writers.lock");
                    if lock_path.exists() {
                        let f = std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&lock_path)
                            .unwrap();
                        assert!(
                            f.try_lock().is_ok(),
                            "restore-writers.lock must never be held across model HTTP requests"
                        );
                    }
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            requests
        });

        let fix = EngineFixture::new(
            "352-single-store",
            "reserved2",
            json!({
                "consoleToken": "synthetic-console-token-352",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-m", "summaries": false},
                "memory": {"enabled": true}
            }),
        );
        let _ = gate_root.set(fix.root.clone());
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({
                "model": format!("http://127.0.0.1:{model_port}"),
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-api-key-352").unwrap();
        let key = "group:42";
        let token = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
        crate::conversation_state::update_raw(&fix.context, |state| {
            state["conversations"][key]["unread"] = json!([{"text": "recalled seed memory"}]);
            Ok(())
        })
        .unwrap();
        let cfg = fix.cfg();
        let seed_id = {
            let seed_store = crate::memory::open_store(&fix.context, &cfg).unwrap();
            seed_store
                .for_reader(key)
                .write(&crate::memory::NewMemory {
                    owner_type: "session",
                    scope: Some("group"),
                    kind: "fact",
                    subject: Some("seed"),
                    content: "recalled seed memory",
                    tags: None,
                    source: "fixture",
                    importance: 0.8,
                })
                .unwrap()
                .id
        };

        let ctx = RuntimeContext::from_root(&fix.root)
            .unwrap()
            .with_console_port(console_port);
        let probe = crate::memory::install_open_probe(&ctx);
        let engine = TurnEngine::new(&ctx, &cfg, true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;

        let _ = console_srv.await;
        let requests = model_srv.await.unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Completed { .. }),
            "expected completed turn: {outcome:?}"
        );
        assert!(
            requests[0].contains("recalled seed memory"),
            "wake prompt must include recalled seed memory: {}",
            requests[0]
        );
        let req2: Value = serde_json::from_str(&requests[1]).unwrap();
        let tool_replies: Vec<&str> = req2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(tool_replies.len(), 2, "expected 2 tool responses: {req2}");
        assert!(
            tool_replies[0].contains("已记住"),
            "memory_write tool must succeed: {}",
            tool_replies[0]
        );
        assert!(
            tool_replies[1].contains("turn tool added note"),
            "in-turn memory_search must find memory written by memory_write: {}",
            tool_replies[1]
        );
        let opens = probe.opens();
        drop(probe);
        let verify_store = crate::memory::open_store(&ctx, &cfg).unwrap();
        let recalled_hits = crate::memory::recall(
            &verify_store.for_reader(key),
            "recalled seed memory",
            None,
            5,
            &[],
        )
        .unwrap();
        let seed_row = recalled_hits.iter().find(|h| h.id == seed_id).unwrap();
        assert_eq!(seed_row.hits, 1, "delivery must count one hit on recalled seed memory");
        assert!(
            (1..=8).contains(&opens),
            "reserved2 harness turn must use bounded short-lived MemoryStore opens (got {opens})"
        );
    }

    #[tokio::test]
    async fn seam1_turn_engine_group_request_injects_visible_speaker_cards_hides_private_and_opens_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_body(socket: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                buf.extend_from_slice(&tmp[..n]);
            }
            String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned()
        }

        let console_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let console_port = console_listener.local_addr().unwrap().port();
        let console_srv = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), console_listener.accept())
                .await
                .unwrap()
                .unwrap();
            let _ = read_http_body(&mut socket).await;
            let body = "null";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_port = model_listener.local_addr().unwrap().port();
        let model_srv = tokio::spawn(async move {
            let mut requests = Vec::new();
            let c1 = json!({"id":"fake-seam1","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
            let c2 = json!({"id":"fake-seam1","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":18,"completion_tokens":2,"total_tokens":20}});
            let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
            let sse = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
                .await
                .unwrap()
                .unwrap();
            requests.push(read_http_body(&mut socket).await);
            socket.write_all(sse.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
            requests
        });

        let fix = EngineFixture::new(
            "seam1-cards-single-store",
            "reserved2",
            json!({
                "consoleToken": "synthetic-console-token-seam1",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-m", "summaries": false},
                "memory": {"enabled": true}
            }),
        );
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({
                "model": format!("http://127.0.0.1:{model_port}"),
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-api-key-seam1").unwrap();
        let key = "group:42";
        let token = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
        crate::conversation_state::update_raw(&fix.context, |state| {
            state["conversations"][key]["unread"] = json!([
                {"userId": 1100, "sender": "Alice", "text": "早上好", "time": 1000},
                {"userId": 2200, "sender": "Bob", "text": "我也来了", "time": 2000}
            ]);
            Ok(())
        })
        .unwrap();
        let cfg = fix.cfg();
        {
            let seed_store = crate::memory::open_store(&fix.context, &cfg).unwrap();
            seed_store
                .for_reader(key)
                .save_card_version(&crate::memory::DigestCardWrite {
                    person_id: "1100",
                    scope: key,
                    summary: "喜欢咖啡和Rust",
                    provenance: "inference",
                    pending: false,
                    source_run: Some("seed-seam1"),
                    clear_active: false,
                    superseded_evidence_ids: &[],
                    evidence: &[crate::memory::CardEvidenceInput {
                        conversation: key.into(),
                        scope: "group".into(),
                        message_seq: Some(1),
                        quote: "早上好".into(),
                        owner_fact: false,
                    }],
                })
                .unwrap();
            seed_store
                .for_reader("private:8808")
                .save_card_version(&crate::memory::DigestCardWrite {
                    person_id: "2200",
                    scope: key,
                    summary: "PRIVATE-LEAK-CARD-SECRET",
                    provenance: "inference",
                    pending: false,
                    source_run: Some("seed-seam1"),
                    clear_active: false,
                    superseded_evidence_ids: &[],
                    evidence: &[crate::memory::CardEvidenceInput {
                        conversation: "private:8808".into(),
                        scope: "private".into(),
                        message_seq: Some(2),
                        quote: "owner secret note".into(),
                        owner_fact: false,
                    }],
                })
                .unwrap();
        }

        let ctx = RuntimeContext::from_root(&fix.root)
            .unwrap()
            .with_console_port(console_port);
        let probe = crate::memory::install_open_probe(&ctx);
        let engine = TurnEngine::new(&ctx, &cfg, true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;

        let _ = console_srv.await;
        let requests = model_srv.await.unwrap();
        assert!(
            matches!(outcome.disposition, TurnDisposition::Completed { .. }),
            "expected completed turn: {outcome:?}"
        );
        assert!(
            requests[0].contains("【对群友的印象卡】") && requests[0].contains("喜欢咖啡和Rust"),
            "group model request must inject visible speaker card: {}",
            requests[0]
        );
        assert!(
            !requests[0].contains("PRIVATE-LEAK-CARD-SECRET"),
            "group model request must never leak private-evidence card: {}",
            requests[0]
        );
        assert_eq!(
            probe.opens(),
            2,
            "share the first store for cards and briefing, then recheck visibility at submission"
        );
    }

    #[tokio::test]
    async fn reserved2_briefing_without_snapshot_preserves_spans_and_strips_cfg_on_replay() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_body(socket: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                buf.extend_from_slice(&tmp[..n]);
            }
            String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned()
        }

        let console_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let console_port = console_listener.local_addr().unwrap().port();
        let console_srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(10), console_listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let _ = read_http_body(&mut socket).await;
                let body = "null";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_port = model_listener.local_addr().unwrap().port();
        let model_srv = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let c1 = json!({"id":"fake-snap0","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
                let c2 = json!({"id":"fake-snap0","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
                let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                requests.push(read_http_body(&mut socket).await);
                socket.write_all(response.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            requests
        });

        let fix = EngineFixture::new(
            "briefing-no-snapshot-replay",
            "reserved2",
            json!({
                "consoleToken": "synthetic-console-token-snap0",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-m", "summaries": false},
                "socialV2": {"context": {"inlineWakeMessages": false, "stripFromModelText": []}},
                "memory": {"enabled": false}
            }),
        );
        std::fs::write(
            fix.root.join("config/model-text-blacklist.json"),
            r#"{"strip":["不能"]}"#,
        )
        .unwrap();
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({
                "model": format!("http://127.0.0.1:{model_port}"),
                "onebot": "http://127.0.0.1:1"
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            fix.root.join("config/harness-api-key"),
            "synthetic-api-key-snap0",
        )
        .unwrap();
        let key = "group:42";
        let token = crate::social_state::ensure_or_rotate(&fix.context, key, false).unwrap();
        let ctx = RuntimeContext::from_root(&fix.root)
            .unwrap()
            .with_console_port(console_port);
        let cfg1 = ctx.load_config().unwrap();
        let engine = TurnEngine::new(&ctx, &cfg1, true).unwrap();
        let outcome1 = engine
            .run(TurnRequest {
                key: key.into(),
                reason: "CFGSECRET".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg1,
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: Some(token.clone()),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;
        assert!(
            matches!(outcome1.disposition, TurnDisposition::Completed { .. }),
            "first turn must complete: {outcome1:?}"
        );

        let mut cfg2 = ctx.load_config().unwrap();
        cfg2["socialV2"]["context"]["stripFromModelText"] = json!(["CFGSECRET"]);
        ctx.write_atomic(
            crate::runtime::RuntimeArea::Config,
            "config.json",
            cfg2.to_string().as_bytes(),
        )
        .unwrap();
        let engine2 = TurnEngine::new(&ctx, &cfg2, true).unwrap();
        let outcome2 = engine2
            .run(TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg2,
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;
        assert!(
            matches!(outcome2.disposition, TurnDisposition::Completed { .. }),
            "second turn must complete: {outcome2:?}"
        );

        let _ = console_srv.await;
        let requests = model_srv.await.unwrap();
        let req2: Value = serde_json::from_str(&requests[1]).unwrap();
        let user_texts: Vec<&str> = req2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(user_texts.len(), 2, "expected replayed + current user message: {req2}");
        assert!(
            user_texts[0].contains(crate::prompt::BRIEFING_RETRIEVAL_TEXT),
            "replayed reserved2 briefing without snapshot must preserve instruction_spans: {}",
            user_texts[0]
        );
        assert!(
            !user_texts[0].contains("CFGSECRET"),
            "replayed reserved2 briefing without snapshot must apply config stripFromModelText: {}",
            user_texts[0]
        );
    }

    #[test]
    fn turn_engine_masks_distinct_onebot11_ws_access_token_without_duplicating_http_token() {
        let fix = EngineFixture::new(
            "ws-token-secret",
            "chat",
            json!({
                "consoleToken": "fixture-console-token",
                "gateway": {
                    "kind": "onebot11",
                    "accessToken": "http-only-secret",
                    "wsAccessToken": "ws-only-secret"
                }
            }),
        );
        let _engine = TurnEngine::new(&fix.context, &fix.cfg(), false).unwrap();
        let secrets = crate::pipeline::outbound_secrets(&fix.context, &fix.cfg());
        assert!(secrets.contains(&"http-only-secret".to_string()));
        assert!(secrets.contains(&"ws-only-secret".to_string()));

        let same = json!({
            "consoleToken": "fixture-console-token",
            "gateway": {
                "kind": "onebot11",
                "accessToken": "shared-secret",
                "wsAccessToken": "shared-secret"
            }
        });
        let _same_engine = TurnEngine::new(&fix.context, &same, false).unwrap();
        assert_eq!(
            crate::pipeline::outbound_secrets(&fix.context, &same)
                .iter()
                .filter(|s| s.as_str() == "shared-secret")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn retired_cli_backend_pin_fails_closed_without_harness_fallback() {
        use std::net::TcpListener;

        let model_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        model_listener.set_nonblocking(true).unwrap();
        let model_port = model_listener.local_addr().unwrap().port();

        let fix = EngineFixture::new(
            "retired-cli-pin",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-chat"}
            }),
        );
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({"model": format!("http://127.0.0.1:{model_port}"), "onebot": "http://127.0.0.1:1"}).to_string(),
        )
        .unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "fixture-key").unwrap();
        let context = RuntimeContext::from_root(&fix.root).unwrap();

        for dormant in [
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]}}),
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]},
                   "backends": {"default": "dsh", "list": [{"id": "legacy-cli", "kind": "cli", "cmd": "x"}], "mcpRustBridge": true}}),
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]},
                   "backends": {"default": "harness"}}),
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]},
                   "backends": {"default": "   "}}),
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]},
                   "backends": {"sessions": {"group:42": "harness"}}}),
            json!({"consoleToken": "fixture-token", "ownerQQ": 8808, "allow": {"groups": [42]},
                   "backends": {"sessions": {"group:42": "dsh"}}}),
        ] {
            for mode in [Mode::Mimic, Mode::ChatOnly, Mode::ClosedAgent] {
                assert_eq!(
                    Engine::selected(&context, &dormant, "group:42", mode),
                    Ok(Engine::Harness),
                    "dormant config must keep running on Harness ({mode}): {dormant}"
                );
            }
        }

        for (label, backends) in [
            ("session-pin", json!({"sessions": {"group:42": "legacy-cli"}})),
            ("default-cli", json!({"default": "legacy-cli"})),
        ] {
            let cfg = json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "harness": {"model": "fake-chat"},
                "backends": backends
            });
            std::fs::write(fix.root.join("config/config.json"), cfg.to_string()).unwrap();

            let err = Engine::selected(&context, &cfg, "group:42", Mode::Mimic).unwrap_err();
            assert!(
                err.contains("retired") && err.contains("legacy-cli"),
                "{label}: expected retirement diagnostic, got: {err}"
            );
            let chat_err = Engine::selected(&context, &cfg, "group:42", Mode::ChatOnly).unwrap_err();
            assert!(
                chat_err.contains("retired") && chat_err.contains("legacy-cli"),
                "{label} chat: expected retirement diagnostic, got: {chat_err}"
            );

            let engine = TurnEngine::new(&context, &cfg, true).unwrap();
            let outcome = engine
                .run(TurnRequest {
                    key: "group:42".into(),
                    reason: "atMention".into(),
                    inbound: vec![],
                    prompt_refs: vec![],
                    cfg: cfg.clone(),
                    control: TurnControl::default_harness(),
                    payload: TurnPayload::Reserved2 {
                        harness_prompt: String::new(),
                        self_identity: None,
                        dispatch_token: None,
                        dispatch_deadline: None,
                        dispatch_wake: None,
                        retries_remaining: Some(false),
                    },
                })
                .await;
            assert!(
                matches!(
                    outcome.disposition,
                    TurnDisposition::Failed {
                        attribution: FailureAttribution::BridgeFailure { ref message },
                        unsubmitted: true,
                        ..
                    } if message.contains("retired") && message.contains("legacy-cli")
                ),
                "{label}: pinned CLI turn must fail closed without Harness fallback: {outcome:?}"
            );
            assert!(
                matches!(model_listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{label}: failed-closed CLI pin must not contact Harness model endpoint"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t327_historical_intent_without_batch_does_not_block_persona_failure_line_and_refusal_timeout_stay_silent() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent_messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_ref = sent_messages.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let srv = std::thread::spawn(move || {
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut tmp) {
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let hdr_end = hdr_end + 4;
                                let headers = String::from_utf8_lossy(&buf[..hdr_end]).to_ascii_lowercase();
                                let content_len = headers
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                                    .unwrap_or(0);
                                if buf.len() >= hdr_end + content_len {
                                    break;
                                }
                            }
                        }
                        let req = String::from_utf8_lossy(&buf).into_owned();
                        if req.contains("send_group_msg") {
                            if let Some(idx) = req.find("\r\n\r\n") {
                                let body_str = &req[idx + 4..];
                                if let Ok(val) = serde_json::from_str::<Value>(body_str) {
                                    if let Some(msg) = val.get("message").and_then(Value::as_str) {
                                        sent_ref.lock().unwrap().push(msg.to_string());
                                    } else if let Some(segs) = val.get("message").and_then(Value::as_array) {
                                        let text: String = segs
                                            .iter()
                                            .filter_map(|s| s.pointer("/data/text").and_then(Value::as_str))
                                            .collect();
                                        if !text.is_empty() {
                                            sent_ref.lock().unwrap().push(text);
                                        }
                                    }
                                }
                            }
                        }
                        let body = r#"{"status":"ok","retcode":0,"data":{"message_id":777}}"#;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });

        let fix = EngineFixture::new(
            "327-outbox-scope",
            "chat",
            json!({"consoleToken": "synthetic-console-token-327", "ownerQQ": 8808, "allow": {"groups": [42]}, "socialV2": {"turnTimeoutSecs": 1}}),
        );
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string(),
        )
        .unwrap();
        std::fs::write(
            fix.root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "offline fallback"}
                ]}}
            })
            .to_string(),
        )
        .unwrap();

        let ctx = RuntimeContext::from_root(&fix.root).unwrap();
        // Pre-mint the conversation token so we can seed a same-epoch historical intent before turn_began
        // as well as a prior-epoch historical intent, both lacking `batch`.
        let token = crate::social_state::ensure_or_rotate(&ctx, "group:42", false).unwrap();
        let cur_epoch = crate::send_outbox::token_epoch(&token);
        crate::send_outbox::append_record(
            &ctx,
            &json!({"k": "intent", "key": "group:42", "epoch": "prior-epoch", "messages": ["legacy1"], "t": 100}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &ctx,
            &json!({"k": "intent", "key": "group:42", "epoch": cur_epoch, "messages": ["legacy2"], "t": 200}),
        )
        .unwrap();

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let timeout_release = Arc::new(tokio::sync::Notify::new());
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true)
            .unwrap()
            .with_scripted(Script::sequence(vec![
                // 1) Terminal route exhaustion -> must send persona failureLine despite historical missing-batch intents.
                ScriptTurn::failing("model/backend boom", true),
                // 2) Upstream policy refusal -> must stay silent (no persona failureLine).
                ScriptTurn {
                    route_failures: vec![ScriptRouteFailure {
                        route: "primary".into(),
                        model: "model-a".into(),
                        provider: "openai".into(),
                        summary: "model/backend refusal (SAFETY)".into(),
                        model_call: 1,
                        message_refs: vec![],
                        rpc_id: None,
                    }],
                    result: ScriptResult::Fail {
                        message: "model/backend refusal (SAFETY)".into(),
                        route_chain_exhausted: true,
                    },
                    ..Default::default()
                },
                // 3) Dispatched timeout (cancelled by turnTimeout while in flight) -> must stay silent.
                ScriptTurn {
                    started_tx: Some(Arc::new(Mutex::new(Some(started_tx)))),
                    release_rx: Some(timeout_release.clone()),
                    result: ScriptResult::Fail {
                        message: "model/backend timeout (TIMEOUT)".into(),
                        route_chain_exhausted: false,
                    },
                    ..Default::default()
                },
                // 4) Non-exhausted dispatched timeout -> must stay silent.
                ScriptTurn {
                    result: ScriptResult::Fail {
                        message: "model/backend timeout (TIMEOUT)".into(),
                        route_chain_exhausted: false,
                    },
                    ..Default::default()
                },
            ]));

        let make_req = |control: TurnControl| TurnRequest {
            key: "group:42".into(),
            reason: "chat".into(),
            inbound: vec![],
            prompt_refs: vec![],
            cfg: fix.cfg(),
            control,
            payload: TurnPayload::Chat {
                prompt: crate::chat::Prompt::from("hi"),
                mode: Mode::ChatOnly,
                media: vec![],
                ack: None,
                before_turn: None,
            },
        };

        let failed = engine.run(make_req(TurnControl::default_harness())).await;
        assert!(matches!(failed.disposition, TurnDisposition::Failed { .. }), "{failed:?}");
        assert_eq!(
            sent_messages.lock().unwrap().as_slice(),
            ["offline fallback"],
            "historical intents lacking batch must not block persona failureLine on later turns"
        );

        let refused = engine.run(make_req(TurnControl::default_harness())).await;
        assert!(matches!(
            refused.disposition,
            TurnDisposition::Failed {
                attribution: FailureAttribution::PolicyRefusal { .. },
                ..
            }
        ));

        let timeout_ctl = TurnControl::default_harness();
        let ctl_clone = timeout_ctl.clone();
        let canceler = tokio::spawn(async move {
            started_rx.await.unwrap();
            ctl_clone.cancel("turnTimeout");
        });
        let timed_out = engine.run(make_req(timeout_ctl)).await;
        canceler.await.unwrap();
        assert!(
            matches!(timed_out.disposition, TurnDisposition::Cancelled { .. }),
            "dispatched timeout must cancel without persona failureLine: {timed_out:?}"
        );

        let unexhausted_timeout = engine.run(make_req(TurnControl::default_harness())).await;
        assert!(matches!(
            unexhausted_timeout.disposition,
            TurnDisposition::Failed { .. }
        ));

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();

        assert_eq!(
            sent_messages.lock().unwrap().as_slice(),
            ["offline fallback"],
            "policy refusal and dispatched timeout must stay silent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_harness_offloads_route_and_store_preparation_on_current_thread_runtime() {
        let fix = EngineFixture::new(
            "run-harness-offload",
            "chat",
            json!({
                "consoleToken": "synthetic-console-token-269",
                "ownerQQ": 8808,
                "allow": {"groups": [42]}
            }),
        );
        crate::settings::apply(
            &fix.context,
            "harness.model",
            &json!("fake-chat"),
            "administrator",
            "console",
        )
        .unwrap();
        let cfg = fix.cfg();
        let engine = TurnEngine::new(&fix.context, &cfg, true).unwrap();
        crate::harness::routes::set_selected_hook_for_test(|| {
            std::thread::sleep(Duration::from_millis(250));
        });

        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_ref = ticks.clone();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let ticker = tokio::spawn(async move {
            while done_rx.try_recv().is_err() {
                ticks_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let outcome = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "chat".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg,
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("hi"),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;

        let _ = done_tx.send(());
        ticker.await.unwrap();

        assert!(
            matches!(outcome.disposition, TurnDisposition::Failed { .. }),
            "expected fast config/key failure after store read: {outcome:?}"
        );
        assert!(
            ticks.load(std::sync::atomic::Ordering::SeqCst) >= 5,
            "run_harness blocked current_thread tokio reactor while waiting in routes::selected (ticks={})",
            ticks.load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deliver_chat_reply_blocks_dynamic_secrets_added_after_engine_start() {
        let initial_cfg = json!({
            "consoleToken": "fixture-initial-console-token",
            "ownerQQ": 8808,
            "allow": {"groups": [42]}
        });
        let fix = EngineFixture::new("deliver-dynamic-secrets", "chat", initial_cfg.clone());
        let engine = TurnEngine::new(&fix.context, &initial_cfg, true).unwrap();
        let payload = TurnPayload::Chat {
            prompt: crate::chat::Prompt::from("hi"),
            mode: Mode::ChatOnly,
            media: vec![],
            ack: None,
            before_turn: None,
        };
        let mut active = ActiveTurn::new(
            "group:42",
            "chat",
            &initial_cfg,
            &payload,
            TurnControl::default_harness(),
        );

        let db_harness_key = "dyn-db-harness-secret-alpha";
        crate::settings::apply(
            &fix.context,
            crate::settings::HARNESS_API_KEY.key,
            &json!(db_harness_key),
            "fixture-admin",
            "console",
        )
        .unwrap();
        let web_search_key = "dyn-web-search-secret-beta";
        crate::settings::apply(
            &fix.context,
            crate::settings::WEB_SEARCH_API_KEY.key,
            &json!(web_search_key),
            "fixture-admin",
            "console",
        )
        .unwrap();
        let disk_harness_key = "dyn-disk-harness-secret-gamma";
        std::fs::write(fix.root.join("config/harness-api-key"), disk_harness_key).unwrap();
        let rotated_console_token = "dyn-rotated-console-secret-delta";
        std::fs::write(
            fix.root.join("config/config.json"),
            json!({
                "consoleToken": rotated_console_token,
                "ownerQQ": 8808,
                "allow": {"groups": [42]}
            })
            .to_string(),
        )
        .unwrap();
        let conv_session_token =
            crate::social_state::ensure_or_rotate(&fix.context, "group:42", false).unwrap();
        let other_session_token =
            crate::social_state::ensure_or_rotate(&fix.context, "group:43", false).unwrap();

        for secret in [
            db_harness_key,
            web_search_key,
            disk_harness_key,
            rotated_console_token,
            conv_session_token.as_str(),
            other_session_token.as_str(),
        ] {
            let activity_before = std::fs::read_to_string(fix.root.join("data/qq-activity.log"))
                .unwrap_or_default()
                .len();
            let outcome = engine
                .deliver_chat_reply(
                    &mut active,
                    &initial_cfg,
                    "completed",
                    &format!("leaking {secret}"),
                    false,
                )
                .await;
            assert!(
                matches!(outcome, DeliveryOutcome::Ok),
                "blocked reply must return Ok without calling OneBot: {outcome:?}"
            );
            let activity_after =
                std::fs::read_to_string(fix.root.join("data/qq-activity.log")).unwrap_or_default();
            assert!(
                activity_after[activity_before..].contains("对外发送已被安全规则拦下"),
                "expected outbound block in qq-activity.log for secret {secret}: {activity_after}"
            );
            assert!(
                !activity_after.contains(secret),
                "qq-activity.log must not record blocked secret {secret}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_persona_failure_line_probe_blocks_dynamic_harness_keys() {
        let initial_cfg = json!({
            "consoleToken": "fixture-initial-console-token",
            "ownerQQ": 8808,
            "allow": {"groups": [42]}
        });
        let fix = EngineFixture::new("persona-dynamic-secrets", "reserved2", initial_cfg.clone());
        let engine = TurnEngine::new(&fix.context, &initial_cfg, true).unwrap();
        let token = crate::social_state::ensure_or_rotate(&fix.context, "group:42", false).unwrap();
        let epoch = crate::send_outbox::token_epoch(&token);
        let payload = TurnPayload::Reserved2 {
            harness_prompt: "hi".into(),
            self_identity: None,
            dispatch_token: None,
            dispatch_deadline: None,
            dispatch_wake: None,
            retries_remaining: Some(false),
        };
        let mut active = ActiveTurn::new(
            "group:42",
            "atMention",
            &initial_cfg,
            &payload,
            TurnControl::default_harness(),
        );
        active.turn_token = token;
        active.turn_epoch = epoch.clone();
        active.turn_epochs = vec![epoch.clone()];
        let recorder = crate::turn_ledger::Recorder::begin_reserved2(
            &fix.context,
            "group:42",
            "harness",
            "atMention",
            &epoch,
            &[],
        )
        .unwrap();
        active.recorder = Some(recorder);

        let write_failure_line = |line: &str| {
            std::fs::write(
                fix.root.join("data/personas.json"),
                json!({
                    "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                    "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                        {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": line}
                    ]}}
                })
                .to_string(),
            )
            .unwrap();
        };

        let db_harness_key = "dyn-persona-db-harness-key";
        crate::settings::apply(
            &fix.context,
            crate::settings::HARNESS_API_KEY.key,
            &json!(db_harness_key),
            "fixture-admin",
            "console",
        )
        .unwrap();
        write_failure_line(&format!("sorry {db_harness_key}"));
        let probe = active.probe();
        let eng = engine.clone();
        let report_db = tokio::task::spawn_blocking(move || eng.send_persona_failure_line_probe(&probe))
            .await
            .unwrap();
        assert_eq!(
            report_db.error.as_deref(),
            Some("persona failure line blocked by outbound policy"),
            "expected DB harness.apiKey leak to be blocked: {report_db:?}"
        );

        let disk_harness_key = "dyn-persona-disk-harness-key";
        std::fs::write(fix.root.join("config/harness-api-key"), disk_harness_key).unwrap();
        write_failure_line(&format!("sorry {disk_harness_key}"));
        let probe = active.probe();
        let eng = engine.clone();
        let report_disk = tokio::task::spawn_blocking(move || eng.send_persona_failure_line_probe(&probe))
            .await
            .unwrap();
        assert_eq!(
            report_disk.error.as_deref(),
            Some("persona failure line blocked by outbound policy"),
            "expected config/harness-api-key leak to be blocked: {report_disk:?}"
        );
    }

    #[test]
    fn service_loss_ledger_rechecks_last_explicit_entry_and_retains_independent_grants() {
        check_ledger_permission_change(Mode::ChatOnly, false);
        check_ledger_permission_change(Mode::ClosedAgent, false);
        check_ledger_permission_change(Mode::Mimic, false);
    }

    #[test]
    fn service_loss_ledger_rechecks_chat_deny() {
        check_ledger_permission_change(Mode::ChatOnly, true);
    }

    #[test]
    fn service_loss_ledger_rechecks_mimic_deny() {
        check_ledger_permission_change(Mode::Mimic, true);
    }

    fn check_ledger_permission_change(mode: Mode, deny: bool) {
        let key = "private:91";
        let mut config = json!({
            "consoleToken":"synthetic-current-grant", "ownerQQ":92, "allowAllWhenEmpty":true,
            "allow":{"privates":[91]}
        });
        if deny {
            config["rollout"] = json!({"rustGroups":[key]});
        }
        let fix = EngineFixture::new("current-grant", mode.as_str(), config);
        if mode == Mode::ClosedAgent {
            std::fs::write(fix.root.join("data/closed-agent-owner.json"), br#"{"ownerQQ":91}"#).unwrap();
        }
        let cfg = fix.cfg();
        assert!(crate::live_bridge::replay_admitted(mode, &cfg, key));
        let engine = TurnEngine::new(&fix.context, &cfg, false).unwrap();
        let payload = if mode == Mode::Mimic {
            TurnPayload::Reserved2 {
                harness_prompt: String::new(), self_identity: None, dispatch_token: None,
                dispatch_deadline: None, dispatch_wake: None, retries_remaining: None,
            }
        } else {
            TurnPayload::Chat {
                prompt: crate::chat::Prompt::from("pending"), mode, media: vec![], ack: None, before_turn: None,
            }
        };
        let mut active = ActiveTurn::new(key, "private", &cfg, &payload, TurnControl::default_harness());
        active.admission = Some(crate::social_state::capture_admission(&fix.context, key).unwrap());
        active.journal_bound = true;
        let writer = fix.context.clone();
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            let (setting, value) = if deny { ("deny.private", json!([91])) } else { ("allow.private", json!([])) };
            crate::settings::apply(&writer, setting, &value, "administrator", "console").unwrap();
        }));
        let result = engine.begin_ledger_turn(
            &mut active, "harness", mode == Mode::Mimic, vec![format!("{key}|message:1")], None,
        );
        let reopened = RuntimeContext::from_root(&fix.root).unwrap();
        let after = reopened.load_config().unwrap();
        assert_eq!(cfg.pointer("/rollout/rustGroups"), after.pointer("/rollout/rustGroups"));
        assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 0);
        assert!(!crate::social_state::inbound_admitted(&after, key));
        let retained = !deny && mode != Mode::Mimic;
        assert_eq!(crate::live_bridge::replay_admitted(mode, &after, key), retained);
        if retained {
            assert!(result.is_ok(), "independent {mode} permission was lost");
        } else {
            assert!(matches!(result, Err(LedgerAdmissionError::Cancelled(_))),
                "withdrawn {mode} permission reached the ledger, deny={deny}");
        }
        assert_eq!(crate::social_state::token(&reopened, key).unwrap().is_some(), retained);
        assert_eq!(crate::turn_ledger::read_turns(&reopened).unwrap().len(), usize::from(retained));
    }

    #[test]
    fn service_loss_after_preliminary_admission_cannot_initialize_or_hold_a_turn() {
        let key = "group:91";
        for mode in [Mode::ChatOnly, Mode::Mimic] {
            for blocked in [false, true] {
                let fix = EngineFixture::new("service-admission", mode.as_str(), json!({
                    "consoleToken":"synthetic-service-admission", "allow":{"groups":[91]},
                    "rollout":{"rustGroups":[key]}
                }));
                let cfg = fix.cfg();
                let engine = TurnEngine::new(&fix.context, &cfg, false).unwrap();
                let payload = if mode == Mode::ChatOnly {
                    TurnPayload::Chat {
                        prompt: crate::chat::Prompt::from("pending"),
                        mode, media: vec![], ack: None, before_turn: None,
                    }
                } else {
                    TurnPayload::Reserved2 {
                        harness_prompt: String::new(), self_identity: None, dispatch_token: None,
                        dispatch_deadline: None, dispatch_wake: None, retries_remaining: None,
                    }
                };
                let mut active = ActiveTurn::new(key, "mention", &cfg, &payload, TurnControl::default_harness());
                active.admission = Some(crate::social_state::capture_admission(&fix.context, key).unwrap());
                active.journal_bound = true;
                if blocked {
                    crate::turn_ledger::Recorder::begin(&fix.context, key, "harness", "mention", "earlier", &[], None).unwrap();
                }
                let context = fix.context.clone();
                engine.set_after_preliminary_admission_hook(Box::new(move || {
                    crate::settings::reset(&context, "rollout.rustGroups", "administrator").unwrap();
                }));
                let result = engine.begin_ledger_turn(
                    &mut active, "harness", mode == Mode::Mimic, vec![format!("{key}|message:1")], None,
                );
                let reopened = RuntimeContext::from_root(&fix.root).unwrap();
                assert_eq!(reopened.load_config().unwrap()["rollout"]["rustGroups"], json!([]));
                assert_eq!(crate::turn_ledger::reset_count(&reopened, key).unwrap(), 0);
                assert!(matches!(result, Err(LedgerAdmissionError::Cancelled(_))),
                    "publication must fence {mode} before ledger mutation, blocked={blocked}");
                assert!(crate::social_state::token(&reopened, key).unwrap().is_none());
                assert_eq!(crate::turn_ledger::read_turns(&reopened).unwrap().len(), usize::from(blocked));
                assert!(crate::turn_ledger::held_events_of(&reopened, key).unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn wave_c_begin_ledger_turn_fences_stale_admission_before_social_state_and_on_begun_and_held() {
        let fix = EngineFixture::new(
            "wave-c-stale-adm",
            "chat",
            json!({
                "consoleToken": "synthetic-wave-c-eng",
                "ownerQQ": 7001,
                "allow": { "groups": [91], "private": [7001] }
            }),
        );
        let cfg = fix.cfg();
        let key = "group:91";
        let adm = crate::social_state::capture_admission(&fix.context, key).unwrap();
        assert!(crate::social_state::token(&fix.context, key).unwrap().is_none());

        // (a) Inject reset BEFORE ensure_or_rotate_admitted: stale admission cancels before
        // initializing social-v2 state or creating any turn row.
        let engine = TurnEngine::new(&fix.context, &cfg, false).unwrap();
        let reset_ctx = fix.context.clone();
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            crate::turn_ledger::record_session_reset(&reset_ctx, key, 0, None).unwrap();
        }));
        let outcome_pre_social = engine
            .run_admitted(
                TurnRequest {
                    key: key.to_string(),
                    reason: "chat".to_string(),
                    inbound: vec!["group:91|message:1".to_string()],
                    prompt_refs: vec![],
                    cfg: cfg.clone(),
                    control: TurnControl::default_harness(),
                    payload: TurnPayload::Chat {
                        prompt: crate::chat::Prompt::from("stale"),
                        mode: Mode::ChatOnly,
                        media: vec![],
                        ack: None,
                        before_turn: None,
                    },
                },
                Some(adm.clone()),
            )
            .await;
        assert!(
            matches!(outcome_pre_social.disposition, TurnDisposition::Cancelled { .. }),
            "stale admission must cancel before creating social state or begun turn: {:?}",
            outcome_pre_social.disposition
        );
        assert!(
            crate::social_state::token(&fix.context, key).unwrap().is_none(),
            "stale admission must not initialize social-v2 conversation"
        );
        assert!(fix.turns().is_empty(), "stale admission must not insert begun row");

        // (b) Inject reset AFTER ensure_or_rotate_admitted and right BEFORE Recorder::begin_with_admission:
        // proves the SQL transactional check inside begin_with_admission catches the reset directly.
        let adm_tx = crate::social_state::capture_admission(&fix.context, key).unwrap();
        let reset_ctx_tx = fix.context.clone();
        engine.set_before_ledger_begin_hook(Box::new(move || {
            crate::turn_ledger::record_session_reset(&reset_ctx_tx, key, 0, None).unwrap();
        }));
        let outcome_begun = engine
            .run_admitted(
                TurnRequest {
                    key: key.to_string(),
                    reason: "chat".to_string(),
                    inbound: vec!["group:91|message:1b".to_string()],
                    prompt_refs: vec![],
                    cfg: cfg.clone(),
                    control: TurnControl::default_harness(),
                    payload: TurnPayload::Chat {
                        prompt: crate::chat::Prompt::from("stale tx"),
                        mode: Mode::ChatOnly,
                        media: vec![],
                        ack: None,
                        before_turn: None,
                    },
                },
                Some(adm_tx),
            )
            .await;
        assert!(
            matches!(outcome_begun.disposition, TurnDisposition::Cancelled { .. }),
            "before_ledger_begin SQL TX fence must cancel stale admission: {:?}",
            outcome_begun.disposition
        );
        assert!(fix.turns().is_empty(), "stale admission must not insert begun row on TX fence");

        // (c) Reset again only AFTER preliminary validation passes while a blocking turn exists,
        // proving record_held_checked enforces the SQL TX check.
        let adm2 = crate::social_state::capture_admission(&fix.context, key).unwrap();
        let blocking = crate::turn_ledger::Recorder::begin(
            &fix.context,
            key,
            "harness",
            "mention",
            "active-ep",
            &[],
            None,
        )
        .unwrap();
        let reset_ctx2 = fix.context.clone();
        engine.set_after_preliminary_admission_hook(Box::new(move || {
            crate::turn_ledger::record_session_reset(&reset_ctx2, key, 0, None).unwrap();
        }));
        let outcome_held = engine
            .run_admitted(
                TurnRequest {
                    key: key.to_string(),
                    reason: "chat".to_string(),
                    inbound: vec!["group:91|message:2".to_string()],
                    prompt_refs: vec![],
                    cfg,
                    control: TurnControl::default_harness(),
                    payload: TurnPayload::Chat {
                        prompt: crate::chat::Prompt::from("stale held"),
                        mode: Mode::ChatOnly,
                        media: vec![],
                        ack: None,
                        before_turn: None,
                    },
                },
                Some(adm2),
            )
            .await;
        assert!(matches!(outcome_held.disposition, TurnDisposition::Cancelled { .. }));
        assert!(
            crate::turn_ledger::held_events_of(&fix.context, key)
                .unwrap()
                .is_empty(),
            "stale admission must not write turn_ledger_held"
        );
        blocking.end("completed", "done").unwrap();
    }

    #[tokio::test]
    async fn extraction_delayed_journal_turn_uses_the_original_learning_grant() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        const KEY: &str = "private:8808";
        for mode in [Mode::ChatOnly, Mode::ClosedAgent] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut fix = EngineFixture::new(
                "journal-learning",
                mode.as_str(),
                json!({
                    "consoleToken":"fixture-learning-token", "ownerQQ":8808,
                    "allow":{"private":[8808]},
                    "harness":{"model":"fake-m","summaries":false}
                }),
            );
            std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-key").unwrap();
            std::fs::write(
                fix.root.join("dependencies.json"),
                json!({"model": format!("http://{}", listener.local_addr().unwrap()),
                       "onebot": "http://127.0.0.1:1"}).to_string(),
            )
            .unwrap();
            fix.context = RuntimeContext::from_root(&fix.root).unwrap();
            let context = &fix.context;
            let journal = crate::inbound::SharedJournal::new(crate::inbound::Journal::open(context).unwrap());
            let set_learning = |value| {
                crate::settings::apply(
                    context, "memory.learning.mode", &json!(value), "fixture", "console",
                )
                .unwrap();
            };
            let set_temporary = |value| {
                crate::settings::apply_conversation(
                    context, KEY, "conversation.temporary", &json!(value), "fixture", "console",
                )
                .unwrap();
            };
            let engine = TurnEngine::new(context, &fix.cfg(), false).unwrap();
            for case in ["temporary", "disabled", "withdrawn", "eligible"] {
                if case == "temporary" {
                    set_temporary(true);
                }
                if case == "disabled" {
                    set_learning("disabled");
                }
                let admission = crate::social_state::capture_admission(context, KEY).unwrap();
                assert_eq!(admission.learning_revision.is_some(), matches!(case, "withdrawn" | "eligible"));
                let event = format!("{KEY}|message:{case}");
                journal.record_received_with_admission(
                    event.clone(), KEY.into(), "{}".into(),
                    crate::turn_ledger::now_ms(), Some(admission),
                ).await.unwrap();
                let (_, original) = journal.admitted_replayable_with_seq().await.unwrap()
                    .into_iter().find(|(_, row)| row.item.event_key == event).unwrap();
                match case {
                    "temporary" => set_temporary(false),
                    "disabled" => set_learning("shared"),
                    "withdrawn" => {
                        set_temporary(true);
                        set_temporary(false);
                    }
                    _ => {}
                }
                let serve = async {
                    let mut offered_write = false;
                    for first in [true, false] {
                        let (socket, _) = tokio::time::timeout(Duration::from_secs(8), listener.accept())
                            .await.unwrap_or_else(|_| panic!("{mode} {case}: model request timed out (first={first})")).unwrap();
                        let mut socket = BufReader::new(socket);
                        let mut len = 0;
                        loop {
                            let mut line = String::new();
                            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                len = value.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; len];
                        socket.read_exact(&mut body).await.unwrap();
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        if first {
                            offered_write = request["tools"].as_array().unwrap().iter()
                                .any(|tool| tool["function"]["name"] == "memory_write");
                        }
                        // Propose the call even when absent from the menu.
                        let (delta, finish) = if first {
                            let args = json!({"key":KEY,"token":"","kind":"event",
                                              "content":format!("example observation {case}")});
                            (json!({"role":"assistant","tool_calls":[{
                                "index":0,"id":format!("call-{case}"),"type":"function",
                                "function":{"name":"memory_write","arguments":args.to_string()}
                            }]}), "tool_calls")
                        } else {
                            (json!({"role":"assistant","content":"[SILENT]"}), "stop")
                        };
                        let chunk = json!({"id":"fixture-learning","object":"chat.completion.chunk",
                            "model":"fake-m","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
                        let end = json!({"id":"fixture-learning","object":"chat.completion.chunk",
                            "model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":finish}],
                            "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
                        let body = format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n");
                        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        socket.get_mut().write_all(response.as_bytes()).await.unwrap();
                        socket.get_mut().shutdown().await.unwrap();
                    }
                    offered_write
                };
                let (outcome, offered_write) = tokio::join!(
                    engine.run_admitted(
                        TurnRequest {
                            key: KEY.into(),
                            reason: "private".into(),
                            inbound: vec![original.item.event_key],
                            prompt_refs: vec![],
                            cfg: fix.cfg(),
                            control: TurnControl::default_harness(),
                            payload: TurnPayload::Chat {
                                prompt: crate::chat::Prompt::from("example conversation"),
                                mode,
                                media: vec![],
                                ack: None,
                                before_turn: None,
                            },
                        },
                        original.admission,
                    ),
                    serve,
                );
                assert!(matches!(outcome.disposition, TurnDisposition::Completed { .. }), "{mode} {case}: {outcome:?}");
                let store = crate::memory::open_store(context, &fix.cfg()).unwrap();
                let count = store.for_reader(KEY).active_memories_for_hygiene().unwrap().len();
                let eligible = case == "eligible";
                assert_eq!(
                    (offered_write, count),
                    (eligible, usize::from(eligible)),
                    "{mode} {case}: delayed turns must use the original learning grant"
                );
            }
        }
    }

    #[tokio::test]
    async fn w2_chatonly_authorization_gates_and_mode_transition_replay_isolation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_http_body(socket: &mut tokio::net::TcpStream) -> String {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdr = String::from_utf8_lossy(&buf[..pos + 4]);
                    let len = hdr
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + len {
                        return String::from_utf8_lossy(&buf[pos + 4..pos + 4 + len]).into_owned();
                    }
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        let model_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_port = model_listener.local_addr().unwrap().port();
        let model_srv = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..7 {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(10), model_listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                requests.push(read_http_body(&mut socket).await);
                let c1 = json!({"id":"fake-chatonly","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{"role":"assistant","content":"[SILENT]"},"finish_reason":null}]});
                let c2 = json!({"id":"fake-chatonly","object":"chat.completion.chunk","model":"fake-m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}});
                let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(resp.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
            requests
        });

        let fix = EngineFixture::new(
            "w2-chatonly-gates",
            "chat",
            json!({
                "consoleToken": "synthetic-console-token-chatonly",
                "ownerQQ": 8808,
                "allow": {"groups": [42], "private": [8808]},
                "harness": {"model": "fake-m", "summaries": false},
                "memory": {"enabled": true}
            }),
        );
        std::fs::write(
            fix.root.join("dependencies.json"),
            json!({"model": format!("http://127.0.0.1:{model_port}"), "onebot": "http://127.0.0.1:1"}).to_string(),
        )
        .unwrap();
        std::fs::write(fix.root.join("config/harness-api-key"), "synthetic-key").unwrap();
        let ctx = RuntimeContext::from_root(&fix.root).unwrap();

        let persona = crate::persona::create(
            &ctx,
            &json!({"name":"小鲸鱼","core":"你是爱聊天的companion。"}),
            &crate::persona::open_authority,
        )
        .unwrap();
        crate::persona::approve(
            &ctx,
            &json!({"id": persona["id"], "version": 1}),
            &crate::persona::open_authority,
        )
        .unwrap();
        crate::persona::assign(
            &ctx,
            &json!({"default": persona["id"]}),
            &crate::persona::open_authority,
        )
        .unwrap();

        let group_key = "group:42";
        let owner_key = "private:8808";
        let group_tok = crate::social_state::ensure_or_rotate(&ctx, group_key, false).unwrap();
        let owner_tok = crate::social_state::ensure_or_rotate(&ctx, owner_key, false).unwrap();
        let cfg = fix.cfg();
        let store = crate::memory::open_store(&ctx, &cfg).unwrap();
        let mem_g = store
            .for_reader(group_key)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: Some("手冲参数"),
                content: "咖啡手冲温度九十五度测试记忆",
                tags: None,
                source: "fixture",
                importance: 0.8,
            })
            .unwrap()
            .id;
        let mem_o = store
            .for_reader(owner_key)
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("private"),
                kind: "fact",
                subject: Some("管理员喜好"),
                content: "管理员喜欢美式冰咖啡，固定用蓝釉杯",
                tags: None,
                source: "fixture",
                importance: 0.8,
            })
            .unwrap()
            .id;
        drop(store);

        let engine = TurnEngine::new(&ctx, &cfg, true)
            .unwrap()
            .with_preview_wake_snapshot();

        // 1. Authorized ChatOnly group turn -> injects Material, keeps has_briefing == false.
        let r1 = engine
            .run(TurnRequest {
                key: group_key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("请问咖啡手冲温度九十五度"),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        assert!(matches!(r1.disposition, TurnDisposition::Completed { .. }), "r1 failed: {r1:?}");
        assert!(!crate::harness::store::Store::has_briefing(&ctx, group_key, &crate::social_state::generation(&group_tok)).unwrap());

        // 2. ChatOnly with memory.enabled=false -> zero Material injected on this turn.
        let mut no_mem_cfg = cfg.clone();
        no_mem_cfg["memory"] = json!({"enabled": false});
        std::fs::write(fix.root.join("config/config.json"), no_mem_cfg.to_string()).unwrap();
        let r2 = engine
            .run(TurnRequest {
                key: group_key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: no_mem_cfg,
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("请问咖啡手冲温度九十五度"),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        assert!(matches!(r2.disposition, TurnDisposition::Completed { .. }), "r2 failed: {r2:?}");

        // 3. ChatOnly -> Mimic in same generation still sends FULL briefing.
        std::fs::write(fix.root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            fix.root.join("data/mode.json"),
            json!({"mode": Mode::Mimic.as_str()}).to_string(),
        )
        .unwrap();
        crate::conversation_state::update_raw(&ctx, |s| {
            s["conversations"][group_key]["unread"] = json!([{"text":"咖啡手冲温度", "isSelf":false}]);
            Ok(())
        })
        .unwrap();
        let r3 = engine
            .run(TurnRequest {
                key: group_key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "wake".into(),
                    self_identity: None,
                    dispatch_token: Some(group_tok.clone()),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
            })
            .await;
        assert!(matches!(r3.disposition, TurnDisposition::Completed { .. }), "r3 failed: {r3:?}");
        assert!(crate::harness::store::Store::has_briefing(&ctx, group_key, &crate::social_state::generation(&group_tok)).unwrap());

        // 4. OwnerPrivate ChatOnly authorized, then ClosedAgent strips replayed companion Material.
        let mut cfg = cfg;
        cfg["agentPreset"] = json!("closedagent");
        std::fs::write(fix.root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(
            fix.root.join("data/mode.json"),
            json!({"mode": Mode::ChatOnly.as_str()}).to_string(),
        )
        .unwrap();
        // The actual owner tag and media label border the message in the
        // model input. Neither masking boundary may supply retrieval cues.
        let mut filtered_turns = Vec::new();
        for (label, suffix) in [
            ("【管理员】管理员喜欢美式冰咖啡吗", ""),
            ("管理员喜欢美式冰咖啡吗附件", "附件"),
        ] {
            cfg["socialV2"]["context"]["stripFromModelText"] = json!([label]);
            std::fs::write(fix.root.join("config/config.json"), cfg.to_string()).unwrap();
            let hidden = engine
                .run(TurnRequest {
                    key: owner_key.into(),
                    reason: "private".into(),
                    inbound: vec![],
                    prompt_refs: vec![],
                    cfg: cfg.clone(),
                    control: TurnControl::default_harness(),
                    payload: TurnPayload::Chat {
                        prompt: crate::chat::build_prompt("", true, None, "管理员喜欢美式冰咖啡吗", suffix),
                        mode: Mode::ChatOnly,
                        media: vec![],
                        ack: None,
                        before_turn: None,
                    },
                })
                .await;
            assert!(matches!(hidden.disposition, TurnDisposition::Completed { .. }));
            filtered_turns.push(hidden.turn_id.unwrap());
        }
        cfg["socialV2"]["context"]["stripFromModelText"] = json!([]);
        std::fs::write(fix.root.join("config/config.json"), cfg.to_string()).unwrap();
        let r4 = engine
            .run(TurnRequest {
                key: owner_key.into(),
                reason: "private".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("管理员喜欢美式冰咖啡吗"),
                    mode: Mode::ChatOnly,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        assert!(matches!(r4.disposition, TurnDisposition::Completed { .. }), "r4 failed: {r4:?}");
        assert!(!crate::harness::store::Store::has_briefing(
            &ctx,
            owner_key,
            &crate::social_state::generation(&owner_tok),
        )
        .unwrap());

        std::fs::write(
            fix.root.join("data/mode.json"),
            json!({"mode": Mode::ClosedAgent.as_str()}).to_string(),
        )
        .unwrap();
        let r5 = engine
            .run(TurnRequest {
                key: owner_key.into(),
                reason: "private".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: TurnControl::default_harness(),
                payload: TurnPayload::Chat {
                    prompt: crate::chat::Prompt::from("关闭伴侣模式测试 管理员喜欢美式冰咖啡吗"),
                    mode: Mode::ClosedAgent,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
            })
            .await;
        assert!(matches!(r5.disposition, TurnDisposition::Completed { .. }), "r5 failed: {r5:?}");

        let requests = model_srv.await.unwrap();
        assert!(requests[0].contains("咖啡手冲温度九十五度测试记忆"), "ChatOnly Profile::Chat must inject Material: {}", requests[0]);
        let req1: Value = serde_json::from_str(&requests[1]).unwrap();
        let req1_last = req1["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
        assert!(!req1_last.contains("【记忆】"), "disabled memory must inject no Material on current turn: {req1_last}");
        assert!(requests[2].contains("【简报 revision="), "ChatOnly -> Mimic must deliver full briefing: {}", requests[2]);
        for raw in &requests[3..5] {
            let body: Value = serde_json::from_str(raw).unwrap();
            let text = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
            assert!(!text.contains("固定用蓝釉杯"), "a filtered input selected Material");
        }
        for id in filtered_turns.iter().chain(r1.turn_id.iter()).chain(r3.turn_id.iter()) {
            let turn = crate::turn_ledger::read_turn(&ctx, id).unwrap().unwrap();
            let layers = turn.attempts[0].layers.as_ref().expect("Wake status missing");
            assert!(layers["recall"]["path"].is_string());
            assert!(layers["recall"]["elapsedNs"].is_u64());
            assert!(layers["recall"]["overrun"].is_boolean());
        }
        let owner_chat: Value = serde_json::from_str(&requests[5]).unwrap();
        let admin: Value = serde_json::from_str(&requests[6]).unwrap();
        let offered = |req: &Value, name: &str| {
            req["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        };
        assert!(offered(&owner_chat, "history_lookup") && offered(&owner_chat, "memory_acl"));
        assert!(
            !offered(&owner_chat, "ask_owner") && !offered(&owner_chat, "qq_send_private_message")
        );
        assert!(!offered(&admin, "history_lookup") && offered(&admin, "ask_owner"));
        let owner_user = owner_chat["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            owner_user.contains("固定用蓝釉杯"),
            "ChatOnly owner lost Material to a conflicting preset"
        );
        assert!(
            !requests[6].contains("【记忆】") && !requests[6].contains("固定用蓝釉杯"),
            "ClosedAgent must neither inject nor replay companion Material"
        );
        let db = rusqlite::Connection::open(fix.root.join("data/conversations.db")).unwrap();
        for kind in ["wake_briefing_submitted", "wake_briefing_confirmed"] {
            let mut query = db
                .prepare("SELECT payload FROM events WHERE turn_id=?1 AND kind=?2 ORDER BY seq")
                .unwrap();
            for (turn, ids) in [(&r1, vec![mem_g]), (&r3, vec![]), (&r4, vec![mem_o])] {
                let records: Vec<Value> = query
                    .query_map(
                        rusqlite::params![turn.turn_id.as_deref().unwrap(), kind],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap()
                    .map(|p| serde_json::from_str(&p.unwrap()).unwrap())
                    .collect();
                assert_eq!(records.len(), 1, "{kind}");
                assert_eq!(records[0]["recalled"], json!(ids), "{kind}");
            }
            assert!(!query
                .exists(rusqlite::params![r5.turn_id.as_deref().unwrap(), kind])
                .unwrap());
        }

        let mem_conn = crate::memory::open_ready_for_runtime(&ctx).unwrap();
        let hits_g: i64 = mem_conn.query_row("SELECT hits FROM memory WHERE id=?1", [mem_g], |r| r.get(0)).unwrap();
        let hits_o: i64 = mem_conn.query_row("SELECT hits FROM memory WHERE id=?1", [mem_o], |r| r.get(0)).unwrap();
        assert_eq!(hits_g, 1);
        assert_eq!(hits_o, 1);
    }
}
