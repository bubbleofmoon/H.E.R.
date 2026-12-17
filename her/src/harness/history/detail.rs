//! One exact QQ detail. Only a genuine transport miss may enter the legacy
//! projection / gateway path. The harness stores a receipt for later delivery.
use super::{Anchor, Message, Reader};
use crate::harness::store::verbatim::{self, read::Detail};
use crate::runtime::RuntimeContext;
use serde_json::{json, Value};

const TOOL: &str = "qq_get_message_detail";
const DENIED: &str = "message unavailable";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Selector {
    Local(i64),
    Transport(String),
}

impl Selector {
    pub(crate) fn parse(seq: Option<i64>, id: Option<String>) -> Option<Self> {
        match (seq, id) {
            (Some(n), None) if n > 0 => Some(Self::Local(n)),
            (None, Some(id)) if !id.trim().is_empty() && id.trim() == id => {
                Some(Self::Transport(id))
            }
            _ => None,
        }
    }

    fn from_args(args: &Value) -> Option<Self> {
        match (args.get("seq"), args.get("messageId")) {
            (Some(seq), None) => Self::parse(Some(seq.as_i64()?), None),
            (None, Some(id)) => Self::parse(
                None,
                Some(match id {
                    Value::String(s) => s.clone(),
                    _ => id.as_i64()?.to_string(),
                }),
            ),
            _ => None,
        }
    }

    pub(crate) fn packet(&self, key: &str, info: Value) -> Value {
        let mut packet = json!({"ok":true,"key":key});
        match self {
            Self::Local(seq) => packet["seq"] = json!(seq),
            // Echo only a verified, visible transport identifier.
            Self::Transport(_) => packet["messageId"] = info["messageId"].clone(),
        }
        packet["info"] = info;
        packet
    }
}

pub(crate) fn valid(args: &Value) -> bool {
    Selector::from_args(args).is_some()
}

pub(crate) fn authorize(context: &RuntimeContext, key: &str, token: &str) -> Result<Value, String> {
    Ok(super::super::tools::read_authority(context, key, token, TOOL)?.0)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Local(Message),
    Legacy(String),
    Unavailable,
}

/// Each phase opens its own read snapshot. An opaque label can be shown
/// to the model alongside the local sequence, never sent to OneBot.
pub(crate) fn source(
    context: &RuntimeContext,
    key: &str,
    reader: &Reader<'_>,
    selector: &Selector,
) -> Result<Source, String> {
    let detail = match selector {
        Selector::Local(seq) => reader.sequence(*seq)?,
        Selector::Transport(id) => reader.transport(id)?,
    };
    Ok(match detail {
        Detail::Found(row) => Source::Local(row),
        Detail::LegacyMiss
            if matches!(selector,Selector::Transport(id)
            if !id.starts_with("her_id_") && !id.contains(crate::model_view::REDACTION)
                && !id.contains("[REDACTED]") && !id.contains("***") && reader.visible(id) == *id) =>
        {
            Source::Legacy(verbatim::reply_epoch(context, key)?)
        }
        _ => Source::Unavailable,
    })
}

pub(crate) fn local_info(message: &Message, cfg: &Value) -> Value {
    let mut info = json!({
        "sender":message.sender,"userId":message.sender_id,"messageId":message.message_id,
        "seq":message.seq,"text":message.text,"time":message.at_ms,"direction":message.direction
    });
    limit_text(&mut info, cfg, true);
    info
}

/// A pre-clipped legacy field has no trustworthy visible total. The completeness
/// bit can survive filtering, the raw length cannot.
pub(crate) fn limit_text(info: &mut Value, cfg: &Value, complete: bool) {
    let text = info["text"].as_str().unwrap_or("");
    let units = text.encode_utf16().count();
    let cap = crate::inbound_text::full_text_cap(cfg) as usize;
    if units > cap {
        let mut used = 0;
        let chars = text
            .chars()
            .take_while(|c| {
                used += c.len_utf16();
                used <= cap
            })
            .count();
        info["text"] = json!(crate::model_view::truncate_chars(text, chars));
    }
    info["textTruncated"] = json!(!complete || units > cap);
    if complete {
        info["textChars"] = json!(units);
    }
}

fn legacy_visible(reader: &Reader<'_>, packet: &Value, id: &str) -> bool {
    let info = &packet["info"];
    info.is_null()
        || (packet["messageId"] == id
            && info["messageId"] == id
            && ["sender", "text", "userId"]
                .iter()
                .all(|name| info[*name].as_str().is_none_or(|s| reader.visible(s) == s))
            && info["forwardIds"].as_array().is_none_or(|ids| {
                ids.iter()
                    .all(|id| id.as_str().is_some_and(|s| reader.visible(s) == s))
            }))
}

fn outcome(mut packet: Value, binding: Option<Value>, cap: usize) -> Result<Value, String> {
    let wrap = |packet: &Value| {
        let mut value = super::super::tools::text(&packet.to_string(), false);
        if let Some(proof) = &binding {
            value["_meta"]["herHistory"] = proof.clone();
        }
        value
    };
    let value = wrap(&packet);
    if value.to_string().chars().count() <= cap {
        return Ok(value);
    }
    let text = packet["info"]["text"].as_str().ok_or(DENIED)?.to_string();
    packet["info"]["textTruncated"] = json!(true);
    super::fit_text(&text, cap, |shortened| {
        packet["info"]["text"] = json!(shortened);
        wrap(&packet)
    })
    .ok_or_else(|| DENIED.into())
}

pub(crate) fn lookup(
    context: &RuntimeContext,
    args: &Value,
    recorded: bool,
) -> Result<Value, String> {
    let mut restore_gate = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let key = args["key"].as_str().ok_or(DENIED)?;
    let token = args["token"].as_str().ok_or(DENIED)?;
    let selector = Selector::from_args(args).ok_or(DENIED)?;
    let check = || super::super::tools::read_authority(context, key, token, TOOL);
    let (cfg, profile) = check()?;
    let view = crate::model_view::with_blacklist_checked(context, &cfg)?;
    let selected = source(context, key, &Reader::open(context, key, &view)?, &selector)?;
    let mut proof =
        json!({"key":key,"profile":profile,"generation":crate::social_state::generation(token)});
    let packet = match &selected {
        Source::Local(message) => {
            proof["detail"] = json!(message.anchor());
            selector.packet(key, local_info(message, &cfg))
        }
        Source::Legacy(epoch) => {
            // Release the shared restore gate before external console HTTP I/O so an in-flight
            // detail lookup cannot starve restore's exclusive gate acquisition, then reacquire
            // and verify the restore generation, authority, source, and visibility did not change.
            let Selector::Transport(id) = &selector else {
                return Err(DENIED.into());
            };
            let pre_restore_gen =
                crate::console_auth::restore_generation(context).map_err(|_| DENIED)?;
            drop(restore_gate);
            let packet = crate::qq_tools::legacy_message_detail(context, key, token, id)?;
            restore_gate = crate::restore::writer_gate_shared(context)?;
            if crate::restore::recovery_pending(context) {
                return Err(crate::restore::RECOVERY_REASON.into());
            }
            if crate::console_auth::restore_generation(context).map_err(|_| DENIED)?
                != pre_restore_gen
            {
                return Err(DENIED.into());
            }
            proof["legacy"] = json!(epoch);
            packet
        }
        Source::Unavailable => selector.packet(key, Value::Null),
    };
    let latest = crate::model_view::with_blacklist_checked(context, &cfg)?;
    let reader = Reader::open(context, key, &latest)?;
    if packet["key"] != key || selected != source(context, key, &reader, &selector)? {
        return Err(DENIED.into());
    }
    if let (Source::Legacy(_), Selector::Transport(id)) = (&selected, &selector) {
        if !legacy_visible(&reader, &packet, id)
            || !verbatim::read::available(context, key, Some(id), packet["info"]["seq"].as_i64())?
        {
            return Err(DENIED.into());
        }
    }
    let result = outcome(
        packet,
        recorded.then_some(proof),
        super::super::Limits::from_config(&cfg).tool_result_chars,
    )?;
    if crate::restore::recovery_pending(context) || check()? != (cfg, profile) {
        return Err(DENIED.into());
    }
    let _ = restore_gate;
    Ok(result)
}

pub(super) fn replay_with_view(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    binding: &Value,
    packet: Value,
    cap: usize,
) -> Result<Value, String> {
    if packet["key"] != key {
        return Err(DENIED.into());
    }
    if !packet["info"].is_null() {
        let reader = Reader::open(context, key, view)?;
        if let Some(link) = binding.get("detail") {
            let anchor: Anchor = serde_json::from_value(link.clone()).map_err(|_| DENIED)?;
            let Some(message) = reader.pinned(&[anchor])?.messages.into_iter().next() else {
                return Err(DENIED.into());
            };
            let current = local_info(&message, view);
            let saved = &packet["info"];
            let text = saved["text"].as_str().ok_or(DENIED)?;
            if current["sender"] != saved["sender"]
                || current["userId"] != saved["userId"]
                || current["messageId"] != saved["messageId"]
                || current["seq"] != saved["seq"]
                || current["textChars"] != saved["textChars"]
                || (current["text"] != text
                    && !(saved["textTruncated"] == true
                        && text.strip_suffix('…').is_some_and(|start| {
                            current["text"]
                                .as_str()
                                .is_some_and(|s| s.starts_with(start))
                        })))
            {
                return Err(DENIED.into());
            }
        } else {
            let id = packet["messageId"].as_str().ok_or(DENIED)?;
            let origin = source(context, key, &reader, &Selector::Transport(id.to_string()))?;
            if !matches!(origin,Source::Legacy(epoch) if binding["legacy"]==epoch)
                || !legacy_visible(&reader, &packet, id)
                || !verbatim::read::available(
                    context,
                    key,
                    Some(id),
                    packet["info"]["seq"].as_i64(),
                )?
            {
                return Err(DENIED.into());
            }
        }
    }
    outcome(packet, None, cap)
}
