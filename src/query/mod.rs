//! The query engine behind `jetl --query`: one request line in, one rendered
//! section out. It does no I/O: the project is seen only through [`Source`].

use std::path::Path;
use std::sync::Arc;

use crate::symbols::index::{FileSymbols, IndexSnapshot};
use crate::symbols::{Symbol, enclosing};

pub mod cli;
pub mod gates;
pub mod git;
pub mod live;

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

fn answer(req: &Request, header: String, src: &mut dyn Source) -> Response {
    match req {
        Request::Outline { path, name } => outline(src, header, path, name.as_deref()),
        Request::BodyAt { path, line } => body_at(src, header, path, *line),
        Request::BodyIn { path, name } => body_in(src, header, path, name),
        Request::Body { name } => body_named(src, header, name),
        Request::Defs { name } => defs(src, header, name),
        Request::Refs { name } => refs(src, header, name),
        Request::Grep { scope, pattern } => grep(src, header, scope.as_deref(), pattern),
    }
}

/// Text and symbols of one file, or the one answer line saying why not.
fn file_checks(src: &mut dyn Source, path: &str) -> Result<(Arc<str>, Arc<FileSymbols>), String> {
    let Some(text) = src.text(path) else { return Err(format!("no such file: {path}")) };
    let Some(file) = src.file(path) else { return Err(format!("not indexable: {path}")) };
    Ok((text, file))
}

fn failed(header: String, msg: String) -> Response {
    Response { header, lines: vec![msg] }
}

/// Whether `symbols[i]` answers to NAME segments: the last equals its name, the earlier ones
/// appear in order among the names of its enclosing chain.
fn name_matches(symbols: &[Symbol], i: usize, segs: &[&str]) -> bool {
    let sym = &symbols[i];
    let Some((last, chain)) = segs.split_last() else { return false };
    if *last != &*sym.name {
        return false;
    }
    let mut names = enclosing(symbols, sym.start_line).into_iter().filter(|e| e.depth < sym.depth).map(|e| &*e.name);
    chain.iter().all(|seg| names.any(|n| n == *seg))
}

/// Indexes of the symbols NAME names, in document order.
fn matches_in(symbols: &[Symbol], name: &str) -> Vec<usize> {
    let segs = segments(name);
    (0..symbols.len()).filter(|&i| name_matches(symbols, i, &segs)).collect()
}

/// The 0-based first line of a definition with its doc and attribute lines, and its rendered
/// lines (`LINE<TAB>TEXT`, 1-based), cut at [`BODY_MAX_LINES`].
fn body_lines(text: &str, sym: &Symbol) -> (usize, Vec<String>) {
    let lines = Lines::new(text);
    let mut first = sym.start_line;
    while first > 0 {
        let t = lines.get(first - 1).unwrap_or("").trim();
        if !t.is_empty() && ["//", "/*", "*", "#", "@"].iter().any(|p| t.starts_with(p)) {
            first -= 1;
        } else {
            break;
        }
    }
    let total = sym.end_line + 1 - first;
    let mut out: Vec<String> =
        (first..=sym.end_line).take(BODY_MAX_LINES).map(|i| format!("{}\t{}", i + 1, lines.get(i).unwrap_or(""))).collect();
    if total > BODY_MAX_LINES {
        out.push(format!("… {} more lines", total - BODY_MAX_LINES));
    }
    (first, out)
}

/// The text of the line holding the symbol's name, trimmed, cut at 120 chars.
fn signature(lines: &Lines, sym: &Symbol) -> String {
    cut(lines.get(sym.line).unwrap_or("").trim(), 120).to_string()
}

fn body_of(text: &str, path: &str, sym: &Symbol, header: String) -> Response {
    let (first, lines) = body_lines(text, sym);
    Response { header: format!("{header}  {path}:{}", range(first, sym.end_line)), lines }
}

fn body_at(src: &mut dyn Source, header: String, path: &str, line: usize) -> Response {
    let (text, file) = match file_checks(src, path) {
        Ok(f) => f,
        Err(msg) => return failed(header, msg),
    };
    match line.checked_sub(1).and_then(|l| enclosing(&file.symbols, l).last().copied()) {
        Some(sym) => body_of(&text, path, sym, header),
        None => failed(header, "none".into()),
    }
}

fn body_in(src: &mut dyn Source, header: String, path: &str, name: &str) -> Response {
    let (text, file) = match file_checks(src, path) {
        Ok(f) => f,
        Err(msg) => return failed(header, msg),
    };
    match matches_in(&file.symbols, name)[..] {
        [i] => body_of(&text, path, &file.symbols[i], header),
        [] => failed(header, "none".into()),
        _ => {
            let hits: Vec<(String, usize)> = matches_in(&file.symbols, name).into_iter().map(|i| (path.to_string(), i)).collect();
            let rows = rows_from(src, &hits, DEFS_MAX_ROWS, &|_| Some(&file.symbols[..]));
            several(header, hits.len(), rows)
        }
    }
}

/// The ambiguous-body answer: how many definitions, then one row each.
fn several(header: String, n: usize, rows: Vec<String>) -> Response {
    let mut lines = vec![format!("{n} definitions, pick one with body PATH:LINE")];
    lines.extend(rows);
    Response { header, lines }
}

/// `(path, symbol index)` of every project definition NAME names, by path then line.
fn project_defs(snap: &IndexSnapshot, name: &str) -> Vec<(String, usize)> {
    let segs = segments(name);
    let Some(last) = segs.last() else { return Vec::new() };
    let mut out = Vec::new();
    for (path, sym) in snap.defs_named(last) {
        let Some(file) = snap.file(path) else { continue };
        let found = file
            .symbols
            .iter()
            .position(|s| s.start_line == sym.start_line && s.line == sym.line && s.col == sym.col && s.name == sym.name);
        if let Some(i) = found
            && name_matches(&file.symbols, i, &segs)
        {
            out.push((path.to_string(), i));
        }
    }
    out
}

fn body_named(src: &mut dyn Source, header: String, name: &str) -> Response {
    let snap = src.index().clone();
    let hits = project_defs(&snap, name);
    match &hits[..] {
        [] => failed(header, "none".into()),
        [(path, i)] => {
            let (Some(text), Some(sym)) = (src.text(path), snap.file(path).and_then(|f| f.symbols.get(*i))) else {
                return failed(header, "none".into());
            };
            body_of(&text, path, sym, header)
        }
        _ => {
            let rows = defs_rows(src, &snap, &hits, DEFS_MAX_ROWS);
            several(header, hits.len(), rows)
        }
    }
}

/// One row per project definition, symbols taken from the snapshot the hits were found in.
fn defs_rows(src: &mut dyn Source, snap: &IndexSnapshot, hits: &[(String, usize)], cap: usize) -> Vec<String> {
    rows_from(src, hits, cap, &|path| snap.file(path).map(|f| &f.symbols[..]))
}

/// One row per definition: `PATH:RANGE  SIG`, plus `  (in ENC)` when it is nested; cut at `cap`.
/// `symbols_of` is the list the hit indexes refer to. A row is always emitted; missing text leaves
/// SIG empty, missing symbols leave `PATH  (unavailable)`.
fn rows_from<'a>(
    src: &mut dyn Source,
    hits: &[(String, usize)],
    cap: usize,
    symbols_of: &dyn Fn(&str) -> Option<&'a [Symbol]>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut cached: Option<(&str, Option<Arc<str>>)> = None;
    for (path, i) in hits.iter().take(cap) {
        if cached.as_ref().is_none_or(|(p, _)| p != path) {
            cached = Some((path.as_str(), src.text(path)));
        }
        let text = cached.as_ref().and_then(|(_, t)| t.clone());
        let Some(symbols) = symbols_of(path) else {
            out.push(format!("{path}  (unavailable)"));
            continue;
        };
        let Some(sym) = symbols.get(*i) else {
            out.push(format!("{path}  (unavailable)"));
            continue;
        };
        let sig = text.map(|t| signature(&Lines::new(&t), sym)).unwrap_or_default();
        let outer = enclosing(symbols, sym.start_line).into_iter().rfind(|e| e.depth < sym.depth);
        let tail = outer.map(|e| format!("  (in {})", e.name)).unwrap_or_default();
        out.push(format!("{path}:{}  {sig}{tail}", range(sym.start_line, sym.end_line)));
    }
    if hits.len() > cap {
        out.push(more_in_files(hits[cap..].iter().map(|(p, _)| p.as_str())));
    }
    out
}

/// `… K more in M files` over the paths of the hidden rows.
fn more_in_files<'a>(paths: impl Iterator<Item = &'a str>) -> String {
    let mut k = 0;
    let mut files: Vec<&str> = Vec::new();
    for p in paths {
        k += 1;
        if !files.contains(&p) {
            files.push(p);
        }
    }
    format!("… {k} more in {}", plural(files.len(), "file"))
}

fn defs(src: &mut dyn Source, header: String, name: &str) -> Response {
    let snap = src.index().clone();
    let hits = project_defs(&snap, name);
    let header = format!("{header} ({})", hits.len());
    if hits.is_empty() {
        return failed(header, "none".into());
    }
    let lines = defs_rows(src, &snap, &hits, DEFS_MAX_ROWS);
    Response { header, lines }
}

/// One answer row of `refs`/`grep`: source line `line0` of `rel`, inside definition `enc`.
struct Row {
    rel: String,
    line0: usize,
    enc: String,
    text: String,
}

/// The first `cap` rows under a path line per file, then the cut line for the rest.
/// Rows must be sorted by `(rel, line0)`.
fn grouped(rows: &[Row], cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut last: Option<&str> = None;
    for r in rows.iter().take(cap) {
        if last != Some(&r.rel) {
            out.push(r.rel.clone());
            last = Some(&r.rel);
        }
        out.push(format!("  {}  {}  {}", r.line0 + 1, r.enc, r.text));
    }
    if rows.len() > cap {
        out.push(more_in_files(rows[cap..].iter().map(|r| r.rel.as_str())));
    }
    out
}

fn refs(src: &mut dyn Source, header: String, name: &str) -> Response {
    let snap = src.index().clone();
    let last = segments(name).last().copied().unwrap_or("");
    let mut found: Vec<(&str, usize, String)> = Vec::new();
    for (path, r) in snap.refs_named(last) {
        if found.last().is_some_and(|(p, l, _)| *p == path && *l == r.line) {
            continue;
        }
        let enc = r.enclosing.and_then(|i| snap.file(path)?.symbols.get(i)).map_or("-".to_string(), |s| s.name.to_string());
        found.push((path, r.line, enc));
    }
    let header = format!("{header} ({})", found.len());
    if found.is_empty() {
        return failed(header, "none".into());
    }
    let mut rows = Vec::with_capacity(found.len());
    let mut text: Option<(&str, Option<Arc<str>>)> = None;
    for (n, (path, line0, enc)) in found.into_iter().enumerate() {
        let mut shown = String::new();
        if n < REFS_MAX_ROWS {
            if text.as_ref().is_none_or(|(p, _)| *p != path) {
                text = Some((path, src.text(path)));
            }
            if let Some((_, Some(t))) = &text {
                shown = cut(Lines::new(t).get(line0).unwrap_or("").trim(), 160).to_string();
            }
        }
        rows.push(Row { rel: path.to_string(), line0, enc, text: shown });
    }
    Response { header, lines: grouped(&rows, REFS_MAX_ROWS) }
}

fn grep(src: &mut dyn Source, header: String, scope: Option<&str>, pattern: &str) -> Response {
    let re = match regex::Regex::new(pattern) {
        Ok(re) => re,
        Err(e) => return failed(header, format!("invalid regex: {}", crate::files::find::pattern_error(&e.to_string()))),
    };
    let mut hits = src.grep(scope, &re);
    hits.sort_by(|a, b| (&a.rel, a.line).cmp(&(&b.rel, b.line)));
    hits.dedup_by(|a, b| a.rel == b.rel && a.line == b.line);
    let files = hits.iter().fold((0, None), |(n, last): (usize, Option<&str>), h| (n + usize::from(last != Some(&h.rel)), Some(&h.rel))).0;
    let header = format!("{header} ({}, {})", plural(hits.len(), "hit"), plural(files, "file"));
    if hits.is_empty() {
        return failed(header, "none".into());
    }
    let mut rows = Vec::with_capacity(hits.len());
    let mut open = String::new();
    let (mut fs, mut file_text) = (None, None);
    for (n, h) in hits.into_iter().enumerate() {
        let (mut enc, mut text) = ("-".to_string(), String::new());
        if n < GREP_MAX_ROWS {
            if open != h.rel {
                fs = src.file(&h.rel);
                file_text = src.text(&h.rel);
                open = h.rel.clone();
            }
            if let Some(f) = &fs
                && let Some(sym) = enclosing(&f.symbols, h.line).last()
            {
                enc = sym.name.to_string();
            }
            if let Some(t) = &file_text {
                text = cut(Lines::new(t).get(h.line).unwrap_or("").trim(), 160).to_string();
            }
        }
        rows.push(Row { rel: h.rel, line0: h.line, enc, text });
    }
    Response { header, lines: grouped(&rows, GREP_MAX_ROWS) }
}

fn outline(src: &mut dyn Source, header: String, path: &str, name: Option<&str>) -> Response {
    let (text, file) = match file_checks(src, path) {
        Ok(f) => f,
        Err(msg) => return failed(header, msg),
    };
    let symbols = &file.symbols;
    let lines = Lines::new(&text);
    let set: Vec<usize> = match name {
        None => (0..symbols.len()).collect(),
        Some(n) => {
            let mut set = Vec::new();
            for i in matches_in(symbols, n) {
                let m = &symbols[i];
                set.push(i);
                for (j, s) in symbols.iter().enumerate().skip(i + 1) {
                    if s.start_line >= m.start_line && s.end_line <= m.end_line && s.depth > m.depth {
                        set.push(j);
                    } else {
                        break;
                    }
                }
            }
            set
        }
    };
    let header = format!("{header} ({} lines, {} symbols)", lines.len(), set.len());
    if set.is_empty() {
        return failed(header, "none".into());
    }
    let row = |&i: &usize| {
        let s = &symbols[i];
        format!("{:<8} {}{}", range(s.start_line, s.end_line), "  ".repeat(s.depth), signature(&lines, s))
    };
    if set.len() <= OUTLINE_MAX_ROWS {
        return Response { header, lines: set.iter().map(row).collect() };
    }
    let min = set.iter().map(|&i| symbols[i].depth).min().unwrap_or(0);
    let fits = |d: usize| set.iter().filter(|&&i| symbols[i].depth <= d).count() <= OUTLINE_MAX_ROWS;
    if !fits(min) {
        let mut out: Vec<String> = set.iter().take(OUTLINE_MAX_ROWS).map(row).collect();
        out.push(format!("… {} more", set.len() - OUTLINE_MAX_ROWS));
        return Response { header, lines: out };
    }
    let max = set.iter().map(|&i| symbols[i].depth).max().unwrap_or(0);
    let d = (min..=max).rev().find(|&d| fits(d)).unwrap_or(min);
    let shown: Vec<usize> = set.iter().copied().filter(|&i| symbols[i].depth <= d).collect();
    let mut out: Vec<String> = shown.iter().map(row).collect();
    out.push(format!("… depth > {d} hidden ({} symbols); outline {path} NAME shows one subtree", set.len() - shown.len()));
    Response { header, lines: out }
}

/// The lines of a text, broken at `\n`, `\r\n` and a lone `\r` (as ropey does, so the
/// numbers agree with `Symbol` lines).
struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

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
fn range(start0: usize, end0: usize) -> String {
    if start0 == end0 { (start0 + 1).to_string() } else { format!("{}-{}", start0 + 1, end0 + 1) }
}

/// `s` cut to at most `max` chars.
fn cut(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// A NAME split on `::`, then each piece on `.`; empty segments dropped.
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
        greps: usize,
        /// `file()` answers with at most this many symbols (the snapshot keeps them all).
        file_cap: Option<usize>,
        /// `text()` answers `None` for these paths.
        no_text: Vec<String>,
    }

    fn mem(files: &[(&str, &str)]) -> Mem {
        Mem {
            root: PathBuf::from("/mem"),
            files: files.iter().map(|(p, t)| (p.to_string(), Arc::from(*t))).collect(),
            snap: None,
            greps: 0,
            file_cap: None,
            no_text: Vec::new(),
        }
    }

    impl Mem {
        fn parsed(&self, rel: &str) -> Option<Arc<FileSymbols>> {
            let text = self.files.get(rel)?;
            if !indexable(Path::new(rel)) {
                return None;
            }
            let def = syntax::detect(Path::new(rel))?;
            let mut parser = tree_sitter::Parser::new();
            let (symbols, refs) = extract_text_all(def, &mut parser, text);
            Some(Arc::new(FileSymbols { mtime: None, size: text.len() as u64, symbols, refs, imports: vec![] }))
        }
    }

    impl Source for Mem {
        fn root(&self) -> &Path {
            &self.root
        }

        fn text(&mut self, rel: &str) -> Option<Arc<str>> {
            if self.no_text.iter().any(|p| p == rel) {
                return None;
            }
            self.files.get(rel).cloned()
        }

        fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
            let mut fs = self.parsed(rel)?;
            if let (Some(cap), Some(f)) = (self.file_cap, Arc::get_mut(&mut fs)) {
                f.symbols.truncate(cap);
            }
            Some(fs)
        }

        fn index(&mut self) -> &IndexSnapshot {
            if self.snap.is_none() {
                let rels: Vec<String> = self.files.keys().cloned().collect();
                let mut files = Vec::new();
                for rel in rels {
                    if let Some(fs) = self.parsed(&rel) {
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
            self.greps += 1;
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
        assert_eq!(section("defs  Foo ", &mut mem(&[])), Ok(s("# defs Foo (0)\nnone\n")));
    }

    #[test]
    fn section_usage_errors() {
        assert_eq!(section("zap", &mut mem(&[])), Err(s("unknown verb: zap")));
        assert_eq!(section(" ", &mut mem(&[])), Err(s("empty request")));
    }

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    fn row(range: &str, depth: usize, sig: &str) -> String {
        format!("{:<8} {}{}", range, "  ".repeat(depth), sig)
    }

    fn ask(line: &str, files: &[(&str, &str)]) -> String {
        section(line, &mut mem(files)).unwrap()
    }

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    const NEST: &str =
        "struct S;\nimpl S {\n    fn a(&self) {}\n    fn b(&self) {\n    }\n}\nmod m {\n    pub fn inner() {}\n}\nconst X: u32 = 1;\n";

    #[cfg(feature = "lang-rust")]
    #[test]
    fn outline_nests_with_two_space_indent() {
        let want = [
            "# outline a.rs (10 lines, 7 symbols)".to_string(),
            row("1", 0, "struct S;"),
            row("2-6", 0, "impl S {"),
            row("3", 1, "fn a(&self) {}"),
            row("4-5", 1, "fn b(&self) {"),
            row("7-9", 0, "mod m {"),
            row("8", 1, "pub fn inner() {}"),
            row("10", 0, "const X: u32 = 1;"),
        ];
        assert_eq!(ask("outline a.rs", &[("a.rs", NEST)]), want.join("\n") + "\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn outline_name_shows_one_subtree() {
        let want = ["# outline a.rs m (10 lines, 2 symbols)".to_string(), row("7-9", 0, "mod m {"), row("8", 1, "pub fn inner() {}")];
        assert_eq!(ask("outline a.rs m", &[("a.rs", NEST)]), want.join("\n") + "\n");
        assert!(ask("outline a.rs S", &[("a.rs", NEST)]).contains("2-6"));
        assert_eq!(ask("outline a.rs nope", &[("a.rs", NEST)]), "# outline a.rs nope (10 lines, 0 symbols)\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn outline_of_empty_symbols_is_none() {
        assert_eq!(ask("outline a.rs", &[("a.rs", "// nothing\n")]), "# outline a.rs (1 lines, 0 symbols)\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn outline_over_cap_hides_deeper_levels() {
        let mut t = String::from("impl T {\n");
        for i in 0..400 {
            t.push_str(&format!("    fn m{i}(&self) {{}}\n"));
        }
        t.push_str("}\n");
        let out = ask("outline a.rs", &[("a.rs", &t)]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "# outline a.rs (402 lines, 401 symbols)");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], row("1-402", 0, "impl T {"));
        assert_eq!(lines[2], "… depth > 0 hidden (400 symbols); outline a.rs NAME shows one subtree");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn outline_depth_zero_over_cap_cuts_rows() {
        let mut t = String::new();
        for i in 0..401 {
            t.push_str(&format!("fn f{i}() {{}}\n"));
        }
        let out = ask("outline a.rs", &[("a.rs", &t)]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1 + 400 + 1);
        assert_eq!(lines[1], row("1", 0, "fn f0() {}"));
        assert_eq!(lines[400], row("400", 0, "fn f399() {}"));
        assert_eq!(lines[401], "… 1 more");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_text_is_byte_exact_with_tabs() {
        let src = "fn f() {\n\tlet x = 1; \n}\n";
        assert_eq!(ask("body a.rs f", &[("a.rs", src)]), "# body a.rs f  a.rs:1-3\n1\tfn f() {\n2\t\tlet x = 1; \n3\t}\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_includes_doc_and_attribute_lines() {
        let src = "fn before() {}\n\n/// doc\n#[inline]\nfn f() {}\n";
        assert_eq!(ask("body a.rs f", &[("a.rs", src)]), "# body a.rs f  a.rs:3-5\n3\t/// doc\n4\t#[inline]\n5\tfn f() {}\n");
        // the blank line stops the walk
        assert!(!ask("body a.rs f", &[("a.rs", src)]).contains("before"));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_at_line_picks_innermost() {
        let files = [("a.rs", NEST)];
        assert_eq!(ask("body a.rs:3", &files), "# body a.rs:3  a.rs:3\n3\t    fn a(&self) {}\n");
        assert_eq!(ask("body a.rs:5", &files), "# body a.rs:5  a.rs:4-5\n4\t    fn b(&self) {\n5\t    }\n");
        assert_eq!(ask("body a.rs:0", &files), "# body a.rs:0\nnone\n");
        let out = "// c\nfn f() {}\n\n\nlet z = 1;\n";
        assert_eq!(ask("body a.rs:4", &[("a.rs", out)]), "# body a.rs:4\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_over_cap_ends_with_more_lines() {
        let mut t = String::from("fn big() {\n");
        for i in 0..448 {
            t.push_str(&format!("    let v{i} = {i};\n"));
        }
        t.push_str("}\n");
        let total = 450;
        let out = ask("body a.rs big", &[("a.rs", &t)]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], format!("# body a.rs big  a.rs:1-{total}"));
        assert_eq!(lines.len(), 1 + 400 + 1);
        assert_eq!(lines[400], "400\t    let v398 = 398;");
        assert_eq!(lines[401], format!("… {} more lines", total - 400));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_name_chains() {
        let src = "mod m {\n    struct Type;\n    impl Type {\n        fn method() {}\n    }\n}\n";
        let files = [("a.rs", src)];
        for name in ["Type::method", "Type.method", "m::Type::method", "m::method", "method"] {
            let out = ask(&format!("body a.rs {name}"), &files);
            assert_eq!(out, format!("# body a.rs {name}  a.rs:4\n4\t        fn method() {{}}\n"), "{name}");
        }
        assert_eq!(ask("body a.rs Nope::method", &files), "# body a.rs Nope::method\nnone\n");
        assert_eq!(ask("body a.rs method::Type", &files), "# body a.rs method::Type\nnone\n");
        assert_eq!(ask("body a.rs ::", &files), "# body a.rs ::\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_in_file_with_several_matches_lists_them() {
        let src = "fn f() {}\nfn f() {}\n";
        let want = "# body a.rs f\n2 definitions, pick one with body PATH:LINE\na.rs:1  fn f() {}\na.rs:2  fn f() {}\n";
        assert_eq!(ask("body a.rs f", &[("a.rs", src)]), want);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_name_unique_across_files() {
        let files = [("a.rs", "fn other() {}\n"), ("b.rs", "fn take() {\n    1;\n}\n")];
        assert_eq!(ask("body take", &files), "# body take  b.rs:1-3\n1\tfn take() {\n2\t    1;\n3\t}\n");
        assert_eq!(ask("body nope", &files), "# body nope\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn body_name_with_several_definitions_lists_them() {
        let files = [("a.rs", "fn run() {}\n"), ("b.rs", "struct App;\nimpl App {\n    fn run(&self) {}\n}\n")];
        let want = "# body run\n2 definitions, pick one with body PATH:LINE\na.rs:1  fn run() {}\nb.rs:3  fn run(&self) {}  (in App)\n";
        assert_eq!(ask("body run", &files), want);
        assert_eq!(ask("body App::run", &files), "# body App::run  b.rs:3\n3\t    fn run(&self) {}\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn defs_and_body_use_snapshot_symbols_when_file_differs() {
        let files = [("a.rs", "fn run() {}\n"), ("b.rs", "fn x() {}\nfn run() {}\n")];
        let mut m = mem(&files);
        m.file_cap = Some(1);
        let want = "# defs run (2)\na.rs:1  fn run() {}\nb.rs:2  fn run() {}\n";
        assert_eq!(section("defs run", &mut m).unwrap(), want);
        let want = "# body run\n2 definitions, pick one with body PATH:LINE\na.rs:1  fn run() {}\nb.rs:2  fn run() {}\n";
        assert_eq!(section("body run", &mut m).unwrap(), want);
        let one = [("b.rs", "fn x() {}\nfn run() {}\n")];
        let mut m = mem(&one);
        m.file_cap = Some(1);
        assert_eq!(section("body run", &mut m).unwrap(), "# body run  b.rs:2\n2\tfn run() {}\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn defs_keeps_row_when_text_is_gone() {
        let files = [("a.rs", "fn run() {}\n"), ("b.rs", "fn run() {}\n")];
        let mut m = mem(&files);
        m.no_text.push(s("a.rs"));
        assert_eq!(section("defs run", &mut m).unwrap(), "# defs run (2)\na.rs:1  \nb.rs:1  fn run() {}\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn defs_counts_struct_and_impl() {
        let files = [("b.rs", "struct App;\nimpl App {\n    fn run(&self) {}\n}\n")];
        assert_eq!(ask("defs App", &files), "# defs App (2)\nb.rs:1  struct App;\nb.rs:2-4  impl App {\n");
        assert_eq!(ask("defs Nope", &files), "# defs Nope (0)\nnone\n");
        assert_eq!(ask("defs App::run", &files), "# defs App::run (1)\nb.rs:3  fn run(&self) {}  (in App)\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn refs_group_by_file_in_path_order() {
        let files = [("b.rs", "run!();\n"), ("a.rs", "fn caller() {\n    run();\n    run(); run();\n}\n")];
        let want = "# refs run (3)\na.rs\n  2  caller  run();\n  3  caller  run(); run();\nb.rs\n  1  -  run!();\n";
        assert_eq!(ask("refs run", &files), want);
        assert_eq!(ask("refs nope", &files), "# refs nope (0)\nnone\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn defs_over_cap_cut_line() {
        let module = |i: usize| format!("mod m{i} {{ fn f() {{}} }}\n");
        let spans = [("a.rs", 20), ("b.rs", 20), ("c.rs", 12)];
        let texts: Vec<(&str, String)> = spans.iter().map(|&(p, n)| (p, (0..n).map(module).collect::<String>())).collect();
        let files: Vec<(&str, &str)> = texts.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let mut want = vec!["# defs f (52)".to_string()];
        let all: Vec<String> =
            spans.iter().flat_map(|&(p, n)| (0..n).map(move |i| format!("{p}:{}  mod m{i} {{ fn f() {{}} }}  (in m{i})", i + 1))).collect();
        // the fn row sits on the same line as its mod; both rows share the text
        assert_eq!(all.len(), 52);
        want.extend(all.into_iter().take(50));
        want.push("… 2 more in 1 file".to_string());
        assert_eq!(ask("defs f", &files), want.join("\n") + "\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn refs_over_cap_cut_line() {
        let mut t = String::from("fn c() {\n");
        for _ in 0..101 {
            t.push_str("    g();\n");
        }
        t.push_str("}\n");
        let mut want = vec!["# refs g (101)".to_string(), "a.rs".to_string()];
        want.extend((0..100).map(|i| format!("  {}  c  g();", i + 2)));
        want.push("… 1 more in 1 file".to_string());
        assert_eq!(ask("refs g", &[("a.rs", &t)]), want.join("\n") + "\n");
    }

    #[test]
    fn grep_two_matches_on_one_line_is_one_row() {
        assert_eq!(ask("grep ab", &[("a.txt", "ab ab\nzz\n")]), "# grep ab (1 hit, 1 file)\na.txt\n  1  -  ab ab\n");
        assert_eq!(ask("grep nope", &[("a.txt", "x\n")]), "# grep nope (0 hits, 0 files)\nnone\n");
    }

    #[test]
    fn grep_plural_header_and_path_order() {
        let files = [("b.txt", "k\n"), ("a.txt", "x\nk\n")];
        assert_eq!(ask("grep k", &files), "# grep k (2 hits, 2 files)\na.txt\n  2  -  k\nb.txt\n  1  -  k\n");
    }

    #[test]
    fn grep_scope_sees_only_its_directory() {
        let files = [("src/a.txt", "k\n"), ("doc/b.txt", "k\n")];
        assert_eq!(ask("grep src k", &files), "# grep src k (1 hit, 1 file)\nsrc/a.txt\n  1  -  k\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn grep_names_innermost_symbol() {
        let files = [("a.rs", "struct S;\nimpl S {\n    fn a(&self) { k(); }\n}\nlet k = 1;\n"), ("b.txt", "k\n")];
        let want = "# grep k (3 hits, 2 files)\na.rs\n  3  a  fn a(&self) { k(); }\n  5  -  let k = 1;\nb.txt\n  1  -  k\n";
        assert_eq!(ask("grep k", &files), want);
    }

    #[test]
    fn grep_over_cap_cut_line() {
        let a = "x\n".repeat(60);
        let b = "x\n".repeat(41);
        let out = ask("grep x", &[("a.txt", &a), ("b.txt", &b)]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "# grep x (101 hits, 2 files)");
        assert_eq!(lines.len(), 1 + 2 + 100 + 1);
        assert_eq!(lines[1], "a.txt");
        assert_eq!(lines[62], "b.txt");
        assert_eq!(lines[102], "  40  -  x");
        assert_eq!(lines[103], "… 1 more in 1 file");
    }

    #[test]
    fn grep_invalid_regex_skips_the_source() {
        let mut m = mem(&[("a.txt", "(\n")]);
        let out = section("grep (", &mut m).unwrap();
        assert!(out.starts_with("# grep (\ninvalid regex: "), "{out}");
        assert_eq!(out.lines().count(), 2);
        assert_eq!(m.greps, 0);
    }

    #[test]
    fn missing_and_unindexable_files() {
        assert_eq!(ask("outline x.rs", &[]), "# outline x.rs\nno such file: x.rs\n");
        assert_eq!(ask("body x.rs f", &[]), "# body x.rs f\nno such file: x.rs\n");
        assert_eq!(ask("outline a.txt", &[("a.txt", "hello\n")]), "# outline a.txt\nnot indexable: a.txt\n");
        assert_eq!(ask("body a.txt:1", &[("a.txt", "hello\n")]), "# body a.txt:1\nnot indexable: a.txt\n");
    }
}
