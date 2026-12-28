//! A wake carries a small, live directory, separate from installed briefing
//! sections. The directory never includes prose or derives links from text.
use super::{anchor, Reader};
use crate::{briefing::estimate_tokens, runtime::RuntimeContext};
use serde_json::Value;

const SECTION: &str = "【简报节 history】\n";
const LIMIT: usize = 5;

#[derive(Default)]
pub(crate) struct Index {
    pub text: String,
    pub count: usize,
    pub cut: usize,
}

#[derive(Default)]
pub(crate) struct Collected {
    offered: usize,
    candidates: Vec<(Index, usize)>,
}

impl Collected {
    /// Fit pre-validated directory prefixes against `capacity` without touching SQLite or views.
    pub(crate) fn fit(self, capacity: usize) -> Index {
        self.candidates
            .into_iter()
            .find(|(_, tokens)| *tokens <= capacity)
            .map(|(idx, _)| idx)
            .unwrap_or(Index {
                cut: self.offered,
                ..Default::default()
            })
    }
}

/// Use the same authorized reader and remaining Wake time as the query cues.
/// Ordinary delivery refreshes use their own fresh reader without a Wake deadline.
pub(crate) fn collect(
    reader: &Reader<'_>,
    view: &Value,
    deadline: Option<std::time::Instant>,
) -> Result<Collected, String> {
    let mut lines = Vec::new();
    reader.checkpoints(deadline, |window, expected| {
        let links = anchor::visible_links(window);
        if !links.is_empty() {
            let mut line = anchor::header(&links, view, 96);
            if links.len() < expected {
                line.push_str("〔部分原文不可用〕");
            }
            // Neither a masked date nor a cut sequence is a usable reference.
            if reader.visible(&line) == line && !lines.contains(&line) {
                lines.push(line);
            }
        }
        lines.len() < LIMIT
    })?;
    let offered = lines.len();
    let mut candidates = Vec::new();
    while !lines.is_empty() {
        if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err("wake briefing read budget expired".into());
        }
        let text = format!("{SECTION}{}\n\n", lines.join("\n"));
        if reader.visible(&text) == text {
            let tokens = estimate_tokens(&text);
            candidates.push((
                Index {
                    text,
                    count: lines.len(),
                    cut: offered - lines.len(),
                },
                tokens,
            ));
        }
        lines.pop();
    }
    Ok(Collected {
        offered,
        candidates,
    })
}

pub(crate) fn current(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    capacity: usize,
) -> Result<Index, String> {
    #[cfg(test)]
    if context
        .scenario
        .as_ref()
        .and_then(|s| s.upgrade())
        .is_some_and(|s| s.fail_compaction_history())
    {
        return Err("fixture final history read failed".into());
    }
    let reader = Reader::open(context, key, view)?;
    Ok(collect(&reader, view, None)?.fit(capacity))
}

/// Only an admitted, typed wake can have this slot. Clock and live directory
/// come before every trusted instruction span in both full and delta forms.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(crate) struct Slot {
    pub capacity: usize,
    pub present: bool,
}

impl Slot {
    /// Replace just the bridge-owned directory. Older rounds and summary
    /// input always drop it. A fresh request may include a new checkpoint
    /// created after wake assembly, without widening its snapshot.
    pub(crate) fn replace(
        self,
        text: &str,
        spans: &mut Vec<(usize, usize)>,
        material_span: Option<&mut Option<(usize, usize)>>,
        replacement: &str,
    ) -> Result<String, String> {
        let after = |start| {
            text.get(start..)
                .and_then(|rest| rest.find("\n\n"))
                .map(|offset| start + offset + 2)
                .ok_or("invalid history directory slot")
        };
        let start = after(0)?;
        let end = if self.present { after(start)? } else { start };
        if !text[end..].starts_with("【简报 revision=") && !text[end..].starts_with("【唤醒增量】")
        {
            return Err("invalid history directory boundary".into());
        }
        crate::model_view::transform_preserving_spans_and_material(
            text,
            spans,
            material_span,
            |part| {
                if part.len() < end {
                    return part.to_owned();
                }
                format!("{}{}{}", &part[..start], replacement, &part[end..])
            },
        )
        .ok_or_else(|| "invalid Material boundary during directory refresh".to_string())
    }
}
