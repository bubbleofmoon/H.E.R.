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
}
