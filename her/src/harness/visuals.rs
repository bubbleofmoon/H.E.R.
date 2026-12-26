//! Fit originals on a separate delivery copy. No probe encodes or copies an image.
use super::budget::{Destination, Request, Size, IMAGE_TOKENS};
use crate::media::visual::{Batch, Image, MAX_URI};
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
            if let Some(url) = part.pointer("/image_url/url").and_then(Value::as_str) {
                self.images += 1;
                self.pixels += IMAGE_TOKENS;
                self.ascii -= url.len();
                self.oversized += usize::from(url.len() > MAX_URI);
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

fn image_tokens(image: &Image, model: &str) -> u64 {
    let (min, max) = if model == "qwen4-max" {
        (65_536, 16_777_216)
    } else {
        (4_096, 2_621_440)
    };
    let (width, height) = (u64::from(image.width), u64::from(image.height));
    let pixels = width * height;
    let scale = (pixels.clamp(min, max) as f64 / pixels as f64).sqrt();
    let tiles = |n: u64| (n as f64 * scale / 32.0).ceil() as u64;
    tiles(width) * tiles(height) + 2
}

pub(super) fn fit(
    base: &Request,
    destination: &Destination<'_>,
    capacity: u64,
    batch: Option<&Batch>,
    view: &Value,
) -> Option<Wire> {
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
    for range in &base.wire_rounds {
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
            && base.images + added.images <= 250
            && size.bytes <= max_bytes
            && destination.check(size, capacity).is_ok()
    };
    let label = |text: &str| json!({"type":"text","text":crate::model_view::strip_from_model_text(text, view)});
    let image_part = |uri: &str| json!({"type":"image_url","image_url":{"url":uri}});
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
    let images = batch.map_or(&[][..], |batch| batch.images.as_slice());
    for (i, image) in images.iter().enumerate().rev() {
        if image.uri.len() > MAX_URI {
            continue;
        }
        let mut next = added;
        let caption = label(&format!("[图片{}]", image.index));
        next.append(&caption);
        next.append(&image_part(""));
        next.bytes += image.uri.len();
        next.pixels += image_tokens(image, &destination.route.model);
        next.images += 1;
        if fits(&cost, next) {
            added = next;
            selected.push(i);
            parts.push(caption);
        }
    }
    let omit = label("（部分图片或视频不可用）");
    let mut notice = false;
    let dropped = if selected.is_empty() {
        0
    } else {
        suffixes.iter().position(|s| fits(s, added))?
    };
    if batch.is_none_or(|batch| selected.len() < batch.total) {
        let mut with_notice = added;
        with_notice.append(&omit);
        if fits(&suffixes[dropped], with_notice) {
            added = with_notice;
            notice = true;
        }
    }
    if selected.is_empty() && !notice {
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
        content.push(image_part(&images[i].uri));
    }
    if notice {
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
