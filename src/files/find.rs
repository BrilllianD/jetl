//! Find in files: the search that walks the project off the main thread and
//! streams hits back in batches, and the text replacement used by Replace
//! in files. A search is a `Query`: a regex, or an ast-grep code pattern
//! (structural search, feature `structural`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::editor::search::{build_pattern, preserve_case};

/// A search stops after this many hits.
pub const MAX_HITS: usize = 10_000;
/// Files larger than this are skipped.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// A batch goes out at this many hits or after this long, whichever first.
const BATCH_HITS: usize = 200;
const BATCH_EVERY: Duration = Duration::from_millis(100);
/// Preview of a long line: this many chars, starting a little before the
/// match.
const PREVIEW_CHARS: usize = 300;
const PREVIEW_LEAD: usize = 40;

/// One match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: PathBuf,
    /// 0-based line and char column of the match start.
    pub line: usize,
    pub col: usize,
    /// Match length in chars, cut at the end of the line.
    pub len: usize,
    /// The line (or a window of a long line) and the match's char column
    /// in it.
    pub preview: String,
    pub preview_col: usize,
    /// The whole match, not cut at the line end.
    pub matched: String,
    /// Left out of Replace All (Find window, Alt+Delete).
    pub excluded: bool,
    /// A rename preview row's edit (`rename_preview`); `None` on every ordinary search hit.
    pub rename: Option<Box<crate::files::rename_preview::RenameEdit>>,
}

/// Hits found since the previous batch.
#[derive(Debug)]
pub struct Batch {
    pub seq: u64,
    pub hits: Vec<Hit>,
    pub files_searched: usize,
    /// The last batch of this search.
    pub done: bool,
    /// Stopped at `MAX_HITS`.
    pub capped: bool,
    /// Set on the final batch of a structural search when the pattern did not build
    /// for some file's language: why, for the status line.
    pub pattern_error: Option<String>,
}

/// What a search looks for. `Structural` holds an ast-grep pattern source and
/// only finds anything with the `structural` feature.
#[derive(Debug, Clone)]
pub enum Query {
    Regex(Regex),
    Structural(String),
}

/// What a search looks for, as the Find window holds it: the text and the
/// four match flags. Two equal specs are the same search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchSpec {
    pub text: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub structural: bool,
}

impl SearchSpec {
    /// The query to run: the pattern source in structural mode, else the
    /// regex built from the text and flags.
    pub fn query(&self) -> Result<Query, String> {
        if self.structural {
            Ok(Query::Structural(self.text.clone()))
        } else {
            build_pattern(&self.text, self.regex, self.case_sensitive, self.whole_word).map(Query::Regex)
        }
    }

    /// The set options in words, for a results header: `""` when none.
    pub fn options(&self) -> String {
        if self.structural {
            return "structural".to_string();
        }
        let on = [(self.case_sensitive, "match case"), (self.whole_word, "whole words"), (self.regex, "regex")];
        on.iter().filter(|(set, _)| *set).map(|(_, name)| *name).collect::<Vec<_>>().join(", ")
    }
}

/// A search request, detached from the panel so it can run in
/// `spawn_blocking`. `cancel` holds the seq of the newest search; this one
/// stops once it no longer matches.
pub struct Search {
    pub root: PathBuf,
    pub show_hidden: bool,
    pub show_ignored: bool,
    /// What to look for.
    pub query: Query,
    pub seq: u64,
    pub cancel: Arc<AtomicU64>,
}

impl Search {
    /// Walk the root in path order and search every text file; `send` gets
    /// the batches, the last with `done`. Nothing is sent after a cancel.
    pub fn run(self, mut send: impl FnMut(Batch)) {
        let cancelled = || self.cancel.load(Ordering::Relaxed) != self.seq;
        let walk = crate::files::walk::builder(&self.root, self.show_hidden, self.show_ignored).sort_by_file_path(|a, b| a.cmp(b)).build();
        let (mut pending, mut total, mut files) = (Vec::new(), 0usize, 0usize);
        let mut last_send = Instant::now();
        let mut capped = false;
        #[cfg(feature = "structural")]
        let mut patterns = crate::files::structural::Patterns::new(match &self.query {
            Query::Structural(s) => s,
            Query::Regex(_) => "",
        });
        for entry in walk.flatten() {
            if cancelled() {
                return;
            }
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            if entry.metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else { continue };
            files += 1;
            let found = match &self.query {
                Query::Regex(re) => search_text(entry.path(), &bytes, re, MAX_HITS - total),
                #[cfg(feature = "structural")]
                Query::Structural(_) => crate::files::structural::search_file(entry.path(), &bytes, &mut patterns, MAX_HITS - total),
                #[cfg(not(feature = "structural"))]
                // The pattern source is read only by the `structural` build; this arm finds nothing.
                // Named, not `_`, so the lang-rust-only build counts the `String` payload as read (no `dead_code`).
                Query::Structural(_source) => Vec::new(),
            };
            total += found.len();
            pending.extend(found);
            if total >= MAX_HITS {
                capped = true;
                break;
            }
            if pending.len() >= BATCH_HITS || (!pending.is_empty() && last_send.elapsed() >= BATCH_EVERY) {
                send(Batch {
                    seq: self.seq,
                    hits: std::mem::take(&mut pending),
                    files_searched: files,
                    done: false,
                    capped: false,
                    pattern_error: None,
                });
                last_send = Instant::now();
            }
        }
        if !cancelled() {
            #[cfg(feature = "structural")]
            let pattern_error = patterns.error().map(str::to_string);
            #[cfg(not(feature = "structural"))]
            let pattern_error = None;
            send(Batch { seq: self.seq, hits: pending, files_searched: files, done: true, capped, pattern_error });
        }
    }
}

/// A pattern error from [`SearchSpec::query`] cut to one line: its last line, trimmed.
pub(crate) fn pattern_error(e: &str) -> String {
    e.lines().last().unwrap_or("invalid pattern").trim().to_string()
}

/// Whether a file's bytes look binary (a NUL byte in the first 8 KiB).
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8192)].contains(&0)
}

/// Up to `limit` hits of `re` in a file's bytes; none for binary files (a
/// NUL byte in the first 8 KiB). Invalid UTF-8 is searched lossily.
pub fn search_text(path: &Path, bytes: &[u8], re: &Regex, limit: usize) -> Vec<Hit> {
    if is_binary(bytes) {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(bytes);
    hits_at(path, &text, re.find_iter(&text).map(|m| m.range()), limit)
}

/// Hits for byte `ranges` of `text`, in non-decreasing start order; empty
/// ranges are skipped and at most `limit` hits come back.
pub(crate) fn hits_at(path: &Path, text: &str, ranges: impl IntoIterator<Item = std::ops::Range<usize>>, limit: usize) -> Vec<Hit> {
    let mut hits = Vec::new();
    // Line number and start of the line holding the current match, advanced
    // incrementally so the text is scanned once.
    let (mut line, mut line_start, mut scanned) = (0usize, 0usize, 0usize);
    for r in ranges {
        if r.start == r.end {
            continue;
        }
        if hits.len() >= limit {
            break;
        }
        // Lines as the editor counts them: `\n`, `\r\n` and a lone `\r` end one.
        let bytes = text.as_bytes();
        for i in scanned..r.start {
            if bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
                line += 1;
                line_start = i + 1;
            }
        }
        scanned = r.start;
        let line_end = text[line_start..].find(['\n', '\r']).map_or(text.len(), |i| line_start + i);
        let line_text = &text[line_start..line_end];
        let col = text[line_start..r.start].chars().count();
        let end = r.end.min(line_end).max(r.start);
        let len = text[r.start..end].chars().count().max(1);
        let (preview, preview_col) = preview(line_text, col);
        hits.push(Hit {
            path: path.to_path_buf(),
            line,
            col,
            len,
            preview,
            preview_col,
            matched: text[r.clone()].to_string(),
            excluded: false,
            rename: None,
        });
    }
    hits
}

/// The line, or a window of it around `col` when it is long; tabs become
/// spaces so the preview lines up.
pub(crate) fn preview(line: &str, col: usize) -> (String, usize) {
    let start = if line.chars().count() > PREVIEW_CHARS { col.saturating_sub(PREVIEW_LEAD) } else { 0 };
    let text: String = line.chars().skip(start).take(PREVIEW_CHARS).map(|c| if c == '\t' { ' ' } else { c }).collect();
    (text, col - start)
}

/// A replacement of one match, in char offsets of the original text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replacement {
    pub start: usize,
    pub old: String,
    pub new: String,
}

/// The replacement of each of `hits` (one file's, in `(line, col)` order),
/// located by position: `re` runs once at each hit's start and must match
/// exactly the text found by the search. `with` is used literally, or with
/// `$1`/`${name}` expanded when `expand` (regex mode); with `preserve` each
/// result takes the case pattern of its match (`preserve_case`). `None` when
/// any hit no longer matches where it was (the text changed since the search).
pub fn hit_replacements(text: &str, hits: &[Hit], re: &Regex, with: &str, expand: bool, preserve: bool) -> Option<Vec<Replacement>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(hits.len());
    // Current line and its start; (byte, char) pair for incremental
    // byte-to-char conversion; end of the previous match.
    let (mut line, mut line_start) = (0usize, 0usize);
    let (mut conv_byte, mut conv_char, mut prev_end) = (0usize, 0usize, 0usize);
    let mut scanned = 0usize;
    for hit in hits {
        while line < hit.line {
            let mut found = false;
            while scanned < bytes.len() {
                let i = scanned;
                scanned += 1;
                if bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n')) {
                    line += 1;
                    line_start = i + 1;
                    found = true;
                    break;
                }
            }
            if !found {
                return None;
            }
        }
        if line != hit.line {
            return None;
        }
        let line_end = text[line_start..].find(['\n', '\r']).map_or(text.len(), |i| line_start + i);
        let mut byte = line_start;
        for _ in 0..hit.col {
            let c = text[byte..line_end].chars().next()?;
            byte += c.len_utf8();
        }
        if byte < prev_end {
            return None;
        }
        let caps = re.captures_at(text, byte)?;
        let m = caps.get(0)?;
        if m.start() != byte || m.as_str() != hit.matched {
            return None;
        }
        let mut new = if expand {
            let mut s = String::new();
            caps.expand(with, &mut s);
            s
        } else {
            with.to_string()
        };
        if preserve {
            new = preserve_case(m.as_str(), &new);
        }
        conv_char += text[conv_byte..byte].chars().count();
        conv_byte = byte;
        out.push(Replacement { start: conv_char, old: hit.matched.clone(), new });
        prev_end = m.end();
    }
    Some(out)
}

/// `text` with every replacement applied.
pub fn replace_text(text: &str, reps: &[Replacement]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    let mut at = 0;
    for r in reps {
        out.extend(chars.by_ref().take(r.start - at));
        out.push_str(&r.new);
        chars.by_ref().take(r.old.chars().count()).for_each(drop);
        at = r.start + r.old.chars().count();
    }
    out.extend(chars);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::search::build_pattern;

    #[test]
    fn search_spec_options_and_query() {
        let spec =
            |case_sensitive, whole_word, regex, structural| SearchSpec { text: "a(".into(), case_sensitive, whole_word, regex, structural };
        assert_eq!(spec(false, false, false, false).options(), "");
        assert_eq!(spec(true, false, false, false).options(), "match case");
        assert_eq!(spec(true, true, true, false).options(), "match case, whole words, regex");
        assert_eq!(spec(false, true, false, false).options(), "whole words");
        assert_eq!(spec(false, false, true, true).options(), "structural");
        assert!(spec(false, false, true, false).query().is_err());
        match spec(false, false, false, false).query() {
            Ok(Query::Regex(re)) => assert!(re.is_match("a(")),
            other => panic!("{other:?}"),
        }
        assert!(matches!(spec(false, false, true, true).query(), Ok(Query::Structural(s)) if s == "a("));
    }

    #[test]
    fn hits_carry_line_column_and_preview() {
        let re = build_pattern("needle", false, false, false).unwrap();
        let text = "first\n\tа needle here\r\nnone\nNEEDLE and needle\n";
        let hits = search_text(Path::new("f"), text.as_bytes(), &re, 100);
        let pos: Vec<_> = hits.iter().map(|h| (h.line, h.col, h.len)).collect();
        assert_eq!(pos, [(1, 3, 6), (3, 0, 6), (3, 11, 6)]);
        assert_eq!(hits[0].preview, " а needle here", "tab shown as a space, CR dropped");
        assert_eq!(hits[0].preview_col, 3);
        assert_eq!(search_text(Path::new("f"), text.as_bytes(), &re, 2).len(), 2, "limit");
        assert!(search_text(Path::new("f"), b"needle\0", &re, 100).is_empty(), "binary");
    }

    #[test]
    fn lone_cr_ends_a_line() {
        let re = build_pattern("foo", false, false, false).unwrap();
        let hits = search_text(Path::new("f"), b"x\rfoo\rfoo\r\nfoo", &re, 10);
        let pos: Vec<_> = hits.iter().map(|h| (h.line, h.col, h.preview.as_str())).collect();
        assert_eq!(pos, [(1, 0, "foo"), (2, 0, "foo"), (3, 0, "foo")]);
    }

    #[test]
    fn regex_caret_anchors_a_line_in_files() {
        let re = build_pattern("^b", true, false, false).unwrap();
        let hits = search_text(Path::new("f"), b"a\nb\n", &re, 10);
        let pos: Vec<_> = hits.iter().map(|h| (h.line, h.col)).collect();
        assert_eq!(pos, [(1, 0)], "^ anchors each line in Find in Files");
    }

    #[test]
    fn regex_match_at_the_newline_of_a_crlf_pair() {
        let re = build_pattern("\\n", true, true, false).unwrap();
        let hits = search_text(Path::new("f"), b"a\r\nb\r\n", &re, 10);
        let pos: Vec<_> = hits.iter().map(|h| (h.line, h.col, h.len, h.preview.as_str())).collect();
        assert_eq!(pos, [(0, 2, 1, "a"), (1, 2, 1, "b")], "a match on the \\n of a CRLF pair is a hit on the line it ends");
    }

    #[test]
    fn long_line_preview_is_a_window_around_the_match() {
        let re = build_pattern("x", false, true, false).unwrap();
        let line = format!("{}x{}", "a".repeat(1000), "b".repeat(1000));
        let h = &search_text(Path::new("f"), line.as_bytes(), &re, 10)[0];
        assert_eq!((h.col, h.preview_col, h.preview.chars().count()), (1000, PREVIEW_LEAD, PREVIEW_CHARS));
        assert_eq!(h.preview.chars().nth(h.preview_col), Some('x'));
    }

    #[test]
    fn hit_replacements_by_position() {
        let re = build_pattern(r"(\w+)@(\w+)", true, false, false).unwrap();
        let text = "мы a@b,\r\n c@d x@y";
        let mut hits = search_text(Path::new("f"), text.as_bytes(), &re, 10);
        assert_eq!(hits.len(), 3);
        hits.pop();
        let reps = hit_replacements(text, &hits, &re, "$2@$1", true, false).unwrap();
        assert_eq!(reps.iter().map(|r| (r.start, r.new.as_str())).collect::<Vec<_>>(), [(3, "b@a"), (10, "d@c")]);
        assert_eq!(replace_text(text, &reps), "мы b@a,\r\n d@c x@y");
        let lit = hit_replacements(text, &hits, &re, "$2", false, false).unwrap();
        assert_eq!(replace_text(text, &lit), "мы $2,\r\n $2 x@y");
    }

    #[test]
    fn hit_replacements_preserve_case() {
        let re = build_pattern("foo", false, false, false).unwrap();
        let text = "foo Foo\nFOO x";
        let hits = search_text(Path::new("f"), text.as_bytes(), &re, 10);
        let on = hit_replacements(text, &hits, &re, "bar", false, true).unwrap();
        assert_eq!(replace_text(text, &on), "bar Bar\nBAR x");
        let off = hit_replacements(text, &hits, &re, "bar", false, false).unwrap();
        assert_eq!(replace_text(text, &off), "bar bar\nbar x");
    }

    #[test]
    fn hit_replacements_reject_a_changed_text() {
        let re = build_pattern("foo", false, true, false).unwrap();
        let text = "a\nfoo bar\nfoo";
        let hits = search_text(Path::new("f"), text.as_bytes(), &re, 10);
        assert!(hit_replacements(text, &hits, &re, "x", false, false).is_some());
        assert!(hit_replacements("new\na\nfoo bar\nfoo", &hits, &re, "x", false, false).is_none(), "line inserted above");
        assert!(hit_replacements("a\nfao bar\nfoo", &hits, &re, "x", false, false).is_none(), "word changed");
        assert!(hit_replacements("a\nfoo", &hits, &re, "x", false, false).is_none(), "text too short");
    }

    #[test]
    fn hit_replacements_keep_whole_word_context() {
        let re = build_pattern("foo", false, false, true).unwrap();
        let text = "foo foobar foo";
        let hits = search_text(Path::new("f"), text.as_bytes(), &re, 10);
        assert_eq!(hits.len(), 2);
        let reps = hit_replacements(text, &hits, &re, "x", false, false).unwrap();
        assert_eq!(replace_text(text, &reps), "x foobar x");
    }

    #[test]
    fn search_streams_sorted_files_and_honours_cancel() {
        let dir = std::env::temp_dir().join(format!("jetl-test-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b/two.txt"), "hit\n").unwrap();
        std::fs::write(dir.join("a.txt"), "hit hit\n").unwrap();
        std::fs::write(dir.join("c.bin"), b"hit\0").unwrap();
        let cancel = Arc::new(AtomicU64::new(1));
        let search = |seq| Search {
            root: dir.clone(),
            show_hidden: false,
            show_ignored: false,
            query: Query::Regex(build_pattern("hit", false, false, false).unwrap()),
            seq,
            cancel: cancel.clone(),
        };
        let mut batches = Vec::new();
        search(1).run(|b| batches.push(b));
        let hits: Vec<_> = batches.iter().flat_map(|b| &b.hits).map(|h| h.path.strip_prefix(&dir).unwrap().to_owned()).collect();
        assert_eq!(hits, [PathBuf::from("a.txt"), "a.txt".into(), "b/two.txt".into()]);
        assert!(batches.last().unwrap().done);
        // A newer search started: this one sends nothing.
        let mut late = Vec::new();
        search(0).run(|b| late.push(b));
        assert!(late.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "structural", feature = "lang-rust"))]
    #[test]
    fn structural_search_runs_over_the_tree() {
        let dir = std::env::temp_dir().join(format!("jetl-test-find-structural-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "fn f() { x.unwrap(); }\n").unwrap();
        std::fs::write(dir.join("b.txt"), "x.unwrap()\n").unwrap();
        let search = Search {
            root: dir.clone(),
            show_hidden: false,
            show_ignored: false,
            query: Query::Structural("$A.unwrap()".into()),
            seq: 1,
            cancel: Arc::new(AtomicU64::new(1)),
        };
        let mut batches = Vec::new();
        search.run(|b| batches.push(b));
        let hits: Vec<_> = batches.iter().flat_map(|b| &b.hits).map(|h| h.path.strip_prefix(&dir).unwrap().to_owned()).collect();
        assert_eq!(hits, [PathBuf::from("a.rs")]);
        assert!(batches.last().unwrap().done);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
