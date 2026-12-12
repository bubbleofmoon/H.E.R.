//! Group mute state (#46). When QQ mutes her in a group, nothing is sent there and the group
//! does not wake her until the mute ends; the owner gets one private, content-free notice per
//! mute episode and none for a lift. State lives in `data/group-mutes.json` (keys `group:<id>`)
//! under `locks/group-mutes.lock`; it never reads or writes `social-v2.json`, so it cannot create
//! conversation records. Personal and whole-group restrictions are stored apart and the effective
//! mute is derived. Reads fail open (a refused send relearns it).

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::runtime::{RuntimeArea, RuntimeContext};

const FILE: &str = "group-mutes.json";
const GATE: &str = "locks/group-mutes.lock";
const GATE_WAIT: Duration = Duration::from_secs(5);
const QUERY_DEADLINE: Duration = Duration::from_secs(3);
/// Mutes with no known end (whole-group, or learned from a refusal) are rechecked this often.
pub const RECHECK_EVERY: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mute {
    /// End in ms since the epoch; `None` when the end is unknown.
    pub until: Option<i64>,
    pub whole_group: bool,
}

fn clock(at: i64, now: i64, cfg: &Value) -> String {
    let zone = crate::local_time::configured_zone(cfg);
    let time = crate::local_time::at(at, &zone);
    if at.saturating_sub(now) < 86_400_000 {
        time.strftime("%H:%M").to_string()
    } else {
        crate::local_time::display(&time)
    }
}

impl Mute {
    /// Model-facing result of a locally refused send.
    pub fn refusal_text(&self, now: i64, cfg: &Value) -> String {
        let when = match (self.whole_group, self.until) {
            (false, Some(until)) => { let t = clock(until, now, cfg); format!("当前群内被禁言直到 {t} 为止（muted until {t}）") }
            _ => "当前群内正处于禁言状态且解禁时间未明（muted end unknown）".to_string(),
        };
        format!("你在这个群{when}，消息没有发出，也不会重发。禁言结束前不要再在这个群发消息。{}", crate::social_state::END_TURN)
    }
}

/// Effective mute of one stored entry at `now`. A personal mute ending exactly at `now` is over.
pub(crate) fn effective(entry: &Value, now: i64) -> Option<Mute> {
    let personal = entry["personalUntil"].as_i64().unwrap_or(0);
    if entry["wholeGroup"] == true { return Some(Mute { until: None, whole_group: true }); }
    if personal == -1 { return Some(Mute { until: None, whole_group: false }); }
    (personal > now).then_some(Mute { until: Some(personal), whole_group: false })
}

fn empty() -> Value { json!({"v": 1, "groups": {}}) }

/// Reader view: a missing file is empty; an unreadable or invalid file is an error (callers fail open).
fn read(context: &RuntimeContext) -> Result<Value, String> {
    match context.read_optional_text(RuntimeArea::Data, FILE) {
        Ok(None) => Ok(empty()),
        Ok(Some(text)) => serde_json::from_str::<Value>(&text).ok()
            .filter(|v| v["groups"].is_object()).ok_or_else(|| "group-mutes.json is invalid".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

fn gate(context: &RuntimeContext) -> Result<std::fs::File, String> {
    let deadline = Instant::now() + GATE_WAIT;
    loop {
        match context.open_locked_file(RuntimeArea::Data, GATE) {
            Ok(file) => return Ok(file),
            Err(error) if error == "runtime file is already locked" && Instant::now() < deadline =>
                std::thread::sleep(Duration::from_millis(5)),
            Err(error) => return Err(format!("group-mutes gate: {error}")),
        }
    }
}

pub fn active(context: &RuntimeContext, key: &str) -> Option<Mute> {
    active_at(context, key, crate::parity_clock::now_ms())
}

pub(crate) fn active_at(context: &RuntimeContext, key: &str, now: i64) -> Option<Mute> {
    if !key.starts_with("group:") { return None; }
    effective(&read(context).ok()?["groups"][key], now)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Ban notice for her own id: personal mute until this ms, or -1 when the end is unknown.
    Banned(i64),
    /// Lift notice for her own id, or a ban with zero duration.
    Lifted,
    /// QQ refused a send with result=120 and no mute is known: personal, end unknown.
    Learned,
    /// Gateway refresh. `None` = not readable, left unchanged. `seen_seq` is the entry's write
    /// counter read before the queries: a newer notice or refusal wins over this result.
    Refreshed { personal_until: Option<i64>, whole_group: Option<bool>, seen_seq: i64 },
    /// QQ's whole-group notice arrived: no state change, but every refresh that started earlier is stale.
    Invalidate,
}

/// The change a `group_ban` notice for her own id makes; `None` for an unknown `sub_type`.
pub fn change_from_notice(sub_type: &str, duration: Option<&Value>, now: i64) -> Option<Change> {
    match sub_type {
        "lift_ban" => Some(Change::Lifted),
        "ban" => {
            let seconds = duration.and_then(|d| match d {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            });
            Some(match seconds {
                Some(0) => Change::Lifted,
                Some(s) if s > 0 => Change::Banned(now.saturating_add(s.saturating_mul(1000))),
                _ => Change::Banned(-1),
            })
        }
        _ => None,
    }
}

/// Apply one change under the gate. Returns the episode revision whose owner notice this call claimed.
/// A transient read error refuses the change (`Err`); only an invalid file is replaced.
pub(crate) fn apply_at(context: &RuntimeContext, key: &str, change: Change, operator: Option<i64>, now: i64) -> Result<Option<i64>, String> {
    if !key.starts_with("group:") { return Ok(None); }
    let _gate = gate(context)?;
    let text = context.read_optional_text(RuntimeArea::Data, FILE).map_err(|e| format!("group-mutes read: {e}"))?;
    let mut store = match text {
        None => empty(),
        Some(text) => serde_json::from_str::<Value>(&text).ok().filter(|v| v["groups"].is_object()).unwrap_or_else(|| {
            crate::safe_println!("[mute] group-mutes.json is invalid; starting from an empty mute state");
            empty()
        }),
    };
    let existing = store["groups"].get(key).filter(|v| v.is_object()).cloned();
    let mut entry = existing.clone().unwrap_or_else(|| json!({"personalUntil": 0, "wholeGroup": false, "rev": 0, "noticedRev": 0, "seq": 0}));
    let before = effective(&entry, now);
    let refresh_cleared = entry["refreshCleared"] == true;
    let refresh_blind = entry["refreshBlind"] == true;
    let mut clear_flags = false;
    match change {
        Change::Banned(until) => {
            entry["personalUntil"] = json!(until);
            clear_flags = true;
        }
        Change::Lifted => {
            entry["personalUntil"] = json!(0);
            clear_flags = true;
        }
        // No state change: the write below only advances `seq`, which drops every refresh that began earlier.
        Change::Invalidate => {}
        // A refusal never shortens a known mute, but it is newer evidence than any refresh in flight:
        // it still bumps `seq` below.
        Change::Learned => {
            if before.is_none() {
                entry["personalUntil"] = json!(-1);
                if refresh_cleared {
                    entry["refreshCleared"] = json!(false);
                    entry["refreshBlind"] = json!(true);
                }
            }
        }
        Change::Refreshed { personal_until, whole_group, seen_seq } => {
            if entry["seq"].as_i64().unwrap_or(0) != seen_seq { return Ok(None); }
            let learned = entry["personalUntil"].as_i64() == Some(-1);
            let reports_mute = personal_until.is_some_and(|p| p > now) || whole_group == Some(true);
            if reports_mute {
                clear_flags = true;
            }
            if let Some(p) = personal_until {
                // A mute learned from a refusal may be a whole-group mute the member view does not
                // show; only a readable whole-group answer may clear it (no learn/clear/notice loop).
                // Once an unmuted refresh has cleared a learned mute and QQ still refused with 120,
                // keep the learned mute active until an explicit lift or mute-reporting refresh.
                if !(learned && p == 0 && (whole_group.is_none() || (refresh_blind && !reports_mute))) {
                    entry["personalUntil"] = json!(p);
                    if learned && p == 0 && whole_group == Some(false) && !refresh_blind {
                        entry["refreshCleared"] = json!(true);
                    }
                }
            }
            if let Some(w) = whole_group { entry["wholeGroup"] = json!(w); }
        }
    }
    if clear_flags {
        if let Some(obj) = entry.as_object_mut() {
            obj.remove("refreshCleared");
            obj.remove("refreshBlind");
        }
    }
    let after = effective(&entry, now);
    // Only a refresh that finds nothing may skip the write. A notice or refusal always bumps `seq`,
    // so a refresh that started before it can never land a stale answer.
    if existing.is_none() && after.is_none() && matches!(change, Change::Refreshed { .. }) { return Ok(None); }
    let mut claim = None;
    let oscillation_relearn = matches!(change, Change::Learned) && before.is_none() && refresh_cleared;
    if before.is_none() && after.is_some() && !oscillation_relearn {
        let rev = entry["rev"].as_i64().unwrap_or(0) + 1;
        entry["rev"] = json!(rev);
        entry["mutedAt"] = json!(now);
        entry["operator"] = json!(operator);
        if entry["noticedRev"].as_i64().unwrap_or(0) < rev { entry["noticedRev"] = json!(rev); claim = Some(rev); }
    } else if before.is_some() && after.is_some() && !matches!(change, Change::Invalidate) && !oscillation_relearn {
        let rev = entry["rev"].as_i64().unwrap_or(0);
        if rev > 0 && entry["noticedRev"].as_i64().unwrap_or(0) < rev {
            entry["noticedRev"] = json!(rev);
            claim = Some(rev);
        }
    }
    entry["seq"] = json!(entry["seq"].as_i64().unwrap_or(0) + 1);
    store["groups"].as_object_mut().expect("checked object").insert(key.to_string(), entry);
    let bytes = serde_json::to_vec(&store).map_err(|e| e.to_string())?;
    context.write_atomic(RuntimeArea::Data, FILE, &bytes)?;
    Ok(claim)
}

fn clear_notice_claim(context: &RuntimeContext, key: &str, rev: i64) {
    let Ok(_gate) = gate(context) else { return };
    let Ok(Some(text)) = context.read_optional_text(RuntimeArea::Data, FILE) else { return };
    let Ok(mut store) = serde_json::from_str::<Value>(&text) else { return };
    let Some(entry) = store["groups"].get_mut(key).and_then(Value::as_object_mut) else { return };
    if entry.get("rev").and_then(Value::as_i64) != Some(rev)
        || entry.get("noticedRev").and_then(Value::as_i64) != Some(rev)
    {
        return;
    }
    entry.insert("noticedRev".to_string(), json!(rev.saturating_sub(1)));
    if let Ok(bytes) = serde_json::to_vec(&store) {
        let _ = context.write_atomic(RuntimeArea::Data, FILE, &bytes);
    }
}

/// Clear oscillation markers after a confirmed group send proves the mute is over.
pub fn note_send_confirmed(context: &RuntimeContext, key: &str) {
    if !key.starts_with("group:") { return; }
    let Ok(store) = read(context) else { return };
    let Some(entry) = store["groups"].get(key).filter(|v| v.is_object()) else { return };
    if entry["refreshCleared"] != true && entry["refreshBlind"] != true {
        return;
    }
    let Ok(_gate) = gate(context) else { return };
    let Ok(Some(text)) = context.read_optional_text(RuntimeArea::Data, FILE) else { return };
    let Ok(mut store) = serde_json::from_str::<Value>(&text) else { return };
    let Some(entry) = store["groups"].get_mut(key).and_then(Value::as_object_mut) else { return };
    let changed = entry.remove("refreshCleared").is_some() | entry.remove("refreshBlind").is_some();
    if !changed { return; }
    let seq = entry.get("seq").and_then(Value::as_i64).unwrap_or(0) + 1;
    entry.insert("seq".to_string(), json!(seq));
    if let Ok(bytes) = serde_json::to_vec(&store) {
        let _ = context.write_atomic(RuntimeArea::Data, FILE, &bytes);
    }
}

fn notice_text(key: &str, mute: Mute, operator: Option<i64>, now: i64, cfg: &Value) -> String {
    let group = key.trim_start_matches("group:");
    let span = match (mute.whole_group, mute.until) {
        (true, _) => "全员禁言，结束时间未知".to_string(),
        (false, Some(until)) => format!("约 {} 分钟，到 {}", (until - now + 59_999) / 60_000, clock(until, now, cfg)),
        (false, None) => "时长未知".to_string(),
    };
    let who = operator.map(|id| format!("操作人 {id}")).unwrap_or_else(|| "操作人未知".to_string());
    format!("禁言提醒：我在群 {group} 被禁言（{span}，{who}）。禁言期间不会在这个群发消息，也不会为它唤醒。")
}

/// Apply a change; a new episode sends the one owner notice (queued, never awaited).
pub fn record(context: &RuntimeContext, cfg: &Value, key: &str, change: Change, operator: Option<i64>) {
    let now = crate::parity_clock::now_ms();
    match apply_at(context, key, change, operator, now) {
        Ok(Some(rev)) => {
            let sent = active_at(context, key, now).is_some_and(|mute| {
                crate::admin_alert::notify_notice(
                    context,
                    cfg,
                    &notice_text(key, mute, operator, now, cfg),
                    &format!("group-mute:{key}:{rev}"),
                )
            });
            if !sent {
                clear_notice_claim(context, key, rev);
                if crate::config::owner_id(cfg).is_none() {
                    mark_deferred_notice_retry(context);
                }
            }
        }
        Ok(None) => {}
        Err(error) => crate::safe_println!("[mute] {key} 禁言状态未能保存：{error}"),
    }
}

/// QQ's whole-group notice arrived for `key`: every refresh that began before it is stale and is dropped.
pub fn note_whole_group_notice(context: &RuntimeContext, key: &str) {
    if let Err(error) = apply_at(context, key, Change::Invalidate, None, crate::parity_clock::now_ms()) {
        crate::safe_println!("[mute] {key} 全员禁言通知未能使旧的刷新失效：{error}");
    }
}

/// A `group_ban` notice that names her own id.
pub fn on_self_notice(context: &RuntimeContext, cfg: &Value, key: &str, sub_type: &str, duration: Option<&Value>, operator: Option<i64>) {
    on_self_notice_at(context, cfg, key, sub_type, duration, operator, crate::parity_clock::now_ms());
}

/// A `group_ban` notice that names her own id, evaluated at arrival timestamp `now`.
pub fn on_self_notice_at(context: &RuntimeContext, cfg: &Value, key: &str, sub_type: &str, duration: Option<&Value>, operator: Option<i64>, now: i64) {
    if let Some(change) = change_from_notice(sub_type, duration, now) {
        record(context, cfg, key, change, operator);
    }
}

/// A send to `key` was refused with result=120.
pub fn learn_from_refusal(context: &RuntimeContext, key: &str) {
    if !key.starts_with("group:") { return; }
    let cfg = match context.load_config() {
        Ok(cfg) => cfg,
        Err(error) => {
            crate::safe_println!("[mute] ⚠️ 读取配置失败（{error}），{key} 拒发禁言状态先本地记录，管理员提醒待配置恢复后补发");
            json!({})
        }
    };
    record(context, &cfg, key, Change::Learned, None);
}

/// Retry sending owner mute notices for active mute episodes whose notice claim was deferred
/// (for example while `config.json` was unreadable).
pub fn flush_pending_notices(context: &RuntimeContext, cfg: &Value) {
    clear_deferred_notice_retry(context);
    let now = crate::parity_clock::now_ms();
    let Ok(store) = read(context) else { return };
    let has_pending = store["groups"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(_, entry)| {
            effective(entry, now).is_some()
                && entry["rev"].as_i64().unwrap_or(0) > entry["noticedRev"].as_i64().unwrap_or(0)
        });
    if !has_pending {
        return;
    }
    let claimed = {
        let Ok(_gate) = gate(context) else { return };
        let Ok(Some(text)) = context.read_optional_text(RuntimeArea::Data, FILE) else { return };
        let Ok(mut store) = serde_json::from_str::<Value>(&text) else { return };
        let Some(groups) = store["groups"].as_object_mut() else { return };
        let mut claimed = Vec::new();
        for (key, entry) in groups.iter_mut() {
            let Some(mute) = effective(entry, now) else { continue };
            let rev = entry["rev"].as_i64().unwrap_or(0);
            let noticed = entry["noticedRev"].as_i64().unwrap_or(0);
            if rev > 0 && noticed < rev {
                let operator = entry["operator"].as_i64().filter(|id| *id > 0);
                entry["noticedRev"] = json!(rev);
                claimed.push((key.clone(), rev, mute, operator));
            }
        }
        if claimed.is_empty() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(&store) else { return };
        if context.write_atomic(RuntimeArea::Data, FILE, &bytes).is_err() {
            return;
        }
        claimed
    };
    for (key, rev, mute, operator) in claimed {
        let sent = crate::admin_alert::notify_notice(
            context,
            cfg,
            &notice_text(&key, mute, operator, now, cfg),
            &format!("group-mute:{key}:{rev}"),
        );
        if !sent {
            clear_notice_claim(context, &key, rev);
        }
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value { Value::Number(n) => n.as_i64(), Value::String(s) => s.trim().parse().ok(), _ => None }
}

fn ok_data(envelope: Option<&Value>) -> Option<&Value> {
    let v = envelope?;
    (v["status"] == "ok" && v["retcode"].as_i64() == Some(0)).then(|| &v["data"])
}

/// Read `get_group_member_info` (self) and `get_group_info` replies. Group owners and admins are
/// exempt from a whole-group mute; an unreadable role counts as not exempt.
pub(crate) fn parse_refresh(member: Option<&Value>, info: Option<&Value>, now: i64) -> (Option<i64>, Option<bool>) {
    let member = ok_data(member);
    let personal = member.and_then(|d| integer(&d["shut_up_timestamp"]))
        .map(|ts| { let ms = ts.saturating_mul(1000); if ms > now { ms } else { 0 } });
    let exempt = matches!(member.and_then(|d| d["role"].as_str()), Some("owner" | "admin"));
    let whole = ok_data(info).and_then(|d| integer(&d["group_all_shut"])).map(|v| v != 0 && !exempt);
    (personal, whole)
}

pub(crate) fn seq_of(context: &RuntimeContext, key: &str) -> i64 {
    read(context).ok().and_then(|s| s["groups"][key]["seq"].as_i64()).unwrap_or(0)
}

/// Groups whose mute has no known end.
pub fn unknown_end_groups(context: &RuntimeContext, now: i64) -> Vec<i64> {
    let Ok(store) = read(context) else { return Vec::new() };
    store["groups"].as_object().into_iter().flatten()
        .filter(|(_, e)| effective(e, now).is_some_and(|m| m.until.is_none()))
        .filter_map(|(k, _)| k.strip_prefix("group:")?.parse().ok()).collect()
}

/// A `group_ban` notice with `user_id` 0 (QQ's whole-group mute or lift). The ingress `Event`
/// refuses id 0, so only this narrow parse accepts it; every other present identity must be valid.
/// Returns the group and the (lenient) operator.
pub fn whole_group_notice(raw: &str) -> Option<(i64, Option<i64>)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v["post_type"] != "notice" || v["notice_type"] != "group_ban" { return None; }
    if crate::protocol_integer(&v["user_id"]) != Some(0) { return None; }
    for field in ["self_id", "sender_id", "target_id"] {
        if let Some(x) = v.get(field) { crate::protocol_integer(x).filter(|id| *id > 0)?; }
    }
    let group = crate::protocol_integer(&v["group_id"]).filter(|id| *id > 0)?;
    Some((group, crate::protocol_integer(&v["operator_id"]).filter(|id| *id > 0)))
}

struct PendingBatch {
    context: RuntimeContext,
    http_base: String,
    token: String,
    self_id: i64,
    discover_chat_groups: bool,
    groups: Vec<(i64, Option<i64>)>,
}

static REFRESHING: AtomicBool = AtomicBool::new(false);
/// Queued refresh batches keyed by runtime root, carrying each caller's latest endpoint/token.
/// Leaf mutex (never held across I/O or any other lock).
static PENDING: Mutex<Vec<PendingBatch>> = Mutex::new(Vec::new());
/// Runtime roots whose connect-time `chat` group discovery could not read `config.json`.
/// Leaf mutex (never held across I/O or any other lock).
static CONNECT_DISCOVERY_RETRY: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());
/// Runtime roots with deferred owner mute notices (for example recorded while `config.json` was unreadable).
/// Leaf mutex (never held across I/O or any other lock).
static DEFERRED_NOTICE_RETRY: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

fn mark_deferred_notice_retry(context: &RuntimeContext) {
    let target = context.runtime_root().to_path_buf();
    let mut roots = DEFERRED_NOTICE_RETRY.lock().unwrap_or_else(|p| p.into_inner());
    if !roots.iter().any(|existing| existing == &target) {
        roots.push(target);
    }
}

fn clear_deferred_notice_retry(context: &RuntimeContext) {
    let target = context.runtime_root();
    let mut roots = DEFERRED_NOTICE_RETRY.lock().unwrap_or_else(|p| p.into_inner());
    roots.retain(|existing| existing.as_path() != target);
}

/// Returns true if an earlier mute update deferred its owner notice because config had no readable owner.
pub fn has_deferred_notice_retry(context: &RuntimeContext) -> bool {
    let target = context.runtime_root();
    DEFERRED_NOTICE_RETRY
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|existing| existing.as_path() == target)
}

fn mark_connect_discovery_retry(context: &RuntimeContext) {
    let target = context.runtime_root().to_path_buf();
    let mut roots = CONNECT_DISCOVERY_RETRY.lock().unwrap_or_else(|p| p.into_inner());
    if !roots.iter().any(|existing| existing == &target) {
        roots.push(target);
    }
}

/// Returns true once if an earlier connect-time `chat` group discovery failed because `config.json`
/// was unreadable, clearing the retry marker only when `consume` is true.
pub fn needs_connect_discovery_retry(context: &RuntimeContext, consume: bool) -> bool {
    let target = context.runtime_root();
    let mut roots = CONNECT_DISCOVERY_RETRY.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(pos) = roots.iter().position(|existing| existing.as_path() == target) {
        if consume {
            roots.remove(pos);
        }
        true
    } else {
        false
    }
}

/// Clears `REFRESHING` when the worker stops, including by panic.
struct Running;
impl Drop for Running {
    fn drop(&mut self) { REFRESHING.store(false, Ordering::SeqCst); }
}

fn enqueue_refresh(
    context: RuntimeContext,
    http_base: String,
    token: String,
    self_id: i64,
    discover_chat_groups: bool,
    groups: Vec<(i64, Option<i64>)>,
) {
    if self_id <= 0 || (!discover_chat_groups && groups.is_empty()) { return; }
    {
        let mut pending = PENDING.lock().unwrap_or_else(|p| p.into_inner());
        let target_root = context.runtime_root().to_path_buf();
        if let Some(batch) = pending.iter_mut().find(|b| b.context.runtime_root() == target_root.as_path()) {
            batch.context = context;
            batch.http_base = http_base;
            batch.token = token;
            batch.self_id = self_id;
            batch.discover_chat_groups |= discover_chat_groups;
            for (gid, operator) in groups {
                match batch.groups.iter_mut().find(|(g, _)| *g == gid) {
                    Some(slot) => { if operator.is_some() { slot.1 = operator; } }
                    None => batch.groups.push((gid, operator)),
                }
            }
        } else {
            pending.push(PendingBatch {
                context,
                http_base,
                token,
                self_id,
                discover_chat_groups,
                groups,
            });
        }
    }
    if REFRESHING.swap(true, Ordering::SeqCst) { return; }
    let worker = move || {
        let mut running = Some(Running);
        loop {
            let batches = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|p| p.into_inner()));
            if batches.is_empty() {
                drop(running.take());
                // A request queued after the take but before the release would otherwise wait for the next trigger.
                if PENDING.lock().unwrap_or_else(|p| p.into_inner()).is_empty() || REFRESHING.swap(true, Ordering::SeqCst) { break; }
                running = Some(Running);
                continue;
            }
            for batch in batches {
                refresh_batch(&batch);
            }
        }
    };
    if std::thread::Builder::new().name("mute-refresh".into()).spawn(worker).is_err() {
        REFRESHING.store(false, Ordering::SeqCst);
    }
}

/// Queue a gateway refresh of these groups on one background worker. Requests made while a worker
/// runs are picked up with the caller's latest endpoint and token.
pub fn spawn_refresh(context: RuntimeContext, http_base: String, token: String, self_id: i64, groups: Vec<(i64, Option<i64>)>) {
    enqueue_refresh(context, http_base, token, self_id, false, groups);
}

/// Queue a connect-time gateway refresh that discovers joined groups via `get_group_list` for
/// `chat` mode when `allow.groups` is empty and `allowAllWhenEmpty` is enabled.
pub fn spawn_connect_refresh_all(context: RuntimeContext, http_base: String, token: String, self_id: i64) {
    enqueue_refresh(context, http_base, token, self_id, true, Vec::new());
}

fn refresh_batch(batch: &PendingBatch) {
    let Ok(ob) = crate::onebot::OneBot::try_new_url(&batch.http_base, batch.token.clone()) else { return };
    let loaded_cfg = batch.context.load_config();
    let cfg_readable = loaded_cfg.is_ok();
    if let Err(error) = &loaded_cfg {
        crate::safe_println!(
            "[mute] ⚠️ 读取配置失败（{error}），禁言刷新继续更新已知群的本地状态，管理员提醒待配置恢复后补发"
        );
        if batch.discover_chat_groups {
            mark_connect_discovery_retry(&batch.context);
        }
    }
    let cfg = loaded_cfg.unwrap_or_else(|_| json!({}));
    let mut groups = batch.groups.clone();
    if cfg_readable
        && batch.discover_chat_groups
        && crate::social_state::mode_checked(&batch.context) == Ok(crate::config::Mode::ChatOnly)
    {
        let list_reply = ob
            .request_with_deadline("get_group_list", json!({}), Instant::now() + QUERY_DEADLINE)
            .ok();
        if let Some(data) = ok_data(list_reply.as_ref()) {
            let items = match data {
                Value::Array(a) => a.as_slice(),
                other => other.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]),
            };
            for item in items {
                let Some(gid) = item.get("group_id").and_then(crate::protocol_integer).filter(|id| *id > 0) else {
                    continue;
                };
                let key = format!("group:{gid}");
                if !crate::chat::allowed_in_mode(&cfg, crate::config::Mode::ChatOnly, &key) {
                    continue;
                }
                if !groups.iter().any(|(existing, _)| *existing == gid) {
                    groups.push((gid, None));
                }
            }
        }
    }
    for (gid, operator) in groups {
        let key = format!("group:{gid}");
        let seen_seq = seq_of(&batch.context, &key);
        let member = ob.request_with_deadline("get_group_member_info",
            json!({"group_id": gid, "user_id": batch.self_id, "no_cache": true}), Instant::now() + QUERY_DEADLINE).ok();
        let info = ob.request_with_deadline("get_group_info",
            json!({"group_id": gid, "no_cache": true}), Instant::now() + QUERY_DEADLINE).ok();
        let (personal_until, whole_group) = parse_refresh(member.as_ref(), info.as_ref(), crate::parity_clock::now_ms());
        if personal_until.is_none() && whole_group.is_none() { continue; }
        record(&batch.context, &cfg, &key, Change::Refreshed { personal_until, whole_group, seen_seq }, operator);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const NOW: i64 = 1_000_000_000;

    /// Removes the temporary runtime root when the test ends, including on an assertion failure.
    struct TempRoot(
        std::path::PathBuf,
        crate::admin_alert::LimiterResetGuard,
    );

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(tag: &str) -> (TempRoot, RuntimeContext) {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id(tag)),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#,
        )
        .unwrap();
        fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (TempRoot(root, crate::admin_alert::LimiterResetGuard::new()), context)
    }

    /// The parsed `group-mutes.json`, or `Null` when it is missing or invalid.
    fn store(root: &TempRoot) -> Value {
        fs::read(root.0.join("data/group-mutes.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    #[test]
    fn a_mute_ending_exactly_now_is_lifted() {
        assert_eq!(effective(&json!({"personalUntil": 1000}), 1000), None);
        assert_eq!(
            effective(&json!({"personalUntil": 1000}), 999),
            Some(Mute { until: Some(1000), whole_group: false })
        );
    }

    #[test]
    fn unknown_end_and_whole_group_mutes_stay_active() {
        assert_eq!(
            effective(&json!({"personalUntil": -1}), NOW),
            Some(Mute { until: None, whole_group: false })
        );
        assert_eq!(
            effective(&json!({"personalUntil": 0, "wholeGroup": true}), NOW),
            Some(Mute { until: None, whole_group: true })
        );
    }

    #[test]
    fn a_ban_starts_one_episode_and_claims_one_notice() {
        let (root, ctx) = fixture("mute-episode");
        let key = "group:1";
        let until = NOW + 60_000;
        assert_eq!(apply_at(&ctx, key, Change::Banned(until), Some(1001), NOW), Ok(Some(1)));
        assert_eq!(active_at(&ctx, key, NOW), Some(Mute { until: Some(until), whole_group: false }));
        // An extension inside the same episode claims no notice.
        assert_eq!(apply_at(&ctx, key, Change::Banned(until + 60_000), Some(1001), NOW), Ok(None));
        // A lift ends the episode.
        assert_eq!(apply_at(&ctx, key, Change::Lifted, None, NOW), Ok(None));
        assert_eq!(active_at(&ctx, key, NOW), None);
        // A ban after the lift is a new episode with its own notice.
        assert_eq!(apply_at(&ctx, key, Change::Banned(until), Some(1001), NOW), Ok(Some(2)));
        assert_eq!(store(&root)["groups"][key]["rev"], json!(2));
    }

    #[test]
    fn a_lift_keeps_an_ongoing_whole_group_mute() {
        let (_root, ctx) = fixture("mute-whole");
        let key = "group:1";
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: None, whole_group: Some(true), seen_seq: seen }, None, NOW),
            Ok(Some(1))
        );
        assert_eq!(apply_at(&ctx, key, Change::Lifted, None, NOW), Ok(None));
        assert_eq!(active_at(&ctx, key, NOW), Some(Mute { until: None, whole_group: true }));
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: None, whole_group: Some(false), seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW), None);
    }

    #[test]
    fn a_refresh_that_raced_a_newer_notice_is_dropped() {
        let (_root, ctx) = fixture("mute-race");
        let key = "group:1";
        let seen = seq_of(&ctx, key);
        assert_eq!(apply_at(&ctx, key, Change::Banned(NOW + 60_000), Some(1001), NOW), Ok(Some(1)));
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: Some(0), whole_group: None, seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert!(active_at(&ctx, key, NOW).is_some(), "the older refresh did not clear the newer ban");

        let key = "group:2";
        let seen = seq_of(&ctx, key);
        assert_eq!(apply_at(&ctx, key, Change::Lifted, None, NOW), Ok(None));
        assert_eq!(seq_of(&ctx, key), 1);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: Some(NOW + 60_000), whole_group: None, seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW), None, "the older refresh did not add a mute");
    }

    #[test]
    fn writes_leave_social_state_alone_and_unmuted_groups_unrecorded() {
        let (root, ctx) = fixture("mute-social");
        let social = root.0.join("data/social-v2.json");
        let before = fs::read(&social).unwrap();
        assert_eq!(apply_at(&ctx, "group:1", Change::Banned(NOW + 60_000), Some(1001), NOW), Ok(Some(1)));
        assert_eq!(store(&root)["groups"]["group:1"]["personalUntil"], json!(NOW + 60_000));
        assert_eq!(fs::read(&social).unwrap(), before, "social-v2.json is byte-identical");
        let seen = seq_of(&ctx, "group:2");
        assert_eq!(
            apply_at(&ctx, "group:2", Change::Refreshed { personal_until: Some(0), whole_group: Some(false), seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert!(store(&root)["groups"].get("group:2").is_none(), "an unmuted group with no entry is not recorded");
    }

    #[test]
    fn learning_never_shortens_a_known_mute() {
        let (_root, ctx) = fixture("mute-learn");
        let key = "group:1";
        let until = NOW + 60_000;
        assert_eq!(apply_at(&ctx, key, Change::Banned(until), Some(1001), NOW), Ok(Some(1)));
        assert_eq!(apply_at(&ctx, key, Change::Learned, None, NOW), Ok(None));
        assert_eq!(active_at(&ctx, key, NOW).unwrap().until, Some(until));
    }

    #[test]
    fn a_refresh_keeps_a_learned_mute_until_the_whole_group_state_is_read() {
        let (_root, ctx) = fixture("mute-learned-refresh");
        let key = "group:1";
        assert_eq!(apply_at(&ctx, key, Change::Learned, None, NOW), Ok(Some(1)));
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: Some(0), whole_group: None, seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW), Some(Mute { until: None, whole_group: false }));
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: Some(0), whole_group: Some(false), seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW), None);
    }

    #[test]
    fn a_refusal_while_muted_still_beats_an_older_refresh() {
        let (_root, ctx) = fixture("mute-refusal-race");
        let key = "group:1";
        assert_eq!(apply_at(&ctx, key, Change::Banned(NOW + 60_000), Some(1001), NOW), Ok(Some(1)));
        let seen = seq_of(&ctx, key);
        // A send refused with result=120 arrives after the refresh began and confirms the mute.
        assert_eq!(apply_at(&ctx, key, Change::Learned, None, NOW), Ok(None));
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: Some(0), whole_group: Some(false), seen_seq: seen }, None, NOW),
            Ok(None)
        );
        assert!(active_at(&ctx, key, NOW).is_some(), "the older refresh did not clear the mute the refusal confirmed");
    }

    #[test]
    fn a_whole_group_notice_invalidates_an_older_refresh() {
        let (_root, ctx) = fixture("mute-invalidate");
        let key = "group:1";
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: None, whole_group: Some(true), seen_seq: seen }, None, NOW),
            Ok(Some(1))
        );
        // A refresh starts, then the whole-group notice arrives; the refresh's answer predates it.
        let stale = seq_of(&ctx, key);
        assert_eq!(apply_at(&ctx, key, Change::Invalidate, None, NOW), Ok(None));
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: None, whole_group: Some(false), seen_seq: stale }, None, NOW),
            Ok(None)
        );
        assert!(active_at(&ctx, key, NOW).is_some(), "the older refresh did not clear the mute");
        // With no entry at all the notice still leaves a mark that drops an older answer.
        let key = "group:2";
        let stale = seq_of(&ctx, key);
        assert_eq!(apply_at(&ctx, key, Change::Invalidate, None, NOW), Ok(None));
        assert_eq!(seq_of(&ctx, key), stale + 1, "the notice advanced the write counter");
        assert_eq!(
            apply_at(&ctx, key, Change::Refreshed { personal_until: None, whole_group: Some(true), seen_seq: stale }, None, NOW),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW), None, "the stale answer was dropped");
    }

    #[test]
    fn apply_refuses_on_a_transient_read_error() {
        let (root, ctx) = fixture("mute-read-error");
        let path = root.0.join("data/group-mutes.json");
        fs::create_dir_all(&path).unwrap();
        assert!(apply_at(&ctx, "group:1", Change::Banned(NOW + 60_000), Some(1001), NOW).is_err());
        assert!(path.is_dir(), "the unreadable state is kept, not replaced");
    }

    #[test]
    fn whole_group_notice_is_narrow() {
        let valid = r#"{"post_type":"notice","notice_type":"group_ban","user_id":0,"group_id":420042,"self_id":7001,"operator_id":1001}"#;
        assert_eq!(whole_group_notice(valid), Some((420042, Some(1001))));
        let bad_operator = r#"{"post_type":"notice","notice_type":"group_ban","user_id":0,"group_id":420042,"self_id":7001,"operator_id":"x"}"#;
        assert_eq!(whole_group_notice(bad_operator), Some((420042, None)));
        for bad in [
            r#"{"post_type":"notice","notice_type":"group_ban","user_id":5,"group_id":420042}"#,
            r#"{"post_type":"notice","notice_type":"group_ban","user_id":0,"group_id":420042,"self_id":"oops"}"#,
            r#"{"post_type":"notice","notice_type":"group_ban","user_id":0,"group_id":0}"#,
            r#"{"post_type":"notice","notice_type":"group_upload","user_id":0,"group_id":420042}"#,
        ] {
            assert_eq!(whole_group_notice(bad), None, "{bad}");
        }
    }

    #[test]
    fn notice_changes_follow_duration() {
        assert_eq!(change_from_notice("ban", Some(&json!(600)), NOW), Some(Change::Banned(NOW + 600_000)));
        assert_eq!(change_from_notice("ban", Some(&json!("600")), NOW), Some(Change::Banned(NOW + 600_000)));
        assert_eq!(change_from_notice("ban", Some(&json!(0)), NOW), Some(Change::Lifted));
        assert_eq!(change_from_notice("ban", None, NOW), Some(Change::Banned(-1)));
        assert_eq!(change_from_notice("ban", Some(&json!(-5)), NOW), Some(Change::Banned(-1)));
        assert_eq!(change_from_notice("lift_ban", None, NOW), Some(Change::Lifted));
        assert_eq!(change_from_notice("set_admin", None, NOW), None);
    }

    #[test]
    fn parse_refresh_reads_seconds_role_and_all_shut() {
        let now = 1_000_000;
        let ok = |data: Value| json!({"status": "ok", "retcode": 0, "data": data});
        let member = |ts: Value, role: &str| ok(json!({"shut_up_timestamp": ts, "role": role}));
        let all_shut = |v: i64| ok(json!({"group_all_shut": v}));

        assert_eq!(parse_refresh(Some(&member(json!(2000), "member")), None, now), (Some(2_000_000), None));
        assert_eq!(parse_refresh(Some(&member(json!("2000"), "member")), None, now).0, Some(2_000_000));
        assert_eq!(parse_refresh(Some(&member(json!(500), "member")), None, now).0, Some(0));
        assert_eq!(
            parse_refresh(Some(&member(json!(1000), "member")), None, now).0,
            Some(0),
            "a mute ending exactly now is over"
        );
        assert_eq!(
            parse_refresh(Some(&ok(json!({"role": "member"}))), None, now).0,
            None,
            "a missing shut_up_timestamp is unknown"
        );
        assert_eq!(parse_refresh(Some(&json!({"status": "failed", "retcode": 1200})), None, now), (None, None));
        assert_eq!(parse_refresh(None, Some(&json!({"status": "failed", "retcode": 1200})), now), (None, None));

        assert_eq!(parse_refresh(Some(&member(json!(0), "member")), Some(&all_shut(-1)), now), (Some(0), Some(true)));
        assert_eq!(parse_refresh(Some(&member(json!(0), "admin")), Some(&all_shut(-1)), now).1, Some(false));
        assert_eq!(parse_refresh(Some(&member(json!(0), "owner")), Some(&all_shut(-1)), now).1, Some(false));
        assert_eq!(parse_refresh(Some(&member(json!(0), "member")), Some(&all_shut(0)), now).1, Some(false));
        assert_eq!(
            parse_refresh(Some(&ok(json!({"shut_up_timestamp": 0}))), Some(&all_shut(-1)), now).1,
            Some(true),
            "an unreadable role is not exempt"
        );
    }

    #[test]
    fn refusal_text_names_the_end_and_ends_the_turn() {
        let timed = Mute { until: Some(NOW + 600_000), whole_group: false };
        let text = timed.refusal_text(NOW, &json!({"time":{"zone":"Asia/Shanghai"}}));
        assert!(
            text.contains("muted until")
                && text.contains(crate::social_state::END_TURN),
            "{text}"
        );
        let open_ended = Mute { until: None, whole_group: true };
        let text = open_ended.refusal_text(NOW, &json!({}));
        assert!(
            text.contains("end unknown") && text.contains(crate::social_state::END_TURN),
            "{text}"
        );
    }

    #[test]
    fn t113_learned_mute_oscillation_stops_re_notifying_and_stops_clearing() {
        let (_root, ctx) = fixture("t113-oscillation");
        let key = "group:11301";
        // Cycle 1: refusal teaches mute and claims the single owner notice.
        assert_eq!(apply_at(&ctx, key, Change::Learned, None, NOW), Ok(Some(1)));
        assert_eq!(
            active_at(&ctx, key, NOW),
            Some(Mute { until: None, whole_group: false })
        );
        // First 10-minute unmuted refresh clears the initial learned mute.
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(
                &ctx,
                key,
                Change::Refreshed {
                    personal_until: Some(0),
                    whole_group: Some(false),
                    seen_seq: seen,
                },
                None,
                NOW + 600_000,
            ),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW + 600_000), None);

        // Cycle 2: QQ still refuses with result=120 right after the unmuted refresh.
        // It must re-learn the mute without claiming a second owner notice.
        assert_eq!(
            apply_at(&ctx, key, Change::Learned, None, NOW + 600_001),
            Ok(None),
            "re-learning after an unmuted refresh without an intervening send must not re-notify"
        );
        assert_eq!(
            active_at(&ctx, key, NOW + 600_001),
            Some(Mute { until: None, whole_group: false })
        );

        // Subsequent unmuted refreshes must stop clearing the oscillating learned mute.
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(
                &ctx,
                key,
                Change::Refreshed {
                    personal_until: Some(0),
                    whole_group: Some(false),
                    seen_seq: seen,
                },
                None,
                NOW + 1_200_000,
            ),
            Ok(None)
        );
        assert_eq!(
            active_at(&ctx, key, NOW + 1_200_000),
            Some(Mute { until: None, whole_group: false }),
            "unmuted refresh must not clear an oscillating result-120 mute again"
        );

        // Explicit lift ends the episode; a later refusal is a genuinely new episode.
        assert_eq!(
            apply_at(&ctx, key, Change::Lifted, None, NOW + 1_200_001),
            Ok(None)
        );
        assert_eq!(active_at(&ctx, key, NOW + 1_200_001), None);
        assert_eq!(
            apply_at(&ctx, key, Change::Learned, None, NOW + 1_200_002),
            Ok(Some(2)),
            "after an explicit lift, a later refusal starts a fresh episode"
        );
    }

    #[test]
    fn t113_record_rolls_back_noticed_rev_when_notify_notice_returns_false() {
        let (root, ctx) = fixture("t113-noticed-rev");
        let key = "group:11302";
        // Missing ownerQQ causes admin_alert::notify_notice to return false without sending.
        let cfg_no_owner = json!({});
        record(
            &ctx,
            &cfg_no_owner,
            key,
            Change::Banned(crate::parity_clock::now_ms() + 60_000),
            Some(1001),
        );
        let entry = store(&root)["groups"][key].clone();
        assert_eq!(entry["rev"], json!(1));
        assert_eq!(
            entry["noticedRev"],
            json!(0),
            "noticedRev must roll back when notify_notice returns false: {entry}"
        );
    }

    #[test]
    fn t113_spawn_refresh_queued_batch_uses_fresh_healed_credentials() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Condvar, Mutex as StdMutex};

        let (root, ctx) = fixture("t113-heal-refresh");
        let gate = Arc::new((StdMutex::new(false), Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));

        // Server A: stale endpoint/token, blocks the worker inside the first refresh batch.
        let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_a = format!("http://127.0.0.1:{}", listener_a.local_addr().unwrap().port());
        let gate_a = gate.clone();
        let entered_a = entered.clone();
        let server_a = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener_a.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                entered_a.store(true, Ordering::SeqCst);
                let (lock, cv) = &*gate_a;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
                let body = r#"{"status":"failed","retcode":401}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        // Server B: healed endpoint/token, expects Authorization: Bearer healed-token-113.
        let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_b = format!("http://127.0.0.1:{}", listener_b.local_addr().unwrap().port());
        let seen_healed_auth = Arc::new(AtomicBool::new(false));
        let seen_b = seen_healed_auth.clone();
        let until_s = (crate::parity_clock::now_ms() / 1000) + 600;
        let server_b = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener_b.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.to_ascii_lowercase().contains("authorization: bearer healed-token-113") {
                    seen_b.store(true, Ordering::SeqCst);
                }
                let body = if req.contains("get_group_member_info") {
                    json!({"status":"ok","retcode":0,"data":{"shut_up_timestamp":until_s,"role":"member"}}).to_string()
                } else {
                    json!({"status":"ok","retcode":0,"data":{"group_all_shut":0}}).to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        spawn_refresh(ctx.clone(), base_a, "stale-token".into(), 9001, vec![(1131, None)]);
        let wait_enter = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::SeqCst) && Instant::now() < wait_enter {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(entered.load(Ordering::SeqCst), "worker never started batch A");

        // Queue batch B while the worker is still running batch A with stale credentials.
        spawn_refresh(ctx.clone(), base_b, "healed-token-113".into(), 9001, vec![(1132, None)]);

        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        server_a.join().unwrap();

        let wait_done = Instant::now() + Duration::from_secs(5);
        while active(&ctx, "group:1132").is_none() && Instant::now() < wait_done {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            active(&ctx, "group:1132").is_some(),
            "queued batch did not learn mute via healed credentials; store={}",
            store(&root)
        );
        assert!(
            seen_healed_auth.load(Ordering::SeqCst),
            "queued batch did not carry healed Authorization header"
        );
        server_b.join().unwrap();
    }

    #[test]
    fn t113_note_send_confirmed_resets_oscillation_state_for_future_episode() {
        let (_root, ctx) = fixture("t113-confirmed-reset");
        let key = "group:11303";
        assert_eq!(apply_at(&ctx, key, Change::Learned, None, NOW), Ok(Some(1)));
        let seen = seq_of(&ctx, key);
        assert_eq!(
            apply_at(
                &ctx,
                key,
                Change::Refreshed {
                    personal_until: Some(0),
                    whole_group: Some(false),
                    seen_seq: seen,
                },
                None,
                NOW + 600_000,
            ),
            Ok(None)
        );
        // A real send succeeds after the refresh cleared the learned mute.
        note_send_confirmed(&ctx, key);
        // A later refusal is genuinely a new episode and claims a new owner notice.
        assert_eq!(
            apply_at(&ctx, key, Change::Learned, None, NOW + 700_000),
            Ok(Some(2))
        );
    }

    #[test]
    fn t113_spawn_connect_refresh_all_discovers_chat_groups_and_respects_deny() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let (root, _ctx) = fixture("t113-chat-discover");
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(
            root.0.join("config/config.json"),
            json!({
                "consoleToken": "synthetic-review-token-abcdefghij",
                "allow": {"groups": []},
                "deny": {"groups": [1139]},
                "allowAllWhenEmpty": true
            })
            .to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let until_s = (crate::parity_clock::now_ms() / 1000) + 600;
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("get_group_list") {
                    json!({"status":"ok","retcode":0,"data":[{"group_id":1138},{"group_id":1139}]}).to_string()
                } else if req.contains("get_group_member_info") {
                    assert!(req.contains("1138") && !req.contains("1139"), "denied group must not be queried: {req}");
                    json!({"status":"ok","retcode":0,"data":{"shut_up_timestamp":until_s,"role":"member"}}).to_string()
                } else {
                    json!({"status":"ok","retcode":0,"data":{"group_all_shut":0}}).to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        spawn_connect_refresh_all(ctx.clone(), base, "tok".into(), 9001);
        let wait_done = Instant::now() + Duration::from_secs(5);
        while active(&ctx, "group:1138").is_none() && Instant::now() < wait_done {
            std::thread::sleep(Duration::from_millis(15));
        }
        server.join().unwrap();
        assert!(active(&ctx, "group:1138").is_some());
        assert!(active(&ctx, "group:1139").is_none());
    }

    #[test]
    fn t198_spawn_refresh_updates_mute_state_when_config_unreadable() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let (root, ctx) = fixture("t198-refresh-unreadable");
        let until_s = (crate::parity_clock::now_ms() / 1000) + 600;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("get_group_member_info") {
                    json!({"status":"ok","retcode":0,"data":{"shut_up_timestamp":until_s,"role":"member"}}).to_string()
                } else {
                    json!({"status":"ok","retcode":0,"data":{"group_all_shut":0}}).to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        // Break config.json before refresh runs.
        fs::write(root.0.join("config/config.json"), "{ unreadable").unwrap();
        spawn_refresh(ctx.clone(), base, "tok".into(), 9001, vec![(1981, None)]);
        let wait_done = Instant::now() + Duration::from_secs(2);
        while active(&ctx, "group:1981").is_none() && Instant::now() < wait_done {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            active(&ctx, "group:1981").is_some(),
            "spawn_refresh must still record mute state when config.json is unreadable; store={}",
            store(&root)
        );
        server.join().unwrap();
    }

    #[test]
    fn t198_learn_from_refusal_records_mute_when_config_unreadable() {
        let (root, ctx) = fixture("t198-refusal-unreadable");
        fs::write(root.0.join("config/config.json"), "{ unreadable").unwrap();
        learn_from_refusal(&ctx, "group:1982");
        assert!(
            active(&ctx, "group:1982").is_some(),
            "learn_from_refusal must record mute state even when config.json is unreadable"
        );
        assert!(has_deferred_notice_retry(&ctx));
    }

    #[test]
    fn t198_flush_pending_notices_delivers_deferred_owner_notice_on_recovery() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let (root, _ctx) = fixture("t198-flush-deferred");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec = received.clone();
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            rec.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let body = r#"{"status":"ok","retcode":0,"data":{"message_id":1}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });

        let saved_cfg = json!({
            "consoleToken": "synthetic-review-token-abcdefghij",
            "ownerQQ": 8808,
            "onebotHttp": base
        });
        fs::write(
            root.0.join("dependencies.json"),
            json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":base}).to_string(),
        )
        .unwrap();
        let ctx = RuntimeContext::from_root(&root.0).unwrap();
        // Record mute while config.json is unreadable -> noticedRev stays 0 < rev 1.
        fs::write(root.0.join("config/config.json"), "{ unreadable").unwrap();
        learn_from_refusal(&ctx, "group:1983");
        assert_eq!(store(&root)["groups"]["group:1983"]["rev"], json!(1));
        assert_eq!(store(&root)["groups"]["group:1983"]["noticedRev"], json!(0));
        assert!(has_deferred_notice_retry(&ctx));

        // Restore config.json and flush deferred notices.
        fs::write(root.0.join("config/config.json"), saved_cfg.to_string()).unwrap();
        crate::admin_alert::flush_outbox_for_test();
        flush_pending_notices(&ctx, &saved_cfg);
        let deadline = Instant::now() + Duration::from_secs(5);
        while received.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            received.lock().unwrap().iter().any(|r| r.contains("1983")),
            "expected deferred owner notice for group:1983"
        );
        server.join().unwrap();
        let notice_done = Instant::now() + Duration::from_secs(2);
        while has_deferred_notice_retry(&ctx) && Instant::now() < notice_done {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!has_deferred_notice_retry(&ctx));
        assert_eq!(store(&root)["groups"]["group:1983"]["noticedRev"], json!(1));
    }
}
