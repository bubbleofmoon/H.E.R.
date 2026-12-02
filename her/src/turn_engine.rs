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

/// The turn engine (`Harness`).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Harness,
}

impl Engine {
    pub fn selected(_context: &RuntimeContext, _cfg: &Value, _conversation: &str, _mode: Mode) -> Result<Self, String> {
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
    "harness supports chat, owner-private closed-agent, reserved and reserved2 modes only";

pub(crate) const ADMISSION_CHANGED: &str = "turn engine changed before admission";

/// The adapter that runs one admitted turn.
#[derive(Clone)]
pub(crate) enum Adapter {
    Harness,
    PinnedCli {
        backend_id: String,
    },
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
            Self::PinnedCli { .. } => "cli",
            #[cfg(test)]
            Self::Scripted(_) => "scripted",
        }
    }

    /// The scripted adapter also supports all participation modes.
    pub(crate) fn supports(&self, mode: Mode) -> bool {
        match self {
            Self::Harness => Engine::Harness.supports(mode),
            Self::PinnedCli { .. } => mode == Mode::Reserved2,
            #[cfg(test)]
            Self::Scripted(_) => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TurnRoute {
    Cli,
    #[default]
    PendingHarness,
    Harness,
    ExpiredBeforeAdmission,
}

#[derive(Debug, Default)]
struct ControlState {
    route: TurnRoute,
    admitted_token: Option<String>,
    minted_token: Option<String>,
    cancel_reason: Option<String>,
}

/// Single turn control and cancellation handle shared between a mode hub and `TurnEngine`.
///
/// Lock order: `state` is always acquired BEFORE `social_state` / `ConversationState` store gates
/// (`locks/social-v2.lock`) and is NEVER held across `.await` or `turn_ledger` locks.
#[derive(Clone)]
pub(crate) struct TurnControl {
    state: Arc<Mutex<ControlState>>,
    cancel_tx: watch::Sender<bool>,
    _keepalive_rx: watch::Receiver<bool>,
}

impl TurnControl {
    pub(crate) fn new(route: TurnRoute) -> Self {
        let (cancel_tx, keepalive_rx) = watch::channel(false);
        Self {
            state: Arc::new(Mutex::new(ControlState {
                route,
                ..Default::default()
            })),
            cancel_tx,
            _keepalive_rx: keepalive_rx,
        }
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

    pub(crate) fn uses_harness(&self) -> bool {
        matches!(
            self.route(),
            TurnRoute::PendingHarness | TurnRoute::Harness | TurnRoute::ExpiredBeforeAdmission
        )
    }

    pub(crate) fn preserve_harness_cap(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match state.route {
            TurnRoute::PendingHarness => {
                state.route = TurnRoute::ExpiredBeforeAdmission;
                true
            }
            TurnRoute::Harness | TurnRoute::ExpiredBeforeAdmission => true,
            TurnRoute::Cli => false,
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
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let replacement = crate::social_state::revoke_if_current(context, key, expected_token)?;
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
        matches!(self.disposition, TurnDisposition::Deferred { .. })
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
            TurnDisposition::ExpiredBeforeAdmission => Some("reserved2 wake reached turnTimeout before admission"),
            TurnDisposition::Cancelled { reason } => Some(reason.as_str()),
            TurnDisposition::Paused { detail, .. } => Some(detail.as_str()),
            TurnDisposition::Failed { attribution, .. } => match attribution {
                FailureAttribution::ModelReported { summary }
                | FailureAttribution::PolicyRefusal { summary } => Some(summary.as_str()),
                FailureAttribution::BridgeFailure { message } => Some(message.as_str()),
                FailureAttribution::AdmissionChanged => Some(ADMISSION_CHANGED),
            },
        }
    }
}

#[cfg(test)]
pub(crate) type CliTestProvider =
    Arc<Mutex<Box<dyn FnMut(&str) -> Result<(String, String), crate::backend::BackendError> + Send>>>;

pub(crate) enum TurnPayload {
    Chat {
        prompt: crate::chat::Prompt,
        mode: Mode,
        media: Vec<Value>,
        ack: Option<String>,
        before_turn: Option<Box<dyn FnOnce() -> Option<String> + Send>>,
    },
    Reserved {
        prompt: String,
        media: Vec<Value>,
        silent: bool,
        authority: crate::reserved::Authority,
        retries_remaining: bool,
    },
    Reserved2 {
        harness_prompt: String,
        cli_prompt: String,
        cli_prompt_refs: Vec<Value>,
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
    #[cfg(test)]
    pub cli_provider: Option<CliTestProvider>,
}

pub(crate) struct ReservedEpochCancel {
    pub(crate) open_harness: bool,
}

#[derive(Clone)]
pub(crate) struct TurnEngine {
    context: RuntimeContext,
    ob: OneBot,
    live: bool,
    secrets: Vec<String>,
    owner_interactions: Option<Arc<crate::harness::interactions::Mailbox>>,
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
}

pub(crate) fn stored_harness_override(context: &RuntimeContext, key: &str) -> bool {
    crate::settings::conversation_value(context, key, "conversation.engine")
        .as_ref()
        .and_then(|v| v.as_str())
        == Some("harness")
}

impl TurnEngine {
    pub(crate) fn new(
        context: &RuntimeContext,
        cfg: &Value,
        live: bool,
    ) -> Result<Self, String> {
        let _ = crate::pipeline::SessionStore::load(context)?;
        let http_url = context
            .dependency_url("onebot")
            .ok_or_else(|| "runtime OneBot dependency is unavailable".to_string())?
            .to_string();
        let token = crate::onebot::access_token_from_config(cfg);

        let mut secrets = vec![token.clone()];
        let ws_token = crate::onebot::ws_token_from_config(cfg);
        if !ws_token.is_empty() && ws_token != token {
            secrets.push(ws_token);
        }
        let console_token = context.effective_console_token(cfg);
        if !console_token.is_empty() {
            secrets.push(console_token);
        }

        let _workspace_dir = context
            .resolve_path(RuntimeArea::Data, "agents", PathIntent::CreateDirectory)
            .map_err(str::to_string)?;

        let ob = OneBot::try_new_url(&http_url, token)?;

        Ok(Self {
            context: context.clone(),
            ob,
            live,
            secrets,
            owner_interactions: None,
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
        })
    }

    pub(crate) fn with_owner_interactions(
        mut self,
        owner_interactions: Option<Arc<crate::harness::interactions::Mailbox>>,
    ) -> Self {
        self.owner_interactions = owner_interactions;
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
    pub(crate) fn with_secrets(mut self, secrets: Vec<String>) -> Self {
        self.secrets = secrets;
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
    pub(crate) fn test_rotate_turn_token(&self, control: &TurnControl, key: &str) -> Result<String, String> {
        let before = self
            .rotation_locked_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        control.rotate_epoch(&self.context, key, true, before, None)
    }

    pub(crate) async fn run(&self, request: TurnRequest) -> TurnOutcome {
        self.run_inner(request).await
    }

    pub(crate) fn cancel_reserved_epoch(
        context: &RuntimeContext,
        key: &str,
        token: &str,
    ) -> Result<ReservedEpochCancel, String> {
        let epoch = crate::send_outbox::token_epoch(token);
        let turns = crate::turn_ledger::read_turns(context)?;
        let mut open_harness = false;
        for turn in turns
            .into_iter()
            .filter(|t| t.key == key && t.state.is_open() && t.epochs.iter().any(|e| e == &epoch))
        {
            if turn.backend == "harness" {
                open_harness = true;
            } else {
                crate::turn_ledger::Recorder::attach(context, &turn.id, key)
                    .end("cancelled", "mode-changed")?;
            }
        }
        Ok(ReservedEpochCancel { open_harness })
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
        if mode == Mode::Reserved2 && !stored_harness_override(&self.context, key) {
            if let Some(backend_id) = crate::pipeline::pinned_cli_backend(&cfg, key) {
                return Ok((
                    Adapter::PinnedCli {
                        backend_id: backend_id.to_string(),
                    },
                    Some(gates),
                    Some(cfg),
                ));
            }
        }
        let engine = Engine::selected(&self.context, &cfg, key, mode)?;
        let simulation = mode == Mode::Reserved2;
        Ok((
            Adapter::for_engine(engine),
            Some(gates),
            simulation.then_some(cfg),
        ))
    }

    async fn run_inner(&self, request: TurnRequest) -> TurnOutcome {
        let TurnRequest {
            key,
            reason,
            inbound,
            prompt_refs,
            cfg,
            control,
            payload,
            #[cfg(test)]
            cli_provider,
        } = request;

        let mut active = ActiveTurn::new(&key, &reason, &cfg, &payload, control.clone());

        match payload {
            TurnPayload::Reserved2 {
                harness_prompt,
                cli_prompt,
                cli_prompt_refs,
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
                    &cli_prompt,
                    cli_prompt_refs,
                    self_identity,
                    dispatch_token,
                    #[cfg(test)]
                    cli_provider,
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
                self.run_chat_or_reserved(
                    &mut active,
                    &cfg,
                    inbound,
                    prompt_refs,
                    &media,
                    "",
                    before_turn,
                )
                .await
            }
            TurnPayload::Reserved {
                prompt,
                media,
                silent,
                authority,
                retries_remaining,
            } => {
                if let Err(error) = authority.check(&self.context, &active.key) {
                    return TurnOutcome::cancelled("none", None, None, error);
                }
                active.mode = Mode::Reserved;
                active.silent = silent;
                active.retries_remaining = Some(retries_remaining);
                active.ack = if authority.social() || silent {
                    None
                } else {
                    crate::chat::ack_message(&cfg)
                };
                active.reserved_authority = Some(authority.clone());
                let dispatch_token = authority.token.clone();
                self.run_reserved_inner(
                    &mut active,
                    &cfg,
                    inbound,
                    prompt_refs,
                    &media,
                    &prompt,
                    dispatch_token,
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
        cli_prompt: &str,
        cli_prompt_refs: Vec<Value>,
        self_identity: Option<(String, String)>,
        dispatch_token: Option<String>,
        #[cfg(test)] cli_provider: Option<CliTestProvider>,
    ) -> TurnOutcome {
        let admission = self
            .admit_turn_adapter(&active.key, Mode::Reserved2, &active.control)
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
        let cli_cfg = admitted_cfg.as_ref().unwrap_or(cfg);
        match &adapter {
            Adapter::PinnedCli { .. } => active.control.set_route(TurnRoute::Cli),
            Adapter::Harness => active.control.set_route(TurnRoute::Harness),
            #[cfg(test)]
            Adapter::Scripted(_) => {
                if !stored_harness_override(&self.context, &active.key)
                    && crate::pipeline::pinned_cli_backend(cli_cfg, &active.key).is_some()
                {
                    active.control.set_route(TurnRoute::Cli);
                } else {
                    active.control.set_route(TurnRoute::Harness);
                }
            }
        }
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
                if (harness || matches!(&adapter, Adapter::PinnedCli { .. }))
                    && self.dispatch_expired(active.dispatch_deadline)
                {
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
                let claim = serde_json::json!({ "at": at, "previous": previous });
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

        let (harness_prompt, cli_prompt) = match &adapter {
            Adapter::PinnedCli { .. } => {
                let (built_cli, built_refs) = if cli_prompt.is_empty() {
                    if let Some((nick, self_id)) = self_identity.as_ref() {
                        let context = self.context.clone();
                        let key = active.key.clone();
                        let reason = active.reason.clone();
                        let nick = nick.clone();
                        let self_id = self_id.clone();
                        match tokio::task::spawn_blocking(move || {
                            crate::prompt::try_build_text_only_for_wake_with_refs(
                                &context, &key, &reason, &nick, &self_id,
                            )
                        })
                        .await
                        {
                            Ok(Ok(pair)) => pair,
                            Ok(Err(crate::briefing::BriefingError::IdentityUnavailable(reason))) => {
                                crate::briefing::alert_identity_unavailable(
                                    &self.context,
                                    cli_cfg,
                                    &active.key,
                                    &active.turn_epoch,
                                    &active.turn_epoch,
                                    0,
                                    &reason,
                                );
                                self.finish_turn(active, "cancelled", &reason);
                                return TurnOutcome {
                                    disposition: TurnDisposition::Deferred { reason },
                                    adapter: adapter_id,
                                    turn_id: active.turn_id(),
                                    admitted_token: Some(token),
                                    end_kind: Some("deferred".into()),
                                };
                            }
                            Ok(Err(err)) => {
                                let error = err.into_message();
                                self.finish_turn(active, "failed", &error);
                                return TurnOutcome::bridge_failure(
                                    adapter_id,
                                    active.turn_id(),
                                    Some(token),
                                    active.unsubmitted,
                                    error,
                                );
                            }
                            Err(_) => {
                                let error = "cli wake prompt worker stopped".to_owned();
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
                        (String::new(), Vec::new())
                    }
                } else {
                    (cli_prompt.to_owned(), Vec::new())
                };
                let refs = if !cli_prompt_refs.is_empty() {
                    cli_prompt_refs
                } else if !built_refs.is_empty() {
                    built_refs
                } else {
                    crate::model_failure::snapshot_refs(&built_cli).unwrap_or_default()
                };
                if !refs.is_empty() {
                    active.carried_messages = refs;
                }
                let _ = cli_cfg;
                (harness_prompt.to_owned(), built_cli)
            }
            Adapter::Harness => {
                if !prompt_refs.is_empty() {
                    active.carried_messages = prompt_refs;
                }
                let built = if harness_prompt.is_empty() {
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
                };
                (built, cli_prompt.to_owned())
            }
            #[cfg(test)]
            Adapter::Scripted(_) => {
                let (built, built_refs) = if harness_prompt.is_empty() {
                    if let Some((nick, self_id)) = self_identity.as_ref() {
                        if active.reason == "wakeReminder" {
                            (
                                crate::prompt::build_reminder_with_runtime(
                                    &self.context,
                                    &active.key,
                                    nick,
                                    self_id,
                                ),
                                Vec::new(),
                            )
                        } else {
                            crate::prompt::build_with_runtime_refs(
                                &self.context,
                                &active.key,
                                &active.reason,
                                nick,
                                self_id,
                            )
                        }
                    } else {
                        (String::new(), Vec::new())
                    }
                } else {
                    (harness_prompt.to_owned(), Vec::new())
                };
                if !prompt_refs.is_empty() {
                    active.carried_messages = prompt_refs;
                } else if !built_refs.is_empty() {
                    active.carried_messages = built_refs;
                }
                (built, cli_prompt.to_owned())
            }
        };

        let harness_prompt = crate::pipeline::patch_token_line(&harness_prompt, &token);
        let delivered = if matches!(&adapter, Adapter::Harness | Adapter::PinnedCli { .. }) {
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
                &cli_prompt,
                Duration::ZERO,
                cli_cfg,
                #[cfg(test)]
                cli_provider,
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

    #[allow(clippy::too_many_arguments)]
    async fn run_chat_or_reserved(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        inbound: Vec<String>,
        prompt_refs: Vec<Value>,
        media: &[Value],
        raw_prompt: &str,
        before_turn: Option<Box<dyn FnOnce() -> Option<String> + Send>>,
    ) -> TurnOutcome {
        let mode = active.mode;
        let (adapter, _gates, _) = match self
            .admit_turn_adapter(&active.key, mode, &active.control)
            .await
        {
            Ok(ok) => ok,
            Err(error) => {
                return TurnOutcome::bridge_failure("harness", None, None, true, error);
            }
        };
        let adapter_id = adapter.id();
        let context = self.context.clone();
        let media_cfg = cfg.clone();
        let media_vec = media.to_vec();
        let media_parts = match tokio::task::spawn_blocking(move || {
            crate::media::model_parts(&context, &media_cfg, &media_vec)
        })
        .await
        {
            Ok(parts) => parts,
            Err(_) => {
                return TurnOutcome::bridge_failure(
                    adapter_id,
                    None,
                    None,
                    true,
                    "图片获取失败".into(),
                );
            }
        };
        active.media_parts = media_parts;
        if let Some(reason) = before_turn.and_then(|check| check()) {
            let attribution = if reason == ADMISSION_CHANGED {
                FailureAttribution::AdmissionChanged
            } else {
                FailureAttribution::BridgeFailure { message: reason }
            };
            return TurnOutcome {
                disposition: TurnDisposition::Failed {
                    attribution,
                    unsubmitted: true,
                    owner_interaction_closed: false,
                },
                adapter: adapter_id,
                turn_id: None,
                admitted_token: None,
                end_kind: None,
            };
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
            Err(LedgerAdmissionError::Failed(message)) => {
                return TurnOutcome::bridge_failure(adapter_id, None, None, true, message);
            }
        };
        active.control.set_admitted_token(token);
        if !prompt_refs.is_empty() {
            active.carried_messages = prompt_refs;
        }
        let at = crate::parity_clock::now_ms();
        let delivered = if let Some(chat_prompt) = active.chat_prompt.as_mut() {
            let prefix =
                crate::prompt::wrap_for_delivery_with_runtime(&self.context, "", cfg, at);
            chat_prompt.prefix.insert_str(0, &prefix);
            chat_prompt.render(&Value::Null)
        } else {
            crate::prompt::wrap_for_delivery_with_runtime(&self.context, raw_prompt, cfg, at)
        };
        let timeout = Duration::from_secs(crate::pipeline::turn_timeout_secs(cfg));
        self.execute_admitted(
            active,
            &adapter,
            &delivered,
            "",
            timeout,
            cfg,
            #[cfg(test)]
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_reserved_inner(
        &self,
        active: &mut ActiveTurn,
        cfg: &Value,
        inbound: Vec<String>,
        prompt_refs: Vec<Value>,
        media: &[Value],
        prompt: &str,
        dispatch_token: String,
    ) -> TurnOutcome {
        let (adapter, _gates, _) = match self
            .admit_turn_adapter(&active.key, Mode::Reserved, &active.control)
            .await
        {
            Ok(ok) => ok,
            Err(error) => {
                return TurnOutcome::bridge_failure("harness", None, None, true, error);
            }
        };
        let adapter_id = adapter.id();
        if let Some(auth) = active.reserved_authority.as_ref() {
            if let Err(error) = auth.check(&self.context, &active.key) {
                return TurnOutcome::cancelled(adapter_id, None, None, error);
            }
        }
        let context = self.context.clone();
        let media_cfg = cfg.clone();
        let media_vec = media.to_vec();
        let media_parts = match tokio::task::spawn_blocking(move || {
            crate::media::model_parts(&context, &media_cfg, &media_vec)
        })
        .await
        {
            Ok(parts) => parts,
            Err(_) => {
                return TurnOutcome::bridge_failure(
                    adapter_id,
                    None,
                    None,
                    true,
                    "图片获取失败".into(),
                );
            }
        };
        active.media_parts = media_parts;
        if let Some(auth) = active.reserved_authority.as_ref() {
            if let Err(error) = auth.check(&self.context, &active.key) {
                return TurnOutcome::cancelled(adapter_id, None, None, error);
            }
        }
        let token = match self.begin_ledger_turn(
            active,
            adapter_id,
            false,
            inbound,
            Some(dispatch_token),
        ) {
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
            Err(LedgerAdmissionError::Failed(message)) => {
                return TurnOutcome::bridge_failure(adapter_id, None, None, true, message);
            }
        };
        active.control.set_admitted_token(token);
        if !prompt_refs.is_empty() {
            active.carried_messages = prompt_refs;
        }
        let delivered = crate::prompt::wrap_for_delivery_with_runtime(
            &self.context,
            prompt,
            cfg,
            crate::parity_clock::now_ms(),
        );
        let timeout = Duration::from_secs(crate::pipeline::turn_timeout_secs(cfg));
        let outcome = self
            .execute_admitted(
                active,
                &adapter,
                &delivered,
                "",
                timeout,
                cfg,
                #[cfg(test)]
                None,
            )
            .await;
        if !outcome.is_completed() && active.unsubmitted {
            if let Some(turn) = &active.recorder {
                if let Err(err) = turn.verified("unsubmitted", "reserved retry is safe") {
                    return TurnOutcome::bridge_failure(
                        adapter_id,
                        active.turn_id(),
                        Some(active.turn_token.clone()),
                        active.unsubmitted,
                        err,
                    );
                }
            }
        }
        outcome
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
        if let Some(blocking) = crate::turn_ledger::blocking_turn_for(&self.context, &active.key)? {
            crate::turn_ledger::record_held(&self.context, &active.key, &inbound)?;
            return Err(LedgerAdmissionError::Held {
                blocking_turn: blocking.id,
                inbound,
            });
        }
        let token = crate::social_state::ensure_or_rotate(&self.context, &active.key, false)
            .map_err(String::from)?;
        if dispatch_token.is_some_and(|expected| expected != token) {
            return Err(LedgerAdmissionError::Cancelled(
                "queued wake token invalidated".to_string(),
            ));
        }
        let epoch = crate::send_outbox::token_epoch(&token);
        let recorder = if reserved2 {
            crate::turn_ledger::Recorder::begin_reserved2(
                &self.context,
                &active.key,
                backend,
                &active.reason,
                &epoch,
                &inbound,
            )?
        } else {
            crate::turn_ledger::Recorder::begin(
                &self.context,
                &active.key,
                backend,
                &active.reason,
                &epoch,
                &inbound,
                None,
            )?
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
        if let Err(error) = self.rotate_turn_token(active) {
            eprintln!("[turn] 暂停回合时换令牌失败：{error}");
        }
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

    fn check_authority_probe(&self, probe: &TurnProbe) -> Result<Value, AuthorityCheckError> {
        if probe.mode == Mode::Reserved2 {
            let cfg = self
                .context
                .load_config()
                .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
            let doc = ConversationState::for_runtime(&self.context)
                .read_document()
                .map_err(|(_, e)| AuthorityCheckError::Unavailable(e))?;
            let current_mode = crate::harness::Tools::current_mode(&self.context)
                .map_err(AuthorityCheckError::Unavailable)?;
            let conv_token = doc
                .conversation(&probe.key)
                .and_then(|c| c.token().map(str::to_string));
            if current_mode != Mode::Reserved2
                || !crate::social_state::inbound_admitted(&cfg, &probe.key)
                || !crate::config::social_v2_enabled(&cfg)
                || doc.paused()
                || conv_token.as_deref() != Some(probe.turn_token.as_str())
            {
                return Err(AuthorityCheckError::Revoked(
                    "mode, permission or turn generation changed".into(),
                ));
            }
            return Ok(doc.into_value());
        }
        let cfg = self
            .context
            .load_config()
            .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
        let mode = crate::social_state::mode_checked(&self.context)
            .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
        if let Some(authority) = probe.reserved_authority.as_ref() {
            if mode != Mode::Reserved {
                return Err(AuthorityCheckError::Revoked("模式已变化".to_string()));
            }
            authority
                .check_generation(&self.context, &probe.key)
                .map_err(AuthorityCheckError::Revoked)?;
            let role = crate::social_state::role_state(&self.context)
                .map_err(|e| AuthorityCheckError::Unavailable(e.to_string()))?;
            if role["mode"] == "silent" && !crate::chat::is_owner_key(&cfg, &probe.key) {
                return Err(AuthorityCheckError::Revoked("静默模式已启用".into()));
            }
        } else if mode != probe.mode {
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

    async fn observation_wait_turn_blocking(&self, key: &str) -> Option<String> {
        let context = self.context.clone();
        let key = key.to_string();
        tokio::task::spawn_blocking(move || {
            crate::social_state::observation_wait_turn(&context, &key)
                .ok()
                .flatten()
        })
        .await
        .ok()
        .flatten()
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
                    let claim = serde_json::json!({ "at": *at, "previous": previous });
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
        if let Err(error) = active
            .control
            .revoke_epoch(&self.context, &active.key, &active.turn_token)
        {
            eprintln!("[turn] expired wake revocation failed: {error}");
        }
        self.finish_turn(active, "cancelled", "turnTimeout");
        crate::harness::DEADLINE_EXCEEDED.into()
    }

    fn revoke_harness_cap(&self, active: &ActiveTurn) {
        if let Err(error) = active
            .control
            .revoke_epoch(&self.context, &active.key, &active.turn_token)
        {
            eprintln!("[turn] simulation cap revocation failed: {error}");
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
            || matches!(attribution, Some(FailureAttribution::PolicyRefusal { .. }))
        {
            return false;
        }
        if active.unsubmitted {
            match active.mode {
                Mode::Reserved2 | Mode::Reserved if active.retries_remaining == Some(true) => return false,
                _ => {}
            }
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
        let guard = || {
            let cfg = self.context.load_config().map_err(str::to_string)?;
            if probe.mode == Mode::Reserved2 {
                if !crate::social_state::inbound_admitted(&cfg, key) {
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
            let records = crate::send_outbox::read_records_waiting(&self.context)?;
            if crate::send_outbox::blocks_persona_failure(
                &records,
                key,
                &probe.turn_epochs,
                probe.turn_began,
            ) {
                return Err("conversation already replied or has an unresolved send".into());
            }
            let mut secrets = self.secrets.clone();
            secrets.push(probe.turn_token.clone());
            if crate::pipeline::configured_outbound_violation(&cfg, &line, &secrets).is_some() {
                return Err("persona failure line blocked by outbound policy".into());
            }
            Ok(())
        };
        crate::chat::send_recorded(
            &self.context,
            &self.ob,
            key,
            &probe.turn_epoch,
            crate::send_outbox::PERSONA_FAILURE_SEND,
            &line,
            0,
            &guard,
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

    #[cfg(test)]
    fn send_chat_text_inline(
        &self,
        active: &ActiveTurn,
        purpose: &str,
        text: &str,
    ) -> crate::chat::SendReport {
        self.send_chat_text_probe(&active.probe(), purpose, text)
    }

    fn send_chat_text_probe(
        &self,
        probe: &TurnProbe,
        purpose: &str,
        text: &str,
    ) -> crate::chat::SendReport {
        let key = &probe.key;
        let reserved = probe
            .reserved_authority
            .as_ref()
            .is_some_and(|a| a.social());
        let report = if reserved && purpose == "reply" {
            let cfg = match self.context.load_config() {
                Ok(c) => crate::reserved::config(&c),
                Err(e) => {
                    return crate::chat::SendReport {
                        error: Some(e.into()),
                        ..Default::default()
                    }
                }
            };
            let parts = crate::reserved::reply_parts(text, &cfg);
            let mut total = crate::chat::SendReport::default();
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    match crate::reserved::reply_delay(&self.context, &cfg) {
                        Ok(delay) => std::thread::sleep(Duration::from_millis(delay)),
                        Err(e) => {
                            total.error = Some(e);
                            break;
                        }
                    }
                }
                let report = crate::chat::send_recorded(
                    &self.context,
                    &self.ob,
                    key,
                    &probe.turn_epoch,
                    purpose,
                    part,
                    0,
                    &|| {
                        self.check_authority_probe(probe)
                            .map(|_| ())
                            .map_err(AuthorityCheckError::into_message)
                    },
                );
                total.parts += report.parts;
                total.confirmed += report.confirmed;
                total.delivery_unknown |= report.delivery_unknown;
                total.unknown |= report.unknown;
                let stop_on_error = report.unknown
                    || report.error.as_deref().is_some_and(|e| {
                        e.starts_with("发送已取消：") || e.starts_with("发送意图未能持久记录")
                    });
                if let Some(e) = report.error {
                    total.error = Some(e);
                }
                if stop_on_error {
                    break;
                }
            }
            if total.error.is_none() && total.confirmed > 0 {
                let _ = crate::reserved::record_reply(
                    &self.context,
                    key,
                    crate::parity_clock::now_ms(),
                );
            }
            total
        } else {
            let cfg = match self.context.load_config() {
                Ok(cfg) => cfg,
                Err(error) => {
                    return crate::chat::SendReport {
                        error: Some(error.into()),
                        ..Default::default()
                    }
                }
            };
            crate::chat::send_recorded(
                &self.context,
                &self.ob,
                key,
                &probe.turn_epoch,
                purpose,
                text,
                crate::chat::send_delay_ms(&cfg),
                &|| {
                    self.check_authority_probe(probe)
                        .map(|_| ())
                        .map_err(AuthorityCheckError::into_message)
                },
            )
        };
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
                "{key} [reserved2] 对话端本回合直接输出的这段文本并未外发（仅作内部草稿归档备查）：{}{}",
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
        let social = active
            .reserved_authority
            .as_ref()
            .is_some_and(|a| a.social());
        let parts = if social {
            self.context
                .load_config()
                .ok()
                .map(|c| crate::reserved::reply_parts(plain, &crate::reserved::config(&c)))
        } else {
            None
        };
        let line = match parts.as_ref().filter(|p| !p.is_empty()) {
            Some(parts) => {
                let first = &parts[0];
                format!(
                    "{key} agent 回复：{}{}{}",
                    crate::activity::slice(first, 80),
                    if parts.len() > 1 {
                        format!("（分{}条）", parts.len())
                    } else {
                        String::new()
                    },
                    if first.encode_utf16().count() > 80 {
                        "…"
                    } else {
                        ""
                    }
                )
            }
            None => format!(
                "{key} agent 回复：{}{}",
                crate::activity::slice(plain, 80),
                if plain.encode_utf16().count() > 80 {
                    "…"
                } else {
                    ""
                }
            ),
        };
        crate::activity::append(&self.context, &line);
    }

    fn alert_blocked_reply(&self, cfg: &Value, key: &str) {
        let guard_cfg = self.context.load_config().unwrap_or_else(|_| cfg.clone());
        if !crate::pipeline::outbound_guard_enabled(&guard_cfg)
            || !crate::settings::INTERCEPT_NOTIFY.switch(cfg)
        {
            return;
        }
        crate::admin_alert::notify_admin(
            &self.context,
            cfg,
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

    async fn deliver_chat_or_reserved_reply(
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
        let reply_cfg = self.context.load_config().unwrap_or_else(|_| cfg.clone());
        let audit = crate::pipeline::outbound_guard_enabled(&reply_cfg)
            && (active.mode != Mode::ClosedAgent || !crate::chat::is_owner_key(cfg, key));
        let mut secrets = self.secrets.clone();
        if let Ok(Some(token)) = crate::social_state::token(&self.context, key) {
            secrets.push(token);
        }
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
                self.alert_blocked_reply(cfg, key);
                println!("[chat] {key} 外发回复未通过安全检查（{why}），已阻断")
            }
            crate::chat::Reply::Stopped => {
                println!("[chat] {key} 回合被中止");
                let report = self.send_chat_text(active, "reply", "⏹️ 已停止").await;
                if report.unknown {
                    self.pause_unknown(active, "send-unresolved", "reply delivery is unverified");
                    return DeliveryOutcome::PausedUnknown("reply delivery is unverified".into());
                }
                if let Some(error) = report.error {
                    return DeliveryOutcome::Failed(error);
                }
            }
            crate::chat::Reply::Send(plain) => {
                let silent_for_members = crate::social_state::role_state(&self.context)
                    .ok()
                    .is_some_and(|state| {
                        state.get("mode").and_then(|m| m.as_str()) == Some("silent")
                    })
                    && !crate::chat::is_owner_key(cfg, key);
                if silent_for_members {
                    crate::activity::append(
                        &self.context,
                        &format!("{key} 处于静默状态，截停在途回复"),
                    );
                    println!("[chat] {key} 处于静默状态，截停在途回复");
                } else {
                    self.log_reply_activity(active, &plain);
                    let report = self.send_chat_text(active, "reply", &plain).await;
                    if report.unknown {
                        self.pause_unknown(
                            active,
                            "send-unresolved",
                            "reply delivery is unverified",
                        );
                        return DeliveryOutcome::PausedUnknown(
                            "reply delivery is unverified".into(),
                        );
                    }
                    if let Some(error) = report.error {
                        return DeliveryOutcome::Failed(error);
                    }
                }
            }
        }
        DeliveryOutcome::Ok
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
            .deliver_chat_or_reserved_reply(active, cfg, end_kind, text, send_tool_ok)
            .await
        {
            DeliveryOutcome::Ok => None,
            DeliveryOutcome::PausedUnknown(detail) => Some(Self::paused_unknown_outcome(
                adapter,
                recorder_id.to_string(),
                active.turn_token.clone(),
                detail,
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

    #[allow(clippy::too_many_arguments)]
    async fn execute_admitted(
        &self,
        active: &mut ActiveTurn,
        adapter: &Adapter,
        prompt: &str,
        cli_prompt: &str,
        timeout: Duration,
        cfg: &Value,
        #[cfg(test)] cli_provider: Option<CliTestProvider>,
    ) -> TurnOutcome {
        match adapter {
            Adapter::Harness => {
                let fresh = match self.context.load_config() {
                    Ok(c) => c,
                    Err(e) => {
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
                };
                self.run_harness(active, prompt, timeout, &fresh).await
            }
            Adapter::PinnedCli { backend_id } => {
                self.run_pinned_cli(
                    active,
                    backend_id,
                    cli_prompt,
                    cfg,
                    #[cfg(test)]
                    cli_provider,
                )
                .await
            }
            #[cfg(test)]
            Adapter::Scripted(script) => {
                self.run_scripted(active, script, prompt, cfg).await
            }
        }
    }

    async fn run_pinned_cli(
        &self,
        active: &mut ActiveTurn,
        backend_id: &str,
        cli_prompt: &str,
        cfg: &Value,
        #[cfg(test)] cli_provider: Option<CliTestProvider>,
    ) -> TurnOutcome {
        use crate::backend::BackendError;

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
                    adapter: "cli",
                    turn_id: active.turn_id(),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some(expired),
                };
            }
            Err(err) => {
                self.finish_turn(active, "failed", &err);
                return TurnOutcome::bridge_failure(
                    "cli",
                    active.turn_id(),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    err,
                );
            }
            Ok(false) => {}
        }

        let Some(recorder) = active.recorder.clone() else {
            return TurnOutcome::bridge_failure(
                "cli",
                None,
                Some(active.turn_token.clone()),
                active.unsubmitted,
                "pinned CLI requires a durable bridge turn".into(),
            );
        };
        if active.control.is_cancelled() {
            let reason = active
                .control
                .cancel_reason()
                .unwrap_or_else(|| "cancelled".into());
            let capped = reason == "turnTimeout";
            self.record_facts(
                &key,
                Some(&recorder.id),
                &Facts {
                    ok: false,
                    end_kind: if capped { None } else { Some("cancelled".into()) },
                    cancel_reason: Some(if capped { "harnessDeadline" } else { "harnessCancelled" }),
                    attempt: String::new(),
                    model: None,
                    attempts: 0,
                    prompt_chars: cli_prompt.chars().count(),
                    segments: Vec::new(),
                    turn_ms: 0,
                    total_ms: begun.elapsed().as_millis() as i64,
                },
            );
            self.finalize_cancellation(active, &recorder, "cancelled", &reason);
            return TurnOutcome::cancelled(
                "cli",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                reason,
            );
        }
        let mut attempt = format!("cli:{}", recorder.id);
        if let Err(err) = recorder.attempt(&attempt, "") {
            self.finish_turn(active, "failed", &err);
            return TurnOutcome::bridge_failure(
                "cli",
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
                "cli",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                false,
                err,
            );
        }
        if let Err(err) = recorder.started() {
            self.finish_turn(active, "failed", &err);
            return TurnOutcome::bridge_failure(
                "cli",
                Some(recorder.id),
                Some(active.turn_token.clone()),
                false,
                err,
            );
        }

        let (provider_name, model_name) = crate::model_failure::cli_identity(cfg, backend_id);
        let model_label = Some(format!("{provider_name}/{model_name}"));
        let prompt_chars = cli_prompt.chars().count();
        let mut mask_tokens = crate::activity::known_session_tokens(&self.context);
        if !active.turn_token.is_empty() && !mask_tokens.contains(&active.turn_token) {
            mask_tokens.push(active.turn_token.clone());
        }
        let mut draft_prompt = crate::activity::mask_session_tokens(cli_prompt, &mask_tokens);
        let started_turn = std::time::Instant::now();
        let mut cancel_rx = active.control.subscribe_cancel();
        let mut capped = false;
        let mut invalidated = false;

        for revision in 0..=3 {
            if active.control.is_cancelled() {
                if active.control.cancel_reason().as_deref() == Some("turnTimeout") {
                    capped = true;
                }
            } else {
                match self.check_turn_cap_blocking(active).await {
                    Ok(false) => {}
                    Ok(true) => {
                        self.revoke_harness_cap(active);
                        active.control.cancel("turnTimeout");
                        capped = true;
                    }
                    Err(err) if err.is_unavailable() => {
                        eprintln!(
                            "[turn] {} authority check temporarily unavailable: {}",
                            key,
                            err.into_message()
                        );
                    }
                    Err(_) => {
                        active.control.cancel("turnInvalidated");
                        invalidated = true;
                    }
                }
            }
            if capped || invalidated || active.control.is_cancelled() {
                let cancel_reason = if capped {
                    "harnessDeadline"
                } else if invalidated {
                    "turnInvalidated"
                } else {
                    "harnessCancelled"
                };
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: false,
                        end_kind: if capped { None } else { Some("cancelled".into()) },
                        cancel_reason: Some(cancel_reason),
                        attempt,
                        model: model_label,
                        attempts: revision.max(1),
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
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
                    "cli",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    reason,
                );
            }
            if revision > 0 {
                attempt = format!("cli:{}", crate::turn_ledger::mint_id(""));
                if let Err(err) = recorder
                    .attempt(&attempt, "")
                    .and_then(|_| recorder.accepted(&attempt))
                {
                    let message = format!("回合账本写入失败，不代发：{err}");
                    self.record_facts(
                        &key,
                        Some(&recorder.id),
                        &Facts {
                            ok: false,
                            end_kind: Some("error".into()),
                            cancel_reason: None,
                            attempt,
                            model: model_label,
                            attempts: revision + 1,
                            prompt_chars,
                            segments: Vec::new(),
                            turn_ms: started_turn.elapsed().as_millis() as i64,
                            total_ms: begun.elapsed().as_millis() as i64,
                        },
                    );
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
            }
            let step_started = std::time::Instant::now();
            #[cfg(test)]
            let provider_hook = cli_provider.clone();
            let context = self.context.clone();
            let backend_cfg = cfg.clone();
            let id = backend_id.to_string();
            let req_key = key.clone();
            let prompt_copy = draft_prompt.clone();
            let step_cancel = cancel_rx.clone();

            let mut handle = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(provider) = provider_hook {
                    return provider
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())(&prompt_copy);
                }
                crate::backend::run_cli_by_id_with_cancel(
                    &context,
                    &backend_cfg,
                    &id,
                    &req_key,
                    &prompt_copy,
                    30,
                    Some(&step_cancel),
                )
            });

            let result = loop {
                tokio::select! { biased;
                    changed = cancel_rx.changed(), if !*cancel_rx.borrow() => {
                        if changed.is_ok() && *cancel_rx.borrow() {
                            if active.control.cancel_reason().as_deref() == Some("turnTimeout") {
                                capped = true;
                            }
                            break match handle.await {
                                Ok(res) => res,
                                Err(_) => Err(BackendError::Cancelled("CLI worker cancelled".into())),
                            };
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        match self.check_turn_cap_blocking(active).await {
                            Ok(false) => continue,
                            Ok(true) => {
                                self.revoke_harness_cap(active);
                                active.control.cancel("turnTimeout");
                                capped = true;
                            }
                            Err(err) if err.is_unavailable() => {
                                eprintln!(
                                    "[turn] {} authority poll temporarily unavailable: {}",
                                    key,
                                    err.into_message()
                                );
                                continue;
                            }
                            Err(_) => {
                                active.control.cancel("turnInvalidated");
                                invalidated = true;
                            }
                        }
                        break match handle.await {
                            Ok(res) => res,
                            Err(_) => Err(BackendError::Cancelled("CLI worker cancelled".into())),
                        };
                    }
                    joined = &mut handle => {
                        break match joined {
                            Ok(res) => res,
                            Err(_) => Err(BackendError::Failed("CLI worker panicked".into())),
                        };
                    }
                }
            };

            let elapsed_ms = step_started.elapsed().as_millis() as i64;
            let cancelled = capped
                || invalidated
                || active.control.is_cancelled()
                || matches!(&result, Err(BackendError::Cancelled(_)));

            let trial_record = serde_json::json!({
                "ts": crate::turn_ledger::now_ms(),
                "key": key,
                "backend": backend_id,
                "mode": "text-only",
                "elapsedMs": elapsed_ms,
                "ok": result.is_ok(),
                "chars": result.as_ref().map(|(_, t)| t.trim().chars().count()).unwrap_or(0),
                "err": result.as_ref().err().map(|error| crate::model_failure::Failure::classify("", error.message()).summary()).unwrap_or_default(),
            })
            .to_string();
            let _ = crate::pipeline::append_runtime_log(
                &self.context,
                "logs/opencode-trial.jsonl",
                &trial_record,
            );

            if let Err(BackendError::StopUnconfirmed(detail)) = &result {
                let detail = detail.clone();
                self.pause_unknown(active, "send-unresolved", &detail);
                return TurnOutcome {
                    disposition: TurnDisposition::Paused {
                        reason: "send-unresolved".into(),
                        detail,
                    },
                    adapter: "cli",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: None,
                };
            }

            if cancelled {
                let cancel_reason = if capped {
                    "harnessDeadline"
                } else if invalidated {
                    "turnInvalidated"
                } else {
                    "harnessCancelled"
                };
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: false,
                        end_kind: if capped { None } else { Some("cancelled".into()) },
                        cancel_reason: Some(cancel_reason),
                        attempt,
                        model: model_label,
                        attempts: revision + 1,
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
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
                    "cli",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    reason,
                );
            }

            let (used, text) = match result {
                Ok(value) => value,
                Err(error @ (BackendError::Config(_) | BackendError::Unavailable(_))) => {
                    let message = error.message().to_string();
                    let code = match &error {
                        BackendError::Config(_) => "CLI_CONFIG",
                        BackendError::Unavailable(_) => "CLI_UNAVAILABLE",
                        _ => "BACKEND_ERROR",
                    };
                    let failure = crate::model_failure::Failure::new("backend", code);
                    crate::model_failure::notify(
                        &self.context,
                        cfg,
                        &key,
                        backend_id,
                        &provider_name,
                        &model_name,
                        &failure,
                    );
                    self.record_facts(
                        &key,
                        Some(&recorder.id),
                        &Facts {
                            ok: false,
                            end_kind: Some("error".into()),
                            cancel_reason: None,
                            attempt,
                            model: model_label,
                            attempts: revision + 1,
                            prompt_chars,
                            segments: Vec::new(),
                            turn_ms: started_turn.elapsed().as_millis() as i64,
                            total_ms: begun.elapsed().as_millis() as i64,
                        },
                    );
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
                Err(error) => {
                    let failure = crate::model_failure::Failure::classify("", error.message());
                    let call = crate::model_failure::RefusalCall {
                        turn_id: &recorder.id,
                        index: Some(revision + 1),
                        rpc_id: Some(&attempt),
                    };
                    self.alert_backend_failure(
                        active,
                        cfg,
                        backend_id,
                        &provider_name,
                        &model_name,
                        &failure,
                        &[],
                        Some(call),
                        true,
                    );
                    let attr = active.last_attribution.clone().unwrap();
                    if failure.code != "EMPTY_ANSWER"
                        && self.send_persona_failure_line(active, Some(&attr)).await
                    {
                        return Self::paused_unknown_outcome(
                            "cli",
                            recorder.id,
                            active.turn_token.clone(),
                            "persona failure line delivery is unverified",
                        );
                    }
                    self.record_facts(
                        &key,
                        Some(&recorder.id),
                        &Facts {
                            ok: false,
                            end_kind: Some("error".into()),
                            cancel_reason: None,
                            attempt,
                            model: model_label,
                            attempts: revision + 1,
                            prompt_chars,
                            segments: Vec::new(),
                            turn_ms: started_turn.elapsed().as_millis() as i64,
                            total_ms: begun.elapsed().as_millis() as i64,
                        },
                    );
                    self.finish_turn(active, "failed", &failure.summary());
                    return TurnOutcome {
                        disposition: TurnDisposition::Failed {
                            attribution: attr,
                            unsubmitted: false,
                            owner_interaction_closed: false,
                        },
                        adapter: "cli",
                        turn_id: Some(recorder.id),
                        admitted_token: Some(active.turn_token.clone()),
                        end_kind: Some("error".into()),
                    };
                }
            };

            if text.trim().is_empty() || crate::pipeline::is_silent_marker(&text) {
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: true,
                        end_kind: Some("completed".into()),
                        cancel_reason: None,
                        attempt,
                        model: model_label,
                        attempts: revision + 1,
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
                let observation_sleep = self.finish_turn(active, "completed", "ok");
                return TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep,
                        chars: 0,
                    },
                    adapter: "cli",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("completed".into()),
                };
            }

            let fresh = match self.context.load_config() {
                Ok(c) => c,
                Err(e) => {
                    let message = e.to_string();
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
            };
            let mut outbound_secrets = self.secrets.clone();
            if !active.turn_token.is_empty() {
                outbound_secrets.push(active.turn_token.clone());
            }
            if let Some(why) =
                crate::pipeline::configured_outbound_violation(&fresh, &text, &outbound_secrets)
            {
                let message = format!("被出站哨兵拦下：{why}");
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: false,
                        end_kind: Some("error".into()),
                        cancel_reason: None,
                        attempt,
                        model: model_label,
                        attempts: revision + 1,
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
                self.finish_turn(active, "failed", &message);
                return TurnOutcome::bridge_failure(
                    "cli",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    message,
                );
            }

            let (context, send_key, send_token, send_text, send_at) = (
                self.context.clone(),
                key.clone(),
                active.turn_token.clone(),
                text.clone(),
                self.reminder_group_target_uid(&key, &active.reason),
            );
            let sent = tokio::task::spawn_blocking(move || {
                crate::qq_tools::send_reserved2_reply_with_at(
                    &context,
                    &send_key,
                    &send_token,
                    &send_text,
                    send_at,
                )
            })
            .await;
            let sent = match sent {
                Ok(res) => res,
                Err(_) => {
                    let message = "CLI send worker did not complete".to_string();
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
            };
            let (status, response) = match sent {
                Ok(pair) => pair,
                Err(err) if err.delivery_unknown => {
                    self.pause_unknown(active, "send-unresolved", &err.message);
                    return TurnOutcome {
                        disposition: TurnDisposition::Paused {
                            reason: "send-unresolved".into(),
                            detail: err.message,
                        },
                        adapter: "cli",
                        turn_id: Some(recorder.id),
                        admitted_token: Some(active.turn_token.clone()),
                        end_kind: None,
                    };
                }
                Err(_) => {
                    let message = "CLI reply send failed: companion console unavailable".to_string();
                    eprintln!("[pipeline] {message}");
                    self.record_facts(
                        &key,
                        Some(&recorder.id),
                        &Facts {
                            ok: false,
                            end_kind: Some("error".into()),
                            cancel_reason: None,
                            attempt,
                            model: model_label,
                            attempts: revision + 1,
                            prompt_chars,
                            segments: Vec::new(),
                            turn_ms: started_turn.elapsed().as_millis() as i64,
                            total_ms: begun.elapsed().as_millis() as i64,
                        },
                    );
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
            };
            if status == 500
                && response["unknown"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
            {
                let detail = format!("CLI reply send delivery is unverified (HTTP {status})");
                self.pause_unknown(active, "send-unresolved", &detail);
                return TurnOutcome {
                    disposition: TurnDisposition::Paused {
                        reason: "send-unresolved".into(),
                        detail,
                    },
                    adapter: "cli",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: None,
                };
            }
            if status == 429
                || (status == 403 && crate::group_mute::active(&self.context, &key).is_some())
            {
                if status == 403 {
                    println!("[pipeline] {key} 禁言中，CLI 回复未发送");
                }
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: true,
                        end_kind: Some("completed".into()),
                        cancel_reason: None,
                        attempt,
                        model: model_label,
                        attempts: revision + 1,
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
                let observation_sleep = self.finish_turn(active, "completed", "ok");
                return TurnOutcome {
                    disposition: TurnDisposition::Completed {
                        observation_sleep,
                        chars: 0,
                    },
                    adapter: "cli",
                    turn_id: Some(recorder.id),
                    admitted_token: Some(active.turn_token.clone()),
                    end_kind: Some("completed".into()),
                };
            }
            if !(200..300).contains(&status) || response["ok"] == false {
                let message = format!("CLI reply send failed: HTTP {status}");
                self.record_facts(
                    &key,
                    Some(&recorder.id),
                    &Facts {
                        ok: false,
                        end_kind: Some("error".into()),
                        cancel_reason: None,
                        attempt,
                        model: model_label,
                        attempts: revision + 1,
                        prompt_chars,
                        segments: Vec::new(),
                        turn_ms: started_turn.elapsed().as_millis() as i64,
                        total_ms: begun.elapsed().as_millis() as i64,
                    },
                );
                self.finish_turn(active, "failed", &message);
                return TurnOutcome::bridge_failure(
                    "cli",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    message,
                );
            }
            if response["reviseRequired"] == true {
                if revision == 3 {
                    let message = "CLI reply revision budget is exhausted".to_string();
                    self.record_facts(
                        &key,
                        Some(&recorder.id),
                        &Facts {
                            ok: false,
                            end_kind: Some("error".into()),
                            cancel_reason: None,
                            attempt,
                            model: model_label,
                            attempts: revision + 1,
                            prompt_chars,
                            segments: Vec::new(),
                            turn_ms: started_turn.elapsed().as_millis() as i64,
                            total_ms: begun.elapsed().as_millis() as i64,
                        },
                    );
                    self.finish_turn(active, "failed", &message);
                    return TurnOutcome::bridge_failure(
                        "cli",
                        Some(recorder.id),
                        Some(active.turn_token.clone()),
                        false,
                        message,
                    );
                }
                crate::model_failure::merge_refs(
                    &mut active.carried_messages,
                    crate::model_failure::message_refs(&response["newMessages"]),
                );
                let response =
                    crate::model_view::strip_chat_with_runtime(&self.context, &response, &fresh);
                draft_prompt = crate::activity::mask_session_tokens(
                    &format!(
                        "{draft_prompt}\n\n上一条草稿没有发送：等待期间又有新消息。请据此重写回复，只输出要发到 QQ 的正文；无需回复就输出 [SILENT]。\n【本次消息快照】\n{response}"
                    ),
                    &mask_tokens,
                );
                continue;
            }
            let Some(sent_count) = response["sent"].as_u64() else {
                let message = "CLI send result is unavailable".to_string();
                self.finish_turn(active, "failed", &message);
                return TurnOutcome::bridge_failure(
                    "cli",
                    Some(recorder.id),
                    Some(active.turn_token.clone()),
                    false,
                    message,
                );
            };
            println!("[pipeline] {key} CLI {used} ({elapsed_ms}ms): sent {sent_count}");
            self.record_facts(
                &key,
                Some(&recorder.id),
                &Facts {
                    ok: true,
                    end_kind: Some("completed".into()),
                    cancel_reason: None,
                    attempt,
                    model: model_label,
                    attempts: revision + 1,
                    prompt_chars,
                    segments: Vec::new(),
                    turn_ms: started_turn.elapsed().as_millis() as i64,
                    total_ms: begun.elapsed().as_millis() as i64,
                },
            );
            let observation_sleep = self.finish_turn(active, "completed", "ok");
            return TurnOutcome {
                disposition: TurnDisposition::Completed {
                    observation_sleep,
                    chars: if sent_count > 0 {
                        text.chars().count()
                    } else {
                        0
                    },
                },
                adapter: "cli",
                turn_id: Some(recorder.id),
                admitted_token: Some(active.turn_token.clone()),
                end_kind: Some("completed".into()),
            };
        }
        unreachable!("bounded CLI revision loop always returns")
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

        let route = match ModelRoute::for_conversation(&self.context, cfg, &key) {
            Ok(r) => r,
            Err(e) => {
                self.finish_turn(active, "failed", &e);
                return TurnOutcome::bridge_failure(
                    "harness",
                    active.turn_id(),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    e,
                );
            }
        };
        let harness = match Harness::open(&self.context) {
            Ok(h) => h,
            Err(e) => {
                self.finish_turn(active, "failed", &e);
                return TurnOutcome::bridge_failure(
                    "harness",
                    active.turn_id(),
                    Some(active.turn_token.clone()),
                    active.unsubmitted,
                    e,
                );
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
            recorder: Some(recorder.clone()),
            reserved2_budget: active.reserved2_budget,
            memory_store: Some(memory_store.clone()),
            wake_reason: (active.mode == Mode::Reserved2).then(|| active.reason.clone()),
            prompt: Some(
                active
                    .chat_prompt
                    .clone()
                    .map_or(
                        crate::harness::PromptSource::Rendered {
                            snapshot: false,
                            briefing: false,
                            instruction_spans: Vec::new(),
                        },
                        crate::harness::PromptSource::Chat,
                    ),
            ),
            #[cfg(test)]
            cap_clock: self.cap_clock.clone(),
            ..Default::default()
        };

        let (prompt, layers) = if active.mode == Mode::Reserved2 && active.reason != "wakeReminder" {
            let prep = async {
                let mut record = harness
                    .wake_briefing(&key, &active.turn_epoch)
                    .map_err(crate::briefing::BriefingError::Other)?;
                let (context, config, wake_key, token, reason, prebuilt) = (
                    self.context.clone(),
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
                let (wake, record) = tokio::task::spawn_blocking(move || {
                    let snapshot = crate::briefing::ConsoleHttpWakeSnapshot {
                        context: &context,
                        cfg: &config,
                    };
                    let wake = crate::briefing::assemble_wake(
                        &crate::briefing::WakeRequest {
                            context: &context,
                            cfg: &config,
                            key: &wake_key,
                            sid: &alert_epoch,
                            alert_epoch: &alert_epoch,
                            token: &token,
                            turn_id: &turn,
                            receipt_id: &turn,
                            reason: &reason,
                            prebuilt: &prebuilt,
                            include_token: false,
                            snapshot: &snapshot,
                            memory_store: Some(&wake_store),
                        },
                        &mut record,
                    )?;
                    Ok::<_, crate::briefing::BriefingError>((wake, record))
                })
                .await
                .map_err(|_| crate::briefing::BriefingError::Other("wake briefing worker stopped".to_owned()))??;
                active.carried_messages.clear();
                crate::model_failure::merge_refs(
                    &mut active.carried_messages,
                    crate::model_failure::snapshot_refs(&wake.text).unwrap_or_default(),
                );
                let layers = serde_json::json!({
                    "injected": wake.layers.to_json(),
                    "cut": wake.cut.to_json(),
                });
                delivery.briefing = Some(record);
                delivery.full_prompt = wake.full_text;
                delivery.full_instruction_spans = wake.full_instruction_spans;
                delivery.prompt = Some(crate::harness::PromptSource::Rendered {
                    snapshot: wake.has_snapshot,
                    briefing: true,
                    instruction_spans: wake.instruction_spans,
                });
                delivery.self_identity_line = prebuilt_identity_line.or_else(|| {
                    wake.text
                        .lines()
                        .find(|line| line.starts_with("【你的身份】"))
                        .map(str::to_string)
                });
                delivery.recalled = wake.recalled;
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
        } else if active.mode == Mode::Reserved2 {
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
        let prompt = match &mut delivery.prompt {
            Some(crate::harness::PromptSource::Rendered { instruction_spans, .. }) => {
                crate::model_view::transform_preserving_spans(
                    &prompt,
                    instruction_spans,
                    |text| crate::activity::mask_session_tokens(text, &mask_tokens),
                )
            }
            _ => crate::activity::mask_session_tokens(&prompt, &mask_tokens),
        };
        if let Some(full) = &mut delivery.full_prompt {
            *full = crate::model_view::transform_preserving_spans(
                full,
                &mut delivery.full_instruction_spans,
                |text| crate::activity::mask_session_tokens(text, &mask_tokens),
            );
        }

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

        let tools = match crate::harness::Tools::capture(
            &self.context,
            cfg,
            active.mode,
            &key,
            &active.turn_epoch,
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

        let mut turn = match harness.admit_with_delivery(
            HarnessRequest {
                id: recorder.id.clone(),
                conversation: key.clone(),
                generation: active.turn_epoch.clone(),
                prompt,
                media: active.media_parts.clone(),
                profile: match active.mode {
                    Mode::ClosedAgent | Mode::Reserved2 => active.mode.as_str().to_string(),
                    Mode::Chat | Mode::Reserved => active.preset_chat.clone(),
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
        if let Some(ack) = active.ack.take() {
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
                                if self
                                    .observation_wait_turn_blocking(&key)
                                    .await
                                    .as_deref()
                                    == Some(recorder.id.as_str())
                                {
                                    turn.mark_observation_sleep();
                                }
                                self.revoke_harness_cap(active);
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
            self.revoke_harness_cap(active);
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
        let facts = Facts::of_harness(
            &status,
            invalidated,
            attempt,
            format!("openai/{model}"),
            prompt_chars,
            turn_ms,
            begun.elapsed().as_millis() as i64,
        );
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
            println!(
                "[failover] {key} harness route {} failed ({})",
                failure.route, failure.summary
            );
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
        if active.mode == Mode::Reserved2 {
            let trimmed = text.trim();
            let n = trimmed.chars().count();
            let preview = crate::pipeline::internal_output_preview(&self.context, trimmed);
            if crate::social_state::mode(&self.context) == Mode::Reserved2 {
                self.log_internal_output(&key, trimmed);
            }
            let before_reply = last_ai_reply_at(&self.context, &key);
            println!(
                "[pipeline] {key}：harness 回合结束（输出 {n} 字，{}）｜{preview}",
                if before_reply > 0 && sent_tool_reply {
                    "模型自己发过"
                } else {
                    "模型选择不说"
                }
            );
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
                                self.revoke_harness_cap(active);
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
                    || self
                        .observation_wait_turn_blocking(&active.key)
                        .await
                        .as_deref()
                        == Some(recorder.id.as_str()));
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
                if active.mode == Mode::Reserved2 {
                    let trimmed = text.trim();
                    if crate::social_state::mode(&self.context) == Mode::Reserved2 {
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

const RESERVED2_CAP_BEFORE_ADMISSION: &str = "reserved2 wake reached turnTimeout before admission";

enum LedgerAdmissionError {
    Failed(String),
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

enum DeliveryOutcome {
    Ok,
    PausedUnknown(String),
    Failed(String),
}

#[derive(Clone)]
struct TurnProbe {
    key: String,
    mode: Mode,
    turn_began: i64,
    turn_token: String,
    turn_epoch: String,
    turn_epochs: Vec<String>,
    reserved_authority: Option<crate::reserved::Authority>,
    reserved2_budget: Option<Reserved2Budget>,
    recorder: Option<crate::turn_ledger::Recorder>,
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
    reserved_authority: Option<crate::reserved::Authority>,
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
    chat_prompt: Option<crate::chat::Prompt>,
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
            TurnPayload::Reserved { .. } => Mode::Reserved,
            TurnPayload::Reserved2 { .. } => Mode::Reserved2,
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
            reserved_authority: None,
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
            chat_prompt: None,
            control,
        }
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
            reserved_authority: self.reserved_authority.clone(),
            reserved2_budget: self.reserved2_budget,
            recorder: self.recorder.clone(),
        }
    }
}

impl TurnOutcome {
    fn cancelled(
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
        for mode in [Mode::Chat, Mode::ClosedAgent, Mode::Reserved, Mode::Reserved2] {
            assert!(harness.supports(mode), "the harness runs {mode}");
        }
        let cli = Adapter::PinnedCli {
            backend_id: "fake".into(),
        };
        assert!(cli.supports(Mode::Reserved2));
        assert!(!cli.supports(Mode::Chat) && !cli.supports(Mode::Reserved) && !cli.supports(Mode::ClosedAgent));
        let scripted = Adapter::Scripted(Script::answering("ok"));
        assert_eq!(scripted.id(), "scripted");
        assert!(
            [Mode::Chat, Mode::ClosedAgent, Mode::Reserved, Mode::Reserved2]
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
            Engine::selected(&context, &cfg, "group:1", Mode::Chat),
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
                            mode: Mode::Chat,
                            media: vec![],
                            ack: None,
                            before_turn: None,
                        },
                        cli_provider: None,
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
                            cli_prompt: String::new(),
                            cli_prompt_refs: vec![],
                            self_identity: None,
                            dispatch_token: Some(token),
                            dispatch_deadline: Some(2_000),
                            dispatch_wake: None,
                            retries_remaining: Some(false),
                        },
                        cli_provider: None,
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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
                cli_prompt: String::new(),
                cli_prompt_refs: vec![],
                self_identity: None,
                dispatch_token: None,
                dispatch_deadline: None,
                dispatch_wake: None,
                retries_remaining: Some(true),
            },
            cli_provider: None,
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
    async fn t344_pinned_cli_runs_through_turn_engine_records_ledger_timing_and_handles_empty_draft() {
        let fix = EngineFixture::new(
            "cli-empty",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused harness".into(),
                    cli_prompt: "cli prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    Ok(("fixture-cli".into(), "[SILENT]".into()))
                })))),
            })
            .await;
        assert_eq!(
            outcome.disposition,
            TurnDisposition::Completed {
                observation_sleep: false,
                chars: 0,
            }
        );
        assert_eq!(outcome.adapter, "cli");
        let turn_id = outcome.turn_id.expect("pinned CLI turn must open a ledger turn");
        let turn = crate::turn_ledger::read_turn(&fix.context, &turn_id).unwrap().unwrap();
        assert_eq!(turn.backend, "cli");
        let attempt = format!("cli:{turn_id}");
        assert!(
            turn.attempts.iter().any(|a| a.rpc_id == attempt && a.accepted),
            "missing accepted attempt for {turn_id}: {:?}",
            turn.attempts
        );
        assert!(turn.started_at.is_some());
        assert_eq!(turn.state, crate::turn_ledger::State::Completed);
        let timings = fix.timings();
        assert!(
            timings
                .iter()
                .any(|t| t["turnId"] == turn_id && t["ok"] == true && t["endKind"] == "completed"),
            "missing turn-timing.jsonl record for pinned CLI: {timings:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t344_pinned_cli_cancellation_terminates_and_reaps_process_tree() {
        let (cmd, args): (&str, Vec<String>) = if cfg!(windows) {
            ("cmd.exe", vec!["/c".into(), "slow-cli.cmd".into()])
        } else {
            (
                "sh",
                vec![
                    "-c".into(),
                    "cat >/dev/null; printf 1 > \"$HER_RUNTIME_ROOT/data/cli-started.txt\"; sleep 30".into(),
                ],
            )
        };
        let fix = EngineFixture::new(
            "cli-cancel",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {
                    "sessions": {"group:42": "slow-cli"},
                    "list": [{
                        "id": "slow-cli",
                        "kind": "cli",
                        "cmd": cmd,
                        "args": args,
                        "env": {"OPENAI_API_KEY": "fixture-cli-key"}
                    }]
                }
            }),
        );
        if cfg!(windows) {
            std::fs::write(
                fix.root.join("resources/slow-cli.cmd"),
                "@echo off\r\nfindstr . >nul\r\necho 1 > \"%HER_RUNTIME_ROOT%\\data\\cli-started.txt\"\r\nping -n 31 127.0.0.1 >nul\r\n",
            )
            .unwrap();
        }
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let control = TurnControl::new(TurnRoute::Cli);
        let started_marker = fix.root.join("data/cli-started.txt");
        let handle = tokio::spawn({
            let engine = engine.clone();
            let cfg = fix.cfg();
            let control = control.clone();
            async move {
                engine
                    .run(TurnRequest {
                        key: "group:42".into(),
                        reason: "atMention".into(),
                        inbound: vec![],
                        prompt_refs: vec![],
                        cfg,
                        control,
                        payload: TurnPayload::Reserved2 {
                            harness_prompt: "unused".into(),
                            cli_prompt: "hello slow cli".into(),
                            cli_prompt_refs: vec![],
                            self_identity: None,
                            dispatch_token: None,
                            dispatch_deadline: None,
                            dispatch_wake: None,
                            retries_remaining: Some(false),
                        },
                        cli_provider: None,
                    })
                    .await
            }
        });
        let wait_started = tokio::time::timeout(Duration::from_secs(30), async {
            while !started_marker.exists() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await;
        assert!(wait_started.is_ok(), "pinned CLI subprocess never started");
        let cancel_at = std::time::Instant::now();
        control.cancel("superseded");
        let outcome = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("pinned CLI cancellation must reap process tree promptly")
            .unwrap();
        assert!(
            cancel_at.elapsed() < Duration::from_secs(10),
            "cancellation took too long: {:?}",
            cancel_at.elapsed()
        );
        assert!(
            matches!(outcome.disposition, TurnDisposition::Cancelled { .. }),
            "expected Cancelled disposition, got {outcome:?}"
        );
        let turn_id = outcome.turn_id.unwrap();
        let turn = crate::turn_ledger::read_turn(&fix.context, &turn_id).unwrap().unwrap();
        assert_eq!(turn.state, crate::turn_ledger::State::Cancelled);
        let timings = fix.timings();
        assert!(
            timings
                .iter()
                .any(|t| t["turnId"] == turn_id && t["cancelled"] == true),
            "cancelled pinned CLI must emit timing record: {timings:?}"
        );
    }

    #[tokio::test]
    async fn item6_stored_harness_precedence_overrides_cli_pin() {
        let fix = EngineFixture::new(
            "stored-harness-over-pin",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        crate::settings::apply_conversation(
            &fix.context,
            "group:42",
            crate::settings::CONVERSATION_ROUTE.key,
            &json!("primary"),
            "fixture",
            "test",
        )
        .unwrap();
        crate::settings::StoreProbe::at(&fix.root).insert_conversation_value(
            "group:42",
            "conversation.engine",
            "\"harness\"",
        );
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), false).unwrap();
        let (adapter, _gates, _) = engine
            .admit_turn_adapter("group:42", Mode::Reserved2, &TurnControl::default_harness())
            .await
            .unwrap();
        assert!(
            matches!(adapter, Adapter::Harness),
            "stored conversation.engine=harness must override CLI pin, got {}",
            adapter.id()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item7_pre_subscription_cancel_is_durable_and_skips_cli_spawn_and_scripted_started_tx() {
        let control = TurnControl::new(TurnRoute::Cli);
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
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let spawned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawned_flag = spawned.clone();
        let cli_outcome = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: control.clone(),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "should never run".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |_| {
                    spawned_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(("fixture-cli".into(), "unexpected".into()))
                })))),
            })
            .await;
        assert!(
            !spawned.load(std::sync::atomic::Ordering::SeqCst),
            "pre-cancelled pinned CLI must not spawn"
        );
        assert!(
            matches!(cli_outcome.disposition, TurnDisposition::Cancelled { .. }),
            "expected Cancelled disposition, got {cli_outcome:?}"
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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

    fn start_mock_send_server(
        responses: Vec<(u16, String)>,
    ) -> (u16, Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut queue = std::collections::VecDeque::from(responses);
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let (status, body) = queue
                            .pop_front()
                            .unwrap_or((200, r#"{"ok":true,"sent":1}"#.to_string()));
                        let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                        let reply = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item8_cli_revision_rechecks_cancel_cap_and_keeps_attempt_consistent() {
        // 1) Cancellation between revision 0 reviseRequired and revision 1 prevents spawning revision 1.
        let mut fix_a = EngineFixture::new(
            "cli-rev-cancel",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let control_a = TurnControl::new(TurnRoute::Cli);
        let calls_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_a_ref = calls_a.clone();
        // Cancel via a background hook right after revision 0 draft finishes and enters HTTP send.
        let (port_a, stop_a, srv_a) = {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = stop.clone();
            let ctl_hook = control_a.clone();
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf);
                            // Cancel BEFORE returning reviseRequired:true so revision 1 sees cancellation at top of loop.
                            ctl_hook.cancel("superseded-between-revisions");
                            let body = json!({"ok": true, "reviseRequired": true, "newMessages": []}).to_string();
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(reply.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            (port, stop, handle)
        };
        fix_a.context = fix_a.context.clone().with_console_port(port_a);
        let engine_a = TurnEngine::new(&fix_a.context, &fix_a.cfg(), true).unwrap();
        let outcome_a = engine_a
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_a.cfg(),
                control: control_a,
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "draft 0".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |_| {
                    let idx = calls_a_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(("fixture-cli".into(), format!("draft {idx}")))
                })))),
            })
            .await;
        stop_a.store(true, std::sync::atomic::Ordering::SeqCst);
        srv_a.join().unwrap();
        assert_eq!(
            calls_a.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cancelled revision loop must not spawn revision 1"
        );
        assert!(
            matches!(outcome_a.disposition, TurnDisposition::Cancelled { .. }),
            "expected Cancelled disposition, got {outcome_a:?}"
        );

        // 2) Revision attempt consistency: revision 1 updates attempt/accepted so report/timing match last attempt.
        let (port_b, stop_b, srv_b) = start_mock_send_server(vec![
            (200, json!({"ok": true, "reviseRequired": true, "newMessages": []}).to_string()),
            (200, json!({"ok": true, "sent": 1}).to_string()),
        ]);
        let mut fix_b = EngineFixture::new(
            "cli-rev-attempt",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        fix_b.context = fix_b.context.clone().with_console_port(port_b);
        let engine_b = TurnEngine::new(&fix_b.context, &fix_b.cfg(), true).unwrap();
        let calls_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_b_ref = calls_b.clone();
        let outcome_b = engine_b
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_b.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "draft 0".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |_| {
                    let n = calls_b_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(("fixture-cli".into(), format!("draft {n}")))
                })))),
            })
            .await;
        stop_b.store(true, std::sync::atomic::Ordering::SeqCst);
        srv_b.join().unwrap();
        assert!(matches!(outcome_b.disposition, TurnDisposition::Completed { .. }));
        let turn_id = outcome_b.turn_id.unwrap();
        let turn = crate::turn_ledger::read_turn(&fix_b.context, &turn_id).unwrap().unwrap();
        assert_eq!(turn.attempts.len(), 2, "expected 2 attempts across 1 revision: {:?}", turn.attempts);
        assert!(turn.attempts[1].accepted, "revision 1 attempt must be accepted");
        let timings = fix_b.timings();
        let timing = timings.iter().find(|t| t["turnId"] == turn_id).unwrap();
        assert_eq!(timing["attempts"], 2);
        assert_eq!(
            timing["attemptRpcId"],
            json!(turn.attempts.last().unwrap().rpc_id),
            "timing attemptRpcId must match last ledger attempt"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item9_local_cli_policy_or_unavailable_is_bridge_failure_without_refusal_or_failure_line() {
        for err_kind in ["config", "unavailable"] {
            let fix = EngineFixture::new(
                err_kind,
                "reserved2",
                json!({
                    "consoleToken": "fixture-token",
                    "ownerQQ": 8808,
                    "allow": {"groups": [42]},
                    "backends": {"sessions": {"group:42": "fixture-cli"}}
                }),
            );
            std::fs::write(
                fix.root.join("data/personas.json"),
                json!({
                    "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                    "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                        {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "Should never fire on local bridge failure."}
                    ]}}
                })
                .to_string(),
            )
            .unwrap();
            let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
            let outcome = engine
                .run(TurnRequest {
                    key: "group:42".into(),
                    reason: "atMention".into(),
                    inbound: vec![],
                    prompt_refs: vec![],
                    cfg: fix.cfg(),
                    control: TurnControl::new(TurnRoute::Cli),
                    payload: TurnPayload::Reserved2 {
                        harness_prompt: "unused".into(),
                        cli_prompt: "prompt".into(),
                        cli_prompt_refs: vec![],
                        self_identity: None,
                        dispatch_token: None,
                        dispatch_deadline: None,
                        dispatch_wake: None,
                        retries_remaining: Some(false),
                    },
                    cli_provider: Some(Arc::new(Mutex::new(Box::new(move |_| {
                        if err_kind == "config" {
                            Err(crate::backend::BackendError::Config("URL outside selected dependencies (content policy)".into()))
                        } else {
                            Err(crate::backend::BackendError::Unavailable("CLI binary missing".into()))
                        }
                    })))),
                })
                .await;
            assert!(
                matches!(
                    outcome.disposition,
                    TurnDisposition::Failed {
                        attribution: FailureAttribution::BridgeFailure { .. },
                        ..
                    }
                ),
                "{err_kind} must yield BridgeFailure, got {outcome:?}"
            );
            assert!(
                !fix.root.join("data/logs/model-refusals.jsonl").exists(),
                "{err_kind} must not write model-refusals.jsonl"
            );
            let outbox = crate::send_outbox::read_records(&fix.context).unwrap();
            assert!(
                !outbox.iter().any(|r| r["purpose"] == crate::send_outbox::PERSONA_FAILURE_SEND),
                "{err_kind} must not send persona failureLine"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item10_pinned_cli_empty_answer_suppresses_failure_line_and_exit0_diagnostic_never_sends_to_qq() {
        let fix = EngineFixture::new(
            "cli-empty-answer",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        std::fs::write(
            fix.root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [
                    {"version": 1, "approved": true, "name": "Fixture", "core": "Speak.", "failureLine": "Should not send on EMPTY_ANSWER."}
                ]}}
            })
            .to_string(),
        )
        .unwrap();
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    crate::backend::decode_cli_exit("", "", false, "fixture-cli", Some(0))
                        .map(|text| ("fixture-cli".into(), text))
                })))),
            })
            .await;
        assert!(matches!(outcome.disposition, TurnDisposition::Failed { .. }));
        let outbox = crate::send_outbox::read_records(&fix.context).unwrap();
        assert!(
            !outbox.iter().any(|r| r["purpose"] == crate::send_outbox::PERSONA_FAILURE_SEND),
            "EMPTY_ANSWER must suppress persona failureLine: {outbox:?}"
        );

        // Exit-0 JSON error envelopes must fail decode_cli_exit and never hit the QQ send endpoint
        // (while unstructured exit-0 plaintext prose is preserved).
        let send_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_flag = send_hits.clone();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = stop.clone();
        let srv = std::thread::spawn(move || {
            use std::io::Write;
            while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_flag.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"ok\":true,\"sent\":1}");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        let mut fix2 = EngineFixture::new(
            "cli-exit0-diag",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        fix2.context = fix2.context.clone().with_console_port(port);
        let engine2 = TurnEngine::new(&fix2.context, &fix2.cfg(), true).unwrap();
        let outcome2 = engine2
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix2.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    crate::backend::decode_cli_exit(
                        r#"{"type":"error","code":"QUOTA_EXCEEDED","message":"quota"}"#,
                        "",
                        false,
                        "fixture-cli",
                        Some(0),
                    )
                    .map(|text| ("fixture-cli".into(), text))
                })))),
            })
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        srv.join().unwrap();
        assert_eq!(send_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "diagnostic must never be sent to QQ");
        assert!(matches!(outcome2.disposition, TurnDisposition::Failed { .. }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item11_unconfirmed_cli_stop_pauses_instead_of_cancelling() {
        let fix = EngineFixture::new(
            "cli-stop-unconfirmed",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    Err(crate::backend::BackendError::StopUnconfirmed(
                        "process tree cleanup unconfirmed".into(),
                    ))
                })))),
            })
            .await;
        assert!(
            matches!(
                outcome.disposition,
                TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"
            ),
            "unconfirmed CLI stop must pause instead of cancelling/failing, got {outcome:?}"
        );
        let turn = crate::turn_ledger::read_turn(&fix.context, &outcome.turn_id.unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(turn.state, crate::turn_ledger::State::Paused);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item12_ambiguous_qq_delivery_pauses_pinned_cli_and_deliver_chat_reply() {
        // 1) PinnedCli HTTP 500 with unknown outbox entries pauses.
        let (port_a, stop_a, srv_a) = start_mock_send_server(vec![(
            500,
            json!({"ok": false, "unknown": ["batch-1"]}).to_string(),
        )]);
        let mut fix_a = EngineFixture::new(
            "cli-http500-unknown",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        fix_a.context = fix_a.context.clone().with_console_port(port_a);
        let engine_a = TurnEngine::new(&fix_a.context, &fix_a.cfg(), true).unwrap();
        let outcome_a = engine_a
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_a.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    Ok(("fixture-cli".into(), "hello group".into()))
                })))),
            })
            .await;
        stop_a.store(true, std::sync::atomic::Ordering::SeqCst);
        srv_a.join().unwrap();
        assert!(
            matches!(
                outcome_a.disposition,
                TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"
            ),
            "HTTP 500 with unknown outbox items must pause, got {outcome_a:?}"
        );

        // 2) PinnedCli transport ambiguity (server closes connection after reading request without response) pauses.
        let listener_b = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener_b.set_nonblocking(true).unwrap();
        let port_b = listener_b.local_addr().unwrap().port();
        let stop_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_b_flag = stop_b.clone();
        let srv_b = std::thread::spawn(move || {
            use std::io::Read;
            while !stop_b_flag.load(std::sync::atomic::Ordering::SeqCst) {
                match listener_b.accept() {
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
        let mut fix_b = EngineFixture::new(
            "cli-transport-unknown",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        fix_b.context = fix_b.context.clone().with_console_port(port_b);
        let engine_b = TurnEngine::new(&fix_b.context, &fix_b.cfg(), true).unwrap();
        let outcome_b = engine_b
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_b.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(|_| {
                    Ok(("fixture-cli".into(), "hello group".into()))
                })))),
            })
            .await;
        stop_b.store(true, std::sync::atomic::Ordering::SeqCst);
        srv_b.join().unwrap();
        assert!(
            matches!(
                outcome_b.disposition,
                TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"
            ),
            "transport ambiguity on pinned CLI send must pause, got {outcome_b:?}"
        );

        // 3) Chat automatic reply (deliver_chat_or_reserved_reply) pauses when OneBot transport is ambiguous.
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
                    mode: Mode::Chat,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
                cli_provider: None,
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
    async fn item13_masks_known_tokens_across_all_modes_and_blocks_turn_token_in_cli_outbound() {
        use std::io::{Read, Write};
        let other_tok = "other-known-session-token-98765";

        // 1) Chat mode (run_harness) masks known_session_tokens before reaching the model endpoint.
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
                    mode: Mode::Chat,
                    media: vec![],
                    ack: None,
                    before_turn: None,
                },
                cli_provider: None,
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

        // 2) PinnedCli masks known_session_tokens on initial and revised draft_prompt, and blocks active.turn_token outbound.
        let (port_cli, stop_cli, srv_cli) = start_mock_send_server(vec![
            (
                200,
                json!({
                    "ok": true,
                    "reviseRequired": true,
                    "newMessages": [{"sender": "u", "text": format!("new {other_tok}")}]
                })
                .to_string(),
            ),
            (200, json!({"ok": true, "sent": 1}).to_string()),
        ]);
        let mut fix_cli = EngineFixture::new(
            "mask-cli",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        std::fs::write(
            fix_cli.root.join("data/social-v2.json"),
            json!({"conversations": {"group:99": {"agentToken": other_tok}}}).to_string(),
        )
        .unwrap();
        fix_cli.context = RuntimeContext::from_root(&fix_cli.root)
            .unwrap()
            .with_console_port(port_cli);
        let engine_cli = TurnEngine::new(&fix_cli.context, &fix_cli.cfg(), true).unwrap();
        let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ref = seen_prompts.clone();
        let _ = engine_cli
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_cli.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: format!("init {other_tok}"),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |p| {
                    seen_ref.lock().unwrap().push(p.to_string());
                    Ok(("fixture-cli".into(), "safe reply".into()))
                })))),
            })
            .await;
        stop_cli.store(true, std::sync::atomic::Ordering::SeqCst);
        srv_cli.join().unwrap();
        {
            let prompts = seen_prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2, "expected initial + revised prompt: {prompts:?}");
            assert!(
                prompts.iter().all(|p| !p.contains(other_tok)),
                "pinned CLI leaked known session token in prompt: {prompts:?}"
            );
        }

        // 3) Outbound sentinel in run_pinned_cli blocks active.turn_token even when engine.secrets is empty.
        let fix_tok = EngineFixture::new(
            "cli-turn-token-outbound",
            "reserved2",
            json!({
                "consoleToken": "fixture-token",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let dispatch_tok = "turn-dispatch-secret-token-xyz".to_string();
        std::fs::write(
            fix_tok.root.join("data/social-v2.json"),
            json!({"conversations": {"group:42": {"agentToken": dispatch_tok}}}).to_string(),
        )
        .unwrap();
        let engine_tok = TurnEngine::new(&fix_tok.context, &fix_tok.cfg(), true).unwrap();
        let leaked_draft = format!("my token is {dispatch_tok}");
        let outcome_tok = engine_tok
            .run(TurnRequest {
                key: "group:42".into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix_tok.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: "unused".into(),
                    cli_prompt: "prompt".into(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(dispatch_tok),
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |_| {
                    Ok(("fixture-cli".into(), leaked_draft.clone()))
                })))),
            })
            .await;
        assert!(
            outcome_tok
                .error_message()
                .is_some_and(|m| m.contains("出站哨兵")),
            "pinned CLI outbound sentinel must block active.turn_token: {outcome_tok:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_report_propagation_for_ack_reply_and_multipart_inline() {
        use std::io::{Read, Write};

        enum OneBotMode {
            RejectAll,
            DropFirst,
        }
        fn spawn_onebot(mode: OneBotMode) -> (u16, Arc<Mutex<Vec<String>>>, Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = stop.clone();
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let bodies_ref = bodies.clone();
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                            bodies_ref.lock().unwrap().push(req.clone());
                            match mode {
                                OneBotMode::RejectAll => {
                                    let body = r#"{"status":"failed","retcode":1400,"wording":"rejected"}"#;
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                }
                                OneBotMode::DropFirst => {
                                    if req.contains("get_group_msg_history") {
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
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                        Err(_) => break,
                    }
                }
            });
            (port, bodies, stop, handle)
        }

        // 1) ack drop (unknown) -> Paused(send-unresolved)
        {
            let (port, _, stop, srv) = spawn_onebot(OneBotMode::DropFirst);
            let fix = EngineFixture::new("ack-unknown", "chat", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
            std::fs::write(fix.root.join("dependencies.json"), json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
            let ctx = RuntimeContext::from_root(&fix.root).unwrap();
            let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap()
                .with_scripted(Script::sequence(vec![ScriptTurn::answering("[SILENT]")]));
            let outcome = engine.run(TurnRequest {
                key: "group:42".into(), reason: "chat".into(), inbound: vec![], prompt_refs: vec![],
                cfg: ctx.load_config().unwrap(), control: TurnControl::default_harness(),
                payload: TurnPayload::Chat { prompt: crate::chat::Prompt::from("hi"), mode: Mode::Chat, media: vec![], ack: Some("thinking".into()), before_turn: None },
                cli_provider: None,
            }).await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            srv.join().unwrap();
            assert!(matches!(outcome.disposition, TurnDisposition::Paused { ref reason, .. } if reason == "send-unresolved"), "ack unknown must pause: {outcome:?}");
        }

        // 2) ack definite error -> Failed (not Completed)
        {
            let (port, _, stop, srv) = spawn_onebot(OneBotMode::RejectAll);
            let fix = EngineFixture::new("ack-error", "chat", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
            std::fs::write(fix.root.join("dependencies.json"), json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
            let ctx = RuntimeContext::from_root(&fix.root).unwrap();
            let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap()
                .with_scripted(Script::sequence(vec![ScriptTurn::answering("[SILENT]")]));
            let outcome = engine.run(TurnRequest {
                key: "group:42".into(), reason: "chat".into(), inbound: vec![], prompt_refs: vec![],
                cfg: ctx.load_config().unwrap(), control: TurnControl::default_harness(),
                payload: TurnPayload::Chat { prompt: crate::chat::Prompt::from("hi"), mode: Mode::Chat, media: vec![], ack: Some("thinking".into()), before_turn: None },
                cli_provider: None,
            }).await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            srv.join().unwrap();
            assert!(matches!(outcome.disposition, TurnDisposition::Failed { .. }), "ack error must fail turn: {outcome:?}");
        }

        // 3) deliver_chat_or_reserved_reply definite error -> Failed (not Completed)
        {
            let (port, _, stop, srv) = spawn_onebot(OneBotMode::RejectAll);
            let fix = EngineFixture::new("reply-error", "chat", json!({"consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]}}));
            std::fs::write(fix.root.join("dependencies.json"), json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
            let ctx = RuntimeContext::from_root(&fix.root).unwrap();
            let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap()
                .with_scripted(Script::sequence(vec![ScriptTurn::answering("reply text")]));
            let outcome = engine.run(TurnRequest {
                key: "group:42".into(), reason: "chat".into(), inbound: vec![], prompt_refs: vec![],
                cfg: ctx.load_config().unwrap(), control: TurnControl::default_harness(),
                payload: TurnPayload::Chat { prompt: crate::chat::Prompt::from("hi"), mode: Mode::Chat, media: vec![], ack: None, before_turn: None },
                cli_provider: None,
            }).await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            srv.join().unwrap();
            assert!(matches!(outcome.disposition, TurnDisposition::Failed { .. }), "reply error must fail turn: {outcome:?}");
        }

        // 4) send_chat_text_inline multi-part reserved burst stops on first unknown part
        {
            let (port, bodies, stop, srv) = spawn_onebot(OneBotMode::DropFirst);
            let fix = EngineFixture::new("burst-stop-unknown", "reserved", json!({
                "consoleToken": "synthetic-console-token-474", "ownerQQ": 8808, "allow": {"groups": [42]},
                "social": {"burstEnabled": true, "burstIntervalMinMs": 1, "burstIntervalMaxMs": 1, "longGapProbability": 0.0}
            }));
            std::fs::write(fix.root.join("dependencies.json"), json!({"model": "http://127.0.0.1:1", "onebot": format!("http://127.0.0.1:{port}")}).to_string()).unwrap();
            let ctx = RuntimeContext::from_root(&fix.root).unwrap();
            let authority = crate::reserved::authority_for_test(&ctx, "group:42").unwrap();
            let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap();
            let payload = TurnPayload::Reserved {
                prompt: "hi".into(),
                media: vec![],
                silent: false,
                authority: authority.clone(),
                retries_remaining: false,
            };
            let mut active = ActiveTurn::new("group:42", "reserved", &ctx.load_config().unwrap(), &payload, TurnControl::default_harness());
            active.turn_token = authority.token.clone();
            active.turn_epoch = crate::send_outbox::token_epoch(&authority.token);
            active.reserved_authority = Some(authority);
            let report = engine.send_chat_text_inline(&active, "reply", "first_part second_part");
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            srv.join().unwrap();
            assert!(report.unknown, "first part drop must be unknown: {report:?}");
            let sent_bodies: Vec<_> = bodies.lock().unwrap().iter().filter(|r| r.contains("send_group_msg")).cloned().collect();
            assert_eq!(sent_bodies.len(), 1, "remaining burst parts must not be sent after unknown: {sent_bodies:?}");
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
                mode: Mode::Chat,
                media: vec![],
                ack: None,
                before_turn: None,
            },
            cli_provider: None,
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
            mode: Mode::Chat,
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
            cli_prompt: "hi".into(),
            cli_prompt_refs: vec![],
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
        let engine = TurnEngine::new(&ctx, &ctx.load_config().unwrap(), true).unwrap()
            .with_scripted(Script::sequence(vec![ScriptTurn::failing("model/backend boom", true)]));
        let outcome = engine.run(TurnRequest {
            key: "group:42".into(), reason: "chat".into(), inbound: vec![], prompt_refs: vec![],
            cfg: ctx.load_config().unwrap(), control: TurnControl::default_harness(),
            payload: TurnPayload::Chat { prompt: crate::chat::Prompt::from("hi"), mode: Mode::Chat, media: vec![], ack: None, before_turn: None },
            cli_provider: None,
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
                mode: Mode::Chat,
                media: vec![],
                ack: None,
                before_turn: None,
            },
            cli_provider: None,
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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
        assert_eq!(
            opens, 1,
            "reserved2 harness turn must open MemoryStore once across recall, memory tools, and hit count"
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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
            1,
            "turn engine must reuse the single TurnMemoryStore across impression cards and briefing"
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(token.clone()),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(token),
                    dispatch_deadline: Some(crate::turn_ledger::now_ms() + 10_000),
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: None,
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

    #[tokio::test]
    async fn reserved2_pinned_cli_builds_text_only_prompt_only_when_selected() {
        let fix = EngineFixture::new(
            "pinned-cli-lazy-prompt",
            "reserved2",
            json!({
                "consoleToken": "synthetic-console-token-cli-lazy",
                "ownerQQ": 8808,
                "allow": {"groups": [42]},
                "backends": {"sessions": {"group:42": "fixture-cli"}}
            }),
        );
        let key = "group:42";
        let store_probe = crate::memory::install_open_probe(&fix.context);
        let bl_probe = crate::model_view::install_blacklist_read_probe(&fix.context);
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_ref = captured.clone();
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), true).unwrap();
        let outcome = engine
            .run(TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg: fix.cfg(),
                control: TurnControl::new(TurnRoute::Cli),
                payload: TurnPayload::Reserved2 {
                    harness_prompt: String::new(),
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: Some(("FixtureBot".into(), "9001".into())),
                    dispatch_token: None,
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: Some(false),
                },
                cli_provider: Some(Arc::new(Mutex::new(Box::new(move |prompt| {
                    *captured_ref.lock().unwrap() = prompt.to_string();
                    Ok(("fixture-cli".into(), "[SILENT]".into()))
                })))),
            })
            .await;
        assert!(
            matches!(outcome.disposition, TurnDisposition::Completed { .. }),
            "expected completed pinned CLI wake: {outcome:?}"
        );
        assert_eq!(outcome.adapter, "cli");
        let seen = captured.lock().unwrap().clone();
        assert!(seen.contains("FixtureBot"), "CLI prompt must carry identity: {seen}");
        assert!(seen.contains("【这次怎么做】"), "CLI prompt must carry text-only instructions: {seen}");
        assert!(seen.contains("【输出要求】"), "CLI prompt must carry output rules: {seen}");
        assert_eq!(store_probe.opens(), 0, "pinned CLI wake must not open MemoryStore");
        assert_eq!(bl_probe.reads(), 1, "pinned CLI wake must read blacklist once");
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
        let engine = TurnEngine::new(&fix.context, &fix.cfg(), false).unwrap();
        assert!(engine.secrets.contains(&"http-only-secret".to_string()));
        assert!(engine.secrets.contains(&"ws-only-secret".to_string()));

        let same = json!({
            "consoleToken": "fixture-console-token",
            "gateway": {
                "kind": "onebot11",
                "accessToken": "shared-secret",
                "wsAccessToken": "shared-secret"
            }
        });
        let same_engine = TurnEngine::new(&fix.context, &same, false).unwrap();
        assert_eq!(
            same_engine
                .secrets
                .iter()
                .filter(|s| s.as_str() == "shared-secret")
                .count(),
            1
        );
    }
}
