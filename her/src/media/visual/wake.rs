//! Bridge-owned one-Wake grants. The console offers rows, never download references.
use super::{Intake, VisualPermission};
use crate::{model_view, social_state};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::SemaphorePermit;

pub(crate) struct Grant {
    permission: Arc<VisualPermission>,
    key: String,
    access: Access,
    epoch: Option<String>,
    sources: Vec<Value>,
}

impl Grant {
    pub(crate) fn bind(
        intake: &Intake,
        event: &crate::Event,
        key: &str,
        admission: &social_state::Admission,
        epoch: Option<String>,
    ) -> Option<Self> {
        let receipt = event.admission_key.as_ref()?;
        let permission = intake.grant(key, std::slice::from_ref(receipt), Some(admission))?;
        let Intake::Live { access, .. } = intake else {
            return None;
        };
        let sources = intake.sources(&event.message);
        (!sources.is_empty()).then_some(Self {
            permission,
            key: receipt.clone(),
            access: *access,
            epoch,
            sources,
        })
    }
}

pub(crate) struct Receipt {
    grant: Grant,
    pub row: Value,
    _space: SemaphorePermit<'static>,
}

/// A handled non-triggering message can still be unread. Keep only live
/// admissions in the unread window and move them once, on the next Wake.
#[derive(Default)]
pub(crate) struct Inbox(BTreeMap<i64, Receipt>);

impl Inbox {
    pub(crate) fn admit(
        &mut self,
        mut grant: Grant,
        conv: &Value,
        key: &str,
        seq: i64,
        now: i64,
        token: &str,
    ) {
        let Some(unread) = conv["unread"].as_array() else {
            return;
        };
        if let Some(first) = unread.first().and_then(|row| row["seq"].as_i64()) {
            self.0.retain(|seq, _| *seq >= first);
        }
        let Some(row) = unread.last() else { return };
        if seq <= 0
            || row["seq"] != seq
            || row["time"] != now
            || row["inboundKey"] != key
            || row["textTruncated"] == true
            || grant
                .epoch
                .as_ref()
                .is_some_and(|e| *e != social_state::generation(token))
        {
            return;
        }
        if !token.is_empty() {
            grant.epoch = Some(social_state::generation(token));
        }
        if let Some(receipt) = Receipt::new(grant, row) {
            self.0.insert(seq, receipt);
        }
    }

    pub(crate) fn take(&mut self, seq: i64) -> Option<Receipt> {
        self.0.remove(&seq)
    }
}

impl Receipt {
    fn new(mut grant: Grant, row: &Value) -> Option<Self> {
        if row["inboundKey"] != grant.key || row["isSelf"] != false || row["hasForward"] == true {
            return None;
        }
        if row["textTruncated"] == true {
            // A preview can hide a video, and literal markers are ordinary text.
            // Match segment metadata in order before compaction removes references.
            // Keep the original sources with their additional size declarations.
            let mut media = row["media"].as_array()?.iter();
            grant.sources.retain(|source| {
                matches!(source["kind"].as_str(), Some("image" | "sticker" | "face"))
                    && media.any(|item| {
                        item.as_object().is_some_and(|fields| {
                            fields.iter().all(|(k, v)| source.get(k) == Some(v))
                        })
                    })
            });
            if grant.sources.is_empty() {
                return None;
            }
        }
        let row = model_view::compact_model_message(row);
        // This reservation never waits, including during publication.
        let size = row.to_string().len()
            + grant
                .sources
                .iter()
                .map(|v| v.to_string().len())
                .sum::<usize>();
        Some(Self {
            grant,
            row,
            _space: super::reserve_encoded(size)?,
        })
    }

    pub(crate) fn sources(
        self,
        permission: &VisualPermission,
        epoch: &str,
        guard: &Guard,
        required: u16,
    ) -> Option<Vec<Value>> {
        let grant = self.grant;
        (grant.permission.as_ref() == permission
            && grant
                .epoch
                .as_deref()
                .is_none_or(|original| original == epoch)
            && guard.allows(required)
            && guard.initial.unchanged(grant.access) & required == required)
            .then_some(grant.sources)
    }
}

#[derive(Default)]
struct Deliveries {
    opening: Inbox,
    arrivals: Inbox,
}

/// Leaf lock, taken after the social gate for fresh arrivals. Never take
/// ControlState or any other lock, perform I/O or await while holding this.
#[derive(Default, Clone)]
pub(crate) struct Channel(Arc<Mutex<Deliveries>>);

pub(crate) struct Admission {
    pub channel: Channel,
    pub opening: Inbox,
    pub permission: Arc<VisualPermission>,
    pub access: Access,
}

impl Channel {
    pub(crate) fn bind(
        &self,
        context: &crate::runtime::RuntimeContext,
        key: &str,
        route: &crate::harness::ModelRoute,
    ) -> Option<Admission> {
        // Only this admission can use opening receipts. A failed binding
        // releases their space without disturbing arrivals on the channel.
        let opening = std::mem::take(&mut self.0.lock().unwrap_or_else(|p| p.into_inner()).opening);
        if !route.routes[0].spec.visual_model() {
            return None;
        }
        let end = std::time::Instant::now() + super::POLICY_READ;
        let (super::VisualPolicy::Enabled(permission), access) =
            super::visual_input_for(context, key, end, true, super::VisualRead::Preflight).ok()?
        else {
            return None;
        };
        (route.routes[0].matches_visual(&permission) && std::time::Instant::now() < end).then(
            || Admission {
                channel: self.clone(),
                opening,
                permission: permission.into(),
                access,
            },
        )
    }

    pub(crate) fn receive(&self, inbox: Inbox) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).opening = inbox;
    }

    pub(crate) fn publish(&self, grant: Grant, row: &Value, generation: &str) {
        let Some(seq) = row["seq"].as_i64() else {
            return;
        };
        if grant.epoch.as_deref() != Some(generation) || seq <= 0 {
            return;
        }
        let Some(receipt) = Receipt::new(grant, row) else {
            return;
        };
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .arrivals
            .0
            .insert(seq, receipt);
    }

    pub(crate) fn matches(&self, seq: i64, row: &Value) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .arrivals
            .0
            .get(&seq)
            .is_some_and(|r| r.row == *row)
    }

    pub(crate) fn take(&self, seq: i64) -> Option<Receipt> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .arrivals
            .take(seq)
    }
}

const FLAGS: [&str; 8] = [
    "getUnread",
    "getRecent",
    "waitMessages",
    "sendMessage",
    "sendBurst",
    "sendGroup",
    "sendPrivate",
    "reply",
];
pub(crate) const UNREAD: u16 = 1;
pub(crate) const RECENT: u16 = 2;
pub(crate) const WAIT: u16 = 4;
pub(crate) const INLINE: u16 = 1 << 8;
pub(crate) fn sender(name: &str) -> Option<u16> {
    match name {
        "qq_send_message" => Some(1 << 3),
        "qq_send_burst" => Some(1 << 4),
        "qq_send_group_message" => Some(1 << 5),
        "qq_send_private_message" => Some(1 << 6),
        "qq_reply" => Some(1 << 7),
        _ => None,
    }
}

/// Capture the applicable tool revisions in the same transaction as the
/// primary. An unrelated read's withdrawal cannot revoke a different path.
#[derive(Clone, Copy, Default)]
pub(crate) struct Access {
    revisions: [i64; FLAGS.len()],
    enabled: u16,
}

pub(crate) fn tool_index(key: &str) -> Option<usize> {
    let name = key.strip_prefix("socialV2.tools.")?;
    FLAGS.iter().position(|&flag| flag == name)
}

impl Access {
    pub(crate) fn from_config(raw: &Value, cfg: &Value) -> Self {
        // The ordinary overlay can replace a null parent when applying
        // a sibling. Check parents on disk and switches after overrides.
        let readable = |section: &str, name: &str| {
            raw.get("socialV2").is_none_or(|social| {
                social.is_object() && social.get(section).is_none_or(Value::is_object)
            }) && cfg["socialV2"][section].get(name).is_none_or(Value::is_boolean)
        };
        let mut enabled = if readable("context", "inlineWakeMessages")
            && crate::config::social_v2(cfg).context.inline_wake_messages
        {
            INLINE
        } else {
            0
        };
        for (i, flag) in FLAGS.iter().enumerate() {
            if readable("tools", flag) && crate::settings::tool_enabled(cfg, flag) {
                enabled |= 1 << i;
            }
        }
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(crate) fn set_revision(&mut self, key: &str, revision: i64) {
        if let Some(index) = tool_index(key) {
            self.revisions[index] = revision;
        }
    }

    fn unchanged(self, other: Self) -> u16 {
        let mut enabled = self.enabled & other.enabled;
        for (i, revision) in self.revisions.iter().enumerate() {
            if *revision != other.revisions[i] {
                enabled &= !(1 << i);
            }
        }
        enabled
    }
}

pub(crate) struct Guard {
    initial: Access,
    enabled: AtomicU16,
}

impl Guard {
    pub(crate) fn new(initial: Access) -> Self {
        Self {
            initial,
            enabled: AtomicU16::new(initial.enabled),
        }
    }

    pub(crate) fn observe(&self, access: Access) {
        self.enabled
            .fetch_and(self.initial.unchanged(access), Ordering::Relaxed);
    }

    pub(crate) fn restrict(&self, cfg: &Value) {
        self.enabled
            .fetch_and(Access::from_config(cfg, cfg).enabled, Ordering::Relaxed);
    }

    pub(crate) fn mask(&self) -> u16 {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn allows(&self, required: u16) -> bool {
        self.enabled.load(Ordering::Relaxed) & required == required
    }
}
