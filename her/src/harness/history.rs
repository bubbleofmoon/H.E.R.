//! Conversation-scoped exact history, separate from distilled memory.
pub(crate) mod anchor;
pub(crate) mod detail;
pub(crate) mod index;

use super::store::verbatim::read::{Anchor, Message, Reader, Window};
use crate::runtime::RuntimeContext;
use jiff::civil::Date;
use serde_json::{json, Value};

fn date(value: &Value) -> Option<Date> {
    let text = value.as_str()?;
    let date = text.parse::<Date>().ok()?;
    (text == date.to_string()).then_some(date)
}

const RECEIPT_VERSION: u64 = 2;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
enum HistorySelector {
    Around {
        #[serde(rename = "aroundSeq")]
        around_seq: i64,
        radius: usize,
    },
    Range {
        #[serde(rename = "fromSeq")]
        from_seq: i64,
        #[serde(rename = "toSeq")]
        to_seq: i64,
    },
    Search {
        #[serde(skip_serializing_if = "Option::is_none")]
        keyword: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speaker: Option<String>,
        #[serde(rename = "fromDate", skip_serializing_if = "Option::is_none")]
        from_date: Option<String>,
        #[serde(rename = "toDate", skip_serializing_if = "Option::is_none")]
        to_date: Option<String>,
    },
}

impl HistorySelector {
    fn from_args(args: &Value) -> Option<Self> {
        if !valid(args) {
            return None;
        }
        if let Some(around_seq) = args["aroundSeq"].as_i64() {
            return Some(Self::Around {
                around_seq,
                radius: args["radius"].as_u64().unwrap_or(3) as usize,
            });
        }
        if let (Some(from_seq), Some(to_seq)) =
            (args["fromSeq"].as_i64(), args["toSeq"].as_i64())
        {
            return Some(Self::Range { from_seq, to_seq });
        }
        Some(Self::Search {
            keyword: args["keyword"].as_str().map(str::to_owned),
            speaker: args["speaker"].as_str().map(|s| s.trim().to_owned()),
            from_date: args["fromDate"].as_str().map(str::to_owned),
            to_date: args["toDate"].as_str().map(str::to_owned),
        })
    }

    fn valid_receipt(&self, center: Option<i64>) -> bool {
        match self {
            Self::Around { around_seq, radius } => {
                *around_seq >= 1 && *radius <= 9 && center == Some(*around_seq)
            }
            Self::Range { from_seq, to_seq } => {
                *from_seq >= 1 && *from_seq <= *to_seq && center.is_none()
            }
            Self::Search {
                keyword,
                speaker,
                from_date,
                to_date,
            } => {
                if center.is_some()
                    || (keyword.is_none()
                        && speaker.is_none()
                        && from_date.is_none()
                        && to_date.is_none())
                {
                    return false;
                }
                let from = from_date.as_deref().and_then(|s| date(&Value::String(s.into())));
                let to = to_date.as_deref().and_then(|s| date(&Value::String(s.into())));
                speaker.as_deref().is_none_or(|n| !n.trim().is_empty())
                    && keyword
                        .as_deref()
                        .is_none_or(|k| !her_memory::segment(k).is_empty())
                    && (from_date.is_none() || from.is_some())
                    && (to_date.is_none() || to.is_some())
                    && !matches!((from, to), (Some(a), Some(b)) if a > b)
            }
        }
    }

    fn matches(&self, message: &Message, cfg: &Value) -> bool {
        match self {
            Self::Around { around_seq, radius } => {
                let width = (2usize.saturating_mul(*radius).saturating_add(1)).min(20) as i64;
                let from = (around_seq - width / 2).max(1);
                let to = around_seq.saturating_add((width - 1) / 2);
                message.seq >= from && message.seq <= to
            }
            Self::Range { from_seq, to_seq } => {
                message.seq >= *from_seq && message.seq <= *to_seq
            }
            Self::Search {
                keyword,
                speaker,
                from_date,
                to_date,
            } => {
                if let Some(name) = speaker.as_deref().map(str::trim) {
                    if name.contains(crate::model_view::REDACTION)
                        || name.contains("[REDACTED]")
                        || name.contains("***")
                        || (name != message.sender && Some(name) != message.sender_id.as_deref())
                    {
                        return false;
                    }
                }
                let zone = crate::local_time::configured_zone(cfg);
                let from = from_date.as_deref().and_then(|s| date(&Value::String(s.into())));
                let to = to_date.as_deref().and_then(|s| date(&Value::String(s.into())));
                let day = crate::local_time::at(message.at_ms, &zone).date();
                if !(from.is_none_or(|start| start <= day) && to.is_none_or(|end| day <= end)) {
                    return false;
                }
                if let Some(kw) = keyword.as_deref() {
                    let mut terms = her_memory::segment(kw);
                    terms.sort_unstable();
                    terms.dedup();
                    if terms.is_empty() {
                        return false;
                    }
                    let words = her_memory::segment(
                        &message
                            .text
                            .replace(crate::model_view::REDACTION, " ")
                            .replace("[REDACTED]", " ")
                            .replace("***", " "),
                    );
                    if !terms.iter().all(|term| words.contains(term)) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// The shared schema has already checked types, bounds and the allowed field names.
pub(crate) fn valid(args: &Value) -> bool {
    if ["limit", "radius", "aroundSeq", "fromSeq", "toSeq"]
        .iter()
        .any(|field| args.get(field).is_some_and(|value| !value.is_i64()))
    {
        return false;
    }
    let around = args.get("aroundSeq").is_some();
    let range = args.get("fromSeq").is_some() || args.get("toSeq").is_some();
    let search = ["keyword", "speaker", "fromDate", "toDate"]
        .iter()
        .any(|field| args.get(field).is_some());
    if !around && args.get("radius").is_some() {
        return false;
    }
    match (around, range, search) {
        (true, false, false) => true,
        (false, true, false) => matches!((args["fromSeq"].as_i64(), args["toSeq"].as_i64()),
            (Some(from), Some(to)) if from <= to),
        (false, false, true) => {
            let from = date(&args["fromDate"]);
            let to = date(&args["toDate"]);
            args.get("speaker")
                .is_none_or(|value| value.as_str().is_some_and(|name| !name.trim().is_empty()))
                && args
                    .get("keyword")
                    .is_none_or(|value| value.as_str().is_some_and(|text| !her_memory::segment(text).is_empty()))
                && (args.get("fromDate").is_none() || from.is_some())
                && (args.get("toDate").is_none() || to.is_some())
                && !matches!((from, to), (Some(a), Some(b)) if a > b)
        }
        _ => false,
    }
}

fn select(reader: &Reader<'_>, cfg: &Value, args: &Value) -> Result<Window, String> {
    let limit = args["limit"].as_u64().unwrap_or(20) as usize;
    if let Some(seq) = args["aroundSeq"].as_i64() {
        let radius = args["radius"].as_u64().unwrap_or(3) as usize;
        return reader.around(seq, limit.min(2 * radius + 1));
    }
    if let (Some(from), Some(to)) = (args["fromSeq"].as_i64(), args["toSeq"].as_i64()) {
        return reader.range(from, to, limit);
    }
    let speaker = args["speaker"].as_str().map(str::trim);
    let from = date(&args["fromDate"]);
    let to = date(&args["toDate"]);
    let zone = crate::local_time::configured_zone(cfg);
    reader.matching(args["keyword"].as_str(), limit, |message| {
        if let Some(name) = speaker {
            if name.contains(crate::model_view::REDACTION)
                || name.contains("[REDACTED]")
                || name.contains("***")
                || (name != message.sender && Some(name) != message.sender_id.as_deref())
            {
                return false;
            }
        }
        let day = crate::local_time::at(message.at_ms, &zone).date();
        from.is_none_or(|start| start <= day) && to.is_none_or(|end| day <= end)
    })
}

fn row(m: &Message) -> Value {
    json!({
        "seq":m.seq,"messageId":m.message_id,"time":m.at_ms,"direction":m.direction,
        "userId":m.sender_id,"sender":m.sender,"text":m.text,
    })
}

fn packet(window: &Window, shortened: bool, binding: Option<&Value>) -> Value {
    let messages: Vec<_> = window.messages.iter().map(row).collect();
    let a = window.availability;
    let missing = shortened || a.uncaptured || a.pruned || a.cleared || a.missing;
    let packet = json!({"messages":messages,"earliestSeq":window.earliest,"availability":a,
        "partial":missing && !messages.is_empty(),"unavailable":missing && messages.is_empty()});
    let mut outcome = super::tools::text(&packet.to_string(), false);
    if let Some(binding) = binding {
        outcome["_meta"]["herHistory"] = binding.clone();
        outcome["_meta"]["herHistory"]["anchors"] = json!(window
            .messages
            .iter()
            .map(Message::anchor)
            .collect::<Vec<_>>());
    }
    outcome
}

/// Count both JSON layers, including string escapes and receipt metadata.
/// Preserve the requested center (or first match), then trim only that row's visible text.
fn render(
    mut window: Window,
    center: Option<i64>,
    cap: usize,
    binding: Option<&Value>,
    mut shortened: bool,
) -> Result<Value, String> {
    let fits = |value: &Value| value.to_string().chars().count() <= cap;
    loop {
        let value = packet(&window, shortened, binding);
        if window.messages.is_empty() {
            return fits(&value)
                .then_some(value)
                .ok_or_else(|| "history unavailable".into());
        }
        if fits(&value) {
            return Ok(value);
        }
        shortened = true;
        let last = window.messages.len() - 1;
        if last == 0 {
            break;
        }
        let left = center
            .is_some_and(|seq| seq - window.messages[0].seq > window.messages[last].seq - seq);
        window.messages.remove(if left { 0 } else { last });
    }
    let original = std::mem::take(&mut window.messages[0].text);
    if let Some(best) = fit_text(&original, cap, |shortened| {
        window.messages[0].text = shortened;
        packet(&window, true, binding)
    }) {
        return Ok(best);
    }
    // Oversized identifiers and sender names cannot safely be shortened.
    window.messages.clear();
    let empty = packet(&window, true, binding);
    fits(&empty)
        .then_some(empty)
        .ok_or_else(|| "history unavailable".into())
}

fn fit_text(original: &str, cap: usize, mut packet: impl FnMut(String) -> Value) -> Option<Value> {
    let mut low = 1;
    let mut high = original.chars().count().min(cap);
    let mut best = None;
    while low <= high {
        let mid = (low + high) / 2;
        let value = packet(crate::model_view::truncate_chars(original, mid));
        if value.to_string().chars().count() <= cap {
            best = Some(value);
            low = mid + 1;
        } else {
            high = mid - 1;
        }
    }
    best
}

pub(crate) fn lookup(
    context: &RuntimeContext,
    args: &Value,
    recorded: bool,
) -> Result<Value, String> {
    let _restore_gate = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let key = args["key"].as_str().ok_or("missing conversation")?;
    let token = args["token"].as_str().ok_or("missing token")?;
    let selector = HistorySelector::from_args(args).ok_or("invalid history selector")?;
    let authorize = || super::tools::read_authority(context, key, token, "history_lookup");
    let (cfg, profile) = authorize()?;
    let view = crate::model_view::with_blacklist_checked(context, &cfg)?;
    let reader = Reader::open(context, key, &view)?;
    let window = select(&reader, &cfg, args)?;
    let center = args["aroundSeq"].as_i64();
    let binding = recorded.then(|| json!({
        "v": RECEIPT_VERSION,
        "key": key,
        "profile": profile,
        "generation": crate::social_state::generation(token),
        "center": center,
        "selector": selector,
    }));
    let links: Vec<_> = window.messages.iter().map(Message::anchor).collect();
    // A long search can outlive both visibility changes and retention. Reopen
    // only the selected identities, without running the search a second time.
    let current = crate::model_view::with_blacklist_checked(context, &cfg)?;
    let fresh = Reader::open(context, key, &current)?.pinned(&links)?;
    if fresh.messages != window.messages || fresh.earliest != window.earliest {
        return Err("history changed".into());
    }
    let cap = super::Limits::from_config(&cfg).tool_result_chars;
    let result = render(window, center, cap, binding.as_ref(), false)?;
    if crate::restore::recovery_pending(context) || authorize()? != (cfg, profile) {
        return Err("tool authority changed".into());
    }
    Ok(result)
}

/// Replay never repeats a search or grows a clipped result. The receipt stays
/// only in the canonical tool fact. Legacy facts lack proof and cannot grant a read.
#[cfg(test)]
pub(super) fn replay(
    context: &RuntimeContext,
    key: &str,
    tool: &str,
    text: &str,
    cap: usize,
) -> Result<Value, String> {
    let raw_cfg = context
        .load_config()
        .map_err(|_| "history unavailable".to_string())?;
    let (view, _, blacklist_items) = crate::model_view::with_blacklist_snapshot(context, &raw_cfg)?;
    replay_with_view(
        context,
        key,
        tool,
        Some(&raw_cfg),
        Some(&blacklist_items),
        &view,
        text,
        cap,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn replay_with_view(
    context: &RuntimeContext,
    key: &str,
    tool: &str,
    expected_raw_cfg: Option<&Value>,
    expected_blacklist: Option<&[Value]>,
    view: &Value,
    text: &str,
    cap: usize,
) -> Result<Value, String> {
    let denied = "history unavailable";
    let _restore_gate = crate::restore::writer_gate_shared(context).map_err(|_| denied)?;
    if crate::restore::recovery_pending(context) {
        return Err(denied.into());
    }
    let saved: Value = serde_json::from_str(text).map_err(|_| denied)?;
    let binding = &saved["_meta"]["herHistory"];
    let token = crate::social_state::token(context, key)
        .map_err(|_| denied)?
        .ok_or(denied)?;
    let authorize = || super::tools::read_authority(context, key, &token, tool);
    let (cfg, profile) = authorize()?;
    if expected_raw_cfg.is_some_and(|raw| raw != &cfg)
        || expected_blacklist.is_some_and(|items| {
            crate::model_view::merge_blacklist_items(&cfg, items.to_vec()) != *view
        })
    {
        return Err(denied.into());
    }
    if binding["key"] != key
        || binding["generation"] != crate::social_state::generation(&token)
        || binding["profile"] != json!(profile)
    {
        return Err(denied.into());
    }
    let packet: Value = serde_json::from_str(saved["content"][0]["text"].as_str().ok_or(denied)?)
        .map_err(|_| denied)?;
    let cap = cap.min(super::Limits::from_config(&cfg).tool_result_chars);
    let value = if tool == "qq_get_message_detail" {
        detail::replay_with_view(context, key, view, binding, packet, cap)?
    } else {
        replay_window(context, key, view, binding, packet, cap)?
    };
    if crate::restore::recovery_pending(context) || authorize()? != (cfg, profile) {
        return Err(denied.into());
    }
    Ok(value)
}

fn replay_window(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    binding: &Value,
    packet: Value,
    cap: usize,
) -> Result<Value, String> {
    let denied = "history unavailable";
    if binding["v"].as_u64() != Some(RECEIPT_VERSION) {
        return Err(denied.into());
    }
    let selector: HistorySelector =
        serde_json::from_value(binding["selector"].clone()).map_err(|_| denied)?;
    let center = binding["center"].as_i64();
    if (!binding["center"].is_null() && center.is_none()) || !selector.valid_receipt(center) {
        return Err(denied.into());
    }
    let rows = packet["messages"].as_array().ok_or(denied)?;
    let links: Vec<Anchor> =
        serde_json::from_value(binding["anchors"].clone()).map_err(|_| denied)?;
    if links.len() != rows.len() || links.len() > 20 {
        return Err(denied.into());
    }
    let mut window = Reader::open(context, key, view)?.pinned(&links)?;
    window.messages.retain_mut(|message| {
        if !selector.matches(message, view) {
            return false;
        }
        let Some(saved) = rows.iter().find(|r| r["seq"] == message.seq) else {
            return false;
        };
        if let Some(clipped) = saved["text"].as_str().and_then(|s| s.strip_suffix('…')) {
            if packet["partial"] == true && message.text.starts_with(clipped) {
                message.text = format!("{clipped}…");
            }
        }
        // A keyword, speaker or excerpt must not survive a change in visibility.
        row(message) == *saved
    });
    if center.is_some_and(|seq| !window.messages.iter().any(|m| m.seq == seq)) {
        window.messages.clear();
    }
    let old: super::store::verbatim::read::Availability =
        serde_json::from_value(packet["availability"].clone()).map_err(|_| denied)?;
    window.availability.uncaptured |= old.uncaptured;
    window.availability.pruned |= old.pruned;
    window.availability.cleared |= old.cleared;
    window.availability.missing |= old.missing || window.messages.len() != links.len();
    render(window, center, cap, None, packet["partial"] == true)
}
