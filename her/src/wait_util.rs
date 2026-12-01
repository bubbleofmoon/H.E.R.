//! `POST /api/socialV2/wait` 的纯函数部分。
//!
//! 只依据末尾标点提供结构化续接信号；建议等待时长直接使用配置的默认值。

use serde_json::Value;

/// 顺序很重要：**先判「已说完」的终止标点**，再判末尾续接标点。
pub fn looks_like_unfinished(text: &str) -> bool {
    let s = text.trim();
    if s.is_empty() {
        return false;
    }
    let last = s.chars().last().unwrap_or(' ');
    if "。！？!?…～~".contains(last) {
        return false;
    }
    if "，、；：,;:".contains(last) {
        return true;
    }
    false
}

/// 返回配置的默认静默等待时长（不再使用硬编码词表或跨发言人突发覆盖）。
pub fn suggest_quiet_ms(_recent: &[Value], _now: i64, default_quiet_ms: i64) -> i64 {
    default_quiet_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unfinished_heuristics() {
        assert!(!looks_like_unfinished(""));
        assert!(!looks_like_unfinished("好的。"));
        assert!(!looks_like_unfinished("真的吗？"));
        assert!(!looks_like_unfinished("等等……"));
        assert!(!looks_like_unfinished("我跟你讲"));
        assert!(!looks_like_unfinished("但是"));
        assert!(looks_like_unfinished("就是这样，"));
        assert!(!looks_like_unfinished("然后。"));
        assert!(!looks_like_unfinished("然后"));
    }

    #[test]
    fn suggest_quiet_returns_configured_default() {
        let now = 1_000_000i64;
        let quiet = |list: Vec<Value>| suggest_quiet_ms(&list, now, 8000);
        let msg = |text: &str, time: i64, me: bool| json!({"text": text, "time": time, "isSelf": me});

        assert_eq!(quiet(vec![]), 8000, "没有消息用默认值");
        assert_eq!(quiet(vec![msg("好的。", now - 60_000, false)]), 8000);
        assert_eq!(quiet(vec![msg("我跟你讲", now - 60_000, false)]), 8000);
        let burst = vec![
            msg("a", now - 1000, false),
            msg("b", now - 2000, false),
            msg("c", now - 3000, false),
        ];
        assert_eq!(quiet(burst), 8000);
    }

    #[test]
    fn t45_f36_wait_util_uses_structural_punctuation_only_and_configured_default() {
        for finished in ["", "我跟你讲", "但是", "然后", "等等……", "好的。", "真的吗？"] {
            assert!(!looks_like_unfinished(finished), "unexpected unfinished for {finished:?}");
        }
        for cont in ["就是这样，", "先等等、", "补充如下：", "part1;", "part1,", "part1:"] {
            assert!(looks_like_unfinished(cont), "expected continuation for {cont:?}");
        }
        let now = 1_000_000i64;
        let burst = vec![
            json!({"text": "我跟你讲", "time": now - 1000, "isSelf": false}),
            json!({"text": "b", "time": now - 2000, "isSelf": false}),
            json!({"text": "c", "time": now - 3000, "isSelf": false}),
        ];
        assert_eq!(suggest_quiet_ms(&burst, now, 6500), 6500);
    }
}
