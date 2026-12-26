//! Keep automatic visual input out of replies, reasoning and tool calls.
use serde_json::Value;
use std::cell::LazyCell;
use std::collections::{hash_map::RandomState, HashSet};
use std::hash::BuildHasher;
use tokio::sync::SemaphorePermit;

const BLOCK: usize = 64;

/// Evicted submissions no longer need a full URI. Keep one private,
/// process-random fingerprint per aligned block, accepting only misses.
/// Never evict a submitted original if retaining its proof would fail.
#[derive(Default)]
pub(super) struct Retired {
    hasher: RandomState,
    sources: Vec<Index>,
    bytes: usize,
}

struct Index {
    blocks: Box<[u64]>,
    short: Box<[u8]>,
    _space: SemaphorePermit<'static>,
}

struct Proof<'a> {
    blocks: &'a [[u8; BLOCK]],
    short: &'a [u8],
}

impl<'a> Proof<'a> {
    fn new(uri: &'a str) -> Option<Self> {
        let (_, data) = uri.split_once(',')?;
        let blocks = data.as_bytes().as_chunks::<BLOCK>().0;
        let short = if blocks.is_empty() {
            data.as_bytes()
        } else {
            &[]
        };
        Some(Self { blocks, short })
    }

    fn bytes(&self) -> usize {
        self.blocks.len() * size_of::<u64>() + self.short.len() + size_of::<Index>()
    }
}

impl Retired {
    pub(super) fn remaining(&self, limit: usize) -> usize {
        limit - self.bytes
    }

    pub(super) fn cost(uri: &str) -> Option<usize> {
        Some(Proof::new(uri)?.bytes())
    }

    pub(super) fn remember(&mut self, uri: &str, limit: usize) -> bool {
        let Some(proof) = Proof::new(uri) else {
            return false;
        };
        let bytes = proof.bytes();
        if bytes > self.remaining(limit) {
            return false;
        }
        let Some(space) = crate::media::visual::reserve_encoded(bytes) else {
            return false;
        };
        let mut blocks = proof
            .blocks
            .iter()
            .map(|v| self.hasher.hash_one(v))
            .collect::<Vec<_>>();
        blocks.sort_unstable();
        self.sources.push(Index {
            blocks: blocks.into_boxed_slice(),
            short: proof.short.into(),
            _space: space,
        });
        self.bytes += bytes;
        true
    }

    fn contains(&self, window: &[u8; BLOCK]) -> bool {
        let hash = self.hasher.hash_one(window);
        self.sources
            .iter()
            .any(|s| s.blocks.binary_search(&hash).is_ok())
    }
}

pub(super) fn refuses<'a>(
    raw: &Value,
    submitted: impl Iterator<Item = &'a str>,
    retired: Option<&'a Retired>,
) -> bool {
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
    let retired = retired.filter(|r| !r.sources.is_empty());
    if let Some(retired) = retired {
        short.extend(
            retired
                .sources
                .iter()
                .map(|s| s.short.as_ref())
                .filter(|s| !s.is_empty()),
        );
    }
    if originals.is_empty() && short.is_empty() && retired.is_none() {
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
            if (used == BLOCK
                && (blocks.contains(&window) || retired.is_some_and(|r| r.contains(&window))))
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
