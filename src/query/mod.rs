//! The query engine behind `jetl --query`: one request line in, one rendered
//! section out. It does no I/O: the project is seen only through [`Source`].

use std::path::Path;
use std::sync::Arc;

use crate::symbols::index::{FileSymbols, IndexSnapshot};

/// Body lines shown before the rest is cut.
pub const BODY_MAX_LINES: usize = 400;
/// Outline rows shown before the outline is reduced by depth.
pub const OUTLINE_MAX_ROWS: usize = 400;
/// `defs` rows shown.
pub const DEFS_MAX_ROWS: usize = 50;
/// `refs` rows shown.
pub const REFS_MAX_ROWS: usize = 100;
/// `grep` rows shown.
pub const GREP_MAX_ROWS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    File,
    Dir,
}

/// One regex match: root-relative `/`-separated path, 0-based line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepHit {
    pub rel: String,
    pub line: usize,
}

pub trait Source {
    /// The canonical project root (absolute PATH arguments are made relative to it).
    fn root(&self) -> &Path;
    /// Text of a root-relative file; None when missing, a directory, or binary (NUL in the first 8 KiB).
    fn text(&mut self, rel: &str) -> Option<Arc<str>>;
    /// Symbols and references of one file: from the index when it is built, else parsed alone.
    /// None when the file is missing or its language has no tags query; Some (maybe empty) otherwise.
    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>>;
    /// The whole-project index, built on first use.
    fn index(&mut self) -> &IndexSnapshot;
    /// Every match of `re` under `scope` (root-relative file or directory; None = the root),
    /// at most `files::find::MAX_HITS`, in path then line order; the engine caps and groups.
    fn grep(&mut self, scope: Option<&str>, re: &regex::Regex) -> Vec<GrepHit>;
    /// Whether `rel` exists under the root, and whether it is a directory.
    fn kind(&mut self, rel: &str) -> Option<PathKind>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Outline {
        path: String,
        name: Option<String>,
    },
    /// `line` is 1-based, as typed.
    BodyAt {
        path: String,
        line: usize,
    },
    BodyIn {
        path: String,
        name: String,
    },
    Body {
        name: String,
    },
    Defs {
        name: String,
    },
    Refs {
        name: String,
    },
    Grep {
        scope: Option<String>,
        pattern: String,
    },
}

/// One request line in, one rendered section out (header first, ends with `\n`, no
/// trailing blank line). Err = usage error (empty request, unknown verb, wrong argument
/// count); the message names the line.
pub fn section(line: &str, src: &mut dyn Source) -> Result<String, String> {
    let req = parse_line(line, src)?;
    let header = format!("# {}", line.split_ascii_whitespace().collect::<Vec<_>>().join(" "));
    Ok(render(&answer(&req, header, src)))
}

pub fn parse_line(line: &str, src: &mut dyn Source) -> Result<Request, String> {
    let trimmed = line.trim();
    let mut tokens = line.split_ascii_whitespace();
    let Some(verb) = tokens.next() else { return Err("empty request".into()) };
    let args: Vec<&str> = tokens.collect();
    let count = || format!("wrong argument count: {trimmed}");
    match verb {
        "outline" => match args[..] {
            [p] => Ok(Request::Outline { path: rel_path(src, p), name: None }),
            [p, n] => Ok(Request::Outline { path: rel_path(src, p), name: Some(n.into()) }),
            _ => Err(count()),
        },
        "body" => match args[..] {
            [p, n] => Ok(Request::BodyIn { path: rel_path(src, p), name: n.into() }),
            [x] => Ok(body_one(x, src)),
            _ => Err(count()),
        },
        "defs" => match args[..] {
            [n] => Ok(Request::Defs { name: n.into() }),
            _ => Err(count()),
        },
        "refs" => match args[..] {
            [n] => Ok(Request::Refs { name: n.into() }),
            _ => Err(count()),
        },
        "grep" => match args.len() {
            0 => Err(count()),
            1 => Ok(Request::Grep { scope: None, pattern: args[0].into() }),
            _ => {
                let rel = rel_path(src, args[0]);
                if src.kind(&rel).is_some() {
                    Ok(Request::Grep { scope: Some(rel), pattern: args[1..].join(" ") })
                } else {
                    Ok(Request::Grep { scope: None, pattern: args.join(" ") })
                }
            }
        },
        _ => Err(format!("unknown verb: {trimmed}")),
    }
}

/// `body X`: `PATH:LINE` when the part before the last `:` is an existing file and the rest
/// is all digits, else a name.
fn body_one(x: &str, src: &mut dyn Source) -> Request {
    if let Some((p, d)) = x.rsplit_once(':')
        && !d.is_empty()
        && d.bytes().all(|b| b.is_ascii_digit())
        && let Ok(line) = d.parse::<usize>()
    {
        let path = rel_path(src, p);
        if src.kind(&path) == Some(PathKind::File) {
            return Request::BodyAt { path, line };
        }
    }
    Request::Body { name: x.into() }
}

struct Response {
    header: String,
    lines: Vec<String>,
}

fn render(r: &Response) -> String {
    let mut out = format!("{}\n", r.header);
    for l in &r.lines {
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn answer(req: &Request, header: String, _src: &mut dyn Source) -> Response {
    let none = |header| Response { header, lines: vec!["none".into()] };
    match req {
        Request::Outline { .. } => none(header),
        Request::BodyAt { .. } => none(header),
        Request::BodyIn { .. } => none(header),
        Request::Body { .. } => none(header),
        Request::Defs { .. } => none(header),
        Request::Refs { .. } => none(header),
        Request::Grep { .. } => none(header),
    }
}

/// The lines of a text, broken at `\n`, `\r\n` and a lone `\r` (as ropey does, so the
/// numbers agree with `Symbol` lines).
#[allow(dead_code)]
struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

#[allow(dead_code)]
impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let b = text.as_bytes();
        let mut starts = Vec::new();
        let mut at = 0;
        while at < b.len() {
            starts.push(at);
            while at < b.len() && b[at] != b'\n' && b[at] != b'\r' {
                at += 1;
            }
            if at < b.len() {
                at += if b[at] == b'\r' && b.get(at + 1) == Some(&b'\n') { 2 } else { 1 };
            }
        }
        Self { text, starts }
    }

    fn len(&self) -> usize {
        self.starts.len()
    }

    /// Line `i0` (0-based) without its terminator.
    fn get(&self, i0: usize) -> Option<&'a str> {
        let start = *self.starts.get(i0)?;
        let end = self.starts.get(i0 + 1).copied().unwrap_or(self.text.len());
        let line = &self.text[start..end];
        Some(line.strip_suffix("\r\n").or_else(|| line.strip_suffix('\n')).or_else(|| line.strip_suffix('\r')).unwrap_or(line))
    }
}

/// 1-based line range of 0-based lines: `a` when equal, else `a-b`.
#[allow(dead_code)]
fn range(start0: usize, end0: usize) -> String {
    if start0 == end0 { (start0 + 1).to_string() } else { format!("{}-{}", start0 + 1, end0 + 1) }
}

/// `s` cut to at most `max` chars.
#[allow(dead_code)]
fn cut(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// A NAME split on `::`, then each piece on `.`; empty segments dropped.
#[allow(dead_code)]
fn segments(name: &str) -> Vec<&str> {
    name.split("::").flat_map(|p| p.split('.')).filter(|s| !s.is_empty()).collect()
}

/// A PATH token as a root-relative `/`-separated path.
fn rel_path(src: &dyn Source, tok: &str) -> String {
    let rel = match Path::new(tok).strip_prefix(src.root()) {
        Ok(p) if Path::new(tok).is_absolute() => p.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"),
        _ => tok.strip_prefix("./").unwrap_or(tok).to_string(),
    };
    rel.trim_end_matches('/').to_string()
}

/// `1 file`, `2 files`.
#[allow(dead_code)]
fn plural(n: usize, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::*;
    use crate::editor::syntax;
    use crate::symbols::extract_text_all;
    use crate::symbols::index::{FileSymbols, IndexSnapshot, SymbolBatch, SymbolIndex, indexable};

    struct Mem {
        root: PathBuf,
        files: BTreeMap<String, Arc<str>>,
        snap: Option<IndexSnapshot>,
    }

    fn mem(files: &[(&str, &str)]) -> Mem {
        Mem { root: PathBuf::from("/mem"), files: files.iter().map(|(p, t)| (p.to_string(), Arc::from(*t))).collect(), snap: None }
    }

    impl Source for Mem {
        fn root(&self) -> &Path {
            &self.root
        }

        fn text(&mut self, rel: &str) -> Option<Arc<str>> {
            self.files.get(rel).cloned()
        }

        fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
            let text = self.files.get(rel)?;
            if !indexable(Path::new(rel)) {
                return None;
            }
            let def = syntax::detect(Path::new(rel))?;
            let mut parser = tree_sitter::Parser::new();
            let (symbols, refs) = extract_text_all(def, &mut parser, text);
            Some(Arc::new(FileSymbols { mtime: None, size: text.len() as u64, symbols, refs, imports: vec![] }))
        }

        fn index(&mut self) -> &IndexSnapshot {
            if self.snap.is_none() {
                let rels: Vec<String> = self.files.keys().cloned().collect();
                let mut files = Vec::new();
                for rel in rels {
                    if let Some(fs) = self.file(&rel) {
                        files.push((rel, Some((*fs).clone())));
                    }
                }
                let mut idx = SymbolIndex::default();
                let seq = idx.start(self.root.clone()).seq;
                idx.on_batch(seq, SymbolBatch { files, done: true, changed: true });
                self.snap = Some(idx.snapshot());
            }
            self.snap.as_ref().unwrap()
        }

        fn grep(&mut self, scope: Option<&str>, re: &regex::Regex) -> Vec<GrepHit> {
            let mut out = Vec::new();
            for (rel, text) in &self.files {
                if let Some(s) = scope
                    && rel != s
                    && !rel.starts_with(&format!("{s}/"))
                {
                    continue;
                }
                let lines = Lines::new(text);
                for m in re.find_iter(text) {
                    let line = lines.starts.partition_point(|&s| s <= m.start()).saturating_sub(1);
                    out.push(GrepHit { rel: rel.clone(), line });
                }
            }
            out
        }

        fn kind(&mut self, rel: &str) -> Option<PathKind> {
            if self.files.contains_key(rel) {
                Some(PathKind::File)
            } else if self.files.keys().any(|k| k.starts_with(&format!("{rel}/"))) {
                Some(PathKind::Dir)
            } else {
                None
            }
        }
    }

    fn parse(line: &str, files: &[(&str, &str)]) -> Result<Request, String> {
        parse_line(line, &mut mem(files))
    }

    fn s(x: &str) -> String {
        x.to_string()
    }

    #[test]
    fn parse_outline() {
        assert_eq!(parse("outline a.rs", &[]), Ok(Request::Outline { path: s("a.rs"), name: None }));
        assert_eq!(parse("outline a.rs Foo", &[]), Ok(Request::Outline { path: s("a.rs"), name: Some(s("Foo")) }));
    }

    #[test]
    fn parse_outline_absolute_and_dot_paths() {
        assert_eq!(parse("outline /mem/src/a.rs", &[]), Ok(Request::Outline { path: s("src/a.rs"), name: None }));
        assert_eq!(parse("outline ./src/a.rs", &[]), Ok(Request::Outline { path: s("src/a.rs"), name: None }));
        assert_eq!(parse("outline src/", &[]), Ok(Request::Outline { path: s("src"), name: None }));
        assert_eq!(parse("outline /other/a.rs", &[]), Ok(Request::Outline { path: s("/other/a.rs"), name: None }));
    }

    #[test]
    fn parse_body_forms() {
        let files = [("a.rs", "fn f() {}\n")];
        assert_eq!(parse("body a.rs:12", &files), Ok(Request::BodyAt { path: s("a.rs"), line: 12 }));
        assert_eq!(parse("body a.rs:0", &files), Ok(Request::BodyAt { path: s("a.rs"), line: 0 }));
        assert_eq!(parse("body a.rs Foo", &files), Ok(Request::BodyIn { path: s("a.rs"), name: s("Foo") }));
        assert_eq!(parse("body Foo", &files), Ok(Request::Body { name: s("Foo") }));
    }

    #[test]
    fn parse_body_colon_without_file_is_a_name() {
        assert_eq!(parse("body a.rs:12", &[]), Ok(Request::Body { name: s("a.rs:12") }));
        let files = [("a.rs", "")];
        assert_eq!(parse("body Foo::bar", &files), Ok(Request::Body { name: s("Foo::bar") }));
        assert_eq!(parse("body a.rs:x1", &files), Ok(Request::Body { name: s("a.rs:x1") }));
        assert_eq!(parse("body a.rs:", &files), Ok(Request::Body { name: s("a.rs:") }));
    }

    #[test]
    fn parse_defs_and_refs() {
        assert_eq!(parse("defs Foo", &[]), Ok(Request::Defs { name: s("Foo") }));
        assert_eq!(parse("refs Foo", &[]), Ok(Request::Refs { name: s("Foo") }));
    }

    #[test]
    fn parse_grep_scope() {
        assert_eq!(parse("grep foo", &[]), Ok(Request::Grep { scope: None, pattern: s("foo") }));
        let with = [("src/a.rs", "")];
        assert_eq!(parse("grep src foo bar", &with), Ok(Request::Grep { scope: Some(s("src")), pattern: s("foo bar") }));
        assert_eq!(parse("grep src/a.rs foo", &with), Ok(Request::Grep { scope: Some(s("src/a.rs")), pattern: s("foo") }));
        assert_eq!(parse("grep src foo bar", &[]), Ok(Request::Grep { scope: None, pattern: s("src foo bar") }));
        assert_eq!(parse("grep src", &with), Ok(Request::Grep { scope: None, pattern: s("src") }));
    }

    #[test]
    fn parse_usage_errors() {
        assert_eq!(parse("frob x", &[]), Err(s("unknown verb: frob x")));
        assert_eq!(parse("  defs  ", &[]), Err(s("wrong argument count: defs")));
        assert_eq!(parse("defs a b", &[]), Err(s("wrong argument count: defs a b")));
        assert_eq!(parse("outline", &[]), Err(s("wrong argument count: outline")));
        assert_eq!(parse("body a b c", &[]), Err(s("wrong argument count: body a b c")));
        assert_eq!(parse("grep", &[]), Err(s("wrong argument count: grep")));
        assert_eq!(parse("   ", &[]), Err(s("empty request")));
        assert_eq!(parse("", &[]), Err(s("empty request")));
    }

    #[test]
    fn range_one_or_two_numbers() {
        assert_eq!(range(0, 0), "1");
        assert_eq!(range(73, 77), "74-78");
    }

    #[test]
    fn cut_counts_chars() {
        assert_eq!(cut("abc", 5), "abc");
        assert_eq!(cut("abcdef", 3), "abc");
        assert_eq!(cut("ééé€€", 4), "ééé€");
        assert_eq!(cut("", 3), "");
    }

    #[test]
    fn segments_split_on_colons_and_dots() {
        assert_eq!(segments("a::b.c"), ["a", "b", "c"]);
        assert_eq!(segments("a"), ["a"]);
        assert!(segments("::").is_empty());
    }

    #[test]
    fn plural_forms() {
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(0, "file"), "0 files");
        assert_eq!(plural(2, "hit"), "2 hits");
    }

    #[test]
    fn lines_break_at_every_terminator() {
        let l = Lines::new("a\r\nb\rc\n");
        assert_eq!(l.len(), 3);
        assert_eq!((l.get(0), l.get(1), l.get(2), l.get(3)), (Some("a"), Some("b"), Some("c"), None));
        let l = Lines::new("x");
        assert_eq!((l.len(), l.get(0)), (1, Some("x")));
        assert_eq!(Lines::new("a\nb\n").len(), 2);
        assert_eq!(Lines::new("").len(), 0);
        assert_eq!(Lines::new("\t a \n").get(0), Some("\t a "));
    }

    #[test]
    fn section_of_valid_request_answers_none() {
        assert_eq!(section("defs  Foo ", &mut mem(&[])), Ok(s("# defs Foo\nnone\n")));
    }

    #[test]
    fn section_usage_errors() {
        assert_eq!(section("zap", &mut mem(&[])), Err(s("unknown verb: zap")));
        assert_eq!(section(" ", &mut mem(&[])), Err(s("empty request")));
    }
}
