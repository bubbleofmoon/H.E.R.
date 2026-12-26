//! Keep automatic visual input out of replies, reasoning and tool calls.
use serde_json::Value;
use std::cell::LazyCell;
use std::collections::HashSet;

const BLOCK: usize = 64;

pub(super) fn refuses<'a>(raw: &Value, submitted: impl Iterator<Item = &'a str>) -> bool {
    let mut originals = Vec::new();
    let mut short = Vec::new();
    for uri in submitted {
        let Some((_, data)) = uri.split_once(',') else {
            return true;
        };
        if data.len() < BLOCK {
            short.push(data.as_bytes());
        } else {
            originals.push(data.as_bytes().as_chunks::<BLOCK>().0);
        }
    }
    if originals.is_empty() && short.is_empty() {
        return false;
    }

    // Only index originals when a candidate reaches a full block. Borrow the
    // aligned blocks so memory is bounded by the admitted input, even for a
    // long provider response.
    let blocks = LazyCell::new(|| originals.into_iter().flatten().collect::<HashSet<_>>());
    any_string(raw, &|text| {
        let mut window = [0; BLOCK];
        let mut used = 0;
        for byte in text.bytes() {
            if byte.is_ascii_whitespace() {
                continue;
            }
            if !byte.is_ascii_alphanumeric() && !matches!(byte, b'+' | b'/' | b'=') {
                used = 0;
                continue;
            }
            if used == BLOCK {
                window.copy_within(1.., 0);
                used -= 1;
            }
            window[used] = byte;
            used += 1;
            if (used == BLOCK && blocks.contains(&window))
                || short.iter().any(|data| window[..used].ends_with(data))
            {
                return true;
            }
        }
        false
    })
}

// Look through decoded arguments, including keys. Separate fields cannot
// combine into a match.
fn any_string(value: &Value, matches: &impl Fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => matches(text),
        Value::Array(items) => items.iter().any(|v| any_string(v, matches)),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, v)| matches(key) || any_string(v, matches)),
        _ => false,
    }
}
