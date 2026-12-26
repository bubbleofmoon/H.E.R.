//! Fit originals on a separate delivery copy. No probe encodes or copies an attachment.
use super::budget::{Destination, Request, Size, IMAGE_TOKENS};
use crate::media::visual::{Batch, Kind, MAX_IMAGES, MAX_URI, MAX_VIDEOS};
use serde_json::{json, Value};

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
    wake: Option<&crate::media::visual::wake::Rows>,
    preserve_base: bool,
) -> Option<Wire> {
    let visible = if let Some(rows) = wake {
        batch?;
        if !crate::media::visual::wake::readable(view) {
            return None;
        }
        let slots = rows.visible(base.current_user_text.as_deref()?);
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
    let input = &messages[user]["content"];
    let mut added = Cost::default();
    if input.is_string() {
        // String -> [{"type":"text","text":STRING}] preserves all escaping.
        added.bytes = json!([{"type":"text","text":""}]).to_string().len() - 2;
        added.ascii = added.bytes;
    } else if !input.is_array() {
        return None;
    }
    let mut selected = Vec::new();
    let mut parts = Vec::new();
    let items = batch.map_or(&[][..], |batch| batch.items.as_slice());
    for (i, item) in items.iter().enumerate().rev() {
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
        let caption = match &visible {
            Some(slots) => {
                let Some((seq, number)) = slots.get(&item.index) else {
                    continue;
                };
                let text = format!("[seq={seq} {name}{number}]");
                let caption = label(&text);
                if caption["text"] != text {
                    continue;
                }
                caption
            }
            None => label(&format!("[{name}{}]", item.index)),
        };
        next.append(&caption);
        next.append(&media_part(item.kind, ""));
        next.bytes += item.uri.len();
        next.pixels += item
            .kind
            .tokens(item.width, item.height, &destination.route.model);
        if fits(&cost, next) {
            added = next;
            selected.push(i);
            parts.push(caption);
        }
    }
    let mut notice = None;
    let dropped = if selected.is_empty() {
        0
    } else {
        suffixes.iter().position(|s| fits(s, added))?
    };
    if batch.is_none_or(|b| selected.len() < visible.as_ref().map_or(b.total, |slots| slots.len()))
    {
        let detail = if let Some(slots) = &visible {
            let kept: std::collections::BTreeSet<_> =
                selected.iter().map(|&i| items[i].index).collect();
            let missing = slots
                .iter()
                .filter(|(i, _)| !kept.contains(i))
                .map(|(_, (seq, number))| format!("seq={seq} 附件{number}"))
                .collect::<Vec<_>>();
            Some(label(&format!(
                "（{}重复、不可用或超出请求限制）",
                missing.join("、")
            )))
        } else {
            batch.map(|b| label(&omitted(b, &selected)))
        };
        for candidate in detail
            .into_iter()
            .chain([label("（部分图片或视频不可用）")])
        {
            let mut with_notice = added;
            with_notice.append(&candidate);
            if fits(&suffixes[dropped], with_notice) {
                added = with_notice;
                notice = Some(candidate);
                break;
            }
        }
    }
    if selected.is_empty() && notice.is_none() {
        return None;
    }
    let size = suffixes[dropped].size(added, base.size.omitted_rounds + dropped);
    let mut payload = base.payload.clone();
    let messages = payload["messages"].as_array_mut()?;
    let content = &mut messages[user]["content"];
    if content.is_string() {
        *content = json!([{"type":"text","text":content.take()}]);
    }
    let content = content.as_array_mut()?;
    for (&i, caption) in selected.iter().zip(parts).rev() {
        content.push(caption);
        content.push(media_part(items[i].kind, &items[i].uri));
    }
    if let Some(omit) = notice {
        content.push(omit)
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
