//! The bridge's single live owner interaction. SQLite owns tool intent and recovery.
use super::{store::record_credentials, tools, Failure};
use crate::runtime::{RuntimeArea, RuntimeContext};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

const SNAPSHOT: &str = "pending-owner-interaction.json";
pub(super) const ASK: &str = "ask_owner";
pub(super) const GROUP_SEND: &str = "qq_send_group_message";
const ANSWER_LIMIT: usize = 2_000;
const OPTION_LIMIT: usize = 4;
const TIMEOUT_NOTICE: &str = "⏰ 等待超限，该请求已自动取消。";
pub(super) const TIMED_OUT: &str = "Owner interaction timed out.";

fn approval_prompt(id: &str) -> String {
    format!("回复 /approve {id} 或 /deny {id}")
}

pub(super) fn question_definition() -> Value {
    json!({
        "name": ASK,
        "description": "Ask the owner one question and wait for the answer.",
        "inputSchema": {
            "type":"object", "additionalProperties":false, "required":["question"],
            "properties":{
                "question":{"type":"string"},
                "options":{"type":"array","items":{"type":"string"}}
            }
        }
    })
}

pub(super) fn group_definition(mut definition: Value) -> Value {
    definition["description"] = json!("Ask the owner to approve sending one text message to an allowed group. The message is sent if approved.");
    if let Some(properties) = definition["inputSchema"]["properties"].as_object_mut() {
        properties.remove("token");
        properties.remove("replyToMessageId");
    }
    definition
}

pub(super) struct Question {
    text: String,
    options: Vec<String>,
}

impl Question {
    pub(super) fn parse(args: &Value) -> Result<Self, Value> {
        let text = args["question"].as_str().unwrap_or("").trim();
        let options = args["options"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let bounded = |text: &str, limit: usize| {
            !text.is_empty() && text.encode_utf16().count() <= limit && !text.chars().any(char::is_control)
        };
        if !bounded(text, 280) || options.len() > OPTION_LIMIT {
            return Err(tools::error("Invalid question or too many options."));
        }
        let mut labels = Vec::<String>::new();
        for option in options {
            let label = option.as_str().unwrap_or("").trim();
            if !bounded(label, 48) || labels.iter().any(|old| old.to_lowercase() == label.to_lowercase()) {
                return Err(tools::error("Invalid or duplicate question option."));
            }
            labels.push(label.into());
        }
        Ok(Self { text: text.into(), options: labels })
    }

    fn display(&self) -> Value {
        let options: Vec<Value> = self.options.iter().map(|label| json!({"label":label})).collect();
        json!({"kind":"question","questions":[{"id":"question","question":self.text,"options":options}]})
    }

    fn notice(&self) -> String {
        let options = self.options.iter().map(|label| format!("「{label}」")).collect::<Vec<_>>().join(" ");
        format!("❓ 请回答：{}\n{options}\n（回复所选选项或直接写出回答）", self.text)
    }

    fn answer(&self, text: &str) -> String {
        self.options.iter().find(|label| label.to_lowercase() == text.to_lowercase())
            .cloned().unwrap_or_else(|| text.to_string())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    id: String,
    key: String,
    session_id: String,
    turn: String,
    epoch: String,
    expires_at: i64,
    display: Value,
}

struct DeferredApproval<'a> {
    admitted: &'a crate::social_state::ModeStamp,
    sender: &'a str,
}

impl Snapshot {
    fn verified_current(
        &self,
        context: &RuntimeContext,
        approval: Option<DeferredApproval<'_>>,
    ) -> Result<bool, String> {
        if self.session_id.trim().is_empty() || self.turn.is_empty() || self.id.trim().is_empty() {
            return Err("owner interaction identity is invalid".into());
        }
        Ok(owner_verified(context, &self.key, &self.epoch, approval)?
            && super::turn_is_live(context, &self.turn)?)
    }

    fn current(&self, context: &RuntimeContext) -> bool {
        // Action paths fail closed. The console must also distinguish an unreadable source.
        self.verified_current(context, None).unwrap_or(false)
    }
}

fn owner_verified(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
    approval: Option<DeferredApproval<'_>>,
) -> Result<bool, String> {
    if let Some(source) = approval {
        // The interaction gate now excludes mode and access writers. Recheck
        // the original event after waiting, before claiming this live slot.
        let selected = crate::social_state::mode_stamp_now(context)
            .map_err(|_| "owner mode is unavailable")?;
        if selected.mode != crate::config::Mode::ClosedAgent || &selected != source.admitted {
            return Ok(false);
        }
        let cfg = crate::schedule::reminder_config(context, &selected)
            .map_err(|_| "owner configuration is unavailable")?;
        if !crate::config::owner_id(&cfg).is_some_and(|owner| {
            owner.matches_conversation(key) && owner.matches_sender(source.sender)
        }) {
            return Ok(false);
        }
    } else {
        let mode =
            crate::social_state::mode_checked(context).map_err(|_| "owner mode is unavailable")?;
        if mode != crate::config::Mode::ClosedAgent
            || !crate::chat::is_owner_key(&context.load_config()?, key)
        {
            return Ok(false);
        }
    }
    let token = crate::social_state::token(context, key).map_err(|_| "owner session is unavailable")?;
    Ok(token.is_some_and(|token| crate::social_state::generation(&token) == epoch))
}

fn owner_current(context: &RuntimeContext, key: &str, epoch: &str) -> bool {
    owner_verified(context, key, epoch, None).unwrap_or(false)
}

pub(crate) fn pending_view(context: &RuntimeContext) -> Result<Option<Value>, String> {
    let Some(text) = context.read_optional_text(RuntimeArea::Data, SNAPSHOT)? else {
        return Ok(None);
    };
    let snapshot: Option<Snapshot> = serde_json::from_str(&text)
        .map_err(|_| "owner interaction snapshot is invalid")?;
    let Some(entry) = snapshot else { return Ok(None) };
    if entry.expires_at <= crate::parity_clock::now_ms() as i64
        || !entry.verified_current(context, None)?
    {
        return Ok(None);
    }
    let mut display = entry.display;
    if display["key"] != entry.key || display["sessionId"] != entry.session_id
        || !matches!(display["kind"].as_str(), Some("approval" | "question"))
    {
        return Err("owner interaction display is invalid".into());
    }
    if display["kind"] == "question" && !valid_question_display(&display) {
        return Err("owner interaction display is invalid".into());
    }
    // The mailbox lease owns the identity, even for repeated identical questions.
    display["requestId"] = json!(entry.id);
    if display["kind"] == "question" {
        display["expiresAt"] = json!(entry.expires_at);
    }
    Ok(Some(display))
}

fn valid_question_display(display: &Value) -> bool {
    let Some(questions) = display["questions"].as_array() else { return false; };
    !questions.is_empty()
        && questions.iter().all(|question| {
            question["question"].as_str().is_some_and(|text| !text.trim().is_empty())
                && question.get("options").is_none_or(|options| {
                    options.as_array().is_some_and(|options| options.iter().all(|option| option["label"].is_string()))
                })
        })
}

struct Pending {
    snapshot: Snapshot,
    expires: Instant,
    state: PendingState,
    wake: Option<oneshot::Sender<()>>,
    approval: bool,
}

enum PendingState {
    Delivering,
    Open,
    Accepted(String),
}

impl Pending {
    fn is_open(&self) -> bool {
        matches!(self.state, PendingState::Open)
    }
}

pub(crate) struct Mailbox {
    context: RuntimeContext,
    // If both are needed, the closed-agent gate precedes this mutex. The mutex covers
    // only the slot and its snapshot write. Release it before authority checks, waits,
    // conversation storage, or the send chain.
    pending: Mutex<Option<Pending>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Forward,
    Accepted,
    Ignored,
    Pending(String),
    Notice(String),
    NoticeAndForward(String),
    NoticeIfNoLegacy(String),
}

impl Mailbox {
    pub(crate) fn start(context: &RuntimeContext) -> Result<Arc<Self>, String> {
        context.write_atomic(RuntimeArea::Data, SNAPSHOT, b"null")?;
        Ok(Arc::new(Self { context: context.clone(), pending: Mutex::new(None) }))
    }

    /// Ingress has already checked the actual sender. Claim exactly the request seen
    /// before waiting on the gate, even if expiry or reset ends it while waiting.
    pub(crate) async fn answer(&self, key: &str, text: &str, gate_wait: Duration) -> Answer {
        self.answer_checked(key, text, gate_wait, None).await
    }

    pub(crate) async fn answer_deferred(
        &self,
        key: &str,
        text: &str,
        admitted: &crate::social_state::ModeStamp,
        sender: &str,
    ) -> Answer {
        self.answer_checked(
            key,
            text,
            crate::closed_agent::GATE_WAIT,
            Some(DeferredApproval { admitted, sender }),
        )
        .await
    }

    async fn answer_checked(
        &self,
        key: &str,
        text: &str,
        gate_wait: Duration,
        approval: Option<DeferredApproval<'_>>,
    ) -> Answer {
        let text = text.trim();
        let mut words = text.split_whitespace();
        let command = words.next().filter(|word| matches!(*word, "/approve" | "/deny"));
        let id = words.next().filter(|_| words.next().is_none());
        // A deferred command stays out of chat and questions. Only the exact
        // lowercase command and matching request ID can decide an approval.
        let approval_command = approval.is_some() || command.is_some();
        let no_pending = || {
            if approval_command && key.starts_with("private:") {
                Answer::NoticeIfNoLegacy("没有待处理的请求。".into())
            } else {
                Answer::Forward
            }
        };
        let snapshot = self.pending.lock().ok().and_then(|slot| {
            let pending = slot.as_ref()?;
            (pending.snapshot.key == key && pending.is_open()).then(|| pending.snapshot.clone())
        });
        let Some(snapshot) = snapshot else { return no_pending() };
        let Ok(_gate) = crate::closed_agent::lock_wait(&self.context, gate_wait).await else {
            return Answer::Notice("⚠️ 系统繁忙，回答未提交，请稍后再回复一次。".into());
        };
        let is_deferred = approval.is_some();
        match snapshot.verified_current(&self.context, approval) {
            Ok(true) => {}
            Ok(false) if is_deferred => return Answer::Ignored,
            Ok(false) => return no_pending(),
            Err(error) if is_deferred => return Answer::Pending(error),
            Err(_) => return no_pending(),
        }
        let Ok(mut slot) = self.pending.lock() else { return no_pending() };
        let Some(pending) = slot.as_mut().filter(|entry| entry.snapshot.id == snapshot.id && entry.is_open()) else {
            return no_pending();
        };
        if Instant::now() >= pending.expires {
            return no_pending();
        }
        let reply = if pending.approval {
            match command.filter(|_| id == Some(snapshot.id.as_str())) {
                Some(decision) => decision,
                None if text.starts_with('/') => return Answer::Notice(approval_prompt(&snapshot.id)),
                None => return Answer::NoticeAndForward(approval_prompt(&snapshot.id)),
            }
        } else if approval_command || text.is_empty() {
            return no_pending();
        } else if text.chars().take(ANSWER_LIMIT + 1).count() > ANSWER_LIMIT {
            return Answer::Notice(format!("⚠️ 回答太长，请缩短至 {ANSWER_LIMIT} 字以内再回复。"));
        } else {
            text
        };
        pending.state = PendingState::Accepted(reply.to_string());
        if let Some(wake) = pending.wake.take() {
            let _ = wake.send(());
        }
        Answer::Accepted
    }

    async fn reserve(
        self: &Arc<Self>,
        snapshot: Snapshot,
        expires: Instant,
        approval: bool,
    ) -> Result<(Lease, oneshot::Receiver<()>), String> {
        let _gate = crate::closed_agent::lock_wait(&self.context, crate::closed_agent::GATE_WAIT).await?;
        if !snapshot.current(&self.context) || Instant::now() >= expires {
            return Err("owner interaction expired or session changed".into());
        }
        let mut slot = self.pending.lock().map_err(|_| "owner interaction is unavailable")?;
        if slot.is_some() {
            return Err("another owner interaction is pending".into());
        }
        let (wake, receiver) = oneshot::channel();
        let lease = Lease { mailbox: self.clone(), id: snapshot.id.clone() };
        *slot = Some(Pending {
            snapshot,
            expires,
            state: PendingState::Delivering,
            wake: Some(wake),
            approval,
        });
        Ok((lease, receiver))
    }
}

struct Lease {
    mailbox: Arc<Mailbox>,
    id: String,
}

impl Lease {
    fn confirm_delivery(&self) -> Result<(), String> {
        let mut slot = self.mailbox.pending.lock().map_err(|_| "owner interaction is unavailable")?;
        let Some(pending) = slot.as_mut().filter(|entry| entry.snapshot.id == self.id) else {
            return Err("owner interaction is unavailable".into());
        };
        if Instant::now() < pending.expires {
            let bytes = serde_json::to_vec(&pending.snapshot).map_err(|_| "owner interaction cannot be displayed")?;
            self.mailbox.context.write_atomic(RuntimeArea::Data, SNAPSHOT, &bytes)?;
            pending.state = PendingState::Open;
        }
        Ok(())
    }

    fn take(&self) -> Option<Pending> {
        let mut slot = self.mailbox.pending.lock().ok()?;
        if slot.as_ref()?.snapshot.id != self.id {
            return None;
        }
        let pending = slot.take();
        if self.mailbox.context.write_atomic(RuntimeArea::Data, SNAPSHOT, b"null").is_err() {
            eprintln!("[owner interaction] snapshot cleanup failed");
        }
        pending
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.take();
    }
}

pub(super) struct Binding<'a> {
    pub mailbox: &'a Arc<Mailbox>,
    pub key: &'a str,
    pub session: &'a str,
    pub turn: &'a str,
    pub epoch: &'a str,
    pub deadline: Instant,
    pub deadline_generation: &'a OnceLock<String>,
}

impl Binding<'_> {
    pub async fn question(&self, args: &Value, cancelled: watch::Receiver<bool>) -> Result<Value, Failure> {
        let question = match Question::parse(args) {
            Ok(question) => question,
            Err(outcome) => return Ok(outcome),
        };
        let context = &self.mailbox.context;
        let mut known = record_credentials(context)?;
        if std::iter::once(&question.text).chain(&question.options).any(|text| {
            crate::activity::mask_log_text(text, &known) != *text
        }) {
            return Ok(tools::error("Question text contains private credentials."));
        }
        let reply = self.wait(question.display(), question.notice(), false, cancelled).await?;
        known.extend(record_credentials(context)?);
        let answer = crate::activity::mask_log_text(&question.answer(&reply), &known);
        Ok(tools::text(&answer, false))
    }

    pub async fn group_send(&self, args: &Value, cancelled: watch::Receiver<bool>) -> Result<Value, Failure> {
        let context = &self.mailbox.context;
        let Some(id) = args["groupId"].as_i64().or_else(|| args["groupId"].as_str()?.parse().ok()) else {
            return Ok(tools::error("Invalid group."));
        };
        if args["groupId"].as_str().is_some_and(|raw| raw != id.to_string()) {
            return Ok(tools::error("Invalid group."));
        }
        let key = format!("group:{id}");
        let text = args["message"].as_str().unwrap_or("");
        if text.encode_utf16().take(501).count() > 500 {
            return Ok(tools::error("Group message exceeds the approval preview limit."));
        }
        let message = crate::outbound_message::normalize(text);
        let cfg = context.load_config().map_err(Failure::from)?;
        let known = record_credentials(context)?;
        if !crate::social_state::approved_group_allowed(&cfg, &key, &message)
            || crate::activity::mask_log_text(&message, &known) != message
        {
            return Ok(tools::error("Group send refused by current settings."));
        }
        let decision = self.wait(
            json!({"kind":"approval","toolName":GROUP_SEND,"target":key,"message":message}),
            format!("🔐 请求向 {key} 发送以下消息：\n{message}"),
            true,
            cancelled.clone(),
        ).await?;
        if decision != "/approve" {
            return Ok(tools::error("The owner refused this send."));
        }
        let context = context.clone();
        let owner = self.key.to_string();
        let epoch = self.epoch.to_string();
        let turn = self.turn.to_string();
        let deadline = self.deadline;
        tokio::task::spawn_blocking(move || {
            let authorized = || !*cancelled.borrow() && Instant::now() < deadline
                && owner_current(&context, &owner, &epoch)
                && context.load_config().is_ok_and(|cfg| {
                    crate::social_state::approved_group_allowed(&cfg, &key, &message)
                })
                && record_credentials(&context).is_ok_and(|known| crate::activity::mask_log_text(&message, &known) == message);
            if !authorized() {
                return tools::error("Group send cancelled.");
            }
            match crate::console::send_approved_group(&context, &key, &message, &turn, &authorized) {
                Ok((_, value)) if value["unknown"].as_array().is_some_and(|items| !items.is_empty()) => {
                    let mut outcome = tools::error("Group send delivery is outcome-unknown.");
                    outcome["_meta"] = json!({"herDelivery":"unknown"});
                    outcome
                }
                Ok((_, value)) if value["ok"] == true => tools::text("Group message sent.", false),
                _ => tools::error("Group send refused or not delivered."),
            }
        }).await.map_err(|_| Failure::Uncertain("Approved send worker did not settle.".into()))
    }

    async fn wait(&self, mut display: Value, mut notice: String, approval: bool, mut cancelled: watch::Receiver<bool>) -> Result<String, Failure> {
        let cfg = self.mailbox.context.load_config().map_err(Failure::from)?;
        let timeout = cfg["questionTimeoutMs"].as_u64().unwrap_or(300_000);
        let now = Instant::now();
        let remaining = self.deadline.saturating_duration_since(now);
        let wait = Duration::from_millis(timeout).min(remaining);
        let expires = now + wait;
        // At the turn cap the turn's timer revokes authority and wakes the waiter.
        let inner_expiry = (expires < self.deadline).then_some(expires);
        let id = crate::turn_ledger::mint_id("request-");
        if approval {
            display["requestId"] = json!(id);
            notice = format!("{}\n{notice}", approval_prompt(&id));
        }
        display["key"] = json!(self.key);
        display["sessionId"] = json!(self.session);
        let mut snapshot = Snapshot {
            id, key: self.key.into(), session_id: self.session.into(), turn: self.turn.into(),
            epoch: self.epoch.into(), expires_at: (crate::parity_clock::now_ms() as i64)
                .saturating_add(wait.as_millis() as i64), display,
        };
        let reservation = self.mailbox.reserve(snapshot.clone(), expires, approval);
        let (lease, receiver) = tokio::select! { biased;
            _ = cancelled.changed() => return Err(Failure::Cancelled),
            _ = wait_until_expiry(inner_expiry) => return Err(TIMED_OUT.into()),
            result = reservation => result?,
        };
        if !self.deliver(snapshot.clone(), notice, Some((expires, cancelled.clone())), false).await? {
            return if *cancelled.borrow() {
                Err(Failure::Cancelled)
            } else {
                Err("Owner interaction could not be delivered.".into())
            };
        }
        if !*cancelled.borrow() {
            lease.confirm_delivery()?;
        }
        let error = match wait_for_reply(&lease, receiver, inner_expiry, &mut cancelled).await {
            Ok(reply) => return Ok(reply),
            Err(error) => error,
        };
        if matches!(&error, Failure::Failed(_))
            && Instant::now() < self.deadline
            && self.deliver(snapshot.clone(), TIMEOUT_NOTICE.into(), Some((self.deadline, cancelled.clone())), true).await?
        {
            return Err(Failure::InteractionClosed);
        }
        if !approval {
            // A definite refusal under the old bound can coincide with the turn cap.
            // Wait for revocation before using the deadline's replacement generation.
            if Instant::now() >= self.deadline && !*cancelled.borrow() {
                let _ = cancelled.changed().await;
            }
            if let Some(generation) = self.deadline_generation.get() {
                snapshot.epoch.clone_from(generation);
                if self.deliver(snapshot, TIMEOUT_NOTICE.into(), None, true).await? {
                    return Err(Failure::InteractionClosed);
                }
            }
        }
        Err(error)
    }

    async fn deliver(
        &self,
        snapshot: Snapshot,
        text: String,
        bound: Option<(Instant, watch::Receiver<bool>)>,
        notice_only: bool,
    ) -> Result<bool, Failure> {
        let context = self.mailbox.context.clone();
        tokio::task::spawn_blocking(move || {
            let cfg = context.load_config().map_err(Failure::from)?;
            let ob = crate::chat::onebot_of(&context, &cfg)?;
            let purpose = if notice_only { "owner-interaction-timeout" } else { "owner-interaction" };
            let cancelled = || bound.as_ref().is_some_and(|(_, signal)| *signal.borrow());
            let report = crate::chat::send_recorded(&context, &ob, &snapshot.key, &snapshot.epoch, purpose, &text, 0, &|| {
                if !cancelled() && bound.as_ref().is_none_or(|(deadline, _)| Instant::now() < *deadline) && snapshot.current(&context) {
                    Ok(())
                } else {
                    Err("owner interaction ended".into())
                }
            });
            if report.unknown {
                return Err(Failure::Uncertain("Owner interaction delivery is outcome-unknown.".into()));
            }
            Ok(report.parts > 0 && report.confirmed == report.parts)
        }).await.map_err(|_| Failure::Uncertain("Owner interaction worker did not settle.".into()))?
    }
}

async fn wait_until_expiry(expires: Option<Instant>) {
    match expires {
        Some(expires) => tokio::time::sleep_until(expires).await,
        None => std::future::pending().await,
    }
}

async fn wait_for_reply(
    lease: &Lease,
    receiver: oneshot::Receiver<()>,
    expires: Option<Instant>,
    cancelled: &mut watch::Receiver<bool>,
) -> Result<String, Failure> {
    let interruption = tokio::select! { biased;
        _ = cancelled.changed() => Some(Failure::Cancelled),
        _ = wait_until_expiry(expires) => Some(Failure::Failed(TIMED_OUT.into())),
        _ = receiver => None,
    };
    // Wakeups only decide when to settle. Taking the slot orders settlement
    // against answer(), regardless of which wakeup arrived first.
    match lease.take().map(|pending| pending.state) {
        Some(PendingState::Accepted(reply)) => Ok(reply),
        _ => Err(interruption.unwrap_or(Failure::Cancelled)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    const OWNER_KEY: &str = "private:42";
    const TOKEN: &str = "synthetic-interaction-token";
    const REQUEST: &str = "request-fixture";
    const TURN: &str = "turn-fixture";

    struct Fixture {
        root: PathBuf,
        mailbox: Arc<Mailbox>,
    }

    impl Fixture {
        fn new() -> Self {
            let root = crate::install_root::development_root(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("her-mailbox-")),
            );
            for dir in ["config", "data", "resources"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(
                root.join("config/config.json"),
                r#"{"ownerQQ":42,"consoleToken":"mailbox-fixture-console"}"#,
            ).unwrap();
            fs::write(root.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
            fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            ).unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let fixture = Self { root, mailbox: Mailbox::start(&context).unwrap() };
            fixture.set_token(TOKEN);
            fixture
        }

        fn set_token(&self, token: &str) {
            self.mailbox.context.write_atomic(
                RuntimeArea::Data,
                "social-v2.json",
                json!({"conversations":{OWNER_KEY:{"agentToken":token}}}).to_string().as_bytes(),
            ).unwrap();
        }

        async fn publish(&self, approval: bool) -> (fs::File, Lease, oneshot::Receiver<()>) {
            self.publish_until(approval, Instant::now() + Duration::from_secs(60)).await
        }

        async fn publish_until(
            &self,
            approval: bool,
            expires: Instant,
        ) -> (fs::File, Lease, oneshot::Receiver<()>) {
            let (owner, lease, reply) = self.reserve_until(approval, expires).await;
            lease.confirm_delivery().unwrap();
            (owner, lease, reply)
        }

        async fn reserve_until(
            &self,
            approval: bool,
            expires: Instant,
        ) -> (fs::File, Lease, oneshot::Receiver<()>) {
            let owner = super::super::turn_owner(&self.mailbox.context, TURN).unwrap();
            let snapshot = Snapshot {
                id: REQUEST.into(),
                key: OWNER_KEY.into(),
                session_id: "session-fixture".into(),
                turn: TURN.into(),
                epoch: crate::social_state::generation(TOKEN),
                expires_at: crate::parity_clock::now_ms() as i64
                    + expires.saturating_duration_since(Instant::now()).as_millis() as i64,
                display: json!({
                    "key":OWNER_KEY, "sessionId":"session-fixture", "kind":"question",
                    "questions":[{"id":"question","question":"Which color?","options":[]}],
                }),
            };
            let (lease, reply) = self.mailbox.reserve(snapshot, expires, approval).await.unwrap();
            (owner, lease, reply)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn pending_question_projection_uses_source_identity_and_expiry() {
        let fixture = Fixture::new();
        let (_owner, _lease, _reply) = fixture.publish(false).await;
        let snapshot_path = fixture.root.join("data").join(SNAPSHOT);
        let read = || crate::closed_agent::pending_view(&fixture.mailbox.context).unwrap();
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(&snapshot_path).unwrap()).unwrap();
        let expires_at = stored["expiresAt"].as_i64().unwrap();

        let first = read();
        let pending = &first["pending"][0];
        assert_eq!(pending["requestId"], json!(REQUEST));
        assert_eq!(pending["expiresAt"], json!(expires_at));
        assert_eq!(pending["questions"], stored["display"]["questions"]);
        assert!(pending.get("turn").is_none());
        assert!(pending.get("epoch").is_none());

        let mut replacement = stored;
        replacement["id"] = json!("request-replacement");
        replacement["display"]["requestId"] = json!(REQUEST);
        replacement["display"]["expiresAt"] = json!(0);
        fs::write(&snapshot_path, replacement.to_string()).unwrap();
        let next = read();
        let pending = &next["pending"][0];
        assert_eq!(pending["requestId"], json!("request-replacement"));
        assert_eq!(pending["expiresAt"], json!(expires_at));
        assert_eq!(pending["questions"], first["pending"][0]["questions"]);

        replacement["expiresAt"] = json!(crate::parity_clock::now_ms() as i64 - 1);
        fs::write(&snapshot_path, replacement.to_string()).unwrap();
        assert_eq!(read()["pending"], json!([]));
    }

    #[tokio::test]
    async fn pending_view_reports_independent_interaction_and_reminder_sources() {
        let fixture = Fixture::new();
        let (_owner, _lease, _reply) = fixture.publish(false).await;
        let read = || crate::closed_agent::pending_view(&fixture.mailbox.context);
        let schedule = fixture.root.join("data/schedule.json");
        let snapshot = fixture.root.join("data").join(SNAPSHOT);
        let healthy = read().unwrap();
        assert_eq!(healthy["sources"], json!({"interactions": true, "reminders": true}));
        assert_eq!(healthy["pending"][0]["kind"], "question");

        fs::write(&schedule, b"{").unwrap();
        let degraded = read().unwrap();
        assert_eq!(degraded["sources"], json!({"interactions": true, "reminders": false}));
        assert_eq!(degraded["pending"], healthy["pending"]);
        fs::write(&snapshot, b"bad snapshot").unwrap();
        assert_eq!(read(), Err("pending work is unavailable".into()));

        fs::remove_file(schedule).unwrap();
        let reminders_only = read().unwrap();
        assert_eq!(reminders_only["sources"], json!({"interactions": false, "reminders": true}));
        assert_eq!(reminders_only["pending"], json!([]));
        fs::remove_file(snapshot).unwrap();
        let recovered = read().unwrap();
        assert_eq!(recovered["sources"], healthy["sources"]);
        assert_eq!(recovered["pending"], json!([]));
    }

    #[tokio::test]
    async fn corrupted_question_display_disables_only_interaction_source() {
        let fixture = Fixture::new();
        let (_owner, _lease, _reply) = fixture.publish(false).await;
        let snapshot_path = fixture.root.join("data").join(SNAPSHOT);
        let read = || crate::closed_agent::pending_view(&fixture.mailbox.context).unwrap();
        let healthy = read();
        assert_eq!(healthy["sources"], json!({"interactions": true, "reminders": true}));
        let mut stored: Value =
            serde_json::from_str(&fs::read_to_string(&snapshot_path).unwrap()).unwrap();

        let schedule = json!({
            "version": 1, "pendingApprovals": [{
                "kind": "create", "id": "remapp-only", "conversation": "group:77",
                "text": "reminder", "at": 123456, "createdAt": 100,
            }],
        });
        fs::write(fixture.root.join("data/schedule.json"), schedule.to_string()).unwrap();
        for invalid in [
            json!([]),
            json!([{"question": ""}]),
            json!([{"question": "Q", "options": null}]),
            json!([{"question": "Q", "options": [{"label": 1}]}]),
        ] {
            stored["display"]["questions"] = invalid;
            fs::write(&snapshot_path, stored.to_string()).unwrap();
            let degraded = read();
            assert_eq!(degraded["sources"], json!({"interactions": false, "reminders": true}));
            assert_eq!(degraded["pending"].as_array().unwrap().len(), 1);
            assert_eq!(degraded["pending"][0]["requestId"], "remapp-only");
        }
        stored["display"] = json!({
            "kind": "approval", "key": OWNER_KEY, "sessionId": "session-fixture",
            "requestId": "wrong-request", "toolName": "owner_tool",
        });
        fs::write(&snapshot_path, stored.to_string()).unwrap();
        let next = read();
        assert_eq!(next["pending"][0]["kind"], "approval");
        assert_eq!(next["pending"][0]["requestId"], REQUEST);
    }

    #[tokio::test]
    async fn pending_view_distinguishes_lost_authority_from_unreadable_authority() {
        let fixture = Fixture::new();
        let (_owner, _lease, _reply) = fixture.publish(false).await;
        let read = || crate::closed_agent::pending_view(&fixture.mailbox.context).unwrap();
        let mode = fixture.root.join("data/mode.json");
        fs::write(&mode, b"{").unwrap();
        assert_eq!(read()["sources"]["interactions"], false);
        assert_eq!(read()["pending"], json!([]));
        fs::write(&mode, r#"{"mode":"chatonly"}"#).unwrap();
        assert_eq!(read()["sources"]["interactions"], true);
        assert_eq!(read()["pending"], json!([]));
        fs::write(mode, r#"{"mode":"closed-agent"}"#).unwrap();
        assert_eq!(read()["pending"][0]["kind"], "question");
        fs::write(fixture.root.join("data/social-v2.json"), b"{").unwrap();
        assert_eq!(read()["sources"]["interactions"], false);
        fixture.set_token("replacement");
        assert_eq!(read()["sources"]["interactions"], true);
        assert_eq!(read()["pending"], json!([]));
    }

    #[tokio::test]
    async fn an_accepted_reply_survives_the_inner_expiry_timer() {
        let fixture = Fixture::new();
        let expires = Instant::now() + Duration::from_secs(2);
        let (_owner, lease, reply) = fixture.publish_until(false, expires).await;
        let (_cancel, mut cancelled) = watch::channel(false);
        let wait = wait_for_reply(&lease, reply, Some(expires), &mut cancelled);
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "Blue", Duration::ZERO).await, Answer::Accepted);
        tokio::time::sleep_until(expires + Duration::from_millis(1)).await;
        assert_eq!(wait.await.ok().as_deref(), Some("Blue"), "inner expiry discarded an accepted reply");
    }

    #[tokio::test]
    async fn an_accepted_reply_survives_turn_deadline_revocation() {
        let fixture = Fixture::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        let (_owner, lease, reply) = fixture.publish_until(false, deadline).await;
        let (cancel, cancelled) = watch::channel(false);
        let mut interaction_cancelled = cancelled.clone();
        let generation = OnceLock::new();
        let context = &fixture.mailbox.context;
        let tools = tools::Tools::capture(
            context, &context.load_config().unwrap(), crate::config::Mode::ClosedAgent, OWNER_KEY,
            &crate::social_state::generation(TOKEN),
        ).unwrap();
        let turn = super::super::settle_turn(
            wait_for_reply(&lease, reply, None, &mut interaction_cancelled),
            Some(deadline), &cancel, cancelled, &tools, &generation, None,
        );
        tokio::pin!(turn);
        assert!(futures_util::poll!(&mut turn).is_pending());
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "Blue", Duration::ZERO).await, Answer::Accepted);
        tokio::time::sleep_until(deadline + Duration::from_millis(1)).await;
        let (result, interrupted) = turn.await;
        assert!(matches!(interrupted, Some(super::super::Status::Failed(reason)) if reason == super::super::DEADLINE_EXCEEDED));
        assert!(generation.get().is_some());
        assert_eq!(result.ok().as_deref(), Some("Blue"), "the turn deadline discarded an accepted reply");
    }

    #[tokio::test]
    async fn explicit_cancellation_preserves_an_accepted_reply_for_settlement() {
        let fixture = Fixture::new();
        let expires = Instant::now() + Duration::from_secs(60);
        let (_owner, lease, reply) = fixture.publish_until(true, expires).await;
        let (cancel, mut cancelled) = watch::channel(false);
        let wait = wait_for_reply(&lease, reply, Some(expires), &mut cancelled);
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert_eq!(
            fixture.mailbox.answer(OWNER_KEY, &format!("/deny {REQUEST}"), Duration::ZERO).await,
            Answer::Accepted,
        );
        cancel.send(true).unwrap();
        assert_eq!(wait.await.ok().as_deref(), Some("/deny"), "cancellation discarded an accepted decision");
    }

    #[tokio::test]
    async fn a_prompt_delivered_after_expiry_never_admits_an_answer() {
        let fixture = Fixture::new();
        let expires = Instant::now() + Duration::from_secs(2);
        let (_owner, lease, reply) = fixture.reserve_until(false, expires).await;
        let early = fixture.mailbox.answer(OWNER_KEY, "Blue", Duration::ZERO).await;
        assert_eq!(early, Answer::Forward, "accepted an answer before delivery was confirmed");
        assert_eq!(pending_view(&fixture.mailbox.context).unwrap(), None);
        tokio::time::sleep_until(expires).await;
        lease.confirm_delivery().unwrap();
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "Green", Duration::ZERO).await, Answer::Forward);
        let (_cancel, mut cancelled) = watch::channel(false);
        assert!(matches!(
            wait_for_reply(&lease, reply, Some(expires), &mut cancelled).await,
            Err(Failure::Failed(_)),
        ));
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "Green", Duration::ZERO).await, Answer::Forward);
        assert_eq!(pending_view(&fixture.mailbox.context).unwrap(), None);
        assert!(fixture.mailbox.pending.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn an_overlong_question_answer_gets_a_notice_and_can_be_retried() {
        let fixture = Fixture::new();
        let (_owner, lease, mut reply) = fixture.publish(false).await;
        let answer = "字".repeat(2_000);
        assert_eq!(
            fixture.mailbox.answer(OWNER_KEY, &format!("{answer}字"), Duration::ZERO).await,
            Answer::Notice("⚠️ 回答太长，请缩短至 2000 字以内再回复。".into()),
        );
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, &answer, Duration::ZERO).await, Answer::Accepted);
        let (_cancel, mut cancelled) = watch::channel(false);
        assert_eq!(wait_for_reply(&lease, reply, None, &mut cancelled).await.ok(), Some(answer));
    }

    #[tokio::test]
    async fn busy_owner_interaction_gate_reports_and_leaves_the_answer_retryable() {
        let fixture = Fixture::new();
        let (_owner, lease, mut reply) = fixture.publish(false).await;
        let held = fixture.mailbox.context.open_locked_file(RuntimeArea::Data, "locks/closed-agent.lock").unwrap();
        assert_eq!(
            fixture.mailbox.answer(OWNER_KEY, "Blue", Duration::ZERO).await,
            Answer::Notice("⚠️ 系统繁忙，回答未提交，请稍后再回复一次。".into()),
            "a busy gate did not report that the answer was unsubmitted"
        );
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        drop(held);
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "Blue", Duration::ZERO).await, Answer::Accepted);
        let (_cancel, mut cancelled) = watch::channel(false);
        assert_eq!(wait_for_reply(&lease, reply, None, &mut cancelled).await.ok().as_deref(), Some("Blue"));
    }

    #[tokio::test]
    async fn stale_owner_interaction_leaves_ordinary_chat_available() {
        let fixture = Fixture::new();
        let (_owner, _lease, mut reply) = fixture.publish(false).await;
        fixture.set_token("rotated-interaction-token");
        assert_eq!(
            fixture.mailbox.answer(OWNER_KEY, "ordinary chat", Duration::ZERO).await,
            Answer::Forward,
            "a stale request swallowed ordinary chat"
        );
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn an_expired_owner_interaction_does_not_consume_late_chat_or_commands() {
        let fixture = Fixture::new();
        let (_owner, _lease, mut reply) = fixture.publish(true).await;
        fixture.mailbox.pending.lock().unwrap().as_mut().unwrap().expires = Instant::now();
        assert_eq!(
            fixture.mailbox.answer(OWNER_KEY, &format!("/approve {REQUEST}"), Duration::ZERO).await,
            Answer::NoticeIfNoLegacy("没有待处理的请求。".into()),
            "an expired request accepted a late approval"
        );
        assert_eq!(fixture.mailbox.answer(OWNER_KEY, "ordinary chat", Duration::ZERO).await, Answer::Forward);
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn the_mailbox_binds_both_approval_commands_to_the_private_conversation_key() {
        let fixture = Fixture::new();
        for decision in ["/approve", "/deny"] {
            let (_owner, lease, mut reply) = fixture.publish(true).await;
            let command = format!("{decision} {REQUEST}");
            assert_eq!(
                fixture.mailbox.answer("group:43", &command, Duration::ZERO).await,
                Answer::Forward,
                "a matching group command claimed the private decision"
            );
            assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            assert_eq!(fixture.mailbox.answer(OWNER_KEY, &command, Duration::ZERO).await, Answer::Accepted);
            let (_cancel, mut cancelled) = watch::channel(false);
            assert_eq!(wait_for_reply(&lease, reply, None, &mut cancelled).await.ok().as_deref(), Some(decision));
        }
    }

    async fn recorded_owner_message(
        fixture: &Fixture,
        text: &str,
        after_receipt: impl FnOnce(),
        on_contention: Option<(&'static str, &'static str)>,
    ) -> (bool, Vec<Value>) {
        receive_owner_message(
            fixture,
            text,
            after_receipt,
            on_contention.map(|(name, bytes)| (fixture.root.join("data").join(name), bytes)),
            None,
        )
        .await
    }

    fn outbox(context: &RuntimeContext) -> Option<String> {
        context
            .read_optional_text(RuntimeArea::Data, crate::send_outbox::ISOLATED_OUTBOX_FILE)
            .unwrap()
    }

    async fn receive_owner_message(
        fixture: &Fixture,
        text: &str,
        after_receipt: impl FnOnce(),
        on_contention: Option<(PathBuf, &'static str)>,
        recover: Option<Box<dyn FnOnce() + '_>>,
    ) -> (bool, Vec<Value>) {
        use crate::closed_agent::ON_INTERACTION_CONTENTION;
        use crate::inbound::{Journal, Receipt, SharedJournal};
        use crate::onebot::{MemoryOneBot, OneBot};

        struct Restore(Option<Box<dyn FnOnce()>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ON_INTERACTION_CONTENTION.set(self.0.take());
            }
        }

        let context = &fixture.mailbox.context;
        let cfg = context.load_config().unwrap();
        let admission = crate::social_state::capture_admission(context, OWNER_KEY).unwrap();
        let journal = SharedJournal::new(Journal::open(context).unwrap());
        let interactions = Arc::new(crate::closed_agent::Hub {
            mailbox: fixture.mailbox.clone(),
        });
        let mut hub =
            crate::chat::Hub::new(context, journal.clone(), &cfg, Some(interactions)).unwrap();
        let gateway = MemoryOneBot::new();
        let ctx = context.clone();
        gateway.set_hook(move |_, _| {
            assert!(crate::closed_agent::try_lock(&ctx).unwrap().is_some());
            assert!(crate::conversation_state::try_acquire(&ctx).is_ok());
            None
        });
        hub.set_memory_gateway(OneBot::in_memory(gateway.clone()));
        let event = crate::turn_ledger::mint_id("inbound-mailbox-");
        let at = crate::parity_clock::now_ms() as i64;
        let message = json!([{"type":"text","data":{"text":text}}]);
        let raw =
            json!({"post_type":"message","message_type":"private","user_id":42,"message":message});
        assert_eq!(
            journal
                .record_received_with_admission(
                    event.clone(),
                    OWNER_KEY.into(),
                    raw.to_string(),
                    at,
                    Some(admission.clone()),
                )
                .await
                .unwrap(),
            Receipt::New,
        );
        let inbound = crate::chat::Inbound {
            mode_stamp: admission.mode.clone(),
            kind: "private",
            id: 42,
            user_id: 42,
            self_id: 9001,
            card: String::new(),
            nickname: String::new(),
            message_id: None,
            message,
        };
        let before = outbox(context);
        after_receipt();
        let restore = Restore(ON_INTERACTION_CONTENTION.take());
        let contended = std::rc::Rc::new(std::cell::Cell::new(false));
        if let Some((file, replacement)) = on_contention {
            let lock = crate::closed_agent::lock(context).unwrap();
            let ctx = context.clone();
            let seen = contended.clone();
            ON_INTERACTION_CONTENTION.set(Some(Box::new(move || {
                assert!(crate::closed_agent::try_lock(&ctx).unwrap().is_none());
                fs::write(file, replacement).unwrap();
                seen.set(true);
                drop(lock);
            })));
        }
        let mut outcome = hub
            .handle_received_admitted(
                &cfg,
                &inbound,
                &event,
                at,
                Some(admission.clone()),
                crate::media::visual::Intake::Legacy,
            )
            .await
            .unwrap();
        drop(restore);
        if let Some(recover) = recover {
            let received = journal.replay_pending(event.clone()).await.unwrap();
            assert_eq!(
                (
                    matches!(outcome, crate::chat::Outcome::Pending(_)),
                    received,
                    outbox(context) == before,
                    gateway.calls().is_empty(),
                ),
                (true, true, true, true),
                "an unavailable configuration must retain the original event without sending",
            );
            assert_eq!(
                journal
                    .admissions_for_keys(vec![event.clone()])
                    .await
                    .unwrap(),
                [(event.clone(), at, Some(admission.clone()))],
            );
            recover();
            let latest = context.load_config().unwrap();
            outcome = hub
                .handle_received_admitted(
                    &latest,
                    &inbound,
                    &event,
                    at,
                    Some(admission),
                    crate::media::visual::Intake::Legacy,
                )
                .await
                .unwrap();
        }
        assert!(matches!(outcome, crate::chat::Outcome::Done), "{outcome:?}");
        assert!(!journal.replay_pending(event.clone()).await.unwrap());
        journal.drain().await;
        assert_eq!(
            Journal::open(context)
                .unwrap()
                .stage_of(&event)
                .unwrap()
                .as_deref(),
            Some("handled")
        );
        (contended.get(), gateway.calls_for("send_private_msg"))
    }

    #[tokio::test]
    async fn owner_mailbox_stale_commands_cannot_notify_a_replaced_owner() {
        let mut sent = Vec::new();
        for file in ["config/config.json", "data/closed-agent-owner.json"] {
            for text in [
                "/approve",
                "/deny a b",
                "/approve missing",
                "/deny request-fixture",
            ] {
                let fixture = Fixture::new();
                let (_, notices) = recorded_owner_message(
                    &fixture,
                    text,
                    || {
                        fs::write(
                            fixture.root.join(file),
                            r#"{"ownerQQ":43,"consoleToken":"mailbox-fixture-console"}"#,
                        )
                        .unwrap();
                    },
                    None,
                )
                .await;
                if !notices.is_empty() {
                    assert_eq!(notices[0]["user_id"], 42);
                    sent.push((file, text));
                }
            }
        }
        assert!(sent.is_empty(), "notices to previous owner: {sent:?}");
    }

    #[tokio::test]
    async fn owner_mailbox_rejected_command_cannot_claim_an_answer_on_owner_return() {
        let fixture = Fixture::new();
        let (_owner, lease, mut wake) = fixture.publish(true).await;
        let (waited, notices) = recorded_owner_message(
            &fixture,
            &format!("/approve {REQUEST}"),
            || {
                fs::write(
                    fixture.root.join("data/closed-agent-owner.json"),
                    r#"{"ownerQQ":43}"#,
                )
                .unwrap()
            },
            Some(("closed-agent-owner.json", r#"{"ownerQQ":42}"#)),
        )
        .await;
        assert!(notices.is_empty());
        assert_eq!(
            (waited, wake.try_recv(), lease.take().unwrap().is_open()),
            (false, Err(oneshot::error::TryRecvError::Empty), true)
        );
    }

    #[tokio::test]
    async fn owner_mailbox_deferred_command_checks_revision_after_waiting() {
        let fixture = Fixture::new();
        let (_owner, lease, mut wake) = fixture.publish(true).await;
        let before = outbox(&fixture.mailbox.context);
        let (waited, notices) = recorded_owner_message(
            &fixture,
            &format!("/deny {REQUEST}"),
            || {},
            Some(("mode.json", r#"{"mode":"closed-agent","revision":"later"}"#)),
        )
        .await;
        assert!(waited && notices.is_empty());
        assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(lease.take().unwrap().is_open());
        assert!(
            outbox(&fixture.mailbox.context) == before,
            "stale mode created an outbox record"
        );
    }

    #[tokio::test]
    async fn owner_mailbox_deferred_command_checks_recipient_after_waiting() {
        let fixture = Fixture::new();
        let (_owner, lease, mut wake) = fixture.publish(true).await;
        let before = outbox(&fixture.mailbox.context);
        let (waited, notices) = recorded_owner_message(
            &fixture,
            &format!("/approve {REQUEST}"),
            || {},
            Some(("closed-agent-owner.json", r#"{"ownerQQ":43}"#)),
        )
        .await;
        assert!(waited);
        assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(lease.take().unwrap().is_open());
        assert!(
            notices.is_empty(),
            "notice sent to the previous owner after waiting"
        );
        assert!(
            outbox(&fixture.mailbox.context) == before,
            "stale owner created an outbox record"
        );
    }

    #[tokio::test]
    async fn owner_mailbox_normal_approval_question_and_command_paths_remain_available() {
        let fixture = Fixture::new();
        for (approval, text, expected) in [
            (true, format!("/approve {REQUEST}"), "/approve"),
            (true, format!("/deny {REQUEST}"), "/deny"),
            (false, "ordinary answer".into(), "ordinary answer"),
        ] {
            let (_owner, lease, mut wake) = fixture.publish(approval).await;
            let (_, notices) = recorded_owner_message(&fixture, &text, || {}, None).await;
            assert!(notices.is_empty());
            assert_eq!(wake.try_recv(), Ok(()));
            assert!(
                matches!(lease.take().unwrap().state, PendingState::Accepted(value) if value == expected)
            );
        }
        for (text, expected) in [("/approve", "没有待处理的请求"), ("/status", "白名单")]
        {
            let (_, notices) = recorded_owner_message(&fixture, text, || {}, None).await;
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0]["user_id"], 42);
            assert!(notices[0]["message"].to_string().contains(expected));
        }
    }

    #[tokio::test]
    async fn owner_mailbox_mixed_case_deferred_command_never_falls_back_to_chat() {
        let fixture = Fixture::new();
        let context = &fixture.mailbox.context;
        let mode = crate::social_state::mode_stamp(context).unwrap();
        let text = format!("/ApPrOvE {REQUEST}");
        assert_eq!(
            crate::schedule::resolve_owner_approval_command(
                context,
                &context.load_config().unwrap(),
                &mode,
                OWNER_KEY,
                "42",
                &text,
            ),
            crate::schedule::OwnerApprovalOutcome::DeferToClosedAgent,
        );
        let empty = fixture
            .mailbox
            .answer_deferred(OWNER_KEY, &text, &mode, "42")
            .await;
        let (_owner, lease, mut wake) = fixture.publish(true).await;
        fs::write(
            fixture.root.join("data/closed-agent-owner.json"),
            r#"{"ownerQQ":43}"#,
        )
        .unwrap();
        let stale = fixture
            .mailbox
            .answer_deferred(OWNER_KEY, &text, &mode, "42")
            .await;
        assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(lease.take().unwrap().is_open());
        assert_eq!(empty, Answer::NoticeIfNoLegacy("没有待处理的请求。".into()));
        assert!(!matches!(
            stale,
            Answer::Forward
                | Answer::Notice(_)
                | Answer::NoticeIfNoLegacy(_)
                | Answer::NoticeAndForward(_)
                | Answer::Accepted
        ));
    }

    #[tokio::test]
    async fn owner_mailbox_mixed_case_command_cannot_approve_or_answer_a_question() {
        for (approval, command) in [(true, "/APPROVE"), (false, "/DeNy")] {
            let fixture = Fixture::new();
            let (_owner, lease, mut wake) = fixture.publish(approval).await;
            let (_, notices) =
                recorded_owner_message(&fixture, &format!("{command} {REQUEST}"), || {}, None)
                    .await;
            assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            assert!(lease.take().unwrap().is_open());
            assert_eq!(notices.len(), 1);
            let expected = if approval {
                approval_prompt(REQUEST)
            } else {
                "没有待处理的请求。".into()
            };
            assert!(notices[0]["message"].to_string().contains(&expected));
        }
    }

    async fn verify_owner_command_recovery(while_waiting: bool) {
        for recovery in ["same", "new owner", "new revision"] {
            let fixture = Fixture::new();
            let (_owner, lease, mut wake) = fixture.publish(true).await;
            let config = fixture.root.join("config/config.json");
            let saved = fs::read(&config).unwrap();
            let before = outbox(&fixture.mailbox.context);
            let (waited, notices) = receive_owner_message(
                &fixture,
                &format!("/approve {REQUEST}"),
                || {
                    if !while_waiting {
                        fs::write(&config, "{").unwrap();
                    }
                },
                while_waiting.then(|| (config.clone(), "{")),
                Some(Box::new(|| {
                    assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                    assert!(fixture
                        .mailbox
                        .pending
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .is_open());
                    fs::write(&config, &saved).unwrap();
                    if recovery == "new owner" {
                        fs::write(
                            fixture.root.join("data/closed-agent-owner.json"),
                            r#"{"ownerQQ":43}"#,
                        )
                        .unwrap();
                    } else if recovery == "new revision" {
                        fs::write(
                            fixture.root.join("data/mode.json"),
                            r#"{"mode":"closed-agent","revision":"later"}"#,
                        )
                        .unwrap();
                    }
                })),
            )
            .await;
            assert_eq!(waited, while_waiting);
            assert!(notices.is_empty());
            assert!(outbox(&fixture.mailbox.context) == before);
            if recovery == "same" {
                assert_eq!(wake.try_recv(), Ok(()));
                assert!(
                    matches!(lease.take().unwrap().state, PendingState::Accepted(reply) if reply == "/approve")
                );
            } else {
                assert_eq!(wake.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                assert!(lease.take().unwrap().is_open());
            }
        }
    }

    #[tokio::test]
    async fn owner_mailbox_keeps_original_receipt_when_config_is_unreadable_before_deferral() {
        verify_owner_command_recovery(false).await;
    }

    #[tokio::test]
    async fn owner_mailbox_keeps_original_receipt_when_config_is_unreadable_after_waiting() {
        verify_owner_command_recovery(true).await;
    }

    #[test]
    fn questions_bound_options_and_reject_ambiguous_labels() {
        let question = "x".repeat(280);
        let label = "🎨".repeat(24);
        assert!(Question::parse(&json!({"question":question,"options":[label,"b","c","d"]})).is_ok());
        assert!(Question::parse(&json!({"question":question,"options":[label,"b","c","d","e"]})).is_err(), "accepted a fifth option");
        assert!(Question::parse(&json!({"question":format!("{question}x")})).is_err());
        assert!(Question::parse(&json!({"question":"pick","options":[format!("{label}x")]})).is_err());
        assert!(Question::parse(&json!({"question":"pick","options":[" Blue ","blue"]})).is_err());
    }
}
