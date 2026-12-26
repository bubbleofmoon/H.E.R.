//! Fit originals on a separate delivery copy. No probe encodes or copies an attachment.
use super::budget::{Destination, Request, Size, IMAGE_TOKENS};
use super::{RuntimeContext, ToolCall, TurnDelivery, TurnRequest};
use crate::media::visual::wake::{self, INLINE, RECENT, UNREAD, WAIT};
use crate::media::visual::{Batch, Kind, MAX_IMAGES, MAX_URI, MAX_VIDEOS};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

/// An ordinal is counted only within this turn. Providers can reuse read
/// IDs on later steps. Explicit image responses may add extra user messages.
struct Call {
    ordinal: usize,
    id: String,
    name: String,
}

struct Row {
    seq: i64,
    shown: Value,
    required: u16,
    call: Option<Arc<Call>>,
    start: usize,
    count: usize,
}

struct Pending {
    row: Row,
    sources: Vec<Value>,
}

pub(super) struct Wake {
    inbox: wake::Channel,
    opening: Option<wake::Inbox>,
    guard: Arc<wake::Guard>,
    pub batch: Batch,
    ordinal: usize,
    pending: Vec<Pending>,
    rows: Vec<Row>,
}

fn packet(outcome: &Value) -> Option<Value> {
    if outcome["isError"] == true {
        return None;
    }
    let [text] = outcome["content"].as_array()?.as_slice() else {
        return None;
    };
    if text["type"] != "text" {
        return None;
    }
    let packet: Value = serde_json::from_str(text["text"].as_str()?).ok()?;
    (packet["ok"] == true).then_some(packet)
}

fn read(packet: &Value, name: &str, guard: &wake::Guard) -> Option<(&'static str, u16)> {
    match name {
        "qq_get_unread_messages" => Some(("messages", UNREAD)),
        "qq_wait_for_messages" => match packet["purpose"].as_str()? {
            "messages" if packet["arrived"] == true => Some(("newMessages", WAIT | RECENT)),
            "reply" => Some((
                "newMessages",
                WAIT | if guard.allows(UNREAD) { UNREAD } else { RECENT },
            )),
            _ => None,
        },
        _ if packet["held"] == true && packet["reviseRequired"] == true => {
            Some(("newMessages", UNREAD | wake::sender(name)?))
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Slot {
    seq: i64,
    number: usize,
    after: usize,
}

impl Wake {
    pub(super) fn bind(
        context: &RuntimeContext,
        request: &TurnRequest,
        delivery: &TurnDelivery,
        deadline: Instant,
    ) -> Option<Self> {
        let inbox = delivery.wake_visuals.clone()?;
        if request.route.start != 0 || delivery.reserved2_budget.is_none() {
            return None;
        }
        let (crate::settings::VisualPolicy::Enabled(permission), access) =
            crate::settings::visual_input_for(
                context,
                &request.conversation,
                deadline.min(Instant::now() + Duration::from_millis(100)),
                true,
            )
            .ok()?
        else {
            return None;
        };
        if !request.route.routes[0].matches_visual(&permission) {
            return None;
        }
        let guard = Arc::new(wake::Guard::new(access));
        Some(Self {
            opening: Some(inbox.drain()),
            inbox,
            batch: Batch::new(permission.into(), Some(guard.clone())),
            guard,
            ordinal: 0,
            pending: Vec::new(),
            rows: Vec::new(),
        })
    }

    fn offer(
        &mut self,
        receipt: wake::Receipt,
        shown: &Value,
        required: u16,
        call: Option<Arc<Call>>,
        request: &TurnRequest,
    ) {
        if receipt.row != *shown {
            return;
        }
        let Some(sources) = receipt.sources(
            &self.batch.permission,
            &request.generation,
            &self.guard,
            required,
        ) else {
            return;
        };
        let Some(seq) = shown["seq"].as_i64() else {
            return;
        };
        self.pending.push(Pending {
            row: Row {
                seq,
                shown: shown.clone(),
                required,
                call,
                start: 0,
                count: sources.len(),
            },
            sources,
        });
    }

    /// Called on a handler result before credential stripping. Preparation can
    /// only run after the entire group has settled and survived final rendering.
    pub(super) fn result(&mut self, request: &TurnRequest, call: &ToolCall, outcome: &Value) {
        self.ordinal += 1;
        if !matches!(
            call.fn_name.as_str(),
            "qq_get_unread_messages" | "qq_wait_for_messages"
        ) && wake::sender(&call.fn_name).is_none()
        {
            return;
        }
        let Some(packet) = packet(outcome) else {
            return;
        };
        if packet["key"] != request.conversation {
            return;
        }
        let Some((field, required)) = read(&packet, &call.fn_name, &self.guard) else {
            return;
        };
        let Some(messages) = packet[field].as_array() else {
            return;
        };
        let call = Arc::new(Call {
            ordinal: self.ordinal,
            id: call.call_id.clone(),
            name: call.fn_name.clone(),
        });
        for shown in messages {
            let Some(seq) = shown["seq"].as_i64() else {
                continue;
            };
            if let Some(receipt) = self.inbox.take(seq) {
                self.offer(receipt, shown, required, Some(call.clone()), request);
            }
        }
    }

    fn visible(&self, request: &Request) -> BTreeMap<usize, Slot> {
        let mut visible = BTreeMap::new();
        let Some(view) = View::new(request) else {
            return visible;
        };
        for row in &self.rows {
            if !self.guard.allows(row.required) {
                continue;
            }
            if let Some(after) = view.position(row) {
                for i in 0..row.count {
                    visible.insert(
                        row.start + i,
                        Slot {
                            seq: row.seq,
                            number: i + 1,
                            after,
                        },
                    );
                }
            }
        }
        visible
    }

    pub(super) fn scope(&self) -> u16 {
        self.guard.mask()
    }

    pub(super) fn check(&self, cfg: &Value) {
        self.guard.restrict(cfg);
    }

    pub(super) async fn prepare(
        &mut self,
        request: &TurnRequest,
        delivery: &TurnDelivery,
        base: &Request,
        context: &RuntimeContext,
        cfg: &Value,
        deadline: Instant,
        cancelled: &tokio::sync::watch::Receiver<bool>,
    ) -> bool {
        let Some(view) = View::new(base) else {
            return false;
        };
        if let Some(mut inbox) = self.opening.take() {
            for shown in &view.opening {
                let Some(seq) = shown["seq"].as_i64() else {
                    continue;
                };
                if let Some(receipt) = inbox.take(seq) {
                    self.offer(receipt, shown, INLINE | UNREAD, None, request);
                }
            }
        }
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|entry| {
            self.guard.allows(entry.row.required) && view.position(&entry.row).is_some()
        });
        if pending.is_empty() {
            return false;
        }
        let Some(end) = delivery.visual_deadline(context, &request.conversation, deadline) else {
            return false;
        };
        let start = Instant::now();
        let until = end
            .checked_sub(Duration::from_secs(1))
            .unwrap_or(end)
            .min(start + self.batch.remaining_time());
        let urgent = |row: &Row| {
            row.call.is_some() && (row.shown["isOwner"] == true || row.shown["atSelf"] == true)
        };
        if pending.iter().any(|p| urgent(&p.row)) {
            let tools = request.tools.clone();
            let turn = request.id.clone();
            let cfg = cfg.clone();
            let proof = tokio::task::spawn_blocking(move || {
                let timeout = until
                    .checked_duration_since(Instant::now())
                    .ok_or("delivery proof expired")?;
                tools.delivered_urgent(&cfg, &turn, timeout)
            });
            let confirmed = match tokio::time::timeout_at(until.into(), proof).await {
                Ok(Ok(Ok(seqs))) => seqs,
                _ => {
                    crate::safe_eprintln!("[media] urgent confirmation unavailable");
                    Vec::new()
                }
            };
            pending.retain(|p| !urgent(&p.row) || confirmed.contains(&p.row.seq));
            self.batch.charge_time(start.elapsed());
        }
        if pending.is_empty() {
            return false;
        }
        let mut media = Vec::new();
        for Pending { mut row, sources } in pending {
            row.start = self.batch.total + media.len() + 1;
            media.extend(sources.into_iter().map(|item| (item, row.required)));
            self.rows.push(row);
        }
        let cutoff = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if request.tools.check().is_err()
                    || delivery
                        .check_deadline(context, &request.conversation)
                        .is_err()
                {
                    return;
                }
            }
        };
        if self
            .batch
            .append(context.clone(), cfg, media, end, cancelled.clone(), cutoff)
            .await
            .is_err()
        {
            crate::safe_eprintln!("[media] visual preparation worker stopped");
        }
        true
    }
}

struct View {
    user: usize,
    opening: Vec<Value>,
    results: Vec<(String, String, Value, usize)>,
}

impl View {
    fn new(base: &Request) -> Option<Self> {
        let user = base.user?;
        let messages = base.payload["messages"].as_array()?;
        let opening = base
            .current_user_text
            .as_deref()
            .and_then(crate::model_view::snapshot_packet)
            .and_then(|(_, mut packet, _)| packet["messages"].take().as_array().cloned())
            .unwrap_or_default();
        let mut results = Vec::new();
        for (i, assistant) in messages
            .iter()
            .enumerate()
            .skip(user + 1)
            .filter(|(_, m)| m["role"] == "assistant")
        {
            let Some(calls) = assistant["tool_calls"].as_array() else {
                continue;
            };
            let after = i + calls.len();
            for (index, call) in calls.iter().enumerate() {
                let response = messages.get(i + index + 1)?;
                if response["role"] != "tool" || response["tool_call_id"] != call["id"] {
                    return None;
                }
                let name = call["function"]["name"].as_str()?;
                let id = call["id"].as_str()?;
                let body = response["content"]
                    .as_str()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .and_then(|outcome| packet(&outcome))
                    .unwrap_or_default();
                results.push((id.into(), name.into(), body, after));
            }
        }
        Some(Self {
            user,
            opening,
            results,
        })
    }

    fn position(&self, row: &Row) -> Option<usize> {
        let Some(call) = &row.call else {
            return self.opening.contains(&row.shown).then_some(self.user);
        };
        let (id, name, packet, after) = self.results.get(call.ordinal - 1)?;
        if id != &call.id || name != &call.name {
            return None;
        }
        let key = if name == "qq_get_unread_messages" {
            "messages"
        } else {
            "newMessages"
        };
        let messages = packet[key].as_array()?;
        let mut exact = messages.iter().filter(|m| m["seq"] == row.seq);
        (exact.next() == Some(&row.shown) && exact.next().is_none()).then_some(*after)
    }
}

pub(super) struct Wire {
    pub payload: Value,
    pub size: Size,
    pub selected: Vec<usize>,
}

// Count the JSON framing exactly. Local inline data URIs are ASCII and contain
// no JSON escapes. Exclude just their contents from the tokenizer estimate.
#[derive(Clone, Copy, Default)]
struct Cost {
    bytes: usize,
    ascii: usize,
    other: usize,
    pixels: u64,
    images: usize,
    videos: usize,
    oversized: usize,
}

impl Cost {
    fn json(value: &Value) -> Self {
        let body = value.to_string();
        Self {
            bytes: body.len(),
            ascii: body.bytes().filter(u8::is_ascii).count(),
            other: body.chars().filter(|c| !c.is_ascii()).count(),
            ..Self::default()
        }
    }

    fn history(&mut self, message: &Value) {
        for part in message["content"].as_array().into_iter().flatten() {
            if part["type"] != "image_url" {
                continue;
            }
            if let Some((len, ascii, other)) = part
                .pointer("/image_url/url")
                .and_then(super::budget::url_counts)
            {
                self.images += 1;
                self.pixels += IMAGE_TOKENS;
                self.ascii -= ascii;
                self.other -= other;
                self.oversized += usize::from(len > MAX_URI);
            }
        }
    }

    fn remove(&mut self, old: Self) {
        self.bytes -= old.bytes;
        self.ascii -= old.ascii;
        self.other -= old.other;
        self.pixels -= old.pixels;
        self.images -= old.images;
        self.oversized -= old.oversized;
    }

    fn size(self, extra: Self, omitted_rounds: usize) -> Size {
        let input = (self.ascii + extra.ascii).div_ceil(4) as u64
            + (self.other + extra.other) as u64
            + self.pixels
            + extra.pixels;
        Size {
            input: input + input.div_ceil(20),
            bytes: self.bytes + extra.bytes,
            omitted_rounds,
        }
    }

    fn append(&mut self, part: &Value) {
        let add = Self::json(part);
        self.bytes += add.bytes + 1;
        self.ascii += add.ascii + 1;
        self.other += add.other;
    }
}

fn media_part(kind: Kind, uri: &str) -> Value {
    match kind {
        Kind::Image => json!({"type":"image_url","image_url":{"url":uri}}),
        Kind::Video { .. } => json!({"type":"video_url","video_url":{"url":uri},"fps":2}),
    }
}

// Numbering matches the original message even when a run of siblings is
// unavailable. Range compression bounds the notice by retained item count.
fn omitted(batch: &Batch, selected: &[usize]) -> String {
    let mut ranges = Vec::new();
    let mut first = 1;
    for index in selected
        .iter()
        .rev()
        .map(|&i| batch.items[i].index)
        .chain([batch.total + 1])
    {
        if first < index {
            ranges.push(if first + 1 == index {
                first.to_string()
            } else {
                format!("{first}-{}", index - 1)
            });
        }
        first = index + 1;
    }
    format!("（附件{}重复、不可用或超出请求限制）", ranges.join("、"))
}

pub(super) fn fit(
    base: &Request,
    destination: &Destination<'_>,
    capacity: u64,
    batch: Option<&Batch>,
    view: &Value,
    wake: Option<&Wake>,
    preserve_base: bool,
) -> Option<Wire> {
    let visible = if let Some(wake) = wake {
        batch?;
        let slots = wake.visible(base);
        if slots.is_empty() {
            return None;
        }
        Some(slots)
    } else {
        None
    };
    let user = base.user?;
    let messages = base.payload["messages"].as_array()?;
    if messages.get(user)?["role"] != "user" {
        return None;
    }
    let mut cost = Cost::json(&base.payload);
    for message in messages {
        cost.history(message)
    }
    // Each prefix retains complete historical rounds. A whole removed round
    // includes the delimiter before the mandatory current turn.
    let mut suffixes = vec![cost];
    // A delta depends on the full Briefing in the baseline. Only the
    // ordinary fitter can replace that delta with its verified full form.
    for range in base.wire_rounds.iter().take_while(|_| !preserve_base) {
        for message in &messages[range.clone()] {
            let mut removed = Cost::json(message);
            removed.history(message);
            removed.bytes += 1;
            removed.ascii += 1;
            cost.remove(removed);
        }
        suffixes.push(cost);
    }
    let max_bytes = batch.map_or(16 * 1024 * 1024, Batch::body_limit);
    let fits = |base: &Cost, added: Cost| {
        let size = base.size(added, 0);
        base.oversized == 0
            && base.images + added.images <= MAX_IMAGES
            && added.videos <= MAX_VIDEOS
            && size.bytes <= max_bytes
            && destination.check(size, capacity).is_ok()
    };
    let label = |text: &str| json!({"type":"text","text":crate::model_view::strip_from_model_text(text, view)});
    let opening = &messages[user]["content"];
    let mut added = Cost::default();
    let mut groups = BTreeSet::new();
    let mut selected = Vec::new();
    let mut parts = Vec::new();
    let items = batch.map_or(&[][..], |b| b.items.as_slice());
    // Opening media extends the owned user text. A tool group pays exactly
    // one message envelope and one delimiter, regardless of sibling count.
    let frame = |cost: &mut Cost, after: usize| {
        let overhead = if after != user {
            json!({"role":"user","content":[]}).to_string().len()
        } else if opening.is_string() {
            json!([{"type":"text","text":""}]).to_string().len() - 2
        } else {
            0
        };
        cost.bytes += overhead;
        cost.ascii += overhead;
    };
    for (i, item) in items.iter().enumerate().rev() {
        if batch.is_some_and(|b| selected.len() >= b.permission.count) {
            break;
        }
        let mut next = added;
        let name = match item.kind {
            Kind::Image if item.uri.len() <= MAX_URI => {
                next.images += 1;
                "图片"
            }
            Kind::Video { .. }
                if item
                    .uri
                    .split_once(',')
                    .is_some_and(|(_, data)| data.len() < 10_000_000) =>
            {
                next.videos += 1;
                "视频"
            }
            _ => continue,
        };
        let (after, caption) = if let Some(slots) = &visible {
            let Some(&Slot { seq, number, after }) = slots.get(&item.index) else {
                continue;
            };
            let text = format!("[seq={seq} {name}{number}]");
            let caption = label(&text);
            if caption["text"] != text {
                continue;
            }
            (after, caption)
        } else {
            (user, label(&format!("[{name}{}]", item.index)))
        };
        if !groups.contains(&after) {
            frame(&mut next, after)
        }
        next.append(&caption);
        next.append(&media_part(item.kind, ""));
        next.bytes += item.uri.len();
        next.pixels += item
            .kind
            .tokens(item.width, item.height, &destination.route.model);
        if fits(&cost, next) {
            added = next;
            groups.insert(after);
            selected.push(i);
            parts.push((after, caption));
        }
    }
    let dropped = if selected.is_empty() {
        0
    } else {
        suffixes.iter().position(|s| fits(s, added))?
    };
    let mut blocks: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
    for (&i, (after, caption)) in selected.iter().zip(parts).rev() {
        let block = blocks.entry(after).or_default();
        block.push(caption);
        block.push(media_part(items[i].kind, &items[i].uri));
    }
    let mut missing: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    if let Some(slots) = visible {
        let kept: BTreeSet<_> = selected.iter().map(|&i| items[i].index).collect();
        for (index, Slot { seq, number, after }) in slots {
            if !kept.contains(&index) {
                missing
                    .entry(after)
                    .or_default()
                    .push(format!("seq={seq} 附件{number}"));
            }
        }
    } else if batch.is_none_or(|b| selected.len() < b.total) {
        missing.insert(user, Vec::new());
    }
    for (after, missing) in missing.into_iter().rev() {
        let detail = if missing.is_empty() {
            batch.map(|b| label(&omitted(b, &selected)))
        } else {
            Some(label(&format!(
                "（{}重复、不可用或超出请求限制）",
                missing.join("、")
            )))
        };
        for candidate in detail
            .into_iter()
            .chain([label("（部分图片或视频不可用）")])
        {
            let mut with_notice = added;
            if !groups.contains(&after) {
                frame(&mut with_notice, after)
            }
            with_notice.append(&candidate);
            if fits(&suffixes[dropped], with_notice) {
                added = with_notice;
                blocks.entry(after).or_default().push(candidate);
                break;
            }
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let size = suffixes[dropped].size(added, base.size.omitted_rounds + dropped);
    let mut payload = base.payload.clone();
    let messages = payload["messages"].as_array_mut()?;
    for (after, block) in blocks.into_iter().rev() {
        if after == user {
            let content = &mut messages[user]["content"];
            if content.is_string() {
                *content = json!([{"type":"text","text":content.take()}]);
            }
            content.as_array_mut()?.extend(block);
        } else {
            let mut msg = json!({"role":"user"});
            msg["content"] = Value::Array(block);
            messages.insert(after + 1, msg);
        }
    }
    if dropped > 0 {
        messages.drain(base.wire_rounds[0].start..base.wire_rounds[dropped - 1].end);
    }
    Some(Wire {
        payload,
        size,
        selected,
    })
}
