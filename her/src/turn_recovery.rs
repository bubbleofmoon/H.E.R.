//! Restart reconciliation of unfinished turns (ticket 10).
//!
//! At startup the ledger (`turn_ledger`) lists turns that never reached an end record, and the
//! inbound journal (`inbound`) lists events found `interrupted`. Each interrupted harness turn is
//! reconciled against conversation storage and the send outbox (`send_outbox`); any historic
//! non-harness turn with a submitted attempt fails closed locally without remote DSH probing.
//!
//! Console, private owner commands and expiry share one paused-turn resolution path; this task applies it.

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::inbound::{Journal, Replayable};
use crate::runtime::RuntimeContext;
use crate::send_outbox::Batch;
use crate::turn_ledger::{self, Recorder, State, Turn};

const PASS_INTERVAL: Duration = Duration::from_secs(2);
const UNREACHABLE_RETRY_MS: i64 = 10_000;

/// Anchor expiry to the first durable pause, never to a recovery pass or process start.
fn auto_abandon_at(cfg: &Value, turn: &Turn) -> Option<i64> {
    let minutes = cfg
        .pointer("/socialV2/pausedTurnAutoAbandonMinutes")
        .and_then(Value::as_u64)
        .unwrap_or(10);
    if minutes == 0 {
        return None;
    }
    let delay = minutes.saturating_mul(60_000).min(i64::MAX as u64) as i64;
    turn.paused_at.map(|at| at.saturating_add(delay))
}

/// All three resolution sources share the console's validation and revocation path.
/// Lock order (`CODING_STANDARDS.md`): reads turn state, releases SQLite, runs any
/// `social_state::ensure_or_rotate` (`social-v2.lock`), then resolves atomically inside SQLite
/// `BEGIN IMMEDIATE` (never holding `BEGIN IMMEDIATE` across `social-v2.lock`).
pub fn resolve(
    context: &RuntimeContext,
    id: &str,
    action: &str,
    confirmed: bool,
    by: &str,
) -> Result<Value, (u16, String)> {
    if id.is_empty() || !matches!(action, "abandon" | "retry") {
        return Err((
            400,
            "需要 turnId，且 action 为 abandon 或 retry".to_string(),
        ));
    }
    let turn = turn_ledger::read_turn(context, id)
        .map_err(|e| (503, e))?
        .ok_or((404, "回合不存在".to_string()))?;
    if turn.state != State::Paused {
        return Err((
            409,
            format!(
                "回合当前状态为 {}，只有暂停的回合可以处理",
                turn.state.label()
            ),
        ));
    }
    let cfg = if by == "auto" {
        let cfg = context.load_config().map_err(|e| (503, e.to_string()))?;
        if action != "abandon" || !auto_abandon_at(&cfg, &turn).is_some_and(|at| now() >= at) {
            return Err((409, "尚未到自动放弃时间".to_string()));
        }
        Some(cfg)
    } else {
        None
    };
    if action == "retry" {
        if let Some((claim, _)) = turn.finalization_claim() {
            return Err((
                409,
                format!("该回合已有终态声明（{claim}），不能重试；请使用 abandon 关闭"),
            ));
        }
    }
    if action == "retry" && turn.pause_reason == "send-unresolved" && !confirmed {
        return Err((409, "该回合有发送结果未知的消息，重试可能重复发送；确认可以接受后请带 confirm:true 再次提交".to_string()));
    }
    if action == "abandon" && turn.pause_reason == "send-unresolved" {
        crate::social_state::ensure_or_rotate(context, &turn.key, true)
            .map_err(|e| (500, format!("会话令牌未能撤销，未放弃回合：{e}")))?;
    }
    let auto_check = cfg.map(|cfg| {
        move |fresh: &Turn| auto_abandon_at(&cfg, fresh).is_some_and(|at| now() >= at)
    });
    Recorder::attach(context, id, &turn.key).try_resolve_paused(
        action,
        by,
        confirmed,
        auto_check,
    )?;
    Ok(serde_json::json!({"ok":true,"turnId":id,"action":action,"confirmed":confirmed}))
}

/// Recovery notices have their own bounded worker: a burst of paused turns must not consume
/// the JS alert budget or be lost to its hourly cap. Unknown delivery is never retried.
fn private_notice(
    context: &RuntimeContext,
    cfg: &Value,
    text: String,
    claim: impl FnOnce() -> Result<(), (u16, String)>,
) -> Result<(), (u16, String)> {
    type Job = (
        RuntimeContext,
        Value,
        i64,
        String,
        std::sync::mpsc::Receiver<()>,
    );
    static SENDER: OnceLock<std::sync::mpsc::SyncSender<Job>> = OnceLock::new();
    let Some(owner) = crate::admin_alert::owner_id(cfg) else {
        return Ok(());
    };
    let body = crate::admin_alert::prepare_body(&text, |t| crate::activity::redact(context, t));
    let sender = SENDER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(32);
        std::thread::Builder::new()
            .name("turn-notice".into())
            .spawn(move || {
                while let Ok((context, cfg, owner, body, committed)) = rx.recv() {
                    if committed.recv().is_err() {
                        continue;
                    }
                    let result = crate::console::media_onebot(&context, &cfg)
                        .and_then(|ob| ob.send_one(&crate::onebot::Target::Private(owner), &body));
                    if let Err(error) = result {
                        crate::safe_println!(
                            "[recovery] 私聊通知失败：{}",
                            crate::activity::redact(&context, &error)
                        );
                    }
                }
            })
            .expect("turn notice worker starts");
        tx
    });
    // Reserve bounded queue space before the durable claim. A full queue keeps the notice
    // pending for the next pass; a failed claim drops the permit without sending anything.
    let (commit, committed) = std::sync::mpsc::channel();
    sender
        .try_send((context.clone(), cfg.clone(), owner, body, committed))
        .map_err(|_| (503, "私聊通知队列正忙".to_string()))?;
    claim()?;
    let _ = commit.send(());
    Ok(())
}

/// Claim a notice durably before sending. A restart never repeats a potentially delivered notice.
fn notify_turn(
    context: &RuntimeContext,
    cfg: &Value,
    id: &str,
    resolved: bool,
) -> Result<(), (u16, String)> {
    if crate::admin_alert::owner_id(cfg).is_none() {
        return Ok(());
    }
    let Some(turn) = turn_ledger::read_turn(context, id).map_err(|e| (503, e))? else {
        return Ok(());
    };
    let body = if resolved {
        if !turn.state.is_final() || turn.paused_at.is_none() || turn.resolution_notified {
            return Ok(());
        }
        let by = if turn.state == State::Resolved {
            turn.resolution_by.as_str()
        } else {
            "recovery"
        };
        let action = turn.resolution.as_deref().unwrap_or(turn.state.label());
        if action == "retry" && turn.finalization_claim().is_some() {
            format!(
                "[{}] 回合 {} 已有终态声明，当前版本不会重放历史重试请求（{}）",
                turn.key,
                turn.code(),
                by
            )
        } else {
            format!(
                "[{}] 回合 {} 已处理：{}（{}）",
                turn.key,
                turn.code(),
                action,
                by
            )
        }
    } else {
        if turn.paused_at.is_none() || turn.pause_notified {
            return Ok(());
        }
        let expiry = auto_abandon_at(cfg, &turn)
            .map(|at| {
                let zone = crate::local_time::configured_zone(cfg);
                let time = crate::local_time::at(at, &zone);
                let deadline = if jiff::Timestamp::from_millisecond(at).is_ok() {
                    crate::local_time::display(&time)
                } else {
                    format!("时间戳 {at}ms")
                };
                format!("{}（{}）自动放弃", deadline, crate::local_time::label(&time))
            })
            .unwrap_or_else(|| "自动放弃已禁用".to_string());
        let actions = if turn.finalization_claim().is_some() {
            format!("私聊命令：放弃 {}（该回合已有终态声明，不可重试）", turn.code())
        } else {
            format!("私聊命令：放弃 {} / 重试 {}", turn.code(), turn.code())
        };
        format!(
            "[{}] 回合暂停：{}；回合码 {}；{}。{}",
            turn.key,
            turn.last_pause_reason,
            turn.code(),
            expiry,
            actions
        )
    };
    match private_notice(context, cfg, body, || {
        let claimed = Recorder::attach(context, id, &turn.key)
            .claim_notified(resolved)
            .map_err(|e| (500, e))?;
        if claimed {
            Ok(())
        } else {
            Err((409, "notice already claimed".into()))
        }
    }) {
        Ok(()) => Ok(()),
        Err((409, _)) => Ok(()),
        Err(err) => Err(err),
    }
}

/// A recovery command is exactly `<verb> <code>` or `<retry verb> <code> <confirm word>`, where the
/// verbs are `放弃`/`abandon`/`重试`/`retry`, the code is the eight hex digits shown in the pause
/// alert and the confirm word is `确认`/`confirm`. Any other message, including one that merely
/// starts like a command ("retry later", "重试 20261109 的任务"), is ordinary input.
fn command_action(words: &[&str]) -> Option<&'static str> {
    let [verb, code, tail @ ..] = words else { return None };
    if code.len() != 8 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let action = match *verb {
        word if word == "放弃" || word.eq_ignore_ascii_case("abandon") => "abandon",
        word if word == "重试" || word.eq_ignore_ascii_case("retry") => "retry",
        _ => return None,
    };
    match tail {
        [] => Some(action),
        [word] if action == "retry" && (*word == "确认" || word.eq_ignore_ascii_case("confirm")) => Some(action),
        _ => None,
    }
}

/// Whether `text` is exactly an owner recovery command (`放弃 <code>`, `重试 <code> [确认]`, ASCII forms).
pub(crate) fn is_recovery_command(text: &str) -> bool {
    command_action(&text.split_whitespace().collect::<Vec<_>>()).is_some()
}

/// Consume owner recovery commands before any mode-specific ingress or model dispatch.
pub async fn owner_command(
    context: &RuntimeContext,
    journal: &crate::inbound::SharedJournal,
    ev: &crate::Event,
    raw: &str,
    replayed: bool,
) -> Result<bool, String> {
    if ev.post_type != "message" || ev.message_type != "private" {
        return Ok(false);
    }
    let (plain, _, _) = crate::plain_text(&ev.message, ev.self_id.unwrap_or(0));
    let body = if plain.is_empty() {
        ev.raw_message.as_str()
    } else {
        plain.as_str()
    };
    let words: Vec<&str> = body.split_whitespace().collect();
    let Some(action) = command_action(&words) else {
        return Ok(false);
    };
    let cfg = context.load_config().map_err(str::to_string)?;
    let Some(owner) = crate::admin_alert::owner_id(&cfg) else {
        return Ok(false);
    };
    if ev.user_id != Some(owner)
        || ev
            .sender
            .as_ref()
            .and_then(|s| s.user_id)
            .is_some_and(|id| id != owner)
    {
        return Ok(false);
    }
    let key = format!("private:{owner}");
    let event = ev.journal_key(&key, raw);
    if !replayed
        && journal
            .record_with_media_policy(event.clone(), key, raw.to_string(), now(), ev.admission.clone(), ev.suppress_legacy_media)
            .await?
            == crate::inbound::Receipt::Duplicate
    {
        return Ok(true);
    }
    // Mark consumed before executing: neither a crash nor reconnect may send it to a model.
    journal.mark_handled(vec![event], now()).await?;
    let result = (|| -> Result<Option<String>, (u16, String)> {
        let confirmed = words.len() == 3;
        let turns = turn_ledger::read_turns(context).map_err(|e| (503, e))?;
        let mut matches = turns
            .iter()
            .filter(|turn| turn.code().eq_ignore_ascii_case(words[1]));
        let turn = matches.next();
        let turn = match turn {
            Some(turn) if matches.next().is_none() && turn.state == State::Paused => turn,
            _ => return Ok(Some("回合码不存在或已失效。".to_string())),
        };
        if action == "retry" && turn.finalization_claim().is_some() {
            return Ok(Some(format!(
                "该回合已有终态声明，不能重试。放弃请发：放弃 {}",
                turn.code()
            )));
        }
        if action == "retry" && turn.pause_reason == "send-unresolved" && !confirmed {
            return Ok(Some(format!(
                "发送结果未知，重试可能重复发送。确认请发：重试 {} 确认",
                turn.code()
            )));
        }
        resolve(context, &turn.id, action, confirmed, "chat")?;
        // The recovery task sends the one resolution notice after the durable decision.
        Ok(None)
    })();
    let reply = match result {
        Ok(reply) => reply,
        Err((status, error)) => {
            crate::safe_println!(
                "[recovery] 私聊命令处理失败：{}",
                crate::activity::redact(context, &error)
            );
            Some(if matches!(status, 404 | 409) {
                "回合码不存在或已失效。".to_string()
            } else {
                "处理失败，请稍后重试。".to_string()
            })
        }
    };
    if let Some(reply) = reply {
        if let Err((_, error)) = private_notice(context, &cfg, reply, || Ok(())) {
            crate::safe_println!("[recovery] 私聊回复失败：{error}");
        }
    }
    Ok(true)
}

fn resume_queue() -> &'static Mutex<VecDeque<Replayable>> {
    static QUEUE: OnceLock<Mutex<VecDeque<Replayable>>> = OnceLock::new();
    QUEUE.get_or_init(Default::default)
}

fn active_turns() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

/// Events that reconciliation handed back for a fresh turn; the main loop replays them through
/// its normal path (decision, batching, wake), so every current validity check applies again.
pub fn take_resumable() -> Vec<Replayable> {
    let mut queue = resume_queue().lock().unwrap_or_else(|p| p.into_inner());
    queue.drain(..).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendState {
    /// The turn has no send batch.
    None,
    /// Every batch item is settled.
    Settled,
    /// Items that may or may not have been delivered, or a half-finished batch.
    Unresolved(String),
    /// The send ledger could not be read, so what was sent is unknown.
    Unreadable(String),
}

pub fn send_state(batches: &[Batch]) -> SendState {
    if batches.is_empty() {
        return SendState::None;
    }
    let mut problems = Vec::new();
    for batch in batches {
        let unknown = batch.indices_where(|s| s.needs_verification());
        let open = batch.indices_where(|s| s.resendable());
        if !unknown.is_empty() || (batch.confirmed_count() > 0 && !open.is_empty()) {
            problems.push(format!(
                "批次 {} 未结清（待核实 {:?}，未发出 {:?}）；用 resumeBatchId 处理",
                batch.id, unknown, open
            ));
        }
    }
    if problems.is_empty() {
        SendState::Settled
    } else {
        SendState::Unresolved(problems.join("；"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The eligibility read was incomplete. Leave both durable records open.
    Defer,
    /// Never executed and still valid: hand its events back.
    Resume(String),
    /// Never executed and no longer valid, or ended by a decision: close it.
    Abandon(String),
    Complete(String),
    Fail(String),
    Cancel(String),
    Pause { reason: String, detail: String, rotate: bool },
}

fn pause(reason: &str, detail: impl Into<String>, rotate: bool) -> Verdict {
    Verdict::Pause { reason: reason.to_string(), detail: detail.into(), rotate }
}

/// The decision table for non-harness turns. `validity` is `Ok` while the turn may still run.
pub fn decide(turn: &Turn, sends: &SendState, validity: Result<(), String>) -> Verdict {
    preserve_finalization_claim(turn, decide_evidence(turn, sends, validity))
}

/// Reconciliation still proves external work/sends before claiming a terminal. Once proven,
/// a handler lost to a crash cannot lose its first claim or replay its already claimed input.
fn preserve_finalization_claim(turn: &Turn, verdict: Verdict) -> Verdict {
    if !matches!(verdict, Verdict::Resume(_) | Verdict::Abandon(_) | Verdict::Complete(_) | Verdict::Fail(_) | Verdict::Cancel(_)) {
        return verdict;
    }
    match turn.finalization_claim() {
        Some(("cancel-requested", "observationSleep")) => Verdict::Complete("observationSleep".into()),
        Some(("cancel-requested", reason)) => Verdict::Cancel(reason.into()),
        Some(("completion-observed", _)) => match verdict {
            Verdict::Complete(_) | Verdict::Fail(_) => verdict,
            _ => Verdict::Complete("turn completion observed before handler loss".into()),
        },
        _ => verdict,
    }
}

fn decide_evidence(turn: &Turn, sends: &SendState, validity: Result<(), String>) -> Verdict {
    if turn.attempts.iter().any(|a| a.rpc_id.starts_with("cli:")) {
        return pause(
            "cli-send-unverifiable",
            "文本后端的代发可能已发出，无法核实，不重跑",
            true,
        );
    }
    let not_executed = |validity: Result<(), String>| match (sends, validity) {
        (SendState::None, Ok(())) => Verdict::Resume("未执行且仍有效".to_string()),
        (SendState::None, Err(why)) => Verdict::Abandon(format!("未执行但已失效：{why}")),
        (SendState::Unreadable(detail), _) => pause("send-unresolved", detail.clone(), true),
        (_, _) => pause("inconsistent-state", "回合未提交执行，却已有发送批次；状态矛盾，交管理员", true),
    };
    if turn.attempts.is_empty() {
        return not_executed(validity);
    }
    match sends {
        SendState::Unresolved(detail) | SendState::Unreadable(detail) => {
            return pause("send-unresolved", detail.clone(), true);
        }
        SendState::None | SendState::Settled => {}
    }
    if turn.finalization_claim().is_some() {
        return Verdict::Complete("recorded outcome preserved".into());
    }
    pause(
        "dsh-retired",
        "DSH 后端已退役，无法核实该历史回合状态；请确认后手动恢复或放弃",
        true,
    )
}

/// Require an admitted conversation, its current token epoch and any recorded session ID.
fn validity(context: &RuntimeContext, cfg: &Value, turn: &Turn) -> Result<(), crate::social_state::SocialError> {
    use crate::social_state::SocialError;
    let (current, fresh) = crate::social_state::current_policy_now(context)?;
    let wake = turn.reserved2 || turn.wake_claim.is_some();
    // The pass may predate a settings change. Neither a withdrawn grant nor
    // a switch between ordinary chat and Mimic can hand this input back.
    if wake != (current.mode == crate::config::Mode::Mimic)
        || !crate::social_state::participation_admitted(cfg, current.mode, &turn.key)
        || !crate::social_state::participation_admitted(&fresh, current.mode, &turn.key)
    {
        return Err(SocialError::Forbidden("会话已不在允许范围内".into()));
    }
    let replaced = || SocialError::Conflict("会话令牌已变化（重置、取消或被替代）".into());
    let token = crate::social_state::token(context, &turn.key)?.ok_or_else(replaced)?;
    let epoch = crate::social_state::generation(&token);
    if !turn.epochs.contains(&epoch) {
        return Err(replaced());
    }
    if !turn.session_id.is_empty() {
        let sessions = crate::harness::store::Store::live_sessions(
            context, std::collections::BTreeMap::from([(turn.key.clone(), epoch)]),
        ).map_err(SocialError::Unavailable)?;
        if sessions.get(&turn.key) != Some(&turn.session_id) {
            return Err(SocialError::Conflict("会话已变化（重置或替换）".into()));
        }
    }
    Ok(())
}

/// The ledger recorded something at or before `at_ms`, so a turn started then would be in it.
#[cfg(test)]
pub fn ledger_covers(records: &[Value], at_ms: i64) -> bool {
    records.iter().filter_map(|r| r.get("t").and_then(Value::as_i64)).min().is_some_and(|first| first <= at_ms)
}

fn now() -> i64 {
    turn_ledger::now_ms()
}

fn settle(journal: &Journal, keys: &[String], to: &str) -> bool {
    if keys.is_empty() {
        return true;
    }
    match journal.settle_events(keys, to, now()) {
        Ok(()) => true,
        Err(error) => {
            println!("[recovery] ❌ 事件改为 {to} 失败：{error}");
            false
        }
    }
}

fn hand_back(journal: &Journal, keys: &[String]) {
    if !settle(journal, keys, "received") {
        return;
    }
    match journal.events_by_keys(keys) {
        Ok(events) => {
            let mut queue = resume_queue().lock().unwrap_or_else(|p| p.into_inner());
            for event in events {
                if !queue.iter().any(|queued| queued.event_key == event.event_key) {
                    queue.push_back(event);
                }
            }
        }
        Err(error) => println!("[recovery] ❌ 读取待重放事件失败：{error}"),
    }
}

fn close_interrupted_harness(
    context: &RuntimeContext,
    turn: &Turn,
    status: &crate::harness::Status,
    reason: Option<&str>,
) -> Result<bool, String> {
    if turn.backend == "harness" {
        return crate::harness::resolve_interrupted_with(context, &turn.id, status, reason);
    }
    Ok(false)
}

pub(crate) fn wake_claim_for_rearm<'a>(
    turns: &'a [Turn],
    key: &str,
    epoch: &str,
    expected_confirmed_at: Option<&Value>,
    up_to_turn_id: Option<&str>,
) -> Option<&'a Value> {
    let slice = up_to_turn_id
        .and_then(|id| turns.iter().position(|t| t.id == id))
        .map_or(turns, |idx| &turns[..=idx]);
    let mut target_confirmed = expected_confirmed_at;
    for t in slice.iter().rev().filter(|t| t.key == key) {
        if !t.epochs.iter().any(|candidate| candidate == epoch) {
            break;
        }
        let Some(claim) = t.wake_claim.as_ref() else {
            continue;
        };
        let c = &claim["previous"]["wakeConfig"]["confirmedAt"];
        if target_confirmed.is_none() {
            target_confirmed = Some(c);
        }
        if target_confirmed != Some(c) {
            break;
        }
        if claim["previous"]["wakeConfig"]["sleepUntil"].is_string() {
            return Some(claim);
        }
    }
    None
}

fn is_expired_timeout_before_admission(turn: &Turn) -> bool {
    turn.reason == "timeout"
        && turn.notes.iter().any(|note| note["verdict"] == "expired-before-admission")
}

fn retire_expired_timeout_if_needed(context: &RuntimeContext, turn: &Turn) -> Result<(), String> {
    if is_expired_timeout_before_admission(turn)
        || is_cancelled_expired_timeout_before_admission(turn)
    {
        if let Some(claim) = &turn.wake_claim {
            if claim["previous"]["wakeConfig"]["sleepUntil"].is_string() {
                return crate::social_state::retire_reserved2_deadline_for_recovery(
                    context,
                    &turn.key,
                    claim["at"].as_i64().unwrap_or(0),
                    &claim["previous"],
                )
                .map_err(String::from);
            }
        }
    }
    Ok(())
}

fn rearm_reserved2_if_needed(
    context: &RuntimeContext,
    cfg: &Value,
    turns: &[Turn],
    turn: &Turn,
    live_cutoff: Option<i64>,
) -> Result<(), String> {
    if turn.backend == "harness"
        && (turn.reserved2 || turn.wake_claim.is_some())
        && !is_expired_timeout_before_admission(turn)
    {
        let Some(token) = crate::social_state::token(context, &turn.key)? else {
            return Ok(());
        };
        let epoch = crate::social_state::generation(&token);
        let is_observation_sleep = turn.outcome_reason == "observationSleep"
            || matches!(
                turn.finalization_claim(),
                Some(("cancel-requested", "observationSleep"))
            );
        let (expected_repair_marker, allow_future_restore) = if !turn.epochs.contains(&epoch) {
            let has_consumed_legacy_sleep = turn
                .wake_claim
                .as_ref()
                .and_then(|claim| claim["previous"]["wakeConfig"]["sleepUntil"].as_str())
                .and_then(crate::wake::parse_iso_ms)
                .is_some_and(|at| at <= now());
            let legacy_unsubmitted = turn.attempts.is_empty()
                && matches!(turn.state, State::Begun | State::Abandoned)
                && turn
                    .wake_claim
                    .as_ref()
                    .is_some_and(|claim| claim.get("version").is_none())
                && has_consumed_legacy_sleep;
            if legacy_unsubmitted {
                (None, false)
            } else {
                (
                    Some(crate::social_state::wake_repair_marker(&turn.id, &epoch)),
                    !is_observation_sleep,
                )
            }
        } else {
            (None, !is_observation_sleep)
        };
        if turn_ledger::epoch_ended_since(context, &turn.id, &turn.key)? {
            return Ok(());
        }
        let claim = wake_claim_for_rearm(
            turns,
            &turn.key,
            &epoch,
            turn.wake_claim.as_ref().map(|c| &c["previous"]["wakeConfig"]["confirmedAt"]),
            Some(&turn.id),
        )
        .or(turn.wake_claim.as_ref());
        crate::social_state::rearm_interrupted_reserved2_wake_checked(
            context,
            cfg,
            &turn.key,
            claim,
            Some(turn.begun_at),
            Some(live_cutoff.unwrap_or_else(now)),
            Some(&token),
            expected_repair_marker.as_deref(),
            allow_future_restore,
        )?;
    }
    Ok(())
}

/// Apply one verdict. The ledger record comes first and is the commit point: if it cannot be
/// written nothing is settled or queued for replay (fail closed), and the next pass retries.
#[cfg(test)]
fn apply(context: &RuntimeContext, cfg: &Value, journal: &Journal, turn: &Turn, verdict: &Verdict) {
    apply_at(context, cfg, journal, turn, verdict, None);
}

fn apply_at(
    context: &RuntimeContext,
    cfg: &Value,
    journal: &Journal,
    turn: &Turn,
    verdict: &Verdict,
    live_cutoff: Option<i64>,
) {
    let turns = match turn_ledger::read_turns(context) {
        Ok(turns) => turns,
        Err(error) => {
            crate::safe_println!("[recovery] 无法核对最新回合状态，稍后重试：{error}");
            return;
        }
    };
    let Some(turn) = turns.iter().find(|t| t.id == turn.id && !t.state.is_final()) else {
        return;
    };
    let verdict = preserve_finalization_claim(turn, verdict.clone());
    let recorder = Recorder::attach(context, &turn.id, &turn.key);
    let log = |text: &str| println!("[recovery] 回合 {} ({}) {text}", turn.id, turn.key);
    let commit = |result: Result<(), String>| -> bool {
        match result {
            Ok(()) => true,
            Err(error) => {
                println!("[recovery] ❌ 回合 {} 的核对结果写不进账本，不处理事件，稍后重试：{error}", turn.id);
                false
            }
        }
    };
    let finalize_handled = |store_status: crate::harness::Status,
                            store_reason: Option<&str>,
                            outcome: &str,
                            ledger_reason: &str,
                            message: String| {
        if !commit(
            close_interrupted_harness(context, turn, &store_status, store_reason).map(|_| ()),
        ) {
            return;
        }
        if !commit(rearm_reserved2_if_needed(context, cfg, &turns, turn, live_cutoff)) {
            return;
        }
        if commit(recorder.end_reconciled(outcome, ledger_reason)) {
            settle(journal, &turn.inbound, "handled");
            log(&message);
        }
    };
    // A crash can leave cancellation intent without its handler's terminal write.
    // Only a proven terminal verdict can take over; unknown work/sends stay held.
    if matches!(verdict, Verdict::Resume(_) | Verdict::Abandon(_) | Verdict::Complete(_) | Verdict::Fail(_) | Verdict::Cancel(_)) {
        if let Some(("cancel-requested", reason)) = turn.finalization_claim() {
            if !commit(
                crate::social_state::rotate_if_epoch_for_repair(
                    context,
                    &turn.key,
                    &turn.epochs,
                    &turn.id,
                )
                .map_err(String::from),
            ) {
                return;
            }
            // A clean observation sleep is completed work owned by the cancellation claim.
            let (outcome, store_status) = if reason == "observationSleep" {
                ("completed", crate::harness::Status::ObservationSleep)
            } else {
                ("cancelled", crate::harness::Status::Cancelled)
            };
            finalize_handled(store_status, Some(reason), outcome, reason, format!("已核实取消：{reason}"));
            return;
        }
    }
    match &verdict {
        Verdict::Defer => {}
        Verdict::Resume(why) => {
            if !commit(
                close_interrupted_harness(
                    context,
                    turn,
                    &crate::harness::Status::Failed(why.clone()),
                    Some("interrupted"),
                )
                .map(|_| ()),
            ) {
                return;
            }
            // A timer-only turn has no inbound event to hand back. Restore its durable deadline
            // before closing recovery, so another crash at either boundary remains recoverable.
            if let Some(claim) = turn
                .wake_claim
                .as_ref()
                .filter(|_| !is_expired_timeout_before_admission(turn))
            {
                if !commit(
                    crate::social_state::rollback_reserved2_wake(
                        context,
                        &turn.key,
                        claim["at"].as_i64().unwrap_or(0),
                        &claim["previous"],
                    )
                    .map_err(String::from),
                ) {
                    return;
                }
            }
            if !commit(rearm_reserved2_if_needed(context, cfg, &turns, turn, live_cutoff)) {
                return;
            }
            let _ = recorder.verified("not-executed", why);
            if commit(recorder.end_reconciled("resumed", why)) {
                // Fault seam for the crash test: the ledger says "resumed" but the events were not handed back yet.
                #[cfg(feature = "parity-clock")]
                if std::env::var("HER_FAULT_EXIT_AFTER_RESUMED").is_ok_and(|v| v == "1") {
                    std::process::exit(86);
                }
                hand_back(journal, &turn.inbound);
                log(&format!("未执行，事件交回重处理：{why}"));
            }
        }
        Verdict::Abandon(why) => {
            // Re-arm any consumed wake deadline BEFORE committing `abandoned` so a transient rearm
            // failure keeps the turn open (even without a SQLite row) for recovery to retry, and
            // commit `abandoned` before closing SQLite so a mid-close crash never flips to Cancelled.
            if !commit(rearm_reserved2_if_needed(context, cfg, &turns, turn, live_cutoff)) {
                return;
            }
            if commit(recorder.end_reconciled("abandoned", why)) {
                if !commit(
                    close_interrupted_harness(
                        context,
                        turn,
                        &crate::harness::Status::Cancelled,
                        Some("abandoned"),
                    )
                    .map(|_| ()),
                ) {
                    return;
                }
                settle(journal, &turn.inbound, "handled");
                log(&format!("已放弃：{why}"));
            }
        }
        Verdict::Complete(why) => {
            let store_status = if why == "observationSleep" {
                crate::harness::Status::ObservationSleep
            } else {
                crate::harness::Status::Completed(String::new())
            };
            finalize_handled(store_status, Some(why), "completed", why, format!("已核实完成，不重做：{why}"));
        }
        Verdict::Fail(why) => {
            finalize_handled(
                crate::harness::Status::Failed(why.clone()),
                Some("interrupted"),
                "failed",
                why,
                format!("已核实失败，不重做：{why}"),
            );
        }
        Verdict::Cancel(why) => {
            if !commit(retire_expired_timeout_if_needed(context, turn)) {
                return;
            }
            if turn.notes.iter().any(|note| note["verdict"] == "expired-before-admission")
                && !commit(
                    if is_expired_timeout_before_admission(turn) {
                        crate::social_state::rotate_if_epoch(context, &turn.key, &turn.epochs)
                    } else {
                        crate::social_state::rotate_if_epoch_for_repair(
                            context,
                            &turn.key,
                            &turn.epochs,
                            &turn.id,
                        )
                    }
                    .map_err(String::from),
                )
            {
                return;
            }
            finalize_handled(
                crate::harness::Status::Cancelled,
                Some(why),
                "cancelled",
                why,
                format!("已核实取消：{why}"),
            );
        }
        Verdict::Pause { reason, detail, rotate } => {
            if *rotate {
                if let Err(error) =
                    crate::social_state::rotate_if_epoch(context, &turn.key, &turn.epochs)
                {
                    println!("[recovery] ⚠️ 暂停时换令牌失败 {}：{error}", turn.key);
                }
            }
            if commit(recorder.unknown(reason, detail)) {
                log(&format!("状态不明，已暂停交管理员（{reason}）：{detail}"));
            }
        }
    }
}

struct Pass<'a> {
    context: &'a RuntimeContext,
    cfg: &'a Value,
}

impl Pass<'_> {
    fn sends_of(&self, turn: &Turn, turns: &[Turn], outbox: &Result<Vec<Value>, String>) -> SendState {
        let outbox = match outbox {
            Ok(records) => records,
            Err(error) => return SendState::Unreadable(format!("发送账本无法读取，已发送内容未知：{error}")),
        };
        let next_begin = turns.iter().filter(|t| t.key == turn.key && t.begun_at > turn.begun_at).map(|t| t.begun_at).min();
        send_state(&turn_ledger::batches_of_turn(turn, next_begin, outbox))
    }

    /// Check participation only after the effect evidence and any prior
    /// finalization claim have established that this input could be retried.
    fn verify_replay(&self, turn: &Turn, verdict: Verdict) -> Verdict {
        use crate::social_state::SocialError;
        if !matches!(verdict, Verdict::Resume(_)) {
            return verdict;
        }
        match validity(self.context, self.cfg, turn) {
            Ok(()) => verdict,
            Err(SocialError::Storage(_) | SocialError::Unavailable(_)) => Verdict::Defer,
            Err(why) if turn.backend == "harness" => {
                Verdict::Abandon(format!("Harness mimic wake interrupted and no longer valid: {why}"))
            }
            Err(why) => Verdict::Abandon(format!("未执行但已失效：{why}")),
        }
    }

    /// Reconcile an interrupted harness turn without DSH probing, failing closed on uncertain
    /// outbox sends or unsettled conversation-store tool calls.
    fn reconcile_harness(&self, turn: &Turn, sends: &SendState) -> Verdict {
        if let SendState::Unresolved(detail) | SendState::Unreadable(detail) = sends {
            return pause("send-unresolved", detail.clone(), true);
        }
        let stored = crate::harness::store::Store::open(self.context).and_then(|store| {
            let Some(status) = store.status(&turn.id)? else {
                return Ok(None);
            };
            let unsettled = store.has_unsettled_tools(&turn.id)?;
            let has_tools = store.has_tool_runs(&turn.id)?;
            Ok(Some((status, unsettled, has_tools)))
        });
        let is_reserved2 = turn.reserved2 || turn.wake_claim.is_some();
        if is_reserved2 {
            if let Err(error) = crate::social_state::mode_checked(self.context) {
                return pause("send-unresolved", error.to_string(), true);
            }
        }
        let (status, unsettled, has_tools) = match stored {
            Ok(Some(row)) => row,
            Ok(None) if is_reserved2 && matches!(sends, SendState::None) && turn.attempts.iter().all(|a| !a.accepted) => {
                let decided = if turn.notes.iter().any(|note| note["verdict"] == "expired-before-admission") {
                    Verdict::Cancel("turnTimeout".into())
                } else {
                    Verdict::Resume("Harness mimic wake interrupted before admission; resuming".into())
                };
                return self.verify_replay(turn, preserve_finalization_claim(turn, decided));
            }
            Ok(None) => return pause("send-unresolved", "harness interrupted turn is missing from conversation storage", true),
            Err(detail) => return pause("send-unresolved", detail, true),
        };
        if unsettled {
            return pause("send-unresolved", "Harness tool effect could not be confirmed; administrator confirmation required before retry", true);
        }
        if let crate::harness::Status::Paused { reason, detail } = status {
            return pause(&reason, detail, true);
        }
        if !is_reserved2 {
            return pause("harness-interrupted", "Harness turn interrupted; administrator resolution required", true);
        }
        let decided = match status {
            crate::harness::Status::Completed(_) => {
                Verdict::Complete("Harness mimic wake completed before restart".into())
            }
            crate::harness::Status::ObservationSleep => {
                Verdict::Complete("observationSleep".into())
            }
            crate::harness::Status::Cancelled => {
                Verdict::Cancel("Harness mimic wake cancelled before restart".into())
            }
            crate::harness::Status::Running | crate::harness::Status::Failed(_) => {
                if !has_tools && matches!(sends, SendState::None) {
                    Verdict::Resume("Harness mimic wake interrupted before tool calls or sends; resuming".into())
                } else {
                    Verdict::Fail("Harness mimic wake interrupted after tool or send effects; keeping confirmed sends without replay".into())
                }
            }
            crate::harness::Status::Paused { .. } => unreachable!(),
        };
        self.verify_replay(turn, preserve_finalization_claim(turn, decided))
    }

    #[cfg(test)]
    async fn reconcile(&self, journal: &Journal, turn: &Turn, turns: &[Turn], outbox: &Result<Vec<Value>, String>) {
        self.reconcile_at(journal, turn, turns, outbox, None).await;
    }

    fn revoke_cancel_requested(&self, turn: &Turn) -> bool {
        if !turn.notes.iter().any(|note| note["verdict"] == "cancel-requested") {
            return true;
        }
        if let Err(error) = crate::social_state::rotate_if_epoch_for_repair(
            self.context,
            &turn.key,
            &turn.epochs,
            &turn.id,
        ) {
            println!("[recovery] ❌ 取消回合 {} 换令牌失败，稍后重试：{error}", turn.id);
            return false;
        }
        true
    }

    fn reconcile_non_harness(&self, turn: &Turn, sends: &SendState) -> Verdict {
        self.verify_replay(turn, decide(turn, sends, Ok(())))
    }

    async fn reconcile_at(
        &self,
        journal: &Journal,
        turn: &Turn,
        turns: &[Turn],
        outbox: &Result<Vec<Value>, String>,
        live_cutoff: Option<i64>,
    ) {
        if !self.revoke_cancel_requested(turn) {
            return;
        }
        let sends = self.sends_of(turn, turns, outbox);
        let verdict = if turn.backend == "harness" {
            self.reconcile_harness(turn, &sends)
        } else {
            self.reconcile_non_harness(turn, &sends)
        };
        apply_at(self.context, self.cfg, journal, turn, &verdict, live_cutoff);
    }

    /// Act on administrator decisions: `retry` hands the paused turn's events back, `abandon`
    /// closes them. Events held meanwhile are released by `release_held`.
    fn resolutions(&self, journal: &Journal, turns: &[Turn]) {
        for turn in turns.iter().filter(|t| t.state == State::Resolved && !t.resolution_applied) {
            let action = turn.resolution.clone().unwrap_or_default();
            if turn.backend == "harness" {
                if let Err(error) = crate::harness::resolve_interrupted(self.context, &turn.id) {
                    println!("[recovery] ❌ Harness resolution could not be stored; retrying later: {error}");
                    continue;
                }
            }
            // A revocation or reset after the turn began ended its epoch: the retry would run the
            // old input under the authority granted afterwards.
            let Ok(voided) = turn_ledger::epoch_ended_since(self.context, &turn.id, &turn.key) else {
                println!("[recovery] ❌ 无法核对回合重置状态，稍后重试");
                continue;
            };
            if let Err(error) = Recorder::attach(self.context, &turn.id, &turn.key).applied() {
                println!("[recovery] ❌ 管理员决定写不进账本，稍后重试：{error}");
                continue;
            }
            let has_claim = turn.finalization_claim().is_some();
            if action == "retry" && !voided && !has_claim {
                hand_back(journal, &turn.inbound);
            } else {
                settle(journal, &turn.inbound, "handled");
            }
            if action == "retry" && has_claim {
                println!("[recovery] 回合 {} 的重试已跳过：回合已有终态声明", turn.id);
            } else if action == "retry" && voided {
                println!("[recovery] 回合 {} 的重试已作废：会话在此之后已撤权或重置", turn.id);
            } else {
                println!("[recovery] 管理员对回合 {} 选择 {action}", turn.id);
            }
        }
    }

    /// Wakes that were refused while a conversation had a paused or recovering turn go back to the
    /// normal replay path once nothing blocks the conversation any more.
    fn release_held(&self, journal: &Journal, turns: &[Turn]) {
        let Ok(keys) = turn_ledger::held_keys(self.context) else { return };
        for key in keys {
            let Ok(held) = turn_ledger::held_events_of(self.context, &key) else { continue };
            if held.is_empty() || turn_ledger::blocking_turn(turns, &key).is_some() {
                continue;
            }
            if turns.iter().any(|t| t.key == key && t.state == State::Resolved && !t.resolution_applied) {
                continue;
            }
            // The main loop marks a refused wake's events handled one iteration later; wait for it.
            let settled = held.iter().all(|k| {
                journal.stage_of(k).is_ok_and(|stage| !matches!(stage.as_deref(), Some("received" | "processing")))
            });
            if !settled {
                continue;
            }
            let requeued = {
                let Ok(_access) = crate::social_state::access_admission(self.context, &key) else {
                    continue;
                };
                turn_ledger::requeue_held_if_unchanged(self.context, &key, &held)
            };
            match requeued {
                Ok(true) => {
                    hand_back(journal, &held);
                    println!("[recovery] {key} 不再被阻塞，{} 条暂缓的唤醒交回重处理", held.len());
                }
                Ok(false) => {}
                Err(error) => {
                    println!("[recovery] ❌ 暂缓唤醒的交回记录写不进账本，稍后重试：{error}");
                }
            }
        }
    }

    /// Interrupted events that no turn ever started for were never executed, but only when the
    /// ledger was already running when the event went into processing. An event interrupted by a
    /// build that had no ledger proves nothing and stays reported for the administrator.
    fn orphans(&self, journal: &Journal, turns: &[Turn]) {
        let Ok(interrupted) = journal.admitted_interrupted_events() else { return };
        for event in interrupted {
            let event_key = &event.item.event_key;
            let conversation = &event.item.conversation;
            if turn_ledger::has_ended_hold(self.context, conversation, event_key)
                .unwrap_or(false)
            {
                // A crash can interrupt the journal mark after the durable expiry of a held wake.
                settle(journal, std::slice::from_ref(event_key), "handled");
                continue;
            }
            if turns.iter().any(|t| t.inbound.contains(event_key)) {
                // Handled by the owning turn's verdict (finished turns settle in `finished`).
                continue;
            }
            let at = journal.updated_ms_of(event_key).ok().flatten().unwrap_or(0);
            if !turn_ledger::ledger_covers_at(self.context, at).unwrap_or(false) {
                continue;
            }
            match crate::social_state::validate_admission_now(
                self.context,
                conversation,
                event.admission.as_ref(),
                event.received_ms,
            ) {
                crate::social_state::AdmissionVerdict::Mismatch(_) => {
                    settle(journal, std::slice::from_ref(event_key), "handled");
                    continue;
                }
                crate::social_state::AdmissionVerdict::Defer(_) => {
                    continue;
                }
                crate::social_state::AdmissionVerdict::Valid
                | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
            }
            // An unverifiable selection is not a denial. Keep the interrupted
            // receipt for a later pass and use one selection for the owner overlay.
            let Ok(stamp) = crate::social_state::mode_stamp(self.context) else { continue };
            let Ok(cfg) = self.context.load_config_in_mode(Some(stamp.mode)) else { continue };
            if crate::live_bridge::replay_admitted(stamp.mode, &cfg, conversation) {
                println!("[recovery] 事件 {event_key} 没有对应回合，未执行，交回重处理");
                hand_back(journal, std::slice::from_ref(event_key));
            } else {
                settle(journal, std::slice::from_ref(event_key), "handled");
            }
        }
    }

    /// A turn ended `resumed` ("never executed, events handed back") but the process died before the hand-back: its events
    /// are still `interrupted` and nothing will ever hand them back. They are never executed twice and are not replayed
    /// here either (a replay needs the administrator's decision); the administrator is told once per event which
    /// conversation is affected (no message text) and the run record keeps the fact.
    fn report_stuck_resumed(&self, journal: &Journal, turns: &[Turn]) {
        for turn in turns.iter().filter(|t| t.state == State::Resumed) {
            for key in &turn.inbound {
                if journal.stage_of(key).ok().flatten().as_deref() != Some("interrupted")
                    || turns.iter().any(|t| t.id != turn.id && t.begun_at >= turn.begun_at && t.inbound.contains(key))
                {
                    continue;
                }
                if !first_reported(self.context, key) {
                    continue;
                }
                let detail = format!(
                    "{}: turn {} was proven not executed (ended resumed) but the process stopped before its inbound event was handed back; the event stays interrupted and is not re-run",
                    turn.key, turn.id
                );
                println!("[recovery] ⚠️ {detail}");
                crate::recovery_log::record(self.context, crate::run_record::Trigger::Recovery, crate::run_record::Component::Queue, "resumed-not-handed-back", crate::run_record::Outcome::Unknown, &detail);
                crate::admin_alert::notify_notice(
                    self.context,
                    self.cfg,
                    &format!("[{}] 上次运行在回合被判定「未执行」后、交回消息前停止；该消息停在 interrupted，不会被重复执行也不会自动重放，需要时请在管理端处理", turn.key),
                    "resumed-interrupted",
                );
            }
        }
    }

    /// Interrupted events of turns that already ended (crash between turn end and the stage mark).
    #[cfg(test)]
    fn finished(&self, journal: &Journal, turns: &[Turn]) {
        let mut closed = HashSet::new();
        self.finished_with_cache(journal, turns, &mut closed);
    }

    fn finished_with_cache(&self, journal: &Journal, turns: &[Turn], abandoned_closed: &mut HashSet<String>) {
        for turn in turns.iter().filter(|t| t.state.is_final() && t.state != State::Resumed) {
            if turn.state == State::Resolved && !turn.resolution_applied {
                continue;
            }
            if turn.backend == "harness" && turn.state == State::Abandoned && !abandoned_closed.contains(&turn.id) {
                match close_interrupted_harness(
                    self.context,
                    turn,
                    &crate::harness::Status::Cancelled,
                    Some("abandoned"),
                ) {
                    Ok(_) => {
                        abandoned_closed.insert(turn.id.clone());
                    }
                    Err(error) => {
                        crate::safe_println!("[recovery] 关闭已放弃回合 {} 失败：{error}", turn.id);
                        continue;
                    }
                }
            }
            settle(journal, &turn.inbound, "handled");
        }
    }
}

/// `true` the first time `event_key` is seen by this data directory (in this process or an earlier one); the sighting is
/// remembered in `conversations.db` (`recovery_reported`). A store that cannot be written still remembers in memory,
/// so a failing disk never repeats the message.
fn first_reported(context: &RuntimeContext, event_key: &str) -> bool {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    first_reported_in(SEEN.get_or_init(|| Mutex::new(HashSet::new())), context, event_key)
}

/// `first_reported` over an explicit in-memory set (a process's own memory; tests use one per simulated process).
fn first_reported_in(seen: &Mutex<HashSet<String>>, context: &RuntimeContext, event_key: &str) -> bool {
    turn_ledger::first_reported_in(seen, context, event_key)
}

/// What a re-attached turn has sent. An unreadable turn ledger or send ledger leaves the sends
/// unknown (the turn pauses as `send-unresolved`); an empty read must never stand in for a failure.
fn startup_turns(turns: &[Turn], cutoff: i64) -> HashSet<String> {
    turns
        .iter()
        .filter(|t| t.begun_at <= cutoff)
        .filter(|t| t.state.is_open() || (t.state == State::Paused && t.pause_reason == "dsh-unreachable"))
        .map(|t| t.id.clone())
        .collect()
}

fn initial_recovery(context: &RuntimeContext) -> (i64, Option<HashSet<String>>) {
    let migration = turn_ledger::ensure_migrated_if_legacy(context);
    // An unreadable ledger must not read as "nothing was open": the loop takes the startup set from the
    // first successful read instead, still limited to turns begun before this process started.
    let started_at = now();
    let startup = match migration.and_then(|()| turn_ledger::read_turns(context)) {
        Ok(turns) => Some(startup_turns(&turns, started_at)),
        Err(error) => {
            println!("[recovery] ❌ 回合账本迁移或读取失败，恢复暂停并重试：{error}");
            None
        }
    };
    (started_at, startup)
}

/// Start the recovery task once per process. Only a selected runtime has the ledger.
pub fn spawn(context: RuntimeContext) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    TURN_RECOVERY_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
    let (started_at, startup) = initial_recovery(&context);
    if let Some(startup) = startup.as_ref().filter(|s| !s.is_empty()) {
        println!("[recovery] 启动时有 {} 个未完成回合，先向存储与发送账本核对", startup.len());
    }
    // Own thread and runtime: the journal connection is not `Sync`, so this loop cannot live on the
    // main multi-thread runtime.
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build() else {
            println!("[recovery] ❌ 无法创建恢复任务的运行时");
            return;
        };
        runtime.block_on(recovery_loop(context, startup, started_at));
    });
}

fn is_cancelled_expired_timeout_before_admission(turn: &Turn) -> bool {
    turn.reason == "timeout"
        && turn.state == State::Cancelled
        && turn.outcome_reason == "turnTimeout"
        && (is_expired_timeout_before_admission(turn)
            || (!turn.attempts.iter().any(|a| a.accepted)
                && turn.tools.is_empty()
                && !turn.notes.iter().any(|note| {
                    matches!(
                        note["verdict"].as_str(),
                        Some("cancel-requested" | "cancellation-ready" | "completion-observed")
                    )
                })))
}

/// Retire an unconsumed `expired-before-admission` `"timeout"` deadline on demand when the live
/// hub reaches timeout dispatch ahead of the background recovery thread.
pub(crate) fn retire_pending_startup_timeout(
    context: &RuntimeContext,
    key: &str,
) -> Result<(), String> {
    let turns = turn_ledger::read_turns(context)?;
    let Some(turn) = turns.iter().rfind(|t| t.key == key) else {
        return Ok(());
    };
    if (turn.reserved2 || turn.wake_claim.is_some())
        && turn.backend == "harness"
        && (is_cancelled_expired_timeout_before_admission(turn)
            || (turn.state.is_open() && is_expired_timeout_before_admission(turn)))
    {
        retire_expired_timeout_if_needed(context, turn)?;
    }
    Ok(())
}

/// Re-arm interrupted terminal `reserved2` harness wakes once per conversation per startup when
/// the previous process committed a terminal outcome before the hub could schedule or re-arm the
/// next wake deadline.
pub(crate) fn rearm_startup_terminal_sleeps(
    context: &RuntimeContext,
    cfg: &Value,
    turns: &[Turn],
    cutoff: i64,
    startup: &HashSet<String>,
    done: &mut HashSet<String>,
) -> bool {
    let mut latest_by_key: std::collections::HashMap<&str, &Turn> = Default::default();
    let mut keys_with_live_turn: std::collections::HashSet<&str> = Default::default();
    let mut keys_with_unsettled_startup: std::collections::HashSet<&str> = Default::default();
    for turn in turns {
        if startup.contains(&turn.id)
            && (turn.state.is_open()
                || (turn.state == State::Paused && turn.pause_reason == "dsh-unreachable"))
        {
            keys_with_unsettled_startup.insert(turn.key.as_str());
        }
        if turn.begun_at <= cutoff {
            latest_by_key.insert(turn.key.as_str(), turn);
        } else {
            keys_with_live_turn.insert(turn.key.as_str());
        }
    }
    let mut outbox: Option<Result<Vec<Value>, String>> = None;
    let mut ok = true;
    for (key, turn) in latest_by_key {
        if done.contains(key) || keys_with_unsettled_startup.contains(key) {
            continue;
        }
        let expired_timeout_before_admission = is_cancelled_expired_timeout_before_admission(turn);
        if !keys_with_live_turn.contains(key)
            && expired_timeout_before_admission
            && (turn.reserved2 || turn.wake_claim.is_some())
            && turn.backend == "harness"
        {
            match retire_expired_timeout_if_needed(context, turn) {
                Ok(()) => {
                    done.insert(key.to_string());
                }
                Err(error) => {
                    crate::safe_println!(
                        "[recovery] startup expired timeout retirement failed for {}: {error}",
                        turn.key
                    );
                    ok = false;
                }
            }
            continue;
        }
        let eligible = !keys_with_live_turn.contains(key)
            && !expired_timeout_before_admission
            && (turn.reserved2 || turn.wake_claim.is_some())
            && turn.backend == "harness"
            && matches!(
                turn.state,
                State::Completed | State::Failed | State::Cancelled | State::Abandoned | State::Resumed
            );
        if !eligible {
            done.insert(key.to_string());
            continue;
        }
        let records = match outbox.get_or_insert_with(|| crate::send_outbox::read_records_waiting(context)) {
            Ok(records) => records,
            Err(error) => {
                crate::safe_println!(
                    "[recovery] startup terminal sleep rearm deferred for {} (outbox unreadable): {error}",
                    turn.key
                );
                ok = false;
                continue;
            }
        };
        let next_begin = turns
            .iter()
            .filter(|t| t.key == turn.key && t.begun_at > turn.begun_at)
            .map(|t| t.begun_at)
            .min();
        match send_state(&turn_ledger::batches_of_turn(turn, next_begin, records)) {
            SendState::None | SendState::Settled => {}
            SendState::Unresolved(detail) | SendState::Unreadable(detail) => {
                crate::safe_println!(
                    "[recovery] startup terminal sleep rearm deferred for {}: {detail}",
                    turn.key
                );
                ok = false;
                continue;
            }
        }
        match rearm_reserved2_if_needed(context, cfg, turns, turn, Some(cutoff)) {
            Ok(()) => {
                done.insert(key.to_string());
            }
            Err(error) => {
                crate::safe_println!("[recovery] startup terminal sleep rearm failed for {}: {error}", turn.key);
                ok = false;
            }
        }
    }
    ok
}

#[derive(Default)]
struct RecoveryState {
    history: HistoryMaintenanceState,
    startup: Option<HashSet<String>>,
    last_try: std::collections::HashMap<String, i64>,
    terminal_rearm_done: HashSet<String>,
    abandoned_closed: HashSet<String>,
}

const HISTORY_UNCONDITIONAL_INTERVAL: Duration = Duration::from_secs(30);

type OutboxStamp = Option<(u64, Option<std::time::SystemTime>)>;

#[derive(Default)]
pub(crate) struct HistoryMaintenanceState {
    initialized: bool,
    outbox_stamp: OutboxStamp,
    last_unconditional: Option<std::time::Instant>,
}

static TURN_RECOVERY_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Synchronously reconcile pending durable history clears and confirmed outbox
/// projections before reading runtime inventory or serving requests.
pub(crate) fn recover_history_pass(context: &RuntimeContext) -> Result<(), String> {
    if crate::restore::recovery_pending(context) {
        return Ok(());
    }
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Ok(());
    }
    crate::social_state::recover_global_reset_under_restore(context)?;
    crate::social_state::recover_history_clear(context)?;
    crate::social_state::recover_reminders_under_restore(context);
    let _hint = crate::recorded_send::history_pending();
    let outbox = crate::recorded_send::off_worker(|| crate::send_outbox::read_records_waiting(context))?;
    if let Err(error) = crate::recorded_send::recover_history(context, &outbox) {
        crate::recorded_send::mark_history_pending();
        return Err(error);
    }
    Ok(())
}

fn reconcile_outbox_with_state(
    context: &RuntimeContext,
    state: &mut HistoryMaintenanceState,
    pre_stamp: OutboxStamp,
    outbox: &Result<Vec<Value>, String>,
) {
    let hint = crate::recorded_send::history_pending();
    let unconditional_due = !state.initialized
        || state
            .last_unconditional
            .is_none_or(|t| t.elapsed() >= HISTORY_UNCONDITIONAL_INTERVAL);
    let changed = pre_stamp != state.outbox_stamp;
    if !(hint || changed || unconditional_due) {
        return;
    }
    match outbox {
        Ok(records) => match crate::recorded_send::recover_history(context, records) {
            Ok(()) => {
                // Advance cached checkpoint strictly after successful processing of this exact snapshot.
                state.initialized = true;
                state.outbox_stamp = pre_stamp;
                if unconditional_due {
                    state.last_unconditional = Some(std::time::Instant::now());
                }
            }
            Err(error) => {
                crate::recorded_send::mark_history_pending();
                crate::safe_println!("[recovery] 已确认回复的历史记录待重试：{error}");
            }
        },
        Err(_) => {
            crate::recorded_send::mark_history_pending();
        }
    }
}

pub(crate) fn run_history_maintenance_step(
    context: &RuntimeContext,
    state: &mut HistoryMaintenanceState,
) {
    if crate::restore::recovery_pending(context) {
        return;
    }
    let Ok(_restore_gate) = crate::restore::writer_gate_shared(context) else {
        return;
    };
    if crate::restore::recovery_pending(context) {
        return;
    }
    if let Err(error) = crate::social_state::recover_global_reset_under_restore(context) {
        crate::safe_println!("[recovery] 全局重置的状态待核对：{error}");
        return;
    }
    if let Err(error) = crate::social_state::recover_history_clear(context) {
        crate::safe_println!("[recovery] 清除历史记录的状态待核对：{error}");
        return;
    }
    crate::social_state::recover_reminders_under_restore(context);
    let pre_stamp = crate::send_outbox::file_stamp(context);
    let hint = crate::recorded_send::history_pending();
    let unconditional_due = !state.initialized
        || state
            .last_unconditional
            .is_none_or(|t| t.elapsed() >= HISTORY_UNCONDITIONAL_INTERVAL);
    let changed = pre_stamp != state.outbox_stamp;
    if !(hint || changed || unconditional_due) {
        return;
    }
    let outbox =
        crate::recorded_send::off_worker(|| crate::send_outbox::read_records_waiting(context));
    if hint {
        crate::recorded_send::mark_history_pending();
    }
    reconcile_outbox_with_state(context, state, pre_stamp, &outbox);
}

/// Start periodic durable history maintenance (clears + confirmed outbox projection)
/// independently of WebSocket connectivity or Rust rollout (`pipeline.is_some()`).
pub(crate) fn spawn_history_maintenance(context: RuntimeContext) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut state = HistoryMaintenanceState::default();
        loop {
            tokio::time::sleep(PASS_INTERVAL).await;
            if TURN_RECOVERY_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
                continue;
            }
            let ctx = context.clone();
            if let Ok(next_state) = tokio::task::spawn_blocking(move || {
                run_history_maintenance_step(&ctx, &mut state);
                state
            })
            .await
            {
                state = next_state;
            } else {
                state = HistoryMaintenanceState::default();
            }
        }
    });
}

async fn reconcile_startup_turns(
    pass: &Pass<'_>,
    journal: &Journal,
    turns: &[Turn],
    outbox: &Result<Vec<Value>, String>,
    started_at: i64,
    state: &mut RecoveryState,
) -> bool {
    let startup = state.startup.as_ref().expect("startup initialized before reconciliation");
    let mut reconciled = false;
    for turn in turns {
        let working = startup.contains(&turn.id)
            && (turn.state.is_open() || (turn.state == State::Paused && turn.pause_reason == "dsh-unreachable"));
        if !working {
            continue;
        }
        if active_turns().lock().unwrap_or_else(|p| p.into_inner()).contains(&turn.id) {
            continue;
        }
        if turn.state == State::Paused {
            let tried = state.last_try.get(&turn.id).copied().unwrap_or(0);
            if now() - tried < UNREACHABLE_RETRY_MS {
                continue;
            }
        }
        state.last_try.insert(turn.id.clone(), now());
        pass.reconcile_at(journal, turn, turns, outbox, Some(started_at)).await;
        reconciled = true;
    }
    reconciled
}

async fn run_recovery_pass(context: &RuntimeContext, started_at: i64, state: &mut RecoveryState) {
    if crate::restore::recovery_pending(context) {
        return;
    }
    // A failed migration leaves startup unset. Retry before any recovery
    // writer, including notice claims. No interaction guard crosses await.
    if state.startup.is_none() {
        if let Err(error) = turn_ledger::ensure_migrated_if_legacy(context) {
            crate::safe_println!("[recovery] 回合账本迁移待重试：{error}");
            return;
        }
    }
    if let Err(error) = crate::social_state::recover_global_reset(context) {
        crate::safe_println!("[recovery] 全局重置的状态待核对：{error}");
        return;
    }
    if let Err(error) = crate::social_state::recover_history_clear(context) {
        crate::safe_println!("[recovery] 清除历史记录的状态待核对：{error}");
        return;
    }
    // Active recovery replaces the disconnected maintenance loop. Keep the
    // shared lease local to this synchronous step, before any async work.
    if let Ok(_lease) = crate::restore::writer_gate_shared_within(context, std::time::Instant::now()) {
        if !crate::restore::recovery_pending(context) {
            crate::social_state::recover_reminders_under_restore(context);
        }
    }
    if let (Ok(cfg), Ok(journal), Ok(turns)) =
        (context.load_config(), Journal::open(context), turn_ledger::read_turns(context))
    {
        if state.startup.is_none() {
            let set = startup_turns(&turns, started_at);
            if !set.is_empty() {
                println!("[recovery] 启动时有 {} 个未完成回合，先向存储与发送账本核对", set.len());
            }
            state.startup = Some(set);
        }
        let mut expiry_applied = false;
        for turn in turns.iter().filter(|t| t.paused_at.is_some() && (t.state == State::Paused || t.notification_intent)) {
            let pause_ready = if turn.pause_notified {
                true
            } else {
                match notify_turn(context, &cfg, &turn.id, false) {
                    Ok(()) => true,
                    Err((_, error)) => {
                        crate::safe_println!("[recovery] 暂停通知记录失败：{error}");
                        false
                    }
                }
            };
            if turn.state == State::Paused && auto_abandon_at(&cfg, turn).is_some_and(|at| now() >= at) {
                match resolve(context, &turn.id, "abandon", false, "auto") {
                    Ok(_) => expiry_applied = true,
                    Err((status, error)) if status != 409 => {
                        crate::safe_println!("[recovery] 自动放弃失败：{error}");
                    }
                    Err(_) => {}
                }
            }
            if pause_ready && turn.state.is_final() && !turn.resolution_notified {
                if let Err((_, error)) = notify_turn(context, &cfg, &turn.id, true) {
                    crate::safe_println!("[recovery] 处理通知记录失败：{error}");
                }
            }
        }
        // Expiry may just have resolved a turn. Re-read before any reconciliation/replay.
        let turns = if expiry_applied {
            let Ok(turns) = turn_ledger::read_turns(context) else { return };
            turns
        } else {
            turns
        };
        let pre_stamp = crate::send_outbox::file_stamp(context);
        let outbox = crate::recorded_send::off_worker(|| crate::send_outbox::read_records_waiting(context));
        reconcile_outbox_with_state(context, &mut state.history, pre_stamp, &outbox);
        let pass = Pass { context, cfg: &cfg };
        rearm_startup_terminal_sleeps(
            context,
            &cfg,
            &turns,
            started_at,
            state.startup.as_ref().expect("startup initialized"),
            &mut state.terminal_rearm_done,
        );
        let reconciled =
            reconcile_startup_turns(&pass, &journal, &turns, &outbox, started_at, state).await;
        let turns = if reconciled {
            let Ok(turns) = turn_ledger::read_turns(context) else { return };
            rearm_startup_terminal_sleeps(
                context,
                &cfg,
                &turns,
                started_at,
                state.startup.as_ref().expect("startup initialized"),
                &mut state.terminal_rearm_done,
            );
            turns
        } else {
            turns
        };
        let startup = state.startup.as_ref().expect("startup initialized");
        pass.resolutions(&journal, &turns);
        pass.release_held(&journal, &turns);
        pass.finished_with_cache(&journal, &turns, &mut state.abandoned_closed);
        pass.report_stuck_resumed(&journal, &turns);
        // Orphans run only after every startup turn has settled.
        let unsettled = turns.iter().any(|t| startup.contains(&t.id) && t.state.is_open());
        if !unsettled {
            pass.orphans(&journal, &turns);
        }
    }
}

async fn recovery_loop(context: RuntimeContext, startup: Option<HashSet<String>>, started_at: i64) {
    let mut state = RecoveryState { startup, ..Default::default() };
    loop {
        run_recovery_pass(&context, started_at, &mut state).await;
        tokio::time::sleep(PASS_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_ledger::fold;
    use serde_json::json;

    fn turn(records: Vec<Value>) -> Turn {
        fold(&records).0.remove(0)
    }

    fn begun() -> Value {
        json!({"k":"begun","turn":"t1","t":10,"key":"group:1","epoch":"e1","inbound":["group:1|message:7"],"reason":"atMention"})
    }

    #[tokio::test]
    async fn mode_settlement_repairs_only_verified_resumption_on_each_recovery_path() {
        use crate::schedule::{Creator, ItemStatus, NewItem, Repeat, ScheduleStore};
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("mode-resume-")),
            &json!({"consoleToken":"fixture-token","allow":{"groups":[42]}}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let social = context.data_dir().join("social-v2.json");
        std::fs::write(&social, br#"{"paused":false,"conversations":{}}"#).unwrap();
        let store = ScheduleStore::new(&context);
        let create = || store.create(NewItem {
            creator: Creator::Owner, conversation: "group:42".into(), text: "fixture".into(),
            at: now() + 120_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
        }, now()).unwrap();
        let active = create();
        let manual = create();
        store.set_item_paused(&manual.id, true).unwrap();
        let mut history = HistoryMaintenanceState::default();
        let mut recovery = RecoveryState::default();
        for path in ["startup", "disconnected", "live"] {
            crate::social_state::set_mode(&context, "chatonly", None, None).unwrap();
            assert!(store.item(&active.id).unwrap().unwrap().paused_by_mode);
            let hold = context.open_locked_file(crate::runtime::RuntimeArea::Data, "locks/schedule.lock").unwrap();
            let _ = crate::social_state::set_mode(&context, "mimic", None, None);
            drop(hold);
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert_eq!(crate::social_state::mode_checked(&reopened).unwrap(), crate::config::Mode::Mimic);
            let committed = std::fs::read(&social).unwrap();
            for pause in [json!("invalid"), json!(true)] {
                std::fs::write(&social, json!({"paused":pause,"conversations":{}}).to_string()).unwrap();
                run_history_maintenance_step(&reopened, &mut history);
                assert!(store.item(&active.id).unwrap().unwrap().paused_by_mode);
            }
            std::fs::write(&social, committed).unwrap();
            for _ in 0..2 {
                match path {
                    "startup" => recover_history_pass(&reopened).unwrap(),
                    "disconnected" => run_history_maintenance_step(&reopened, &mut history),
                    _ => run_recovery_pass(&reopened, now(), &mut recovery).await,
                }
                assert_eq!(store.item(&manual.id).unwrap().unwrap().status, ItemStatus::Paused);
                assert_eq!(store.item(&active.id).unwrap().unwrap().status, ItemStatus::Active, "{path}");
            }
        }
    }

    #[tokio::test]
    async fn verbatim_confirmation_recovery_only_publishes_the_local_projection() {
        use crate::harness::store::{verbatim::read::Reader, Store};
        use crate::recorded_send::{History, Proof, Recorded};
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-verbatim-confirm-")),
            &json!({"consoleToken":"fixture-token"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let key = "group:41";
        let mem = crate::onebot::MemoryOneBot::new();
        let ob = crate::onebot::OneBot::in_memory(mem.clone());
        let history = History {
            ob: &ob,
            kind: "group",
            id_s: "41",
        };
        let cfg = json!({});
        let projection = || {
            Reader::open(&context, key, &cfg)
                .unwrap()
                .range(1, 20, 20)
                .unwrap()
                .messages
        };
        drop(Store::open(&context).unwrap());
        for record in [
            json!({"k":"intent","batch":"legacy","key":key,"messages":["legacy"],"t":1}),
            json!({"k":"confirmed","batch":"legacy","idx":0,"t":2}),
        ] {
            crate::send_outbox::append_record(&context, &record).unwrap();
        }
        {
            let batch = Recorded::begin(
                &context,
                now,
                now(),
                json!({"key":key,"purpose":"reply","messages":["recover"]}),
            )
            .unwrap();
            let db = rusqlite::Connection::open(root.0.join("data/conversations.db")).unwrap();
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            let settled = batch.settle(
                0,
                batch.attempt(0, None).unwrap(),
                Ok(json!({})),
                &history,
                Proof::Text("recover"),
                &[],
            );
            assert!(settled.record_error.is_none());
            assert!(matches!(
                settled.state,
                crate::send_outbox::ItemState::Confirmed { .. }
            ));
            assert!(projection().is_empty());
        }
        let records = crate::send_outbox::read_records(&context).unwrap();
        for _ in 0..2 {
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            run_recovery_pass(&reopened, now(), &mut RecoveryState::default()).await;
            let rows = projection();
            assert_eq!(
                rows.len(),
                1,
                "a durable confirmation must recover without resending"
            );
            assert_eq!(rows[0].text, "recover");
            assert_eq!(rows[0].seq, 1);
        }
        assert!(mem.calls().is_empty());
        assert_eq!(crate::send_outbox::read_records(&context).unwrap(), records);
    }

    #[tokio::test]
    async fn wave_b_cross_process_clear_and_outbox_recovery_without_local_hints() {
        use crate::harness::store::{verbatim::read::Reader, Store};
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-wave-b-cross-proc-")),
            &json!({"consoleToken":"fixture-token"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let key = "group:42";
        let cfg = json!({});
        drop(Store::open(&context).unwrap());
        let mut state = RecoveryState {
            startup: Some(HashSet::new()),
            ..Default::default()
        };
        // First pass establishes initialized/checked state with nothing pending.
        run_recovery_pass(&context, now(), &mut state).await;
        assert!(state.history.initialized);

        // Simulate another process crashing right after SQLite clear commit and social intent mark,
        // plus appending a confirmed outbox batch without touching local process atomics.
        let epoch = "cross-epoch".to_string();
        crate::turn_ledger::record_session_reset(&context, key, 10, Some((&epoch, &[]))).unwrap();
        let mut doc = crate::conversation_state::read_document(&context).unwrap_or_else(|_| json!({"conversations":{}}));
        doc["conversations"][key] = json!({"agentToken":"tok-old","recentMessages":[{"seq":1,"text":"old"}]});
        doc["pendingHistoryClear"] = json!({"key":key,"epoch":epoch,"historyOnly":false});
        std::fs::write(root.0.join("data/social-v2.json"), doc.to_string()).unwrap();

        let confirm_key = "group:43";
        let confirm_epoch = crate::harness::store::verbatim::begin_reply(&context, confirm_key).unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"k":"intent","batch":"cross-b","key":confirm_key,"purpose":"reply","messages":["cross-msg"],"historyEpoch":confirm_epoch,"t":10}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"k":"confirmed","batch":"cross-b","idx":0,"historyEpoch":confirm_epoch,"t":11}),
        )
        .unwrap();
        let _ = crate::recorded_send::history_pending();

        // Next recovery pass must finish both without local atomics or restart.
        run_recovery_pass(&context, now(), &mut state).await;
        let updated = crate::conversation_state::read_document(&context).unwrap();
        assert!(updated.get("pendingHistoryClear").is_none());
        assert_eq!(updated["conversations"][key]["recentMessages"], json!([]));
        let rows = Reader::open(&context, confirm_key, &cfg)
            .unwrap()
            .range(1, 10, 10)
            .unwrap()
            .messages;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "cross-msg");
    }

    #[test]
    fn wave_b_delayed_confirmation_across_soft_reset_preserves_history_without_social_repop() {
        use crate::harness::store::{verbatim::read::Reader, Store};
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-wave-b-soft-reset-")),
            &json!({"consoleToken":"fixture-token"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let key = "group:44";
        let cfg = json!({"socialV2":{"enabled":true}});
        drop(Store::open(&context).unwrap());
        let old_token = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        let old_epoch = crate::conversation_state::token_epoch(&old_token);
        let reply_epoch = crate::harness::store::verbatim::begin_reply(&context, key).unwrap();

        // Confirmed send whose verbatim projection was delayed until after a soft reset.
        crate::send_outbox::append_record(
            &context,
            &json!({"k":"intent","batch":"soft-b","key":key,"purpose":"reply","messages":["historical-only"],"historyEpoch":reply_epoch,"t":10}),
        )
        .unwrap();
        crate::send_outbox::append_record(
            &context,
            &json!({"k":"confirmed","batch":"soft-b","idx":0,"historyEpoch":reply_epoch,"t":11}),
        )
        .unwrap();

        // Soft reset rotates the session token while keeping history intact.
        crate::social_state::reset_conversation(&context, key).unwrap();

        // Recovery preserves the historical fact in conversations.db above reset_through.
        recover_history_pass(&context).unwrap();
        let rows = Reader::open(&context, key, &cfg)
            .unwrap()
            .range(1, 20, 20)
            .unwrap()
            .messages;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "historical-only");

        // Late settlement bound to the original session epoch must NOT repopulate the fresh session.
        crate::console::test_finish_send_batch(
            &context,
            &cfg,
            key,
            Some(&old_epoch),
            now(),
            0,
            &[("soft-b", 0)],
            true,
            None,
        )
        .unwrap();
        let conv = crate::conversation_state::ConversationState::for_runtime(&context)
            .read(key)
            .unwrap()
            .unwrap()
            .to_value();
        assert!(
            conv.get("recentMessages")
                .and_then(Value::as_array)
                .is_none_or(|a| a.is_empty()),
            "late settlement must not repopulate post-reset recentMessages: {conv}"
        );
    }

    #[tokio::test]
    async fn verbatim_interrupted_clear_uses_the_committed_boundary_not_a_stale_projection() {
        use crate::conversation_state::read_document;
        use crate::harness::store::verbatim::{clear_epoch, read::Reader};
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-verbatim-cutover-")),
            &json!({"consoleToken":"fixture-token", "allow":{"groups":[41]}}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let key = "group:41";
        let cfg = json!({});
        let context = RuntimeContext::from_root(&root.0).unwrap();
        crate::social_state::record_reserved2_incoming(
            &context,
            &cfg,
            key,
            "first",
            json!({"messageId":"7","text":"river","time":42}),
        )
        .unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        let old = read_document(&context).unwrap();
        for committed in [false, true] {
            let epoch = if committed {
                let (status, body) = crate::console::admin_request(
                    &context,
                    "POST",
                    "/api/session/clear-history",
                    Some(&json!({"key":key,"confirm":true})),
                );
                assert_eq!(status, 200, "{body}");
                clear_epoch(&context, key).unwrap()
            } else {
                crate::turn_ledger::mint_id("")
            };
            // A crash leaves the prior social document plus a non-text cutover marker.
            let mut interrupted = old.clone();
            interrupted["pendingHistoryClear"] = json!({"key":key,"epoch":epoch});
            std::fs::write(root.0.join("data/social-v2.json"), interrupted.to_string()).unwrap();
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            assert!(
                read_document(&reopened).is_err(),
                "the old generation cannot be used during a pending clear"
            );
            assert!(Reader::open(&reopened, key, &cfg).is_err());
            run_recovery_pass(&reopened, now(), &mut RecoveryState::default()).await;
            let state = read_document(&reopened).unwrap();
            assert!(state.get("pendingHistoryClear").is_none());
            let available = Reader::open(&reopened, key, &cfg)
                .unwrap()
                .search("river", 20)
                .unwrap();
            if committed {
                assert!(!state.to_string().contains("river"));
                assert!(!state.to_string().contains(&token));
                assert!(available.messages.is_empty() && available.availability.cleared);
            } else {
                assert_eq!(old, state);
                assert_eq!(available.messages.len(), 1);
            }
        }
        assert_eq!(crate::turn_ledger::reset_count(&context, key).unwrap(), 1);
    }

    #[test]
    fn recovery_commands_need_a_verb_and_a_turn_code() {
        let parse = |text: &str| command_action(&text.split_whitespace().collect::<Vec<_>>());
        assert_eq!(parse("放弃 0a1b2c3d"), Some("abandon"));
        assert_eq!(parse("ABANDON 0A1B2C3D"), Some("abandon"));
        assert_eq!(parse("重试 0a1b2c3d 确认"), Some("retry"));
        assert_eq!(parse("retry 0a1b2c3d confirm"), Some("retry"));
        for ordinary in [
            "retry", "放弃", "retry later please", "放弃 吧", "重试 一下", "abandon unknown84", "retry 0a1b2c3", "retry 0a1b2c3d4",
            "retry 0a1b2c3g", "再重试 0a1b2c3d", "",
            "retry 0a1b2c3d 吗", "重试 20261109 的任务", "放弃 0a1b2c3d 吧", "abandon 0a1b2c3d confirm", "retry 0a1b2c3d confirm now",
            "放弃 0a1b2c3d。", "retry 0a1b2c3d 确认 谢谢",
        ] {
            assert_eq!(parse(ordinary), None, "{ordinary:?} is ordinary input");
        }
    }

    #[test]
    fn recovery_finishes_a_pending_cancellation_before_settling_its_input() {
        for verdict in [Verdict::Complete("finished".into()), Verdict::Resume("not executed".into()),
            Verdict::Fail("failed".into()), Verdict::Abandon("invalidated".into()), Verdict::Cancel("aborted".into())] {
            let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id("her-cancel-recovery-")));
            for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
            std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token","allow":{"groups":[1]}}"#).unwrap();
            std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{"group:1":{"agentToken":"old-token"}}}"#).unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let journal = Journal::open(&context).unwrap();
            let input = "group:1|message:7".to_string();
            journal.record_received(&input, "group:1", "{}", 1).unwrap();
            journal.mark_processing(std::slice::from_ref(&input), 2).unwrap();
            journal.recover_interrupted(3).unwrap();
            let recorder = Recorder::begin(&context, "group:1", "dsh", "atMention", &crate::send_outbox::token_epoch("old-token"), std::slice::from_ref(&input), None).unwrap();
            recorder.verified("cancel-requested", "turnTimeout").unwrap();
            let pending = crate::turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
            let cfg = context.load_config().unwrap();
            apply(&context, &cfg, &journal, &pending, &verdict);
            let ended = crate::turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
            assert_eq!(ended.state, State::Cancelled, "{verdict:?}: {ended:?}");
            assert_eq!(ended.outcome_reason, "turnTimeout");
            assert!(ended.ended_at.is_some());
            assert_ne!(
                crate::social_state::token(&context, "group:1")
                    .unwrap()
                    .as_deref(),
                Some("old-token")
            );
            assert_eq!(journal.stage_of(&input).unwrap().as_deref(), Some("handled"));
            drop(journal);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn ticket159_expired_held_inbound_stays_handled_after_resolution() {
        let key = "group:42";
        let cfg = json!({"consoleToken":"synthetic-held-cap","engineDefault":"harness","allow":{"groups":[42]}});
        let root = crate::runtime::tests::runtime_fixture(std::env::temp_dir().join(turn_ledger::mint_id("her-held-cap-")),
            &cfg, &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}));
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.0.join("data/social-v2.json"), json!({"conversations":{key:{"agentToken":"held-cap-token"}}}).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let journal = Journal::open(&context).unwrap();
        let input = "group:42|message:159".to_owned();
        journal.record_received(&input, key, "{}", 1).unwrap();
        journal.mark_processing(std::slice::from_ref(&input), 2).unwrap();
        let paused = Recorder::begin(&context, key, "dsh", "atMention", "earlier", &[], None).unwrap();
        paused.unknown("send-unresolved", "fixture").unwrap();
        let clock_context = context.clone();
        let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true)
            .unwrap()
            .with_admission_clock(std::sync::Arc::new(move || {
                if !turn_ledger::held_events_of(&clock_context, key).unwrap().is_empty() { 10 } else { 9 }
            }));
        let outcome = engine
            .run(crate::turn_engine::TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![input.clone()],
                prompt_refs: vec![],
                cfg: cfg.clone(),
                control: crate::turn_engine::TurnControl::default_harness(),
                payload: crate::turn_engine::TurnPayload::Reserved2 {
                    harness_prompt: String::new(),
                    self_identity: None,
                    dispatch_token: None,
                    dispatch_deadline: Some(10),
                    dispatch_wake: None,
                    retries_remaining: None,
                },
            })
            .await;
        let err = outcome.error_message().unwrap_or_default().to_string();
        assert!(err.contains("turnTimeout"), "{err}");
        // Lose the process after the durable expiry and before the hub marks the input handled.
        assert_eq!(journal.recover_interrupted(now()).unwrap(), vec![input.clone()]);
        paused.resolved("abandon").unwrap();
        let pass = Pass { context: &context, cfg: &cfg };
        let turns = turn_ledger::read_turns(&context).unwrap();
        pass.resolutions(&journal, &turns);
        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(turns.iter().any(|t| t.id == paused.id && t.resolution_applied));
        pass.orphans(&journal, &turns);
        assert_eq!(journal.stage_of(&input).unwrap().as_deref(), Some("handled"));
        pass.release_held(&journal, &turns);
        assert_eq!(journal.stage_of(&input).unwrap().as_deref(), Some("handled"), "an expired held wake must never replay");
        assert!(turn_ledger::has_ended_hold(&context, key, &input).unwrap());
    }

    #[test]
    fn hf84_failed_notification_sync_prevents_delivery() {
        use std::io::{BufRead, Read, Write};
        let root = crate::install_root::development_root(std::env::temp_dir().join(turn_ledger::mint_id("her-notice-sync-")));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let cfg = json!({"ownerQQ":8808,"consoleToken":"synthetic-notice-token"});
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), json!({"onebot":url,"model":url}).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let recorder = Recorder::begin(&context, "group:1", "harness", "atMention", "epoch", &[], None).unwrap();
        recorder.unknown("send-unresolved", "synthetic").unwrap();

        let failed_claim = private_notice(&context, &cfg, "should-not-deliver".into(), || {
            Err((500, "injected notification sync failure".into()))
        });
        assert_eq!(failed_claim, Err((500, "injected notification sync failure".into())));

        // Corrupt conversations.db so notify_turn's durable claim fails closed before delivery.
        let db_path = root.join("data/conversations.db");
        let saved_db = std::fs::read(&db_path).unwrap();
        std::fs::write(&db_path, b"corrupt sqlite").unwrap();
        let pause = notify_turn(&context, &cfg, &recorder.id, false);
        assert!(pause.is_err(), "unreadable DB must fail notify_turn before delivery");
        std::fs::write(&db_path, saved_db).unwrap();
        recorder.resolved("abandon").unwrap();

        // This worker is FIFO. Observing the barrier proves both earlier jobs were processed;
        // no elapsed quiet period is used as evidence that a failed claim did not send.
        private_notice(&context, &cfg, "notification-sync-barrier".into(), || Ok(())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let (stream, _) = loop {
            match listener.accept() {
                Ok(accepted) => break accepted,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("notice worker did not reach the gateway: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" { break; }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let reply = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(String::from_utf8(body).unwrap().contains("notification-sync-barrier"), "a failed claim released delivery");
    }

    #[test]
    fn review_never_submitted_timer_restores_deadline_before_recovery_is_final() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id("her-timer-recovery-")));
        for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token","allow":{"groups":[1]}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let previous = json!({"wakeConfig":{"confirmedAt":1,"sleepUntil":"2000-01-01T00:00:00.000Z","lastWakeAt":0,"wakeCount":0},"lastWakeReason":""});
        std::fs::write(root.join("data/social-v2.json"), json!({"conversations":{"group:1":{"agentToken":"fixture","wakeTimes":[10],"wakeConfig":{"confirmedAt":1,"sleepUntil":null,"lastWakeAt":10,"wakeCount":1}}}}).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = Journal::open(&context).unwrap();
        let rec = Recorder::begin(&context, "group:1", "harness", "timeout", "e1", &[], None).unwrap();
        rec.wake_claim(&json!({"at":10,"previous":previous})).unwrap();
        let t = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
        let cfg = context.load_config().unwrap();
        apply(&context, &cfg, &journal, &t, &Verdict::Resume("never submitted".into()));
        assert_eq!(context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"], previous["wakeConfig"]["sleepUntil"], "timer-only recovery has no inbound event to replay");
        assert_eq!(crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap().state, State::Resumed);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn recover_reserved2_before_admission(claimed: bool, with_budget: bool) -> (Turn, Value) {
        let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id("her-harness-wake-recovery-")));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _root = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token","allow":{"groups":[1]}}"#).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let token = "fixture-token";
        let deadline = "2000-01-01T00:00:00.000Z";
        let previous = json!({"wakeConfig":{"confirmedAt":1,"sleepUntil":deadline,"lastWakeAt":0,"wakeCount":0},"lastWakeReason":""});
        let mut wake = previous["wakeConfig"].clone();
        // Dispatch records bookkeeping before begun. Only a durable claim consumes sleepUntil.
        wake["lastWakeAt"] = json!(10);
        wake["wakeCount"] = json!(1);
        if claimed { wake["sleepUntil"] = Value::Null; }
        std::fs::write(root.join("data/social-v2.json"), json!({"conversations":{"group:1":{"agentToken":token,"wakeTimes":[10],"wakeConfig":wake}}}).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let cfg = context.load_config().unwrap();
        let journal = Journal::open(&context).unwrap();
        let epoch = crate::send_outbox::token_epoch(token);
        let recorder = if claimed {
            // Keep coverage for older claimed wakes whose begun record has no mode.
            Recorder::begin(&context, "group:1", "harness", "timeout", &epoch, &[], None)
        } else {
            Recorder::begin_reserved2(&context, "group:1", "harness", "timeout", &epoch, &[])
        }.unwrap();
        if with_budget {
            recorder.set_budget(10, 20, 10, 30).unwrap();
        }
        if claimed { recorder.wake_claim(&json!({"at":10,"previous":previous})).unwrap(); }
        let turns = turn_ledger::read_turns(&context).unwrap();
        let outbox = crate::send_outbox::read_records(&context);
        Pass { context: &context, cfg: &cfg }.reconcile(&journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&context).unwrap().remove(0);
        let restored = context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].clone();
        (recovered, restored)
    }

    #[tokio::test]
    async fn ticket159_reserved2_recovery_resumes_a_harness_wake_before_admission() {
        let (recovered, restored) = recover_reserved2_before_admission(true, true).await;
        assert_eq!(recovered.state, State::Resumed,
            "a harness wake with no attempt or store row must resume, got pause reason {:?}", recovered.pause_reason);
        assert_eq!(restored, "2000-01-01T00:00:00.000Z", "the resumed timer's wake claim must be rolled back");
    }

    #[tokio::test]
    async fn ticket159_reserved2_recovery_resumes_before_the_wake_claim() {
        let begun = recover_reserved2_before_admission(false, false).await;
        let budget = recover_reserved2_before_admission(false, true).await;
        assert_eq!([begun.0.state, budget.0.state], [State::Resumed; 2],
            "both pre-claim crash boundaries must resume the reserved2 wake, got {:?} and {:?}",
            begun.0.pause_reason, budget.0.pause_reason);
        for (turn, sleep_until) in [begun, budget] {
            assert!(turn.wake_claim.is_none());
            assert_eq!(sleep_until, "2000-01-01T00:00:00.000Z", "the unconsumed timer deadline remains due");
        }
    }

    struct SubmittedHarnessFixture {
        context: RuntimeContext,
        cfg: Value,
        journal: Journal,
        store: crate::harness::store::Store,
        turn_id: String,
        epoch: String,
        input: String,
        // Drop both SQLite handles before the fixture removes the runtime on Windows.
        _root: crate::runtime::tests::FixtureRoot,
    }

    fn setup_submitted_harness_turn(
        label: &str,
        mode: &str,
        reserved2: bool,
        wake_claim: Option<Value>,
        with_inbound: bool,
    ) -> SubmittedHarnessFixture {
        let key = "group:1";
        let token = "fixture-token-297";
        let cfg = json!({
            "consoleToken": "synthetic-review-token-297",
            "allow": {"groups": [1]},
            "harness": {"model": "fake-chat"},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}},
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id(label)),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("config/harness-api-key"), "synthetic-harness-key").unwrap();
        std::fs::write(root.0.join("data/mode.json"), json!({"mode": mode}).to_string()).unwrap();
        let wake = wake_claim
            .as_ref()
            .map(|_| {
                json!({
                    "mode": "diving",
                    "infinite": false,
                    "sleepUntil": null,
                    "triggers": {"atMention": true},
                    "confirmedAt": 1,
                    "lastWakeAt": 10,
                    "wakeCount": 1
                })
            })
            .unwrap_or_else(|| {
                json!({
                    "mode": "diving",
                    "infinite": true,
                    "sleepUntil": null,
                    "triggers": {"atMention": true},
                    "confirmedAt": 1,
                    "lastWakeAt": 10,
                    "wakeCount": 1
                })
            });
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({"conversations": {key: {"agentToken": token, "wakeTimes": [10], "wakeConfig": wake}}}).to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let journal = Journal::open(&context).unwrap();
        let input = format!("{key}|message:{}", crate::turn_ledger::mint_id("msg-"));
        let inbound = if with_inbound {
            journal.record_received(&input, key, "{}", 1).unwrap();
            journal.mark_processing(std::slice::from_ref(&input), 2).unwrap();
            journal.recover_interrupted(3).unwrap();
            vec![input.clone()]
        } else {
            Vec::new()
        };
        let epoch = crate::send_outbox::token_epoch(token);
        let recorder = if reserved2 {
            Recorder::begin_reserved2(&context, key, "harness", "atMention", &epoch, &inbound)
        } else {
            Recorder::begin(&context, key, "harness", "atMention", &epoch, &inbound, None)
        }
        .unwrap();
        if let Some(claim) = wake_claim {
            recorder.wake_claim(&claim).unwrap();
        }
        let attempt_rpc = format!("harness:{}", recorder.id);
        recorder.attempt(&attempt_rpc, "").unwrap();
        recorder.accepted(&attempt_rpc).unwrap();

        let store = crate::harness::store::Store::open(&context).unwrap();
        let request = crate::harness::TurnRequest {
            id: recorder.id.clone(),
            conversation: key.into(),
            generation: epoch.clone(),
            prompt: "fixture prompt".into(),
            media: Vec::new(),
            profile: mode.into(),
            route: crate::harness::ModelRoute::from_runtime(&context, &cfg).unwrap(),
            deadline: Duration::from_secs(10),
            tools: crate::harness::Tools::capture(
                &context,
                &cfg,
                crate::config::Mode::parse(mode).expect("fixture mode"),
                key,
                &epoch,
            )
            .unwrap(),
            limits: crate::harness::Limits::from_config(&cfg),
        };
        store.admit(&request).unwrap();

        SubmittedHarnessFixture {
            _root: root,
            context,
            cfg,
            journal,
            store,
            turn_id: recorder.id,
            epoch,
            input,
        }
    }

    fn single_reset_race(clear: bool) {
        use crate::harness::{store::Store, Status};
        use crate::social_state::{self, BEFORE_RESET_SETTLEMENT};

        struct ResetHook;
        impl Drop for ResetHook {
            fn drop(&mut self) {
                BEFORE_RESET_SETTLEMENT.set(None);
            }
        }

        let fx = setup_submitted_harness_turn("single-reset-", "chatonly", false, None, false);
        let key = "group:1";
        let ctx = &fx.context;
        let prior = social_state::live_sessions(ctx).unwrap().remove(key).unwrap();
        let stale = social_state::capture_admission(ctx, key).unwrap();
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
        let other = Recorder::begin(ctx, "group:2", "harness", "chat", "other", &[], None).unwrap();

        // Admit through the real ledger after publication, before the new handler takes ownership.
        let fresh = std::rc::Rc::new(std::cell::Cell::new(None));
        let admitted = fresh.clone();
        let context = ctx.clone();
        let _guard = ResetHook;
        BEFORE_RESET_SETTLEMENT.set(Some(Box::new(move || {
            let admission = social_state::capture_admission(&context, key).unwrap();
            let token = social_state::ensure_or_rotate_admitted(&context, key, false, Some(&admission), None).unwrap();
            let epoch = social_state::generation(&token);
            let turn = Recorder::begin_with_admission(
                &context, key, "harness", "chat", &epoch, &[], None, Some(admission.reset_count as usize),
            ).unwrap();
            admitted.set(Some((turn, epoch)));
        })));
        let result = if clear {
            social_state::clear_history(ctx, key)
        } else {
            social_state::reset_conversation(ctx, key)
        }.unwrap();
        assert_eq!(result["archived"], prior);
        let (new, epoch) = fresh.take().expect("reset settlement hook");
        assert_ne!(epoch, fx.epoch);
        assert_ne!(new.id, fx.turn_id);
        assert_eq!(social_state::ensure_or_rotate_admitted(ctx, key, false, Some(&stale), None)
            .unwrap_err().http_status(), 409);

        drop(fx.journal);
        drop(fx.store);
        let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
        let read = |id: &str| turn_ledger::read_turn(&reopened, id).unwrap().unwrap();
        assert!(matches!(Store::open(&reopened).unwrap().status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
        let old = read(&fx.turn_id);
        assert_eq!(old.state, State::Cancelled);
        assert_eq!(old.outcome_reason, "session-reset");
        assert_eq!(read(&other.id).state, State::Begun);
        let later = read(&new.id);
        assert_eq!(later.state, State::Begun, "reset cancelled a newly admitted turn");
        assert!(later.finalization_claim().is_none());
        new.end("completed", "done").unwrap();
        assert_eq!(read(&new.id).state, State::Completed);
        assert_eq!(social_state::generation(&social_state::token(&reopened, key).unwrap().unwrap()), epoch);
    }

    #[test]
    fn single_reset_preserves_later_turn() {
        single_reset_race(false);
    }

    #[test]
    fn single_clear_preserves_later_turn() {
        single_reset_race(true);
    }

    #[test]
    fn service_loss_replay_abandons_a_wake_after_switching_to_normal_chat() {
        for legacy in [false, true] {
            use crate::recorded_send::service_fixture;
            let (root, context, key) = service_fixture::group(7142, crate::config::Mode::Mimic);
            let epoch = crate::social_state::generation(service_fixture::TOKEN);
            let recorder = if legacy {
                let recorder = Recorder::begin(&context, &key, "harness", "timeout", &epoch, &[], None).unwrap();
                recorder.wake_claim(&json!({"at":1, "previous":{"wakeConfig":{"confirmedAt":1}}})).unwrap();
                recorder
            } else {
                Recorder::begin_reserved2(&context, &key, "harness", "atMention", &epoch, &[]).unwrap()
            };
            let cfg = context.load_config().unwrap();
            let turn = turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
            let pass = Pass { context: &context, cfg: &cfg };
            assert!(matches!(pass.reconcile_harness(&turn, &SendState::None), Verdict::Resume(_)));
            std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"chatonly"}"#).unwrap();
            assert!(crate::social_state::token_ok(&context, &key, service_fixture::TOKEN).unwrap());
            assert!(matches!(pass.reconcile_harness(&turn, &SendState::Unresolved("pending".into())),
                Verdict::Pause { .. }), "unresolved delivery must still pause");
            assert!(matches!(pass.reconcile_harness(&turn, &SendState::None), Verdict::Abandon(_)),
                "a previous-mode wake resumed under normal chat, legacy claim={legacy}");
        }
    }

    #[test]
    fn service_loss_replay_abandons_a_historical_chat_after_switching_to_mimic() {
        use crate::recorded_send::service_fixture;
        let (root, context, key) = service_fixture::group(7143, crate::config::Mode::ChatOnly);
        let epoch = crate::social_state::generation(service_fixture::TOKEN);
        let recorder = Recorder::begin(&context, &key, "dsh", "chat", &epoch, &[], None).unwrap();
        let turn = turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
        let cfg = context.load_config().unwrap();
        let pass = Pass { context: &context, cfg: &cfg };
        assert!(matches!(pass.reconcile_non_harness(&turn, &SendState::None), Verdict::Resume(_)));
        std::fs::write(root.0.join("data/mode.json"), br#"{"mode":"mimic"}"#).unwrap();
        assert!(crate::social_state::token_ok(&context, &key, service_fixture::TOKEN).unwrap());
        assert!(crate::social_state::mimic_admitted(&cfg, &key));
        assert!(matches!(pass.reconcile_non_harness(&turn, &SendState::None), Verdict::Abandon(_)),
            "old chat work was replayed as a new wake");
    }

    #[test]
    fn service_loss_replay_rechecks_recovery_against_a_later_permission_change() {
        use crate::recorded_send::service_fixture;
        let (root, context, key) = service_fixture::group(7144, crate::config::Mode::Mimic);
        let epoch = crate::social_state::generation(service_fixture::TOKEN);
        let recorder = Recorder::begin_reserved2(&context, &key, "harness", "atMention", &epoch, &[]).unwrap();
        let cfg = context.load_config().unwrap();
        let turn = turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
        assert!(validity(&context, &cfg, &turn).is_ok());
        crate::settings::apply(&context, "deny.groups", &json!([7144]), "administrator", "console").unwrap();
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        assert!(crate::social_state::token_ok(&reopened, &key, service_fixture::TOKEN).unwrap());
        assert!(!crate::social_state::mimic_admitted(&reopened.load_config().unwrap(), &key));
        assert!(validity(&reopened, &cfg, &turn).is_err(), "stale recovery policy re-granted a withdrawn turn");
    }

    #[tokio::test]
    async fn service_loss_recovery_incomplete_policy_keeps_an_unsubmitted_mimic_turn_pending() {
        check_interrupted_policy_read(crate::config::Mode::Mimic, 7146).await;
    }

    #[tokio::test]
    async fn service_loss_recovery_incomplete_policy_keeps_an_unsubmitted_chat_turn_pending() {
        check_interrupted_policy_read(crate::config::Mode::ChatOnly, 7147).await;
    }

    async fn check_interrupted_policy_read(mode: crate::config::Mode, id: u64) {
        use crate::recorded_send::service_fixture;
        let (_root, context, key) = service_fixture::group(id, mode);
        crate::settings::apply(&context, "deny.groups", &json!([99]), "administrator", "console").unwrap();
        let cfg = context.load_config().unwrap();
        let journal = Journal::open(&context).unwrap();
        let input = format!("{key}|message:{}", turn_ledger::mint_id("retry-"));
        let batch = std::slice::from_ref(&input);
        journal.record_received(&input, &key, "{}", 1).unwrap();
        journal.mark_processing(batch, 2).unwrap();
        journal.recover_interrupted(3).unwrap();
        let epoch = crate::social_state::generation(service_fixture::TOKEN);
        let recorder = if mode == crate::config::Mode::Mimic {
            Recorder::begin_reserved2(&context, &key, "harness", "atMention", &epoch, batch)
        } else {
            Recorder::begin(&context, &key, "dsh", "chat", &epoch, batch, None)
        }.unwrap();
        let turns = turn_ledger::read_turns(&context).unwrap();
        let pass = Pass { context: &context, cfg: &cfg };
        let fault = std::rc::Rc::new(std::cell::Cell::new(false));
        let failed = fault.clone();
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                if failed.replace(true) {
                    Ok(())
                } else {
                    Err(rusqlite::Error::InvalidQuery)
                }
            }));
        });
        pass.reconcile(&journal, &turns[0], &turns, &Ok(vec![])).await;
        crate::settings::OVERLAY_SNAPSHOT_SQL_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(fault.get());
        let state = || turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap().state;
        let stage = || journal.stage_of(&input).unwrap().unwrap();
        assert_eq!((state(), stage()), (State::Begun, "interrupted".to_string()));
        assert!(crate::social_state::token_ok(&context, &key, service_fixture::TOKEN).unwrap());
        assert!(!resume_queue().lock().unwrap().iter().any(|row| row.event_key == input));
        pass.reconcile(&journal, &turns[0], &turns, &Ok(vec![])).await;
        assert_eq!((state(), stage()), (State::Resumed, "received".to_string()));
        let mut queue = resume_queue().lock().unwrap();
        assert_eq!(queue.iter().filter(|row| row.event_key == input).count(), 1);
        queue.retain(|row| row.event_key != input);
    }

    #[test]
    fn service_loss_repair_never_reschedules_an_old_cancellation_after_a_mode_roundtrip() {
        check_cancelled_after_mode_change("cancelled", "turnTimeout");
    }

    #[test]
    fn service_loss_repair_never_reschedules_an_old_observation_after_a_mode_roundtrip() {
        check_cancelled_after_mode_change("completed", "observationSleep");
    }

    fn check_cancelled_after_mode_change(outcome: &str, reason: &str) {
        let fx = pending_cancel_fixture(reason, now() - 60_000);
        let recorder = Recorder::attach(&fx.context, &fx.turn_id, "group:1");
        let status = if reason == "observationSleep" {
            crate::harness::Status::ObservationSleep
        } else {
            crate::harness::Status::Cancelled
        };
        fx.store.finish(&fx.turn_id, &status, None).unwrap();
        recorder.end_cancellation(outcome, reason).unwrap();
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        for mode in ["chatonly", "mimic"] {
            crate::social_state::set_mode(&fx.context, mode, None, None).unwrap();
        }
        assert!(!turn_ledger::epoch_ended_since(&fx.context, &fx.turn_id, "group:1").unwrap());
        let before = fx.context.read_social_state().unwrap();
        assert!(rearm_startup_terminal_sleeps(
            &fx.context, &fx.cfg, &turns, now(), &HashSet::new(), &mut HashSet::new(),
        ));
        assert_eq!(fx.context.read_social_state().unwrap(), before, "an old outcome started a new timer");
    }

    fn pending_cancel_fixture(reason: &str, deadline: i64) -> SubmittedHarnessFixture {
        let claim = json!({"at":10,"previous":{
            "wakeConfig":{"mode":"diving","confirmedAt":1,"infinite":false,
                "sleepUntil":crate::sticker::iso_at(deadline), "triggers":{"atMention":true}},
            "lastWakeReason":"atMention"
        }});
        let fx = setup_submitted_harness_turn("repair-cancel-", "mimic", true, Some(claim), true);
        Recorder::attach(&fx.context, &fx.turn_id, "group:1")
            .verified("cancel-requested", reason).unwrap();
        fx
    }

    #[tokio::test]
    async fn service_loss_repair_a_recovery_owned_rotation_only_repairs_observation_sleep() {
        let fx = pending_cancel_fixture("observationSleep", now() + 600_000);
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let pass = Pass { context: &fx.context, cfg: &fx.cfg };
        // Recovery can die after revocation and before inspecting the outbox.
        assert!(pass.revoke_cancel_requested(&turns[0]));
        let state = fx.context.read_social_state().unwrap();
        assert!(state["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].is_null());
        let reopened = RuntimeContext::from_root(fx.context.runtime_root()).unwrap();
        let current = crate::social_state::token(&reopened, "group:1").unwrap().unwrap();
        assert_ne!(crate::social_state::generation(&current), fx.epoch);
        let pass = Pass { context: &reopened, cfg: &fx.cfg };
        pass.reconcile(&fx.journal, &turns[0], &turns, &Ok(vec![])).await;
        let end = turn_ledger::read_turn(&reopened, &fx.turn_id).unwrap().unwrap();
        assert_eq!(end.state, State::Completed);
        assert_eq!(end.outcome_reason, "observationSleep");
        assert_eq!(end.epochs, turns[0].epochs);
        assert!(validity(&reopened, &fx.cfg, &end).is_err());
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        let state = reopened.read_social_state().unwrap();
        let wake = &state["conversations"]["group:1"]["wakeConfig"];
        assert_eq!(wake["sleepRangeMs"], json!([60_000, 60_000]));
        assert!(wake["sleepUntil"].as_str().and_then(crate::wake::parse_iso_ms).is_some());
        assert!(rearm_startup_terminal_sleeps(
            &reopened, &fx.cfg, &[end], now(), &HashSet::new(), &mut HashSet::new(),
        ));
        assert_eq!(reopened.read_social_state().unwrap(), state);
    }

    #[tokio::test]
    async fn service_loss_repair_unresolved_delivery_never_arms_a_pending_cancellation() {
        let fx = pending_cancel_fixture("observationSleep", now() + 600_000);
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let at = turns[0].begun_at;
        let outbox = vec![
            json!({"k":"intent","batch":"uncertain","key":"group:1","epoch":fx.epoch,"t":at,"messages":["fixture"]}),
            json!({"k":"attempt","batch":"uncertain","idx":0,"t":at}),
        ];
        Pass { context: &fx.context, cfg: &fx.cfg }
            .reconcile(&fx.journal, &turns[0], &turns, &Ok(outbox)).await;
        let turn = turn_ledger::read_turn(&fx.context, &fx.turn_id).unwrap().unwrap();
        assert_eq!(turn.state, State::Paused);
        assert_eq!(turn.pause_reason, "send-unresolved");
        assert!(fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].is_null());
    }

    fn interrupted_observation_after_rotation() -> SubmittedHarnessFixture {
        let fx = pending_cancel_fixture("observationSleep", now() + 600_000);
        let turn = turn_ledger::read_turn(&fx.context, &fx.turn_id).unwrap().unwrap();
        assert!(Pass { context: &fx.context, cfg: &fx.cfg }.revoke_cancel_requested(&turn));
        fx.store.finish(&fx.turn_id, &crate::harness::Status::ObservationSleep, None).unwrap();
        Recorder::attach(&fx.context, &fx.turn_id, "group:1")
            .end_cancellation("completed", "observationSleep").unwrap();
        fx
    }

    #[test]
    fn service_loss_repair_terminal_waits_for_outbox_evidence_before_arming() {
        let fx = interrupted_observation_after_rotation();
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let at = turns[0].begun_at;
        for row in [
            json!({"k":"intent","batch":"pending","key":"group:1","epoch":fx.epoch,"t":at,"messages":["fixture"]}),
            json!({"k":"attempt","batch":"pending","idx":0,"t":at}),
        ] {
            crate::send_outbox::append_record(&fx.context, &row).unwrap();
        }
        let mut done = HashSet::new();
        let before = fx.context.read_social_state().unwrap();
        let repair = |done: &mut HashSet<String>| rearm_startup_terminal_sleeps(
            &fx.context, &fx.cfg, &turns, now(), &HashSet::new(), done,
        );
        assert!(!repair(&mut done));
        assert!(!done.contains("group:1"));
        assert_eq!(fx.context.read_social_state().unwrap(), before);
        crate::send_outbox::append_record(&fx.context, &json!({
            "k":"cancelled", "batch":"pending", "idx":0, "t":at,
        })).unwrap();
        assert!(repair(&mut done));
        assert!(done.contains("group:1"));
        assert!(fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].is_string());
    }

    #[test]
    fn service_loss_repair_is_private_and_an_identical_operator_plan_replaces_it() {
        let fx = interrupted_observation_after_rotation();
        let ctx = &fx.context;
        let state = ctx.read_social_state().unwrap();
        let conv = &state["conversations"]["group:1"];
        let marker = conv["pendingWakeRepair"].as_str().expect("rotation must persist timer ownership");
        assert!(!marker.is_empty() && !marker.contains("fixture-token-297"));
        let turns = turn_ledger::read_turns(ctx).unwrap();
        let (status, summary) = crate::console::admin_request(ctx, "GET", "/api/socialV2/state?key=group:1", None);
        assert_eq!(status, 200);
        for view in [summary, turns[0].to_json(), crate::model_view::strip_model_chat_data(conv, &fx.cfg),
                     crate::model_view::compact_model_data(conv)] {
            assert!(!view.to_string().contains("pendingWakeRepair"));
            assert!(!view.to_string().contains(marker));
        }
        crate::conversation_state::ConversationState::for_runtime(ctx).update_existing("group:1", |conv| {
            let same = conv.wake_config().unwrap().clone();
            conv.set_wake_config(same);
            Ok(())
        }).unwrap();
        let replaced = ctx.read_social_state().unwrap();
        assert!(replaced["conversations"]["group:1"].get("pendingWakeRepair").is_none());
        assert!(rearm_startup_terminal_sleeps(ctx, &fx.cfg, &turns, now(), &HashSet::new(), &mut HashSet::new()));
        assert_eq!(ctx.read_social_state().unwrap(), replaced);
    }

    #[tokio::test]
    async fn service_loss_repair_legacy_unsubmitted_timeout_preserves_consumed_timer_contract() {
        check_unsubmitted_timeout_claim(None, Some(SleepClaim::Past), true).await;
    }

    #[tokio::test]
    async fn service_loss_repair_versioned_or_malformed_claim_cannot_inherit_legacy_authority() {
        for version in [json!(1), json!(17), json!("1"), Value::Null] {
            check_unsubmitted_timeout_claim(Some(version), Some(SleepClaim::Past), false).await;
        }
        for bad_sleep in [
            None,
            Some(SleepClaim::Raw(Value::Null)),
            Some(SleepClaim::Raw(json!("not-a-timestamp"))),
            Some(SleepClaim::Raw(json!(12345))),
            Some(SleepClaim::Future),
        ] {
            check_unsubmitted_timeout_claim(None, bad_sleep, false).await;
        }
    }

    enum SleepClaim {
        Past,
        Future,
        Raw(Value),
    }

    async fn check_unsubmitted_timeout_claim(
        version: Option<Value>,
        sleep_claim: Option<SleepClaim>,
        legacy: bool,
    ) {
        use crate::recorded_send::service_fixture;
        let (_root, context, key) = service_fixture::group(7148, crate::config::Mode::Mimic);
        let cfg = context.load_config().unwrap();
        let journal = Journal::open(&context).unwrap();
        let epoch = crate::social_state::generation(service_fixture::TOKEN);
        let recorder = Recorder::begin_reserved2(&context, &key, "harness", "timeout", &epoch, &[]).unwrap();
        let at = now();
        let mut wake_cfg = json!({
            "mode":"diving", "confirmedAt":at-5000, "infinite":false,
            "triggers":{"atMention":true}
        });
        if let Some(kind) = sleep_claim {
            let value = match kind {
                SleepClaim::Past => json!(crate::sticker::iso_at(at - 1000)),
                SleepClaim::Future => json!(crate::sticker::iso_at(at + 60_000)),
                SleepClaim::Raw(raw) => raw,
            };
            wake_cfg["sleepUntil"] = value;
        }
        let mut claim = json!({
            "at": at,
            "previous": {"lastWakeReason": "atMention", "wakeConfig": wake_cfg},
        });
        if let Some(version) = version {
            claim["version"] = version;
        }
        recorder.wake_claim(&claim).unwrap();
        crate::conversation_state::update_raw(&context, |doc| {
            let wake = &mut doc["conversations"][&key]["wakeConfig"];
            *wake = claim["previous"]["wakeConfig"].clone();
            wake["lastWakeAt"] = json!(at);
            wake["sleepUntil"] = Value::Null;
            Ok(())
        }).unwrap();
        crate::social_state::ensure_or_rotate(&context, &key, true).unwrap();
        let turns = turn_ledger::read_turns(&context).unwrap();
        assert_eq!(turns[0].wake_claim.as_ref(), Some(&claim));
        Pass { context: &context, cfg: &cfg }.reconcile(&journal, &turns[0], &turns, &Ok(vec![])).await;
        let end = turn_ledger::read_turn(&context, &recorder.id).unwrap().unwrap();
        assert_eq!(end.state, State::Abandoned);
        let state = context.read_social_state().unwrap();
        assert_eq!(state["conversations"][&key]["wakeConfig"]["sleepUntil"].is_string(), legacy);
    }

    #[test]
    fn service_loss_generation_terminal_sleep_does_not_follow_a_mode_roundtrip() {
        check_replaced_sleep(|ctx, _| {
            for mode in ["chatonly", "mimic"] {
                crate::social_state::set_mode(ctx, mode, None, None).unwrap();
            }
        });
    }

    #[test]
    fn service_loss_generation_terminal_sleep_does_not_follow_service_readmission() {
        check_replaced_sleep(|ctx, key| {
            for groups in [json!([]), json!([key])] {
                let (status, reply) = crate::console::admin_request(ctx, "POST", "/api/settings/set", Some(&json!({
                    "setting":"rollout.rustGroups", "value":groups, "confirm":true
                })));
                assert_eq!(status, 200, "{reply}");
            }
        });
    }

    fn check_replaced_sleep(replace: impl FnOnce(&RuntimeContext, &str)) {
        use crate::recorded_send::service_fixture;
        let (_root, context, key) = service_fixture::group(7145, crate::config::Mode::Mimic);
        let cfg = context.load_config().unwrap();
        let epoch = crate::social_state::generation(service_fixture::TOKEN);
        let recorder = Recorder::begin_reserved2(&context, &key, "harness", "atMention", &epoch, &[]).unwrap();
        let future = crate::sticker::iso_at(now() + 600_000);
        recorder.wake_claim(&json!({
            "at":10, "previous":{"wakeConfig":{"confirmedAt":1, "infinite":false, "sleepUntil":future}}
        })).unwrap();
        recorder.end("completed", "ok").unwrap();
        crate::conversation_state::update_raw(&context, |doc| {
            doc["conversations"][&key]["wakeConfig"] = json!({
                "confirmedAt":1, "infinite":false, "lastWakeAt":10, "sleepUntil":null
            });
            Ok(())
        }).unwrap();
        let turns = turn_ledger::read_turns(&context).unwrap();
        replace(&context, &key);
        assert!(!crate::social_state::token_ok(&context, &key, service_fixture::TOKEN).unwrap());
        assert!(crate::social_state::mimic_admitted(&context.load_config().unwrap(), &key));
        let state = context.read_social_state().unwrap();
        assert!(rearm_startup_terminal_sleeps(
            &context, &cfg, &turns, now() + 1_000, &HashSet::new(), &mut HashSet::new(),
        ));
        assert_eq!(context.read_social_state().unwrap(), state, "restored a previous generation's deadline");
        rearm_reserved2_if_needed(&context, &cfg, &turns, &turns[0], None).unwrap();
        assert_eq!(context.read_social_state().unwrap(), state, "late reconciliation restored an old deadline");

        // A later provisional wake has a valid token but no deadline of its own.
        // Matching confirmedAt alone cannot carry the old plan into this generation.
        let current = crate::social_state::token(&context, &key).unwrap().unwrap();
        let generation = crate::social_state::generation(&current);
        let next = Recorder::begin_reserved2(&context, &key, "harness", "atMention", &generation, &[]).unwrap();
        next.wake_claim(&json!({"at":11,"previous":{"wakeConfig":{"confirmedAt":1,"sleepUntil":null}}})).unwrap();
        next.end("failed", "dispatch-failed").unwrap();
        let turns = turn_ledger::read_turns(&context).unwrap();
        assert!(wake_claim_for_rearm(&turns, &key, &generation, Some(&json!(1)), None).is_none());
    }

    #[test]
    fn recovery_requires_the_current_harness_session_and_social_epoch_even_when_history_disagrees() {
        let fx = setup_submitted_harness_turn("current-session", "chatonly", false, None, true);
        let id = crate::social_state::live_sessions(&fx.context).unwrap().remove("group:1").unwrap();
        let mut turn = turn_ledger::read_turn(&fx.context, &fx.turn_id).unwrap().unwrap();
        turn.session_id = id;
        let historical = fx.context.data_dir().join("sessions.json");
        let stale = json!({"sessions":{"group:1":"stale"}}).to_string();
        std::fs::write(&historical, &stale).unwrap();
        assert!(validity(&fx.context, &fx.cfg, &turn).is_ok());
        turn.session_id = "stale".into();
        assert!(validity(&fx.context, &fx.cfg, &turn).is_err());
        assert_eq!(std::fs::read_to_string(historical).unwrap(), stale);
        assert!(!fx.context.data_dir().join("locks/sessions.lock").exists());
        turn.session_id.clear();
        crate::social_state::ensure_or_rotate(&fx.context, "group:1", true).unwrap();
        assert!(validity(&fx.context, &fx.cfg, &turn).is_err());
    }

    fn record_settled_tool(store: &crate::harness::store::Store, turn_id: &str, name: &str, state: &str) {
        let call = genai::chat::ToolCall {
            call_id: crate::turn_ledger::mint_id("call-"),
            fn_name: name.into(),
            fn_arguments: json!({}),
            thought_signatures: None,
        };
        let run = store.tool_start(turn_id, &get_running_attempt(store, turn_id), &call).unwrap();
        if state != "running" {
            let outcome = match state {
                "uncertain" => json!({"isError": true, "_meta": {"herDelivery": "unknown"}}),
                "refused" => json!({"isError": true}),
                _ => json!({"content": [{"type": "text", "text": "ok"}]}),
            };
            let msg = genai::chat::ChatMessage::tool(genai::chat::ToolResponse::from_tool_call(&call, "ok"));
            store.tool_result(turn_id, &run, &msg, &outcome).unwrap();
        }
    }

    fn get_running_attempt(store: &crate::harness::store::Store, turn_id: &str) -> String {
        let assistant = crate::harness::Event::Assistant {
            text: String::new(),
            raw: json!({}),
            message: genai::chat::ChatMessage::assistant(String::new()),
        };
        store.complete_step(turn_id, &assistant).unwrap()
    }

    fn admit_followup(fx: &SubmittedHarnessFixture, id: &str) -> Result<(), String> {
        let token = crate::social_state::token(&fx.context, "group:1")?.unwrap();
        let generation = crate::send_outbox::token_epoch(&token);
        let request = crate::harness::TurnRequest {
            id: id.into(),
            conversation: "group:1".into(),
            generation: generation.clone(),
            prompt: "next wake".into(),
            media: Vec::new(),
            profile: "reserved2".into(),
            route: crate::harness::ModelRoute::from_runtime(&fx.context, &fx.cfg).unwrap(),
            deadline: Duration::from_secs(10),
            tools: crate::harness::Tools::capture(&fx.context, &fx.cfg, crate::config::Mode::Mimic, "group:1", &generation).unwrap(),
            limits: crate::harness::Limits::from_config(&fx.cfg),
        };
        fx.store.admit(&request).map(|_| ())
    }

    // Both ends are inside one disposable runtime. Close the fixture handles
    // first and keep any sidecars together with their database.
    fn move_closed_fixture_db(context: &RuntimeContext, from: &str, to: &str) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = context.data_dir().join(format!("{from}{suffix}"));
            if suffix.is_empty() || path.try_exists().unwrap() {
                let target = context.data_dir().join(format!("{to}{suffix}"));
                assert!(!target.try_exists().unwrap());
                std::fs::rename(path, target).unwrap();
            }
        }
    }

    fn check_interrupted_global_reset_journal(replaced: bool) {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::inbound::{self, ResetCutoff};
        use crate::social_state::{reset_all_v2, BEFORE_GLOBAL_RESET_SETTLE};

        let fx = setup_submitted_harness_turn("global-journal-", "reserved2", true, None, true);
        fx.journal.record_received("finished", "group:1", "{}", 4).unwrap();
        fx.journal.mark_handled(&["finished".into()], 5).unwrap();
        drop(fx.journal);
        let cutoff = inbound::global_reset_cutoff(&fx.context).unwrap();
        assert!(cutoff >= 2);
        let ctx = fx.context.clone();
        BEFORE_GLOBAL_RESET_SETTLE.set(Some(Box::new(move || {
            move_closed_fixture_db(&ctx, "inbound.db", "original.db");
            if replaced {
                drop(Journal::open(&ctx).unwrap());
            }
        })));
        let result = reset_all_v2(&fx.context);
        let state = fx.context.read_social_state().unwrap();
        let (seq, epoch) = turn_ledger::global_reset_snapshot(&fx.context).unwrap().latest.unwrap();
        let boundary = ResetCutoff::Sequence(cutoff);
        assert!(
            result.is_err() && state[PENDING_GLOBAL_RESET]["wiped"] == true,
            "global reset accepted a journal without the original receipts (replaced={replaced})"
        );
        assert_eq!(state[PENDING_GLOBAL_RESET]["boundaryV1"]["receiptCutoff"], cutoff);
        assert!(inbound::verify_reset_receipt(&fx.context, &epoch, seq, boundary).is_err());
        assert!(recover_history_pass(&fx.context).is_err());
        assert_eq!(fx.context.read_social_state().unwrap(), state);
        assert_eq!(fx.context.data_dir().join("inbound.db").try_exists().unwrap(), replaced);
        if replaced {
            move_closed_fixture_db(&fx.context, "inbound.db", "replacement.db");
        }
        move_closed_fixture_db(&fx.context, "original.db", "inbound.db");
        let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
        let journal = Journal::open(&reopened).unwrap();
        assert_eq!(journal.stage_of(&fx.input).unwrap().as_deref(), Some("interrupted"));
        // Retention can remove the last row without rewinding the sequence.
        assert_eq!(journal.prune(inbound::FINISHED_RETAIN_MS + 6).unwrap().0, 1);
        assert!(journal.stage_of("finished").unwrap().is_none());
        recover_history_pass(&reopened).unwrap();
        assert_eq!(journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        inbound::verify_reset_receipt(&reopened, &epoch, seq, boundary).unwrap();
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        assert_eq!(turn_ledger::read_resets(&reopened).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_cannot_create_a_missing_journal_with_a_positive_cutoff() {
        check_interrupted_global_reset_journal(false);
    }

    #[test]
    fn global_reset_cannot_settle_an_empty_replacement_below_its_original_cutoff() {
        check_interrupted_global_reset_journal(true);
    }

    #[test]
    fn global_reset_rejects_a_different_journal_even_when_its_sequence_reaches_the_cutoff() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::inbound::{self, ResetCutoff};
        use crate::social_state::{reset_all_v2, BEFORE_GLOBAL_RESET_SETTLE};

        let mut accepted = Vec::new();
        for extra in [0, 1] {
            let fx = setup_submitted_harness_turn("global-foreign-", "reserved2", true, None, true);
            drop(fx.journal);
            let cutoff = inbound::global_reset_cutoff(&fx.context).unwrap();
            assert!(cutoff > 0);
            let ctx = fx.context.clone();
            BEFORE_GLOBAL_RESET_SETTLE.set(Some(Box::new(move || {
                move_closed_fixture_db(&ctx, "inbound.db", "original.db");
                let other = Journal::open(&ctx).unwrap();
                for n in 0..cutoff + extra {
                    other.record_received(&format!("foreign-{n}"), "group:2", "{}", 1).unwrap();
                }
                assert_eq!(inbound::global_reset_cutoff(&ctx).unwrap(), cutoff + extra);
            })));

            let result = reset_all_v2(&fx.context);
            let pending = fx.context.read_social_state().unwrap();
            let (seq, epoch) = turn_ledger::global_reset_snapshot(&fx.context).unwrap().latest.unwrap();
            let retry = recover_history_pass(&fx.context);
            let other = Journal::open(&fx.context).unwrap();
            let untouched = (0..cutoff + extra).all(|n| {
                other.stage_of(&format!("foreign-{n}")).unwrap().as_deref() == Some("received")
            });
            drop(other);
            let boundary = ResetCutoff::Sequence(cutoff);
            if result.is_ok() || retry.is_ok() || !untouched
                || pending[PENDING_GLOBAL_RESET]["wiped"] != true
                || fx.context.read_social_state().unwrap() != pending
                || inbound::verify_reset_receipt(&fx.context, &epoch, seq, boundary).is_ok()
            {
                accepted.push(cutoff + extra);
                continue;
            }
            move_closed_fixture_db(&fx.context, "inbound.db", "replacement.db");
            move_closed_fixture_db(&fx.context, "original.db", "inbound.db");
            let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
            let original = Journal::open(&reopened).unwrap();
            assert_eq!(original.stage_of(&fx.input).unwrap().as_deref(), Some("interrupted"));
            recover_history_pass(&reopened).unwrap();
            assert_eq!(original.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
            inbound::verify_reset_receipt(&reopened, &epoch, seq, boundary).unwrap();
            assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
            assert_eq!(turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        }
        assert!(accepted.is_empty(), "global reset trusted unrelated journal sequences: {accepted:?}");
    }

    #[test]
    fn global_reset_rejects_a_tagged_journal_gaining_a_hard_link_before_settlement_or_commit() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::inbound::BEFORE_RESET_JOURNAL_COMMIT;
        use crate::social_state::{reset_all_v2, BEFORE_GLOBAL_RESET_SETTLE};

        let mut accepted = Vec::new();
        for (phase, hook) in [
            ("settlement", &BEFORE_GLOBAL_RESET_SETTLE),
            ("commit", &BEFORE_RESET_JOURNAL_COMMIT),
        ] {
            let fx = setup_submitted_harness_turn("global-link-", "reserved2", true, None, true);
            drop(fx.journal);
            let data = fx.context.data_dir().to_owned();
            hook.set(Some(Box::new(move || {
                std::fs::hard_link(data.join("inbound.db"), data.join("alias.db")).unwrap();
            })));
            let outcome = reset_all_v2(&fx.context);
            std::fs::remove_file(fx.context.data_dir().join("alias.db")).unwrap();
            let pending = fx.context.read_social_state().unwrap();
            let journal = Journal::open(&fx.context).unwrap();
            if outcome.is_ok() || pending[PENDING_GLOBAL_RESET]["wiped"] != true
                || journal.stage_of(&fx.input).unwrap().as_deref() != Some("interrupted")
            {
                accepted.push(phase);
                continue;
            }
            recover_history_pass(&fx.context).unwrap();
            assert_eq!(journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
            assert!(fx.context.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        }
        assert!(accepted.is_empty(), "global reset wrote through a hard link at {accepted:?}");
    }

    #[test]
    fn global_reset_rejects_a_closed_copy_of_the_selected_journal_at_settlement_and_proof() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::social_state::{reset_all_v2, BEFORE_GLOBAL_RESET_SETTLE, BEFORE_HARNESS_SETTLE};

        let mut accepted = Vec::new();
        for (phase, hook, expected) in [
            ("settlement", &BEFORE_GLOBAL_RESET_SETTLE, "interrupted"),
            ("proof", &BEFORE_HARNESS_SETTLE, "handled"),
        ] {
            let fx = setup_submitted_harness_turn("global-copy-", "reserved2", true, None, true);
            drop(fx.journal);
            let ctx = fx.context.clone();
            hook.set(Some(Box::new(move || {
                move_closed_fixture_db(&ctx, "inbound.db", "original.db");
                let original = ctx.data_dir().join("original.db");
                let copy = ctx.data_dir().join("inbound.db");
                std::fs::copy(&original, &copy).unwrap();
                assert!(std::fs::read(original).unwrap() == std::fs::read(copy).unwrap());
            })));
            let outcome = reset_all_v2(&fx.context);
            let pending = fx.context.read_social_state().unwrap();
            let retry = recover_history_pass(&fx.context);
            let copy = Journal::open(&fx.context).unwrap();
            if outcome.is_ok() || retry.is_ok() || pending[PENDING_GLOBAL_RESET]["wiped"] != true
                || copy.stage_of(&fx.input).unwrap().as_deref() != Some(expected)
            {
                accepted.push(phase);
                continue;
            }
            drop(copy);
            move_closed_fixture_db(&fx.context, "inbound.db", "copy.db");
            move_closed_fixture_db(&fx.context, "original.db", "inbound.db");
            let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
            recover_history_pass(&reopened).unwrap();
            let journal = Journal::open(&reopened).unwrap();
            assert_eq!(journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
            assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
            assert_eq!(turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        }
        assert!(accepted.is_empty(), "global reset accepted a different journal file at {accepted:?}");
    }

    fn reset_with_held_ledger_writer(fx: &SubmittedHarnessFixture) -> (bool, Vec<i64>) {
        use crate::harness::store::{open_write_connection, OBSERVED_WRITER_TIMEOUTS};
        use crate::social_state::{reset_all_v2, BEFORE_GLOBAL_RESET_SETTLE, BEFORE_HARNESS_SETTLE};

        let writer = std::rc::Rc::new(open_write_connection(&fx.context).unwrap());
        let blocker = writer.clone();
        BEFORE_GLOBAL_RESET_SETTLE.set(Some(Box::new(move || {
            blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        })));
        // Measure only writers after candidate selection. Earlier ledger or
        // journal contention is a different failure and must fail this fixture.
        BEFORE_HARNESS_SETTLE.set(Some(Box::new(|| {
            OBSERVED_WRITER_TIMEOUTS.set(Some(Vec::new()));
        })));
        let result = reset_all_v2(&fx.context);
        assert!(!writer.is_autocommit());
        writer.execute_batch("ROLLBACK").unwrap();
        let waits = OBSERVED_WRITER_TIMEOUTS.take().expect("did not reach Harness settlement");
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        (result.is_ok(), waits)
    }

    #[test]
    fn global_reset_defers_a_live_handler_and_never_waits_for_a_busy_harness_writer() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::Status;

        let fx = setup_submitted_harness_turn("global-writer-", "reserved2", true, None, true);
        let path = format!("locks/harness-turn-{}.lock", crate::send_outbox::token_epoch(&fx.turn_id));
        let owner = fx.context.open_locked_file(crate::runtime::RuntimeArea::Data, &path).unwrap();
        assert_eq!(reset_with_held_ledger_writer(&fx), (true, Vec::new()));
        let state = fx.context.read_social_state().unwrap();
        assert_eq!(state[PENDING_GLOBAL_RESET]["wiped"], true);
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
        drop(owner);

        let (ok, waits) = reset_with_held_ledger_writer(&fx);
        assert!(!ok);
        assert_eq!(fx.context.read_social_state().unwrap(), state);
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
        recover_history_pass(&fx.context).unwrap();
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
        assert!(fx.context.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        assert_eq!(waits, [0], "Harness settlement enabled a SQLite writer wait");
    }

    fn begin_unstored_harness_attempt(fx: &SubmittedHarnessFixture) -> Recorder {
        let key = "group:1";
        fx.store.finish(&fx.turn_id, &crate::harness::Status::Cancelled, None).unwrap();
        Recorder::attach(&fx.context, &fx.turn_id, key).end("cancelled", "fixture").unwrap();
        let turn = Recorder::begin_reserved2(&fx.context, key, "harness", "mention", &fx.epoch, &[]).unwrap();
        turn.attempt(&format!("harness:{}", turn.id), "").unwrap();
        assert!(fx.store.status(&turn.id).unwrap().is_none());
        turn
    }

    #[test]
    fn global_reset_needs_no_harness_writer_for_an_attempt_without_a_row() {
        let fx = setup_submitted_harness_turn("global-absent-", "reserved2", true, None, true);
        let turn = begin_unstored_harness_attempt(&fx);
        let result = reset_with_held_ledger_writer(&fx);
        assert!(fx.store.status(&turn.id).unwrap().is_none());
        assert_eq!(result, (true, Vec::new()), "an absent Harness row required a writer");
        assert!(fx.context.read_social_state().unwrap().get(crate::conversation_state::PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_cannot_recreate_the_harness_store_after_candidate_selection() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::{store::Store, Status};
        use crate::social_state::{reset_all_v2, BEFORE_HARNESS_SETTLE};

        let fx = setup_submitted_harness_turn("global-store-", "reserved2", true, None, true);
        drop(fx.store);
        let ctx = fx.context.clone();
        BEFORE_HARNESS_SETTLE.set(Some(Box::new(move || {
            move_closed_fixture_db(&ctx, "conversations.db", "original.db");
        })));
        assert!(reset_all_v2(&fx.context).is_err());
        assert!(BEFORE_HARNESS_SETTLE.take().is_none());
        let state = fx.context.read_social_state().unwrap();
        assert_eq!(state[PENDING_GLOBAL_RESET]["wiped"], true);
        assert!(
            !fx.context.data_dir().join("conversations.db").try_exists().unwrap(),
            "global reset created a replacement Harness store during recovery"
        );
        move_closed_fixture_db(&fx.context, "original.db", "conversations.db");
        let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
        let store = Store::open(&reopened).unwrap();
        assert!(matches!(store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
        recover_history_pass(&reopened).unwrap();
        assert!(matches!(store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
    }

    #[test]
    fn global_reset_requires_a_typed_epoch_history_and_the_recorded_session() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::{store, Status};
        use crate::social_state::reset_all_v2;

        let fx = setup_submitted_harness_turn("global-identity-", "reserved2", true, None, true);
        let db = store::open_write_connection(&fx.context).unwrap();
        let set_identity = |epochs: Value, session: &str| {
            db.execute(
                "UPDATE turn_ledger_turns SET epochs=?1,session_id=?2 WHERE id=?3",
                rusqlite::params![epochs.to_string(), session, fx.turn_id],
            ).unwrap();
        };
        for (label, epochs, session) in [
            ("different session", json!([fx.epoch]), "another-session"),
            ("scalar", json!(fx.epoch), ""),
            ("object", json!({"current":fx.epoch}), ""),
            ("mixed array", json!([fx.epoch, 1]), ""),
        ] {
            set_identity(epochs, session);
            assert!(
                reset_all_v2(&fx.context).is_err(),
                "global reset trusted an invalid Harness identity: {label}"
            );
            assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
            assert_eq!(fx.context.read_social_state().unwrap()[PENDING_GLOBAL_RESET]["wiped"], true);
        }
        set_identity(json!([fx.epoch]), "");
        recover_history_pass(&fx.context).unwrap();
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
        assert_eq!(turn_ledger::read_resets(&fx.context).unwrap().len(), 1);
    }

    #[test]
    fn global_reset_rechecks_a_new_harness_row_before_taking_over_the_attempt() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::Status;
        use crate::social_state::{ensure_or_rotate, reset_all_v2, BEFORE_HARNESS_SETTLE};

        let fx = std::rc::Rc::new(setup_submitted_harness_turn("global-appeared-", "reserved2", true, None, true));
        let absent = begin_unstored_harness_attempt(&fx);
        let writer = fx.clone();
        let id = absent.id.clone();
        BEFORE_HARNESS_SETTLE.set(Some(Box::new(move || {
            let token = ensure_or_rotate(&writer.context, "group:1", false).unwrap();
            assert_ne!(crate::social_state::generation(&token), writer.epoch);
            admit_followup(&writer, &id).unwrap();
        })));
        let result = reset_all_v2(&fx.context);
        assert!(
            matches!(fx.store.status(&absent.id).unwrap(), Some(Status::Running)),
            "global reset cancelled a newly stored row from a different generation"
        );
        assert!(result.is_err());
        assert_eq!(fx.context.read_social_state().unwrap()[PENDING_GLOBAL_RESET]["wiped"], true);
        fx.store.finish(&absent.id, &Status::Completed("done".into()), None).unwrap();
        recover_history_pass(&fx.context).unwrap();
        assert!(matches!(fx.store.status(&absent.id).unwrap(), Some(Status::Completed(_))));
    }

    #[test]
    fn global_reset_rechecks_the_ledger_decision_before_harness_settlement() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::{store, Status};
        use crate::social_state::{reset_all_v2, BEFORE_HARNESS_SETTLE};

        let fx = setup_submitted_harness_turn("global-decision-", "reserved2", true, None, true);
        let db = std::rc::Rc::new(store::open_write_connection(&fx.context).unwrap());
        let writer = db.clone();
        let change = "UPDATE turn_ledger_meta SET value=?1 WHERE key='last_global_reset_epoch'";
        BEFORE_HARNESS_SETTLE.set(Some(Box::new(move || {
            assert_eq!(writer.execute(change, ["unrelated"]).unwrap(), 1);
        })));
        assert!(reset_all_v2(&fx.context).is_err());
        assert!(
            matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)),
            "global reset changed the Harness row after the ledger decision changed"
        );
        let state = fx.context.read_social_state().unwrap();
        assert_eq!(state[PENDING_GLOBAL_RESET]["wiped"], true);
        db.execute(change, [state["resetEpoch"].as_str().unwrap()]).unwrap();
        recover_history_pass(&fx.context).unwrap();
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
    }

    #[test]
    fn global_reset_ignores_a_late_attempt_from_a_previous_fence_without_losing_usage() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::{store, Event, Status};
        use crate::social_state::{ensure_or_rotate, generation, reset_all_v2};

        let fx = setup_submitted_harness_turn("global-late-", "reserved2", true, None, false);
        let key = "group:1";
        let answer = Event::Assistant {
            text: "done".into(),
            raw: json!({"captured_usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}),
            message: genai::chat::ChatMessage::assistant("done"),
        };
        fx.store.finish(&fx.turn_id, &Status::Completed("done".into()), Some(&answer)).unwrap();
        Recorder::attach(&fx.context, &fx.turn_id, key).end("completed", "done").unwrap();
        let usage = store::attempt_usage_after(&fx.context, 0).unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].usage["state"], "reported");
        assert_eq!(usage[0].usage["total"], 15);

        let old = Recorder::begin_reserved2(&fx.context, key, "harness", "mention", &fx.epoch, &[]).unwrap();
        reset_all_v2(&fx.context).unwrap();
        let first = fx.context.read_social_state().unwrap();
        assert!(first.get(PENDING_GLOBAL_RESET).is_none());

        // A delayed attempt can arrive after cancellation, before the handler
        // rechecks authority under its owner lock. It has no Harness row.
        let claim = |turn: &Recorder| {
            turn.attempt(&format!("harness:{}", turn.id), "").unwrap();
            let path = format!("locks/harness-turn-{}.lock", crate::send_outbox::token_epoch(&turn.id));
            fx.context.open_locked_file(crate::runtime::RuntimeArea::Data, &path).unwrap()
        };
        let old_owner = claim(&old);
        let stale = turn_ledger::read_turn(&fx.context, &old.id).unwrap().unwrap();
        assert_eq!(stale.state, State::Cancelled);
        assert_eq!(stale.attempts.len(), 1);
        assert!(fx.store.status(&old.id).unwrap().is_none());

        let token = ensure_or_rotate(&fx.context, key, false).unwrap();
        let current = Recorder::begin_reserved2(&fx.context, key, "harness", "mention", &generation(&token), &[]).unwrap();
        let current_owner = claim(&current);
        reset_all_v2(&fx.context).unwrap();
        let second = fx.context.read_social_state().unwrap();
        assert_ne!(second["resetEpoch"], first["resetEpoch"]);
        assert_eq!(second[PENDING_GLOBAL_RESET]["wiped"], true);
        drop(current_owner);

        let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
        recover_history_pass(&reopened).unwrap();
        let after = store::attempt_usage_after(&reopened, 0).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].attempt_id, usage[0].attempt_id);
        assert_eq!(after[0].usage, usage[0].usage);
        assert_eq!(turn_ledger::read_resets(&reopened).unwrap().len(), 2);
        let finished = reopened.read_social_state().unwrap();
        assert_eq!(finished["resetEpoch"], second["resetEpoch"]);
        assert!(
            finished.get(PENDING_GLOBAL_RESET).is_none(),
            "a prior reset's missing-row owner kept the next reset pending"
        );
        drop(old_owner);
    }

    #[test]
    fn global_reset_leaves_a_live_owner_to_record_its_late_result_before_recovery() {
        use crate::conversation_state::PENDING_GLOBAL_RESET;
        use crate::harness::Status;
        use crate::social_state::{capture_admission, ensure_or_rotate, reset_all_v2, token};

        let fx = setup_submitted_harness_turn("global-live-", "reserved2", true, None, true);
        let key = "group:1";
        let path = format!("locks/harness-turn-{}.lock", crate::send_outbox::token_epoch(&fx.turn_id));
        let owner = fx.context.open_locked_file(crate::runtime::RuntimeArea::Data, &path).unwrap();
        record_settled_tool(&fx.store, &fx.turn_id, "qq_send_message", "uncertain");
        reset_all_v2(&fx.context).unwrap();
        recover_history_pass(&fx.context).unwrap();
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Running)));
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        let fresh = ensure_or_rotate(&fx.context, key, false).unwrap();
        let admission = capture_admission(&fx.context, key).unwrap();
        fx.journal.record_received_with_admission_sync(
            "later", key, "{}", 1, Some(&admission),
        ).unwrap();

        // The owner can still publish its terminal status for the earlier effect.
        fx.store.finish(&fx.turn_id, &Status::Paused {
            reason: "send-unresolved".into(),
            detail: "late result".into(),
        }, None).unwrap();
        drop(owner);
        let reopened = RuntimeContext::from_root(&fx._root.0).unwrap();
        recover_history_pass(&reopened).unwrap();
        recover_history_pass(&reopened).unwrap();
        assert!(fx.store.has_unsettled_tools(&fx.turn_id).unwrap());
        assert_eq!(token(&reopened, key).unwrap(), Some(fresh));
        assert_eq!(fx.journal.stage_of("later").unwrap().as_deref(), Some("received"));
        assert_eq!(turn_ledger::read_resets(&reopened).unwrap().len(), 1);
        assert!(reopened.read_social_state().unwrap().get(PENDING_GLOBAL_RESET).is_none());
        assert!(
            matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)),
            "global reset forgot the live owner's late pause"
        );
        admit_followup(&fx, "after-global-reset").unwrap();
    }

    #[test]
    fn global_reset_releases_orphaned_harness_turns_without_replaying_uncertain_effects() {
        use crate::harness::{store, Status};
        use crate::social_state::{ensure_or_rotate, generation, reset_all_v2};

        let key = "group:1";
        let mut blocked = Vec::new();
        for state in ["running", "paused"] {
            let mut fx = setup_submitted_harness_turn("global-reset-", "reserved2", true, None, true);
            record_settled_tool(&fx.store, &fx.turn_id, "qq_send_message", "uncertain");
            assert!(fx.store.has_unsettled_tools(&fx.turn_id).unwrap());
            let before = store::attempt_usage_after(&fx.context, 0).unwrap();
            assert_eq!(before.len(), 1);
            if state == "paused" {
                let pause = Status::Paused {
                    reason: "send-unresolved".into(),
                    detail: "awaiting confirmation".into(),
                };
                fx.store.finish(&fx.turn_id, &pause, None).unwrap();
                Recorder::attach(&fx.context, &fx.turn_id, key)
                    .unknown("send-unresolved", "awaiting confirmation")
                    .unwrap();
                turn_ledger::LOSE_RESET_ACK.set(true);
                reset_all_v2(&fx.context).unwrap_err();
                assert!(!turn_ledger::LOSE_RESET_ACK.get());
            } else {
                reset_all_v2(&fx.context).unwrap();
            }
            drop(fx.store);
            drop(fx.journal);
            fx.context = RuntimeContext::from_root(&fx._root.0).unwrap();
            recover_history_pass(&fx.context).unwrap();
            recover_history_pass(&fx.context).unwrap();
            fx.store = store::Store::open(&fx.context).unwrap();
            fx.journal = Journal::open(&fx.context).unwrap();
            let old = turn_ledger::read_turn(&fx.context, &fx.turn_id).unwrap().unwrap();
            assert_eq!(old.state, State::Cancelled);
            assert_eq!(old.notification_intent, state == "paused");
            assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
            assert!(fx.store.has_unsettled_tools(&fx.turn_id).unwrap());
            let after = store::attempt_usage_after(&fx.context, 0).unwrap();
            assert_eq!(after.len(), 1);
            assert_eq!(after[0].attempt_id, before[0].attempt_id);
            assert_eq!(after[0].usage, before[0].usage);

            let fresh = ensure_or_rotate(&fx.context, key, false).unwrap();
            assert_ne!(generation(&fresh), fx.epoch);
            let next = Recorder::begin_reserved2(
                &fx.context, key, "harness", "mention", &generation(&fresh), &[],
            ).unwrap();
            if let Err(error) = admit_followup(&fx, &next.id) {
                assert_eq!(error, "harness conversation has an unfinished turn");
                blocked.push(state);
                continue;
            }
            assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(Status::Cancelled)));
            recover_history_pass(&fx.context).unwrap();
            assert!(matches!(fx.store.status(&next.id).unwrap(), Some(Status::Running)));
            assert!(turn_ledger::read_turn(&fx.context, &next.id).unwrap().unwrap().state.is_open());
        }
        assert!(blocked.is_empty(), "old harness rows still block new turns: {blocked:?}");
    }

    #[tokio::test]
    async fn ticket297_reserved2_reconciles_confirmed_send_without_replay_and_schedules_next_wake() {
        let previous = json!({
            "wakeConfig": {"confirmedAt": 1, "sleepUntil": "2000-01-01T00:00:00.000Z", "lastWakeAt": 0, "wakeCount": 0},
            "lastWakeReason": ""
        });
        let fx = setup_submitted_harness_turn(
            "her-297-send-",
            "reserved2",
            true,
            Some(json!({"at": 10, "previous": previous})),
            true,
        );
        record_settled_tool(&fx.store, &fx.turn_id, "qq_send_message", "completed");
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let send_t = turns[0].begun_at;
        let outbox_lines = format!(
            "{}\n{}\n{}\n",
            json!({"k":"intent","batch":"b297","key":"group:1","epoch":fx.epoch,"t":send_t,"messages":["hello"]}),
            json!({"k":"attempt","batch":"b297","idx":0,"t":send_t}),
            json!({"k":"confirmed","batch":"b297","idx":0,"t":send_t}),
        );
        std::fs::write(fx._root.0.join("data/send-outbox.jsonl"), outbox_lines).unwrap();

        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&fx.journal, &turns[0], &turns, &outbox).await;

        let recovered = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Failed, "got {:?}", recovered.pause_reason);
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(crate::harness::Status::Failed(_))));
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"), "confirmed send must never replay");
        assert!(
            !resume_queue().lock().unwrap().iter().any(|r| r.event_key == fx.input),
            "handled inbound must not enter resume_queue"
        );
        let wake = &fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"];
        let sleep_until = wake["sleepUntil"].as_str().expect("consumed finite deadline must be re-armed");
        assert!(sleep_until > "2000-01-01T00:00:00.000Z", "{wake}");
        assert_eq!(wake["sleepRangeMs"], json!([60_000, 60_000]));
        admit_followup(&fx, "followup-297-send").expect("next wake must admit without admin resolution");
    }

    #[tokio::test]
    async fn ticket297_reserved2_reconciles_settled_non_send_tool_without_replay() {
        let fx = setup_submitted_harness_turn("her-297-tool-", "reserved2", true, None, true);
        record_settled_tool(&fx.store, &fx.turn_id, "qq_mark_read", "completed");

        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&fx.journal, &turns[0], &turns, &outbox).await;

        let recovered = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Failed);
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        admit_followup(&fx, "followup-297-tool").expect("next wake must admit cleanly");
    }

    #[tokio::test]
    async fn ticket297_reserved2_resumes_running_turn_without_tools_or_sends_and_closes_store() {
        let previous = json!({
            "wakeConfig": {"confirmedAt": 1, "sleepUntil": "2000-01-01T00:00:00.000Z", "lastWakeAt": 0, "wakeCount": 0},
            "lastWakeReason": ""
        });
        let fx = setup_submitted_harness_turn(
            "her-297-resume-",
            "reserved2",
            true,
            Some(json!({"at": 10, "previous": previous})),
            true,
        );

        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&fx.journal, &turns[0], &turns, &outbox).await;

        let recovered = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Resumed, "got {:?}", recovered.pause_reason);
        assert!(matches!(fx.store.status(&fx.turn_id).unwrap(), Some(crate::harness::Status::Failed(_))));
        assert_eq!(
            fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"],
            "2000-01-01T00:00:00.000Z"
        );
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("received"));
        let mut queue = resume_queue().lock().unwrap();
        assert!(queue.iter().any(|r| r.event_key == fx.input));
        queue.retain(|r| r.event_key != fx.input);
        drop(queue);
        admit_followup(&fx, "followup-297-resume").expect("resumed wake must admit cleanly");
    }

    #[tokio::test]
    async fn ticket297_reserved2_reconciles_finished_store_and_preserves_store_pauses() {
        // Store already completed with observationSleep before ledger ended.
        let previous = json!({
            "wakeConfig": {"confirmedAt": 1, "sleepUntil": "2000-01-01T00:00:00.000Z", "lastWakeAt": 0, "wakeCount": 0},
            "lastWakeReason": ""
        });
        let fx = setup_submitted_harness_turn(
            "her-297-obs-",
            "reserved2",
            true,
            Some(json!({"at": 10, "previous": previous})),
            true,
        );
        fx.store.finish(&fx.turn_id, &crate::harness::Status::ObservationSleep, None).unwrap();
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&fx.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Completed);
        assert_eq!(recovered.outcome_reason, "observationSleep");
        assert_eq!(fx.journal.stage_of(&fx.input).unwrap().as_deref(), Some("handled"));
        assert!(fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].as_str().is_some());

        // Store explicitly marked Paused must still pause in the ledger.
        let fx_paused = setup_submitted_harness_turn("her-297-store-pause-", "reserved2", true, None, true);
        fx_paused.store.finish(&fx_paused.turn_id, &crate::harness::Status::Paused {
            reason: "send-unresolved".into(),
            detail: "uncertain interaction".into(),
        }, None).unwrap();
        let turns = turn_ledger::read_turns(&fx_paused.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_paused.context);
        Pass { context: &fx_paused.context, cfg: &fx_paused.cfg }.reconcile(&fx_paused.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_paused.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Paused);
        assert_eq!(recovered.pause_reason, "send-unresolved");
    }

    #[tokio::test]
    async fn ticket297_reserved2_respects_cancel_claims_and_revoked_validity() {
        // Pending cancel-requested with observationSleep closes store as ObservationSleep and rotates token.
        let fx_obs = setup_submitted_harness_turn("her-297-cancel-obs-", "reserved2", true, None, true);
        Recorder::attach(&fx_obs.context, &fx_obs.turn_id, "group:1")
            .verified("cancel-requested", "observationSleep")
            .unwrap();
        let turns = turn_ledger::read_turns(&fx_obs.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_obs.context);
        Pass { context: &fx_obs.context, cfg: &fx_obs.cfg }.reconcile(&fx_obs.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_obs.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Completed);
        assert_eq!(recovered.outcome_reason, "observationSleep");
        assert!(matches!(fx_obs.store.status(&fx_obs.turn_id).unwrap(), Some(crate::harness::Status::ObservationSleep)));
        assert_ne!(crate::social_state::token(&fx_obs.context, "group:1").unwrap().as_deref(), Some("fixture-token-297"));

        // Disallowed conversation abandons instead of resuming.
        let mut fx_revoked = setup_submitted_harness_turn("her-297-revoked-", "reserved2", true, None, true);
        fx_revoked.cfg["allow"] = json!({"groups": []});
        let turns = turn_ledger::read_turns(&fx_revoked.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_revoked.context);
        Pass { context: &fx_revoked.context, cfg: &fx_revoked.cfg }.reconcile(&fx_revoked.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_revoked.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Abandoned);
        assert!(matches!(fx_revoked.store.status(&fx_revoked.turn_id).unwrap(), Some(crate::harness::Status::Cancelled)));
        assert_eq!(fx_revoked.journal.stage_of(&fx_revoked.input).unwrap().as_deref(), Some("handled"));
    }

    #[tokio::test]
    async fn ticket297_unsettled_tools_unresolved_sends_and_non_reserved2_still_pause() {
        // Running tool intent in reserved2 still pauses as send-unresolved.
        let fx_unsettled = setup_submitted_harness_turn("her-297-unsettled-", "reserved2", true, None, true);
        record_settled_tool(&fx_unsettled.store, &fx_unsettled.turn_id, "qq_send_message", "running");
        let turns = turn_ledger::read_turns(&fx_unsettled.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_unsettled.context);
        Pass { context: &fx_unsettled.context, cfg: &fx_unsettled.cfg }.reconcile(&fx_unsettled.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_unsettled.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Paused);
        assert_eq!(recovered.pause_reason, "send-unresolved");

        // Unresolved outbox send in reserved2 still pauses as send-unresolved.
        let fx_send = setup_submitted_harness_turn("her-297-unres-send-", "reserved2", true, None, true);
        let turns = turn_ledger::read_turns(&fx_send.context).unwrap();
        let send_t = turns[0].begun_at;
        std::fs::write(
            fx_send._root.0.join("data/send-outbox.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"k":"intent","batch":"b297u","key":"group:1","epoch":fx_send.epoch,"t":send_t,"messages":["hi"]}),
                json!({"k":"attempt","batch":"b297u","idx":0,"t":send_t}),
            ),
        )
        .unwrap();
        let outbox = crate::send_outbox::read_records(&fx_send.context);
        Pass { context: &fx_send.context, cfg: &fx_send.cfg }.reconcile(&fx_send.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_send.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Paused);
        assert_eq!(recovered.pause_reason, "send-unresolved");

        // Non-reserved2 (chat) harness turn with settled tools still pauses as harness-interrupted.
        let fx_chat = setup_submitted_harness_turn("her-297-chat-", "chat", false, None, true);
        record_settled_tool(&fx_chat.store, &fx_chat.turn_id, "web_search", "completed");
        let turns = turn_ledger::read_turns(&fx_chat.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_chat.context);
        Pass { context: &fx_chat.context, cfg: &fx_chat.cfg }.reconcile(&fx_chat.journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&fx_chat.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Paused);
        assert_eq!(recovered.pause_reason, "harness-interrupted");
    }

    #[tokio::test]
    async fn ticket297_covers_unaccepted_attempt_and_observation_sleep_crash_windows() {
        // Crash between `attempt` (unaccepted) and `conversations.db` admission reconciles safely without pause.
        let root_unaccepted = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-unaccepted-")),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root_unaccepted.join(dir)).unwrap();
        }
        std::fs::write(
            root_unaccepted.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token","allow":{"groups":[1]}}"#,
        )
        .unwrap();
        std::fs::write(root_unaccepted.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root_unaccepted.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let tok = "fixture-unaccepted-tok";
        let deadline = crate::sticker::iso_at(crate::turn_ledger::now_ms() + 600_000);
        let prev = json!({"wakeConfig":{"confirmedAt":1,"infinite":false,"sleepUntil":deadline},"lastWakeReason":""});
        std::fs::write(
            root_unaccepted.join("data/social-v2.json"),
            json!({"conversations":{"group:1":{"agentToken":tok,"wakeConfig":{"confirmedAt":1,"infinite":false,"lastWakeAt":10,"sleepUntil":null}}}}).to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root_unaccepted).unwrap();
        let cfg = ctx.load_config().unwrap();
        let journal = Journal::open(&ctx).unwrap();
        let rec = Recorder::begin_reserved2(&ctx, "group:1", "harness", "timeout", &crate::send_outbox::token_epoch(tok), &[]).unwrap();
        rec.wake_claim(&json!({"at":10,"previous":prev})).unwrap();
        rec.attempt(&format!("harness:{}", rec.id), "").unwrap();
        let turns = turn_ledger::read_turns(&ctx).unwrap();
        let outbox = crate::send_outbox::read_records(&ctx);
        Pass { context: &ctx, cfg: &cfg }.reconcile(&journal, &turns[0], &turns, &outbox).await;
        let recovered = turn_ledger::read_turns(&ctx).unwrap().remove(0);
        assert_eq!(recovered.state, State::Resumed, "unaccepted attempt before store admission must resume");
        assert_eq!(ctx.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"], deadline);
        drop(journal);
        let _ = std::fs::remove_dir_all(&root_unaccepted);

        // Crash right after `end_cancellation("completed", "observationSleep")` re-arms consumed deadline at startup.
        let mut fx_obs = setup_submitted_harness_turn("her-297-obs-rearm-", "reserved2", true, None, true);
        fx_obs.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        let past_deadline = "2000-01-01T00:00:00.000Z";
        let obs_claim = json!({"at": 10, "previous": {"wakeConfig": {"confirmedAt": 1, "sleepUntil": past_deadline}}});
        turn_ledger::Recorder::attach(&fx_obs.context, &fx_obs.turn_id, "group:1")
            .wake_claim(&obs_claim)
            .unwrap();
        turn_ledger::Recorder::attach(&fx_obs.context, &fx_obs.turn_id, "group:1")
            .end_cancellation("completed", "observationSleep")
            .unwrap();
        crate::conversation_state::ConversationState::for_runtime(&fx_obs.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_sleep_until_null();
                wc.set_confirmed_at(1);
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();
        let turns = turn_ledger::read_turns(&fx_obs.context).unwrap();
        assert!(rearm_startup_terminal_sleeps(&fx_obs.context, &fx_obs.cfg, &turns, crate::turn_ledger::now_ms() + 1000, &HashSet::new(), &mut HashSet::new()));
        let sleep_until = fx_obs.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
            .as_str()
            .and_then(crate::wake::parse_iso_ms);
        assert!(sleep_until.is_some(), "interrupted observationSleep must re-arm finite sleepUntil at startup");

        // Ordinary `completed` (`ok`) before the hub schedules the next wake also re-arms at startup.
        let mut fx_ok = setup_submitted_harness_turn("her-297-ok-rearm-", "reserved2", true, None, true);
        fx_ok.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        turn_ledger::Recorder::attach(&fx_ok.context, &fx_ok.turn_id, "group:1")
            .wake_claim(&obs_claim)
            .unwrap();
        turn_ledger::Recorder::attach(&fx_ok.context, &fx_ok.turn_id, "group:1")
            .end("completed", "ok")
            .unwrap();
        crate::conversation_state::ConversationState::for_runtime(&fx_ok.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_sleep_until_null();
                wc.set_confirmed_at(1);
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();
        let ok_turns = turn_ledger::read_turns(&fx_ok.context).unwrap();
        assert!(rearm_startup_terminal_sleeps(&fx_ok.context, &fx_ok.cfg, &ok_turns, crate::turn_ledger::now_ms() + 1000, &HashSet::new(), &mut HashSet::new()));
        assert!(
            fx_ok.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "ordinary completed reserved2 wake must re-arm finite sleepUntil at startup"
        );

        // Pre-admission abandonment keeps the turn open if rearm fails transiently (`mode.json` corrupt),
        // then re-arms before committing `abandoned` once recovered; mid-close crash is finished by `finished()`.
        let mut fx_abandoned = setup_submitted_harness_turn("her-297-abandoned-sqlite-", "reserved2", true, None, true);
        fx_abandoned.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        let abandoned_rec = turn_ledger::Recorder::attach(&fx_abandoned.context, &fx_abandoned.turn_id, "group:1");
        abandoned_rec.wake_claim(&obs_claim).unwrap();
        abandoned_rec.end_reconciled("abandoned", "revoked before sqlite close").unwrap();
        let turns = turn_ledger::read_turns(&fx_abandoned.context).unwrap();
        Pass { context: &fx_abandoned.context, cfg: &fx_abandoned.cfg }.finished(&fx_abandoned.journal, &turns);
        assert!(matches!(fx_abandoned.store.status(&fx_abandoned.turn_id).unwrap(), Some(crate::harness::Status::Cancelled)));

        let root_pre_abandon = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-pre-abandon-")),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root_pre_abandon.join(dir)).unwrap();
        }
        std::fs::write(
            root_pre_abandon.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token","allow":{"groups":[1]},"socialV2":{"wake":{"recommendedSleepMinMs":60000,"recommendedSleepMaxMs":60000}}}"#,
        )
        .unwrap();
        std::fs::write(root_pre_abandon.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root_pre_abandon.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(
            root_pre_abandon.join("data/social-v2.json"),
            json!({"conversations":{"group:1":{"agentToken":"tok-pre-abandon","wakeConfig":{"confirmedAt":1,"infinite":false,"lastWakeAt":10,"sleepUntil":null}}}}).to_string(),
        )
        .unwrap();
        let pre_ctx = RuntimeContext::from_root(&root_pre_abandon).unwrap();
        let pre_cfg = pre_ctx.load_config().unwrap();
        let pre_journal = Journal::open(&pre_ctx).unwrap();
        let pre_rec = Recorder::begin_reserved2(&pre_ctx, "group:1", "harness", "timeout", "stale-epoch", &[]).unwrap();
        pre_rec.wake_claim(&obs_claim).unwrap();
        // Force a transient rearm failure before ledger abandonment: apply() keeps the turn open, then retries once recovered.
        std::fs::write(root_pre_abandon.join("data/mode.json"), "{broken").unwrap();
        let pre_turns = turn_ledger::read_turns(&pre_ctx).unwrap();
        apply(&pre_ctx, &pre_cfg, &pre_journal, &pre_turns[0], &Verdict::Abandon("token changed".into()));
        assert_eq!(
            turn_ledger::read_turns(&pre_ctx).unwrap().remove(0).state,
            State::Begun,
            "transient rearm failure must keep pre-admission turn open for retry"
        );
        std::fs::write(root_pre_abandon.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let pre_outbox = crate::send_outbox::read_records(&pre_ctx);
        Pass { context: &pre_ctx, cfg: &pre_cfg }.reconcile(&pre_journal, &pre_turns[0], &pre_turns, &pre_outbox).await;
        let pre_done = turn_ledger::read_turns(&pre_ctx).unwrap().remove(0);
        assert_eq!(pre_done.state, State::Abandoned);
        assert!(
            pre_ctx.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "pre-admission abandon must re-arm consumed finite sleepUntil before ending"
        );
        drop(pre_journal);
        let _ = std::fs::remove_dir_all(&root_pre_abandon);

        // Unreadable mode.json fails closed as send-unresolved instead of rolling back and resuming a claimed wake.
        let fx_bad_mode = setup_submitted_harness_turn("her-297-bad-mode-", "reserved2", true, None, true);
        std::fs::write(fx_bad_mode._root.0.join("data/mode.json"), "{broken").unwrap();
        let bad_rec = turn_ledger::Recorder::attach(&fx_bad_mode.context, &fx_bad_mode.turn_id, "group:1");
        bad_rec.wake_claim(&obs_claim).unwrap();
        let turns = turn_ledger::read_turns(&fx_bad_mode.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx_bad_mode.context);
        Pass { context: &fx_bad_mode.context, cfg: &fx_bad_mode.cfg }.reconcile(&fx_bad_mode.journal, &turns[0], &turns, &outbox).await;
        let paused = turn_ledger::read_turns(&fx_bad_mode.context).unwrap().remove(0);
        assert_eq!(paused.state, State::Paused);
        assert_eq!(paused.pause_reason, "send-unresolved");

        // An already-closed historical unclaimed turn must respect the unclaimed confirmedAt startup fence even when lastWakeAt <= cutoff.
        let fx_unclaimed_abandoned = setup_submitted_harness_turn("her-297-unclaimed-aband-", "reserved2", true, None, false);
        turn_ledger::Recorder::attach(&fx_unclaimed_abandoned.context, &fx_unclaimed_abandoned.turn_id, "group:1")
            .end_reconciled("abandoned", "revoked")
            .unwrap();
        fx_unclaimed_abandoned.store.finish(&fx_unclaimed_abandoned.turn_id, &crate::harness::Status::Cancelled, None).unwrap();
        let unclaimed_cutoff = crate::turn_ledger::now_ms() + 500;
        crate::conversation_state::ConversationState::for_runtime(&fx_unclaimed_abandoned.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_last_wake_at(unclaimed_cutoff - 10);
                wc.set_confirmed_at(unclaimed_cutoff + 100);
                wc.set_sleep_until_null();
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();
        let unclaimed_turns = turn_ledger::read_turns(&fx_unclaimed_abandoned.context).unwrap();
        assert!(unclaimed_turns[0].wake_claim.is_none());
        assert!(rearm_startup_terminal_sleeps(&fx_unclaimed_abandoned.context, &fx_unclaimed_abandoned.cfg, &unclaimed_turns, unclaimed_cutoff, &HashSet::new(), &mut HashSet::new()));
        let mut closed_cache = HashSet::new();
        Pass { context: &fx_unclaimed_abandoned.context, cfg: &fx_unclaimed_abandoned.cfg }
            .finished_with_cache(&fx_unclaimed_abandoned.journal, &unclaimed_turns, &mut closed_cache);
        assert!(closed_cache.contains(&unclaimed_turns[0].id));
        assert!(
            fx_unclaimed_abandoned.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].is_null(),
            "historical unclaimed closed abandoned turn must not overwrite newer finite config"
        );

        // Provisional claim (lastWakeAt bumped before cutoff without a ledger turn) still allows BOTH
        // startup repair (`Completed`) AND `Verdict::Resume` (`reconcile_at`), plus `socialV2.enabled=false`.
        let mut fx_prov_resume = setup_submitted_harness_turn("her-297-prov-resume-", "reserved2", true, None, true);
        fx_prov_resume.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        turn_ledger::Recorder::attach(&fx_prov_resume.context, &fx_prov_resume.turn_id, "group:1")
            .wake_claim(&obs_claim)
            .unwrap();
        let resume_cutoff = crate::turn_ledger::now_ms() + 500;
        crate::conversation_state::ConversationState::for_runtime(&fx_prov_resume.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_last_wake_at(resume_cutoff - 10);
                wc.set_confirmed_at(1);
                wc.set_sleep_until_null();
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();
        let prov_resume_turns = turn_ledger::read_turns(&fx_prov_resume.context).unwrap();
        let prov_resume_outbox = crate::send_outbox::read_records(&fx_prov_resume.context);
        Pass { context: &fx_prov_resume.context, cfg: &fx_prov_resume.cfg }
            .reconcile_at(&fx_prov_resume.journal, &prov_resume_turns[0], &prov_resume_turns, &prov_resume_outbox, Some(resume_cutoff))
            .await;
        assert_eq!(turn_ledger::read_turns(&fx_prov_resume.context).unwrap().remove(0).state, State::Resumed);
        assert!(
            fx_prov_resume.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "Resume with provisional lastWakeAt before cutoff must still re-arm finite sleepUntil"
        );

        // Provisional claim (lastWakeAt bumped before cutoff without a ledger turn) still allows startup repair,
        // and socialV2.enabled=false at restart still re-arms consumed finite deadlines.
        let mut fx_prov = setup_submitted_harness_turn("her-297-provisional-", "reserved2", true, None, true);
        fx_prov.cfg["socialV2"]["enabled"] = json!(false);
        fx_prov.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        turn_ledger::Recorder::attach(&fx_prov.context, &fx_prov.turn_id, "group:1")
            .wake_claim(&obs_claim)
            .unwrap();
        turn_ledger::Recorder::attach(&fx_prov.context, &fx_prov.turn_id, "group:1")
            .end("completed", "ok")
            .unwrap();
        let startup_cutoff = crate::turn_ledger::now_ms() + 500;
        crate::conversation_state::ConversationState::for_runtime(&fx_prov.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_last_wake_at(startup_cutoff - 10);
                wc.set_confirmed_at(1);
                wc.set_sleep_until_null();
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();
        let prov_turns = turn_ledger::read_turns(&fx_prov.context).unwrap();
        assert!(rearm_startup_terminal_sleeps(&fx_prov.context, &fx_prov.cfg, &prov_turns, startup_cutoff, &HashSet::new(), &mut HashSet::new()));
        assert!(
            fx_prov.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "provisional claim before startup cutoff and socialV2.enabled=false must still re-arm finite sleepUntil"
        );

        // Non-harness (DSH) reserved2 turns are unaffected by harness re-arming during `apply`.
        let mut dsh_turn = turns[0].clone();
        dsh_turn.backend = "dsh".into();
        dsh_turn.reserved2 = true;
        dsh_turn.wake_claim = Some(obs_claim.clone());
        std::fs::write(fx_abandoned._root.0.join("data/mode.json"), "{broken").unwrap();
        assert!(rearm_reserved2_if_needed(&fx_abandoned.context, &fx_abandoned.cfg, &turns, &dsh_turn, None).is_ok());
    }

    #[tokio::test]
    async fn ticket297_rearms_resumed_turn_after_live_wake_crash() {
        let mut fx = setup_submitted_harness_turn("her-297-resumed-live-", "reserved2", true, None, true);
        fx.cfg["socialV2"]["wake"] = json!({"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000});
        let claim = json!({
            "at": 10,
            "previous": {
                "wakeConfig": {"confirmedAt": 1, "sleepUntil": "2000-01-01T00:00:00.000Z"}
            }
        });
        turn_ledger::Recorder::attach(&fx.context, &fx.turn_id, "group:1")
            .wake_claim(&claim)
            .unwrap();

        // Simulate a live reserved2 wake advancing lastWakeAt > live_cutoff before writing a ledger turn.
        let live_cutoff = crate::turn_ledger::now_ms() + 500;
        crate::conversation_state::ConversationState::for_runtime(&fx.context)
            .update("group:1", |conv| {
                let wc = conv.wake_config_mut();
                wc.set_last_wake_at(live_cutoff + 50);
                wc.set_confirmed_at(1);
                wc.set_sleep_until_null();
                wc.set_infinite(false);
                Ok(())
            })
            .unwrap();

        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }
            .reconcile_at(&fx.journal, &turns[0], &turns, &outbox, Some(live_cutoff))
            .await;

        let after_resume = turn_ledger::read_turns(&fx.context).unwrap();
        assert_eq!(after_resume[0].state, State::Resumed);
        assert!(
            fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].is_null(),
            "reconcile_at must leave the live wake's consumed sleepUntil untouched while live"
        );

        // Next process restarts after that live wake died before recording a ledger turn.
        let next_cutoff = live_cutoff + 100;
        assert!(rearm_startup_terminal_sleeps(&fx.context, &fx.cfg, &after_resume, next_cutoff, &HashSet::new(), &mut HashSet::new()));
        assert!(
            fx.context.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "next startup must re-arm stranded finite sleepUntil on State::Resumed turn"
        );
    }

    #[tokio::test]
    async fn ticket297_startup_rearm_not_blocked_by_unrelated_open_turn() {
        struct ActiveGuard(String);
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                active_turns().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.0);
            }
        }

        let cfg = json!({
            "consoleToken": "synthetic-review-token-297",
            "allow": {"groups": [1, 2]},
            "harness": {"model": "fake-chat"},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}},
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-per-conv-sweep-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let future_iso = crate::sticker::iso_at(now() + 300_000);
        let wake_cfg = json!({
            "mode": "diving",
            "infinite": false,
            "sleepUntil": null,
            "triggers": {"atMention": true},
            "confirmedAt": 1,
            "lastWakeAt": 10,
            "wakeCount": 1
        });
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {"agentToken": "tok-297-g1", "wakeTimes": [10], "wakeConfig": wake_cfg},
                    "group:2": {"agentToken": "tok-297-g2", "wakeTimes": [10], "wakeConfig": wake_cfg}
                }
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let _journal = Journal::open(&context).unwrap();

        let rec1 = Recorder::begin_reserved2(
            &context,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-g1"),
            &[],
        )
        .unwrap();
        rec1.wake_claim(&json!({
            "at": 10,
            "previous": {
                "wakeConfig": {"confirmedAt": 1, "infinite": false, "sleepUntil": future_iso}
            }
        }))
        .unwrap();
        rec1.end("completed", "ok").unwrap();

        let rec2 = Recorder::begin_reserved2(
            &context,
            "group:2",
            "harness",
            "atMention",
            &crate::send_outbox::token_epoch("tok-297-g2"),
            &[],
        )
        .unwrap();
        active_turns().lock().unwrap_or_else(|p| p.into_inner()).insert(rec2.id.clone());
        let _active_guard = ActiveGuard(rec2.id.clone());

        let cutoff = now() + 500;
        let startup = startup_turns(&turn_ledger::read_turns(&context).unwrap(), cutoff);
        assert!(startup.contains(&rec2.id));

        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            recovery_loop(context.clone(), Some(startup), cutoff),
        )
        .await;

        let state = context.read_social_state().unwrap();
        assert_eq!(
            state["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].as_str(),
            Some(future_iso.as_str()),
            "settled group:1 must re-arm its stranded finite sleep even while unrelated group:2 has an open startup turn"
        );
        assert!(
            state["conversations"]["group:2"]["wakeConfig"]["sleepUntil"].is_null(),
            "unrelated open startup turn group:2 must not be re-armed before settling"
        );
    }

    #[tokio::test]
    async fn ticket297_startup_rearm_scans_back_for_future_deadline() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token-297",
            "allow": {"groups": [1]},
            "harness": {"model": "fake-chat"},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}},
        });
        let future_iso = crate::sticker::iso_at(now() + 300_000);
        let wake_cfg = json!({
            "mode": "diving",
            "infinite": false,
            "sleepUntil": null,
            "triggers": {"atMention": true},
            "confirmedAt": 2,
            "lastWakeAt": 10,
            "wakeCount": 2
        });

        // Case 1: settled terminal/resumed T1 carrying future_iso followed by failed pre-submit T2 (sleepUntil: null).
        let root1 = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-startup-multihop-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root1.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root1.0.join("data/social-v2.json"),
            json!({"conversations": {"group:1": {"agentToken": "tok-297-m1", "wakeTimes": [10], "wakeConfig": wake_cfg}}}).to_string(),
        )
        .unwrap();
        let ctx1 = RuntimeContext::from_root(&root1.0).unwrap();
        let _j1 = Journal::open(&ctx1).unwrap();
        let t1 = Recorder::begin_reserved2(
            &ctx1,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-m1"),
            &[],
        )
        .unwrap();
        t1.wake_claim(&json!({
            "at": 10,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": future_iso}}
        }))
        .unwrap();
        t1.end("completed", "ok").unwrap();

        let t2 = Recorder::begin_reserved2(
            &ctx1,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-m1"),
            &[],
        )
        .unwrap();
        t2.wake_claim(&json!({
            "at": 11,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": null}}
        }))
        .unwrap();
        t2.end("failed", "pre-submit").unwrap();

        let cutoff1 = now() + 500;
        let turns1 = turn_ledger::read_turns(&ctx1).unwrap();
        let mut done1 = HashSet::new();
        assert!(rearm_startup_terminal_sleeps(&ctx1, &cfg, &turns1, cutoff1, &HashSet::new(), &mut done1));
        assert_eq!(
            ctx1.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].as_str(),
            Some(future_iso.as_str()),
            "startup terminal rearm must scan back from T2 (sleepUntil: null) to T1's still-future deadline"
        );

        // Case 2: open T2 path exercising rearm_reserved2_if_needed during reconcile_at.
        let root2 = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-open-multihop-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root2.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root2.0.join("data/social-v2.json"),
            json!({"conversations": {"group:1": {"agentToken": "tok-297-m2", "wakeTimes": [10], "wakeConfig": wake_cfg}}}).to_string(),
        )
        .unwrap();
        let ctx2 = RuntimeContext::from_root(&root2.0).unwrap();
        let j2 = Journal::open(&ctx2).unwrap();
        let open_t1 = Recorder::begin_reserved2(
            &ctx2,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-m2"),
            &[],
        )
        .unwrap();
        open_t1.wake_claim(&json!({
            "at": 10,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": future_iso}}
        }))
        .unwrap();
        open_t1.end("completed", "ok").unwrap();

        let open_t2 = Recorder::begin_reserved2(
            &ctx2,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-m2"),
            &[],
        )
        .unwrap();
        open_t2.wake_claim(&json!({
            "at": 11,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": null}}
        }))
        .unwrap();

        let cutoff2 = now() + 500;
        let turns2 = turn_ledger::read_turns(&ctx2).unwrap();
        let outbox2 = crate::send_outbox::read_records(&ctx2);
        Pass { context: &ctx2, cfg: &cfg }
            .reconcile_at(&j2, &turns2[1], &turns2, &outbox2, Some(cutoff2))
            .await;
        let turns2_after = turn_ledger::read_turns(&ctx2).unwrap();
        assert_eq!(turns2_after[1].state, State::Resumed);
        assert_eq!(
            ctx2.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].as_str(),
            Some(future_iso.as_str()),
            "open-turn rearm_reserved2_if_needed must scan back from T2 (sleepUntil: null) to T1's still-future deadline"
        );
    }

    #[tokio::test]
    async fn ticket297_transient_startup_rearm_failure_skips_slow_dsh_probe() {
        use std::io::{BufRead, Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let dsh_url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let dsh_probed = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let dsh_probed_srv = Arc::clone(&dsh_probed);
        let server = std::thread::spawn(move || {
            let mut held_streams = Vec::new();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut first_line = String::new();
                        let _ = reader.read_line(&mut first_line);
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if first_line.starts_with("POST ") {
                            let mut body = vec![0; length];
                            let _ = reader.read_exact(&mut body);
                            let reply = r#"{"type":"server-response","ok":true,"payload":{"result":null}}"#;
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                                reply.len()
                            );
                        } else {
                            dsh_probed_srv.store(true, Ordering::Relaxed);
                            held_streams.push(stream);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = json!({
            "consoleToken": "synthetic-review-token-297",
            "allow": {"groups": [1, 2]},
            "harness": {"model": "fake-chat"},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}},
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-dsh-skip-on-err-")),
            &cfg,
            &json!({"dsh": dsh_url, "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        std::fs::create_dir_all(root.0.join("user/dsh")).unwrap();
        std::fs::write(
            root.0.join("user/dsh/.credentials.yaml"),
            "secret: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
        )
        .unwrap();
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let future_iso = crate::sticker::iso_at(now() + 300_000);
        let wake_cfg = json!({
            "mode": "diving",
            "infinite": false,
            "sleepUntil": null,
            "triggers": {"atMention": true},
            "confirmedAt": 1,
            "lastWakeAt": 10,
            "wakeCount": 1
        });
        let valid_social = json!({
            "conversations": {
                "group:1": {"agentToken": "tok-297-g1", "wakeTimes": [10], "wakeConfig": wake_cfg},
                "group:2": {"agentToken": "tok-297-g2", "wakeTimes": [10], "wakeConfig": wake_cfg}
            }
        })
        .to_string();
        std::fs::write(root.0.join("data/social-v2.json"), &valid_social).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let _journal = Journal::open(&context).unwrap();

        let rec1 = Recorder::begin_reserved2(
            &context,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-g1"),
            &[],
        )
        .unwrap();
        rec1.wake_claim(&json!({
            "at": 10,
            "previous": {
                "wakeConfig": {"confirmedAt": 1, "infinite": false, "sleepUntil": future_iso}
            }
        }))
        .unwrap();
        rec1.end("completed", "ok").unwrap();

        let rec2 = Recorder::begin_reserved2(
            &context,
            "group:2",
            "dsh",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-g2"),
            &[],
        )
        .unwrap();
        rec2.attempt("rpc-297-dsh", "sess-297-dsh").unwrap();

        // Corrupt social-v2.json transiently so pass 1's startup rearm fails.
        std::fs::write(root.0.join("data/social-v2.json"), "{broken").unwrap();
        let cutoff = now() + 500;
        let startup = startup_turns(&turn_ledger::read_turns(&context).unwrap(), cutoff);
        assert!(startup.contains(&rec2.id));
        let mut state = RecoveryState { startup: Some(startup), ..Default::default() };

        let pass1 = tokio::time::timeout(
            Duration::from_millis(500),
            run_recovery_pass(&context, cutoff, &mut state),
        )
        .await;
        assert!(pass1.is_ok(), "pass 1 must finish without timing out on group:2's slow DSH probe");
        assert!(
            !state.terminal_rearm_done.contains("group:1"),
            "group:1 must remain pending in terminal_rearm_done after transient rearm failure"
        );
        assert!(
            !dsh_probed.load(Ordering::Relaxed),
            "pass 1 must skip group:2's slow DSH probe when startup rearm fails transiently"
        );

        // Restore social-v2.json and run pass 2; group:1 must restore its still-future deadline immediately.
        std::fs::write(root.0.join("data/social-v2.json"), &valid_social).unwrap();
        let _ = tokio::time::timeout(
            Duration::from_millis(300),
            run_recovery_pass(&context, cutoff, &mut state),
        )
        .await;

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();

        assert!(
            state.terminal_rearm_done.contains("group:1"),
            "pass 2 must mark group:1 done once social-v2.json recovers"
        );
        let social = context.read_social_state().unwrap();
        assert_eq!(
            social["conversations"]["group:1"]["wakeConfig"]["sleepUntil"].as_str(),
            Some(future_iso.as_str()),
            "pass 2 must restore group:1's still-future deadline immediately"
        );
    }

    #[tokio::test]
    async fn ticket297_cancel_claim_recovery_preserves_replacement_epoch_wake() {
        // 1) Replacement epoch ep2 and its queued admin wake must stay untouched when T1 (ep1) settles.
        let fx = setup_submitted_harness_turn("her-297-epoch-revoke-", "reserved2", true, None, true);
        Recorder::attach(&fx.context, &fx.turn_id, "group:1")
            .verified("cancel-requested", "harnessCancelled")
            .unwrap();
        let replacement_token = crate::social_state::ensure_or_rotate(&fx.context, "group:1", true).unwrap();
        let replacement_epoch = crate::send_outbox::token_epoch(&replacement_token);
        assert_ne!(replacement_epoch, fx.epoch);
        let queued_wake = json!([{"reason": "admin", "at": 20}]);
        crate::conversation_state::ConversationState::for_runtime(&fx.context)
            .update_existing("group:1", |conv| {
                conv.set_field("adminWakes", queued_wake.clone());
                Ok(())
            })
            .unwrap();

        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let outbox = crate::send_outbox::read_records(&fx.context);
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&fx.journal, &turns[0], &turns, &outbox).await;

        let recovered = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(recovered.state, State::Cancelled);
        assert_eq!(recovered.outcome_reason, "harnessCancelled");
        assert_eq!(
            crate::social_state::token(&fx.context, "group:1").unwrap().as_deref(),
            Some(replacement_token.as_str()),
            "recovery of expired T1 cancel-requested claim must not rotate replacement epoch ep2"
        );
        let social = fx.context.read_social_state().unwrap();
        assert_eq!(social["conversations"]["group:1"]["adminWakes"], queued_wake);

        // 2) revoke_cancel_requested on an interrupted non-harness turn also preserves replacement epoch ep2.
        let rec_dsh = Recorder::begin(&fx.context, "group:1", "dsh", "atMention", &fx.epoch, &[], None).unwrap();
        rec_dsh.verified("cancel-requested", "turnTimeout").unwrap();
        let dsh_turn = turn_ledger::read_turn(&fx.context, &rec_dsh.id).unwrap().unwrap();
        assert!(Pass { context: &fx.context, cfg: &fx.cfg }.revoke_cancel_requested(&dsh_turn));
        assert_eq!(
            crate::social_state::token(&fx.context, "group:1").unwrap().as_deref(),
            Some(replacement_token.as_str()),
            "revoke_cancel_requested must not rotate replacement epoch ep2"
        );

        // 3) Matching epoch ep1 is still rotated, and missing token stays untouched without error.
        let fx_match = setup_submitted_harness_turn("her-297-epoch-match-", "reserved2", true, None, true);
        Recorder::attach(&fx_match.context, &fx_match.turn_id, "group:1")
            .verified("cancel-requested", "harnessCancelled")
            .unwrap();
        let turns_match = turn_ledger::read_turns(&fx_match.context).unwrap();
        let outbox_match = crate::send_outbox::read_records(&fx_match.context);
        Pass { context: &fx_match.context, cfg: &fx_match.cfg }
            .reconcile(&fx_match.journal, &turns_match[0], &turns_match, &outbox_match)
            .await;
        assert_ne!(
            crate::social_state::token(&fx_match.context, "group:1").unwrap().as_deref(),
            Some("fixture-token-297"),
            "matching epoch ep1 must still be rotated"
        );
        crate::social_state::rotate_if_epoch(&fx_match.context, "group:999", std::slice::from_ref(&fx_match.epoch)).unwrap();
        assert_eq!(crate::social_state::token(&fx_match.context, "group:999").unwrap(), None);
    }

    #[test]
    fn ticket297_pause_recovery_preserves_replacement_epoch_wake() {
        let fx = setup_submitted_harness_turn("her-297-pause-epoch-", "reserved2", true, None, true);
        let replacement_token = crate::social_state::ensure_or_rotate(&fx.context, "group:1", true).unwrap();
        let replacement_epoch = crate::send_outbox::token_epoch(&replacement_token);
        assert_ne!(replacement_epoch, fx.epoch);
        let queued_wake = json!([{"reason": "admin", "at": 20}]);
        crate::conversation_state::ConversationState::for_runtime(&fx.context)
            .update_existing("group:1", |conv| {
                conv.set_field("adminWakes", queued_wake.clone());
                Ok(())
            })
            .unwrap();

        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let pause = Verdict::Pause {
            reason: "send-unresolved".into(),
            detail: "unresolved test".into(),
            rotate: true,
        };
        apply_at(&fx.context, &fx.cfg, &fx.journal, &turns[0], &pause, None);

        let paused = turn_ledger::read_turns(&fx.context).unwrap().remove(0);
        assert_eq!(paused.state, State::Paused);
        let current_token = crate::social_state::token(&fx.context, "group:1").unwrap().unwrap();
        assert_eq!(
            crate::send_outbox::token_epoch(&current_token),
            replacement_epoch,
            "pause recovery of expired T1 must preserve replacement epoch ep2"
        );
        let social = fx.context.read_social_state().unwrap();
        assert_eq!(social["conversations"]["group:1"]["adminWakes"], queued_wake);

        // Matching epoch still rotates on Verdict::Pause with rotate=true.
        let fx_match = setup_submitted_harness_turn("her-297-pause-match-", "reserved2", true, None, true);
        let turns_match = turn_ledger::read_turns(&fx_match.context).unwrap();
        apply_at(&fx_match.context, &fx_match.cfg, &fx_match.journal, &turns_match[0], &pause, None);
        assert_ne!(
            crate::social_state::token(&fx_match.context, "group:1").unwrap().as_deref(),
            Some("fixture-token-297"),
            "pause recovery with matching epoch must still rotate"
        );
    }

    #[test]
    fn ticket297_startup_rearm_skips_expired_before_admission_timeout_note() {
        let mut cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-exp-note-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-297-exp-note",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": null,
                            "lastWakeAt": 10
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        cfg = ctx.load_config().unwrap();
        let _journal = Journal::open(&ctx).unwrap();
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let rec = Recorder::begin_reserved2(
            &ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-exp-note"),
            &[],
        )
        .unwrap();
        rec.wake_claim(&json!({
            "at": 10,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": due_iso}}
        }))
        .unwrap();
        rec.verified("expired-before-admission", "turnTimeout").unwrap();
        rec.end("cancelled", "turnTimeout").unwrap();

        let turns = turn_ledger::read_turns(&ctx).unwrap();
        let cutoff = crate::turn_ledger::now_ms() + 1_000;
        let mut done = HashSet::new();
        assert!(rearm_startup_terminal_sleeps(&ctx, &cfg, &turns, cutoff, &HashSet::new(), &mut done));
        assert!(done.contains("group:1"));
        let wc = ctx.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"].clone();
        assert!(
            wc["sleepUntil"].is_null(),
            "startup rearm must skip timeout turn with expired-before-admission note even without sleepRetired, got {wc}"
        );
    }

    #[tokio::test]
    async fn ticket297_open_turn_with_expired_before_admission_cancels_without_reviving_timeout() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-open-exp-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let old_token = "tok-297-open-exp-before-revoke";
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let previous = json!({
            "wakeConfig": {
                "confirmedAt": 2,
                "infinite": false,
                "sleepUntil": due_iso,
                "lastWakeAt": 0,
                "wakeCount": 0
            },
            "lastWakeReason": ""
        });
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": old_token,
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": null,
                            "sleepRetired": true,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let cfg = context.load_config().unwrap();
        let journal = Journal::open(&context).unwrap();
        let rec = Recorder::begin_reserved2(
            &context,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch(old_token),
            &[],
        )
        .unwrap();
        rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
        rec.verified("expired-before-admission", "turnTimeout").unwrap();

        let turns = turn_ledger::read_turns(&context).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].state, State::Begun);
        assert!(turns[0].attempts.is_empty());
        let outbox = crate::send_outbox::read_records(&context);
        Pass { context: &context, cfg: &cfg }
            .reconcile(&journal, &turns[0], &turns, &outbox)
            .await;

        let ended = turn_ledger::read_turns(&context).unwrap().remove(0);
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.outcome_reason, "turnTimeout");
        let conv = context.read_social_state().unwrap()["conversations"]["group:1"].clone();
        assert!(
            conv["wakeConfig"]["sleepUntil"].is_null(),
            "open expired-before-admission timeout turn must keep sleepUntil null, got {}",
            conv["wakeConfig"]
        );
        assert_eq!(conv["wakeConfig"]["sleepRetired"], json!(true));
        assert_ne!(conv["agentToken"].as_str(), Some(old_token));
    }

    #[tokio::test]
    async fn ticket297_recovery_retires_unconsumed_expired_timeout_deadline() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1, 2]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let operator_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() + 120_000);
        let previous = json!({
            "wakeConfig": {
                "confirmedAt": 2,
                "infinite": false,
                "sleepUntil": due_iso,
                "lastWakeAt": 0,
                "wakeCount": 0
            },
            "lastWakeReason": ""
        });

        // 1. Open-turn checkpoint: expired-before-admission timeout turn still open while
        // social-v2.json still holds the unconsumed sleepUntil: due_iso and no sleepRetired.
        let open_root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-open-uncons-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(open_root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let open_token = "tok-297-open-unconsumed";
        std::fs::write(
            open_root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": open_token,
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": due_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let open_ctx = RuntimeContext::from_root(&open_root.0).unwrap();
        let open_cfg = open_ctx.load_config().unwrap();
        let open_journal = Journal::open(&open_ctx).unwrap();
        let rec = Recorder::begin_reserved2(
            &open_ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch(open_token),
            &[],
        )
        .unwrap();
        rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
        rec.verified("expired-before-admission", "turnTimeout").unwrap();

        let open_turns = turn_ledger::read_turns(&open_ctx).unwrap();
        assert_eq!(open_turns.len(), 1);
        assert_eq!(open_turns[0].state, State::Begun);
        assert!(open_turns[0].attempts.is_empty());
        let outbox = crate::send_outbox::read_records(&open_ctx);
        Pass { context: &open_ctx, cfg: &open_cfg }
            .reconcile(&open_journal, &open_turns[0], &open_turns, &outbox)
            .await;

        let ended = turn_ledger::read_turns(&open_ctx).unwrap().remove(0);
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(ended.outcome_reason, "turnTimeout");
        let open_conv = open_ctx.read_social_state().unwrap()["conversations"]["group:1"].clone();
        assert!(
            open_conv["wakeConfig"]["sleepUntil"].is_null(),
            "open expired-before-admission timeout recovery must clear unconsumed sleepUntil, got {}",
            open_conv["wakeConfig"]
        );
        assert_eq!(open_conv["wakeConfig"]["sleepRetired"], json!(true));
        let mut driver = crate::session::Driver::new(
            crate::session::scheduler_from_state(crate::wake_cfg_of(&open_cfg), &open_conv),
            1,
        );
        driver.adopt_wake_config(
            crate::session::wake_config_from_json(Some(&open_conv["wakeConfig"])),
            crate::turn_ledger::now_ms(),
        );
        assert_eq!(
            driver.sched.sleep_at, None,
            "driver adopting retired wakeConfig must not arm sleep_at"
        );

        // 2. Already-cancelled checkpoint: turn already ended cancelled/turnTimeout while
        // social-v2.json still holds unconsumed sleepUntil: due_iso (and token already rotated).
        let term_root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-term-uncons-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(term_root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            term_root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-297-term-rotated",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": due_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let term_ctx = RuntimeContext::from_root(&term_root.0).unwrap();
        let term_cfg = term_ctx.load_config().unwrap();
        let _term_journal = Journal::open(&term_ctx).unwrap();
        let term_rec = Recorder::begin_reserved2(
            &term_ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-297-term-orig"),
            &[],
        )
        .unwrap();
        term_rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
        term_rec.verified("expired-before-admission", "turnTimeout").unwrap();
        term_rec.end("cancelled", "turnTimeout").unwrap();

        let term_turns = turn_ledger::read_turns(&term_ctx).unwrap();
        let cutoff = crate::turn_ledger::now_ms() + 1_000;
        let mut done = HashSet::new();
        assert!(rearm_startup_terminal_sleeps(&term_ctx, &term_cfg, &term_turns, cutoff, &HashSet::new(), &mut done));
        assert!(done.contains("group:1"));
        let term_wc = term_ctx.read_social_state().unwrap()["conversations"]["group:1"]["wakeConfig"].clone();
        assert!(
            term_wc["sleepUntil"].is_null(),
            "startup terminal recovery must retire unconsumed expired timeout sleepUntil, got {term_wc}"
        );
        assert_eq!(term_wc["sleepRetired"], json!(true));

        // 3. Operator schedule edit preservation: newer operator /schedule sleepUntil != due_iso
        // (both same lastWakeAt/confirmedAt and newer confirmedAt) must stay unretired.
        let sched_root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-sched-pres-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(sched_root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let sched_tok_one = "tok-297-sched-one";
        let sched_tok_two = "tok-297-sched-two";
        std::fs::write(
            sched_root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": sched_tok_one,
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": operator_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    },
                    "group:2": {
                        "agentToken": sched_tok_two,
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 3,
                            "infinite": false,
                            "sleepUntil": operator_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let sched_ctx = RuntimeContext::from_root(&sched_root.0).unwrap();
        let sched_cfg = sched_ctx.load_config().unwrap();
        let sched_journal = Journal::open(&sched_ctx).unwrap();
        let rec1 = Recorder::begin_reserved2(
            &sched_ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch(sched_tok_one),
            &[],
        )
        .unwrap();
        rec1.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
        rec1.verified("expired-before-admission", "turnTimeout").unwrap();
        let rec2 = Recorder::begin_reserved2(
            &sched_ctx,
            "group:2",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch(sched_tok_two),
            &[],
        )
        .unwrap();
        rec2.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
        rec2.verified("expired-before-admission", "turnTimeout").unwrap();
        rec2.end("cancelled", "turnTimeout").unwrap();

        let sched_turns = turn_ledger::read_turns(&sched_ctx).unwrap();
        let sched_outbox = crate::send_outbox::read_records(&sched_ctx);
        Pass { context: &sched_ctx, cfg: &sched_cfg }
            .reconcile(&sched_journal, &sched_turns[0], &sched_turns, &sched_outbox)
            .await;
        let mut sched_done = HashSet::new();
        let sched_turns_after = turn_ledger::read_turns(&sched_ctx).unwrap();
        assert!(rearm_startup_terminal_sleeps(
            &sched_ctx,
            &sched_cfg,
            &sched_turns_after,
            crate::turn_ledger::now_ms() + 1_000,
            &HashSet::new(),
            &mut sched_done,
        ));
        let sched_convs = sched_ctx.read_social_state().unwrap()["conversations"].clone();
        for g in ["group:1", "group:2"] {
            assert_eq!(
                sched_convs[g]["wakeConfig"]["sleepUntil"],
                json!(operator_iso),
                "{g} operator /schedule deadline must be preserved"
            );
            assert!(
                sched_convs[g]["wakeConfig"].get("sleepRetired").is_none(),
                "{g} operator /schedule deadline must not be marked sleepRetired"
            );
        }
    }

    #[tokio::test]
    async fn ticket297_concurrent_mention_does_not_defeat_startup_timeout_retirement() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1, 2, 3]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-conc-mention-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let operator_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() + 120_000);
        let previous = json!({
            "wakeConfig": {
                "confirmedAt": 2,
                "infinite": false,
                "sleepUntil": due_iso,
                "lastWakeAt": 0,
                "wakeCount": 0
            },
            "lastWakeReason": ""
        });
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-r24-cm-1",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": due_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    },
                    "group:2": {
                        "agentToken": "tok-r24-cm-2",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": due_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    },
                    "group:3": {
                        "agentToken": "tok-r24-cm-3",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": due_iso,
                            "lastWakeAt": 10,
                            "wakeCount": 1
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        let cfg = ctx.load_config().unwrap();
        let journal = Journal::open(&ctx).unwrap();

        for (key, tok) in [
            ("group:1", "tok-r24-cm-1"),
            ("group:2", "tok-r24-cm-2"),
            ("group:3", "tok-r24-cm-3"),
        ] {
            let rec = Recorder::begin_reserved2(
                &ctx,
                key,
                "harness",
                "timeout",
                &crate::send_outbox::token_epoch(tok),
                &[],
            )
            .unwrap();
            rec.wake_claim(&json!({"at": 10, "previous": previous})).unwrap();
            rec.verified("expired-before-admission", "turnTimeout").unwrap();
            // Direct claim_reserved2_wake bumps lastWakeAt ahead of background recovery.
            crate::social_state::claim_reserved2_wake(&ctx, key, "atMention", 200, Some(tok))
                .unwrap();
        }
        // Simulate concurrent /schedule edits on group:2 (same confirmedAt) and group:3 (newer confirmedAt).
        crate::conversation_state::update_raw(&ctx, |state| {
            state["conversations"]["group:2"]["wakeConfig"]["sleepUntil"] = json!(operator_iso);
            state["conversations"]["group:3"]["wakeConfig"]["confirmedAt"] = json!(3);
            state["conversations"]["group:3"]["wakeConfig"]["sleepUntil"] = json!(operator_iso);
            Ok(())
        })
        .unwrap();

        let turns = turn_ledger::read_turns(&ctx).unwrap();
        let outbox = crate::send_outbox::read_records(&ctx);
        for turn in &turns {
            Pass { context: &ctx, cfg: &cfg }
                .reconcile(&journal, turn, &turns, &outbox)
                .await;
        }

        let convs = ctx.read_social_state().unwrap()["conversations"].clone();
        let wc1 = &convs["group:1"]["wakeConfig"];
        assert!(
            wc1["sleepUntil"].is_null(),
            "Verdict::Cancel must retire matching sleepUntil even after claim_reserved2_wake bumped lastWakeAt, got {wc1}"
        );
        assert_eq!(wc1["sleepRetired"], json!(true));
        assert_eq!(wc1["lastWakeAt"], json!(200));

        for g in ["group:2", "group:3"] {
            assert_eq!(
                convs[g]["wakeConfig"]["sleepUntil"],
                json!(operator_iso),
                "{g} newer /schedule edit must be preserved"
            );
            assert!(
                convs[g]["wakeConfig"].get("sleepRetired").is_none(),
                "{g} newer /schedule edit must not be marked sleepRetired"
            );
        }
    }

    #[test]
    fn ticket297_upgrade_legacy_cancelled_turn_timeout_does_not_revive_sleep() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1, 2]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-legacy-up-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-r24-leg-1",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": null,
                            "lastWakeAt": 10
                        }
                    },
                    "group:2": {
                        "agentToken": "tok-r24-leg-2",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": null,
                            "lastWakeAt": 10
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        let cfg = ctx.load_config().unwrap();
        let _journal = Journal::open(&ctx).unwrap();
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let claim = json!({
            "at": 10,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": due_iso}}
        });

        // Merge-base 6fdf924e legacy pre-admission cancelled timeout: no expired-before-admission or cancel-requested note.
        let rec1 = Recorder::begin_reserved2(
            &ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-r24-leg-1"),
            &[],
        )
        .unwrap();
        rec1.wake_claim(&claim).unwrap();
        rec1.end("cancelled", "turnTimeout").unwrap();

        // Control admitted-cap turn WITH cancel-requested note.
        let rec2 = Recorder::begin_reserved2(
            &ctx,
            "group:2",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-r24-leg-2"),
            &[],
        )
        .unwrap();
        rec2.wake_claim(&claim).unwrap();
        rec2.verified("cancel-requested", "turnTimeout").unwrap();
        rec2.end("cancelled", "turnTimeout").unwrap();

        let turns = turn_ledger::read_turns(&ctx).unwrap();
        let cutoff = crate::turn_ledger::now_ms() + 1_000;
        let mut done = HashSet::new();
        assert!(rearm_startup_terminal_sleeps(
            &ctx,
            &cfg,
            &turns,
            cutoff,
            &HashSet::new(),
            &mut done
        ));
        assert!(done.contains("group:1"));
        assert!(done.contains("group:2"));

        let convs = ctx.read_social_state().unwrap()["conversations"].clone();
        let wc1 = &convs["group:1"]["wakeConfig"];
        assert!(
            wc1["sleepUntil"].is_null(),
            "legacy pre-admission cancelled turnTimeout must not revive sleepUntil, got {wc1}"
        );
        let wc2 = &convs["group:2"]["wakeConfig"];
        assert!(
            wc2["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "control admitted-cap turn with cancel-requested note must still re-arm sleepUntil, got {wc2}"
        );
    }

    #[test]
    fn ticket297_admitted_cancelled_turn_timeout_without_cancel_note_still_rearms() {
        let cfg = json!({
            "consoleToken": "synthetic-review-token",
            "allow": {"groups": [1]},
            "socialV2": {"wake": {"recommendedSleepMinMs": 60_000, "recommendedSleepMaxMs": 60_000}}
        });
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-297-admitted-nocancel-")),
            &cfg,
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            root.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:1": {
                        "agentToken": "tok-r25-adm-1",
                        "wakeTimes": [10],
                        "wakeConfig": {
                            "confirmedAt": 2,
                            "infinite": false,
                            "sleepUntil": null,
                            "lastWakeAt": 10
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        let cfg = ctx.load_config().unwrap();
        let _journal = Journal::open(&ctx).unwrap();
        let due_iso = crate::sticker::iso_at(crate::turn_ledger::now_ms() - 1_000);
        let claim = json!({
            "at": 10,
            "previous": {"wakeConfig": {"confirmedAt": 2, "infinite": false, "sleepUntil": due_iso}}
        });

        // Admitted timeout turn whose cancel-requested note failed to write (pipeline.rs:2116).
        let rec = Recorder::begin_reserved2(
            &ctx,
            "group:1",
            "harness",
            "timeout",
            &crate::send_outbox::token_epoch("tok-r25-adm-1"),
            &[],
        )
        .unwrap();
        rec.wake_claim(&claim).unwrap();
        rec.attempt("rpc-r25-admitted", "sess-r25-admitted").unwrap();
        rec.accepted("rpc-r25-admitted").unwrap();
        rec.end("cancelled", "turnTimeout").unwrap();

        let turns = turn_ledger::read_turns(&ctx).unwrap();
        let cutoff = crate::turn_ledger::now_ms() + 1_000;
        let mut done = HashSet::new();
        assert!(rearm_startup_terminal_sleeps(
            &ctx,
            &cfg,
            &turns,
            cutoff,
            &HashSet::new(),
            &mut done
        ));
        assert!(done.contains("group:1"));

        let convs = ctx.read_social_state().unwrap()["conversations"].clone();
        let wc = &convs["group:1"]["wakeConfig"];
        assert!(
            wc["sleepUntil"]
                .as_str()
                .and_then(crate::wake::parse_iso_ms)
                .is_some(),
            "admitted cancelled turnTimeout without cancel-requested note must still re-arm sleepUntil, got {wc}"
        );
    }

    /// Ticket 24 second fix round (Codex 7): a revocation (or reset) voids work of the old epoch
    /// that recovery still holds: an administrator's pending `retry` of a paused turn and wakes held
    /// while that turn blocked the conversation. Re-granting access must not hand them back.
    #[test]
    fn ticket24_fix2_a_revocation_voids_a_pending_retry_and_held_wakes() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id("her-t24-recovery-")));
        for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token-abcdefghij","allow":{"groups":[1]}}"#).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), json!({"conversations":{"group:1":{"agentToken":"fixture-token-abcdefghij"}}}).to_string()).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = Journal::open(&context).unwrap();
        let (retried, held) = ("group:1|message:7".to_string(), "group:1|message:8".to_string());
        for event in [&retried, &held] {
            journal.record_received(event, "group:1", "{}", 1).unwrap();
            journal.mark_handled(std::slice::from_ref(event), 2).unwrap();
        }
        let turn = crate::turn_ledger::Recorder::begin(&context, "group:1", "dsh", "atMention", "epoch", std::slice::from_ref(&retried), None).unwrap();
        turn.unknown("send-unresolved", "synthetic").unwrap();
        crate::turn_ledger::record_held(&context, "group:1", std::slice::from_ref(&held)).unwrap();
        turn.resolved("retry").unwrap();
        // The administrator revokes the conversation and re-grants it before recovery's next pass.
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/whitelist", Some(&json!({"allow": {"groups": []}, "confirm": true})));
        assert_eq!(status, 200, "{reply}");
        let (_, recent) = crate::console::admin_request(&context, "GET", "/api/audit/recent", None);
        let id = recent["entries"][0]["id"].clone();
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/audit/undo", Some(&json!({"id": id, "confirm": true})));
        assert_eq!(status, 200, "{reply}");
        let cfg = context.load_config().unwrap();
        let pass = Pass { context: &context, cfg: &cfg };
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        pass.resolutions(&journal, &turns);
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        pass.release_held(&journal, &turns);
        let stages: Vec<Option<String>> = [&retried, &held].iter().map(|e| journal.stage_of(e).unwrap()).collect();
        let queued: Vec<String> = resume_queue().lock().unwrap().iter().map(|r| r.event_key.clone()).filter(|k| *k == retried || *k == held).collect();
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(stages[0].as_deref(), Some("handled"), "the pending retry of the revoked epoch was handed back");
        assert_eq!(stages[1].as_deref(), Some("handled"), "the wake held under the revoked epoch was handed back");
        assert!(queued.is_empty(), "work of the revoked epoch was queued for replay: {queued:?}");
    }

    fn attempt(rpc: &str) -> Value {
        json!({"k":"attempt","turn":"t1","t":11,"rpcId":rpc,"sessionId":"s1"})
    }

    #[test]
    fn a_turn_without_attempts_resumes_only_while_valid() {
        let t = turn(vec![begun()]);
        assert!(matches!(decide(&t, &SendState::None, Ok(())), Verdict::Resume(_)));
        assert!(matches!(decide(&t, &SendState::None, Err("reset".into())), Verdict::Abandon(_)));
    }

    #[test]
    fn resolve_rejects_retry_for_paused_turn_with_finalization_claim_counterexample() {
        for (verdict, detail) in [
            ("cancel-requested", "turnTimeout"),
            ("cancel-requested", "observationSleep"),
            ("completion-observed", "turn completed"),
        ] {
            let _fixture = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-resolve-")),
                &json!({"consoleToken":"synthetic-claim-token","allow":{"groups":[1]}}),
                &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
            );
            let root = _fixture.0.to_path_buf();
            std::fs::create_dir_all(root.join("user/dsh")).unwrap();
            std::fs::write(
                root.join("data/social-v2.json"),
                r#"{"conversations":{"group:1":{"agentToken":"old-token"}}}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let input = "group:1|message:9".to_string();
            let rec = Recorder::begin(
                &context,
                "group:1",
                "harness",
                "atMention",
                &crate::send_outbox::token_epoch("old-token"),
                std::slice::from_ref(&input),
                None,
            )
            .unwrap();
            rec.attempt("rpc-1", "sid").unwrap();
            rec.verified(verdict, detail).unwrap();
            let pending = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
            assert!(matches!(
                decide(&pending, &SendState::Unreadable("outbox unreadable".into()), Ok(())),
                Verdict::Pause { ref reason, rotate: true, .. } if reason == "send-unresolved"
            ));
            rec.unknown("send-unresolved", "outbox unreadable").unwrap();

            assert_eq!(
                resolve(&context, &rec.id, "retry", true, "console").unwrap_err().0,
                409,
                "confirmed retry must be rejected when finalization claim {verdict}/{detail} exists"
            );
            assert_eq!(
                resolve(&context, &rec.id, "retry", false, "console").unwrap_err().0,
                409
            );
            assert_eq!(
                crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap().state,
                State::Paused
            );

            let abandoned = resolve(&context, &rec.id, "abandon", false, "console").unwrap();
            assert_eq!(abandoned["action"], "abandon");
            let ended = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
            assert_eq!(ended.state, State::Resolved);
            assert_eq!(ended.resolution.as_deref(), Some("abandon"));
        }

        // Control: paused send-unresolved turn without a finalization claim accepts confirmed retry.
        let _fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-resolve-ctrl-")),
            &json!({"consoleToken":"synthetic-claim-token","allow":{"groups":[1]}}),
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let root = _fixture.0.to_path_buf();
        std::fs::create_dir_all(root.join("user/dsh")).unwrap();
        std::fs::write(
            root.join("data/social-v2.json"),
            r#"{"conversations":{"group:1":{"agentToken":"old-token"}}}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let rec = Recorder::begin(
            &context,
            "group:1",
            "harness",
            "atMention",
            &crate::send_outbox::token_epoch("old-token"),
            &[],
            None,
        )
        .unwrap();
        rec.attempt("rpc-1", "sid").unwrap();
        rec.unknown("send-unresolved", "outbox unreadable").unwrap();
        let retried = resolve(&context, &rec.id, "retry", true, "console").unwrap();
        assert_eq!(retried["action"], "retry");
        let ended = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
        assert_eq!(ended.state, State::Resolved);
        assert_eq!(ended.resolution.as_deref(), Some("retry"));
    }

    #[tokio::test]
    async fn owner_command_rejects_retry_for_paused_turn_with_finalization_claim() {
        use std::io::{Read, Write};
        for (verdict, detail) in [
            ("cancel-requested", "observationSleep"),
            ("completion-observed", "turn completed"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let captured_bg = std::sync::Arc::clone(&captured);
            let server = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let accept_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut accepted = 0usize;
                while accepted < 2 && std::time::Instant::now() < accept_deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            accepted += 1;
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                            let mut raw = Vec::new();
                            let mut chunk = [0u8; 4096];
                            let mut expected_total: Option<usize> = None;
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        raw.extend_from_slice(&chunk[..n]);
                                        if expected_total.is_none() {
                                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                                let headers = String::from_utf8_lossy(&raw[..pos]);
                                                let cl = headers
                                                    .lines()
                                                    .find_map(|l| {
                                                        let (k, v) = l.split_once(':')?;
                                                        k.trim().eq_ignore_ascii_case("content-length")
                                                            .then(|| v.trim().parse::<usize>().ok())
                                                            .flatten()
                                                    })
                                                    .unwrap_or(0);
                                                expected_total = Some(pos + 4 + cl);
                                            }
                                        }
                                        if let Some(total) = expected_total {
                                            if raw.len() >= total {
                                                break;
                                            }
                                        }
                                    }
                                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                                    Err(_) => break,
                                }
                            }
                            captured_bg.lock().unwrap().push(String::from_utf8_lossy(&raw).to_string());
                            let body = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            let _fixture = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-owner-cmd-")),
                &json!({"consoleToken":"synthetic-claim-token","ownerQQ":42,"allow":{"groups":[1]}}),
                &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":format!("http://127.0.0.1:{port}")}),
            );
            let root = _fixture.0.to_path_buf();
            std::fs::create_dir_all(root.join("user/dsh")).unwrap();
            std::fs::write(
                root.join("data/social-v2.json"),
                r#"{"conversations":{"group:1":{"agentToken":"old-token"}}}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let journal = crate::inbound::SharedJournal::new(Journal::open(&context).unwrap());
            let rec = Recorder::begin(
                &context,
                "group:1",
                "harness",
                "atMention",
                &crate::send_outbox::token_epoch("old-token"),
                &[],
                None,
            )
            .unwrap();
            rec.attempt("rpc-1", "sid").unwrap();
            rec.verified(verdict, detail).unwrap();
            rec.unknown("send-unresolved", "outbox unreadable").unwrap();
            let code = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap().code().to_string();

            for (idx, cmd) in [format!("重试 {code}"), format!("重试 {code} 确认")].into_iter().enumerate() {
                let ev = crate::Event {
                    post_type: "message".to_string(),
                    message_type: "private".to_string(),
                    user_id: Some(42),
                    message_id: Some(json!(idx + 1)),
                    raw_message: cmd.clone(),
                    message: json!(cmd),
                    ..Default::default()
                };
                assert!(owner_command(&context, &journal, &ev, &cmd, false).await.unwrap());
                assert_eq!(
                    crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap().state,
                    State::Paused
                );
            }
            let _ = server.join();
            {
                let replies = captured.lock().unwrap();
                assert_eq!(replies.len(), 2, "expected 2 owner rejection replies for {verdict}/{detail}");
                for raw_req in replies.iter() {
                    assert!(
                        raw_req.contains("不能重试") && raw_req.contains(&format!("放弃 {code}")),
                        "unexpected owner reply: {raw_req}"
                    );
                }
            }

            let abandon_cmd = format!("放弃 {code}");
            let abandon_ev = crate::Event {
                post_type: "message".to_string(),
                message_type: "private".to_string(),
                user_id: Some(42),
                message_id: Some(json!(3)),
                raw_message: abandon_cmd.clone(),
                message: json!(abandon_cmd),
                ..Default::default()
            };
            assert!(owner_command(&context, &journal, &abandon_ev, &abandon_cmd, false).await.unwrap());
            let ended = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
            assert_eq!(ended.state, State::Resolved);
            assert_eq!(ended.resolution.as_deref(), Some("abandon"));
            journal.drain().await;
        }
    }

    #[test]
    fn resolutions_settles_legacy_retry_with_finalization_claim_without_replay() {
        let _fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-legacy-res-")),
            &json!({"consoleToken":"synthetic-claim-token","allow":{"groups":[1]}}),
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        let root = _fixture.0.to_path_buf();
        std::fs::create_dir_all(root.join("user/dsh")).unwrap();
        std::fs::write(
            root.join("data/social-v2.json"),
            r#"{"conversations":{"group:1":{"agentToken":"epoch"}}}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = Journal::open(&context).unwrap();
        let event = "group:1|message:19".to_string();
        journal.record_received(&event, "group:1", "{}", 1).unwrap();
        journal.mark_processing(std::slice::from_ref(&event), 2).unwrap();
        journal.recover_interrupted(3).unwrap();
        assert_eq!(journal.stage_of(&event).unwrap().as_deref(), Some("interrupted"));
        let rec = Recorder::begin(
            &context,
            "group:1",
            "harness",
            "atMention",
            &crate::send_outbox::token_epoch("epoch"),
            std::slice::from_ref(&event),
            None,
        )
        .unwrap();
        rec.attempt("rpc-1", "sid").unwrap();
        rec.verified("cancel-requested", "turnTimeout").unwrap();
        rec.unknown("send-unresolved", "synthetic").unwrap();
        rec.resolved("retry").unwrap();
        let cfg = context.load_config().unwrap();
        let pass = Pass { context: &context, cfg: &cfg };
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        pass.resolutions(&journal, &turns);
        let stage = journal.stage_of(&event).unwrap();
        let updated = crate::turn_ledger::read_turn(&context, &rec.id).unwrap().unwrap();
        let queued: Vec<String> = resume_queue()
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.event_key.clone())
            .filter(|k| k == &event)
            .collect();
        drop(journal);
        assert!(updated.resolution_applied, "legacy claimed retry must persist resolution_applied");
        assert_eq!(stage.as_deref(), Some("handled"));
        assert!(queued.is_empty(), "claimed legacy retry must never enter replay queue: {queued:?}");
    }

    #[test]
    fn notify_turn_omits_retry_when_finalization_claim_present() {
        use std::io::{Read, Write};
        for has_claim in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let captured_bg = std::sync::Arc::clone(&captured);
            let server = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                            let mut raw = Vec::new();
                            let mut buf = [0u8; 4096];
                            let mut expected_total: Option<usize> = None;
                            loop {
                                match stream.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        raw.extend_from_slice(&buf[..n]);
                                        if expected_total.is_none() {
                                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                                let headers = String::from_utf8_lossy(&raw[..pos]);
                                                let cl = headers.lines().find_map(|l| {
                                                    let (k, v) = l.split_once(':')?;
                                                    k.trim().eq_ignore_ascii_case("content-length")
                                                        .then(|| v.trim().parse::<usize>().ok())
                                                        .flatten()
                                                }).unwrap_or(0);
                                                expected_total = Some(pos + 4 + cl);
                                            }
                                        }
                                        if expected_total.is_some_and(|t| raw.len() >= t) {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            *captured_bg.lock().unwrap() = String::from_utf8_lossy(&raw).to_string();
                            let body = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            let _fixture = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-notice-")),
                &json!({"consoleToken":"synthetic-claim-token","ownerQQ":42,"allow":{"groups":[1]}}),
                &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":format!("http://127.0.0.1:{port}")}),
            );
            let context = RuntimeContext::from_root(&_fixture.0).unwrap();
            let rec = Recorder::begin(&context, "group:1", "harness", "atMention", "epoch", &[], None).unwrap();
            rec.attempt("rpc-1", "sid").unwrap();
            if has_claim {
                rec.verified("cancel-requested", "turnTimeout").unwrap();
            }
            rec.unknown("send-unresolved", "outbox unreadable").unwrap();
            let cfg = context.load_config().unwrap();
            notify_turn(&context, &cfg, &rec.id, false).unwrap();
            let _ = server.join();
            let body = captured.lock().unwrap().clone();
            assert!(!body.is_empty(), "expected pause notice request for has_claim={has_claim}");
            if has_claim {
                assert!(body.contains("不可重试") && !body.contains("/ 重试"), "claimed pause notice must omit retry: {body}");
            } else {
                assert!(body.contains("/ 重试"), "unclaimed pause notice must advertise retry: {body}");
            }
        }
    }

    #[test]
    fn notify_turn_uses_neutral_wording_for_legacy_claimed_retry_resolution() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let captured_bg = std::sync::Arc::clone(&captured);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let mut expected_total: Option<usize> = None;
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    raw.extend_from_slice(&buf[..n]);
                                    if expected_total.is_none() {
                                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                            let headers = String::from_utf8_lossy(&raw[..pos]);
                                            let cl = headers.lines().find_map(|l| {
                                                let (k, v) = l.split_once(':')?;
                                                k.trim().eq_ignore_ascii_case("content-length")
                                                    .then(|| v.trim().parse::<usize>().ok())
                                                    .flatten()
                                            }).unwrap_or(0);
                                            expected_total = Some(pos + 4 + cl);
                                        }
                                    }
                                    if expected_total.is_some_and(|t| raw.len() >= t) {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        *captured_bg.lock().unwrap() = String::from_utf8_lossy(&raw).to_string();
                        let body = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let _fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-claim-res-notice-")),
            &json!({"consoleToken":"synthetic-claim-token","ownerQQ":42,"allow":{"groups":[1]}}),
            &json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":format!("http://127.0.0.1:{port}")}),
        );
        let context = RuntimeContext::from_root(&_fixture.0).unwrap();
        let rec = Recorder::begin(&context, "group:1", "harness", "atMention", "epoch", &[], None).unwrap();
        rec.attempt("rpc-1", "sid").unwrap();
        rec.verified("cancel-requested", "turnTimeout").unwrap();
        rec.unknown("send-unresolved", "outbox unreadable").unwrap();
        rec.resolved("retry").unwrap();
        let cfg = context.load_config().unwrap();
        notify_turn(&context, &cfg, &rec.id, true).unwrap();
        let _ = server.join();
        let body = captured.lock().unwrap().clone();
        assert!(body.contains("已有终态声明") && body.contains("当前版本不会重放历史重试请求"), "unexpected resolved notice: {body}");
        assert!(!body.contains("已处理：retry"), "must not claim retry succeeded: {body}");
    }

    #[test]
    fn hf136_fix1_recovery_preserves_the_first_claim_after_a_crash() {
        for (verdict, detail, expected) in [
            ("completion-observed", "turn completed", Verdict::Complete("recorded outcome preserved".into())),
            ("cancel-requested", "turnTimeout", Verdict::Cancel("turnTimeout".into())),
            ("cancel-requested", "observationSleep", Verdict::Complete("observationSleep".into())),
        ] {
            let t = turn(vec![begun(), attempt("r1"), json!({"k":"verified","turn":"t1","t":12,"verdict":verdict,"detail":detail})]);
            let actual = decide(&t, &SendState::None, Ok(()));
            if verdict == "completion-observed" {
                assert!(matches!(actual, Verdict::Complete(_)), "observed completion cannot replay: {actual:?}");
            } else {
                assert_eq!(actual, expected);
            }
            assert!(matches!(decide(&t, &SendState::Unresolved("unknown".into()), Ok(())), Verdict::Pause { .. }));
        }
    }

    #[test]
    fn gap_ledger_startup_turns_are_taken_from_records_begun_before_the_cutoff() {
        let old = turn(vec![json!({"k":"begun","turn":"old","t":10,"key":"group:1","epoch":"e1","inbound":[],"reason":"atMention"})]);
        let live = turn(vec![json!({"k":"begun","turn":"live","t":500,"key":"group:2","epoch":"e1","inbound":[],"reason":"atMention"})]);
        let set = startup_turns(&[old, live], 100);
        assert_eq!(set.into_iter().collect::<Vec<_>>(), vec!["old".to_string()]);
    }

    #[test]
    fn an_unreadable_send_ledger_pauses_as_send_unresolved_and_rotates_the_token() {
        let unreadable = SendState::Unreadable("ledger torn".into());
        let is_rotating_pause = |v: Verdict| matches!(v, Verdict::Pause { reason, rotate: true, .. } if reason == "send-unresolved");
        let t = turn(vec![begun(), attempt("r1")]);
        assert!(is_rotating_pause(decide(&t, &unreadable, Ok(()))));
        let never_sent = turn(vec![begun()]);
        assert!(is_rotating_pause(decide(&never_sent, &unreadable, Ok(()))));
    }

    #[test]
    fn cli_turns_with_an_attempt_are_paused() {
        let t = turn(vec![begun(), attempt("cli:abc")]);
        assert!(matches!(decide(&t, &SendState::None, Ok(())), Verdict::Pause { reason, .. } if reason == "cli-send-unverifiable"));
    }

    #[test]
    fn an_event_without_a_turn_is_only_provably_unexecuted_when_the_ledger_was_running() {
        let records = vec![begun()];
        assert!(ledger_covers(&records, 10), "event marked processing when the ledger already had a record");
        assert!(ledger_covers(&records, 5_000));
        assert!(!ledger_covers(&records, 9), "event interrupted before the ledger existed proves nothing");
        assert!(!ledger_covers(&[], 5_000), "no ledger at all proves nothing");
    }

    #[test]
    fn send_state_flags_unknown_and_half_finished_batches() {
        let outbox = vec![
            json!({"k":"intent","batch":"b1","key":"group:1","epoch":"e1","t":12,"messages":["a","b"]}),
            json!({"k":"attempt","batch":"b1","idx":0,"t":13}),
            json!({"k":"confirmed","batch":"b1","idx":0,"t":14}),
        ];
        let t = turn(vec![begun()]);
        let batches = turn_ledger::batches_of_turn(&t, None, &outbox);
        assert!(matches!(send_state(&batches), SendState::Unresolved(_)));
        assert_eq!(send_state(&[]), SendState::None);
    }

    #[test]
    fn historical_repair_cold_access_startup_waits_for_restore_and_keeps_the_original_cutoff() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(turn_ledger::mint_id("restore-pending-startup-")),
            &json!({"consoleToken":"fixture-console"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let legacy = context.data_dir().join("turn-ledger.jsonl");
        let marker = context.data_dir().join(crate::restore::RECOVERY_INTENT);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, b"pending").unwrap();
        let earlier = json!({"k":"begun","turn":"before","t":1,"key":"group:1","epoch":"prior","inbound":[]});
        std::fs::write(&legacy, format!("{earlier}\n")).unwrap();
        assert!(crate::restore::recovery_pending(&context));
        let (cutoff, startup) = initial_recovery(&context);
        assert!(startup.is_none() && legacy.is_file() && !context.data_dir().join("conversations.db").exists(),
            "startup migrated live files before restore recovery released them");
        std::fs::remove_file(marker).unwrap();
        let later = json!({"k":"begun","turn":"after","t":cutoff+1,"key":"group:2","epoch":"later","inbound":[]});
        std::fs::write(&legacy, format!("{earlier}\n{later}\n")).unwrap();
        let mut state = RecoveryState { startup, ..Default::default() };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(run_recovery_pass(&context, cutoff, &mut state));
        runtime.shutdown_timeout(Duration::from_secs(1));
        assert_eq!(state.startup.unwrap(), HashSet::from(["before".to_owned()]));
        assert_eq!(turn_ledger::read_turn(&context, "after").unwrap().unwrap().state, State::Begun);
        assert!(!legacy.exists());
    }

    #[test]
    fn historical_repair_migration_retry_excludes_interrupted_notice_writes() {
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(turn_ledger::mint_id("recovery-migration-")),
            &json!({"consoleToken":"fixture-console"}),
            &json!({"model":"http://127.0.0.1:2","onebot":"http://127.0.0.1:3"}),
        );
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let input = "group:1|message:7".to_string();
        let journal = Journal::open(&context).unwrap();
        journal.record_received(&input, "group:1", "{}", 1).unwrap();
        journal.mark_processing(std::slice::from_ref(&input), 2).unwrap();
        journal.recover_interrupted(3).unwrap();
        let legacy = context.data_dir().join("turn-ledger.jsonl");
        let ended = json!({"k":"ended","turn":"t1","outcome":"resumed","t":11});
        std::fs::write(&legacy, format!("{}\n{ended}\n", begun())).unwrap();
        assert_eq!(turn_ledger::read_turns(&context).unwrap()[0].state, State::Resumed);
        assert_eq!(journal.stage_of(&input).unwrap().as_deref(), Some("interrupted"));
        let other = context.clone();
        let (ready, gate_held) = std::sync::mpsc::channel();
        let (release, done) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _interaction = crate::closed_agent::lock(&other).unwrap();
            ready.send(()).unwrap();
            let _ = done.recv();
        });
        gate_held.recv().unwrap();
        let (started, startup) = initial_recovery(&context);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut state = RecoveryState { startup, ..Default::default() };
        assert!(state.startup.is_none(), "failed migration must leave startup pending");
        runtime.block_on(run_recovery_pass(&context, started, &mut state));
        drop(release);
        holder.join().unwrap();
        assert!(!context.data_dir().join("conversations.db").exists(),
            "an interrupted notice bypassed the rejected startup migration");
        assert!(legacy.is_file());
        for _ in 0..2 {
            runtime.block_on(run_recovery_pass(&context, started, &mut state));
            assert_eq!(journal.stage_of(&input).unwrap().as_deref(), Some("interrupted"));
            let live = turn_ledger::snapshot_live(&context).unwrap();
            assert_eq!(live.reported.iter().filter(|(event, _)| event == &input).count(), 1);
            assert!(!legacy.exists());
        }
        runtime.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn a_stuck_resumed_event_is_reported_once_across_restarts() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-reported-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token-abcdefghij"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let first_process = Mutex::new(HashSet::new());
        assert!(first_reported_in(&first_process, &context, "evt-1"), "the first sighting is reported");
        assert!(!first_reported_in(&first_process, &context, "evt-1"), "not twice in one process");
        assert!(!root.join("data/recovery-reported.json").exists(), "recovery-reported.json must be retired");
        // A restart: nothing remembered in memory, the same data directory.
        let second_process = Mutex::new(HashSet::new());
        assert!(!first_reported_in(&second_process, &context, "evt-1"), "not again after a restart");
        assert!(first_reported_in(&second_process, &context, "evt-2"), "another event is still reported");
        for i in 0..(turn_ledger::REPORTED_MAX + 20) {
            first_reported_in(&second_process, &context, &format!("bulk-{i}"));
        }
        let conn = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM recovery_reported", [], |r| r.get(0)).unwrap();
        assert!(count <= turn_ledger::REPORTED_MAX as i64, "the memory is bounded: {count}");
        drop(conn);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn ticket172_allow_all_when_empty_recovers_chat_and_refuses_reserved2() {
        let mut allow_empty_cfg = json!({
            "consoleToken": "synthetic-review-token-172",
            "allow": {"groups": []},
            "allowAllWhenEmpty": true,
            "deny": {"groups": [99]},
            "harness": {"model": "fake-chat"}
        });
        // An open interrupted `chat` harness turn pauses as `harness-interrupted`, never #297 auto-reconciled.
        let fx_open = setup_submitted_harness_turn("her-172-open-", "chat", false, None, false);
        let journal = Journal::open(&fx_open.context).unwrap();
        let turns = turn_ledger::read_turns(&fx_open.context).unwrap();
        let turn = turns.iter().find(|t| t.id == fx_open.turn_id).unwrap();
        Pass { context: &fx_open.context, cfg: &fx_open.cfg }.reconcile(&journal, turn, &turns, &Ok(vec![])).await;
        let paused = turn_ledger::read_turn(&fx_open.context, &fx_open.turn_id).unwrap().unwrap();
        assert_eq!(paused.state, State::Paused);
        assert_eq!(paused.pause_reason, "harness-interrupted");

        // Orphan event in allowAllWhenEmpty chat mode must recover; denied group:99 must settle handled.
        let fx_chat = setup_submitted_harness_turn("her-172-r2-chat-", "chat", false, None, true);
        std::fs::write(fx_chat.context.runtime_root().join("config/config.json"), allow_empty_cfg.to_string()).unwrap();
        let orphan_ok = "group:43|message:501-chat";
        let orphan_deny = "group:99|message:502-chat";
        for (k, conv) in [(orphan_ok, "group:43"), (orphan_deny, "group:99")] {
            fx_chat.journal.record_received(k, conv, "{}", 2).unwrap();
            fx_chat.journal.mark_processing(&[k.to_string()], 3).unwrap();
        }
        fx_chat.journal.recover_interrupted(now()).unwrap();
        let chat_turns = turn_ledger::read_turns(&fx_chat.context).unwrap();
        let path = fx_chat.context.runtime_root().join("data/mode.json");
        std::fs::write(&path, "{bad").unwrap();
        Pass { context: &fx_chat.context, cfg: &allow_empty_cfg }.orphans(&fx_chat.journal, &chat_turns);
        assert_eq!(fx_chat.journal.stage_of(orphan_ok).unwrap().as_deref(), Some("interrupted"));
        std::fs::write(&path, r#"{"mode":"chatonly"}"#).unwrap();
        Pass { context: &fx_chat.context, cfg: &allow_empty_cfg }.orphans(&fx_chat.journal, &chat_turns);
        assert_eq!(fx_chat.journal.stage_of(orphan_ok).unwrap().as_deref(), Some("received"));
        assert_eq!(fx_chat.journal.stage_of(orphan_deny).unwrap().as_deref(), Some("handled"));
        let _ = take_resumable();

        // reserved2 must still refuse allowAllWhenEmpty: true.
        let fx2 = setup_submitted_harness_turn("her-172-r2-res2-", "reserved2", true, None, true);
        let orphan_res2 = "group:44|message:503";
        fx2.journal.record_received(orphan_res2, "group:44", "{}", 2).unwrap();
        fx2.journal.mark_processing(std::slice::from_ref(&orphan_res2.to_string()), 3).unwrap();
        fx2.journal.recover_interrupted(now()).unwrap();
        let turns = turn_ledger::read_turns(&fx2.context).unwrap();
        let rec = Recorder::attach(&fx2.context, &fx2.turn_id, "group:1");
        rec.verified("unsubmitted", "retry").unwrap();
        rec.end("failed", "route unconfigured").unwrap();
        let turns2 = turn_ledger::read_turns(&fx2.context).unwrap();
        allow_empty_cfg["socialV2"] = fx2.cfg["socialV2"].clone();
        Pass { context: &fx2.context, cfg: &allow_empty_cfg }.finished(&fx2.journal, &turns2);
        Pass { context: &fx2.context, cfg: &allow_empty_cfg }.orphans(&fx2.journal, &turns);
        assert_eq!(fx2.journal.stage_of(orphan_res2).unwrap().as_deref(), Some("handled"));
        assert_eq!(fx2.journal.stage_of(&fx2.input).unwrap().as_deref(), Some("handled"));
    }

    #[tokio::test]
    async fn dsh_retired_open_dsh_turns_pause_without_rpc() {
        let fx = setup_submitted_harness_turn("her-13-open-dsh-", "chat", false, None, false);
        // Rewrite the begun record's backend to historic "dsh" with a submitted DSH attempt
        // and no DSH endpoint in dependencies.json.
        std::fs::write(
            fx.context.runtime_root().join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        {
            let conn = rusqlite::Connection::open(fx.context.runtime_root().join("data/conversations.db")).unwrap();
            conn.execute("UPDATE turn_ledger_turns SET backend='dsh', session_id='sess-historic-dsh' WHERE id=?1", [&fx.turn_id]).unwrap();
            conn.execute("UPDATE turn_ledger_attempts SET rpc_id='rpc-historic-dsh', session_id='sess-historic-dsh' WHERE turn_id=?1", [&fx.turn_id]).unwrap();
        }
        let journal = Journal::open(&fx.context).unwrap();
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        let turn = turns.iter().find(|t| t.id == fx.turn_id).unwrap();
        Pass { context: &fx.context, cfg: &fx.cfg }.reconcile(&journal, turn, &turns, &Ok(vec![])).await;
        let paused = turn_ledger::read_turn(&fx.context, &fx.turn_id).unwrap().unwrap();
        assert_eq!(paused.state, State::Paused);
        assert_ne!(
            paused.pause_reason, "dsh-unreachable",
            "retired DSH must fail closed locally without attempting DSH RPC"
        );
    }

    #[test]
    fn wave_c_orphans_validate_persisted_admission_legacy_rows_and_defer_unreadable() {
        let fx = setup_submitted_harness_turn("her-wave-c-orphans-", "chat", false, None, false);
        let close = Recorder::attach(&fx.context, &fx.turn_id, "group:1");
        close.verified("unsubmitted", "done").unwrap();
        close.end("completed", "ok").unwrap();

        let adm = crate::social_state::capture_admission(&fx.context, "group:1").unwrap();
        let reset_at = now() + 50;
        let pre_adm_key = "group:1|message:701";
        let pre_legacy_key = "group:1|message:702";
        fx.journal
            .record_received_with_admission_sync(pre_adm_key, "group:1", "{}", 10, Some(&adm))
            .unwrap();
        fx.journal
            .record_received_with_admission_sync(pre_legacy_key, "group:1", "{}", 10, None)
            .unwrap();

        // Same-mode session reset advances reset_count without changing ModeStamp.
        crate::turn_ledger::record_reset_why(&fx.context, "group:1", "manual-reset").unwrap();
        let fresh_legacy_key = "group:1|message:703";
        fx.journal
            .record_received_with_admission_sync(fresh_legacy_key, "group:1", "{}", reset_at + 100_000, None)
            .unwrap();
        fx.journal
            .mark_processing(
                &[
                    pre_adm_key.to_string(),
                    pre_legacy_key.to_string(),
                    fresh_legacy_key.to_string(),
                ],
                now(),
            )
            .unwrap();
        fx.journal.recover_interrupted(now()).unwrap();
        let _ = take_resumable();

        // Temporarily unreadable mode.json must DEFER instead of settling.
        let mode_path = fx.context.runtime_root().join("data/mode.json");
        let saved_mode = std::fs::read_to_string(&mode_path).unwrap();
        std::fs::write(&mode_path, "{invalid-json").unwrap();
        let turns = turn_ledger::read_turns(&fx.context).unwrap();
        Pass { context: &fx.context, cfg: &fx.cfg }.orphans(&fx.journal, &turns);
        for key in [pre_adm_key, fresh_legacy_key] {
            assert_eq!(fx.journal.stage_of(key).unwrap().as_deref(), Some("interrupted"));
        }

        // Restore mode.json: stale Admission & pre-reset legacy settle to "handled",
        // while post-reset legacy row without intervening reset is handed back to "received".
        std::fs::write(&mode_path, saved_mode).unwrap();
        Pass { context: &fx.context, cfg: &fx.cfg }.orphans(&fx.journal, &turns);
        assert_eq!(fx.journal.stage_of(pre_adm_key).unwrap().as_deref(), Some("handled"));
        assert_eq!(fx.journal.stage_of(pre_legacy_key).unwrap().as_deref(), Some("handled"));
        assert_eq!(fx.journal.stage_of(fresh_legacy_key).unwrap().as_deref(), Some("received"));
        let _ = take_resumable();
    }
}
