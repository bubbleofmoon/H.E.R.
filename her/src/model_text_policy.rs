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
    unit_ids: Option<Vec<u32>>,
}

impl MatchText {
    fn new(capacity: usize, track_spans: bool, track_units: bool) -> Self {
        Self {
            text: String::with_capacity(capacity),
            source_spans: track_spans.then(|| Vec::with_capacity(capacity)),
            format_edges: Vec::new(),
            unit_ids: track_units.then(|| Vec::with_capacity(capacity)),
        }
    }

    fn push(&mut self, c: char, source: &Range<usize>, unit_id: u32) {
        let len = c.len_utf8();
        self.text.push(c);
        if let Some(spans) = &mut self.source_spans {
            spans.extend(std::iter::repeat_n(source.clone(), len));
        }
        if let Some(units) = &mut self.unit_ids {
            units.extend(std::iter::repeat_n(unit_id, len));
        }
    }

    fn push_slice_from(&mut self, src: &MatchText, start: usize, end: usize, extra_leading_edge: bool) {
        let dst_start = self.text.len();
        self.text.push_str(&src.text[start..end]);
        if let (Some(dst_spans), Some(src_spans)) = (&mut self.source_spans, &src.source_spans) {
            dst_spans.extend_from_slice(&src_spans[start..end]);
        }
        if let (Some(dst_units), Some(src_units)) = (&mut self.unit_ids, &src.unit_ids) {
            dst_units.extend_from_slice(&src_units[start..end]);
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

    fn split_pieces(&self) -> Vec<SplitPiece> {
        let mut pieces = Vec::new();
        let mut pos = 0;
        while let Some(ch) = self.text[pos..].chars().next() {
            if ch.is_ascii_alphanumeric() {
                let mut end = pos + ch.len_utf8();
                while let Some(next) = self.text[end..].chars().next() {
                    if !next.is_ascii_alphanumeric() || self.format_edges.binary_search(&end).is_ok() {
                        break;
                    }
                    end += next.len_utf8();
                }
                let all_alpha = self.text[pos..end].chars().all(|c| c.is_ascii_alphabetic());
                let single_unit = self.unit_ids.as_ref().map_or(end - pos == 1, |units| {
                    units[pos..end].iter().all(|&id| id == units[pos])
                });
                pieces.push(SplitPiece::Latin {
                    start: pos,
                    end,
                    single_letter: all_alpha && single_unit,
                });
                pos = end;
            } else if is_han(ch) {
                let end = pos + ch.len_utf8();
                pieces.push(SplitPiece::Han { start: pos, end });
                pos = end;
            } else if is_latin_split_separator(ch) {
                let mut end = pos + ch.len_utf8();
                let mut han_ok = is_han_split_separator(ch);
                while let Some(next) = self.text[end..].chars().next() {
                    if !is_latin_split_separator(next) {
                        break;
                    }
                    han_ok &= is_han_split_separator(next);
                    end += next.len_utf8();
                }
                pieces.push(SplitPiece::Sep { start: pos, end, han_ok });
                pos = end;
            } else {
                let end = pos + ch.len_utf8();
                pieces.push(SplitPiece::Other { start: pos, end });
                pos = end;
            }
        }
        pieces
    }

    fn collapse_run(
        &self,
        pieces: &[SplitPiece],
        index: &mut usize,
        kind: SplitRunKind,
        out: &mut MatchText,
    ) -> bool {
        let Some((first_s, first_e)) = pieces[*index].token_bounds(kind) else {
            return false;
        };
        if *index + 2 >= pieces.len()
            || pieces[*index + 1].sep_bounds(kind).is_none()
            || pieces[*index + 2].token_bounds(kind).is_none()
        {
            return false;
        }
        out.push_slice_from(self, first_s, first_e, false);
        while *index + 2 < pieces.len() {
            let (Some((sep_s, sep_e)), Some((next_s, next_e))) = (
                pieces[*index + 1].sep_bounds(kind),
                pieces[*index + 2].token_bounds(kind),
            ) else {
                break;
            };
            let sep_edge = self.has_format_edge_in(sep_s, sep_e);
            out.push_slice_from(self, next_s, next_e, sep_edge);
            *index += 2;
        }
        *index += 1;
        true
    }

    /// Collapse runs of >= 2 standalone single-letter Latin tokens separated by `is_latin_split_separator`,
    /// and `is_han_split_separator` runs between Han characters, preserving `source_spans` and `format_edges`.
    fn collapse_splits(&self) -> Option<Self> {
        let pieces = self.split_pieces();
        let mut out = MatchText::new(self.text.len(), self.source_spans.is_some(), false);
        let mut changed = false;
        let mut i = 0;
        while i < pieces.len() {
            if self.collapse_run(&pieces, &mut i, SplitRunKind::Latin, &mut out)
                || self.collapse_run(&pieces, &mut i, SplitRunKind::Han, &mut out)
            {
                changed = true;
            } else {
                let (start, end) = pieces[i].bounds();
                out.push_slice_from(self, start, end, false);
                i += 1;
            }
        }
        changed.then_some(out)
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

fn build_match_texts(text: &str, mode: Mode, track_spans: bool) -> (Option<MatchText>, MatchText) {
    let track_units = mode != Mode::Written;
    let mut upper = matches!(mode, Mode::Nfkc | Mode::Written)
        .then(|| MatchText::new(text.len(), track_spans, track_units));
    let mut lower = MatchText::new(text.len(), track_spans, track_units);
    let mut format_run = false;
    let mut next_unit_id: u32 = 1;
    let mut buf = [0u8; 4];

    for (start, c) in text.char_indices() {
        let source = start..start + c.len_utf8();
        if mode == Mode::Written {
            if let Some(upper) = &mut upper {
                upper.push(c, &source, 0);
            }
            for l in c.to_lowercase() {
                lower.push(l, &source, 0);
            }
            continue;
        }
        if is_invisible_format(c) {
            format_run = true;
            continue;
        }
        if std::mem::take(&mut format_run) {
            if let Some(upper) = &mut upper {
                upper.format_edges.push(upper.text.len());
            }
            lower.format_edges.push(lower.text.len());
        }
        match mode {
            Mode::Nfkc => {
                for nc in c.nfkc() {
                    let uid = next_unit_id;
                    next_unit_id = next_unit_id.wrapping_add(1);
                    if let Some(upper) = &mut upper {
                        for u in nc.to_uppercase() {
                            upper.push(u, &source, uid);
                        }
                    }
                    for l in nc.to_lowercase() {
                        lower.push(l, &source, uid);
                    }
                }
            }
            Mode::LowerSkeleton => {
                for nc in c.nfkc() {
                    for l in nc.to_lowercase() {
                        let uid = next_unit_id;
                        next_unit_id = next_unit_id.wrapping_add(1);
                        let s = l.encode_utf8(&mut buf);
                        for sc in unicode_security::skeleton(s) {
                            lower.push(sc, &source, uid);
                        }
                    }
                }
            }
            Mode::Skeleton => {
                for nc in c.nfkc() {
                    let uid = next_unit_id;
                    next_unit_id = next_unit_id.wrapping_add(1);
                    let s = nc.encode_utf8(&mut buf);
                    for sc in unicode_security::skeleton(s) {
                        for l in sc.to_lowercase() {
                            lower.push(l, &source, uid);
                        }
                    }
                }
            }
            Mode::Written => unreachable!(),
        }
    }
    (upper, lower)
}

fn visit_denied_terms(
    text: &str,
    track_spans: bool,
    include_ai_phrases: bool,
    mut visit: impl FnMut(&'static str, Range<usize>) -> bool,
) {
    let phrases: &[&str] = if include_ai_phrases {
        &DENIED_PHRASES
    } else {
        &DENIED_PROVIDER_PHRASES
    };
    for mode in [Mode::Nfkc, Mode::LowerSkeleton, Mode::Skeleton, Mode::Written] {
        let (upper, lower) = build_match_texts(text, mode, track_spans);
        let check = |upper: Option<&MatchText>, lower: &MatchText, visit: &mut _| {
            for word in DENIED_WORDS {
                lower.matches(word, word, Some(|c| c.is_ascii_alphanumeric()), visit);
            }
            if include_ai_phrases {
                match mode {
                    Mode::Nfkc | Mode::Written => {
                        if let Some(upper) = upper {
                            upper.matches("AI", "AI", Some(|c| c.is_ascii_alphabetic()), visit);
                        }
                    }
                    Mode::LowerSkeleton => {
                        lower.matches("ai", "AI", Some(|c| c.is_ascii_alphabetic()), visit);
                    }
                    Mode::Skeleton => {}
                }
            }
            for phrase in phrases {
                lower.matches(phrase, phrase, None, visit);
            }
        };
        check(upper.as_ref(), &lower, &mut visit);
        if mode != Mode::Written {
            let collapsed_upper = upper.as_ref().and_then(MatchText::collapse_splits);
            let collapsed_lower = lower.collapse_splits();
            if collapsed_upper.is_some() || collapsed_lower.is_some() {
                check(
                    collapsed_upper.as_ref().or(upper.as_ref()),
                    collapsed_lower.as_ref().unwrap_or(&lower),
                    &mut visit,
                );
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
}
