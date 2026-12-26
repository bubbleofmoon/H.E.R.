//! Bridge-owned one-Wake grants. The console offers rows, never download references.
use super::{Intake, VisualPermission, VisualPolicy, ENCODED, POLICY_READ};
use crate::{model_view, runtime::RuntimeContext, social_state};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Instant};
use tokio::sync::SemaphorePermit;

pub(crate) struct Grant {
    permission: Arc<VisualPermission>,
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
        let sources = intake.sources(&event.message);
        (!sources.is_empty()).then_some(Self {
            permission,
            epoch,
            sources,
        })
    }
}

struct Receipt {
    grant: Grant,
    row: Value,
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
            || row["isSelf"] != false
            || row["textTruncated"] == true
            || row["hasForward"] == true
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
        let row = model_view::compact_model_message(row);
        // Reserve for queued source descriptors as well as acquired originals.
        // This never waits or holds the social gate.
        let size = row.to_string().len()
            + grant
                .sources
                .iter()
                .map(|v| v.to_string().len())
                .sum::<usize>();
        let Ok(size) = u32::try_from(size) else {
            return;
        };
        if let Ok(space) = ENCODED.try_acquire_many(size) {
            self.0.insert(
                seq,
                Receipt {
                    grant,
                    row,
                    _space: space,
                },
            );
        }
    }

    pub(crate) fn select(
        mut self,
        context: &RuntimeContext,
        key: &str,
        epoch: &str,
        prompt: &str,
        cfg: &Value,
        end: Instant,
    ) -> Option<Selection> {
        let (_, packet, _) = model_view::snapshot_packet(prompt)?;
        let cfg = model_view::with_blacklist_checked(context, cfg).ok()?;
        if !readable(&cfg) {
            return None;
        }
        let VisualPolicy::Enabled(permission) =
            super::visual_input_for(context, key, end.min(Instant::now() + POLICY_READ), true)
                .ok()?
        else {
            return None;
        };
        let mut rows = Rows::default();
        let mut media = Vec::new();
        for shown in packet["messages"].as_array()? {
            let Some(seq) = shown["seq"].as_i64() else {
                continue;
            };
            let Some(receipt) = self.0.remove(&seq) else {
                continue;
            };
            let grant = receipt.grant;
            if grant.permission.as_ref() != permission.as_ref()
                || grant
                    .epoch
                    .as_deref()
                    .is_some_and(|original| original != epoch)
                || shown != &receipt.row
                || model_view::strip_model_chat_data(shown, &cfg) != *shown
            {
                continue;
            }
            let start = media.len() + 1;
            rows.0.push(Row {
                seq,
                shown: receipt.row,
                start,
                count: grant.sources.len(),
            });
            media.extend(grant.sources);
        }
        (!media.is_empty()).then_some(Selection {
            permission: permission.into(),
            media,
            rows,
            cfg,
        })
    }
}

pub(crate) struct Selection {
    pub permission: Arc<VisualPermission>,
    pub media: Vec<Value>,
    pub rows: Rows,
    pub cfg: Value,
}

pub(crate) fn readable(cfg: &Value) -> bool {
    crate::settings::tool_enabled(cfg, "getUnread")
        && crate::config::social_v2(cfg).context.inline_wake_messages
}

struct Row {
    seq: i64,
    shown: Value,
    start: usize,
    count: usize,
}

#[derive(Default)]
pub(crate) struct Rows(Vec<Row>);

impl Rows {
    /// Only the exact complete unread rows on the final owned user message
    /// can supply an attachment or even an omission label.
    pub(crate) fn visible(&self, text: &str) -> BTreeMap<usize, (i64, usize)> {
        let mut slots = BTreeMap::new();
        if let Some((_, packet, _)) = model_view::snapshot_packet(text) {
            for row in &self.0 {
                if packet["messages"]
                    .as_array()
                    .is_some_and(|messages| messages.contains(&row.shown))
                {
                    for i in 0..row.count {
                        slots.insert(row.start + i, (row.seq, i + 1));
                    }
                }
            }
        }
        slots
    }
}
