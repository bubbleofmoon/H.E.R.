//! The turn-engine seam: run one admitted turn — admit, stream, cancel, report facts.
//!
//! The pipeline owns admission authority (turn ledger, agent token, mode and permission checks),
//! prompt composition and delivery. An adapter runs the model work of one admitted turn: it submits
//! the prompt, streams the turn, stops when the turn is cancelled and reports the turn's facts
//! (`Facts`), from which the pipeline writes the turn timing record.
//!
//! Adapters: the harness (`Adapter::Harness`, `harness.rs`) and, in tests, the scripted adapter
//! (`Script`).

use crate::conversation_state::ConversationState;
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::time::Duration;

const BUSY: &str = "runtime file is already locked";
const HANDOVER_FIELD: &str = "engineHandover";
pub(crate) type TurnGates = (Option<File>, File);

fn try_gate(context: &RuntimeContext, key: &str) -> Result<File, String> {
    let key = crate::settings::canonical_conversation(key)
        .filter(|canonical| canonical == key)
        .ok_or("invalid conversation key")?;
    context.open_locked_file(RuntimeArea::Data, &format!("locks/engine-{}.lock", key.replace(':', "-")))
}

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
    pub fn selected(_context: &RuntimeContext, _cfg: &Value, _conversation: &str, _mode: &str) -> Result<Self, String> {
        Ok(Self::Harness)
    }

    #[cfg(test)]
    pub(crate) fn parse(value: &Value) -> Result<Self, String> {
        match value.as_str() {
            Some("harness") => Ok(Self::Harness),
            _ => Err("unknown conversation engine selection".into()),
        }
    }

    pub(crate) fn supports(self, mode: &str) -> bool {
        let Self::Harness = self;
        matches!(mode, "chat" | "closed-agent" | "reserved" | "reserved2")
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
    pub(crate) fn supports(&self, mode: &str) -> bool {
        match self {
            Self::Harness => Engine::Harness.supports(mode),
            #[cfg(test)]
            Self::Scripted(_) => true,
        }
    }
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

/// The scripted test adapter: every admitted turn answers `reply` and records what it was asked.
/// Limit: it never observes cancellation or the turn deadline, so its facts never name a cancel reason.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct Script {
    pub reply: Result<String, String>,
    /// The end kind it reports for a reply (`completed`, `aborted`, ...).
    pub end_kind: &'static str,
    /// A send tool of the turn finished successfully.
    pub send_tool_ok: bool,
    /// (conversation, prompt) of each turn it ran.
    pub seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

#[cfg(test)]
impl Script {
    pub(crate) fn answering(text: &str) -> Self {
        Self {
            reply: Ok(text.to_string()),
            end_kind: "completed",
            send_tool_ok: false,
            seen: Default::default(),
        }
    }

    pub(crate) fn seen(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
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
        for mode in ["chat", "closed-agent", "reserved", "reserved2"] {
            assert!(harness.supports(mode), "the harness runs {mode}");
        }
        assert!(
            !harness.supports("simulation") && !harness.supports("") && !harness.supports("Chat"),
            "unknown or unnormalized mode spellings are refused"
        );
        let scripted = Adapter::Scripted(Script::answering("ok"));
        assert_eq!(scripted.id(), "scripted");
        assert!(
            ["chat", "closed-agent", "reserved", "reserved2"].iter().all(|mode| scripted.supports(mode)),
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
            Engine::selected(&context, &cfg, "group:1", "chat"),
            Ok(Engine::Harness),
            "retired DSH must resolve every conversation to Harness"
        );
    }
}
