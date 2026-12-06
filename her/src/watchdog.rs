//! Ticket 27: the Rust watchdog (replaces `memory/gray-watchdog.mjs`).
//!
//! One tick = observe, [`decide`], [`apply`]. The decision is a pure function of what was observed, so every branch of
//! the frozen Node watchdog's table is tested here without processes. Rules kept from the Node watchdog: an explicit,
//! valid configuration is required before anything is started; the console is started only when its port is free and
//! never stopped when another program holds it; two consecutive bad heartbeats are needed before a hung live owner is
//! stopped; a second live instance is never started while the first is not proven gone. New rules: the persistent
//! desired state (`lifecycle::effective`) decides what may run, so a stop or rollback is never undone here; the live
//! owner is the holder of the OS owner lock (never a lock age or a deleted file); an owner is stopped only after its
//! recorded identity is re-verified against the OS; and every unknown observation (unreadable desired state, lock,
//! marker, process or heartbeat) leaves everything as it is and reports it.
#![allow(dead_code)]

use crate::lifecycle::{Effective, KillOutcome, Liveness, OwnerMarker, OwnerProbe, ProcessIdentity};
use serde_json::Value;

/// A heartbeat older than this is stale (Node watchdog: 90 s).
pub const HEARTBEAT_FRESH_MS: i64 = 90_000;
/// Consecutive bad heartbeats before a living owner is stopped and restarted.
pub const STALE_LIMIT: u32 = 2;
/// Minimum elapsed time between consecutive stale-heartbeat counts for a verified live owner,
/// so a host stall / sleep wake does not trigger two ticks before the 15 s heartbeat timer runs.
pub const STALE_RECHECK_GRACE: std::time::Duration = std::time::Duration::from_secs(20);
/// How long [`apply`] waits for a stopped owner to release its lock.
pub const RELEASE_POLLS: u32 = 20;
pub const RELEASE_POLL_MS: u64 = 250;

/// What the configuration asks the watchdog to keep running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTarget {
    pub groups: Vec<String>,
    /// Keep the console (MCP tools depend on it).
    pub console: bool,
    pub console_port: u16,
}

/// An explicit array of distinct canonical conversation keys, in launch order. An empty array asks for no live owner.
pub(crate) fn rollout_groups(value: &Value) -> Result<Vec<String>, &'static str> {
    let groups = value.as_array().ok_or("rustGroups must be an explicit array")?;
    let mut seen = std::collections::HashSet::with_capacity(groups.len());
    let mut list = Vec::with_capacity(groups.len());
    for group in groups {
        let text = group.as_str().filter(|s| !s.trim().is_empty()).ok_or("rustGroups must hold non-empty strings")?;
        if !seen.insert(text) {
            return Err("rustGroups must not repeat a group");
        }
        crate::runtime::validate_canonical_live_group(text)?;
        list.push(text.to_string());
    }
    Ok(list)
}

/// The watchdog config gate requires an explicit `backends.mcpRustBridge` boolean, an explicit
/// `rollout.rustGroups` array of canonical keys and a valid `consolePort` (default 3100).
pub fn live_target_from_config(cfg: &Value) -> Result<LiveTarget, String> {
    let console = cfg
        .get("backends")
        .and_then(|b| b.get("mcpRustBridge"))
        .and_then(Value::as_bool)
        .ok_or("mcpRustBridge must be explicit")?;
    let groups = rollout_groups(&cfg["rollout"]["rustGroups"])?;
    let port = match cfg.get("consolePort") {
        None | Some(Value::Null) => 3100,
        Some(value) => value
            .as_f64()
            .filter(|p| p.fract() == 0.0 && (1.0..=65535.0).contains(p))
            .map(|p| p as u16)
            .ok_or("consolePort is invalid")?,
    };
    Ok(LiveTarget { groups, console, console_port: port })
}

/// #186: where `rollout.rustGroups` (the conversations a live owner is started to serve, `--live-groups`) and the
/// inbound gate (`social_state::inbound_admitted`: listed in an allow list and not denied) disagree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeGaps {
    /// Served but refused by the inbound gate: their events are dropped before the journal.
    pub not_allowed: Vec<String>,
    /// Admitted but not served, while the rollout is on (`rollout.enabled` is not `false`): nobody answers them.
    pub not_served: Vec<String>,
}

impl ScopeGaps {
    /// One operator-facing line per kind of gap; empty when both lists agree.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.not_allowed.is_empty() {
            lines.push(format!(
                "rollout.rustGroups serves {} but the allow/deny lists refuse them: their messages are dropped",
                self.not_allowed.join(",")
            ));
        }
        if !self.not_served.is_empty() {
            lines.push(format!(
                "the allow lists admit {} but rollout.rustGroups does not serve them: nobody answers them",
                self.not_served.join(",")
            ));
        }
        lines
    }
}

/// #186: compare `rollout.rustGroups` with the allow/deny lists of `cfg`. No `rollout.rustGroups` array means no
/// rollout to compare (the watchdog refuses that configuration on its own).
pub fn rollout_scope_gaps(cfg: &Value) -> ScopeGaps {
    let Some(entries) = cfg.pointer("/rollout/rustGroups").and_then(Value::as_array) else {
        return ScopeGaps::default();
    };
    let served: Vec<String> = entries
        .iter()
        .filter_map(Value::as_str)
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    let mut not_allowed: Vec<String> = Vec::new();
    for key in &served {
        if !crate::social_state::inbound_admitted(cfg, key) && !not_allowed.contains(key) {
            not_allowed.push(key.clone());
        }
    }
    let mut not_served: Vec<String> = Vec::new();
    if cfg.pointer("/rollout/enabled").and_then(Value::as_bool) != Some(false) {
        for kind in ["group", "private"] {
            for id in crate::social_state::admitted_ids(cfg, kind) {
                let key = format!("{kind}:{id}");
                if !served.contains(&key) && !not_served.contains(&key) {
                    not_served.push(key);
                }
            }
        }
    }
    ScopeGaps { not_allowed, not_served }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleProbe {
    Absent,
    /// Listening, and the listener is this installation's console.
    Managed { pid: u32 },
    /// Listening, but by another program: never stopped.
    Foreign { pid: u32 },
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heartbeat {
    Fresh { live: bool, groups: Vec<String> },
    /// The live bridge initialized and is retrying its OneBot gateway connection.
    WaitingForGateway { live: bool, groups: Vec<String> },
    Stale { age_ms: i64 },
    /// No heartbeat file: the owner has not written one.
    Missing,
    /// A heartbeat file that is not a heartbeat (the owner wrote garbage).
    Invalid,
    /// A heartbeat file written by another PID or before the current owner acquired its gate.
    WrongOwner,
    /// The file exists but could not be read: says nothing about the owner.
    Unknown(String),
}

fn parse_ts_ms(raw: Option<&Value>) -> Option<i64> {
    let raw = raw?;
    if let Some(ts) = raw.as_i64() {
        return Some(ts);
    }
    raw.as_f64().filter(|ts| ts.is_finite()).map(|ts| ts as i64)
}

/// Classify the result of reading `rust-heartbeat-live.json` (`{ts, pid, live, groups, ...}`).
pub fn read_heartbeat(read: std::io::Result<Vec<u8>>, now_ms: i64) -> Heartbeat {
    read_heartbeat_for_owner(read, None, now_ms)
}

/// Classify `rust-heartbeat-live.json`, requiring ownership by `marker` when provided.
pub fn read_heartbeat_for_owner(
    read: std::io::Result<Vec<u8>>,
    marker: Option<&OwnerMarker>,
    now_ms: i64,
) -> Heartbeat {
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Heartbeat::Missing,
        Err(error) => return Heartbeat::Unknown(format!("heartbeat is unreadable: {}", error.kind())),
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else { return Heartbeat::Invalid };
    let Some(ts) = parse_ts_ms(value.get("ts")) else { return Heartbeat::Invalid };
    if let Some(marker) = marker {
        let pid_matches =
            value.get("pid").and_then(Value::as_u64) == Some(u64::from(marker.identity.pid));
        let ts_matches = value.get("ts").is_some_and(|raw| {
            raw.as_i64().map_or_else(
                || raw.as_f64().is_some_and(|v| v.is_finite() && v >= marker.acquired_at as f64),
                |v| v >= marker.acquired_at,
            )
        });
        if !pid_matches || !ts_matches {
            return Heartbeat::WrongOwner;
        }
    }
    let age_ms = now_ms - ts;
    if age_ms >= HEARTBEAT_FRESH_MS {
        return Heartbeat::Stale { age_ms };
    }
    let live = value.get("live").and_then(Value::as_bool) == Some(true);
    let groups = value
        .get("groups")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|g| g.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let state = match value.get("state") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Heartbeat::Invalid,
    };
    let gateway_connected = match value.get("gatewayConnected") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Heartbeat::Invalid,
    };
    match (state, gateway_connected) {
        (None | Some("ready"), None | Some(true)) => Heartbeat::Fresh { live, groups },
        (Some("waiting-for-gateway"), None | Some(false)) | (None, Some(false)) => {
            Heartbeat::WaitingForGateway { live, groups }
        }
        _ => Heartbeat::Invalid,
    }
}

/// The live owner as seen through its OS lock, its marker and the OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveObservation {
    Free,
    /// The lock is held and the marker names a process; `liveness` is that process checked against the OS.
    Held { marker: OwnerMarker, liveness: Liveness },
    /// The lock is held but the marker cannot be read.
    HeldUnidentified,
    Unknown(String),
}

/// Combine an owner-lock probe with an identity check of the marker it names.
pub fn observe_live(probe: OwnerProbe, check: impl FnOnce(&ProcessIdentity) -> Liveness) -> LiveObservation {
    match probe {
        OwnerProbe::Free { .. } => LiveObservation::Free,
        OwnerProbe::Unknown(reason) => LiveObservation::Unknown(reason),
        OwnerProbe::Held { marker: None } => LiveObservation::HeldUnidentified,
        OwnerProbe::Held { marker: Some(marker) } => {
            let liveness = check(&marker.identity);
            LiveObservation::Held { marker, liveness }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub desired: Effective,
    pub target: Result<LiveTarget, String>,
    pub console: ConsoleProbe,
    pub live: LiveObservation,
    pub heartbeat: Heartbeat,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchState {
    pub stale_count: u32,
    /// A heartbeat history belongs to one exact process, including PID start time and executable.
    pub stale_owner: Option<ProcessIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    StartConsole { port: u16 },
    StopConsole { pid: u32 },
    StartLive { groups: Vec<String> },
    /// Stop exactly this owner (identity re-verified first); start a new one with `restart` once its lock is free.
    StopLive { identity: ProcessIdentity, restart: Option<Vec<String>> },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decision {
    pub actions: Vec<Action>,
    pub state: WatchState,
    pub notes: Vec<String>,
    /// For the administrator (ticket 25's alert limiter dedups them when wired).
    pub alerts: Vec<String>,
    /// The tick could not do what the configuration asks (Node watchdog: exit code 1).
    pub failed: bool,
}

impl Decision {
    fn fail(&mut self, note: impl Into<String>) {
        self.failed = true;
        self.notes.push(note.into());
    }

    fn alert(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.notes.push(text.clone());
        self.alerts.push(text);
        self.failed = true;
    }
}

fn same_groups(left: &[String], right: &[String]) -> bool {
    let mut a = left.to_vec();
    let mut b = right.to_vec();
    a.sort();
    b.sort();
    a == b
}

pub fn decide(obs: &Observation, previous: &WatchState) -> Decision {
    let mut d = Decision { state: previous.clone(), ..Decision::default() };
    match &obs.live {
        LiveObservation::Held { marker, .. } if d.state.stale_owner.as_ref() != Some(&marker.identity) => {
            d.state.stale_owner = Some(marker.identity.clone());
            d.state.stale_count = 0;
        }
        LiveObservation::Free => d.state = WatchState::default(),
        _ => {}
    }
    let target = match &obs.target {
        Ok(target) => target,
        Err(reason) => {
            d.fail(format!("configuration is missing or invalid ({reason}); no process is started or stopped"));
            return d;
        }
    };
    let wants = match &obs.desired {
        Effective::Unknown(reason) => {
            d.alert(format!("desired state is unknown ({reason}); the watchdog starts and stops nothing"));
            return d;
        }
        Effective::Act { wants, .. } => *wants,
    };

    // ---- console ----
    if !wants.console {
        if let ConsoleProbe::Managed { pid } = &obs.console {
            d.actions.push(Action::StopConsole { pid: *pid });
        }
    } else if target.console {
        match &obs.console {
            ConsoleProbe::Managed { .. } => {}
            ConsoleProbe::Absent => {
                d.notes.push(format!("console {} is not listening; starting it", target.console_port));
                d.actions.push(Action::StartConsole { port: target.console_port });
            }
            ConsoleProbe::Foreign { pid } => {
                d.fail(format!("console port {} is held by unmanaged process {pid}; it is not stopped", target.console_port))
            }
            ConsoleProbe::Unknown(reason) => {
                d.fail(format!("console listener state is unknown ({reason}); nothing is started or stopped"))
            }
        }
    }

    // ---- live owner ----
    let want_live = wants.live && !target.groups.is_empty();
    match (&obs.live, want_live) {
        (LiveObservation::Unknown(reason), _) => {
            d.fail(format!("live owner state is unknown ({reason}); no instance is started or stopped"));
        }
        (LiveObservation::HeldUnidentified, _) => {
            d.alert("the live owner lock is held but its owner cannot be identified; no takeover");
        }
        (LiveObservation::Held { liveness, .. }, _) if *liveness != Liveness::Matches => {
            d.alert(format!(
                "the live owner lock is held but its recorded owner is not verified ({liveness:?}); nothing is stopped"
            ));
        }
        (LiveObservation::Free, false) => {
            d.state.stale_count = 0;
        }
        (LiveObservation::Free, true) => {
            d.state.stale_count = 0;
            d.notes.push(format!("no live owner; starting one for {}", target.groups.join(",")));
            d.actions.push(Action::StartLive { groups: target.groups.clone() });
        }
        (LiveObservation::Held { marker, .. }, false) => {
            d.state.stale_count = 0;
            d.notes.push(format!("a live owner (pid {}) runs although none is wanted; stopping it", marker.identity.pid));
            d.actions.push(Action::StopLive { identity: marker.identity.clone(), restart: None });
        }
        (LiveObservation::Held { marker, .. }, true) => {
            let serving = marker.groups.clone().unwrap_or_default();
            if !same_groups(&serving, &target.groups) {
                d.state.stale_count = 0;
                d.notes.push(format!(
                    "live owner serves {} but the target is {}; reconciling",
                    serving.join(","),
                    target.groups.join(",")
                ));
                d.actions.push(Action::StopLive {
                    identity: marker.identity.clone(),
                    restart: Some(target.groups.clone()),
                });
                return d;
            }
            match &obs.heartbeat {
                Heartbeat::Fresh { live: true, groups }
                | Heartbeat::WaitingForGateway { live: true, groups }
                    if same_groups(groups, &target.groups) =>
                {
                    d.state.stale_count = 0;
                }
                Heartbeat::Unknown(reason) => {
                    d.fail(format!("heartbeat is unknown ({reason}); the owner is left running"));
                }
                bad => {
                    d.state.stale_count = d.state.stale_count.saturating_add(1);
                    d.notes.push(format!(
                        "live owner pid {} runs but its heartbeat is bad ({bad:?}), {} in a row",
                        marker.identity.pid, d.state.stale_count
                    ));
                    if d.state.stale_count >= STALE_LIMIT {
                        d.state.stale_count = 0;
                        d.actions.push(Action::StopLive {
                            identity: marker.identity.clone(),
                            restart: Some(target.groups.clone()),
                        });
                    }
                }
            }
        }
    }
    d
}

pub fn decide_with_stall_grace(
    obs: &Observation,
    previous: &WatchState,
    last_stale_elapsed: Option<std::time::Duration>,
) -> Decision {
    if previous.stale_count == 1
        && last_stale_elapsed.is_some_and(|elapsed| elapsed < STALE_RECHECK_GRACE)
        && matches!(&obs.heartbeat, Heartbeat::Stale { .. })
        && matches!(
            &obs.live,
            LiveObservation::Held { marker, liveness: Liveness::Matches }
                if previous.stale_owner.as_ref() == Some(&marker.identity)
        )
    {
        let mut hold = obs.clone();
        if let LiveObservation::Held { marker, .. } = &obs.live {
            if let Ok(target) = &obs.target {
                let serving = marker.groups.clone().unwrap_or_default();
                if matches!(obs.desired, Effective::Act { wants, .. } if wants.live && !target.groups.is_empty())
                    && same_groups(&serving, &target.groups)
                {
                    hold.heartbeat = Heartbeat::Fresh {
                        live: true,
                        groups: serving,
                    };
                    let mut decision = decide(&hold, previous);
                    decision.state = previous.clone();
                    decision.notes.push(format!(
                        "live owner pid {} heartbeat is stale within {}s stall grace; waiting for heartbeat refresh",
                        marker.identity.pid,
                        STALE_RECHECK_GRACE.as_secs()
                    ));
                    return decision;
                }
            }
        }
    }
    decide(obs, previous)
}

/// The side effects of a tick. The real implementation probes the owner lock, kills through
/// [`crate::lifecycle::kill_verified`] and spawns hidden children; tests use a fake.
pub trait Effects {
    fn kill_verified(&mut self, identity: &ProcessIdentity, restart: Option<&[String]>) -> KillOutcome;
    fn probe_live(&mut self) -> OwnerProbe;
    fn start_live(&mut self, groups: &[String]) -> Result<(), String>;
    fn start_console(&mut self, port: u16) -> Result<(), String>;
    fn stop_console(&mut self, pid: u32) -> Result<(), String>;
    fn wait_ms(&mut self, ms: u64);
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Applied {
    pub notes: Vec<String>,
    pub alerts: Vec<String>,
    pub failed: bool,
}

impl Applied {
    fn alert(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.notes.push(text.clone());
        self.alerts.push(text);
        self.failed = true;
    }
}

/// Carry out a decision. A stop is followed by a start only after the old owner's lock is observed free.
pub fn apply(decision: &Decision, fx: &mut dyn Effects) -> Applied {
    let mut out = Applied { notes: Vec::new(), alerts: Vec::new(), failed: decision.failed };
    for action in &decision.actions {
        match action {
            Action::StartConsole { port } => match fx.start_console(*port) {
                Ok(()) => out.notes.push(format!("console {port} started")),
                Err(error) => out.alert(format!("console {port} could not be started: {error}")),
            },
            Action::StopConsole { pid } => match fx.stop_console(*pid) {
                Ok(()) => out.notes.push(format!("console pid {pid} stopped")),
                Err(error) => out.alert(format!("console pid {pid} could not be stopped: {error}")),
            },
            Action::StartLive { groups } => start_live(groups, fx, &mut out),
            Action::StopLive { identity, restart } => {
                match fx.kill_verified(identity, restart.as_deref()) {
                    KillOutcome::Killed | KillOutcome::Gone => {}
                    KillOutcome::Refused(reason) => {
                        out.alert(format!("live owner pid {} was not stopped: {reason}", identity.pid));
                        continue;
                    }
                    KillOutcome::Unknown(reason) => {
                        out.alert(format!("live owner pid {} could not be stopped: {reason}", identity.pid));
                        continue;
                    }
                }
                let mut released = false;
                for _ in 0..RELEASE_POLLS {
                    match fx.probe_live() {
                        OwnerProbe::Free { .. } => {
                            released = true;
                            break;
                        }
                        OwnerProbe::Held { .. } | OwnerProbe::Unknown(_) => fx.wait_ms(RELEASE_POLL_MS),
                    }
                }
                if !released {
                    out.alert(format!(
                        "the stopped live owner pid {} still holds (or may hold) its lock; no second instance is started",
                        identity.pid
                    ));
                    continue;
                }
                out.notes.push(format!("live owner pid {} stopped", identity.pid));
                if let Some(groups) = restart {
                    start_live(groups, fx, &mut out);
                }
            }
        }
    }
    out
}

fn start_live(groups: &[String], fx: &mut dyn Effects, out: &mut Applied) {
    match fx.start_live(groups) {
        Ok(()) => out.notes.push(format!("live owner started for {}", groups.join(","))),
        Err(error) => out.alert(format!("live owner could not be started: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{DesiredState, Wants};
    use serde_json::json;

    fn running() -> Effective {
        Effective::Act { state: DesiredState::Running, wants: Wants { live: true, console: true, jobs: true } }
    }

    fn stopped() -> Effective {
        Effective::Act { state: DesiredState::Stopped, wants: Wants { live: false, console: false, jobs: false } }
    }

    fn maintenance() -> Effective {
        Effective::Act { state: DesiredState::Maintenance, wants: Wants { live: false, console: true, jobs: false } }
    }

    fn groups(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn target(list: &[&str]) -> Result<LiveTarget, String> {
        Ok(LiveTarget { groups: groups(list), console: true, console_port: 3100 })
    }

    fn identity(pid: u32) -> ProcessIdentity {
        ProcessIdentity { pid, start: 1000 + pid as u64, exe: "/opt/her".into() }
    }

    fn held(pid: u32, serving: &[&str], liveness: Liveness) -> LiveObservation {
        LiveObservation::Held {
            marker: OwnerMarker {
                v: 1,
                role: "live".into(),
                identity: identity(pid),
                acquired_at: 0,
                refreshed_at: 0,
                groups: Some(groups(serving)),
            },
            liveness,
        }
    }

    fn fresh(list: &[&str]) -> Heartbeat {
        Heartbeat::Fresh { live: true, groups: groups(list) }
    }

    fn obs(desired: Effective, live: LiveObservation, heartbeat: Heartbeat) -> Observation {
        Observation { desired, target: target(&["g1", "g2"]), console: ConsoleProbe::Managed { pid: 7 }, live, heartbeat }
    }

    #[test]
    fn config_gate_matches_the_node_watchdog() {
        let ok = json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":["group:1","private:2"]}});
        assert_eq!(
            live_target_from_config(&ok),
            Ok(LiveTarget { groups: groups(&["group:1", "private:2"]), console: true, console_port: 3100 })
        );
        let port = json!({"backends":{"mcpRustBridge":false},"rollout":{"rustGroups":[]},"consolePort":3200});
        assert_eq!(live_target_from_config(&port).unwrap().console_port, 3200);
        for bad in [
            json!({"rollout":{"rustGroups":["a"]}}),
            json!({"backends":{"mcpRustBridge":"yes"},"rollout":{"rustGroups":["a"]}}),
            json!({"backends":{"mcpRustBridge":true}}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":["a",""]}}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":["a","a"]}}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":["not-a-key"]}}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":[1]}}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":[]},"consolePort":70000}),
            json!({"backends":{"mcpRustBridge":true},"rollout":{"rustGroups":[]},"consolePort":31.5}),
        ] {
            assert!(live_target_from_config(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rollout_list_requires_one_conversation_key_per_item() {
        let mut cfg = json!({
            "backends": {"mcpRustBridge": true},
            "rollout": {"rustGroups": ["group:1", "private:2"]}
        });
        assert_eq!(
            live_target_from_config(&cfg).unwrap().groups,
            groups(&["group:1", "private:2"]),
            "canonical group and private entries keep their order even without allow-list entries"
        );

        cfg["rollout"]["rustGroups"] = json!(["group:1,private:2"]);
        assert!(
            live_target_from_config(&cfg).is_err(),
            "rollout items must contain exactly one conversation key"
        );
    }

    #[test]
    fn t186_scope_gaps_flag_both_directions_and_only_while_the_rollout_is_on() {
        let cfg = json!({
            "allow": {"groups": [420042, "420043"], "private": ["7001"]},
            "deny": {"groups": [420043]},
            "rollout": {"rustGroups": ["group:420042", "group:420043", "group:420044", "group:420044"]}
        });
        let gaps = rollout_scope_gaps(&cfg);
        assert_eq!(gaps.not_allowed, groups(&["group:420043", "group:420044"]), "denied and unlisted served keys, once each");
        assert_eq!(gaps.not_served, groups(&["private:7001"]), "an admitted private chat nobody serves");
        let lines = gaps.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("group:420043,group:420044") && lines[1].contains("private:7001"), "{lines:?}");

        // Explicitly off: admitted but unserved conversations are not a gap; served but refused ones still are.
        let mut off = cfg.clone();
        off["rollout"]["enabled"] = json!(false);
        let gaps = rollout_scope_gaps(&off);
        assert_eq!(gaps.not_allowed, groups(&["group:420043", "group:420044"]));
        assert!(gaps.not_served.is_empty(), "{gaps:?}");

        // Both lists agree: no gap, no line.
        let agreed = json!({"allow": {"groups": [420042], "private": []}, "rollout": {"enabled": true, "rustGroups": ["group:420042"]}});
        assert_eq!(rollout_scope_gaps(&agreed), ScopeGaps::default());
        assert!(rollout_scope_gaps(&agreed).lines().is_empty());

        // No rollout array: nothing to compare.
        assert_eq!(rollout_scope_gaps(&json!({"allow": {"groups": [420042]}})), ScopeGaps::default());
        assert_eq!(
            rollout_scope_gaps(&json!({"allow": {"groups": [420042]}, "rollout": {"rustGroups": "group:420042"}})),
            ScopeGaps::default()
        );
    }

    #[test]
    fn heartbeat_reads_distinguish_missing_stale_invalid_and_unknown() {
        let now = 1_000_000;
        let hb = |ts: i64| Ok(json!({"ts": ts, "pid": 1, "live": true, "groups": ["g1"]}).to_string().into_bytes());
        assert_eq!(read_heartbeat(hb(now - 1000), now), fresh(&["g1"]));
        assert_eq!(read_heartbeat(hb(now - 90_000), now), Heartbeat::Stale { age_ms: 90_000 });
        assert_eq!(read_heartbeat(Err(std::io::ErrorKind::NotFound.into()), now), Heartbeat::Missing);
        assert_eq!(read_heartbeat(Ok(b"{".to_vec()), now), Heartbeat::Invalid);
        assert!(matches!(
            read_heartbeat(Err(std::io::ErrorKind::PermissionDenied.into()), now),
            Heartbeat::Unknown(_)
        ));
    }

    #[test]
    fn heartbeat_reads_recognize_waiting_for_gateway_and_reject_previous_owner_or_mismatch() {
        let now = 1_000_000;
        let marker = OwnerMarker {
            v: 1,
            role: "live".into(),
            identity: identity(42),
            acquired_at: 995_000,
            refreshed_at: 995_000,
            groups: Some(groups(&["g1"])),
        };
        let waiting = json!({
            "ts": now - 1000,
            "pid": 42,
            "live": true,
            "groups": ["g1"],
            "state": "waiting-for-gateway",
            "gatewayConnected": false
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            read_heartbeat_for_owner(Ok(waiting), Some(&marker), now),
            Heartbeat::WaitingForGateway { live: true, groups: groups(&["g1"]) }
        );
        let ready = json!({
            "ts": now - 1000,
            "pid": 42,
            "live": true,
            "groups": ["g1"],
            "state": "ready",
            "gatewayConnected": true
        })
        .to_string()
        .into_bytes();
        assert_eq!(read_heartbeat_for_owner(Ok(ready), Some(&marker), now), fresh(&["g1"]));

        // Previous owner PID or ts < acquired_at must be rejected even if fresh.
        let wrong_pid = json!({
            "ts": now - 1000,
            "pid": 7,
            "live": true,
            "groups": ["g1"],
            "state": "ready",
            "gatewayConnected": true
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            read_heartbeat_for_owner(Ok(wrong_pid), Some(&marker), now),
            Heartbeat::WrongOwner
        );
        let before_acquire = json!({
            "ts": 994_999,
            "pid": 42,
            "live": true,
            "groups": ["g1"],
            "state": "ready",
            "gatewayConnected": true
        })
        .to_string()
        .into_bytes();
        assert_eq!(
            read_heartbeat_for_owner(Ok(before_acquire), Some(&marker), now),
            Heartbeat::WrongOwner
        );

        // Contradictory or unknown state strings are invalid.
        for bad in [
            json!({
                "ts": now, "pid": 42, "live": true, "groups": ["g1"],
                "state": "ready", "gatewayConnected": false
            }),
            json!({
                "ts": now, "pid": 42, "live": true, "groups": ["g1"],
                "state": "waiting-for-gateway", "gatewayConnected": true
            }),
            json!({"ts": now, "pid": 42, "live": true, "groups": ["g1"], "state": "bogus"}),
            json!({"ts": now, "pid": 42, "live": true, "groups": ["g1"], "state": 123}),
        ] {
            assert_eq!(
                read_heartbeat_for_owner(Ok(bad.to_string().into_bytes()), Some(&marker), now),
                Heartbeat::Invalid,
                "{bad}"
            );
        }
    }

    #[test]
    fn waiting_for_gateway_is_preserved_across_ticks_while_wrong_owner_restarts() {
        let waiting = Heartbeat::WaitingForGateway { live: true, groups: groups(&["g1", "g2"]) };
        let o = obs(running(), held(5, &["g1", "g2"], Liveness::Matches), waiting);
        let first = decide(&o, &WatchState::default());
        assert!(first.actions.is_empty() && !first.failed && first.state.stale_count == 0);
        let second = decide(&o, &first.state);
        assert!(second.actions.is_empty() && !second.failed && second.state.stale_count == 0);

        let wrong_owner = obs(
            running(),
            held(5, &["g1", "g2"], Liveness::Matches),
            Heartbeat::WrongOwner,
        );
        let one = decide(&wrong_owner, &WatchState::default());
        assert!(one.actions.is_empty() && one.state.stale_count == 1);
        let two = decide(&wrong_owner, &one.state);
        assert_eq!(
            two.actions,
            vec![Action::StopLive { identity: identity(5), restart: Some(groups(&["g1", "g2"])) }]
        );
    }

    #[test]
    fn invalid_configuration_starts_and_stops_nothing() {
        let mut o = obs(running(), LiveObservation::Free, Heartbeat::Missing);
        o.target = Err("rustGroups must be an explicit array".into());
        o.console = ConsoleProbe::Absent;
        let d = decide(&o, &WatchState::default());
        assert!(d.actions.is_empty() && d.failed);
    }

    #[test]
    fn unknown_desired_state_starts_and_stops_nothing() {
        let mut o = obs(Effective::Unknown("unreadable".into()), held(5, &["g1", "g2"], Liveness::Matches), Heartbeat::Missing);
        o.console = ConsoleProbe::Absent;
        let d = decide(&o, &WatchState { stale_count: 9, stale_owner: Some(identity(5)) });
        assert!(d.actions.is_empty());
        assert_eq!(d.alerts.len(), 1);
        assert_eq!(d.state.stale_count, 9, "an unknown tick does not count");
    }

    #[test]
    fn a_stop_is_never_undone_and_a_running_owner_is_stopped_once_verified() {
        // stopped + no owner: nothing is started, not even the console
        let mut o = obs(stopped(), LiveObservation::Free, Heartbeat::Missing);
        o.console = ConsoleProbe::Absent;
        let d = decide(&o, &WatchState::default());
        assert!(d.actions.is_empty() && !d.failed, "{d:?}");
        // stopped + a verified owner still running: stop it, start nothing after
        let d = decide(&obs(stopped(), held(5, &["g1", "g2"], Liveness::Matches), fresh(&["g1", "g2"])), &WatchState::default());
        assert_eq!(d.actions, vec![Action::StopConsole { pid: 7 }, Action::StopLive { identity: identity(5), restart: None }]);
        // maintenance keeps the console but not the live owner
        let mut o = obs(maintenance(), LiveObservation::Free, Heartbeat::Missing);
        o.console = ConsoleProbe::Absent;
        assert_eq!(decide(&o, &WatchState::default()).actions, vec![Action::StartConsole { port: 3100 }]);
    }

    #[test]
    fn empty_rollout_stops_the_owner_like_the_node_watchdog() {
        let mut o = obs(running(), held(5, &["g1"], Liveness::Matches), fresh(&["g1"]));
        o.target = target(&[]);
        let d = decide(&o, &WatchState::default());
        assert_eq!(d.actions, vec![Action::StopLive { identity: identity(5), restart: None }]);
        o.live = LiveObservation::Free;
        assert!(decide(&o, &WatchState::default()).actions.is_empty());
    }

    #[test]
    fn missing_owner_is_started_and_healthy_owner_is_left_alone() {
        let d = decide(&obs(running(), LiveObservation::Free, Heartbeat::Missing), &WatchState { stale_count: 1, stale_owner: Some(identity(5)) });
        assert_eq!(d.actions, vec![Action::StartLive { groups: groups(&["g1", "g2"]) }]);
        assert_eq!(d.state.stale_count, 0);
        let d = decide(&obs(running(), held(5, &["g2", "g1"], Liveness::Matches), fresh(&["g1", "g2"])), &WatchState { stale_count: 1, stale_owner: Some(identity(5)) });
        assert!(d.actions.is_empty() && !d.failed);
        assert_eq!(d.state.stale_count, 0);
    }

    #[test]
    fn a_hung_owner_is_restarted_only_after_two_bad_heartbeats() {
        for bad in [Heartbeat::Stale { age_ms: 100_000 }, Heartbeat::Missing, Heartbeat::Invalid, fresh(&["g1"]), Heartbeat::Fresh { live: false, groups: groups(&["g1", "g2"]) }] {
            let o = obs(running(), held(5, &["g1", "g2"], Liveness::Matches), bad.clone());
            let first = decide(&o, &WatchState::default());
            assert!(first.actions.is_empty(), "first bad heartbeat only observes: {bad:?}");
            assert_eq!(first.state.stale_count, 1);
            let second = decide(&o, &first.state);
            assert_eq!(
                second.actions,
                vec![Action::StopLive { identity: identity(5), restart: Some(groups(&["g1", "g2"])) }],
                "{bad:?}"
            );
            assert_eq!(second.state.stale_count, 0);
        }
    }

    #[test]
    fn replacement_owner_does_not_inherit_another_owners_bad_heartbeat() {
        let first = decide(
            &obs(running(), held(5, &["g1", "g2"], Liveness::Matches), Heartbeat::Missing),
            &WatchState::default(),
        );
        assert_eq!(first.state.stale_count, 1);
        let replacement = obs(running(), held(6, &["g1", "g2"], Liveness::Matches), Heartbeat::Missing);
        let second = decide(&replacement, &first.state);
        assert!(second.actions.is_empty(), "a replacement's first bad heartbeat must not stop it: {second:?}");
        assert_eq!(second.state.stale_count, 1);
        let third = decide(&replacement, &second.state);
        assert_eq!(third.actions, vec![Action::StopLive { identity: identity(6), restart: Some(groups(&["g1", "g2"])) }]);

        let mut recycled = obs(running(), held(5, &["g1", "g2"], Liveness::Matches), Heartbeat::Missing);
        if let LiveObservation::Held { marker, .. } = &mut recycled.live { marker.identity.start += 1; }
        let after_reuse = decide(&recycled, &first.state);
        assert!(after_reuse.actions.is_empty(), "a reused PID is a different owner: {after_reuse:?}");
        assert_eq!(after_reuse.state.stale_count, 1);
    }

    #[test]
    fn unreadable_heartbeat_neither_counts_nor_kills() {
        let o = obs(running(), held(5, &["g1", "g2"], Liveness::Matches), Heartbeat::Unknown("denied".into()));
        let d = decide(&o, &WatchState { stale_count: 1, stale_owner: Some(identity(5)) });
        assert!(d.actions.is_empty() && d.failed);
        assert_eq!(d.state.stale_count, 1);
    }

    #[test]
    fn a_mismatched_scope_is_reconciled_by_a_verified_restart() {
        let d = decide(&obs(running(), held(5, &["g1"], Liveness::Matches), fresh(&["g1"])), &WatchState::default());
        assert_eq!(d.actions, vec![Action::StopLive { identity: identity(5), restart: Some(groups(&["g1", "g2"])) }]);
    }

    #[test]
    fn unknown_or_unverifiable_owners_are_never_stopped_or_doubled() {
        let cases = [
            LiveObservation::Unknown("lock unreadable".into()),
            LiveObservation::HeldUnidentified,
            held(5, &["g1", "g2"], Liveness::Unknown("access denied".into())),
            held(5, &["g1", "g2"], Liveness::Mismatch("pid reused".into())),
            held(5, &["g1", "g2"], Liveness::Gone),
        ];
        for live in cases {
            for desired in [running(), stopped()] {
                for state in [WatchState::default(), WatchState { stale_count: 5, stale_owner: Some(identity(5)) }] {
                    let d = decide(&obs(desired.clone(), live.clone(), Heartbeat::Stale { age_ms: 1_000_000 }), &state);
                    assert!(
                        d.actions.iter().all(|a| matches!(a, Action::StartConsole { .. } | Action::StopConsole { .. })),
                        "no live start or stop for {live:?}: {d:?}"
                    );
                    assert!(d.failed);
                }
            }
        }
    }

    #[test]
    fn console_is_started_only_on_a_free_port() {
        let base = obs(running(), held(5, &["g1", "g2"], Liveness::Matches), fresh(&["g1", "g2"]));
        let with = |console| Observation { console, ..base.clone() };
        assert_eq!(decide(&with(ConsoleProbe::Absent), &WatchState::default()).actions, vec![Action::StartConsole { port: 3100 }]);
        let foreign = decide(&with(ConsoleProbe::Foreign { pid: 99 }), &WatchState::default());
        assert!(foreign.actions.is_empty() && foreign.failed);
        let unknown = decide(&with(ConsoleProbe::Unknown("netstat failed".into())), &WatchState::default());
        assert!(unknown.actions.is_empty() && unknown.failed);
        let mut no_console = with(ConsoleProbe::Absent);
        no_console.target = Ok(LiveTarget { groups: groups(&["g1", "g2"]), console: false, console_port: 3100 });
        assert!(decide(&no_console, &WatchState::default()).actions.is_empty());
    }

    #[test]
    fn observe_live_checks_the_marker_identity() {
        let marker = OwnerMarker { v: 1, role: "live".into(), identity: identity(5), acquired_at: 0, refreshed_at: 0, groups: None };
        let seen = observe_live(OwnerProbe::Held { marker: Some(marker.clone()) }, |id| {
            assert_eq!(id, &identity(5));
            Liveness::Matches
        });
        assert_eq!(seen, LiveObservation::Held { marker, liveness: Liveness::Matches });
        assert_eq!(observe_live(OwnerProbe::Held { marker: None }, |_| unreachable!()), LiveObservation::HeldUnidentified);
        assert_eq!(observe_live(OwnerProbe::Free { last: None }, |_| unreachable!()), LiveObservation::Free);
    }

    #[derive(Default)]
    struct FakeFx {
        kill: Option<KillOutcome>,
        probes: Vec<OwnerProbe>,
        log: Vec<String>,
        start_error: Option<String>,
    }

    impl Effects for FakeFx {
        fn kill_verified(&mut self, identity: &ProcessIdentity, _restart: Option<&[String]>) -> KillOutcome {
            self.log.push(format!("kill {}", identity.pid));
            self.kill.clone().unwrap_or(KillOutcome::Killed)
        }
        fn probe_live(&mut self) -> OwnerProbe {
            self.log.push("probe".into());
            if self.probes.is_empty() {
                OwnerProbe::Held { marker: None }
            } else {
                self.probes.remove(0)
            }
        }
        fn start_live(&mut self, groups: &[String]) -> Result<(), String> {
            self.log.push(format!("start live {}", groups.join(",")));
            self.start_error.clone().map_or(Ok(()), Err)
        }
        fn start_console(&mut self, port: u16) -> Result<(), String> {
            self.log.push(format!("start console {port}"));
            Ok(())
        }
        fn stop_console(&mut self, pid: u32) -> Result<(), String> {
            self.log.push(format!("stop console {pid}"));
            Ok(())
        }
        fn wait_ms(&mut self, _ms: u64) {
            self.log.push("wait".into());
        }
    }

    fn stop_and_restart() -> Decision {
        Decision {
            actions: vec![Action::StopLive { identity: identity(5), restart: Some(groups(&["g1"])) }],
            ..Decision::default()
        }
    }

    #[test]
    fn restart_starts_only_after_the_old_lock_is_free() {
        let mut fx = FakeFx {
            probes: vec![OwnerProbe::Held { marker: None }, OwnerProbe::Unknown("x".into()), OwnerProbe::Free { last: None }],
            ..FakeFx::default()
        };
        let out = apply(&stop_and_restart(), &mut fx);
        assert!(!out.failed, "{out:?}");
        assert_eq!(fx.log, ["kill 5", "probe", "wait", "probe", "wait", "probe", "start live g1"]);
    }

    #[test]
    fn no_second_instance_while_the_old_owner_may_still_hold_its_lock() {
        let mut fx = FakeFx::default(); // the lock stays held
        let out = apply(&stop_and_restart(), &mut fx);
        assert!(out.failed && out.alerts.len() == 1);
        assert!(!fx.log.iter().any(|l| l.starts_with("start live")), "{:?}", fx.log);
        assert_eq!(fx.log.iter().filter(|l| *l == "probe").count(), RELEASE_POLLS as usize);
    }

    #[test]
    fn refused_or_unknown_kills_start_nothing() {
        for outcome in [KillOutcome::Refused("pid reused".into()), KillOutcome::Unknown("access denied".into())] {
            let mut fx = FakeFx { kill: Some(outcome.clone()), probes: vec![OwnerProbe::Free { last: None }], ..FakeFx::default() };
            let out = apply(&stop_and_restart(), &mut fx);
            assert!(out.failed, "{outcome:?}");
            assert_eq!(fx.log, ["kill 5"], "{outcome:?}");
        }
        // an owner that had already exited counts as stopped once its lock is free
        let mut fx = FakeFx { kill: Some(KillOutcome::Gone), probes: vec![OwnerProbe::Free { last: None }], ..FakeFx::default() };
        assert!(!apply(&stop_and_restart(), &mut fx).failed);
        assert_eq!(fx.log.last().unwrap(), "start live g1");
    }

    #[test]
    fn start_failures_are_alerted() {
        let mut fx = FakeFx { start_error: Some("spawn failed".into()), ..FakeFx::default() };
        let d = Decision { actions: vec![Action::StartLive { groups: groups(&["g1"]) }], ..Decision::default() };
        let out = apply(&d, &mut fx);
        assert!(out.failed && out.alerts[0].contains("spawn failed"));
    }

    #[test]
    fn fake_lifecycle_drives_live_observation_and_stale_heartbeat_restart() {
        use crate::lifecycle::{
            live_observation, verify_live_heartbeat, FakeLifecycle, ImagePolicy, OwnerMarker,
            OwnerProbe, OwnerRole, ProbeMode,
        };
        let mut fake = FakeLifecycle::default();
        let owner_id = ProcessIdentity {
            pid: 77,
            start: 700,
            exe: "/opt/her/her".into(),
        };
        let marker = OwnerMarker {
            v: 1,
            role: "live".into(),
            identity: owner_id.clone(),
            acquired_at: 500_000,
            refreshed_at: 500_000,
            groups: Some(groups(&["g1", "g2"])),
        };
        fake.default_probes.insert(
            OwnerRole::Live,
            OwnerProbe::Held {
                marker: Some(marker.clone()),
            },
        );
        fake.now_ms = 510_000;
        fake.heartbeat = Some(Ok(
            json!({"ts": 499_999, "pid": 77, "live": true, "groups": ["g1", "g2"]})
                .to_string()
                .into_bytes(),
        ));
        assert!(
            verify_live_heartbeat(
                &mut fake,
                std::path::Path::new("/unused"),
                &marker,
                &groups(&["g1", "g2"]),
            )
            .is_err()
        );
        let live = live_observation(
            &mut fake,
            std::path::Path::new("/unused"),
            &ImagePolicy::SameReleaseTwin,
            ProbeMode::Existing,
        );
        let o = obs(running(), live, Heartbeat::Stale { age_ms: 95_000 });
        let first = decide(&o, &WatchState::default());
        assert!(first.actions.is_empty());
        let second = decide(&o, &first.state);
        assert_eq!(
            second.actions,
            vec![Action::StopLive {
                identity: owner_id,
                restart: Some(groups(&["g1", "g2"])),
            }]
        );
    }

    #[test]
    fn t570_stall_grace_holds_stale_count_until_heartbeat_refresh_window_elapses() {
        let owner_id = identity(77);
        let o = obs(
            running(),
            held(77, &["g1", "g2"], Liveness::Matches),
            Heartbeat::Stale { age_ms: 95_000 },
        );
        let first = decide_with_stall_grace(&o, &WatchState::default(), None);
        assert!(first.actions.is_empty());
        assert_eq!(first.state.stale_count, 1);

        // A quick re-check right after host resume (< STALE_RECHECK_GRACE) must not kill live.
        let within_grace = decide_with_stall_grace(
            &o,
            &first.state,
            Some(std::time::Duration::from_secs(2)),
        );
        assert!(within_grace.actions.is_empty(), "{within_grace:?}");
        assert_eq!(within_grace.state.stale_count, 1);

        // After the grace window elapses and the owner is still stale, StopLive triggers.
        let past_grace = decide_with_stall_grace(&o, &within_grace.state, Some(STALE_RECHECK_GRACE));
        assert_eq!(
            past_grace.actions,
            vec![Action::StopLive {
                identity: owner_id,
                restart: Some(groups(&["g1", "g2"])),
            }]
        );
    }
}
