//! Find / replace bar state for one buffer.

use std::borrow::Cow;
use std::ops::Range;

use regex::Regex;
use ropey::Rope;

use super::selection::{Selection, is_word_at, word_at};
use crate::ui::widgets::text_input::TextInput;

/// Live search keeps at most this many matches.
const MAX_MATCHES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Query,
    Replace,
}

#[derive(Debug)]
pub struct SearchState {
    pub query: TextInput,
    pub replace: TextInput,
    pub show_replace: bool,
    pub field: Field,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Replacements take the case pattern of their match (see `preserve_case`).
    pub preserve_case: bool,
    pub matches: Vec<Range<usize>>,
    /// More than `MAX_MATCHES` matches exist; only the first are kept.
    pub capped: bool,
    pub current: Option<usize>,
    pub error: Option<String>,
    /// The bar has keyboard focus (as opposed to the text).
    pub focused: bool,
    /// Caret position when the bar opened; live search starts here.
    pub origin: usize,
    computed_for: Option<(u64, String, bool, bool, bool)>,
    compiled: Option<Regex>,
    /// Files above this many bytes are not searched live.
    pub max_bytes: usize,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            query: TextInput::new(false),
            replace: TextInput::new(false),
            show_replace: false,
            field: Field::Query,
            regex: false,
            case_sensitive: false,
            whole_word: false,
            preserve_case: false,
            matches: Vec::new(),
            capped: false,
            current: None,
            error: None,
            focused: false,
            origin: 0,
            computed_for: None,
            compiled: None,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

/// The regex for a query typed in a find field: literal unless `regex`,
/// case-insensitive unless `case_sensitive`, `whole_word` adds word
/// boundaries. `^`/`$` match at line boundaries (`\n`, `\r\n`, lone `\r`).
/// Shared by the find bar and find in files.
pub fn build_pattern(query: &str, regex: bool, case_sensitive: bool, whole_word: bool) -> Result<Regex, String> {
    let mut pat = if regex { query.to_string() } else { regex::escape(query) };
    if whole_word {
        pat = format!(r"\b(?:{pat})\b");
    }
    let flags = if case_sensitive { "(?mR)" } else { "(?imR)" };
    Regex::new(&format!("{flags}{pat}")).map_err(|e| e.to_string())
}

/// `replacement` shaped like the case pattern of `matched`: all upper, all
/// lower, or a capital first letter; `-` and `_` separated parts are shaped
/// one by one when both strings have the same number of parts. A match with
/// no letters carries no pattern. Port of VS Code's
/// `buildReplaceStringWithCasePreserved`.
pub fn preserve_case(matched: &str, replacement: &str) -> String {
    if matched.is_empty() || replacement.is_empty() {
        return replacement.to_string();
    }
    if !matched.chars().any(|c| c.is_uppercase() || c.is_lowercase()) {
        return replacement.to_string();
    }
    let parts_match =
        |sep: char| matched.contains(sep) && replacement.contains(sep) && matched.split(sep).count() == replacement.split(sep).count();
    let (dash, under) = (parts_match('-'), parts_match('_'));
    if dash != under {
        let sep = if dash { '-' } else { '_' };
        return matched.split(sep).zip(replacement.split(sep)).map(|(m, r)| preserve_case(m, r)).collect::<Vec<_>>().join(&sep.to_string());
    }
    if matched == matched.to_uppercase() {
        return replacement.to_uppercase();
    }
    if matched == matched.to_lowercase() {
        return replacement.to_lowercase();
    }
    let mut rep = replacement.chars();
    let (Some(m0), Some(r0)) = (matched.chars().next(), rep.next()) else { return replacement.to_string() };
    if m0.is_uppercase() {
        r0.to_uppercase().chain(rep).collect()
    } else if m0.is_lowercase() {
        r0.to_lowercase().chain(rep).collect()
    } else {
        replacement.to_string()
    }
}

/// `replacement` holds a `regex` expansion reference: `$` followed by `{`, an
/// ASCII digit, an ASCII letter or `_`. `$$` is an escaped dollar.
pub fn has_capture_ref(replacement: &str) -> bool {
    let mut it = replacement.chars().peekable();
    while let Some(c) = it.next() {
        if c != '$' {
            continue;
        }
        match it.peek() {
            Some('$') => {
                it.next();
            }
            Some(&n) if n == '{' || n == '_' || n.is_ascii_alphanumeric() => return true,
            _ => {}
        }
    }
    false
}

/// Whether the preserve-case option shapes replacements: off in regex mode
/// when the replacement uses groups, since the groups already decide the text.
pub fn preserve_case_applies(preserve: bool, regex: bool, with: &str) -> bool {
    preserve && !(regex && has_capture_ref(with))
}

impl SearchState {
    pub fn preserve_applies(&self) -> bool {
        preserve_case_applies(self.preserve_case, self.regex, &self.replace.text)
    }

    pub fn new(initial: &str, show_replace: bool) -> Self {
        let mut s = Self { show_replace, ..Default::default() };
        s.query.set_text(initial);
        s
    }

    /// Some(true) when inside the current match, Some(false) in another match.
    pub fn match_at(&self, char_idx: usize) -> Option<bool> {
        let i = self.matches.partition_point(|r| r.end <= char_idx);
        let r = self.matches.get(i)?;
        if r.contains(&char_idx) { Some(self.current == Some(i)) } else { None }
    }

    pub fn pattern(&self) -> Result<Regex, String> {
        build_pattern(&self.query.text, self.regex, self.case_sensitive, self.whole_word)
    }

    /// Recompute matches when the query, options or buffer changed.
    /// Returns true when the match list was rebuilt.
    pub fn update(&mut self, rope: &Rope, version: u64) -> bool {
        let key = (version, self.query.text.clone(), self.regex, self.case_sensitive, self.whole_word);
        if self.computed_for.as_ref() == Some(&key) {
            return false;
        }
        self.computed_for = Some(key);
        self.matches.clear();
        self.capped = false;
        self.error = None;
        self.compiled = None;
        if self.query.text.is_empty() {
            self.current = None;
            return true;
        }
        if rope.len_bytes() > self.max_bytes {
            self.error = Some("file too large for live search".into());
            return true;
        }
        let re = match self.pattern() {
            Ok(r) => r,
            Err(e) => {
                self.error = Some(e);
                self.current = None;
                return true;
            }
        };
        let text = rope.to_string();
        // Byte offsets to char offsets incrementally: one linear pass over
        // the text instead of a rope lookup per match.
        let (mut byte, mut ch) = (0usize, 0usize);
        for m in re.find_iter(&text) {
            if m.start() == m.end() {
                continue;
            }
            if self.matches.len() >= MAX_MATCHES {
                self.capped = true;
                break;
            }
            ch += text[byte..m.start()].chars().count();
            let len = m.as_str().chars().count();
            self.matches.push(ch..ch + len);
            byte = m.end();
            ch += len;
        }
        self.compiled = Some(re);
        if let Some(c) = self.current
            && c >= self.matches.len()
        {
            self.current = None;
        }
        true
    }

    /// Index of the first match starting at or after `pos` (wrapping).
    pub fn first_from(&self, pos: usize) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        let i = self.matches.partition_point(|r| r.start < pos);
        Some(if i < self.matches.len() { i } else { 0 })
    }

    /// Index of the last match starting before `pos` (wrapping).
    pub fn last_before(&self, pos: usize) -> Option<usize> {
        if self.matches.is_empty() {
            return None;
        }
        let i = self.matches.partition_point(|r| r.start < pos);
        Some(if i == 0 { self.matches.len() - 1 } else { i - 1 })
    }

    /// Make match `idx` current and return its char range.
    pub fn select(&mut self, idx: usize) -> Range<usize> {
        self.current = Some(idx);
        self.matches[idx].clone()
    }

    /// Replacement for the match at `bytes` in `text` (the whole buffer).
    /// In regex mode `$1` groups are expanded; the regex runs on the full
    /// text so anchors and `\b` see the real context.
    pub fn replacement_at(&self, text: &str, bytes: Range<usize>) -> String {
        let (Some(re), true) = (&self.compiled, self.regex) else { return self.replace.text.clone() };
        match re.captures_at(text, bytes.start) {
            Some(caps) if caps.get(0).map(|m| m.range()) == Some(bytes) => {
                let mut out = String::new();
                caps.expand(&self.replace.text, &mut out);
                out
            }
            _ => self.replace.text.clone(),
        }
    }

    pub fn active_input(&mut self) -> &mut TextInput {
        match self.field {
            Field::Query => &mut self.query,
            Field::Replace => &mut self.replace,
        }
    }

    pub fn status(&self) -> String {
        if let Some(e) = &self.error {
            return e.clone();
        }
        if self.query.text.is_empty() {
            return String::new();
        }
        let more = if self.capped { "+" } else { "" };
        match (self.current, self.matches.len()) {
            (_, 0) => "No matches".into(),
            (Some(c), n) => format!("{}/{n}{more}", c + 1),
            (None, n) => format!("{n}{more} matches"),
        }
    }

    pub fn invalidate(&mut self) {
        self.computed_for = None;
    }
}

/// What the editor highlights occurrences of: the selected text when the
/// selection is on one line and not just whitespace, otherwise the word at
/// the caret (or the one ending at it). The bool is the whole-word rule:
/// words match only as whole words, selected text as plain substrings.
pub fn occurrence_target(rope: &Rope, sel: &Selection) -> Option<(String, bool)> {
    if !sel.is_empty() {
        let text = rope.slice(sel.range()).to_string();
        let skip = text.contains(['\n', '\r']) || text.trim().is_empty();
        return (!skip).then_some((text, false));
    }
    caret_word(rope, sel).map(|w| (rope.slice(w).to_string(), true))
}

/// The word at an empty selection's caret, or the one ending at it, as a
/// char range. `None` for a non-empty selection or when no word touches the
/// caret.
pub fn caret_word(rope: &Rope, sel: &Selection) -> Option<Range<usize>> {
    if !sel.is_empty() {
        return None;
    }
    let is_word = |p: usize| is_word_at(rope, p);
    let at = if is_word(sel.head) {
        sel.head
    } else if sel.head > 0 && is_word(sel.head - 1) {
        sel.head - 1
    } else {
        return None;
    };
    Some(word_at(rope, at))
}

/// How a language server's document highlight accesses a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightKind {
    Text,
    Read,
    Write,
}

/// The language server's highlights of the symbol at the caret: the spans
/// with their kinds, sorted and disjoint, and what they answer (the buffer
/// version and the caret word).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocHighlights {
    pub version: u64,
    pub word: Range<usize>,
    spans: Vec<(Range<usize>, HighlightKind)>,
}

impl DocHighlights {
    /// Servers answer in no particular order: sort by start, drop empty
    /// spans and any span that overlaps the previous kept one.
    pub fn new(version: u64, word: Range<usize>, mut spans: Vec<(Range<usize>, HighlightKind)>) -> Self {
        spans.sort_by_key(|(r, _)| (r.start, r.end));
        let mut kept: Vec<(Range<usize>, HighlightKind)> = Vec::with_capacity(spans.len());
        for (r, k) in spans {
            if r.start < r.end && kept.last().is_none_or(|(p, _)| p.end <= r.start) {
                kept.push((r, k));
            }
        }
        Self { version, word, spans: kept }
    }

    /// Whether these answer the buffer as it is: same version, caret on the
    /// same word, no selection.
    pub fn holds(&self, rope: &Rope, version: u64, sel: &Selection) -> bool {
        self.version == version && caret_word(rope, sel) == Some(self.word.clone())
    }

    pub fn spans(&self) -> &[(Range<usize>, HighlightKind)] {
        &self.spans
    }
}

/// Case-sensitive, non-overlapping occurrences of `target` within `lines`
/// (line indices, end exclusive), as char ranges. With `whole_word` a match
/// must not touch a char of the word class on either side (a combining mark
/// counts as its letter's class).
pub fn occurrences(rope: &Rope, lines: Range<usize>, target: &str, whole_word: bool) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let end_line = lines.end.min(rope.len_lines());
    if target.is_empty() || lines.start >= end_line {
        return out;
    }
    let start = rope.line_to_char(lines.start);
    let end = if end_line < rope.len_lines() { rope.line_to_char(end_line) } else { rope.len_chars() };
    // The slice starts and ends at line boundaries, so its edges are word
    // boundaries too and the whole-word check needs no outside context.
    let text: Cow<str> = rope.slice(start..end).into();
    let (mut byte, mut ch) = (0usize, start);
    for (b, m) in text.match_indices(target) {
        ch += text[byte..b].chars().count();
        byte = b;
        let len = m.chars().count();
        if whole_word && ((ch > 0 && is_word_at(rope, ch - 1)) || is_word_at(rope, ch + len)) {
            continue;
        }
        out.push(ch..ch + len);
        byte = b + m.len();
        ch += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_case_rules() {
        let cases = [
            ("foo", "bar", "bar"),
            ("Foo", "bar", "Bar"),
            ("FOO", "bar", "BAR"),
            ("foo", "Bar", "bar"),
            ("FOO", "Bar", "BAR"),
            ("fooBar", "bazQux", "bazQux"),
            ("FooBar", "bazQux", "BazQux"),
            ("FOO_BAR", "baz_qux", "BAZ_QUX"),
            ("Foo_bar", "baz_qux", "Baz_qux"),
            ("foo-Bar", "baz-qux", "baz-Qux"),
            ("FOO_BAR", "bazQux", "BAZQUX"),
            ("foo_bar-x", "a_b-c", "a_b-c"),
            ("123", "abc", "abc"),
            ("", "x", "x"),
            ("Foo", "", ""),
            ("Ёлка", "ель", "Ель"),
            ("ÉCOLE", "école", "ÉCOLE"),
            ("Foo", "ßa", "SSa"),
        ];
        for (m, r, want) in cases {
            assert_eq!(preserve_case(m, r), want, "preserve_case({m:?}, {r:?})");
        }
    }

    #[test]
    fn capture_refs() {
        for s in ["$1", "${name}", "a$x", "$_", "$$$1"] {
            assert!(has_capture_ref(s), "{s:?}");
        }
        for s in ["plain", "$$1", "cost $", "$ 1", "$-"] {
            assert!(!has_capture_ref(s), "{s:?}");
        }
    }

    #[test]
    fn preserve_applies_only_without_groups() {
        assert!(preserve_case_applies(true, false, "$1"));
        assert!(!preserve_case_applies(true, true, "$1"));
        assert!(preserve_case_applies(true, true, "x$$"));
        assert!(!preserve_case_applies(false, false, "x"));
    }

    #[test]
    fn finds_and_navigates() {
        let rope = Rope::from_str("foo Foo foobar\nfoo");
        let mut s = SearchState::new("foo", false);
        assert!(s.update(&rope, 1));
        assert_eq!(s.matches.len(), 4);
        s.whole_word = true;
        s.update(&rope, 1);
        assert_eq!(s.matches.len(), 3);
        s.case_sensitive = true;
        s.update(&rope, 1);
        assert_eq!(s.matches.len(), 2);
        assert_eq!(s.first_from(1), Some(1));
        assert_eq!(s.first_from(16), Some(0));
        assert_eq!(s.last_before(0), Some(1));
    }

    #[test]
    fn match_offsets_are_chars_with_multibyte_text() {
        let rope = Rope::from_str("日本 foo é foo");
        let mut s = SearchState::new("foo", false);
        s.update(&rope, 1);
        assert_eq!(s.matches, vec![3..6, 9..12]);
    }

    #[test]
    fn regex_groups_in_replacement() {
        let text = "a1 b2";
        let mut s = SearchState::new(r"([a-z])(\d)", false);
        s.regex = true;
        s.replace.set_text("$2$1");
        s.update(&Rope::from_str(text), 1);
        assert_eq!(s.replacement_at(text, 0..2), "1a");
        assert_eq!(s.replacement_at(text, 3..5), "2b");
    }

    #[test]
    fn anchored_regex_replacement_uses_full_text() {
        let text = "a1 a2";
        let mut s = SearchState::new(r"^a(\d)", false);
        s.regex = true;
        s.replace.set_text("x$1");
        s.update(&Rope::from_str(text), 1);
        // Only the match at the start of the text exists.
        assert_eq!(s.matches, vec![0..2]);
        assert_eq!(s.replacement_at(text, 0..2), "x1");
        // Literal mode returns the replacement verbatim.
        s.regex = false;
        s.query.set_text("a1");
        s.update(&Rope::from_str(text), 1);
        assert_eq!(s.replacement_at(text, 0..2), "x$1");
    }

    #[test]
    fn regex_caret_anchors_a_line() {
        let mut s = SearchState::new("^b", false);
        s.regex = true;
        s.update(&Rope::from_str("a\nb\n"), 1);
        assert_eq!(s.matches, vec![2..3], "^ anchors each line, not the whole text");
        s.query.set_text("b$");
        s.update(&Rope::from_str("a\r\nb\r\n"), 2);
        assert_eq!(s.matches, vec![3..4], "$ anchors before \\r\\n");
    }

    #[test]
    fn occurrences_respect_word_boundaries() {
        let rope = Rope::from_str("foo foo_bar foo\nbarfoo (foo) foo2");
        assert_eq!(occurrences(&rope, 0..2, "foo", true), vec![0..3, 12..15, 24..27]);
        // Substring mode also finds the ones inside other words.
        assert_eq!(occurrences(&rope, 0..2, "foo", false), vec![0..3, 4..7, 12..15, 19..22, 24..27, 29..32]);
        // Only the requested lines are scanned.
        assert_eq!(occurrences(&rope, 1..9, "foo", true), vec![24..27]);
        assert!(occurrences(&rope, 0..1, "", false).is_empty());
    }

    #[test]
    fn occurrences_with_multibyte_text() {
        let rope = Rope::from_str("日本 é_x é x\nпривет мир привет");
        // `é_x` is one word, so the `é` inside it does not count.
        assert_eq!(occurrences(&rope, 0..2, "é", true), vec![7..8]);
        assert_eq!(occurrences(&rope, 0..2, "привет", true), vec![11..17, 22..28]);
        assert_eq!(occurrences(&rope, 0..2, "日本", false), vec![0..2]);
        // Cyrillic letters are word chars: no match inside `приветы`.
        let rope = Rope::from_str("приветы привет");
        assert_eq!(occurrences(&rope, 0..1, "привет", true), vec![8..14]);
    }

    #[test]
    fn occurrence_target_rules() {
        let rope = Rope::from_str("let foo = a.b;\n  x");
        assert_eq!(occurrence_target(&rope, &Selection::point(5)), Some(("foo".into(), true)));
        assert_eq!(occurrence_target(&rope, &Selection::point(7)), Some(("foo".into(), true)), "caret right after a word");
        assert_eq!(occurrence_target(&rope, &Selection::point(8)), None, "punctuation");
        assert_eq!(occurrence_target(&rope, &Selection::new(10, 13)), Some(("a.b".into(), false)));
        assert_eq!(occurrence_target(&rope, &Selection::new(14, 17)), None, "spans a line break");
        assert_eq!(occurrence_target(&rope, &Selection::new(15, 17)), None, "whitespace only");
    }

    #[test]
    fn caret_word_and_whole_words_take_combining_marks() {
        let rope = Rope::from_str("cafe\u{301} cafe");
        assert_eq!(caret_word(&rope, &Selection::point(5)), Some(0..5));
        assert_eq!(occurrences(&rope, 0..1, "cafe", true), vec![6..10]);
        let rope = Rope::from_str("e\u{301}x x");
        assert_eq!(occurrences(&rope, 0..1, "x", true), vec![4..5]);
        assert_eq!(occurrences(&rope, 0..1, "x", false), vec![2..3, 4..5]);
    }

    #[test]
    fn caret_word_rules() {
        let rope = Rope::from_str("let foo = a.b;\n  x");
        assert_eq!(caret_word(&rope, &Selection::point(5)), Some(4..7), "inside");
        assert_eq!(caret_word(&rope, &Selection::point(4)), Some(4..7), "at its start");
        assert_eq!(caret_word(&rope, &Selection::point(7)), Some(4..7), "right after its end");
        assert_eq!(caret_word(&rope, &Selection::point(8)), None, "between space and punctuation");
        assert_eq!(caret_word(&rope, &Selection::point(16)), None, "whitespace");
        assert_eq!(caret_word(&rope, &Selection::new(4, 7)), None, "a selection");
    }

    #[test]
    fn doc_highlights_are_sorted_disjoint_and_non_empty() {
        use HighlightKind::{Read, Text, Write};
        let h = DocHighlights::new(3, 0..1, vec![(8..9, Read), (2..3, Write), (5..5, Text), (2..4, Text), (6..7, Text), (8..10, Write)]);
        // Ties on start sort by end, so `2..3` comes before `2..4` and the
        // latter overlaps it; `8..9` comes before `8..10` for the same reason.
        assert_eq!(h.spans(), &[(2..3, Write), (6..7, Text), (8..9, Read)]);
    }

    #[test]
    fn doc_highlights_hold_for_their_version_word_and_no_selection() {
        let rope = Rope::from_str("foo bar foo");
        let h = DocHighlights::new(7, 0..3, vec![(0..3, HighlightKind::Write)]);
        assert!(h.holds(&rope, 7, &Selection::point(1)));
        assert!(h.holds(&rope, 7, &Selection::point(3)), "the caret may rest right after the word");
        assert!(!h.holds(&rope, 8, &Selection::point(1)), "another version");
        assert!(!h.holds(&rope, 7, &Selection::point(5)), "another word");
        assert!(!h.holds(&rope, 7, &Selection::new(0, 3)), "a selection");
    }
}
