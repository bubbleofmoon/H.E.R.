//! A live visual permission is a single-use receipt. Only the restriction survives replay.
mod animation;

use super::{video, Acquired, Budget, Limits};
use crate::runtime::RuntimeContext;
use crate::settings::{visual_input, visual_input_for, VisualPermission, VisualPolicy, VisualRead};
use crate::social_state::ModeStamp;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Semaphore, SemaphorePermit};

pub(crate) mod wake;

const MIB: usize = 1024 * 1024;
pub(crate) const MAX_IMAGES: usize = 250;
pub(crate) const MAX_VIDEOS: usize = 64;
pub(crate) const MAX_URI: usize = 50 * MIB;
const POLICY_READ: Duration = Duration::from_millis(100);
// Nonblocking reservation inside the acquisition permit. Held only by the
// resulting turn-local attachment. Neither admission nor replay waits for space.
static ENCODED: Semaphore = Semaphore::const_new(256 * MIB);

#[cfg(test)]
pub(crate) fn fixture_load(mib: u32) -> SemaphorePermit<'static> {
    ENCODED.try_acquire_many(mib * MIB as u32).unwrap()
}

pub(crate) fn available_encoded() -> usize {
    ENCODED.available_permits()
}

pub(crate) fn reserve_encoded(bytes: usize) -> Option<SemaphorePermit<'static>> {
    ENCODED.try_acquire_many(u32::try_from(bytes).ok()?).ok()
}

pub(crate) fn body_limit(endpoint: &str) -> usize {
    let Ok(url) = url::Url::parse(endpoint) else {
        return 16 * MIB;
    };
    let host = url.host_str().unwrap_or_default();
    let workspace = host
        .strip_suffix(".maas.aliyuncs.com")
        .and_then(|s| s.split_once('.'))
        .is_some_and(|(label, region)| {
            matches!(
                region,
                "cn-beijing"
                    | "ap-southeast-1"
                    | "eu-central-1"
                    | "ap-northeast-1"
                    | "cn-hongkong"
                    | "us-east-1"
            ) && label.strip_prefix("llm-").is_some_and(|id| {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()) && id != "trial"
            })
        });
    if workspace && url.scheme() == "https" && url.port().is_none() {
        128 * MIB
    } else {
        16 * MIB
    }
}

fn visual(segment: &Value) -> bool {
    matches!(
        segment["type"].as_str(),
        Some("image" | "mface" | "face" | "video")
    )
}

pub(crate) fn present(message: &Value) -> bool {
    message.as_array().is_some_and(|a| a.iter().any(visual))
}

#[derive(Default)]
pub(crate) enum Intake {
    #[default]
    Legacy,
    Other,
    Restricted,
    Live {
        receipt: String,
        mode: ModeStamp,
        permission: Arc<VisualPermission>,
        access: wake::Access,
    },
}

impl Intake {
    pub(crate) fn capture(
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        receipt: String,
        mode: &ModeStamp,
        verified_sender: bool,
    ) -> Self {
        let mimic = mode.mode == crate::config::Mode::Mimic;
        let allowed = if mimic {
            crate::social_state::inbound_admitted(cfg, key) && crate::config::social_v2_enabled(cfg)
        } else {
            crate::chat::allowed_in_mode(cfg, mode.mode, key)
        };
        match visual_input_for(context, key, Instant::now() + POLICY_READ, mimic, VisualRead::Preflight) {
            Ok((VisualPolicy::Other, _)) => Self::Other,
            Ok((VisualPolicy::Enabled(permission), access)) if verified_sender && allowed => {
                Self::Live {
                    access,
                    receipt,
                    mode: mode.clone(),
                    permission: permission.into(),
                }
            }
            _ => Self::Restricted,
        }
    }

    pub(crate) fn restricted(&self) -> bool {
        matches!(self, Self::Live { .. } | Self::Restricted)
    }

    pub(crate) fn replay(restricted: bool) -> Self {
        if restricted {
            Self::Restricted
        } else {
            Self::Other
        }
    }

    pub(crate) fn sources(&self, message: &Value) -> Vec<Value> {
        let segments = message.as_array().map(Vec::as_slice).unwrap_or_default();
        if !self.restricted() {
            return crate::forward_fmt::collect_segment_meta(segments).0;
        }
        // A plain QQ face is already rendered as text. Keep its intake
        // restricted so a replay cannot look up a new image for the face ID.
        segments
            .iter()
            .filter(|s| {
                visual(s)
                    && (s["type"] != "face"
                        || s["data"]["url"]
                            .as_str()
                            .is_some_and(|url| !url.trim().is_empty()))
            })
            .map(|segment| {
                if !matches!(self, Self::Live { .. }) {
                    return Value::Null;
                }
                let data = &segment["data"];
                let mut item = if segment["type"] == "video" {
                    // Only the live QQ segment can supply a video address. A file
                    // field, cached path, forward, or image tool never qualifies.
                    let Some(url) = data["url"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| data["src"].as_str())
                    else {
                        return Value::Null;
                    };
                    json!({"kind":"video","url":url})
                } else if let Some(item) = crate::forward_fmt::segment_media(segment) {
                    item
                } else {
                    return Value::Null;
                };
                for key in ["size", "file_size", "fileSize"] {
                    if let Some(value) = data.get(key) {
                        item[key] = value.clone();
                    }
                }
                item
            })
            .collect()
    }

    pub(crate) fn legacy(&self, context: &RuntimeContext, key: &str) -> bool {
        matches!(self, Self::Legacy)
            || (matches!(self, Self::Other)
                && matches!(
                    visual_input(context, key, Instant::now() + POLICY_READ),
                    Ok(VisualPolicy::Other)
                ))
    }

    pub(crate) fn grant(
        &self,
        key: &str,
        inbound: &[String],
        admission: Option<&crate::social_state::Admission>,
    ) -> Option<Arc<VisualPermission>> {
        let Self::Live {
            receipt,
            mode,
            permission,
            ..
        } = self
        else {
            return None;
        };
        (permission.conversation == key
            && inbound == std::slice::from_ref(receipt)
            && admission.is_some_and(|a| a.mode == *mode))
        .then(|| permission.clone())
    }
}

pub(super) fn require_original_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "invalid_source")?;
    if url
        .host_str()
        .is_some_and(|host| host.trim_end_matches('.') == "multimedia.nt.qq.com.cn")
        && url
            .query_pairs()
            .any(|(name, value)| name == "spec" && value != "0")
    {
        return Err("thumbnail".into());
    }
    Ok(())
}

fn size(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

pub(super) fn size_allowed(data: &Value, max: usize) -> bool {
    ["size", "file_size", "fileSize"]
        .into_iter()
        .filter_map(|k| data.get(k))
        .all(|value| size(value).is_some_and(|n| n > 0 && n <= max as u64))
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Image,
    Video { duration_ms: u64, frames: u64 },
}

impl Kind {
    pub(crate) fn tokens(self, width: u32, height: u32, model: &str) -> u64 {
        let max = model == "qwen4-max";
        let (ceiling, groups) = match self {
            Kind::Image => (if max { 16_777_216 } else { 2_621_440 }, 1),
            Kind::Video {
                duration_ms,
                frames,
            } => {
                // Two samples per second. The provider packs two frames per
                // temporal patch and caps both frame area and the whole timeline.
                let samples = duration_ms.div_ceil(500).clamp(4, 2_000).min(frames);
                let total = if max { 268_435_456 } else { 819_200_000 };
                (655_360.min(2 * total / samples), samples.div_ceil(2))
            }
        };
        let (width, height) = (u64::from(width), u64::from(height));
        let pixels = width * height;
        let scale = (pixels.clamp(65_536, ceiling) as f64 / pixels as f64).sqrt();
        let tiles = |n: u64| (n as f64 * scale / 32.0).ceil() as u64;
        tiles(width) * tiles(height) * groups + 2
    }
}

struct Original {
    source_len: usize,
    bytes: Vec<u8>,
    mime: &'static str,
    width: u32,
    height: u32,
    kind: Kind,
}

fn fetch_video(item: &Value, limits: Limits, budget: &Budget<'_>) -> Option<Original> {
    let url = item["url"].as_str()?;
    require_original_url(url).ok()?;
    let fetched = crate::safe_fetch::fetch_media_checked(
        url,
        limits.bytes,
        budget.deadline,
        budget.cancelled,
        (video::signature, "invalid video signature"),
    )
    .ok()?;
    require_original_url(&fetched.url).ok()?;
    Original::video(fetched.bytes.len(), fetched.bytes, limits, budget)?
        .declared(item)
        .ok()
}

impl Original {
    fn video(
        source_len: usize,
        bytes: Vec<u8>,
        limits: Limits,
        budget: &Budget<'_>,
    ) -> Option<Self> {
        let info = video::inspect(&bytes, limits.pixels, &|| budget.check().is_err())?;
        Some(Self {
            source_len,
            bytes,
            mime: info.mime,
            width: info.width,
            height: info.height,
            kind: Kind::Video {
                duration_ms: info.duration_ms,
                frames: info.frames,
            },
        })
    }
}

impl Acquired for Original {
    const ORIGINAL: bool = true;

    fn declared(self, metadata: &Value) -> Result<Self, String> {
        // QQ file_size names this file's bytes. The generic size hint is
        // only an admission ceiling and need not describe the selected file.
        if ["file_size", "fileSize"]
            .iter()
            .filter_map(|key| metadata.get(*key))
            .any(|value| size(value) != Some(self.source_len as u64))
        {
            return Err("original_size_mismatch".into());
        }
        Ok(self)
    }

    fn accept(bytes: Vec<u8>, limits: Limits, budget: &Budget<'_>) -> Result<Self, String> {
        budget.check()?;
        if bytes.len() > limits.bytes {
            return Err("bytes_exceeded".into());
        }
        let Some(info) = super::still::inspect(&bytes, limits.pixels) else {
            return animation::prepare(&bytes, limits, budget)
                .ok_or_else(|| "invalid_picture".into());
        };
        Ok(Self {
            source_len: bytes.len(),
            bytes,
            mime: info.mime,
            width: info.width,
            height: info.height,
            kind: Kind::Image,
        })
    }
}

pub(crate) struct Attachment {
    pub(crate) kind: Kind,
    pub(crate) index: usize,
    pub(crate) uri: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    submitted: AtomicBool,
    _space: SemaphorePermit<'static>,
}

impl Attachment {
    pub(crate) fn submitted(&self) -> bool {
        self.submitted.load(Ordering::Relaxed)
    }
}

pub(crate) struct Batch {
    pub(crate) permission: Arc<VisualPermission>,
    pub(crate) items: Vec<Attachment>,
    pub(crate) total: usize,
    revoked: AtomicBool,
    reads: Option<Arc<wake::Guard>>,
    elapsed: Duration,
    seen: std::collections::HashSet<(bool, String)>,
    charged: usize,
    #[cfg(test)]
    fixture_endpoint: Option<&'static str>,
}

impl Batch {
    pub(crate) fn new(permission: Arc<VisualPermission>, reads: Option<Arc<wake::Guard>>) -> Self {
        Self {
            permission,
            reads,
            total: 0,
            items: Vec::new(),
            revoked: AtomicBool::new(false),
            elapsed: Duration::ZERO,
            seen: Default::default(),
            charged: 0,
            #[cfg(test)]
            fixture_endpoint: None,
        }
    }

    pub(crate) fn charge_time(&mut self, elapsed: Duration) {
        self.elapsed += elapsed;
    }

    pub(crate) fn remaining_time(&self) -> Duration {
        Duration::from_secs(8).saturating_sub(self.elapsed)
    }

    pub(crate) fn body_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(endpoint) = self.fixture_endpoint {
            return body_limit(endpoint);
        }
        body_limit(&self.permission.endpoint)
    }

    pub(crate) fn note_submission(&self, selected: &[usize]) {
        for &index in selected {
            self.items[index].submitted.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn submitted(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .filter(|item| item.submitted.load(Ordering::Relaxed))
            .map(|item| item.uri.as_str())
    }

    pub(crate) fn revoke(&mut self) {
        *self.revoked.get_mut() = true;
        self.items
            .retain(|item| item.submitted.load(Ordering::Relaxed));
    }

    // A denial in any observed snapshot survives later tool steps. Retain
    // submitted originals so responses still pass through the echo guard.
    pub(crate) fn current(
        &self,
        context: &RuntimeContext,
        deadline: Instant,
        allowed: bool,
        phase: VisualRead,
    ) -> bool {
        if self.revoked.load(Ordering::Relaxed) {
            return false;
        }
        let valid = allowed
            && permitted(
                context,
                &self.permission,
                self.reads.as_deref(),
                deadline.min(Instant::now() + POLICY_READ),
                phase,
            );
        if !valid {
            self.revoked.store(true, Ordering::Relaxed);
        }
        valid
    }
}

#[cfg(test)]
pub(crate) fn fixture(permission: Box<VisualPermission>, data_uri: String) -> Arc<Batch> {
    fixture_batch(permission, vec![data_uri], None)
}

#[cfg(test)]
pub(crate) fn fixture_batch(
    permission: Box<VisualPermission>,
    uris: Vec<String>,
    fixture_endpoint: Option<&'static str>,
) -> Arc<Batch> {
    let items = uris
        .into_iter()
        .enumerate()
        .map(|(index, uri)| {
            let space = ENCODED.try_acquire_many(uri.len() as u32).unwrap();
            Attachment {
                kind: if uri.starts_with("data:video/") {
                    Kind::Video {
                        duration_ms: 3000,
                        frames: 12,
                    }
                } else {
                    Kind::Image
                },
                index: index + 1,
                width: 64,
                height: if uri.starts_with("data:video/") {
                    48
                } else {
                    64
                },
                uri,
                submitted: AtomicBool::new(false),
                _space: space,
            }
        })
        .collect::<Vec<_>>();
    Arc::new(Batch {
        total: items.len(),
        items,
        fixture_endpoint,
        ..Batch::new(permission.into(), None)
    })
}

fn permitted(
    context: &RuntimeContext,
    bound: &VisualPermission,
    reads: Option<&wake::Guard>,
    until: Instant,
    phase: VisualRead,
) -> bool {
    let Ok((VisualPolicy::Enabled(live), access)) =
        visual_input_for(context, &bound.conversation, until, reads.is_some(), phase)
    else {
        return false;
    };
    if let Some(reads) = reads {
        reads.observe(access);
    }
    live.as_ref() == bound && Instant::now() < until
}

// Settings reads can wait on a busy store. Bound queue time as well as the
// read, and never block the asynchronous owner of cancellation and deadlines.
async fn check_grant(
    context: &RuntimeContext,
    permission: &Arc<VisualPermission>,
    reads: Option<Arc<wake::Guard>>,
    end: Instant,
    phase: VisualRead,
) -> Result<bool, tokio::task::JoinError> {
    let (context, permission) = (context.clone(), permission.clone());
    let until = end.min(Instant::now() + POLICY_READ);
    let read = tokio::task::spawn_blocking(move || {
        permitted(&context, &permission, reads.as_deref(), until, phase)
    });
    tokio::time::timeout_at(until.into(), read)
        .await
        .unwrap_or(Ok(false))
}

#[derive(Clone, Copy, Default)]
struct Slots {
    images: usize,
    videos: usize,
}

impl Slots {
    fn can_fetch(self, is_video: bool) -> bool {
        // A picture can become a video. Only a known video needs a video slot up front.
        !is_video || self.videos < MAX_VIDEOS
    }

    fn admit(mut self, kind: Kind) -> Option<Self> {
        match kind {
            Kind::Image if self.images < MAX_IMAGES => self.images += 1,
            Kind::Video { .. } if self.videos < MAX_VIDEOS => self.videos += 1,
            _ => return None,
        }
        Some(self)
    }
}

pub(crate) async fn prepare(
    context: RuntimeContext,
    cfg: &Value,
    media: Vec<Value>,
    permission: Arc<VisualPermission>,
    turn_end: Instant,
    cancel: watch::Receiver<bool>,
    cutoff: impl std::future::Future<Output = ()>,
) -> Result<Arc<Batch>, tokio::task::JoinError> {
    let mut batch = Batch::new(permission, None);
    batch
        .append(
            context,
            cfg,
            media.into_iter().map(|m| (m, 0)).collect(),
            turn_end,
            cancel,
            cutoff,
        )
        .await?;
    Ok(Arc::new(batch))
}

impl Batch {
    pub(crate) async fn append(
        &mut self,
        context: RuntimeContext,
        cfg: &Value,
        media: Vec<(Value, u16)>,
        turn_end: Instant,
        mut cancel: watch::Receiver<bool>,
        cutoff: impl std::future::Future<Output = ()>,
    ) -> Result<(), tokio::task::JoinError> {
        let batch = self;
        let start = Instant::now();
        let deadline = (start + batch.remaining_time()).min(
            turn_end
                .checked_sub(Duration::from_secs(1))
                .unwrap_or(turn_end),
        );
        let offset = batch.total;
        batch.total += media.len();
        let first = batch.items.len();
        let mut remaining = batch.body_limit();
        let mut raw_remaining = batch
            .permission
            .bytes
            .unwrap_or(usize::MAX)
            .saturating_sub(batch.charged);
        let cfg = Arc::new(cfg.clone());
        let gateway = Arc::new(crate::console::media_onebot(&context, &cfg).ok());
        let (_owner, alive) = watch::channel(());
        tokio::pin!(cutoff);
        let mut slots = Slots::default();
        for (index, (item, required)) in media.into_iter().enumerate().rev() {
            if batch.items.len() - first >= batch.permission.count
                || Instant::now() >= deadline
                || *cancel.borrow()
            {
                break;
            }
            if !item.is_object() {
                continue;
            }
            let is_video = item["kind"] == "video";
            if !slots.can_fetch(is_video) {
                continue;
            }
            // A picture may produce a smaller converted video. Bound its
            // source by the endpoint, and its output by the residual space.
            let envelope = if is_video {
                remaining
            } else {
                batch.body_limit()
            };
            let mut bytes = (envelope.min(MAX_URI).saturating_sub(22) / 4 * 3).min(raw_remaining);
            if is_video {
                bytes = bytes.min(video::MAX_BYTES);
            }
            let limits = Limits {
                bytes,
                pixels: batch.permission.pixels,
                count: batch.permission.count,
            };
            if !size_allowed(&item, limits.bytes) {
                continue;
            }
            if bytes == 0 {
                break;
            }
            let source = item["url"]
                .as_str()
                .or_else(|| item["file"].as_str())
                .filter(|s| !s.is_empty())
                .map(|id| (is_video, id.to_owned()));
            if source.as_ref().is_some_and(|id| batch.seen.contains(id)) {
                continue;
            }
            // The download cutoff is not permission expiry. Bound policy reads by
            // the turn itself, just as we do on the final check before submission.
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.into()) => break,
                _ = cancel.wait_for(|v| *v) => break,
                _ = &mut cutoff => break,
                allowed = check_grant(&context, &batch.permission, batch.reads.clone(), turn_end, VisualRead::Preflight) => if !allowed? {
                    batch.revoke();
                    break;
                }
            }
            if batch
                .reads
                .as_ref()
                .is_some_and(|reads| !reads.allows(required))
            {
                continue;
            }
            let Some(permit) = super::admit_source() else {
                break;
            };
            // A withdrawn read leaves the same source available to an independent read.
            if let Some(id) = source {
                batch.seen.insert(id);
            }
            let (ctx, cfg, gateway) = (context.clone(), cfg.clone(), gateway.clone());
            let permission = batch.permission.clone();
            let (stop, alive) = (cancel.clone(), alive.clone());
            let access = batch.reads.clone();
            let task = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let budget = Budget {
                    deadline: Some(deadline),
                    cancelled: &|| {
                        *stop.borrow()
                            || alive.has_changed().is_err()
                            || access.as_ref().is_some_and(|reads| !reads.allows(required))
                    },
                    reduced: std::cell::Cell::new(false),
                };
                budget.check().ok()?;
                let Original {
                    source_len,
                    bytes,
                    mime,
                    width,
                    height,
                    kind,
                } = if is_video {
                    fetch_video(&item, limits, &budget)?
                } else {
                    super::fetch_image_diagnosed::<Original>(
                        &ctx,
                        &cfg,
                        gateway.as_ref().as_ref(),
                        &item,
                        limits,
                        &budget,
                    )
                    .ok()?
                };
                budget.check().ok()?;
                // A source too costly even by itself must not consume a slot
                // or the byte allowance of a fitting sibling. Full fitting still
                // happens on the final filtered request before each submission.
                let next = slots.admit(kind)?;
                let input = kind.tokens(width, height, &permission.model);
                if input + input.div_ceil(20) > permission.input_capacity {
                    return None;
                }
                let prefix = format!("data:{mime};base64,");
                let size = prefix.len() + bytes.len().div_ceil(3) * 4;
                if size > MAX_URI.min(remaining) {
                    return None;
                }
                // Only the retained original survives between requests. The
                // fitter reserves its wire copy for the actual attempt.
                let space = reserve_encoded(size)?;
                let mut uri = String::with_capacity(size);
                uri.push_str(&prefix);
                STANDARD.encode_string(bytes, &mut uri);
                budget.check().ok()?;
                Some((
                    Attachment {
                        index: offset + index + 1,
                        uri,
                        width,
                        height,
                        kind,
                        submitted: AtomicBool::new(false),
                        _space: space,
                    },
                    source_len,
                    next,
                ))
            });
            let withdrawn = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if !check_grant(&context, &batch.permission, batch.reads.clone(), turn_end, VisualRead::Immediate)
                        .await?
                    {
                        return Ok::<_, tokio::task::JoinError>(());
                    }
                    // Per-read withdrawal is observed by this source's
                    // cancellation predicate. Wait for it to release its
                    // permit before processing an independent sibling.
                }
            };
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline.into()) => break,
                revoked = withdrawn => {
                    revoked?;
                    batch.revoke();
                    break;
                }
                _ = cancel.wait_for(|v| *v) => break,
                _ = &mut cutoff => break,
                result = task => if let Some((attachment, charged, next)) = result? {
                    remaining -= attachment.uri.len();
                    raw_remaining -= charged;
                    batch.charged += charged;
                    slots = next;
                    batch.items.push(attachment);
                }
            }
        }
        if let Some(new) = batch.items.get_mut(first..) {
            new.reverse();
        }
        batch.elapsed += start.elapsed();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Slots};

    #[test]
    fn visual_capacity_classifies_pictures_before_charging_their_slot() {
        let motion = Kind::Video {
            duration_ms: 2000,
            frames: 40,
        };
        let mut images = Slots::default();
        for _ in 0..250 {
            images = images.admit(Kind::Image).unwrap();
        }
        assert!(images.can_fetch(false));
        assert!(images.admit(Kind::Image).is_none());
        assert!(images.admit(motion).is_some());

        let mut videos = Slots::default();
        for _ in 0..64 {
            videos = videos.admit(motion).unwrap();
        }
        assert!(!videos.can_fetch(true));
        assert!(videos.can_fetch(false));
        assert!(videos.admit(motion).is_none());
        assert!(videos.admit(Kind::Image).is_some());
    }
}
