//! Active ECMAScript-compatible whitespace, UTF-16 length/slicing, and inject-limit helpers.

use serde_json::Value;

pub const ROLE_INJECT_MAX_CHARS_DEFAULT: usize = 6000;

/// JS `\s` (ECMAScript WhiteSpace + LineTerminator).
pub fn js_is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0B}'
            | '\u{0C}'
            | '\r'
            | ' '
            | '\u{A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// JS `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(js_is_space)
}

/// JS `String.prototype.length` in UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `s.slice(0, max)` by UTF-16 code units without splitting surrogate pairs.
pub fn utf16_take(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > max {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// `applyRoleInjectLimit`: non-finite/non-numeric falls back to 6000, else rounds and clamps to 1000..=20000.
pub fn apply_inject_limit(value: Option<&Value>) -> usize {
    let Some(n) = value.and_then(|v| v.as_f64()) else {
        return ROLE_INJECT_MAX_CHARS_DEFAULT;
    };
    if !n.is_finite() {
        return ROLE_INJECT_MAX_CHARS_DEFAULT;
    }
    (n.round() as i64).clamp(1000, 20000) as usize
}

/// JS 的 `truncateText(value, max)`：按 UTF-16 码元截断，且不切出孤立代理。
pub fn truncate_text(value: &str, max: i64) -> String {
    let limit = if max <= 0 { 0 } else { max as usize };
    if limit == 0 {
        return String::new();
    }
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= limit {
        return value.to_string();
    }
    let mut cut = limit;
    let code = units[cut - 1];
    if (0xd800..=0xdbff).contains(&code) {
        cut -= 1; // Back up one code unit when landing on a high surrogate.
    }
    if cut == 0 {
        // With limit=1 and a leading surrogate pair, retain one complete scalar.
        let first = units[0];
        let second = *units.get(1).unwrap_or(&0);
        cut = if (0xd800..=0xdbff).contains(&first) && (0xdc00..=0xdfff).contains(&second) {
            2
        } else {
            1
        };
    }
    String::from_utf16_lossy(&units[..cut])
}

/// Retain the trailing `max` UTF-16 code units, preserving a complete surrogate pair if `start` falls in the middle.
pub fn truncate_text_tail(value: &str, max: i64) -> String {
    let limit = if max <= 0 { 0 } else { max as usize };
    if limit == 0 {
        return String::new();
    }
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= limit {
        return value.to_string();
    }
    let mut start = units.len() - limit;
    if (0xdc00..=0xdfff).contains(&units[start]) {
        // &str 里没有孤儿低代理：前一个码元必然是同一对的高代理
        start -= 1;
    }
    String::from_utf16_lossy(&units[start..])
}

/// JS 的 `redactKnownTokensOnly`：把已知会话令牌替换成 `***`。
pub fn redact_tokens(text: &str, tokens: &[String]) -> String {
    let mut s = text.to_string();
    for token in tokens {
        if !token.is_empty() && s.contains(token.as_str()) {
            s = s.replace(token.as_str(), "***");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn utf16_len_counts_code_units_not_code_points() {
        assert_eq!(utf16_len("abc"), 3);
        assert_eq!(utf16_len("小鲸鱼"), 3);
        assert_eq!(utf16_len("🐟"), 2);
        assert_eq!("🐟".chars().count(), 1);
        assert_eq!(utf16_take("a🐟b", 3), "a🐟");
        assert_eq!(utf16_take("a🐟b", 2), "a");
    }

    #[test]
    fn inject_limit_clamps_like_js() {
        assert_eq!(apply_inject_limit(None), 6000);
        assert_eq!(apply_inject_limit(Some(&json!("abc"))), 6000);
        assert_eq!(apply_inject_limit(Some(&json!(10))), 1000);
        assert_eq!(apply_inject_limit(Some(&json!(99999))), 20000);
        assert_eq!(apply_inject_limit(Some(&json!(4321))), 4321);
        assert_eq!(apply_inject_limit(Some(&json!(4321.6))), 4322);
    }

    #[test]
    fn utf8_space_differs_from_js_space() {
        assert!(js_is_space('\u{FEFF}'));
        assert!(!'\u{FEFF}'.is_whitespace());
        assert!(!js_is_space('\u{0085}'));
        assert!('\u{0085}'.is_whitespace());
    }

    #[test]
    fn js_trim_handles_ecmascript_whitespace() {
        assert_eq!(js_trim("\u{FEFF}\u{3000} hello \u{2028}"), "hello");
    }

    #[test]
    fn truncate_text_matches_js_semantics() {
        assert_eq!(truncate_text("abcdef", 3), "abc");
        assert_eq!(truncate_text("abc", 3), "abc");
        assert_eq!(truncate_text("abc", 0), "");
        // Split mid-surrogate: step back one unit to avoid an unpaired high surrogate.
        assert_eq!(truncate_text("a🐟b", 2), "a");
        // Keep one full scalar when limit=1 starts on a surrogate pair.
        assert_eq!(truncate_text("🐟b", 1), "🐟");
    }

    #[test]
    fn truncate_text_tail_matches_js_semantics() {
        assert_eq!(truncate_text_tail("abcdef", 3), "def");
        assert_eq!(truncate_text_tail("abc", 3), "abc");
        assert_eq!(truncate_text_tail("abc", 0), "");
        // Mid-surrogate split: keep the full pair.
        assert_eq!(truncate_text_tail("a🐟b", 2), "🐟b");
    }

    #[test]
    fn redact_replaces_known_tokens_only() {
        let out = redact_tokens("我的令牌是 abc123，别外传", &["abc123".to_string()]);
        assert_eq!(out, "我的令牌是 ***，别外传");
        assert_eq!(redact_tokens("无关内容", &["abc123".to_string()]), "无关内容");
    }
}
