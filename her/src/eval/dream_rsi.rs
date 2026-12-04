//! Deterministic `Dream-RSI` offline prefix-replay sweeps (`her-cli eval sweep`).
//! Reads `config.json`, `settings.db`, `social-v2.json`, `inbound.db`, and `memory.db`
//! strictly read-only without mutating the source runtime root or generating counterfactual chats.

use super::{read_optional_json_at, validate_eval_root};
use crate::memory::open_sqlite_read_only;
use crate::reply_timing::{first_typing_delay, sample_quiet_window_ms, QuietWindow, TimingRandom};
use crate::live_bridge::{decide, plain_text, wake_cfg_of, Event, Triggers};
use crate::wake::{Outcome, WakeCfg, WakeConfig, WakeScheduler};
use her_memory::{recall_with_config, MemoryStore, RecallConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const USAGE: &str =
    "usage: her-cli eval sweep --runtime-root <root> [--sweep all|wake|timing|memory] [--seed <u64>] [--json]";
const MAX_MEMORY_QUERIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepScope {
    All,
    Wake,
    Timing,
    Memory,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct WakeSweepPoint {
    pub label: String,
    pub max_wake_per_minute: i64,
    pub max_wake_per_hour: i64,
    pub directed_max_wake_per_minute: i64,
    pub batch_window_ms: i64,
    pub total_events: usize,
    pub triggered_events: usize,
    pub wakes_fired: usize,
    pub rate_limited_count: usize,
    pub buffered_count: usize,
    pub coalesced_count: usize,
    pub wake_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TimingSweepPoint {
    pub label: String,
    pub min_ms: i64,
    pub median_ms: i64,
    pub max_ms: i64,
    pub sample_count: usize,
    pub min_delay_ms: i64,
    pub median_delay_ms: i64,
    pub p90_delay_ms: i64,
    pub max_delay_ms: i64,
    pub mean_delay_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct MemorySweepPoint {
    pub label: String,
    pub max_distance: f64,
    pub rank_offset: f64,
    pub sparse_weight: f64,
    pub dense_weight: f64,
    pub max_items: usize,
    pub dense_evaluated: bool,
    pub query_count: usize,
    pub queries_with_hits: usize,
    pub total_hits: usize,
    pub avg_hits_per_query: f64,
    pub mean_top_score: f64,
    pub unique_memory_ids: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DreamSweepReport {
    pub ok: bool,
    pub runtime_root: String,
    pub seed: u64,
    pub scope: SweepScope,
    pub wake_events_replayed: usize,
    pub timing_samples_replayed: usize,
    pub memory_queries_replayed: usize,
    pub memory_db_present: bool,
    pub dense_evaluated: bool,
    pub wake_sweep: Vec<WakeSweepPoint>,
    pub timing_sweep: Vec<TimingSweepPoint>,
    pub memory_sweep: Vec<MemorySweepPoint>,
}

struct ReplayEvent {
    conversation: String,
    received_ms: i64,
    event: Event,
    text: String,
    at_self: bool,
    urgent: bool,
}

struct TimingSample {
    text: String,
    urgent: bool,
}

fn load_effective_config_readonly(root: &Path) -> Result<Value, String> {
    let mut doc = read_optional_json_at(root, "config", "config.json")?.unwrap_or_else(|| json!({}));
    if !doc.is_object() {
        return Err("config.json must be a JSON object".to_string());
    }
    if let Some(conn) = open_sqlite_read_only(root, "data", "settings.db")? {
        if let Ok(mut stmt) = conn.prepare("SELECT key, value FROM settings") {
            let mut pairs = Vec::new();
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for row in rows.flatten() {
                    let Some(setting) = crate::settings::find(&row.0).filter(|s| !s.secret) else {
                        continue;
                    };
                    if let Some(val) = serde_json::from_str::<Value>(&row.1).ok().and_then(|v| {
                        setting.normalize(&v).or_else(|| {
                            (v.is_null() && setting.default_value().is_null())
                                .then_some(Value::Null)
                        })
                    }) {
                        pairs.push((setting, val));
                    }
                }
            }
            crate::settings::overlay_values(&mut doc, &pairs);
        }
    }
    Ok(doc)
}

fn load_replay_events(root: &Path, social: &Value, cfg: &Value) -> Result<Vec<ReplayEvent>, String> {
    let self_id = cfg
        .pointer("/onebot/selfId")
        .or_else(|| cfg.pointer("/dsh/selfId"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut events = Vec::new();

    if let Some(conn) = open_sqlite_read_only(root, "data", "inbound.db")? {
        if let Ok(mut stmt) =
            conn.prepare("SELECT conversation, received_ms, raw FROM inbound_events ORDER BY seq")
        {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (conversation, received_ms, raw) = row;
                    let Ok(ev) = serde_json::from_str::<Event>(&raw) else {
                        continue;
                    };
                    let (text, at_self, _) = plain_text(&ev.message, ev.self_id.unwrap_or(self_id));
                    let text = if text.is_empty() {
                        ev.raw_message.clone()
                    } else {
                        text
                    };
                    let is_private = conversation.starts_with("private:");
                    let urgent = at_self || is_private;
                    events.push(ReplayEvent {
                        conversation,
                        received_ms,
                        event: ev,
                        text,
                        at_self,
                        urgent,
                    });
                }
            }
        }
    }

    if events.is_empty() {
        if let Some(convs) = social.get("conversations").and_then(Value::as_object) {
            for (conv_key, conv_val) in convs {
                let Some(messages) = conv_val.get("recentMessages").and_then(Value::as_array) else {
                    continue;
                };
                for msg in messages {
                    if msg.get("isSelf") == Some(&Value::Bool(true)) {
                        continue;
                    }
                    let text = msg
                        .get("text")
                        .or_else(|| msg.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let ts = msg.get("time").and_then(Value::as_i64).unwrap_or(0);
                    let at_self = msg.get("atSelf") == Some(&Value::Bool(true));
                    let is_owner = msg.get("isOwner") == Some(&Value::Bool(true));
                    let (message_type, group_id, user_id) =
                        if let Some(gid) = conv_key.strip_prefix("group:").and_then(|s| s.parse::<i64>().ok()) {
                            ("group".to_string(), Some(gid), msg.get("userId").and_then(Value::as_i64))
                        } else if let Some(uid) = conv_key.strip_prefix("private:").and_then(|s| s.parse::<i64>().ok()) {
                            ("private".to_string(), None, Some(uid))
                        } else {
                            continue;
                        };
                    let event = Event {
                        post_type: "message".to_string(),
                        message_type,
                        group_id,
                        user_id,
                        raw_message: text.clone(),
                        message: Value::String(text.clone()),
                        ..Event::default()
                    };
                    events.push(ReplayEvent {
                        conversation: conv_key.clone(),
                        received_ms: ts,
                        event,
                        text,
                        at_self,
                        urgent: at_self || is_owner || conv_key.starts_with("private:"),
                    });
                }
            }
        }
    }

    if let Some(conn) = open_sqlite_read_only(root, "data", "conversations.db")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT t.conversation, e.created_ms, e.payload
             FROM events e
             JOIN turns t ON e.turn_id = t.id
             WHERE e.kind IN ('user', 'user_reassembled')
               AND (t.conversation LIKE 'group:%' OR t.conversation LIKE 'private:%')
             ORDER BY e.created_ms, e.seq",
        ) {
            let mut seen_conv_events: BTreeSet<(String, i64, String)> = events
                .iter()
                .map(|e| (e.conversation.clone(), e.received_ms, e.text.clone()))
                .collect();
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (conversation, created_ms, raw_payload) = row;
                    let Ok(payload) = serde_json::from_str::<Value>(&raw_payload) else {
                        continue;
                    };
                    let extracted = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            payload
                                .get("message")
                                .and_then(|m| m.get("content"))
                                .and_then(Value::as_array)
                                .map(|parts| {
                                    parts
                                        .iter()
                                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .unwrap_or_default()
                                .trim()
                                .to_string()
                        });
                    if extracted.is_empty() {
                        continue;
                    }
                    if !seen_conv_events.insert((
                        conversation.clone(),
                        created_ms,
                        extracted.clone(),
                    )) {
                        continue;
                    }
                    let (message_type, group_id, user_id) = if let Some(gid) =
                        conversation.strip_prefix("group:").and_then(|s| s.parse::<i64>().ok())
                    {
                        ("group".to_string(), Some(gid), None)
                    } else if let Some(uid) =
                        conversation.strip_prefix("private:").and_then(|s| s.parse::<i64>().ok())
                    {
                        ("private".to_string(), None, Some(uid))
                    } else {
                        continue;
                    };
                    let event = Event {
                        post_type: "message".to_string(),
                        message_type,
                        group_id,
                        user_id,
                        raw_message: extracted.clone(),
                        message: Value::String(extracted.clone()),
                        ..Event::default()
                    };
                    let is_private = conversation.starts_with("private:");
                    events.push(ReplayEvent {
                        conversation,
                        received_ms: created_ms,
                        event,
                        text: extracted,
                        at_self: false,
                        urgent: is_private,
                    });
                }
            }
        }
    }

    events.sort_by(|a, b| {
        a.received_ms
            .cmp(&b.received_ms)
            .then(a.conversation.cmp(&b.conversation))
    });

    Ok(events)
}

fn wake_config_for(social: &Value, key: &str) -> (WakeConfig, Triggers) {
    let conv_wc = social
        .get("conversations")
        .and_then(|c| c.get(key))
        .and_then(|c| c.get("wakeConfig"));
    let triggers = conv_wc
        .and_then(|v| serde_json::from_value::<Triggers>(v.clone()).ok())
        .unwrap_or_else(|| Triggers {
            at_mention: true,
            name_mention: true,
            question: true,
            poke: true,
            ..Triggers::default()
        });
    let wc = WakeConfig {
        mode_active: conv_wc
            .and_then(|v| v.get("modeActive"))
            .and_then(Value::as_bool)
            .unwrap_or(true),
        at_mention: triggers.at_mention,
        name_mention: triggers.name_mention,
        question_boolean: triggers.question,
        poke: triggers.poke,
        any_message: triggers.any_message,
        probability: triggers.probability,
        keywords: triggers.keywords.clone(),
        ..WakeConfig::default()
    };
    (wc, triggers)
}

fn sweep_wake(events: &[ReplayEvent], social: &Value, cfg: &Value) -> Vec<WakeSweepPoint> {
    let base_cfg = wake_cfg_of(cfg);
    let self_nick = cfg
        .pointer("/dsh/nickname")
        .and_then(Value::as_str)
        .unwrap_or("");
    let self_cards: HashMap<i64, String> = HashMap::new();

    let grid = [
        ("quota_1m_fast", 1, 12, 1, 1500),
        ("quota_1m_med", 1, 12, 1, 3000),
        ("quota_1m_slow", 1, 12, 1, 6000),
        ("quota_2m_fast", 2, 24, 2, 1500),
        ("quota_2m_med", 2, 24, 2, 3000),
        ("quota_2m_slow", 2, 24, 2, 6000),
        ("quota_4m_fast", 4, 48, 4, 1500),
        ("quota_4m_med", 4, 48, 4, 3000),
        ("quota_4m_slow", 4, 48, 4, 6000),
    ];

    let mut out = Vec::with_capacity(grid.len());
    for (label, per_min, per_hour, directed_min, batch_ms) in grid {
        let mut variant_cfg = WakeCfg {
            max_wake_per_minute: per_min,
            max_wake_per_hour: per_hour,
            directed_max_wake_per_minute: directed_min,
            directed_max_wake_per_hour: per_hour.saturating_mul(2),
            batch_window_ms: batch_ms,
            reply_wake_quiet_ms: Some(batch_ms),
            ..base_cfg.clone()
        };
        variant_cfg.enabled = true;

        let mut schedulers: BTreeMap<String, WakeScheduler> = BTreeMap::new();
        let mut triggered_events = 0usize;
        let mut wakes_fired = 0usize;
        let mut rate_limited_count = 0usize;
        let mut buffered_count = 0usize;
        let mut coalesced_count = 0usize;
        let mut last_ts = 0i64;

        for item in events {
            last_ts = last_ts.max(item.received_ms);
            let (wc, triggers) = wake_config_for(social, &item.conversation);
            let scheduler = schedulers
                .entry(item.conversation.clone())
                .or_insert_with(|| WakeScheduler::new(variant_cfg.clone(), wc));

            for _ in 0..8 {
                let Some(deadline) = scheduler.next_deadline() else {
                    break;
                };
                if deadline > item.received_ms {
                    break;
                }
                let fired = scheduler.fire_due(deadline);
                wakes_fired += fired.len();
            }

            let (triggered, reason) = decide(
                &item.event,
                &item.text,
                item.at_self,
                self_nick,
                &self_cards,
                &triggers,
                false,
            );
            if triggered {
                triggered_events += 1;
            }
            let outcome = scheduler.incoming(
                triggered.then_some(reason.as_str()),
                item.received_ms,
                false,
                item.urgent,
            );
            match outcome {
                Outcome::FireNow(_) => wakes_fired += 1,
                Outcome::RateLimited { .. } => rate_limited_count += 1,
                Outcome::Buffered => buffered_count += 1,
                Outcome::Upgraded { .. } => coalesced_count += 1,
                Outcome::Armed | Outcome::AlreadyArmed | Outcome::Preempt { .. } | Outcome::Skipped(_) => {}
            }
        }

        let flush_until = last_ts.saturating_add(batch_ms);
        for scheduler in schedulers.values_mut() {
            for _ in 0..4 {
                let Some(deadline) = scheduler.next_deadline() else {
                    break;
                };
                if deadline > flush_until {
                    break;
                }
                let fired = scheduler.fire_due(deadline);
                wakes_fired += fired.len();
            }
        }

        let total_events = events.len();
        let wake_rate = if total_events > 0 {
            wakes_fired as f64 / total_events as f64
        } else {
            0.0
        };
        out.push(WakeSweepPoint {
            label: label.to_string(),
            max_wake_per_minute: per_min,
            max_wake_per_hour: per_hour,
            directed_max_wake_per_minute: directed_min,
            batch_window_ms: batch_ms,
            total_events,
            triggered_events,
            wakes_fired,
            rate_limited_count,
            buffered_count,
            coalesced_count,
            wake_rate,
        });
    }
    out
}

fn collect_timing_samples(events: &[ReplayEvent], social: &Value) -> Vec<TimingSample> {
    let mut samples: Vec<TimingSample> = events
        .iter()
        .filter(|e| !e.text.trim().is_empty())
        .map(|e| TimingSample {
            text: e.text.clone(),
            urgent: e.urgent,
        })
        .collect();
    if samples.is_empty() {
        if let Some(convs) = social.get("conversations").and_then(Value::as_object) {
            for (key, conv) in convs {
                if let Some(msgs) = conv.get("recentMessages").and_then(Value::as_array) {
                    for m in msgs {
                        if m.get("isSelf") == Some(&Value::Bool(true)) {
                            continue;
                        }
                        if let Some(t) = m.get("text").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                            samples.push(TimingSample {
                                text: t.to_string(),
                                urgent: m.get("isOwner") == Some(&Value::Bool(true))
                                    || key.starts_with("private:"),
                            });
                        }
                    }
                }
            }
        }
    }
    samples
}

fn sweep_timing(samples: &[TimingSample], cfg: &Value, seed: u64) -> Vec<TimingSweepPoint> {
    let configured_normal = QuietWindow::configured(cfg, false);
    let windows = [
        ("configured", configured_normal),
        (
            "fast",
            QuietWindow {
                min: 1000,
                median: 2500,
                max: 6000,
            },
        ),
        (
            "balanced",
            QuietWindow {
                min: 1500,
                median: 4500,
                max: 12000,
            },
        ),
        (
            "patient",
            QuietWindow {
                min: 3000,
                median: 8000,
                max: 20000,
            },
        ),
    ];

    let mut out = Vec::with_capacity(windows.len());
    for (w_idx, (label, window)) in windows.iter().enumerate() {
        let mut delays = Vec::with_capacity(samples.len());
        for (s_idx, sample) in samples.iter().enumerate() {
            let budget_ms = first_typing_delay(cfg, &sample.text);
            let sample_seed = seed
                .wrapping_add((w_idx as u64).wrapping_mul(100_003))
                .wrapping_add(s_idx as u64)
                .max(1);
            // Exercise both `TimingRandom::seeded` and `sample_quiet_window_ms` deterministically.
            let (quiet_ms, typing_ms) = if sample.urgent {
                let mut rng = TimingRandom::seeded(sample_seed);
                let urgent_win = QuietWindow {
                    min: (window.min / 2).max(500),
                    median: (window.median / 2).max(800),
                    max: (window.max / 2).max(1500),
                };
                (rng.quiet(urgent_win), rng.typing(budget_ms))
            } else {
                sample_quiet_window_ms(sample_seed, *window, budget_ms)
            };
            delays.push(quiet_ms.max(typing_ms));
        }
        delays.sort_unstable();
        let count = delays.len();
        let (min_delay_ms, median_delay_ms, p90_delay_ms, max_delay_ms, mean_delay_ms) = if count == 0 {
            (0, 0, 0, 0, 0.0)
        } else {
            let sum: i128 = delays.iter().map(|&d| d as i128).sum();
            let med = delays[count / 2];
            let p90_idx = ((count - 1) * 9) / 10;
            (
                delays[0],
                med,
                delays[p90_idx],
                delays[count - 1],
                sum as f64 / count as f64,
            )
        };
        out.push(TimingSweepPoint {
            label: (*label).to_string(),
            min_ms: window.min,
            median_ms: window.median,
            max_ms: window.max,
            sample_count: count,
            min_delay_ms,
            median_delay_ms,
            p90_delay_ms,
            max_delay_ms,
            mean_delay_ms,
        });
    }
    out
}

fn collect_memory_queries(events: &[ReplayEvent], social: &Value) -> Vec<(String, String)> {
    let mut seen = BTreeSet::new();
    let mut queries = Vec::new();
    for ev in events {
        let trimmed = ev.text.trim();
        if trimmed.chars().count() >= 4 && seen.insert((ev.conversation.clone(), trimmed.to_string()))
        {
            queries.push((ev.conversation.clone(), trimmed.to_string()));
            if queries.len() >= MAX_MEMORY_QUERIES {
                return queries;
            }
        }
    }
    if let Some(convs) = social.get("conversations").and_then(Value::as_object) {
        for (key, conv) in convs {
            if let Some(msgs) = conv.get("recentMessages").and_then(Value::as_array) {
                for m in msgs {
                    if let Some(t) = m.get("text").and_then(Value::as_str).map(str::trim) {
                        if t.chars().count() >= 4 && seen.insert((key.clone(), t.to_string())) {
                            queries.push((key.clone(), t.to_string()));
                            if queries.len() >= MAX_MEMORY_QUERIES {
                                return queries;
                            }
                        }
                    }
                }
            }
        }
    }
    queries
}

fn normalize_unit_f32(vec: &[f32]) -> Option<Vec<f32>> {
    if vec.is_empty() || vec.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let norm_sq: f64 = vec.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    if norm_sq <= 0.0 || !norm_sq.is_finite() {
        return None;
    }
    let inv = (1.0 / norm_sq.sqrt()) as f32;
    Some(vec.iter().map(|&v| v * inv).collect())
}

fn load_cached_embeddings(conn: &rusqlite::Connection) -> Vec<Vec<f32>> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT e.embedding
         FROM memory_embedding_cache e
         JOIN memory m ON m.id = e.memory_id
         WHERE length(e.embedding) >= 4 AND length(e.embedding) % 4 = 0
         ORDER BY e.memory_id ASC
         LIMIT 64",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) else {
        return Vec::new();
    };
    let mut expected_dim: Option<usize> = None;
    let mut out = Vec::new();
    for blob in rows.flatten() {
        if blob.len() < 4 || blob.len() % 4 != 0 {
            continue;
        }
        let raw: Vec<f32> = blob
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_ne_bytes(*c))
            .collect();
        let Some(unit) = normalize_unit_f32(&raw) else {
            continue;
        };
        match expected_dim {
            None => {
                expected_dim = Some(unit.len());
                out.push(unit);
            }
            Some(dim) if unit.len() == dim => out.push(unit),
            Some(_) => {}
        }
    }
    out
}

fn sweep_memory(
    root: &Path,
    queries: &[(String, String)],
    cfg: &Value,
    events: &[ReplayEvent],
) -> Result<(bool, bool, Vec<MemorySweepPoint>), String> {
    let Some(conn) = crate::memory::open_read_only_at_root(root)? else {
        return Ok((false, false, Vec::new()));
    };
    let max_mem_created: i64 = conn
        .query_row("SELECT COALESCE(MAX(created_at), 0) FROM memory", [], |r| r.get(0))
        .unwrap_or(0);
    let cached_embeddings = load_cached_embeddings(&conn);
    let dense_evaluated = !cached_embeddings.is_empty();
    let max_event_ts = events.iter().map(|e| e.received_ms).max().unwrap_or(0);
    let reference_now_ms = max_mem_created.max(max_event_ts);
    let owner = crate::social_state::owner_conversation(cfg);
    let store = MemoryStore::from_connection(conn, owner);

    let distances = [0.18, 0.22, 0.28];
    let rank_offsets = [10.0, 60.0];
    let weight_pairs = [(1.0, 1.0), (1.0, 0.25), (0.25, 1.0)];
    let max_items_grid = [3usize, 5usize];

    let mut out = Vec::with_capacity(
        distances.len() * rank_offsets.len() * weight_pairs.len() * max_items_grid.len(),
    );
    for &max_distance in &distances {
        for &rank_offset in &rank_offsets {
            for &(sparse_weight, dense_weight) in &weight_pairs {
                for &max_items in &max_items_grid {
                    let config = RecallConfig {
                        max_distance,
                        rank_offset,
                        sparse_weight,
                        dense_weight,
                        max_items,
                        reference_now_ms: Some(reference_now_ms),
                        ..RecallConfig::default()
                    };
                    let mut queries_with_hits = 0usize;
                    let mut total_hits = 0usize;
                    let mut top_score_sum = 0.0f64;
                    let mut unique_ids = BTreeSet::new();

                    for (q_idx, (conv_key, query)) in queries.iter().enumerate() {
                        let reader = store.for_reader(conv_key);
                        let probe = if dense_evaluated {
                            Some(cached_embeddings[q_idx % cached_embeddings.len()].as_slice())
                        } else {
                            None
                        };
                        let hits =
                            recall_with_config(&reader, query, None, probe, max_items, &[], &config)
                                .map_err(|e| format!("memory recall sweep failed: {e}"))?;
                        if let Some(first) = hits.first() {
                            queries_with_hits += 1;
                            top_score_sum += first.score;
                        }
                        total_hits += hits.len();
                        for hit in hits {
                            unique_ids.insert(hit.id);
                        }
                    }

                    let q_count = queries.len();
                    let avg_hits_per_query = if q_count > 0 {
                        total_hits as f64 / q_count as f64
                    } else {
                        0.0
                    };
                    let mean_top_score = if queries_with_hits > 0 {
                        top_score_sum / queries_with_hits as f64
                    } else {
                        0.0
                    };
                    out.push(MemorySweepPoint {
                        label: format!(
                            "d{max_distance:.2}_rrf{rank_offset:.0}_sw{sparse_weight:.2}_dw{dense_weight:.2}_k{max_items}"
                        ),
                        max_distance,
                        rank_offset,
                        sparse_weight,
                        dense_weight,
                        max_items,
                        dense_evaluated,
                        query_count: q_count,
                        queries_with_hits,
                        total_hits,
                        avg_hits_per_query,
                        mean_top_score,
                        unique_memory_ids: unique_ids.len(),
                    });
                }
            }
        }
    }
    Ok((true, dense_evaluated, out))
}

/// Executes deterministic offline parameter sweeps read-only over the snapshot at `root`.
pub fn run_sweep(root: &Path, scope: SweepScope, seed: u64) -> Result<DreamSweepReport, String> {
    let canonical = validate_eval_root(root)?;
    let cfg = load_effective_config_readonly(&canonical)?;
    let social =
        read_optional_json_at(&canonical, "data", "social-v2.json")?.unwrap_or_else(|| json!({}));
    let events = load_replay_events(&canonical, &social, &cfg)?;
    let timing_samples = collect_timing_samples(&events, &social);
    let memory_queries = collect_memory_queries(&events, &social);

    let wake_sweep = if matches!(scope, SweepScope::All | SweepScope::Wake) {
        sweep_wake(&events, &social, &cfg)
    } else {
        Vec::new()
    };
    let timing_sweep = if matches!(scope, SweepScope::All | SweepScope::Timing) {
        sweep_timing(&timing_samples, &cfg, seed)
    } else {
        Vec::new()
    };
    let (memory_db_present, dense_evaluated, memory_sweep) =
        if matches!(scope, SweepScope::All | SweepScope::Memory) {
            sweep_memory(&canonical, &memory_queries, &cfg, &events)?
        } else {
            (false, false, Vec::new())
        };

    Ok(DreamSweepReport {
        ok: true,
        runtime_root: canonical.to_string_lossy().into_owned(),
        seed,
        scope,
        wake_events_replayed: events.len(),
        timing_samples_replayed: timing_samples.len(),
        memory_queries_replayed: memory_queries.len(),
        memory_db_present,
        dense_evaluated,
        wake_sweep,
        timing_sweep,
        memory_sweep,
    })
}

pub fn run_cli(args: &[String]) -> i32 {
    let mut root: Option<PathBuf> = None;
    let mut scope = SweepScope::All;
    let mut seed: u64 = 42;
    let mut json_output = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_output = true,
            "--runtime-root" => {
                i += 1;
                let Some(val) = args.get(i).filter(|s| !s.starts_with("--")) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                root = Some(PathBuf::from(val));
            }
            "--sweep" => {
                i += 1;
                scope = match args.get(i).map(String::as_str) {
                    Some("all") => SweepScope::All,
                    Some("wake") => SweepScope::Wake,
                    Some("timing") => SweepScope::Timing,
                    Some("memory") => SweepScope::Memory,
                    _ => {
                        eprintln!("invalid --sweep (expected all|wake|timing|memory)");
                        return 2;
                    }
                };
            }
            "--seed" => {
                i += 1;
                let Some(parsed) = args.get(i).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("invalid --seed (expected non-negative integer)");
                    return 2;
                };
                seed = parsed;
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
        i += 1;
    }

    let Some(root_raw) = root else {
        eprintln!("{USAGE}");
        return 2;
    };
    match run_sweep(&root_raw, scope, seed) {
        Ok(report) => {
            if json_output {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .unwrap_or_else(|_| json!({"ok":true}).to_string())
                );
            } else {
                println!(
                    "sweep seed={} wake_points={} timing_points={} memory_points={}",
                    report.seed,
                    report.wake_sweep.len(),
                    report.timing_sweep.len(),
                    report.memory_sweep.len()
                );
            }
            0
        }
        Err(err) => {
            eprintln!("[eval] {err}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbound::Journal;
    use her_memory::{write_memory, MemoryInput};
    use rusqlite::Connection;
    use std::fs;

    fn snapshot_fixture(label: &str) -> PathBuf {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-535-sweep-{label}-{}-{}",
            std::process::id(),
            crate::parity_clock::now_ms()
        )));
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(
            root.join("config/config.json"),
            json!({
                "ownerQQ": 8808,
                "allow": {"groups": [420042], "private": [8808]},
                "dsh": {"nickname": "小赫"},
                "socialV2": {
                    "enabled": true,
                    "reply": {"wakeQuietMs": 2000}
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:420042": {
                        "wakeConfig": {
                            "modeActive": true,
                            "atMention": true,
                            "nameMention": true,
                            "question": true,
                            "keywords": ["咖啡"],
                            "probability": 0.0
                        },
                        "recentMessages": [
                            {"text": "小赫今天喝什么咖啡", "isSelf": false, "isOwner": true, "time": 1_700_000_001_000i64},
                            {"text": "帮我回忆咖啡烘焙温度记录", "isSelf": false, "isOwner": false, "time": 1_700_000_005_000i64}
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        {
            let journal = Journal::open_at(&root.join("data/inbound.db")).unwrap();
            let base = 1_700_000_000_000i64;
            for idx in 0..5i64 {
                let raw = json!({
                    "post_type": "message",
                    "message_type": "group",
                    "group_id": 420042,
                    "user_id": 8808,
                    "self_id": 9001,
                    "message_id": format!("m-{idx}"),
                    "raw_message": format!("小赫咖啡烘焙温度笔记第{idx}条"),
                    "message": [{"type": "text", "data": {"text": format!("小赫咖啡烘焙温度笔记第{idx}条")}}]
                })
                .to_string();
                journal
                    .record_received(
                        &format!("group:420042|message:m-{idx}"),
                        "group:420042",
                        &raw,
                        base + idx * 10_000,
                    )
                    .unwrap();
            }
        }

        {
            let conn = her_memory::prepare_connection(
                Connection::open(root.join("data/memory.db")).unwrap(),
            )
            .unwrap();
            for (idx, content) in [
                "咖啡烘焙温度记录在九十二度最香",
                "手冲咖啡滤纸需要提前润湿",
                "意式浓缩萃取建议十八克粉",
                "咖啡豆保存要注意避光防潮",
            ]
            .iter()
            .enumerate()
            {
                write_memory(
                    &conn,
                    &MemoryInput {
                        owner_type: "session",
                        owner_id: "group:420042",
                        scope: "group",
                        kind: "fact",
                        subject: Some(&format!("咖啡-{idx}")),
                        content,
                        tags: Some("咖啡"),
                        source: "fixture",
                        importance: 0.7,
                    },
                )
                .unwrap();
            }
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }
        root
    }

    #[test]
    fn dream_rsi_sweeps_are_reproducible_and_read_only() {
        let root = snapshot_fixture("reproducible");
        let first = run_sweep(&root, SweepScope::All, 777).unwrap();
        let second = run_sweep(&root, SweepScope::All, 777).unwrap();
        assert_eq!(first, second, "identical inputs + seed must match verbatim");

        assert!(first.wake_events_replayed >= 5);
        assert!(first.timing_samples_replayed >= 5);
        assert!(first.memory_queries_replayed >= 1);
        assert!(first.memory_db_present);
        assert!(!first.dense_evaluated, "empty embedding cache must report dense_evaluated=false");
        assert!(!first.wake_sweep.is_empty());
        assert!(!first.timing_sweep.is_empty());
        assert!(!first.memory_sweep.is_empty());

        // Quota grid should reflect tighter vs looser per-minute wake budgets.
        let tight = first
            .wake_sweep
            .iter()
            .find(|p| p.max_wake_per_minute == 1 && p.batch_window_ms == 1500)
            .expect("tight wake grid point");
        let loose = first
            .wake_sweep
            .iter()
            .find(|p| p.max_wake_per_minute == 4 && p.batch_window_ms == 1500)
            .expect("loose wake grid point");
        assert!(loose.wakes_fired > tight.wakes_fired);

        // Memory grid should reflect max_items cap (3 vs 5).
        let cap3 = first
            .memory_sweep
            .iter()
            .find(|p| p.max_items == 3)
            .expect("max_items=3 point");
        let cap5 = first
            .memory_sweep
            .iter()
            .find(|p| p.max_items == 5)
            .expect("max_items=5 point");
        assert!(cap5.total_hits >= cap3.total_hits);
        assert!(cap3.avg_hits_per_query <= 3.0 + 1e-9);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dream_rsi_reads_conversations_db_and_varies_by_dense_thresholds() {
        let root = snapshot_fixture("dense-convdb");
        // Seed conversations.db with a recorded user message on a separate private conversation.
        {
            let conn = Connection::open(root.join("data/conversations.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, conversation TEXT NOT NULL, generation TEXT NOT NULL, UNIQUE(conversation,generation));
                 CREATE TABLE turns (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, conversation TEXT NOT NULL, profile TEXT NOT NULL, state TEXT NOT NULL, begun_ms INTEGER NOT NULL, ended_ms INTEGER, result TEXT NOT NULL DEFAULT '');
                 CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, turn_id TEXT NOT NULL, attempt_id TEXT, kind TEXT NOT NULL, payload TEXT NOT NULL, created_ms INTEGER NOT NULL);
                 PRAGMA user_version=3;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions(id,conversation,generation) VALUES('s-conv','private:8808','g1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns(id,session_id,conversation,profile,state,begun_ms,ended_ms) \
                 VALUES('t-conv','s-conv','private:8808','reserved2','completed',170000*10000+20000,170000*10000+21000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(session_id,turn_id,kind,payload,created_ms) \
                 VALUES('s-conv','t-conv','user',?1,170000*10000+20500)",
                [json!({"text": "只有会话库里的独特查询词条"}).to_string()],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }

        // Seed memory_embedding_cache with normalized 512-d vectors at distinct cosine distances
        // from e0 = (1, 0, ...) so max_distance 0.18 vs 0.28 must admit different memories.
        {
            let conn = her_memory::prepare_connection(
                Connection::open(root.join("data/memory.db")).unwrap(),
            )
            .unwrap();
            let mut extra_ids = Vec::new();
            for (idx, content) in [
                "纯向量邻近记忆一号完全不重叠词汇",
                "纯向量边界记忆二号完全不重叠词汇",
            ]
            .iter()
            .enumerate()
            {
                let id = write_memory(
                    &conn,
                    &MemoryInput {
                        owner_type: "session",
                        owner_id: "group:420042",
                        scope: "group",
                        kind: "fact",
                        subject: Some(&format!("向量-{idx}")),
                        content,
                        tags: Some("向量"),
                        source: "fixture",
                        importance: 0.7,
                    },
                )
                .unwrap();
                extra_ids.push(id);
            }
            let model = [1u8; 32];
            let encode_unit = |cos_theta: f32| -> Vec<u8> {
                let mut v = vec![0.0f32; 512];
                v[0] = cos_theta;
                v[1] = (1.0 - cos_theta * cos_theta).max(0.0).sqrt();
                v.into_iter().flat_map(f32::to_ne_bytes).collect()
            };
            // Distance 0.0 -> admitted by 0.18, 0.22, 0.28.
            conn.execute(
                "INSERT INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, ?2, ?3)",
                rusqlite::params![extra_ids[0], model.as_slice(), encode_unit(1.0)],
            )
            .unwrap();
            // Distance 1 - 0.76 = 0.24 -> excluded by 0.18 & 0.22, admitted by 0.28.
            conn.execute(
                "INSERT INTO memory_embedding_cache(memory_id, model, embedding) VALUES(?1, ?2, ?3)",
                rusqlite::params![extra_ids[1], model.as_slice(), encode_unit(0.76)],
            )
            .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }

        let report = run_sweep(&root, SweepScope::All, 777).unwrap();
        // 5 inbound events + 1 conversations.db event => >= 6.
        assert!(
            report.wake_events_replayed >= 6,
            "expected conversations.db user message to be replayed, got {}",
            report.wake_events_replayed
        );

        let tight_dist = report
            .memory_sweep
            .iter()
            .filter(|p| (p.max_distance - 0.18).abs() < 1e-6 && p.max_items == 5)
            .map(|p| p.total_hits)
            .max()
            .unwrap_or(0);
        let wide_dist = report
            .memory_sweep
            .iter()
            .filter(|p| (p.max_distance - 0.28).abs() < 1e-6 && p.max_items == 5)
            .map(|p| p.total_hits)
            .max()
            .unwrap_or(0);
        assert!(
            wide_dist > tight_dist,
            "expected max_distance=0.28 ({wide_dist}) to admit more dense hits than 0.18 ({tight_dist})"
        );
        assert!(report.dense_evaluated, "expected dense_evaluated=true when embeddings exist");

        let sparse_heavy = report
            .memory_sweep
            .iter()
            .find(|p| {
                (p.max_distance - 0.28).abs() < 1e-6
                    && (p.rank_offset - 10.0).abs() < 1e-6
                    && (p.sparse_weight - 1.0).abs() < 1e-6
                    && (p.dense_weight - 0.25).abs() < 1e-6
                    && p.max_items == 5
            })
            .expect("sparse-heavy point");
        let dense_heavy = report
            .memory_sweep
            .iter()
            .find(|p| {
                (p.max_distance - 0.28).abs() < 1e-6
                    && (p.rank_offset - 10.0).abs() < 1e-6
                    && (p.sparse_weight - 0.25).abs() < 1e-6
                    && (p.dense_weight - 1.0).abs() < 1e-6
                    && p.max_items == 5
            })
            .expect("dense-heavy point");
        let rrf60 = report
            .memory_sweep
            .iter()
            .find(|p| {
                (p.max_distance - 0.28).abs() < 1e-6
                    && (p.rank_offset - 60.0).abs() < 1e-6
                    && (p.sparse_weight - 1.0).abs() < 1e-6
                    && (p.dense_weight - 1.0).abs() < 1e-6
                    && p.max_items == 5
            })
            .expect("rrf60 point");
        let rrf10 = report
            .memory_sweep
            .iter()
            .find(|p| {
                (p.max_distance - 0.28).abs() < 1e-6
                    && (p.rank_offset - 10.0).abs() < 1e-6
                    && (p.sparse_weight - 1.0).abs() < 1e-6
                    && (p.dense_weight - 1.0).abs() < 1e-6
                    && p.max_items == 5
            })
            .expect("rrf10 point");
        assert!(
            (sparse_heavy.mean_top_score - dense_heavy.mean_top_score).abs() > 1e-6,
            "expected distinct mean_top_score for sparse_weight vs dense_weight ({} vs {})",
            sparse_heavy.mean_top_score,
            dense_heavy.mean_top_score
        );
        assert!(
            (rrf10.mean_top_score - rrf60.mean_top_score).abs() > 1e-6,
            "expected distinct mean_top_score for rank_offset 10 vs 60 ({} vs {})",
            rrf10.mean_top_score,
            rrf60.mean_top_score
        );

        let _ = fs::remove_dir_all(&root);
    }
}
