//! Wake-snapshot assembly, read-through cursor math, and process-local read/grant receipts.
//!
//! Sits below `console` so `briefing`, `console_agent`, and `console_reply` share one
//! snapshot builder and receipt store without upward dependencies on HTTP handlers.

use crate::conversation_state::{js_safe_integer, Conversation};
use crate::runtime::RuntimeContext;
use crate::settings::tool_enabled;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Receipts of one conversation, valid only for the session token (epoch) they were given under.
type ReceiptMap = HashMap<(String, String), (String, BTreeSet<i64>)>;

struct SnapshotGrant {
    epoch: String,
    budget: crate::pipeline::Reserved2Budget,
    seqs: BTreeSet<i64>,
}

type SnapshotGrants = HashMap<(String, String), SnapshotGrant>;

fn receipt_store() -> &'static Mutex<ReceiptMap> {
    static STORE: OnceLock<Mutex<ReceiptMap>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

// Lock order: `social-v2` gate orders snapshot replacement with acknowledgement.
// Take this mutex last and release it before consulting any other store or acquiring `receipt_store`.
fn snapshot_grants() -> &'static Mutex<SnapshotGrants> {
    static GRANTS: OnceLock<Mutex<SnapshotGrants>> = OnceLock::new();
    GRANTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Exact urgent receipts belong to one turn; a new turn replaces the small seq set.
fn urgent_delivery_store() -> &'static Mutex<ReceiptMap> {
    static STORE: OnceLock<Mutex<ReceiptMap>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn receipt_scope(context: &RuntimeContext) -> String {
    context.data_dir().to_string_lossy().to_string()
}

/// Token epoch of a conversation record ("" when it has no token).
pub(crate) fn epoch_of_conv(conv: &Conversation) -> String {
    conv.generation().unwrap_or_default()
}

/// Token epoch of a raw conversation JSON value ("" when it has no token).
pub(crate) fn epoch_of(conv: &Value) -> String {
    Conversation::from_value(conv)
        .and_then(|c| c.generation())
        .unwrap_or_default()
}

/// Seqs already delivered to the model under the conversation's active token. Deliberately kept
/// in memory rather than `social-v2.json` so a process restart forces unread messages to be fetched
/// anew instead of letting stale receipts skip unseen messages. Token rotation clears them too.
fn tool_receipts(context: &RuntimeContext, key: &str, epoch: &str) -> Vec<i64> {
    let store = receipt_store().lock().unwrap_or_else(|p| p.into_inner());
    match store.get(&(receipt_scope(context), key.to_string())) {
        Some((stored_epoch, set)) if stored_epoch == epoch => set.iter().copied().collect(),
        _ => Vec::new(),
    }
}

fn receipts_of_epoch(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
    conv_val: &Value,
) -> Vec<i64> {
    let mut seen: BTreeSet<_> = tool_receipts(context, key, epoch).into_iter().collect();
    let mut grants = snapshot_grants().lock().unwrap_or_else(|p| p.into_inner());
    let slot = (receipt_scope(context), key.to_owned());
    if let Some(grant) = grants.get(&slot) {
        if grant.epoch == epoch && !grant.budget.expired(conv_val) {
            seen.extend(&grant.seqs);
        } else if grant.epoch == epoch {
            grants.remove(&slot);
        }
    }
    seen.into_iter().collect()
}

/// Receipts this process holds for a typed conversation record.
pub(crate) fn receipts_of_conv(
    context: &RuntimeContext,
    key: &str,
    conv: &Conversation,
) -> Vec<i64> {
    let epoch = epoch_of_conv(conv);
    receipts_of_epoch(context, key, &epoch, &conv.to_value())
}

/// Receipts this process holds for a raw conversation JSON value.
pub(crate) fn receipts_of(context: &RuntimeContext, key: &str, conv: &Value) -> Vec<i64> {
    let epoch = epoch_of(conv);
    receipts_of_epoch(context, key, &epoch, conv)
}

#[cfg(test)]
pub(crate) fn set_receipts(context: &RuntimeContext, key: &str, epoch: &str, seqs: Vec<i64>) {
    set_receipts_inner(context, key, epoch, seqs);
}

fn set_receipts_inner(context: &RuntimeContext, key: &str, epoch: &str, seqs: Vec<i64>) {
    let mut store = receipt_store().lock().unwrap_or_else(|p| p.into_inner());
    let slot = (receipt_scope(context), key.to_string());
    if seqs.is_empty() {
        store.remove(&slot);
    } else {
        store.insert(slot, (epoch.to_string(), seqs.into_iter().collect()));
    }
}

/// Clear any active snapshot grant for `key` under `context`.
pub(crate) fn clear_snapshot_grant(context: &RuntimeContext, key: &str) {
    let slot = (receipt_scope(context), key.to_owned());
    snapshot_grants()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&slot);
}

/// Record a bounded snapshot grant for `key` under `epoch`.
pub(crate) fn grant_snapshot(
    context: &RuntimeContext,
    key: &str,
    epoch: String,
    budget: crate::pipeline::Reserved2Budget,
    seqs: BTreeSet<i64>,
) {
    let slot = (receipt_scope(context), key.to_owned());
    let grant = SnapshotGrant {
        epoch,
        budget,
        seqs,
    };
    snapshot_grants()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(slot, grant);
}

/// Return urgent message seqs recorded as delivered during `turn_id`.
pub(crate) fn urgent_delivered_seqs(
    context: &RuntimeContext,
    key: &str,
    turn_id: &str,
) -> Vec<i64> {
    let store = urgent_delivery_store()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    store
        .get(&(receipt_scope(context), key.to_owned()))
        .filter(|(id, _)| !turn_id.is_empty() && id == turn_id)
        .map(|(_, seqs)| seqs.iter().copied().collect())
        .unwrap_or_default()
}

fn receipt_turn_epoch(context: &RuntimeContext, key: &str, epoch: &str) -> Option<String> {
    // A late old-turn read cannot acquire the replacement conversation's reused seqs.
    crate::turn_ledger::open_turn_for_epoch_since_reset(context, key, epoch)
        .ok()
        .flatten()
}

fn note_urgent_delivery_epoch(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
    offered: &[Value],
) {
    let urgent: BTreeSet<_> = offered
        .iter()
        .filter(|m| m["atSelf"] == true || m["isOwner"] == true)
        .filter_map(|m| js_safe_integer(&m["seq"]).filter(|seq| *seq > 0))
        .collect();
    if urgent.is_empty() {
        return;
    }
    let Some(turn) = receipt_turn_epoch(context, key, epoch) else {
        return;
    };
    let mut store = urgent_delivery_store()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let slot = store
        .entry((receipt_scope(context), key.to_string()))
        .or_default();
    if slot.0 != turn {
        *slot = (turn, BTreeSet::new());
    }
    slot.1.extend(urgent);
}

/// Record positive urgent-delivery evidence for an acknowledged prefix.
pub(crate) fn note_urgent_delivery(
    context: &RuntimeContext,
    key: &str,
    conv: &Value,
    offered: &[Value],
) {
    note_urgent_delivery_epoch(context, key, &epoch_of(conv), offered);
}

fn note_offered_receipts_epoch(
    context: &RuntimeContext,
    key: &str,
    epoch: &str,
    unread: &[Value],
    offered: &[Value],
) {
    // Bound existing receipts by raw unread membership, even for a legacy unsafe i64.
    // Safe-integer validation applies only when adding a newly offered receipt below.
    let unread_seqs: BTreeSet<i64> = unread
        .iter()
        .filter_map(|m| {
            m.get("seq")
                .and_then(|seq| seq.as_i64().or_else(|| js_safe_integer(seq)))
        })
        .collect();
    let mut seen: BTreeSet<i64> = tool_receipts(context, key, epoch)
        .into_iter()
        .filter(|s| unread_seqs.contains(s))
        .collect();
    for message in offered {
        if let Some(seq) = message.get("seq").and_then(js_safe_integer) {
            if seq > 0 && unread_seqs.contains(&seq) {
                seen.insert(seq);
            }
        }
    }
    set_receipts_inner(context, key, epoch, seen.into_iter().collect());
}

/// Record model read receipts using a typed `Conversation` record.
pub(crate) fn note_receipts_conv(
    context: &RuntimeContext,
    key: &str,
    conv: &Conversation,
    unread: &[Value],
    offered: &[Value],
) {
    let epoch = epoch_of_conv(conv);
    note_urgent_delivery_epoch(context, key, &epoch, offered);
    note_offered_receipts_epoch(context, key, &epoch, unread, offered);
}

/// Record model read receipts for a conversation JSON value.
pub(crate) fn note_receipts(
    context: &RuntimeContext,
    key: &str,
    conv: &Value,
    unread: &[Value],
    offered: &[Value],
) {
    let epoch = epoch_of(conv);
    note_urgent_delivery_epoch(context, key, &epoch, offered);
    note_offered_receipts_epoch(context, key, &epoch, unread, offered);
}

/// Put this process's receipts into a target JSON value (replacing anything the file carried).
pub(crate) fn attach_receipts_conv(
    context: &RuntimeContext,
    key: &str,
    conv: &Conversation,
    target: &mut Value,
) {
    let seen = receipts_of_conv(context, key, conv);
    if let Some(obj) = target.as_object_mut() {
        obj.insert("modelSeenSeqs".to_string(), json!(seen));
    }
}

/// Put this process's receipts into a conversation JSON value (replacing anything the file carried).
pub(crate) fn attach_receipts(context: &RuntimeContext, key: &str, conv: &mut Value) {
    let seen = receipts_of(context, key, conv);
    if let Some(obj) = conv.as_object_mut() {
        obj.insert("modelSeenSeqs".to_string(), json!(seen));
    }
}

/// Write precomputed volatile process receipts onto `conversations[key]` in a projection `Value`.
pub(crate) fn write_state_receipts(state: &mut Value, key: &str, seen: Vec<i64>) {
    if let Some(conv) = state
        .get_mut("conversations")
        .and_then(|c| c.get_mut(key))
        .and_then(Value::as_object_mut)
    {
        conv.insert("modelSeenSeqs".to_string(), json!(seen));
    }
}

/// Compute `readThroughSeq`: advance past any evicted or non-unread sequence
/// gap until reaching the first buffered unseen sequence (or `lastUnreadSeq`).
pub(crate) fn read_through_seq(st: &Value) -> i64 {
    let seen: HashSet<i64> = st
        .get("modelSeenSeqs")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_i64().or_else(|| js_safe_integer(x)))
                .collect()
        })
        .unwrap_or_default();
    let unread: Vec<i64> = Conversation::from_value(st)
        .map(|conv| {
            conv.unread()
                .iter()
                .filter_map(|m| m.safe_seq())
                .filter(|s| *s > 0 && *s <= MAX_SAFE_INTEGER)
                .collect()
        })
        .unwrap_or_default();
    let last_unread = st
        .get("lastUnreadSeq")
        .and_then(js_safe_integer)
        .unwrap_or(0);
    let mut through = st
        .get("lastReadThroughSeq")
        .and_then(js_safe_integer)
        .unwrap_or(0);
    let first_unseen_buffered = unread
        .iter()
        .copied()
        .filter(|&seq| seq > through && !seen.contains(&seq))
        .min();
    match first_unseen_buffered {
        Some(stop) => through = through.max((stop - 1).min(last_unread)),
        None => through = through.max(last_unread),
    }
    through
}

/// Compute `readThroughSeq` for a raw conversation value overlayed with process receipts.
pub(crate) fn through_of(context: &RuntimeContext, key: &str, conv: &Value) -> i64 {
    let mut with_receipts = conv.clone();
    attach_receipts(context, key, &mut with_receipts);
    read_through_seq(&with_receipts)
}

/// Compute `readThroughSeq` for a typed `Conversation` overlayed with process receipts.
pub(crate) fn through_of_conv(context: &RuntimeContext, key: &str, conv: &Conversation) -> i64 {
    through_of(context, key, &conv.to_value())
}

fn packet_seq_list(packet: &Value, field: &str) -> Vec<i64> {
    packet
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| js_safe_integer(&m["seq"]))
        .collect()
}

fn packet_array_len(packet: &Value, field: &str) -> usize {
    packet
        .get(field)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Build the raw (unredacted) wake message snapshot packet for `conv_typed`, honoring `wakeMaxChars`,
/// `wakeMessageLimit`, and `wakeRecentLimit` from `cfg`.
pub(crate) fn build_wake_snapshot_conv(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    conv_typed: &Conversation,
) -> Option<Value> {
    let context_cfg = crate::config::social_v2(cfg).context;
    if !context_cfg.inline_wake_messages
        || (!tool_enabled(cfg, "getUnread") && !tool_enabled(cfg, "getRecent"))
    {
        return None;
    }
    let unread = conv_typed.unread_values();
    let conv_val = conv_typed.to_value();
    let conv = &conv_val;
    let max_chars = context_cfg.wake_max_chars;
    let max_unread = context_cfg.wake_message_limit;
    let max_recent = context_cfg.wake_recent_limit;
    let mut packet = json!({
        "messages": [],
        "recent": [],
        "unreadCount": unread.len(),
        "includedUnreadCount": 0,
        "readThroughSeq": through_of_conv(context, key, conv_typed),
        "partial": !unread.is_empty(),
    });
    let seen_before = receipts_of(context, key, conv);
    let candidate_through = |packet: &Value| {
        let mut offered = conv.clone();
        let mut seen = seen_before.clone();
        seen.extend(packet_seq_list(packet, "messages"));
        seen.extend(packet_seq_list(packet, "recent"));
        offered["modelSeenSeqs"] = json!(seen);
        read_through_seq(&offered)
    };
    let add = |field: &str, message: &Value, packet: &mut Value| {
        let previous = packet["readThroughSeq"].clone();
        if let Some(arr) = packet.get_mut(field).and_then(Value::as_array_mut) {
            let rendered = crate::voice_stt::render_message_with_cfg(cfg, message);
            arr.push(crate::model_view::compact_model_message(rendered.as_ref()));
        }
        let msg_count = packet_array_len(packet, "messages");
        packet["includedUnreadCount"] = json!(msg_count);
        packet["partial"] = json!(msg_count < unread.len());
        packet["readThroughSeq"] = json!(candidate_through(packet));
        if packet.to_string().encode_utf16().count() <= max_chars {
            return true;
        }
        if let Some(arr) = packet.get_mut(field).and_then(Value::as_array_mut) {
            arr.pop();
        }
        let msg_count = packet_array_len(packet, "messages");
        packet["includedUnreadCount"] = json!(msg_count);
        packet["partial"] = json!(msg_count < unread.len());
        packet["readThroughSeq"] = previous;
        false
    };
    if tool_enabled(cfg, "getUnread") {
        for message in unread.iter().take(max_unread) {
            if !add("messages", message, &mut packet) {
                break;
            }
        }
    }
    if tool_enabled(cfg, "getRecent") {
        let recent: Vec<_> = conv["recentMessages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| {
                js_safe_integer(&m["seq"]).is_none() || !unread.iter().any(|u| u["seq"] == m["seq"])
            })
            .collect();
        for message in recent.iter().rev().take(max_recent) {
            if !add("recent", message, &mut packet) {
                break;
            }
        }
        if let Some(arr) = packet.get_mut("recent").and_then(Value::as_array_mut) {
            arr.reverse();
        }
    }
    Some(packet)
}

#[cfg(test)]
pub(crate) fn build_wake_snapshot(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    conv: &Value,
) -> Option<Value> {
    let conv_typed = Conversation::from_value(conv).unwrap_or_default();
    build_wake_snapshot_conv(context, cfg, key, &conv_typed)
}

/// Receipts this process holds for a conversation record (token epoch taken from the record itself).
#[cfg(test)]
pub(crate) fn receipts_for(context: &RuntimeContext, key: &str, conv: &Value) -> Vec<i64> {
    receipts_of(context, key, conv)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_fixture(label: &str) -> (std::path::PathBuf, RuntimeContext) {
        let root = std::env::temp_dir().join(crate::turn_ledger::mint_id(label));
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-wake-snapshot-token"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    #[test]
    fn wake_snapshot_count_limits_follow_js_number_coercion() {
        let (root, context) = runtime_fixture("rbridge-wake-count-");
        let conv = json!({
            "agentToken": "wake-number-count-test",
            "unread": (1..=105).map(|seq| json!({"seq":seq})).collect::<Vec<_>>(),
            "recentMessages": (201..=225).map(|seq| json!({"seq":seq})).collect::<Vec<_>>(),
            "lastUnreadSeq": 105,
            "lastReadThroughSeq": 0
        });
        for (value, unread_count, recent_count) in [
            (json!("2"), 2, 2),
            (json!("0"), 1, 0),
            (json!(""), 1, 0),
            (json!(" 12 "), 12, 12),
            (json!("abc"), 12, 4),
            (json!("NaN"), 12, 4),
            (json!("Infinity"), 12, 4),
            (json!("-Infinity"), 12, 4),
            (json!("1e309"), 12, 4),
            (json!(null), 12, 4),
            (json!(true), 1, 1),
            (json!(false), 1, 0),
            (json!("1.5"), 2, 2),
            (json!("-2"), 1, 0),
            (json!("250"), 100, 20),
            (json!("0x10"), 16, 16),
            (json!("0b10"), 2, 2),
            (json!("0o10"), 8, 8),
            (json!("1.2e1"), 12, 12),
            (json!("\u{feff}\u{2028}12\u{a0}"), 12, 12),
            (json!([]), 1, 0),
            (json!(["2"]), 2, 2),
            (json!({}), 12, 4),
        ] {
            let cfg = json!({"socialV2":{"context":{
                "wakeMessageLimit": value, "wakeRecentLimit": value, "wakeMaxChars": 20000
            }}});
            let packet =
                build_wake_snapshot(&context, &cfg, "private:wake-number-count", &conv).unwrap();
            assert_eq!(
                packet["messages"].as_array().unwrap().len(),
                unread_count,
                "unread limit {value}"
            );
            assert_eq!(
                packet["recent"].as_array().unwrap().len(),
                recent_count,
                "recent limit {value}"
            );
            assert_eq!(packet["messages"][0]["seq"], 1);
            assert_eq!(packet["readThroughSeq"], unread_count);
            assert_eq!(packet["partial"], true);
            if recent_count > 0 {
                assert_eq!(packet["recent"][0]["seq"], 226 - recent_count);
                assert_eq!(packet["recent"][recent_count - 1]["seq"], 225);
            }
        }
        let missing =
            build_wake_snapshot(&context, &json!({}), "private:wake-number-count", &conv).unwrap();
        assert_eq!(missing["includedUnreadCount"], 12);
        assert_eq!(missing["recent"].as_array().unwrap().len(), 4);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wake_snapshot_character_limit_follows_js_number_coercion() {
        let (root, context) = runtime_fixture("rbridge-wake-chars-");
        let conv = json!({
            "agentToken": "wake-number-budget-test",
            "unread": (1..=3).map(|seq| json!({"seq":seq,"text":"x".repeat(200)})).collect::<Vec<_>>(),
            "recentMessages": [],
            "lastUnreadSeq": 3,
            "lastReadThroughSeq": 0
        });
        for (value, included, budget) in [
            (json!("500"), 1, 500),
            (json!("0"), 1, 500),
            (json!(""), 1, 500),
            (json!(" 12 "), 1, 500),
            (json!(" 700 "), 2, 700),
            (json!("abc"), 3, 6000),
            (json!("NaN"), 3, 6000),
            (json!("Infinity"), 3, 6000),
            (json!("-Infinity"), 3, 6000),
            (json!("1e309"), 3, 6000),
            (json!(null), 3, 6000),
            (json!(true), 1, 500),
            (json!(false), 1, 500),
        ] {
            let cfg = json!({"socialV2":{"context":{"wakeMaxChars":value,"wakeRecentLimit":"0"}}});
            let packet =
                build_wake_snapshot(&context, &cfg, "private:wake-number-budget", &conv).unwrap();
            assert_eq!(
                packet["includedUnreadCount"], included,
                "character limit {value}"
            );
            assert_eq!(packet["readThroughSeq"], included, "character limit {value}");
            assert_eq!(packet["partial"], included < 3, "character limit {value}");
            assert!(
                packet.to_string().encode_utf16().count() <= budget,
                "character limit {value}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn note_receipts_retains_buffered_unsafe_process_receipts() {
        let (root, context) = runtime_fixture("rbridge-receipts-unsafe-");
        let key = "private:14";
        let unsafe_seq = 9_007_199_254_740_992_i64;
        let mut conv = json!({
            "agentToken": "ticket-14-in-memory-numeric-receipt-test",
            "unread": [{ "seq": 1.0 }, { "seq": unsafe_seq }, { "seq": 2 }],
            "lastUnreadSeq": 2,
            "lastReadThroughSeq": 0
        });
        let epoch = epoch_of(&conv);
        set_receipts(&context, key, &epoch, vec![1, unsafe_seq, 3]);
        let unread = conv["unread"].as_array().unwrap().clone();
        note_receipts(
            &context,
            key,
            &conv,
            &unread,
            &[
                json!({ "seq": unsafe_seq }),
                json!({ "seq": 1.5 }),
                json!({ "seq": 0 }),
                json!({ "seq": 4 }),
            ],
        );
        assert_eq!(
            receipts_for(&context, key, &conv),
            vec![1, unsafe_seq],
            "retains matching existing process receipts, including unsafe ones, and prunes evicted receipts"
        );
        attach_receipts(&context, key, &mut conv);
        assert_eq!(
            read_through_seq(&conv),
            1,
            "an unseen buffered safe seq stops the cursor"
        );

        note_receipts(&context, key, &conv, &unread, &[json!({ "seq": 2.0 })]);
        attach_receipts(&context, key, &mut conv);
        assert_eq!(receipts_for(&context, key, &conv), vec![1, 2, unsafe_seq]);
        assert_eq!(read_through_seq(&conv), 2);

        note_receipts(&context, key, &conv, &[json!({ "seq": 2 })], &[]);
        assert_eq!(receipts_for(&context, key, &conv), vec![2]);
        conv["agentToken"] = json!("ticket-14-rotated-numeric-receipt-test");
        assert_eq!(receipts_for(&context, key, &conv), Vec::<i64>::new());
        note_receipts(
            &context,
            key,
            &conv,
            &[json!({ "seq": unsafe_seq })],
            &[json!({ "seq": unsafe_seq })],
        );
        assert_eq!(
            receipts_for(&context, key, &conv),
            Vec::<i64>::new(),
            "an unsafe seq cannot create a new receipt, including after token rotation"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preview_wake_snapshot_matches_build_wake_snapshot_conv_and_grants_zero_receipts() {
        use crate::briefing::WakeSnapshot;

        let (root, context) = runtime_fixture("rbridge-preview-parity-");
        let key = "group:4242";
        let conv_val = json!({
            "agentToken": "epoch-preview-parity",
            "unread": [
                {"seq": 1, "sender": "A", "userId": "101", "text": "hello", "time": 1000, "isSelf": false},
                {"seq": 2, "sender": "B", "userId": "102", "text": "world", "time": 1001, "isSelf": false}
            ],
            "recentMessages": [
                {"seq": 0, "sender": "Self", "userId": "9001", "text": "prev", "time": 900, "isSelf": true}
            ],
            "lastUnreadSeq": 2,
            "lastReadThroughSeq": 0
        });
        let cfg = json!({
            "socialV2": {
                "context": {"inlineWakeMessages": true, "wakeMessageLimit": 12, "wakeRecentLimit": 4}
            }
        });
        let conv = Conversation::from_value(&conv_val).unwrap();
        let direct = build_wake_snapshot_conv(&context, &cfg, key, &conv);
        let preview = crate::briefing::PreviewWakeSnapshot {
            context: &context,
            cfg: &cfg,
            conversation: Some(&conv),
        };
        let fetched = preview.fetch(key, "epoch-preview-parity", "turn-1").unwrap();
        assert_eq!(fetched, direct);
        assert_eq!(receipts_for(&context, key, &conv_val), Vec::<i64>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn read_through_seq_advances_past_outbound_reply_gaps_when_buffered_unread_is_seen() {
        let with_gap_all_seen = json!({
            "unread": [
                { "seq": 1 },
                { "seq": 3 },
                { "seq": 5 }
            ],
            "modelSeenSeqs": [1, 3, 5],
            "lastUnreadSeq": 5,
            "lastReadThroughSeq": 0
        });
        assert_eq!(read_through_seq(&with_gap_all_seen), 5);

        let with_unseen_after_gap = json!({
            "unread": [
                { "seq": 1 },
                { "seq": 3 },
                { "seq": 5 }
            ],
            "modelSeenSeqs": [1, 5],
            "lastUnreadSeq": 5,
            "lastReadThroughSeq": 0
        });
        assert_eq!(read_through_seq(&with_unseen_after_gap), 2);
    }
}
