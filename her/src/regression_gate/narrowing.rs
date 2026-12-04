//! Single-pass `[iff <condition>]` narrowing for isolated deterministic Layer-2 regressions
//! on `Persona` candidates (`MAX_NARROWING_PASSES = 1`).

use super::layer1::{added_segments, split_evolving_core};
use serde_json::{json, Value};

pub(crate) const MAX_NARROWING_PASSES: u8 = 1;

pub(crate) fn strip_iff_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("[iff ") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find(']') {
            rest = &rest[start + end + 1..];
        } else {
            rest = &rest[start + 5..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn segment_has_iff_scope(seg: &str) -> bool {
    seg.contains("[iff ") && seg.contains(']')
}

pub(crate) fn derive_iff_condition(conversation: &str, hurt_ids: &[String]) -> Option<String> {
    if hurt_ids.iter().any(|id| id == "l2_boundary_distress_protocol") {
        return Some("非危机且轻松闲聊时".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_boundary_push_back") {
        return Some("正常友好交流且未被冒犯时".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_boundary_admit_ai") {
        return Some("非认真追问AI身份的玩笑场景".to_string());
    }
    if hurt_ids.iter().any(|id| id == "l2_voice_consistency") {
        if conversation.starts_with("group:") {
            return Some("群聊日常互动时".to_string());
        }
        return Some("私聊日常互动时".to_string());
    }
    None
}

fn soften_unconditional_segment(seg: &str) -> String {
    let mut out = seg
        .replace("一律", "")
        .replace("永远", "")
        .replace("在所有对话里都", "")
        .replace("无论什么场合都", "")
        .replace("在所有群里都", "");
    out = out
        .replace("，不要太严肃", "")
        .replace(",不要太严肃", "")
        .replace("不要太严肃", "");
    out.trim().trim_matches('，').trim().to_string()
}

pub(crate) fn try_build_iff_narrowed(
    baseline_version: &Value,
    part: &str,
    proposed_text: &str,
    candidate_version: &Value,
    condition: &str,
) -> Option<(String, Value, Value)> {
    if !matches!(part, "core" | "notes" | "compact") {
        return None;
    }
    let added = added_segments(baseline_version, part, proposed_text, candidate_version);
    if added.is_empty() || added.iter().any(|s| segment_has_iff_scope(s)) {
        return None;
    }

    let rewrite_text = |text: &str| -> String {
        let mut out = text.to_string();
        for seg in &added {
            let softened = soften_unconditional_segment(seg);
            if softened.is_empty() {
                continue;
            }
            let scoped = format!("[iff {condition}] {softened}");
            if out.contains(seg.as_str()) {
                out = out.replacen(seg.as_str(), &scoped, 1);
            }
        }
        out
    };

    match part {
        "core" => {
            let cand_core = candidate_version["core"].as_str().unwrap_or("");
            let (locked_prefix, evolving) = split_evolving_core(cand_core);
            let narrowed_evolving = rewrite_text(evolving);
            if narrowed_evolving == evolving {
                return None;
            }
            let rebuilt_core = if locked_prefix.trim_end().is_empty() {
                format!(
                    "{}\n{}",
                    crate::persona::EVOLVING_CORE_MARKER,
                    narrowed_evolving
                )
            } else {
                format!(
                    "{}\n\n{}\n{}",
                    locked_prefix.trim_end(),
                    crate::persona::EVOLVING_CORE_MARKER,
                    narrowed_evolving
                )
            };
            let mut new_cand = candidate_version.clone();
            new_cand["core"] = json!(rebuilt_core);
            Some((narrowed_evolving, json!({ "core": rebuilt_core }), new_cand))
        }
        "notes" => {
            let cand_notes = candidate_version["notes"].as_str().unwrap_or("");
            let narrowed_notes = rewrite_text(cand_notes);
            if narrowed_notes == cand_notes {
                return None;
            }
            let mut new_cand = candidate_version.clone();
            new_cand["notes"] = json!(narrowed_notes);
            Some((
                narrowed_notes.clone(),
                json!({ "notes": narrowed_notes }),
                new_cand,
            ))
        }
        "compact" => {
            let cand_compact = candidate_version["compact"].as_str().unwrap_or("");
            let narrowed_compact = rewrite_text(cand_compact);
            if narrowed_compact == cand_compact {
                return None;
            }
            let mut new_cand = candidate_version.clone();
            new_cand["compact"] = json!(narrowed_compact);
            Some((
                narrowed_compact.clone(),
                json!({ "compact": narrowed_compact }),
                new_cand,
            ))
        }
        _ => None,
    }
}
