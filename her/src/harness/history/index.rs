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

pub(crate) fn current(
    context: &RuntimeContext,
    key: &str,
    view: &Value,
    capacity: usize,
) -> Result<Index, String> {
    let reader = Reader::open(context, key, view)?;
    let mut lines = Vec::new();
    reader.checkpoints(|window, expected| {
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
    while !lines.is_empty() {
        let text = format!("{SECTION}{}\n\n", lines.join("\n"));
        if estimate_tokens(&text) <= capacity && reader.visible(&text) == text {
            return Ok(Index {
                text,
                count: lines.len(),
                cut: offered - lines.len(),
            });
        }
        lines.pop();
    }
    Ok(Index {
        cut: offered,
        ..Default::default()
    })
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
        Ok(crate::model_view::transform_preserving_spans(
            text,
            spans,
            |part| {
                if part.len() < end {
                    return part.to_owned();
                }
                format!("{}{}{}", &part[..start], replacement, &part[end..])
            },
        ))
    }
}
