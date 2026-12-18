//! Opt-in cheap single-attempt `Decision call` route (#574, ADR 0015).

use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub(crate) const DECISION_MAX_TOKENS: u32 = 128;
pub(crate) const DECISION_MAX_CONCURRENT: usize = 4;
pub(crate) const DECISION_RATE_CAP_PER_MIN: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatterRequest {
    pub canonical_scope: String,
    pub inbound_key: String,
    pub seq: i64,
    pub sender_label: String,
    pub message_text: String,
    pub context_snippet: String,
    pub expected_generation: i64,
    pub route_id: String,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChatterOutcome {
    pub canonical_scope: String,
    pub inbound_key: String,
    pub seq: i64,
    pub expected_generation: i64,
    pub route_id: String,
    pub wake: bool,
    pub superseded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AffinityScoreRequest {
    pub person_id: String,
    pub canonical_scope: String,
    pub interaction_id: String,
    pub expected_generation: i64,
    pub expected_version: i64,
    pub route_id: String,
    pub timeout: Duration,
    pub summary_input: String,
}

/// Leaf in-memory mutex protecting coalescing slots and per-minute rate windows.
/// Never held across `.await`, SQLite, or any file/store lock.
#[derive(Default)]
struct GateState {
    chatter_active: HashSet<(PathBuf, String)>,
    chatter_pending: HashMap<(PathBuf, String), ChatterRequest>,
    affinity_active: HashSet<(PathBuf, String)>,
    affinity_pending: HashMap<(PathBuf, String), AffinityScoreRequest>,
    rate_windows: HashMap<(PathBuf, String), VecDeque<i64>>,
}

const CHATTER_SYSTEM_PROMPT: &str = "Decide whether to join this group conversation turn. Reply with strict JSON only: {\"wake\":true} or {\"wake\":false}. Output nothing else.";
const AFFINITY_SYSTEM_PROMPT: &str = "Rate relationship warmth delta from this completed interaction from -5 to 5 (0 = neutral). Reply with strict JSON only: {\"delta\":<integer>}. Output nothing else.";
const MAX_CHATTER_MESSAGE_CHARS: usize = 400;
const MAX_CHATTER_CONTEXT_CHARS: usize = 600;
const MAX_CHATTER_SENDER_CHARS: usize = 64;
const MAX_AFFINITY_SUMMARY_CHARS: usize = 800;

enum RawDecisionInput {
    Chatter {
        context_snippet: String,
        sender_label: String,
        message_text: String,
    },
    Affinity {
        summary_input: String,
    },
}

struct PreparedCall {
    route_id: String,
    route: crate::harness::routes::ModelRoute,
    timeout: Duration,
    prompt_input: String,
}

#[derive(Clone, Copy)]
enum DecisionKind {
    Chatter,
    Affinity,
}

struct ActiveSlotGuard {
    state: Arc<Mutex<GateState>>,
    idle_notify: Arc<tokio::sync::Notify>,
    key: (PathBuf, String),
    is_chatter: bool,
    armed: bool,
}

impl ActiveSlotGuard {
    fn new(
        state: Arc<Mutex<GateState>>,
        idle_notify: Arc<tokio::sync::Notify>,
        key: (PathBuf, String),
        is_chatter: bool,
    ) -> Self {
        Self {
            state,
            idle_notify,
            key,
            is_chatter,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            if self.is_chatter {
                guard.chatter_active.remove(&self.key);
                guard.chatter_pending.remove(&self.key);
            } else {
                guard.affinity_active.remove(&self.key);
                guard.affinity_pending.remove(&self.key);
            }
            self.idle_notify.notify_waiters();
        }
    }
}

#[derive(Clone)]
struct GateShared {
    semaphore: Arc<tokio::sync::Semaphore>,
    rate_cap_per_min: usize,
    state: Arc<Mutex<GateState>>,
    idle_notify: Arc<tokio::sync::Notify>,
}

pub(crate) struct DecisionGate {
    #[allow(dead_code)] // Accessed directly by unit tests for saturation checks.
    pub(crate) semaphore: Arc<tokio::sync::Semaphore>,
    shared: GateShared,
}

static DEFAULT_GATE: OnceLock<DecisionGate> = OnceLock::new();

pub(crate) fn default_gate() -> &'static DecisionGate {
    DEFAULT_GATE.get_or_init(|| DecisionGate::new(DECISION_MAX_CONCURRENT, DECISION_RATE_CAP_PER_MIN))
}

impl DecisionGate {
    pub(crate) fn new(max_concurrent: usize, rate_cap_per_min: usize) -> Self {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrent));
        Self {
            semaphore: semaphore.clone(),
            shared: GateShared {
                semaphore,
                rate_cap_per_min,
                state: Arc::new(Mutex::new(GateState::default())),
                idle_notify: Arc::new(tokio::sync::Notify::new()),
            },
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_affinity_idle(&self) {
        loop {
            let notified = self.shared.idle_notify.notified();
            {
                let guard = self.shared.state.lock().unwrap();
                if guard.affinity_active.is_empty() && guard.affinity_pending.is_empty() {
                    return;
                }
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_chatter_idle(&self) {
        loop {
            let notified = self.shared.idle_notify.notified();
            {
                let guard = self.shared.state.lock().unwrap();
                if guard.chatter_active.is_empty() && guard.chatter_pending.is_empty() {
                    return;
                }
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn evaluate_chatter_once(
        &self,
        context: &RuntimeContext,
        req: &ChatterRequest,
    ) -> bool {
        self.shared.evaluate_chatter_once(context, req).await
    }

    #[cfg(test)]
    pub(crate) async fn evaluate_affinity_once(
        &self,
        context: &RuntimeContext,
        req: &AffinityScoreRequest,
    ) -> Option<i32> {
        self.shared.evaluate_affinity_once(context, req).await
    }

    pub(crate) fn spawn_chatter_check(
        &self,
        context: RuntimeContext,
        req: ChatterRequest,
        tx: tokio::sync::mpsc::UnboundedSender<ChatterOutcome>,
    ) {
        self.shared.spawn_chatter_check(context, req, tx);
    }

    pub(crate) fn spawn_affinity_check(&self, context: RuntimeContext, req: AffinityScoreRequest) {
        self.shared.spawn_affinity_check(context, req);
    }
}

impl GateShared {
    fn reserve_rate_slot(&self, root: PathBuf, scope: &str, now_ms: i64) -> bool {
        if self.rate_cap_per_min == 0 {
            return false;
        }
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        let window = guard.rate_windows.entry((root, scope.to_string())).or_default();
        let cutoff = now_ms.saturating_sub(60_000);
        while window.front().is_some_and(|&ts| ts < cutoff) {
            window.pop_front();
        }
        if window.len() >= self.rate_cap_per_min {
            return false;
        }
        window.push_back(now_ms);
        true
    }

    async fn run_one_shot(
        &self,
        context: &RuntimeContext,
        kind: DecisionKind,
        canonical_scope: &str,
        expected_generation: i64,
        expected_route_id: &str,
        raw_input: RawDecisionInput,
        caller_timeout: Duration,
        system_prompt: &str,
    ) -> Option<String> {
        let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
            return None;
        };
        let caller_timeout = caller_timeout.clamp(
            Duration::from_millis(1_000),
            Duration::from_millis(15_000),
        );
        let started = tokio::time::Instant::now();
        let prep_deadline = started + caller_timeout;
        let ctx_bg = context.clone();
        let scope_bg = canonical_scope.to_string();
        let route_bg = expected_route_id.to_string();
        let (permit, prepared) = tokio::time::timeout_at(
            prep_deadline,
            tokio::task::spawn_blocking(move || {
                let prepared = prepare_call(
                    &ctx_bg,
                    kind,
                    &scope_bg,
                    expected_generation,
                    &route_bg,
                    raw_input,
                );
                (permit, prepared)
            }),
        )
        .await
        .ok()?
        .ok()?;
        let _permit = permit;
        let prepared = prepared?;

        let deadline = started + prepared.timeout.min(caller_timeout);
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        let now_ms = crate::parity_clock::now_ms() as i64;
        if !self.reserve_rate_slot(context.runtime_root().to_path_buf(), canonical_scope, now_ms) {
            return None;
        }
        let chain_cfg = crate::harness::routes::ChainConfig {
            context: context.clone(),
            route: prepared.route,
            key: canonical_scope.to_string(),
            generation: String::new(),
            usage_job: crate::harness::usage::DECISION,
            track_steps: false,
            observe_health: false,
            use_failover_memory: false,
            record_events: true,
            record_usage: true,
            allow_retries: false,
            retry_empty: false,
            allow_stream_retry: false,
            complete_on_answer: true,
            fail_action: "the decision request ends",
            deadline_error: "timeout",
            retry_unit: Duration::from_secs(1),
            job_max_tokens: Some(DECISION_MAX_TOKENS),
            deadline,
        };
        let mut adapter = crate::harness::routes::OneShotStep {
            context: context.clone(),
            system: system_prompt.to_string(),
            input: prepared.prompt_input,
            shortened_by_bound: false,
            loopback_only: false,
            last_model: None,
            answered_route: None,
        };
        let mut cancel = crate::harness::routes::Cancellation::none();
        let mut executor = crate::harness::routes::ChainExecutor::new(chain_cfg);
        let outcome =
            tokio::time::timeout_at(deadline, executor.next_answer(&mut adapter, &mut cancel))
                .await
                .ok()?
                .ok()?;
        let _ = prepared.route_id;
        Some(outcome.value)
    }

    async fn evaluate_chatter_once(&self, context: &RuntimeContext, req: &ChatterRequest) -> bool {
        let raw_input = RawDecisionInput::Chatter {
            context_snippet: req.context_snippet.clone(),
            sender_label: req.sender_label.clone(),
            message_text: req.message_text.clone(),
        };
        self.run_one_shot(
            context,
            DecisionKind::Chatter,
            &req.canonical_scope,
            req.expected_generation,
            &req.route_id,
            raw_input,
            req.timeout,
            CHATTER_SYSTEM_PROMPT,
        )
        .await
        .and_then(|raw| parse_chatter_wake(&raw))
        .unwrap_or(false)
    }

    async fn evaluate_affinity_once(
        &self,
        context: &RuntimeContext,
        req: &AffinityScoreRequest,
    ) -> Option<i32> {
        if req.summary_input.trim().is_empty() {
            return None;
        }
        let raw_input = RawDecisionInput::Affinity {
            summary_input: req.summary_input.clone(),
        };
        let raw = self
            .run_one_shot(
                context,
                DecisionKind::Affinity,
                &req.canonical_scope,
                req.expected_generation,
                &req.route_id,
                raw_input,
                req.timeout,
                AFFINITY_SYSTEM_PROMPT,
            )
            .await?;
        parse_affinity_delta(&raw)
    }

    fn spawn_chatter_check(
        &self,
        context: RuntimeContext,
        req: ChatterRequest,
        tx: tokio::sync::mpsc::UnboundedSender<ChatterOutcome>,
    ) {
        let key = (context.runtime_root().to_path_buf(), req.canonical_scope.clone());
        let Ok(mut guard) = self.state.lock() else {
            let _ = tx.send(superseded_chatter_outcome(&req));
            return;
        };
        if guard.chatter_active.contains(&key) {
            if let Some(replaced) = guard.chatter_pending.insert(key, req) {
                let _ = tx.send(superseded_chatter_outcome(&replaced));
            }
            return;
        }
        guard.chatter_active.insert(key.clone());
        drop(guard);

        let shared = self.clone();
        tokio::spawn(async move {
            let mut slot_guard = ActiveSlotGuard::new(
                shared.state.clone(),
                shared.idle_notify.clone(),
                key.clone(),
                true,
            );
            let mut current = req;
            loop {
                let wake = shared.evaluate_chatter_once(&context, &current).await;
                let next = {
                    let Ok(mut guard) = shared.state.lock() else {
                        let _ = tx.send(superseded_chatter_outcome(&current));
                        return;
                    };
                    if let Some(pending) = guard.chatter_pending.remove(&key) {
                        Some(pending)
                    } else {
                        let _ = tx.send(ChatterOutcome {
                            canonical_scope: current.canonical_scope.clone(),
                            inbound_key: current.inbound_key.clone(),
                            seq: current.seq,
                            expected_generation: current.expected_generation,
                            route_id: current.route_id.clone(),
                            wake,
                            superseded: false,
                        });
                        guard.chatter_active.remove(&key);
                        slot_guard.disarm();
                        shared.idle_notify.notify_waiters();
                        None
                    }
                };
                if let Some(pending) = next {
                    let _ = tx.send(superseded_chatter_outcome(&current));
                    current = pending;
                } else {
                    return;
                }
            }
        });
    }

    fn spawn_affinity_check(&self, context: RuntimeContext, req: AffinityScoreRequest) {
        let key = (context.runtime_root().to_path_buf(), req.canonical_scope.clone());
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        if guard.affinity_active.contains(&key) {
            guard.affinity_pending.insert(key, req);
            return;
        }
        guard.affinity_active.insert(key.clone());
        drop(guard);

        let shared = self.clone();
        tokio::spawn(async move {
            let mut slot_guard = ActiveSlotGuard::new(
                shared.state.clone(),
                shared.idle_notify.clone(),
                key.clone(),
                false,
            );
            let mut current = req;
            loop {
                if let Some(delta) = shared.evaluate_affinity_once(&context, &current).await {
                    let ctx_bg = context.clone();
                    let req_bg = current.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        persist_affinity_delta(&ctx_bg, &req_bg, delta);
                    })
                    .await;
                }
                let next = {
                    let Ok(mut guard) = shared.state.lock() else {
                        return;
                    };
                    if let Some(pending) = guard.affinity_pending.remove(&key) {
                        Some(pending)
                    } else {
                        guard.affinity_active.remove(&key);
                        slot_guard.disarm();
                        shared.idle_notify.notify_waiters();
                        None
                    }
                };
                match next {
                    Some(pending) => current = pending,
                    None => return,
                }
            }
        });
    }
}

fn superseded_chatter_outcome(req: &ChatterRequest) -> ChatterOutcome {
    ChatterOutcome {
        canonical_scope: req.canonical_scope.clone(),
        inbound_key: req.inbound_key.clone(),
        seq: req.seq,
        expected_generation: req.expected_generation,
        route_id: req.route_id.clone(),
        wake: false,
        superseded: true,
    }
}

pub(crate) fn active_route_id(cfg: &Value) -> Option<String> {
    let route_id = configured_route_id(cfg)?;
    let chain = crate::harness::routes::chain(cfg).ok()?;
    chain
        .into_iter()
        .any(|spec| spec.id == route_id)
        .then_some(route_id)
}

fn resolve_unthrottled_decision_route(
    context: &RuntimeContext,
    cfg: &Value,
    expected_route_id: &str,
    now_ms: i64,
) -> Option<(String, crate::harness::routes::ModelRoute)> {
    let route_id = configured_route_id(cfg)?;
    if !expected_route_id.is_empty() && route_id != expected_route_id {
        return None;
    }
    let chain = crate::harness::routes::chain(cfg).ok()?;
    let spec = chain.into_iter().find(|spec| spec.id == route_id)?;
    let route =
        crate::harness::routes::ModelRoute::for_walk(context, vec![spec.clone()], true)
            .ok()?;
    if crate::quota_backoff::is_daily_cap_exceeded(context, cfg, now_ms).exceeded {
        return None;
    }
    let pool_key = crate::quota_backoff::route_pool_key(&route.endpoint, &spec);
    if crate::quota_backoff::is_backed_off(context, cfg, &pool_key, now_ms).is_some() {
        return None;
    }
    Some((route_id, route))
}

pub(crate) fn is_decision_route_throttled(
    context: &RuntimeContext,
    cfg: &Value,
    route_id: &str,
    now_ms: i64,
) -> bool {
    let trimmed = route_id.trim();
    if trimmed.is_empty() {
        return true;
    }
    resolve_unthrottled_decision_route(context, cfg, trimmed, now_ms).is_none()
}

fn decision_mode_eligible(context: &RuntimeContext, cfg: &Value) -> bool {
    crate::social_state::mode_checked(context) == Ok(crate::config::Mode::Mimic)
        && crate::config::social_v2_enabled(cfg)
}

fn prepare_call(
    context: &RuntimeContext,
    _kind: DecisionKind,
    canonical_scope: &str,
    expected_generation: i64,
    expected_route_id: &str,
    raw_input: RawDecisionInput,
) -> Option<PreparedCall> {
    let cfg = context.load_config_document().ok()?;
    if !decision_mode_eligible(context, &cfg) {
        return None;
    }
    if !crate::social_state::inbound_admitted(&cfg, canonical_scope) {
        return None;
    }
    let now_ms = crate::parity_clock::now_ms() as i64;
    let (route_id, route) =
        resolve_unthrottled_decision_route(context, &cfg, expected_route_id, now_ms)?;
    let current_gen = crate::memory::open_store(context, &cfg)
        .ok()
        .and_then(|store| store.current_admission_generation(canonical_scope).ok().flatten());
    if current_gen != Some(expected_generation) {
        return None;
    }
    let (secrets, redacted_cfg) = crate::model_view::scrubbing_context(context);
    let session_tokens = crate::activity::known_session_tokens(context);
    let assembled = match raw_input {
        RawDecisionInput::Chatter {
            context_snippet,
            sender_label,
            message_text,
        } => {
            let context_part = scrub_with(
                &secrets,
                &session_tokens,
                &redacted_cfg,
                &context_snippet,
                MAX_CHATTER_CONTEXT_CHARS,
            );
            let sender_part = scrub_with(
                &secrets,
                &session_tokens,
                &redacted_cfg,
                &sender_label,
                MAX_CHATTER_SENDER_CHARS,
            );
            let msg_part = scrub_with(
                &secrets,
                &session_tokens,
                &redacted_cfg,
                &message_text,
                MAX_CHATTER_MESSAGE_CHARS,
            );
            if context_part.is_empty() {
                format!("Speaker: {sender_part}\nMessage: {msg_part}")
            } else {
                format!("Recent:\n{context_part}\nSpeaker: {sender_part}\nMessage: {msg_part}")
            }
        }
        RawDecisionInput::Affinity { summary_input } => {
            let summary_part = scrub_with(
                &secrets,
                &session_tokens,
                &redacted_cfg,
                &summary_input,
                MAX_AFFINITY_SUMMARY_CHARS,
            );
            if summary_part.trim().is_empty() {
                return None;
            }
            summary_part
        }
    };
    let prompt_input = scrub_final(&secrets, &session_tokens, &redacted_cfg, &assembled);
    if prompt_input.trim().is_empty() {
        return None;
    }
    Some(PreparedCall {
        route_id,
        route,
        timeout: timeout_from_config(&cfg),
        prompt_input,
    })
}

fn persist_affinity_delta(context: &RuntimeContext, req: &AffinityScoreRequest, delta: i32) {
    let Ok(cfg) = context.load_config_document() else {
        return;
    };
    if !decision_mode_eligible(context, &cfg) {
        return;
    }
    if !crate::social_state::inbound_admitted(&cfg, &req.canonical_scope) {
        return;
    }
    if is_decision_route_throttled(
        context,
        &cfg,
        &req.route_id,
        crate::parity_clock::now_ms() as i64,
    ) {
        return;
    }
    for attempt in 0..5 {
        match crate::memory::open_store(context, &cfg) {
            Ok(store) => {
                let _ = store.apply_automated_affinity_update(
                    &req.person_id,
                    &req.canonical_scope,
                    &req.interaction_id,
                    delta,
                    req.expected_generation,
                    req.expected_version,
                );
                return;
            }
            Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return,
        }
    }
}

fn scrub_final(
    secrets: &[String],
    session_tokens: &[String],
    redacted_cfg: &Value,
    text: &str,
) -> String {
    let scrubbed = crate::model_view::scrub_secrets(text, secrets);
    let scrubbed = crate::activity::mask_session_tokens(&scrubbed, session_tokens);
    crate::model_view::strip_from_model_text(&scrubbed, redacted_cfg)
}

fn scrub_with(
    secrets: &[String],
    session_tokens: &[String],
    redacted_cfg: &Value,
    text: &str,
    max_chars: usize,
) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    scrub_final(secrets, session_tokens, redacted_cfg, text)
        .chars()
        .take(max_chars)
        .collect()
}

pub(crate) fn configured_route_id(cfg: &Value) -> Option<String> {
    crate::settings::HARNESS_DECISION_ROUTE
        .read(cfg)
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub(crate) fn timeout_from_config(cfg: &Value) -> Duration {
    let ms = crate::settings::HARNESS_DECISION_TIMEOUT_MS
        .integer(cfg)
        .clamp(1_000, 15_000);
    Duration::from_millis(ms as u64)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn scrub_prompt_input(context: &RuntimeContext, text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    let (secrets, redacted_cfg) = crate::model_view::scrubbing_context(context);
    let session_tokens = crate::activity::known_session_tokens(context);
    scrub_with(&secrets, &session_tokens, &redacted_cfg, text, max_chars)
}

pub(crate) fn parse_chatter_wake(raw: &str) -> Option<bool> {
    let Value::Object(map) = serde_json::from_str::<Value>(raw.trim()).ok()? else {
        return None;
    };
    match map.get("wake") {
        Some(Value::Bool(wake)) => Some(*wake),
        _ => None,
    }
}

pub(crate) fn parse_affinity_delta(raw: &str) -> Option<i32> {
    let Value::Object(map) = serde_json::from_str::<Value>(raw.trim()).ok()? else {
        return None;
    };
    let delta = match map.get("delta") {
        Some(Value::Number(n)) => n.as_i64()?,
        _ => return None,
    };
    Some(delta.clamp(-5, 5) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::routes::ModelRoute;
    use crate::runtime::RuntimeArea;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct DecisionFixture {
        root: PathBuf,
        context: RuntimeContext,
        cfg: Value,
        listener: Option<TcpListener>,
    }

    impl Drop for DecisionFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl DecisionFixture {
        async fn new(tag: &str, routes: Value, decision: Value) -> Self {
            let root = crate::install_root::development_root(
                std::env::temp_dir()
                    .join(format!("her-574-{tag}-{}", crate::turn_ledger::mint_id(""))),
            );
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut harness_obj = json!({
                "routes": routes,
                "decision": decision,
            });
            if harness_obj["routes"].is_null() {
                harness_obj.as_object_mut().unwrap().remove("routes");
            }
            let cfg = json!({
                "consoleToken": "synthetic-console-574",
                "allow": { "groups": [1001] },
                "harness": harness_obj,
            });
            std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
            std::fs::write(root.join("config/harness-api-key"), "synthetic-key-574").unwrap();
            std::fs::write(
                root.join("config/model-text-blacklist.json"),
                r#"{"strip":["SECRET_PHRASE_574"]}"#,
            )
            .unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
            std::fs::write(
                root.join("data/social-v2.json"),
                json!({
                    "conversations": {
                        "group:1001": { "agentToken": "synthetic-agent-tok-574" }
                    }
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                json!({
                    "dsh": "http://127.0.0.1:1",
                    "model": format!("http://127.0.0.1:{port}"),
                    "onebot": "http://127.0.0.1:1"
                })
                .to_string(),
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            Self {
                root,
                context,
                cfg,
                listener: Some(listener),
            }
        }
    }

    async fn read_req(socket: &mut tokio::net::TcpStream) -> Value {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = socket.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    return serde_json::from_slice(&buf[end..end + content_len]).unwrap();
                }
            }
        }
        Value::Null
    }

    fn json_ok_body(content: &str) -> String {
        json!({
            "id": "dec-1",
            "object": "chat.completion",
            "model": "openai/gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 11, "completion_tokens": 4, "total_tokens": 15 }
        })
        .to_string()
    }

    #[test]
    fn strict_decision_parsers_fail_closed_and_discard_reason_prose() {
        assert_eq!(parse_chatter_wake(r#"{"wake":true}"#), Some(true));
        assert_eq!(parse_chatter_wake(r#"{"wake":false}"#), Some(false));
        assert_eq!(parse_chatter_wake(r#"{"wake":"yes"}"#), None);
        assert_eq!(parse_chatter_wake("sure, true"), None);
        assert_eq!(parse_chatter_wake(""), None);

        assert_eq!(parse_affinity_delta(r#"{"delta":3,"reason":"should be discarded"}"#), Some(3));
        assert_eq!(parse_affinity_delta(r#"{"delta":-99,"reason":"clamped"}"#), Some(-5));
        assert_eq!(parse_affinity_delta(r#"{"delta":12}"#), Some(5));
        assert_eq!(parse_affinity_delta(r#"{"delta":"2"}"#), None);
        assert_eq!(parse_affinity_delta("not json"), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn disabled_decision_route_makes_zero_model_traffic() {
        let mut fx = DecisionFixture::new(
            "disabled",
            json!([{"id": "fast", "model": "openai/gpt-4o-mini"}]),
            json!({}),
        )
        .await;
        assert_eq!(configured_route_id(&fx.cfg), None);
        assert!(
            !scrub_prompt_input(&fx.context, "SECRET_PHRASE_574 synthetic-agent-tok-574 ok", 200)
                .contains("SECRET_PHRASE_574")
        );
        let listener = fx.listener.take().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let srv = tokio::spawn(async move {
            while let Ok((_s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });
        let gate = DecisionGate::new(4, 12);
        let wake = gate
            .evaluate_chatter_once(
                &fx.context,
                &ChatterRequest {
                    canonical_scope: "group:1001".into(),
                    inbound_key: "in-1".into(),
                    seq: 1,
                    sender_label: "Alice".into(),
                    message_text: "hello?".into(),
                    context_snippet: "".into(),
                    expected_generation: 1,
                    route_id: "".into(),
                    timeout: timeout_from_config(&fx.cfg),
                },
            )
            .await;
        assert!(!wake);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        srv.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn decision_call_single_attempt_scrubs_records_usage_and_propagates_quota_backoff() {
        check_decision_call(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn decision_responses_keeps_the_menu_empty_and_stops_after_one_attempt() {
        check_decision_call(true).await;
    }

    async fn check_decision_call(responses: bool) {
        let mut routes = json!([
            {"id": "fast", "model": "openai/gpt-4o-mini", "maxOutputTokens": 4096, "retry429": true},
            {"id": "backup", "model": "anthropic/claude-3-5-sonnet"}
        ]);
        if responses {
            routes[0]["protocol"] = json!("responses");
            routes[0]["search"] = json!("native");
        }
        let mut fx = DecisionFixture::new(
            if responses { "responses" } else { "loopback" },
            routes,
            json!({"route": "fast", "timeoutMs": 3000}),
        )
        .await;
        assert_eq!(configured_route_id(&fx.cfg).as_deref(), Some("fast"));
        assert_eq!(timeout_from_config(&fx.cfg), Duration::from_millis(3000));

        assert!(!scrub_prompt_input(
            &fx.context,
            "SECRET_PHRASE_574 synthetic-agent-tok-574 ok",
            200
        )
        .contains("SECRET_PHRASE_574"));
        let listener = fx.listener.take().unwrap();
        let srv = tokio::spawn(async move {
            let mut captured = Vec::new();
            let err_body = json!({"error":{"message":"rate limit"}}).to_string();
            let reply = |content: &str| {
                let body = if responses {
                    json!({
                        "id":"dec-1", "object":"response", "status":"completed", "model":"openai/gpt-4o-mini",
                        "output":[{"id":"output-1","type":"message","role":"assistant","status":"completed",
                            "content":[{"type":"output_text","text":content}]}],
                        "usage":{"input_tokens":11,"output_tokens":4,"total_tokens":15}
                    }).to_string()
                } else {
                    json_ok_body(content)
                };
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                )
            };
            let resp1 = reply(r#"{"wake":true}"#);
            let resp2 = reply("malformed-not-json");
            let resp3 = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            for raw in [resp1, resp2, resp3] {
                let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                captured.push(read_req(&mut sock).await);
                sock.write_all(raw.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            (captured, listener)
        });

        let gate = DecisionGate::new(4, 12);
        // 1. Successful wake:true + scrubbing + max_tokens <= 128 + zero tools + job:"decision"
        let wake1 = gate
            .evaluate_chatter_once(
                &fx.context,
                &ChatterRequest {
                    canonical_scope: "group:1001".into(),
                    inbound_key: "in-1".into(),
                    seq: 1,
                    sender_label: "Alice".into(),
                    message_text: "SECRET_PHRASE_574 synthetic-agent-tok-574 hello".into(),
                    context_snippet: "recent context".into(),
                    expected_generation: 1,
                    route_id: "fast".into(),
                    timeout: timeout_from_config(&fx.cfg),
                },
            )
            .await;
        assert!(wake1, "expected wake:true from synthetic loopback");

        // 2. Malformed JSON fails closed to false
        let wake2 = gate
            .evaluate_chatter_once(
                &fx.context,
                &ChatterRequest {
                    canonical_scope: "group:1001".into(),
                    inbound_key: "in-2".into(),
                    seq: 2,
                    sender_label: "Bob".into(),
                    message_text: "ping".into(),
                    context_snippet: "".into(),
                    expected_generation: 1,
                    route_id: "fast".into(),
                    timeout: timeout_from_config(&fx.cfg),
                },
            )
            .await;
        assert!(!wake2, "malformed output must fail closed");

        // 3. 429 on fast route: max_retries=0 (does NOT retry fast or fail over to backup) + backs off pool_fast
        let wake3 = gate
            .evaluate_chatter_once(
                &fx.context,
                &ChatterRequest {
                    canonical_scope: "group:1001".into(),
                    inbound_key: "in-3".into(),
                    seq: 3,
                    sender_label: "Carol".into(),
                    message_text: "hey".into(),
                    context_snippet: "".into(),
                    expected_generation: 1,
                    route_id: "fast".into(),
                    timeout: timeout_from_config(&fx.cfg),
                },
            )
            .await;
        assert!(!wake3);

        // 4. Subsequent call while pool_fast is backed off fails closed with ZERO network requests
        let wake4 = gate
            .evaluate_chatter_once(
                &fx.context,
                &ChatterRequest {
                    canonical_scope: "group:1001".into(),
                    inbound_key: "in-4".into(),
                    seq: 4,
                    sender_label: "Dave".into(),
                    message_text: "hey again".into(),
                    context_snippet: "".into(),
                    expected_generation: 1,
                    route_id: "fast".into(),
                    timeout: timeout_from_config(&fx.cfg),
                },
            )
            .await;
        assert!(!wake4);

        let (requests, listener) = srv.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "unexpected retry, fallback or backed-off request"
        );
        for request in &requests {
            assert_eq!(request["tools"], json!([]));
            if responses {
                assert_eq!(request["store"], false);
                assert!(request["input"].is_array());
                assert!(request.get("previous_response_id").is_none());
                assert_eq!(request["max_output_tokens"], 128);
            } else {
                assert_eq!(request["max_tokens"], 128);
            }
        }
        let dumped = requests[0].to_string();
        assert!(
            !dumped.contains("SECRET_PHRASE_574"),
            "blacklist term leaked: {dumped}"
        );
        assert!(
            !dumped.contains("synthetic-agent-tok-574"),
            "agent token leaked: {dumped}"
        );

        let route = ModelRoute::from_runtime(&fx.context, &fx.cfg).unwrap();
        let pool_fast =
            crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[0].spec);
        let pool_backup =
            crate::quota_backoff::route_pool_key(&route.endpoint, &route.routes[1].spec);
        let now_ms = crate::parity_clock::now_ms() as i64;
        assert!(
            crate::quota_backoff::is_backed_off(&fx.context, &fx.cfg, &pool_fast, now_ms).is_some()
        );
        assert!(
            crate::quota_backoff::is_backed_off(&fx.context, &fx.cfg, &pool_backup, now_ms)
                .is_none()
        );

        let usage_text = fx
            .context
            .read_optional_text(RuntimeArea::Data, "token-usage-rust.jsonl")
            .unwrap()
            .unwrap_or_default();
        // Decision records a settlement per physical call without a provisional request row.
        let settlements: Vec<Value> = usage_text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["k"] == "turn")
            .collect();
        let protocol = if responses {
            "responses"
        } else {
            "chat_completions"
        };
        assert_eq!(settlements.len(), 3);
        let mut ids = std::collections::HashSet::new();
        for row in &settlements {
            assert_eq!(row["job"], "decision");
            assert_eq!(row["route"], "fast");
            assert_eq!(row["protocol"], protocol);
            assert!(ids.insert(row["attemptId"].as_str().unwrap()));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn daily_cap_semaphore_saturation_rate_cap_and_coalescing_fail_closed() {
        let mut fx = DecisionFixture::new(
            "guards",
            json!([{"id": "fast", "model": "openai/gpt-4o-mini"}]),
            json!({"route": "fast", "timeoutMs": 3000}),
        )
        .await;
        // 1. Daily cap exceeded -> 0 network traffic
        fx.cfg["socialV2"] = json!({"quotaBackoff": {"dailyTokensCap": 10}});
        std::fs::write(fx.root.join("config/config.json"), fx.cfg.to_string()).unwrap();
        let now_ms = crate::parity_clock::now_ms() as i64;
        let rec = crate::harness::usage::row(
            &crate::harness::usage::Place {
                key: "group:1001".into(),
                turn: 1,
                step: 0,
                retry: 0,
            },
            "fast",
            "openai/gpt-4o-mini",
            crate::harness::usage::DECISION,
            Some(&genai::chat::Usage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                ..Default::default()
            }),
            now_ms,
        );
        crate::ledger::append_record_for_runtime(&fx.context, &rec).unwrap();
        assert!(
            !scrub_prompt_input(&fx.context, "SECRET_PHRASE_574 synthetic-agent-tok-574 ok", 200)
                .contains("SECRET_PHRASE_574")
        );
        let listener = fx.listener.take().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = read_req(&mut s).await;
                let body = json_ok_body(r#"{"wake":true}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let gate = DecisionGate::new(4, 2);
        let req = ChatterRequest {
            canonical_scope: "group:1001".into(),
            inbound_key: "in-cap".into(),
            seq: 1,
            sender_label: "Alice".into(),
            message_text: "hi".into(),
            context_snippet: "".into(),
            expected_generation: 1,
            route_id: "fast".into(),
            timeout: timeout_from_config(&fx.cfg),
        };
        assert!(!gate.evaluate_chatter_once(&fx.context, &req).await);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Remove daily cap, saturate all 4 semaphore permits -> must fail closed with 0 requests
        fx.cfg["socialV2"] = json!({"quotaBackoff": {"dailyTokensCap": 0}});
        std::fs::write(fx.root.join("config/config.json"), fx.cfg.to_string()).unwrap();
        let _permits = gate.semaphore.acquire_many(4).await.unwrap();
        assert!(!gate.evaluate_chatter_once(&fx.context, &req).await);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        drop(_permits);

        // Pre-dispatch rate cap of 2/min -> 3rd call fails closed without hitting server
        assert!(gate.evaluate_chatter_once(&fx.context, &req).await);
        assert!(gate.evaluate_chatter_once(&fx.context, &req).await);
        assert!(!gate.evaluate_chatter_once(&fx.context, &req).await);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        srv.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spawn_chatter_check_coalesces_to_latest_and_marks_superseded() {
        let mut fx = DecisionFixture::new(
            "coalesce",
            json!([{"id": "fast", "model": "openai/gpt-4o-mini"}]),
            json!({"route": "fast", "timeoutMs": 3000}),
        )
        .await;
        assert!(
            !scrub_prompt_input(&fx.context, "SECRET_PHRASE_574 synthetic-agent-tok-574 ok", 200)
                .contains("SECRET_PHRASE_574")
        );
        let listener = fx.listener.take().unwrap();
        let (first_started_tx, first_started_rx) = tokio::sync::oneshot::channel();
        let release_first = Arc::new(tokio::sync::Notify::new());
        let release_first_srv = release_first.clone();
        let seen_inputs = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_inputs_srv = seen_inputs.clone();
        let srv = tokio::spawn(async move {
            let mut first_started_tx = Some(first_started_tx);
            let mut count = 0usize;
            while let Ok((mut s, _)) = listener.accept().await {
                count += 1;
                let req = read_req(&mut s).await;
                let dumped = req.to_string();
                seen_inputs_srv.lock().unwrap().push(dumped);
                if count == 1 {
                    if let Some(tx) = first_started_tx.take() {
                        let _ = tx.send(());
                    }
                    release_first_srv.notified().await;
                }
                let body = if count == 1 {
                    json_ok_body(r#"{"wake":false}"#)
                } else {
                    json_ok_body(r#"{"wake":true}"#)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let gate = DecisionGate::new(4, 12);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let make_req = |idx: i64| ChatterRequest {
            canonical_scope: "group:1001".into(),
            inbound_key: format!("in-{idx}"),
            seq: idx,
            sender_label: "Alice".into(),
            message_text: format!("msg-{idx}"),
            context_snippet: String::new(),
            expected_generation: 1,
            route_id: "fast".into(),
            timeout: timeout_from_config(&fx.cfg),
        };

        gate.spawn_chatter_check(fx.context.clone(), make_req(1), tx.clone());
        tokio::time::timeout(Duration::from_secs(5), first_started_rx)
            .await
            .unwrap()
            .unwrap();
        gate.spawn_chatter_check(fx.context.clone(), make_req(2), tx.clone());
        gate.spawn_chatter_check(fx.context.clone(), make_req(3), tx);

        // in-2 is displaced in pending queue before hitting the server
        let out_2 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out_2.inbound_key, "in-2");
        assert!(out_2.superseded);
        assert!(!out_2.wake);

        release_first.notify_one();
        let out_1 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out_1.inbound_key, "in-1");
        assert!(out_1.superseded);
        assert!(!out_1.wake);

        let out_3 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out_3.inbound_key, "in-3");
        assert!(!out_3.superseded);
        assert!(out_3.wake);

        let inputs = seen_inputs.lock().unwrap();
        assert_eq!(inputs.len(), 2, "only in-1 and latest in-3 should hit model");
        assert!(inputs[0].contains("msg-1"));
        assert!(inputs[1].contains("msg-3"));
        srv.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn spawn_affinity_check_persists_delta_respects_guards_and_discards_reason() {
        let mut fx = DecisionFixture::new(
            "affinity-persist",
            json!([{"id": "fast", "model": "openai/gpt-4o-mini"}]),
            json!({"route": "fast", "timeoutMs": 3000}),
        )
        .await;
        // Initialize memory store and ensure initial generation is 1, score is neutral 50 (v0).
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let gen = store
            .current_admission_generation("group:1001")
            .unwrap()
            .unwrap();
        let initial = store
            .for_reader("group:1001")
            .affinity_for_person("person-alice")
            .unwrap();
        assert_eq!(initial.score, her_memory::DEFAULT_AFFINITY_SCORE);
        assert_eq!(initial.version, 0);
        drop(store);

        assert!(
            !scrub_prompt_input(&fx.context, "SECRET_PHRASE_574 synthetic-agent-tok-574 ok", 200)
                .contains("SECRET_PHRASE_574")
        );
        let listener = fx.listener.take().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let in_flight_started = Arc::new(tokio::sync::Notify::new());
        let in_flight_started_srv = in_flight_started.clone();
        let release_in_flight = Arc::new(tokio::sync::Notify::new());
        let release_in_flight_srv = release_in_flight.clone();
        let hold_next_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hold_next_request_srv = hold_next_request.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_req(&mut s).await;
                if hold_next_request_srv.swap(false, Ordering::SeqCst) {
                    in_flight_started_srv.notify_one();
                    release_in_flight_srv.notified().await;
                }
                let body = json_ok_body(
                    r#"{"delta":3,"reason":"DISCARDED_REASON_PROSE_574 should never touch disk"}"#,
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let gate = DecisionGate::new(4, 12);
        let direct_delta = gate
            .evaluate_affinity_once(
                &fx.context,
                &AffinityScoreRequest {
                    person_id: "person-alice".into(),
                    canonical_scope: "group:1001".into(),
                    interaction_id: "turn-direct".into(),
                    expected_generation: gen,
                    expected_version: 0,
                    route_id: "fast".into(),
                    timeout: timeout_from_config(&fx.cfg),
                    summary_input: "friendly direct evaluation".into(),
                },
            )
            .await;
        assert_eq!(direct_delta, Some(3));

        gate.spawn_affinity_check(
            fx.context.clone(),
            AffinityScoreRequest {
                person_id: "person-alice".into(),
                canonical_scope: "group:1001".into(),
                interaction_id: "turn-1".into(),
                expected_generation: gen,
                expected_version: 0,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
                summary_input: "warm conversation SECRET_PHRASE_574".into(),
            },
        );
        gate.wait_affinity_idle().await;
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let row = store
            .for_reader("group:1001")
            .affinity_for_person("person-alice")
            .unwrap();
        assert_eq!(row.score, 53);
        assert_eq!(row.version, 1);
        drop(store);

        // Second check with stale expected_generation must be dropped before hitting HTTP server
        let hits_before_stale = hits.load(Ordering::SeqCst);
        gate.spawn_affinity_check(
            fx.context.clone(),
            AffinityScoreRequest {
                person_id: "person-alice".into(),
                canonical_scope: "group:1001".into(),
                interaction_id: "turn-2".into(),
                expected_generation: gen + 99,
                expected_version: 1,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
                summary_input: "stale generation follow-up".into(),
            },
        );
        gate.wait_affinity_idle().await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            hits_before_stale,
            "stale generation must drop pre-dispatch with 0 HTTP hits"
        );
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let after_stale = store
            .for_reader("group:1001")
            .affinity_for_person("person-alice")
            .unwrap();
        assert_eq!(after_stale.score, 53);
        assert_eq!(after_stale.version, 1);

        // Set + Pin + matching check: pinned affinity must not move
        let set_view = store
            .admin()
            .mutate_affinity(
                "person-alice",
                "group:1001",
                her_memory::AffinityAdminAction::Set(60),
                Some(1),
            )
            .unwrap()
            .unwrap();
        let pin_view = store
            .admin()
            .mutate_affinity(
                "person-alice",
                "group:1001",
                her_memory::AffinityAdminAction::Pin(true),
                Some(set_view.version),
            )
            .unwrap()
            .unwrap();
        drop(store);
        gate.spawn_affinity_check(
            fx.context.clone(),
            AffinityScoreRequest {
                person_id: "person-alice".into(),
                canonical_scope: "group:1001".into(),
                interaction_id: "turn-3".into(),
                expected_generation: gen,
                expected_version: pin_view.version,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
                summary_input: "pinned check".into(),
            },
        );
        gate.wait_affinity_idle().await;
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let after_pinned = store
            .for_reader("group:1001")
            .affinity_for_person("person-alice")
            .unwrap();
        assert_eq!(after_pinned.score, 60);
        assert!(after_pinned.pinned);

        // Unpin, then exceed dailyTokensCap while Check 2 HTTP response is in-flight -> post-await recheck drops delta
        let unpin_view = store
            .admin()
            .mutate_affinity(
                "person-alice",
                "group:1001",
                her_memory::AffinityAdminAction::Pin(false),
                Some(after_pinned.version),
            )
            .unwrap()
            .unwrap();
        drop(store);
        hold_next_request.store(true, Ordering::SeqCst);
        gate.spawn_affinity_check(
            fx.context.clone(),
            AffinityScoreRequest {
                person_id: "person-alice".into(),
                canonical_scope: "group:1001".into(),
                interaction_id: "turn-4".into(),
                expected_generation: gen,
                expected_version: unpin_view.version,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
                summary_input: "late backoff check".into(),
            },
        );
        tokio::time::timeout(Duration::from_secs(5), in_flight_started.notified())
            .await
            .unwrap();
        fx.cfg["socialV2"] = json!({"quotaBackoff": {"dailyTokensCap": 10}});
        std::fs::write(fx.root.join("config/config.json"), fx.cfg.to_string()).unwrap();
        release_in_flight.notify_one();
        gate.wait_affinity_idle().await;
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let after_backoff = store
            .for_reader("group:1001")
            .affinity_for_person("person-alice")
            .unwrap();
        assert_eq!(
            after_backoff.score, 60,
            "post-await Check 2 must drop delta when dailyTokensCap is exceeded in flight"
        );
        assert_eq!(after_backoff.version, unpin_view.version);

        // Verify DISCARDED_REASON_PROSE_574 is absent from data files and activity log
        let activity = fx
            .context
            .read_optional_text(RuntimeArea::Data, "activity.log")
            .unwrap()
            .unwrap_or_default();
        assert!(!activity.contains("DISCARDED_REASON_PROSE_574"));
        srv.abort();
    }

    #[tokio::test]
    async fn wrapped_session_tokens_are_masked_before_truncation_and_in_final_prompt() {
        let mut fx = DecisionFixture::new(
            "wrapped-token",
            json!([{ "id": "fast", "model": "openai/gpt-4o-mini" }]),
            json!({ "route": "fast", "timeoutMs": 3000 }),
        )
        .await;
        let wrapped = "prefix synthetic-\n  agent-\ttok-574 suffix";
        let scrubbed_chatter = scrub_prompt_input(&fx.context, wrapped, MAX_CHATTER_MESSAGE_CHARS);
        assert!(
            scrubbed_chatter.contains("***"),
            "masked token expected: {scrubbed_chatter}"
        );
        assert!(!scrubbed_chatter.contains("tok-574"));
        assert!(!scrubbed_chatter.contains("synthetic-agent"));

        let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_srv = captured.clone();
        let listener = fx.listener.take().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let req = read_req(&mut s).await;
                captured_srv.lock().unwrap().push(req);
                let body = json_ok_body(r#"{"wake":false}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let gen = store.current_admission_generation("group:1001").unwrap().unwrap();
        drop(store);

        let prepared = prepare_call(
            &fx.context,
            DecisionKind::Affinity,
            "group:1001",
            gen,
            "fast",
            RawDecisionInput::Affinity {
                summary_input: r#"Alice shared synthetic-agent-\ntok- 574"#.into(),
            },
        )
        .unwrap();
        assert!(!prepared.prompt_input.contains("574"));
        assert!(!prepared.prompt_input.contains("synthetic-agent"));
        assert!(prepared.prompt_input.contains("***"));

        let gate = DecisionGate::new(4, 12);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        gate.spawn_chatter_check(
            fx.context.clone(),
            ChatterRequest {
                canonical_scope: "group:1001".into(),
                inbound_key: "ev-wrap".into(),
                seq: 1,
                sender_label: "Alice".into(),
                message_text: wrapped.into(),
                context_snippet: "synthetic-\n  agent-tok-574".into(),
                expected_generation: gen,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
            },
            tx,
        );
        let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!outcome.wake);
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let body_text = reqs[0].to_string();
        assert!(!body_text.contains("tok-574"), "token fragment leaked: {body_text}");
        assert!(!body_text.contains("synthetic-agent"), "token prefix leaked: {body_text}");
        srv.abort();
    }

    #[tokio::test]
    async fn affinity_check_persists_neutral_zero_delta_interaction() {
        let mut fx = DecisionFixture::new(
            "neutral-delta",
            json!([{ "id": "fast", "model": "openai/gpt-4o-mini" }]),
            json!({ "route": "fast", "timeoutMs": 3000 }),
        )
        .await;
        let listener = fx.listener.take().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let _ = read_req(&mut s).await;
                let body = json_ok_body(r#"{"delta":0,"reason":"neutral check"}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let gen = store.current_admission_generation("group:1001").unwrap().unwrap();
        drop(store);

        let gate = DecisionGate::new(4, 12);
        gate.spawn_affinity_check(
            fx.context.clone(),
            AffinityScoreRequest {
                person_id: "person-neutral".into(),
                canonical_scope: "group:1001".into(),
                interaction_id: "turn:neutral-1".into(),
                expected_generation: gen,
                expected_version: 0,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
                summary_input: "ordinary neutral exchange".into(),
            },
        );
        gate.wait_affinity_idle().await;

        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let row = store
            .for_reader("group:1001")
            .affinity_for_person("person-neutral")
            .unwrap();
        assert_eq!(row.score, 50);
        assert_eq!(row.version, 1, "neutral delta=0 must advance version and record interaction");
        assert!(row.last_interaction_at > 0);
        // Same interaction_id cannot apply a second time even if evaluated again.
        let dup = store
            .apply_automated_affinity_update("person-neutral", "group:1001", "turn:neutral-1", 2, gen, row.version)
            .unwrap();
        assert_eq!(
            dup,
            her_memory::AffinityUpdateOutcome::Rejected(
                her_memory::AffinityRejectReason::DuplicateInteraction
            )
        );
        srv.abort();
    }

    #[tokio::test]
    async fn decision_timeout_includes_blocking_prepare_call_and_skips_rate_slot() {
        let mut fx = DecisionFixture::new(
            "prep-timeout",
            json!([{ "id": "fast", "model": "openai/gpt-4o-mini" }]),
            json!({ "route": "fast", "timeoutMs": 2000 }),
        )
        .await;
        let store = crate::memory::open_store(&fx.context, &fx.cfg).unwrap();
        let gen = store.current_admission_generation("group:1001").unwrap().unwrap();
        drop(store);

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = fx.listener.take().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_req(&mut s).await;
                let body = json_ok_body(r#"{"wake":true}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let restore_lock = fx
            .context
            .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(3500));
            drop(restore_lock);
        });

        let gate = DecisionGate::new(1, 1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let call_started = tokio::time::Instant::now();
        gate.spawn_chatter_check(
            fx.context.clone(),
            ChatterRequest {
                canonical_scope: "group:1001".into(),
                inbound_key: "ev-slow-prep".into(),
                seq: 1,
                sender_label: "Alice".into(),
                message_text: "hello".into(),
                context_snippet: String::new(),
                expected_generation: gen,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
            },
            tx,
        );
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let elapsed = call_started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2800),
            "blocking prepare_call must abort at deadline before the 3500ms lock release (elapsed {elapsed:?})"
        );
        assert_eq!(
            gate.semaphore.available_permits(),
            0,
            "permit must remain held while blocking prepare_call is still executing"
        );
        releaser.join().unwrap();
        let permit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while gate.semaphore.available_permits() == 0
            && tokio::time::Instant::now() < permit_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            gate.semaphore.available_permits(),
            1,
            "permit must be released once blocking prepare_call exits"
        );
        assert!(!first.wake);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "expired preparation must not dispatch a provider request"
        );

        // Immediately following call succeeds, proving rate slot was not burned by expired preparation.
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        gate.spawn_chatter_check(
            fx.context.clone(),
            ChatterRequest {
                canonical_scope: "group:1001".into(),
                inbound_key: "ev-fast-after".into(),
                seq: 2,
                sender_label: "Alice".into(),
                message_text: "hello again".into(),
                context_snippet: String::new(),
                expected_generation: gen,
                route_id: "fast".into(),
                timeout: timeout_from_config(&fx.cfg),
            },
            tx2,
        );
        let second = tokio::time::timeout(Duration::from_secs(5), rx2.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(second.wake);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        srv.abort();
    }
}
