//! Fit originals on a separate delivery copy. No probe encodes or copies an attachment.
use super::budget::{Destination, Request, Size, IMAGE_TOKENS};
use super::{Failure, RuntimeContext, ToolCall, TurnDelivery, TurnRequest};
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
    pub retired: super::visual_echo::Retired,
    ordinal: usize,
    candidates: Vec<Row>,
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

/// Strip the console's private reply-wait provenance even when media is
/// disabled. It must never reach a canonical tool fact, history or capture.
pub(super) fn take_wait_sources(outcome: &mut Value) -> Option<Vec<bool>> {
    let text = outcome.pointer_mut("/content/0/text")?;
    let mut body: Value = serde_json::from_str(text.as_str()?).ok()?;
    let sources = body.as_object_mut()?.remove("_herWaitSources")?;
    *text = Value::String(body.to_string());
    serde_json::from_value(sources).ok()
}

fn read(packet: &Value, name: &str, unread: Option<bool>) -> Option<u16> {
    match name {
        "qq_get_unread_messages" => Some(UNREAD),
        "qq_wait_for_messages" => match packet["purpose"].as_str()? {
            "messages" if packet["arrived"] == true => Some(WAIT | RECENT),
            "reply" => Some(WAIT | if unread? { UNREAD } else { RECENT }),
            _ => None,
        },
        _ if packet["held"] == true && packet["reviseRequired"] == true => {
            Some(UNREAD | wake::sender(name)?)
        }
        _ => None,
    }
}

fn field(name: &str) -> &'static str {
    if name == "qq_get_unread_messages" {
        "messages"
    } else {
        "newMessages"
    }
}

#[derive(Clone, Copy)]
struct Slot {
    seq: i64,
    number: usize,
    after: usize,
}

impl Wake {
    pub(super) fn bind(request: &TurnRequest, delivery: &mut TurnDelivery) -> Option<Self> {
        let grant = delivery.wake_visuals.take()?;
        if request.route.start != 0 || delivery.reserved2_budget.is_none() {
            return None;
        }
        let guard = Arc::new(wake::Guard::new(grant.access));
        let opening = matches!(
            delivery.prompt,
            Some(super::PromptSource::Rendered { snapshot: true, .. })
        )
        .then_some(grant.opening);
        Some(Self {
            opening,
            inbox: grant.channel,
            batch: Batch::new(grant.permission, Some(guard.clone())),
            retired: Default::default(),
            guard,
            ordinal: 0,
            candidates: Vec::new(),
            rows: Vec::new(),
        })
    }

    /// Called on a handler result before credential stripping. Preparation can
    /// only run after the entire group has settled and survived final rendering.
    pub(super) fn result(
        &mut self,
        request: &TurnRequest,
        call: &ToolCall,
        outcome: &Value,
        sources: Option<Vec<bool>>,
    ) {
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
        let Some(messages) = packet[field(&call.fn_name)].as_array() else {
            return;
        };
        if sources
            .as_ref()
            .is_some_and(|origins| origins.len() != messages.len())
        {
            return;
        }
        let call = Arc::new(Call {
            ordinal: self.ordinal,
            id: call.call_id.clone(),
            name: call.fn_name.clone(),
        });
        for (index, shown) in messages.iter().enumerate() {
            let Some(required) = read(
                &packet,
                &call.name,
                sources.as_ref().map(|origins| origins[index]),
            ) else {
                continue;
            };
            let Some(seq) = shown["seq"].as_i64() else {
                continue;
            };
            if self.inbox.matches(seq, shown) {
                self.candidates.push(Row {
                    seq,
                    shown: shown.clone(),
                    required,
                    call: Some(call.clone()),
                    start: 0,
                    count: 0,
                });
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

    // Project the same oldest-first removals as trim. The previous URI must
    // stay reserved until its echo proof has its own space.
    fn can_release(
        &self,
        mut available: usize,
        mut excess: usize,
        wire: usize,
        selected: &[usize],
    ) -> bool {
        let mut archive = self.retired.remaining(self.batch.body_limit());
        let mut keep = selected.iter().rev().copied().peekable();
        for (i, item) in self.batch.items.iter().enumerate() {
            if excess == 0 && available >= wire {
                return true;
            }
            if keep.next_if_eq(&i).is_some() {
                continue;
            }
            if item.submitted() {
                let Some(cost) = super::visual_echo::Retired::cost(&item.uri) else {
                    continue;
                };
                if cost > archive || cost > available {
                    continue;
                }
                archive -= cost;
                available -= cost;
            }
            available += item.uri.len();
            excess = excess.saturating_sub(item.uri.len());
        }
        excess == 0 && available >= wire
    }

    /// The previous delivery and the new candidates can overlap only while
    /// preparing a step. Prefer the actual fitting items. If a submitted
    /// source cannot be archived, decline new data before losing echo proof.
    pub(super) fn trim(
        &mut self,
        base: &Request,
        destination: &Destination<'_>,
        view: &Value,
        preserve: bool,
    ) {
        let limit = self.batch.body_limit();
        let retained = self
            .batch
            .items
            .iter()
            .map(|item| item.uri.len())
            .sum::<usize>();
        let mut excess = retained.saturating_sub(limit);
        if excess == 0 && retained <= crate::media::visual::available_encoded() {
            return;
        }
        let keep = draft(
            base,
            destination,
            Stage::Trim { wake: self, excess },
            Some(&self.batch),
            view,
            preserve,
        )
        .map(|draft| draft.selected)
        .unwrap_or_default();
        let wire = keep
            .iter()
            .map(|&i| self.batch.items[i].uri.len())
            .sum::<usize>();
        let mut index = 0;
        self.batch.items.retain(|item| {
            let selected = keep.contains(&index);
            index += 1;
            if (excess == 0 && wire <= crate::media::visual::available_encoded())
                || selected
                || (item.submitted() && !self.retired.remember(&item.uri, limit))
            {
                return true;
            }
            excess = excess.saturating_sub(item.uri.len());
            false
        });
        if excess > 0 {
            self.batch.items.retain(|item| {
                if excess == 0 || item.submitted() {
                    return true;
                }
                excess = excess.saturating_sub(item.uri.len());
                false
            });
        }
    }

    pub(super) fn scope(&self) -> u16 {
        let used = self.rows.iter().fold(0, |flags, row| flags | row.required);
        self.guard.mask() & used
    }

    pub(super) fn check(&self, cfg: &Value) {
        self.guard.restrict(cfg);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn prepare(
        &mut self,
        request: &TurnRequest,
        delivery: &TurnDelivery,
        base: &Request,
        context: &RuntimeContext,
        cfg: &Value,
        primary: bool,
        deadline: Instant,
        cancelled: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<bool, Failure> {
        // Only the first preparation can use opening receipts, even if denied.
        let mut opening = self.opening.take();
        if !self.batch.current(context, deadline, primary, crate::settings::VisualRead::Preflight) {
            return Ok(false);
        }
        let Some(view) = View::new(base) else {
            return Ok(false);
        };
        if opening.is_some() {
            for shown in &view.opening {
                let Some(seq) = shown["seq"].as_i64() else {
                    continue;
                };
                if shown["textTruncated"] != true {
                    self.candidates.push(Row {
                        seq,
                        shown: shown.clone(),
                        required: INLINE | UNREAD,
                        call: None,
                        start: 0,
                        count: 0,
                    });
                }
            }
        }
        // The first complete, authorized delivery consumes the receipt. A
        // clipped preview may be followed by another read in the same group.
        let mut pending = Vec::new();
        for mut row in std::mem::take(&mut self.candidates) {
            if !self.guard.allows(row.required) || view.position(&row).is_none() {
                continue;
            }
            let receipt = opening
                .as_mut()
                .and_then(|queue| queue.take(row.seq))
                .or_else(|| self.inbox.take(row.seq));
            let Some(receipt) = receipt.filter(|r| r.row == row.shown) else {
                continue;
            };
            let Some(sources) = receipt.sources(
                &self.batch.permission,
                &request.generation,
                &self.guard,
                row.required,
            ) else {
                continue;
            };
            row.count = sources.len();
            pending.push(Pending { row, sources });
        }
        drop(opening);
        if pending.is_empty() {
            return Ok(false);
        }
        let Some(end) = delivery.visual_deadline(context, &request.conversation, deadline) else {
            return Ok(false);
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
            let mut stop = cancelled.clone();
            // Poll cancellation before scheduling the read. A queued worker
            // can outlive this wait, so it also checks its own bounds.
            let proof = async {
                let tools = request.tools.clone();
                let turn = request.id.clone();
                let cfg = cfg.clone();
                let cancel = cancelled.clone();
                tokio::task::spawn_blocking(move || {
                    if *cancel.borrow() || cancel.has_changed().is_err() {
                        return Err("delivery proof cancelled".into());
                    }
                    let timeout = crate::loopback_http::remaining_timeout(until)
                        .ok_or("delivery proof expired")?;
                    tools.delivered_urgent(&cfg, &turn, timeout)
                })
                .await
            };
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|v| *v) => return Err(Failure::Cancelled),
                result = tokio::time::timeout_at(until.into(), proof) => result,
            };
            self.batch.charge_time(start.elapsed());
            super::check_time(cancelled, deadline.into())?;
            delivery.check_deadline(context, &request.conversation)?;
            let confirmed = match result {
                Ok(Ok(Ok(seqs))) if Instant::now() < until => seqs,
                _ => {
                    crate::safe_eprintln!("[media] urgent confirmation unavailable");
                    Vec::new()
                }
            };
            pending.retain(|p| !urgent(&p.row) || confirmed.contains(&p.row.seq));
        }
        if pending.is_empty() {
            return Ok(false);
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
            self.batch.revoke();
            crate::safe_eprintln!("[media] visual preparation worker stopped");
        }
        Ok(true)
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
        let messages = packet[field(name)].as_array()?;
        let mut exact = messages.iter().filter(|m| m["seq"] == row.seq);
        (exact.next() == Some(&row.shown) && exact.next().is_none()).then_some(*after)
    }
}

pub(super) struct Wire {
    pub payload: Value,
    pub size: Size,
    pub selected: Vec<usize>,
    pub space: tokio::sync::SemaphorePermit<'static>,
}

enum Part {
    Label(Value),
    Original(usize),
}

struct Draft {
    size: Size,
    selected: Vec<usize>,
    blocks: BTreeMap<usize, Vec<Part>>,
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

const OMITTED_REASON: &str = "重复、不可用或超出请求限制";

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
    format!("（附件{}{OMITTED_REASON}）", ranges.join("、"))
}

#[derive(Clone, Copy)]
enum Stage<'a> {
    Trim {
        wake: &'a Wake,
        excess: usize,
    },
    Submit {
        wake: Option<&'a Wake>,
        capacity: u64,
    },
}

fn draft(
    base: &Request,
    destination: &Destination<'_>,
    stage: Stage<'_>,
    batch: Option<&Batch>,
    view: &Value,
    preserve_base: bool,
) -> Option<Draft> {
    let (wake, capacity) = match stage {
        Stage::Trim { wake, .. } => (Some(wake), destination.capacity),
        Stage::Submit { wake, capacity } => (wake, capacity),
    };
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
    // Only the ordinary fitter or identity audit can replace a missing
    // Briefing. A transient attachment cannot evict its Replay base.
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
    // The headroom is only a fitting hint. Hold a reservation for exactly
    // the selected wire copies before materializing any of them.
    let available = crate::media::visual::available_encoded();
    let mut wire = 0;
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
            selected.push(i);
            let bytes = wire + item.uri.len();
            let fits_wire = match stage {
                Stage::Trim { wake, excess } => {
                    wake.can_release(available, excess, bytes, &selected)
                }
                Stage::Submit { .. } => bytes <= available,
            };
            if !fits_wire {
                selected.pop();
                continue;
            }
            added = next;
            groups.insert(after);
            wire = bytes;
            parts.push((after, caption));
        }
    }
    let dropped = if selected.is_empty() {
        0
    } else {
        suffixes.iter().position(|s| fits(s, added))?
    };
    let mut blocks: BTreeMap<usize, Vec<Part>> = BTreeMap::new();
    for (&i, (after, caption)) in selected.iter().zip(parts).rev() {
        let block = blocks.entry(after).or_default();
        block.push(Part::Label(caption));
        block.push(Part::Original(i));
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
                "（{}{OMITTED_REASON}）",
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
                blocks
                    .entry(after)
                    .or_default()
                    .push(Part::Label(candidate));
                break;
            }
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let size = suffixes[dropped].size(added, base.size.omitted_rounds + dropped);
    Some(Draft {
        size,
        selected,
        blocks,
    })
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
    let Draft {
        size,
        selected,
        blocks,
    } = draft(
        base,
        destination,
        Stage::Submit { wake, capacity },
        batch,
        view,
        preserve_base,
    )?;
    let items = batch.map_or(&[][..], |b| b.items.as_slice());
    let bytes = selected.iter().map(|&i| items[i].uri.len()).sum();
    let space = crate::media::visual::reserve_encoded(bytes)?;
    let dropped = size.omitted_rounds - base.size.omitted_rounds;
    let user = base.user?;
    let mut payload = base.payload.clone();
    let messages = payload["messages"].as_array_mut()?;
    for (after, block) in blocks.into_iter().rev() {
        let block = block.into_iter().map(|part| match part {
            Part::Label(label) => label,
            Part::Original(i) => media_part(items[i].kind, &items[i].uri),
        });
        if after == user {
            let content = &mut messages[user]["content"];
            if content.is_string() {
                *content = json!([{"type":"text","text":content.take()}]);
            }
            content.as_array_mut()?.extend(block);
        } else {
            let mut msg = json!({"role":"user"});
            msg["content"] = Value::Array(block.collect());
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
        space,
    })
}
