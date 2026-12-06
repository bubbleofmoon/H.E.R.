//! SnowLuma upstream health (ticket 25, AC3/AC5): "connected is not the same as receiving".
//!
//! The same state the frozen JS keeps as `snowlumaHealth` (`bridge.js` 3126-3175): when the last event packet arrived,
//! the account's online flag, the receive-chain verdict `good` (from the heartbeat payload or from `get_status`) and
//! whether the bridge has already warned about it. `snapshot` is the read-only view the administrator status shows;
//! `report` is the edge trigger (one warning when it turns degraded, one notice when it recovers).

use crate::runtime::{RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

pub const QUEUE_MAX: usize = 50;
pub const PROBE_INTERVAL_MS: u64 = 5000;
/// The published file is older than this when the live bridge is not running; the console then reports it unknown.
pub const SNAPSHOT_FRESH_MS: i64 = 60_000;
pub const HEALTH_FILE: &str = "dependency-health.json";

/// Bounded per-conversation queue: at most `cap` entries, dropping the oldest when full.
#[derive(Debug)]
pub struct BoundedQueue<T> {
    cap: usize,
    items: VecDeque<T>,
}

impl<T> BoundedQueue<T> {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), items: VecDeque::new() }
    }

    /// Append `item`; returns the oldest entry when the queue was full and had to drop it.
    pub fn push_back(&mut self, item: T) -> Option<T> {
        let dropped = if self.items.len() >= self.cap { self.items.pop_front() } else { None };
        self.items.push_back(item);
        dropped
    }

    /// Put `item` back at the head; drops the newest when over the cap.
    pub fn push_front(&mut self, item: T) -> Option<T> {
        self.items.push_front(item);
        if self.items.len() > self.cap {
            self.items.pop_back()
        } else {
            None
        }
    }

    pub fn pop_front(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn published_snapshot() -> Value {
    json!({
        "ts": wall_ms(),
        "pid": std::process::id(),
        "snowluma": snapshot_json(crate::parity_clock::now_ms()),
    })
}

/// Publish the SnowLuma health snapshot for the console process (best effort).
pub fn publish(context: &RuntimeContext) {
    if !crate::recovery_log::enabled(context) {
        return;
    }
    if let Err(error) = context.write_atomic(
        RuntimeArea::Data,
        HEALTH_FILE,
        published_snapshot().to_string().as_bytes(),
    ) {
        eprintln!("[health] 写健康快照失败：{error}");
    }
}

/// What the administrator status reports from the live bridge: the SnowLuma snapshot read from
/// `dependency-health.json`, or `unknown_json()` when no fresh snapshot from a held live owner exists.
pub fn published_status(context: &RuntimeContext) -> Value {
    let now = wall_ms();
    let Some(v) = context
        .read_optional_text(RuntimeArea::Data, HEALTH_FILE)
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return unknown_json();
    };
    if now - v.get("ts").and_then(Value::as_i64).unwrap_or(0) > SNAPSHOT_FRESH_MS {
        return unknown_json();
    }
    let owner_matches = match crate::lifecycle::OwnerGate::for_role(
        context.data_dir(),
        crate::lifecycle::OwnerRole::Live,
    )
    .probe_existing()
    {
        crate::lifecycle::OwnerProbe::Held { marker: Some(marker) } => {
            v.get("pid").and_then(Value::as_u64) == Some(u64::from(marker.identity.pid))
        }
        _ => false,
    };
    if !owner_matches {
        return unknown_json();
    }
    v.get("snowluma").cloned().unwrap_or_else(unknown_json)
}

pub fn published_status_for(context: &RuntimeContext, cfg: &Value) -> Value {
    let mut status = published_status(context);
    if status.get("gatewayKind").is_none() {
        status["gatewayKind"] = json!(crate::onebot::GatewayKind::from_config(cfg).as_str());
    }
    status
}

#[derive(Debug, Clone)]
pub struct GatewayHealth {
    pub gateway_kind: crate::onebot::GatewayKind,
    pub connected: bool,
    pub login_ok: Option<bool>,
    pub account_online: Option<bool>,
    pub good: Option<bool>,
    pub good_source: String,
    pub good_error: String,
    pub last_packet_at: i64,
    pub last_packet_kind: String,
    pub silence_warn_ms: i64,
    degraded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Steady,
    Degraded(String),
    Recovered,
}

impl GatewayHealth {
    pub fn new() -> Self {
        Self {
            gateway_kind: crate::onebot::GatewayKind::Snowluma,
            connected: false,
            login_ok: None,
            account_online: None,
            good: None,
            good_source: String::new(),
            good_error: String::new(),
            last_packet_at: 0,
            last_packet_kind: String::new(),
            silence_warn_ms: crate::settings::GATEWAY_SILENCE_WARN.integer(&Value::Null),
            degraded: false,
        }
    }

    pub fn note_connected(&mut self) {
        self.connected = true;
        self.login_ok = None;
        self.account_online = None;
        self.good = None;
        self.good_source.clear();
        self.good_error.clear();
    }

    pub fn note_disconnected(&mut self) {
        self.connected = false;
        self.login_ok = None;
        self.account_online = None;
        self.good = None;
        self.good_source.clear();
    }

    pub fn note_login(&mut self, ok: bool) {
        self.login_ok = Some(ok);
    }

    pub fn is_ready(&self, now_ms: i64) -> bool {
        let ago = (self.last_packet_at > 0).then(|| now_ms - self.last_packet_at);
        let silent = self.last_packet_at > 0 && ago.is_some_and(|a| a > self.silence_warn_ms);
        let login_confirmed = self.login_ok == Some(true) || self.account_online == Some(true);
        let login_healthy = self.login_ok != Some(false) && self.account_online != Some(false);
        let receive_healthy = self.good != Some(false) && !silent;
        self.connected && login_confirmed && login_healthy && receive_healthy
    }

    pub fn configure(&mut self, cfg: &Value) {
        self.gateway_kind = crate::onebot::GatewayKind::from_config(cfg);
        self.silence_warn_ms = crate::settings::GATEWAY_SILENCE_WARN.integer(cfg);
    }

    pub fn note_packet(&mut self, kind: &str, now_ms: i64) {
        self.last_packet_at = now_ms;
        self.last_packet_kind = kind.to_string();
    }

    pub fn note_good(&mut self, good: Option<bool>, source: &str, now_ms: i64) {
        let _ = now_ms;
        self.note_status_ok(good, source);
    }

    pub fn note_status_ok(&mut self, good: Option<bool>, source: &str) {
        match good {
            Some(good) => {
                self.good = Some(good);
                self.good_source = source.to_string();
                self.good_error.clear();
            }
            None if self.gateway_kind.is_onebot11()
                && (source == "get_status" || self.good == Some(false)) =>
            {
                self.good = None;
                self.good_source.clear();
                self.good_error.clear();
            }
            None => {
                if source == "get_status" {
                    self.good_error.clear();
                }
            }
        }
    }

    pub fn note_poll_error(&mut self, error: &str) {
        self.good_error = crate::activity::preview_chars(error, 200);
    }

    pub fn snapshot(&self, now_ms: i64) -> Value {
        let ago = (self.last_packet_at > 0).then(|| now_ms - self.last_packet_at);
        let silent = self.last_packet_at > 0 && ago.is_some_and(|a| a > self.silence_warn_ms);
        let confirmed = self.good == Some(false);
        let minutes = (ago.unwrap_or(0) as f64 / 60000.0).round() as i64;
        let hint = if confirmed {
            if self.gateway_kind.is_onebot11() {
                Some("OneBot v11 网关回报收消息链路异常（good=false），并非桥接层自身故障。请检查所配置的网关（如 NapCat / LLOneBot）运行日志与客户端连接状态。".to_string())
            } else {
                Some("网关回报收消息链路异常（good=false），其内部挂钩未能收到客户端推送造成消息断流，并非桥接层自身故障。请打开网关运行目录查看报错细节（常见如队列滞留或进程扫描超时），如有必要请更新网关组件版本。".to_string())
            }
        } else if silent {
            if self.gateway_kind.is_onebot11() {
                Some(format!(
                    "连接虽在但已有 {minutes} 分钟未收到任何事件（包括心跳包），OneBot v11 网关服务可能已卡死或退出，请检查网关运行状态与日志。"
                ))
            } else {
                Some(format!(
                    "连接虽在但已有 {minutes} 分钟未收到任何事件（包括每 30 秒的心跳包），SnowLuma 服务进程可能已卡死或退出，请直接检查 logs/snowluma-*.log。"
                ))
            }
        } else {
            None
        };
        let ready = self.is_ready(now_ms);
        json!({
            "gatewayKind": self.gateway_kind.as_str(),
            "connected": self.connected,
            "loginOk": self.login_ok,
            "ready": ready,
            "accountOnline": self.account_online,
            "good": self.good,
            "goodSource": if self.good_source.is_empty() { Value::Null } else { json!(self.good_source) },
            "goodError": if self.good_error.is_empty() { Value::Null } else { json!(self.good_error) },
            "lastPacketAgoMs": ago,
            "lastPacketKind": if self.last_packet_kind.is_empty() { Value::Null } else { json!(self.last_packet_kind) },
            "silent": silent,
            "degraded": confirmed || silent,
            "hint": hint,
        })
    }

    /// Edge trigger over the snapshot (JS `reportSnowlumaHealth`).
    pub fn report(&mut self, now_ms: i64) -> Report {
        let snap = self.snapshot(now_ms);
        let degraded = snap["degraded"].as_bool().unwrap_or(false);
        if degraded && !self.degraded {
            self.degraded = true;
            return Report::Degraded(snap["hint"].as_str().unwrap_or("").to_string());
        }
        if !degraded && self.degraded {
            self.degraded = false;
            return Report::Recovered;
        }
        Report::Steady
    }
}

fn state() -> &'static Mutex<GatewayHealth> {
    static S: OnceLock<Mutex<GatewayHealth>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(GatewayHealth::new()))
}

pub fn with<R>(f: impl FnOnce(&mut GatewayHealth) -> R) -> R {
    f(&mut state().lock().unwrap_or_else(|p| p.into_inner()))
}

pub fn snapshot_json(now_ms: i64) -> Value {
    with(|h| h.snapshot(now_ms))
}

/// What the console reports when no live bridge has published a fresh snapshot.
pub fn unknown_json() -> Value {
    json!({
        "connected": false, "loginOk": null, "ready": false, "accountOnline": null, "good": null, "goodSource": null, "goodError": null,
        "lastPacketAgoMs": null, "lastPacketKind": null, "silent": false, "degraded": false, "hint": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotfix128_fix1_health_error_masks_before_the_200_character_cut() {
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef";
        let text = format!("{}{token} trailing", "x ".repeat(95));
        let mut health = GatewayHealth::new();
            health.note_poll_error(&text);
            let snapshot = health.snapshot(1);
            let preview = snapshot["goodError"].as_str().unwrap();
        assert_eq!(preview, format!("{}*** traili", "x ".repeat(95)));
    }


    #[test]
    fn a_confirmed_bad_receive_chain_warns_once_and_recovers_once() {
        let mut h = GatewayHealth::new();
        h.connected = true;
        h.note_packet("heartbeat", 1_000);
        assert_eq!(h.report(2_000), Report::Steady);
        h.note_good(Some(false), "heartbeat", 3_000);
        assert!(matches!(h.report(4_000), Report::Degraded(hint) if hint.contains("good=false")));
        assert_eq!(h.report(5_000), Report::Steady, "no second warning while it stays bad");
        h.note_good(Some(true), "get_status", 6_000);
        assert_eq!(h.report(7_000), Report::Recovered);
        assert_eq!(h.report(8_000), Report::Steady);
    }

    #[test]
    fn silence_only_counts_past_the_configured_threshold_and_a_non_boolean_good_is_ignored() {
        let mut h = GatewayHealth::new();
        h.note_packet("message", 1_000);
        h.note_good(None, "get_status", 1);
        assert_eq!(h.snapshot(2_000)["good"], Value::Null);
        assert_eq!(h.snapshot(9 * 60_000 + 1_000)["silent"], false);
        assert_eq!(h.snapshot(11 * 60_000 + 1_000)["silent"], true);
        h.configure(&json!({"snowluma":{"silenceWarnMs":5_000}}));
        assert_eq!(h.silence_warn_ms, 60_000, "never below 60 s");
        assert_eq!(h.snapshot(62_000)["silent"], true);
        assert_eq!(h.snapshot(30_000)["silent"], false);
    }

    #[test]
    fn the_queue_holds_fifty_and_drops_the_oldest() {
        let mut q = BoundedQueue::new(QUEUE_MAX);
        for i in 0..QUEUE_MAX {
            assert_eq!(q.push_back(i), None);
        }
        assert_eq!(q.push_back(QUEUE_MAX), Some(0), "the oldest is dropped");
        assert_eq!(q.len(), QUEUE_MAX);
        assert_eq!(q.pop_front(), Some(1));
        assert_eq!(q.push_front(1), None, "a replay that failed again keeps its place");
        assert_eq!(q.pop_front(), Some(1));
    }

    #[test]
    fn onebot11_mode_snapshot_reports_gateway_kind_and_generic_hints() {
        let mut h = GatewayHealth::new();
        h.configure(&json!({"gateway": {"kind": "onebot11"}}));
        h.connected = true;
        h.note_packet("meta_event/heartbeat", 1_000);
        h.note_good(Some(false), "heartbeat", 2_000);
        let bad_snap = h.snapshot(3_000);
        assert_eq!(bad_snap["gatewayKind"], "onebot11");
        let bad_hint = bad_snap["hint"].as_str().unwrap();
        assert!(!bad_hint.contains("挂钩") && !bad_hint.contains("SnowLuma"), "{bad_hint}");
        assert!(bad_hint.contains("OneBot v11"), "{bad_hint}");

        h.note_good(Some(true), "get_status", 4_000);
        let silent_snap = h.snapshot(12 * 60_000 + 1_000);
        assert_eq!(silent_snap["silent"], true);
        let silent_hint = silent_snap["hint"].as_str().unwrap();
        assert!(!silent_hint.contains("SnowLuma") && !silent_hint.contains("logs/snowluma-"), "{silent_hint}");
        assert!(silent_hint.contains("OneBot v11"), "{silent_hint}");
    }

    #[test]
    fn onebot11_mode_omitted_good_clears_bad_state_and_error_and_recovers() {
        for source in ["get_status", "heartbeat"] {
            let mut h = GatewayHealth::new();
            h.configure(&json!({"gateway": {"kind": "onebot11"}}));
            h.connected = true;
            h.note_packet("meta_event/heartbeat", 1_000);
            h.note_good(Some(false), "heartbeat", 2_000);
            h.note_poll_error("status 1404");
            assert!(matches!(h.report(3_000), Report::Degraded(_)));

            h.note_status_ok(None, source);
            let snap = h.snapshot(4_000);
            assert_eq!(snap["good"], Value::Null, "source={source}");
            assert_eq!(snap["goodSource"], Value::Null, "source={source}");
            assert_eq!(snap["goodError"], Value::Null, "source={source}");
            assert_eq!(snap["degraded"], false, "source={source}");
            assert_eq!(h.report(4_000), Report::Recovered, "source={source}");
            assert_eq!(h.report(5_000), Report::Steady, "source={source}");
        }
    }

    #[test]
    fn t570_gateway_health_readiness_and_stale_live_lock_reconciliation() {
        let mut h = GatewayHealth::new();
        h.configure(&json!({"gateway": {"kind": "onebot11"}}));
        assert_eq!(h.snapshot(1_000)["ready"], false);

        // Connected without confirmed login/online must not claim ready yet.
        h.connected = true;
        assert_eq!(h.snapshot(1_000)["ready"], false);

        // Confirming accountOnline makes onebot11 ready; losing online or marking good=false fails ready.
        h.account_online = Some(true);
        assert_eq!(h.snapshot(2_000)["ready"], true);

        h.account_online = Some(false);
        assert_eq!(h.snapshot(2_000)["ready"], false);

        h.account_online = Some(true);
        h.note_good(Some(false), "heartbeat", 3_000);
        assert_eq!(h.snapshot(3_000)["ready"], false);

        h.note_status_ok(None, "get_status");
        assert_eq!(h.snapshot(4_000)["ready"], true);

        h.connected = false;
        assert_eq!(h.snapshot(4_000)["ready"], false);
        assert_eq!(unknown_json()["ready"], false);

        // Stale dependency-health.json with a fresh timestamp but no held live owner lock
        // must reconcile to unknown (connected=false, ready=false).
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-t570-gw-health-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token-abcdefghij","gateway":{"kind":"onebot11"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let stale_payload = json!({
            "ts": wall_ms(),
            "pid": 999_999u32,
            "snowluma": {
                "gatewayKind": "onebot11",
                "connected": true,
                "ready": true,
                "accountOnline": true,
                "good": null,
                "goodSource": null,
                "goodError": null,
                "lastPacketAgoMs": 100,
                "lastPacketKind": "meta_event/heartbeat",
                "silent": false,
                "degraded": false,
                "hint": null
            }
        });
        std::fs::write(
            root.join("data").join(HEALTH_FILE),
            stale_payload.to_string(),
        )
        .unwrap();
        let status = published_status(&context);
        assert_eq!(status["connected"], false, "unheld live lock must invalidate stale snapshot: {status}");
        assert_eq!(status["ready"], false, "unheld live lock must fail readiness: {status}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
