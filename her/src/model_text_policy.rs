//! The #142 denied-term policy for model-bound text (#243). Text settings, history summaries,
//! upstream captures and rendered-surface tests call `denied_terms` on whole texts. The model-view strip calls
//! `replacement_adds_denied_term` at each redaction boundary. Both checks share the term list and the matcher.

use std::ops::Range;
use unicode_normalization::UnicodeNormalization;

/// Latin terms, matched case-insensitively as whole words (an ASCII letter or digit on either side is not a match, so
/// `dshReady` or `qq_send_message` pass while `user/dsh` and `deepseek娘` fail).
const DENIED_WORDS: [&str; 13] = [
    "deepseek", "dsh", "harness", "opencode", "codex", "claude", "anthropic", "astrbot", "cliproxy", "antigravity",
    "openai", "chatgpt", "gpt",
];

/// Phrases matched case-insensitively anywhere.
const DENIED_PHRASES: [&str; 9] = ["cli-proxy", "人工智能", "机器人", "语言模型", "大模型", "模型", "智能体", "助手", "深度求索"];
const DENIED_PROVIDER_PHRASES: [&str; 2] = ["cli-proxy", "深度求索"];

/// The #142 denied terms in model-bound text, each once. Text is read with NFKC normalization, UTS #39 confusable
/// skeletons, invisible format stripping (as joiner, boundary, or both), split-letter/Han collapsing, and as-written,
/// so homoglyphs, compatibility forms, zero-width splits and separator splits are caught without breaking word-boundary
/// guards. Terms appear in the order the readings first find them.
pub(crate) fn denied_terms(text: &str) -> Vec<String> {
    let mut denied = Vec::new();
    visit_denied_terms(text, false, true, |term, _| {
        if !denied.contains(&term) {
            denied.push(term);
        }
        true
    });
    denied.into_iter().map(str::to_owned).collect()
}

/// Internal harness/provider terms only (without self-referential AI/assistant phrases used in
/// owner-approved persona honesty clauses), using the full NFKC/confusable/split matcher.
pub(crate) fn denied_provider_terms(text: &str) -> Vec<String> {
    let mut denied = Vec::new();
    visit_denied_terms(text, false, false, |term, _| {
        if !denied.contains(&term) {
            denied.push(term);
        }
        true
    });
    denied.into_iter().map(str::to_owned).collect()
}

// Each reading treats a format run as absent or as a separator. Denied spans start and end on non-format
// characters, so before and after can use the same compacted side coordinates.
const FORMAT_MARKER: char = '\u{00ad}';

fn collapse_format_char(c: char, in_format_run: &mut bool) -> Option<char> {
    let format = is_invisible_format(c);
    let continuing_run = std::mem::replace(in_format_run, format);
    if format {
        (!continuing_run).then_some(FORMAT_MARKER)
    } else {
        Some(c)
    }
}

/// Append text to the matcher input, merging format runs even across successive appends.
pub(crate) fn push_compact_format_runs(compact: &mut String, text: &str) {
    let mut in_format_run = compact.ends_with(FORMAT_MARKER);
    compact.extend(
        text.chars()
            .filter_map(|c| collapse_format_char(c, &mut in_format_run)),
    );
}

/// Compacted input to the right of a deletion. Occurrences are visited in source order, so each
/// source character is counted toward the compacted offset at most once per strip entry and round.
pub(crate) struct StripRightContext<'a> {
    compact: String,
    source: &'a str,
    source_offset: usize,
    compact_offset: usize,
    in_format_run: bool,
}

impl<'a> StripRightContext<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        let mut compact = String::with_capacity(source.len());
        push_compact_format_runs(&mut compact, source);
        Self {
            compact,
            source,
            source_offset: 0,
            compact_offset: 0,
            in_format_run: false,
        }
    }

    pub(crate) fn at(&mut self, end: usize) -> &str {
        self.compact_offset += self.source[self.source_offset..end]
            .chars()
            .filter_map(|c| collapse_format_char(c, &mut self.in_format_run))
            .map(char::len_utf8)
            .sum::<usize>();
        self.source_offset = end;
        // If the cut lands inside a run, its representative also belongs in the remaining suffix.
        let mut start = self.compact_offset;
        if self.in_format_run && self.source[end..].starts_with(is_invisible_format) {
            start -= FORMAT_MARKER.len_utf8();
        }
        &self.compact[start..]
    }
}

/// A visible marker can expose a denied word by creating a word edge. Compare occurrences at
/// the same source coordinates so a term elsewhere does not authorize that new match.
pub(crate) fn replacement_adds_denied_term(left: &str, removed: &str, marker: &str, right: &str) -> bool {
    const MAX_SCAN_CHARS: usize = 512;
    let context = DENIED_WORDS
        .iter()
        .chain(&DENIED_PHRASES)
        .map(|term| term.chars().count())
        .max()
        .unwrap_or(2)
        + 1;
    let is_content = |&(_, c): &(usize, char)| !is_invisible_format(c) && !is_latin_split_separator(c);
    let start = left
        .char_indices()
        .rev()
        .take(MAX_SCAN_CHARS)
        .filter(is_content)
        .nth(context - 1)
        .map_or_else(
            || left.char_indices().rev().nth(MAX_SCAN_CHARS - 1).map_or(0, |(i, _)| i),
            |(i, _)| i,
        );
    let end = right
        .char_indices()
        .take(MAX_SCAN_CHARS)
        .filter(is_content)
        .nth(context)
        .map_or_else(
            || right.char_indices().nth(MAX_SCAN_CHARS).map_or(right.len(), |(i, _)| i),
            |(i, _)| i,
        );
    let (left, right) = (&left[start..], &right[..end]);
    let after = occurrences(&format!("{left}{marker}{right}"));
    if after.is_empty() {
        return false;
    }
    let before = occurrences(&format!("{left}{removed}{right}"));
    let marker_start = left.len();
    let marker_end = marker_start + marker.len();
    after.into_iter().any(|(term, span)| {
        if span.end <= marker_start {
            !before.contains(&(term, span))
        } else if span.start >= marker_end {
            let offset = |at| at - marker.len() + removed.len();
            !before.contains(&(term, offset(span.start)..offset(span.end)))
        } else {
            true
        }
    })
}

fn occurrences(text: &str) -> Vec<(&'static str, Range<usize>)> {
    let mut matches = Vec::new();
    visit_denied_terms(text, true, true, |term, span| {
        matches.push((term, span));
        false
    });
    matches
}

/// Whether `c` is an invisible format character (general category Cf), which the check reads through.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{0890}'..='\u{0891}'
            | '\u{08E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}' | '\u{110CD}' | '\u{13430}'..='\u{13438}' | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}'
    )
}

fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
    )
}

fn is_han_split_separator(c: char) -> bool {
    (c.is_whitespace() && c != '\n' && c != '\r')
        || matches!(
            c,
            '.' | '-' | '_' | '·' | '•' | '‧' | '・' | '*' | '~'
        )
}

fn is_latin_split_separator(c: char) -> bool {
    is_han_split_separator(c) || matches!(c, '/' | '|' | '+')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Nfkc,
    LowerSkeleton,
    Skeleton,
    Written,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitRunKind {
    Latin,
    Han,
}

#[derive(Clone, Copy)]
enum SplitPiece {
    Latin { start: usize, end: usize, single_letter: bool },
    Han { start: usize, end: usize },
    Sep { start: usize, end: usize, han_ok: bool },
    Other { start: usize, end: usize },
}

impl SplitPiece {
    fn token_bounds(&self, kind: SplitRunKind) -> Option<(usize, usize)> {
        match (kind, self) {
            (SplitRunKind::Latin, SplitPiece::Latin { start, end, single_letter: true })
            | (SplitRunKind::Han, SplitPiece::Han { start, end }) => Some((*start, *end)),
            _ => None,
        }
    }

    fn sep_bounds(&self, kind: SplitRunKind) -> Option<(usize, usize)> {
        match (kind, self) {
            (SplitRunKind::Latin, SplitPiece::Sep { start, end, .. })
            | (SplitRunKind::Han, SplitPiece::Sep { start, end, han_ok: true }) => {
                Some((*start, *end))
            }
            _ => None,
        }
    }

    fn bounds(&self) -> (usize, usize) {
        match *self {
            SplitPiece::Latin { start, end, .. }
            | SplitPiece::Han { start, end }
            | SplitPiece::Sep { start, end, .. }
            | SplitPiece::Other { start, end } => (start, end),
        }
    }
}

struct MatchText {
    text: String,
    source_spans: Option<Vec<Range<usize>>>,
    format_edges: Vec<usize>,
    same_unit_bits: Option<Vec<u64>>,
    prev_unit_id: u32,
    #[cfg(test)]
    tracked_bytes: usize,
}

#[cfg(test)]
mod peak_meter {
    use std::cell::RefCell;

    #[derive(Default)]
    struct State {
        active: bool,
        current: usize,
        peak: usize,
    }

    thread_local! {
        static METER: RefCell<State> = RefCell::new(State::default());
    }

    pub(super) fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
        METER.with(|m| {
            let mut s = m.borrow_mut();
            *s = State { active: true, current: 0, peak: 0 };
        });
        let out = f();
        let peak = METER.with(|m| {
            let mut s = m.borrow_mut();
            let peak = s.peak;
            s.active = false;
            peak
        });
        (out, peak)
    }

    pub(super) fn alloc(bytes: usize) {
        METER.with(|m| {
            let mut s = m.borrow_mut();
            if s.active {
                s.current = s.current.saturating_add(bytes);
                s.peak = s.peak.max(s.current);
            }
        });
    }

    pub(super) fn free(bytes: usize) {
        METER.with(|m| {
            let mut s = m.borrow_mut();
            if s.active {
                s.current = s.current.saturating_sub(bytes);
            }
        });
    }
}

#[cfg(test)]
impl Drop for MatchText {
    fn drop(&mut self) {
        peak_meter::free(self.tracked_bytes);
    }
}

struct PieceStream<'a> {
    match_text: &'a MatchText,
    pos: usize,
    edge_idx: usize,
    buf: [Option<SplitPiece>; 3],
    len: usize,
}

impl<'a> PieceStream<'a> {
    fn new(match_text: &'a MatchText) -> Self {
        Self {
            match_text,
            pos: 0,
            edge_idx: 0,
            buf: [None, None, None],
            len: 0,
        }
    }

    fn fill(&mut self, want: usize) {
        while self.len < want {
            let Some(piece) = self.match_text.next_piece(&mut self.pos, &mut self.edge_idx) else {
                break;
            };
            self.buf[self.len] = Some(piece);
            self.len += 1;
        }
    }

    fn peek(&mut self, idx: usize) -> Option<SplitPiece> {
        self.fill(idx + 1);
        if idx < self.len { self.buf[idx] } else { None }
    }

    fn advance(&mut self, count: usize) {
        for _ in 0..count {
            if self.len == 0 {
                break;
            }
            self.buf[0] = self.buf[1];
            self.buf[1] = self.buf[2];
            self.buf[2] = None;
            self.len -= 1;
        }
    }
}

impl MatchText {
    fn new(capacity: usize, track_spans: bool, _track_units: bool) -> Self {
        let m = Self {
            text: String::with_capacity(capacity),
            source_spans: track_spans.then(|| Vec::with_capacity(capacity)),
            format_edges: Vec::new(),
            same_unit_bits: None,
            prev_unit_id: 0,
            #[cfg(test)]
            tracked_bytes: 0,
        };
        #[cfg(test)]
        let mut m = m;
        #[cfg(test)]
        m.sync_meter();
        m
    }

    #[cfg(test)]
    fn heap_bytes(&self) -> usize {
        self.text.capacity()
            + self.source_spans.as_ref().map_or(0, |v| v.capacity() * std::mem::size_of::<Range<usize>>())
            + self.format_edges.capacity() * std::mem::size_of::<usize>()
            + self.same_unit_bits.as_ref().map_or(0, |v| v.capacity() * std::mem::size_of::<u64>())
    }

    #[cfg(test)]
    fn sync_meter(&mut self) {
        let now = self.heap_bytes();
        if now > self.tracked_bytes {
            peak_meter::alloc(now - self.tracked_bytes);
        } else if now < self.tracked_bytes {
            peak_meter::free(self.tracked_bytes - now);
        }
        self.tracked_bytes = now;
    }

    fn push(&mut self, c: char, source: &Range<usize>, unit_id: u32) {
        let pos = self.text.len();
        let len = c.len_utf8();
        self.text.push(c);
        if let Some(spans) = &mut self.source_spans {
            spans.extend(std::iter::repeat_n(source.clone(), len));
        }
        if unit_id != 0 {
            if unit_id == self.prev_unit_id {
                let need_words = (pos + len).div_ceil(64);
                let bits = self.same_unit_bits.get_or_insert_with(|| vec![0u64; need_words]);
                if bits.len() < need_words {
                    bits.resize(need_words, 0);
                }
                for byte_idx in pos..pos + len {
                    bits[byte_idx / 64] |= 1u64 << (byte_idx % 64);
                }
            }
            self.prev_unit_id = unit_id;
        }
    }

    fn push_slice_from(&mut self, src: &MatchText, start: usize, end: usize, extra_leading_edge: bool) {
        let dst_start = self.text.len();
        self.text.push_str(&src.text[start..end]);
        if let (Some(dst_spans), Some(src_spans)) = (&mut self.source_spans, &src.source_spans) {
            dst_spans.extend_from_slice(&src_spans[start..end]);
        }
        let lo = src.format_edges.partition_point(|&e| e < start);
        let hi = src.format_edges.partition_point(|&e| e < end);
        let mut pushed_leading = false;
        for &e in &src.format_edges[lo..hi] {
            if e == start {
                pushed_leading = true;
            }
            self.format_edges.push(dst_start + (e - start));
        }
        if extra_leading_edge && !pushed_leading {
            let insert_at = self.format_edges.partition_point(|&e| e < dst_start);
            if self.format_edges.get(insert_at) != Some(&dst_start) {
                self.format_edges.insert(insert_at, dst_start);
            }
        }
    }

    fn has_format_edge_in(&self, start: usize, end: usize) -> bool {
        let idx = self.format_edges.partition_point(|&e| e < start);
        self.format_edges.get(idx).is_some_and(|&e| e < end)
    }

    fn is_single_unit_run(&self, start: usize, end: usize) -> bool {
        if end - start <= 1 {
            return true;
        }
        let Some(bits) = &self.same_unit_bits else {
            return false;
        };
        (start + 1..end).all(|b| bits.get(b / 64).is_some_and(|word| (word >> (b % 64)) & 1 != 0))
    }

    fn next_piece(&self, pos: &mut usize, edge_idx: &mut usize) -> Option<SplitPiece> {
        let ch = self.text[*pos..].chars().next()?;
        if ch.is_ascii_alphanumeric() {
            let mut end = *pos + ch.len_utf8();
            while let Some(next) = self.text[end..].chars().next() {
                while self.format_edges.get(*edge_idx).is_some_and(|&e| e < end) {
                    *edge_idx += 1;
                }
                if !next.is_ascii_alphanumeric() || self.format_edges.get(*edge_idx) == Some(&end) {
                    break;
                }
                end += next.len_utf8();
            }
            let all_alpha = self.text[*pos..end].chars().all(|c| c.is_ascii_alphabetic());
            let single_unit = self.is_single_unit_run(*pos, end);
            let piece = SplitPiece::Latin {
                start: *pos,
                end,
                single_letter: all_alpha && single_unit,
            };
            *pos = end;
            Some(piece)
        } else if is_han(ch) {
            let end = *pos + ch.len_utf8();
            let piece = SplitPiece::Han { start: *pos, end };
            *pos = end;
            Some(piece)
        } else if is_latin_split_separator(ch) {
            let mut end = *pos + ch.len_utf8();
            let mut han_ok = is_han_split_separator(ch);
            while let Some(next) = self.text[end..].chars().next() {
                if !is_latin_split_separator(next) {
                    break;
                }
                han_ok &= is_han_split_separator(next);
                end += next.len_utf8();
            }
            let piece = SplitPiece::Sep { start: *pos, end, han_ok };
            *pos = end;
            Some(piece)
        } else {
            let end = *pos + ch.len_utf8();
            let piece = SplitPiece::Other { start: *pos, end };
            *pos = end;
            Some(piece)
        }
    }

    /// Collapse runs of >= 2 standalone single-letter Latin tokens separated by `is_latin_split_separator`,
    /// and `is_han_split_separator` runs between Han characters, preserving `source_spans` and `format_edges`.
    fn collapse_splits(&self) -> Option<Self> {
        let mut stream = PieceStream::new(self);
        let mut out: Option<MatchText> = None;

        while let Some(p0) = stream.peek(0) {
            let kind = if p0.token_bounds(SplitRunKind::Latin).is_some()
                && stream.peek(1).and_then(|p| p.sep_bounds(SplitRunKind::Latin)).is_some()
                && stream.peek(2).and_then(|p| p.token_bounds(SplitRunKind::Latin)).is_some()
            {
                Some(SplitRunKind::Latin)
            } else if p0.token_bounds(SplitRunKind::Han).is_some()
                && stream.peek(1).and_then(|p| p.sep_bounds(SplitRunKind::Han)).is_some()
                && stream.peek(2).and_then(|p| p.token_bounds(SplitRunKind::Han)).is_some()
            {
                Some(SplitRunKind::Han)
            } else {
                None
            };

            if let Some(kind) = kind {
                let Some((first_s, first_e)) = p0.token_bounds(kind) else {
                    stream.advance(1);
                    continue;
                };
                let out_ref = out.get_or_insert_with(|| {
                    let mut m = MatchText::new(self.text.len(), self.source_spans.is_some(), false);
                    if first_s > 0 {
                        m.push_slice_from(self, 0, first_s, false);
                    }
                    m
                });
                out_ref.push_slice_from(self, first_s, first_e, false);
                stream.advance(1);
                while let (Some(sep), Some(tok)) = (stream.peek(0), stream.peek(1)) {
                    let (Some((sep_s, sep_e)), Some((next_s, next_e))) =
                        (sep.sep_bounds(kind), tok.token_bounds(kind))
                    else {
                        break;
                    };
                    let sep_edge = self.has_format_edge_in(sep_s, sep_e);
                    out_ref.push_slice_from(self, next_s, next_e, sep_edge);
                    stream.advance(2);
                }
            } else {
                if let Some(out_ref) = &mut out {
                    let (start, end) = p0.bounds();
                    out_ref.push_slice_from(self, start, end, false);
                }
                stream.advance(1);
            }
        }
        #[cfg(test)]
        if let Some(out_ref) = &mut out {
            out_ref.sync_meter();
        }
        out
    }

    fn matches(
        &self,
        pattern: &str,
        term: &'static str,
        word_char: Option<fn(char) -> bool>,
        visit: &mut impl FnMut(&'static str, Range<usize>) -> bool,
    ) {
        for (start, _) in self.text.match_indices(pattern) {
            let end = start + pattern.len();
            let has_edge = |at, adjacent: Option<char>, is_word: fn(char) -> bool| {
                !adjacent.is_some_and(is_word) || self.format_edges.binary_search(&at).is_ok()
            };
            if word_char.is_none_or(|is_word| {
                has_edge(start, self.text[..start].chars().next_back(), is_word)
                    && has_edge(end, self.text[end..].chars().next(), is_word)
            }) {
                let span = self.source_spans.as_ref().map_or(start..end, |spans| {
                    spans[start].start..spans[end - 1].end
                });
                if visit(term, span) {
                    break;
                }
            }
        }
    }
}

fn next_unit(next_unit_id: &mut u32) -> u32 {
    let uid = *next_unit_id;
    *next_unit_id = next_unit_id.wrapping_add(1).max(1);
    uid
}

fn ascii_lower_skeleton() -> &'static Vec<String> {
    static TABLE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut buf = [0u8; 4];
        (0u8..128)
            .map(|b| {
                let l = (b as char).to_ascii_lowercase();
                let s = l.encode_utf8(&mut buf);
                unicode_security::skeleton(s).collect()
            })
            .collect()
    })
}

fn ascii_skeleton_lower() -> &'static Vec<String> {
    static TABLE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut buf = [0u8; 4];
        (0u8..128)
            .map(|b| {
                let c = b as char;
                let s = c.encode_utf8(&mut buf);
                unicode_security::skeleton(s).flat_map(char::to_lowercase).collect()
            })
            .collect()
    })
}

fn build_lower_match_text(text: &str, mode: Mode, track_spans: bool) -> (MatchText, bool) {
    let track_units = mode != Mode::Written;
    let mut lower = MatchText::new(text.len(), track_spans, track_units);
    let mut needs_upper_for_ai = false;
    let mut format_run = false;
    let mut next_unit_id: u32 = 1;
    let mut buf = [0u8; 4];
    let lower_skel_ascii = (mode == Mode::LowerSkeleton).then(ascii_lower_skeleton);
    let skel_lower_ascii = (mode == Mode::Skeleton).then(ascii_skeleton_lower);

    for (start, c) in text.char_indices() {
        let source = start..start + c.len_utf8();
        if is_invisible_format(c) {
            format_run = true;
            continue;
        }
        if std::mem::take(&mut format_run) {
            lower.format_edges.push(lower.text.len());
        }
        match mode {
            Mode::Written => {
                if c.is_ascii() {
                    lower.push(c.to_ascii_lowercase(), &source, 0);
                } else {
                    for l in c.to_lowercase() {
                        lower.push(l, &source, 0);
                    }
                }
            }
            Mode::Nfkc => {
                if c.is_ascii() {
                    let uid = next_unit(&mut next_unit_id);
                    lower.push(c.to_ascii_lowercase(), &source, uid);
                } else {
                    for nc in c.nfkc() {
                        let uid = next_unit(&mut next_unit_id);
                        if !nc.is_ascii()
                            && (nc.to_uppercase().any(|u| u.is_ascii_alphabetic())
                                || nc.to_lowercase().any(|l| l.is_ascii_alphabetic()))
                        {
                            needs_upper_for_ai = true;
                        }
                        for l in nc.to_lowercase() {
                            lower.push(l, &source, uid);
                        }
                    }
                }
            }
            Mode::LowerSkeleton => {
                if let (true, Some(table)) = (c.is_ascii(), lower_skel_ascii) {
                    let uid = next_unit(&mut next_unit_id);
                    for sc in table[c as usize].chars() {
                        lower.push(sc, &source, uid);
                    }
                } else {
                    for nc in c.nfkc() {
                        for l in nc.to_lowercase() {
                            let uid = next_unit(&mut next_unit_id);
                            let s = l.encode_utf8(&mut buf);
                            for sc in unicode_security::skeleton(s) {
                                lower.push(sc, &source, uid);
                            }
                        }
                    }
                }
            }
            Mode::Skeleton => {
                if let (true, Some(table)) = (c.is_ascii(), skel_lower_ascii) {
                    let uid = next_unit(&mut next_unit_id);
                    for sc in table[c as usize].chars() {
                        lower.push(sc, &source, uid);
                    }
                } else {
                    for nc in c.nfkc() {
                        let uid = next_unit(&mut next_unit_id);
                        let s = nc.encode_utf8(&mut buf);
                        for sc in unicode_security::skeleton(s) {
                            for l in sc.to_lowercase() {
                                lower.push(l, &source, uid);
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(test)]
    lower.sync_meter();
    (lower, needs_upper_for_ai)
}

fn build_nfkc_upper_match_text(text: &str, track_spans: bool) -> MatchText {
    let mut upper = MatchText::new(text.len(), track_spans, true);
    let mut format_run = false;
    let mut next_unit_id: u32 = 1;

    for (start, c) in text.char_indices() {
        let source = start..start + c.len_utf8();
        if is_invisible_format(c) {
            format_run = true;
            continue;
        }
        if std::mem::take(&mut format_run) {
            upper.format_edges.push(upper.text.len());
        }
        if c.is_ascii() {
            let uid = next_unit(&mut next_unit_id);
            upper.push(c.to_ascii_uppercase(), &source, uid);
        } else {
            for nc in c.nfkc() {
                let uid = next_unit(&mut next_unit_id);
                for u in nc.to_uppercase() {
                    upper.push(u, &source, uid);
                }
            }
        }
    }
    #[cfg(test)]
    upper.sync_meter();
    upper
}

/// Scan `text` as written (ignoring invisible format characters while treating format runs as word-boundary edges)
/// for literal `"AI"` without allocating a copy of the whole input.
fn visit_written_ai(text: &str, visit: &mut impl FnMut(&'static str, Range<usize>) -> bool) {
    if !text.contains('A') || !text.contains('I') {
        return;
    }
    for (a_start, _) in text.match_indices('A') {
        let mut left_edge = false;
        let mut left_char = None;
        for c in text[..a_start].chars().rev() {
            if is_invisible_format(c) {
                left_edge = true;
            } else {
                left_char = Some(c);
                break;
            }
        }
        if left_char.is_some_and(|c| c.is_ascii_alphabetic()) && !left_edge {
            continue;
        }
        let mut after = text[a_start + 1..].char_indices();
        let i_end = loop {
            match after.next() {
                Some((rel, 'I')) => break Some(a_start + 1 + rel + 1),
                Some((_, c)) if is_invisible_format(c) => continue,
                _ => break None,
            }
        };
        let Some(i_end) = i_end else {
            continue;
        };
        let mut right_edge = false;
        let mut right_char = None;
        for c in text[i_end..].chars() {
            if is_invisible_format(c) {
                right_edge = true;
            } else {
                right_char = Some(c);
                break;
            }
        }
        if right_char.is_some_and(|c| c.is_ascii_alphabetic()) && !right_edge {
            continue;
        }
        if visit("AI", a_start..i_end) {
            break;
        }
    }
}

fn visit_denied_terms(
    text: &str,
    _track_spans: bool,
    include_ai_phrases: bool,
    mut visit: impl FnMut(&'static str, Range<usize>) -> bool,
) {
    let track_spans = _track_spans;
    let phrases: &[&str] = if include_ai_phrases {
        &DENIED_PHRASES
    } else {
        &DENIED_PROVIDER_PHRASES
    };
    for mode in [Mode::Nfkc, Mode::LowerSkeleton, Mode::Skeleton, Mode::Written] {
        let (lower, needs_upper_for_ai) = build_lower_match_text(text, mode, track_spans);
        let upper = (mode == Mode::Nfkc && include_ai_phrases && needs_upper_for_ai)
            .then(|| build_nfkc_upper_match_text(text, track_spans));

        let check_pass = |upper: Option<&MatchText>, lower: Option<&MatchText>, visit: &mut _| {
            if let Some(lower) = lower {
                for word in DENIED_WORDS {
                    lower.matches(word, word, Some(|c| c.is_ascii_alphanumeric()), visit);
                }
            }
            if include_ai_phrases {
                match mode {
                    Mode::Nfkc => {
                        if let Some(upper) = upper {
                            upper.matches("AI", "AI", Some(|c| c.is_ascii_alphabetic()), visit);
                        } else if !needs_upper_for_ai {
                            if let Some(lower) = lower {
                                lower.matches("ai", "AI", Some(|c| c.is_ascii_alphabetic()), visit);
                            }
                        }
                    }
                    Mode::Written => visit_written_ai(text, visit),
                    Mode::LowerSkeleton => {
                        if let Some(lower) = lower {
                            lower.matches("ai", "AI", Some(|c| c.is_ascii_alphabetic()), visit);
                        }
                    }
                    Mode::Skeleton => {}
                }
            }
            if let Some(lower) = lower {
                for phrase in phrases {
                    lower.matches(phrase, phrase, None, visit);
                }
            }
        };

        check_pass(upper.as_ref(), Some(&lower), &mut visit);
        if mode != Mode::Written {
            let collapsed_upper = upper.as_ref().and_then(MatchText::collapse_splits);
            drop(upper);
            let collapsed_lower = lower.collapse_splits();
            drop(lower);
            if collapsed_upper.is_some() || collapsed_lower.is_some() {
                check_pass(collapsed_upper.as_ref(), collapsed_lower.as_ref(), &mut visit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::denied_terms;

    #[test]
    fn denied_term_policy_finds_whole_words_and_ai_in_any_case() {
        assert_eq!(denied_terms("【反AI味】"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("AI 已暂停"), vec!["AI".to_string()]);
        assert_eq!(
            denied_terms("@deepseek-ai/dsh-mcp-client"),
            vec!["deepseek".to_string(), "dsh".to_string(), "AI".to_string()],
            "a lower-case ai is AI too"
        );
        assert_eq!(denied_terms("我是ai"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("C:/runtime/user/dsh/.agent-presets"), vec!["dsh".to_string()]);
        assert_eq!(denied_terms("DeepSeek娘.png"), vec!["deepseek".to_string()]);
        assert_eq!(denied_terms("harness tool authority changed"), vec!["harness".to_string()]);
        assert_eq!(denied_terms("Claude-Haiku"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("@机器人"), vec!["机器人".to_string()]);
        assert_eq!(denied_terms("返回给视觉模型"), vec!["模型".to_string()]);
        assert_eq!(denied_terms("ＤＳＨ 和 ａｉ"), vec!["dsh".to_string(), "AI".to_string()], "full-width");
        assert_eq!(denied_terms("D\u{200b}SH 和 A\u{200b}I"), vec!["dsh".to_string(), "AI".to_string()], "zero-width split");
        assert_eq!(denied_terms("x\u{200b}D\u{200b}SH"), vec!["dsh".to_string()], "a zero-width boundary and joiner at once");
        for clean in [
            "lastAiReplyAt",
            "API 令牌",
            "EMAIL",
            "dshReady",
            "qq_send_message",
            "mcp__web-search-safe__web_search",
            "snowluma_status",
            "end this turn now: produce your final answer and make no further tool calls",
            "XDSHX",
            "x\u{200b}DSHy",
        ] {
            assert!(denied_terms(clean).is_empty(), "{clean:?}: {:?}", denied_terms(clean));
        }
    }

    #[test]
    fn denied_term_policy_also_reads_the_text_as_written() {
        // Folding makes `xdsh` and `FFAI` of these, one word; as written, the term stands beside a non-ASCII character.
        assert_eq!(denied_terms("ｘdsh"), vec!["dsh".to_string()], "as written: a full-width letter beside a term");
        assert_eq!(denied_terms("ﬀAI"), vec!["AI".to_string()], "as written: a ligature beside AI");
        assert_eq!(denied_terms("ＤＳＨ ｘdsh"), vec!["dsh".to_string()], "each term once");
    }

    #[test]
    fn denied_term_policy_catches_homoglyphs_nfkc_zero_width_and_split_letters() {
        // Cyrillic homoglyphs
        assert_eq!(denied_terms("сlaude"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("Сlаudе"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("dееpsееk"), vec!["deepseek".to_string()]);
        assert_eq!(denied_terms("ореnаi"), vec!["openai".to_string()]);
        assert_eq!(denied_terms("DЅН"), vec!["dsh".to_string()]);

        // Greek homoglyphs
        assert_eq!(denied_terms("ΑΙ"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("οpenai"), vec!["openai".to_string()]);
        assert_eq!(denied_terms("Αnthropic"), vec!["anthropic".to_string()]);

        // NFKC compatibility / math / ligature / full-width forms
        assert_eq!(denied_terms("𝐜𝐥𝐚𝐮𝐝𝐞"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("ﬀAI"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("dsh²"), vec!["dsh".to_string()]);
        assert_eq!(denied_terms("AI²"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("ＡＩ"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("ｄｅｅｐｓｅｅｋ"), vec!["deepseek".to_string()]);

        // Zero-width / invisible format splits
        assert_eq!(denied_terms("d\u{200B}e\u{200C}e\u{200D}p\u{FEFF}seek"), vec!["deepseek".to_string()]);
        assert_eq!(denied_terms("人\u{200B}工\u{200B}智\u{200B}能"), vec!["人工智能".to_string()]);

        // Space / separator splits
        assert_eq!(denied_terms("d e e p s e e k"), vec!["deepseek".to_string()]);
        assert_eq!(denied_terms("c.l.a.u.d.e"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("g-p-t"), vec!["gpt".to_string()]);
        assert_eq!(denied_terms("c_l_a_u_d_e"), vec!["claude".to_string()]);
        assert_eq!(denied_terms("A I"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("人 工 智 能"), vec!["人工智能".to_string()]);
        assert_eq!(denied_terms("大·模·型"), vec!["大模型".to_string(), "模型".to_string()]);
        assert_eq!(denied_terms("我 是 A I 助 手"), vec!["AI".to_string(), "助手".to_string()]);

        // Non-regression and false-positive guards
        for clean in [
            "²",
            "API",
            "EMAIL",
            "lastAiReplyAt",
            "dshReady",
            "qq_send_message",
            "a idea",
            "extra info",
            "A I M",
            "a.i.m",
            "x.A.I",
            "et al.",
            "Al",
            "A1",
            "D\n\nSH",
            "end of line A\nI am here",
            "| 智能 | 体验 |",
        ] {
            assert!(denied_terms(clean).is_empty(), "{clean:?}: {:?}", denied_terms(clean));
        }
    }

    #[test]
    fn replacement_adds_denied_term_keeps_context_across_split_separators() {
        assert!(super::replacement_adds_denied_term(
            "x",
            "1",
            "【已隐藏】",
            "a.n.t.i.g.r.a.v.i.t.y"
        ));
        assert!(super::replacement_adds_denied_term(
            "x",
            " ",
            "【已隐藏】",
            "c.l.a.u.d.e"
        ));
        assert!(!super::replacement_adds_denied_term(
            "x",
            "鲸",
            "【已隐藏】",
            "d.e.e.p.s.e.e.k"
        ));
    }

    #[test]
    fn t260_denied_term_policy_catches_zero_width_splits_next_to_compatibility_folded_chars() {
        assert_eq!(denied_terms("ｘD\u{200b}SH"), vec!["dsh".to_string()]);
        assert_eq!(denied_terms("ｘd\u{200b}sh"), vec!["dsh".to_string()]);
        assert_eq!(denied_terms("D\u{200b}SHｘ"), vec!["dsh".to_string()]);
        assert_eq!(denied_terms("ﬀA\u{200b}I"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("A\u{200b}Iﬀ"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("ｘA\u{200b}I"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("ß\u{200b}AI"), vec!["AI".to_string()]);
        assert_eq!(denied_terms("ßA\u{200b}I"), vec!["AI".to_string()]);
        assert_eq!(super::denied_provider_terms("ｘD\u{200b}SH"), vec!["dsh".to_string()]);
        assert!(super::replacement_adds_denied_term("ｘ", "1", "【已隐藏】", "D\u{200b}SH"));
        for clean in ["ｘD\u{200b}SHy", "ﬀA\u{200b}Iy", "x\u{200b}DSHy", "ßA\u{200b}Iy"] {
            assert!(denied_terms(clean).is_empty(), "{clean:?}: {:?}", denied_terms(clean));
        }
    }

    #[test]
    fn t260_denied_term_policy_16_mib_boundary_bounds_peak_allocation() {
        const SIXTEEN_MIB: usize = 16 * 1024 * 1024;
        for (label, unit) in [("lower-split", "a "), ("mixed-split", "A b ")] {
            let mut clean = unit.repeat(SIXTEEN_MIB / unit.len());
            assert_eq!(clean.len(), SIXTEEN_MIB);

            let (clean_terms, clean_peak) = super::peak_meter::measure(|| denied_terms(&clean));
            assert!(clean_terms.is_empty(), "clean 16 MiB ({label}) must stay clean: {clean_terms:?}");
            assert!(
                clean_peak <= SIXTEEN_MIB * 3,
                "peak MatchText buffer allocation on 16 MiB ({label}) was {clean_peak} bytes (limit {} bytes)",
                SIXTEEN_MIB * 3
            );

            let tail = " d\u{200b}sh";
            clean.truncate(SIXTEEN_MIB - tail.len());
            clean.push_str(tail);
            assert_eq!(clean.len(), SIXTEEN_MIB);
            let (dirty_terms, dirty_peak) = super::peak_meter::measure(|| denied_terms(&clean));
            assert_eq!(dirty_terms, vec!["dsh".to_string()], "{label}");
            assert!(
                dirty_peak <= SIXTEEN_MIB * 3,
                "peak MatchText buffer allocation on 16 MiB dirty ({label}) was {dirty_peak} bytes (limit {} bytes)",
                SIXTEEN_MIB * 3
            );
        }
    }
}
