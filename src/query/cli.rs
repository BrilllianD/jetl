//! `jetl --query`: the file-system [`Source`] and the argv/stdin driver.
//! Nothing here writes a file: the symbol cache is only read.

use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use serde::{Deserialize, Serialize};

use super::gates::{self, GateRun};
use super::{GrepHit, PathKind, Source, section};
use crate::editor::syntax;
use crate::files::find::{MAX_HITS, Query, Search, is_binary, search_text};
use crate::symbols::extract_text_all;
use crate::symbols::index::{FileSymbols, IndexSnapshot, SymbolIndex, indexable};

/// Files larger than this are not indexed in query mode (the TUI's limit is smaller).
pub const QUERY_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// The project on disk. Single-file requests parse the file alone; the project index is built
/// on the first request that needs it, warm from the cache file.
pub struct HeadlessSource {
    root: PathBuf,
    show_hidden: bool,
    show_ignored: bool,
    cache: Option<PathBuf>,
    parser: tree_sitter::Parser,
    parsed: HashMap<String, Option<Arc<FileSymbols>>>,
    snap: Option<IndexSnapshot>,
}

impl HeadlessSource {
    /// `root` must already be canonical; `cache` is `symbols::cache::file(cache_dir, &root)`.
    pub fn new(root: PathBuf, show_hidden: bool, show_ignored: bool, cache: Option<PathBuf>) -> Self {
        Self { root, show_hidden, show_ignored, cache, parser: tree_sitter::Parser::new(), parsed: HashMap::new(), snap: None }
    }

    /// The absolute path of `rel`, or `None` when it is absolute or climbs out with `..`.
    fn abs(&self, rel: &str) -> Option<PathBuf> {
        let p = Path::new(rel);
        if p.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
            return None;
        }
        Some(self.root.join(p))
    }
}

impl Source for HeadlessSource {
    fn root(&self) -> &Path {
        &self.root
    }

    fn text(&mut self, rel: &str) -> Option<Arc<str>> {
        let bytes = std::fs::read(self.abs(rel)?).ok()?;
        if is_binary(&bytes) {
            return None;
        }
        Some(Arc::from(String::from_utf8_lossy(&bytes).as_ref()))
    }

    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
        if !indexable(Path::new(rel)) {
            return None;
        }
        if let Some(hit) = self.parsed.get(rel) {
            return hit.clone();
        }
        let found = match self.snap.as_ref().and_then(|s| s.file(rel)) {
            Some(entry) => Some(Arc::new(entry.clone())),
            None => self.parse_alone(rel),
        };
        self.parsed.insert(rel.to_string(), found.clone());
        found
    }

    fn index(&mut self) -> &IndexSnapshot {
        if self.snap.is_none() {
            let files = crate::ui::palette::walk_files(&self.root, self.show_hidden, self.show_ignored);
            let mut idx = SymbolIndex::default();
            idx.set_files(&files);
            let mut job = idx.start(self.root.clone());
            if let Some(cache) = &self.cache {
                job = job.with_cache(cache.clone());
            }
            let job = job.with_max_file_bytes(QUERY_MAX_FILE_BYTES);
            let seq = job.seq;
            let mut batches = Vec::new();
            job.run(|b| batches.push(b));
            for b in batches {
                idx.on_batch(seq, b);
            }
            self.snap = Some(idx.snapshot());
            self.parsed.clear();
        }
        self.snap.as_ref().unwrap()
    }

    fn grep(&mut self, scope: Option<&str>, re: &regex::Regex) -> Vec<GrepHit> {
        let base = match scope {
            Some(s) => match self.abs(s) {
                Some(p) => p,
                None => return Vec::new(),
            },
            None => self.root.clone(),
        };
        let mut hits = Vec::new();
        if base.is_file() {
            if let Ok(bytes) = std::fs::read(&base) {
                hits = search_text(&base, &bytes, re, MAX_HITS);
            }
        } else {
            let search = Search {
                root: base,
                show_hidden: self.show_hidden,
                show_ignored: self.show_ignored,
                query: Query::Regex(re.clone()),
                seq: 1,
                cancel: Arc::new(AtomicU64::new(1)),
            };
            search.run(|b| hits.extend(b.hits));
        }
        hits.into_iter()
            .filter_map(|h| {
                let rel = h.path.strip_prefix(&self.root).ok()?;
                let rel = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                Some(GrepHit { rel, line: h.line })
            })
            .collect()
    }

    fn kind(&mut self, rel: &str) -> Option<PathKind> {
        let meta = std::fs::metadata(self.abs(rel)?).ok()?;
        if meta.is_dir() {
            Some(PathKind::Dir)
        } else if meta.is_file() {
            Some(PathKind::File)
        } else {
            None
        }
    }
}

impl HeadlessSource {
    /// Symbols of one file without the index: no size limit.
    pub(crate) fn parse_alone(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
        let text = self.text(rel)?;
        let def = syntax::detect(Path::new(rel))?;
        let (symbols, refs) = extract_text_all(def, &mut self.parser, &text);
        Some(Arc::new(FileSymbols { mtime: None, size: text.len() as u64, symbols, refs, imports: vec![] }))
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub show_hidden: bool,
    pub show_ignored: bool,
    pub cache_dir: Option<PathBuf>,
}

impl Settings {
    /// The config read `--query` does: file-tree flags and the cache directory.
    pub fn load() -> Settings {
        match crate::config::Paths::new() {
            Ok(paths) => Settings::from_paths(&paths),
            Err(_) => {
                let cfg = crate::config::Config::default();
                Settings { show_hidden: cfg.files.show_hidden, show_ignored: cfg.files.show_ignored, cache_dir: None }
            }
        }
    }

    /// The same read for known paths. The daemon calls it again when `config.toml` changes.
    pub fn from_paths(paths: &crate::config::Paths) -> Settings {
        let (cfg, problem) = crate::config::Config::load(paths);
        if let Some(m) = problem {
            eprintln!("jetl --query: config: {m}");
        }
        Settings { show_hidden: cfg.files.show_hidden, show_ignored: cfg.files.show_ignored, cache_dir: Some(paths.cache_dir.clone()) }
    }
}

/// The answer to a batch of request lines: stdout text, stderr text, exit code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub out: String,
    pub err: String,
    pub code: i32,
}

/// I/O work behind the routed requests; one impl per answer path.
pub trait Io {
    /// One gate chain run (or, in the daemon, the result of the run in progress).
    /// Err: the run produced no result (a panicked runner); answered as a usage-style error.
    fn gates(&mut self) -> Result<(GateRun, bool /* cached */), String>;
    /// The canonical project root; git runs here.
    fn root(&self) -> &Path;
    /// `Source::file(rel)` of this path's source (headless: parsed alone; daemon: live index, locked per call).
    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>>;
}

/// The `one` closure of every path: routed I/O verbs first, else the engine.
pub fn route(line: &str, io: &mut dyn Io, engine: impl FnOnce(&str) -> Result<String, String>) -> Result<String, String> {
    let mut tokens = line.split_ascii_whitespace();
    let first = tokens.next();
    let header = || format!("# {}", line.split_ascii_whitespace().collect::<Vec<_>>().join(" "));
    match first {
        Some("gates") => {
            if tokens.next().is_some() {
                return Err(format!("wrong argument count: {}", line.trim()));
            }
            let (run, cached) = io.gates()?;
            Ok(gates::render(&header(), &run, cached))
        }
        Some("status") => {
            if tokens.next().is_some() {
                return Err(format!("wrong argument count: {}", line.trim()));
            }
            Ok(super::git::status(&header(), io.root()))
        }
        Some("diff") => {
            let path = tokens.next();
            if tokens.next().is_some() {
                return Err(format!("wrong argument count: {}", line.trim()));
            }
            let root = io.root().to_path_buf();
            Ok(super::git::diff(&header(), &root, path, &mut |rel| io.file(rel)))
        }
        _ => engine(line),
    }
}

struct HeadlessIo<'a> {
    root: &'a Path,
    src: Option<HeadlessSource>,
}

impl Io for HeadlessIo<'_> {
    fn gates(&mut self) -> Result<(GateRun, bool), String> {
        Ok((gates::run(self.root, &gates::GateGroup::default()), false))
    }

    fn root(&self) -> &Path {
        self.root
    }

    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
        self.src.get_or_insert_with(|| HeadlessSource::new(self.root.to_path_buf(), false, false, None)).file(rel)
    }
}

/// Sections joined by one blank line; each Err adds `jetl --query: <msg>\n` to `err`, code 2.
pub fn answer_lines(lines: &[String], mut one: impl FnMut(&str) -> Result<String, String>) -> Reply {
    let mut reply = Reply { out: String::new(), err: String::new(), code: 0 };
    let mut first = true;
    for line in lines {
        match one(line) {
            Ok(s) => {
                if !first {
                    reply.out.push('\n');
                }
                first = false;
                reply.out.push_str(&s);
            }
            Err(m) => {
                reply.err.push_str(&format!("jetl --query: {m}\n"));
                reply.code = 2;
            }
        }
    }
    reply
}

/// `None`: the git work tree of the cwd, else the cwd. Then canonicalised.
pub fn resolve_root(dir: Option<&Path>) -> Result<PathBuf, String> {
    let root = match dir {
        Some(d) => d.to_path_buf(),
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            git2::Repository::discover(&cwd).ok().and_then(|r| r.workdir().map(Path::to_path_buf)).unwrap_or(cwd)
        }
    };
    std::fs::canonicalize(&root).map_err(|e| format!("cannot open {}: {e}", root.display()))
}

/// Runs the requests of `args` (after `--query`) and returns the exit code: 0, or 2 on a usage
/// error. Reads stdin when there are no request arguments.
pub fn run(args: &[String]) -> i32 {
    let settings = Settings::load();
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let input: Option<&mut dyn BufRead> = if stdin_is_terminal() { None } else { Some(&mut lock) };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut err = std::io::stderr().lock();
    run_with(args, &settings, input, &mut out, &mut err, &mut answer)
}

fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

/// The headless answer: a fresh `HeadlessSource` for `root`.
pub fn headless(root: &Path, lines: &[String], settings: &Settings) -> Reply {
    let cache = settings.cache_dir.as_ref().map(|d| crate::symbols::cache::file(d, root));
    let mut src = HeadlessSource::new(root.to_path_buf(), settings.show_hidden, settings.show_ignored, cache);
    let mut io = HeadlessIo { root, src: None };
    answer_lines(lines, |l| route(l, &mut io, |l| section(l, &mut src)))
}

/// Daemon first (unless `JETL_NO_DAEMON=1` or no runtime dir), headless fallback.
#[cfg(unix)]
pub fn answer(root: &Path, lines: &[String], settings: &Settings) -> Reply {
    let rt = if std::env::var_os("JETL_NO_DAEMON").is_some_and(|v| v == "1") { None } else { crate::ipc::runtime_dir() };
    answer_via(rt.as_deref(), root, lines, settings, &mut |rt, r, l| crate::ipc::client::ask(rt, r, l))
}

#[cfg(not(unix))]
pub fn answer(root: &Path, lines: &[String], settings: &Settings) -> Reply {
    headless(root, lines, settings)
}

#[cfg(unix)]
type AskFn<'a> = dyn FnMut(&Path, &Path, &[String]) -> anyhow::Result<Reply> + 'a;

#[cfg(unix)]
fn answer_via(rt: Option<&Path>, root: &Path, lines: &[String], settings: &Settings, ask: &mut AskFn) -> Reply {
    if let Some(reply) = rt.and_then(|rt| ask(rt, root, lines).ok()) {
        return reply;
    }
    headless(root, lines, settings)
}

type AnswerFn<'a> = dyn FnMut(&Path, &[String], &Settings) -> Reply + 'a;

fn run_with(
    args: &[String],
    settings: &Settings,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    answer: &mut AnswerFn,
) -> i32 {
    let usage = |err: &mut dyn Write, m: &str| {
        let _ = writeln!(err, "jetl --query: {m}");
        2
    };
    let (dir, requests) = if args.first().is_some_and(|a| a == "--root") {
        let Some(dir) = args.get(1) else { return usage(err, "--root needs a directory") };
        (Some(Path::new(dir)), &args[2..])
    } else {
        (None, args)
    };
    let root = match resolve_root(dir) {
        Ok(r) => r,
        Err(m) => return usage(err, &m),
    };
    let lines: Vec<String> = if requests.is_empty() {
        match input {
            Some(r) => r.lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).collect(),
            None => Vec::new(),
        }
    } else {
        requests.to_vec()
    };
    if lines.is_empty() {
        return usage(err, "no requests (see jetl --help)");
    }
    let reply = answer(&root, &lines, settings);
    let _ = out.write_all(reply.out.as_bytes());
    let _ = err.write_all(reply.err.as_bytes());
    let _ = out.flush();
    reply.code
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    #[cfg_attr(not(feature = "lang-rust"), allow(unused_imports))]
    use crate::query::section;
    use crate::query::{PathKind, Source};
    #[cfg_attr(not(feature = "lang-rust"), allow(unused_imports))]
    use crate::symbols::Symbol;
    #[cfg_attr(not(feature = "lang-rust"), allow(unused_imports))]
    use crate::symbols::cache;
    use crate::symbols::index::FileSymbols;

    fn tmp(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-query-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn settings(dir: &Path) -> Settings {
        Settings { show_hidden: false, show_ignored: false, cache_dir: Some(dir.join("cache")) }
    }

    fn call(args: &[&str], st: &Settings, input: Option<&str>) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut cur = input.map(std::io::Cursor::new);
        let code = run_with(&args, st, cur.as_mut().map(|c| c as &mut dyn std::io::BufRead), &mut out, &mut err, &mut headless);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn gate_root(what: &str, file: Option<&str>) -> PathBuf {
        let root = tmp(what);
        if let Some(f) = file {
            std::fs::create_dir_all(root.join(".jetl")).unwrap();
            std::fs::write(root.join(".jetl/gates.toml"), f).unwrap();
        }
        root
    }

    #[test]
    fn gates_route_headless() {
        let file = "[[gate]]\nname = \"a\"\nrun = \"true\"\n[[gate]]\nname = \"b\"\nrun = \"echo boom; false\"\n[[gate]]\nname = \"c\"\nrun = \"true\"\n";
        let root = gate_root("gates-route", Some(file));
        let st = settings(&root);
        let r = headless(&root, &["gates".to_string()], &st);
        assert_eq!(r.code, 0);
        assert!(r.out.starts_with("# gates\nverdict: fail (ran)\n"), "{}", r.out);
        assert!(r.out.contains("\na pass "), "{}", r.out);
        assert!(r.out.contains("\nb fail "), "{}", r.out);
        assert!(r.out.contains("\nc skip\n"), "{}", r.out);
        assert!(r.out.contains("## b\nboom\n"), "{}", r.out);
        let r = headless(&root, &["gates x".to_string()], &st);
        assert_eq!(r.code, 2);
        assert_eq!(r.err, "jetl --query: wrong argument count: gates x\n");
        let bare = gate_root("gates-route-none", None);
        let r = headless(&bare, &["gates".to_string()], &settings(&bare));
        assert_eq!((r.code, r.out.as_str()), (0, "# gates\nno gate file: .jetl/gates.toml\n"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }

    struct CountIo(u32, PathBuf);

    impl Io for CountIo {
        fn gates(&mut self) -> Result<(GateRun, bool), String> {
            self.0 += 1;
            Ok((GateRun::NoFile, false))
        }

        fn root(&self) -> &Path {
            &self.1
        }

        fn file(&mut self, _rel: &str) -> Option<Arc<FileSymbols>> {
            None
        }
    }

    #[test]
    fn route_passes_engine_lines_through() {
        let mut io = CountIo(0, PathBuf::new());
        assert_eq!(route("outline a.rs", &mut io, |l| Ok(format!("engine {l}"))), Ok("engine outline a.rs".to_string()));
        assert_eq!(route("", &mut io, |_| Err("empty".to_string())), Err("empty".to_string()));
        assert_eq!(io.0, 0);
        let out = route("  gates  ", &mut io, |_| panic!("engine must not run")).unwrap();
        assert!(out.starts_with("# gates\n"), "{out}");
        assert_eq!(io.0, 1);
    }

    #[test]
    fn status_route_and_count() {
        let root = tmp("status-route");
        let r = headless(&root, &["status x".to_string()], &settings(&root));
        assert_eq!(r.code, 2);
        assert_eq!(r.err, "jetl --query: wrong argument count: status x\n");
        let mut io = CountIo(0, std::env::temp_dir().join("jetl-no-such-dir-status-route"));
        let out = route(" status ", &mut io, |_| panic!("engine must not run")).unwrap();
        assert!(out.starts_with("# status\n"), "{out}");
        assert_eq!(io.0, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn diff_route_arg_count() {
        let root = tmp("diff-route");
        let r = headless(&root, &["diff a b".to_string()], &settings(&root));
        assert_eq!((r.code, r.err.as_str()), (2, "jetl --query: wrong argument count: diff a b\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn answer_lines_joins_sections_and_collects_errors() {
        let lines: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let r = answer_lines(&lines, |l| match l {
            "a" => Ok("# a\nx\n".to_string()),
            "b" => Err("bad: y".to_string()),
            _ => Ok("# b\n".to_string()),
        });
        assert_eq!(r, Reply { out: "# a\nx\n\n# b\n".into(), err: "jetl --query: bad: y\n".into(), code: 2 });
        let ok = answer_lines(&lines, |l| Ok(format!("# {l}\n")));
        assert_eq!((ok.out.as_str(), ok.err.as_str(), ok.code), ("# a\n\n# b\n\n# c\n", "", 0));
    }

    fn fresh(root: &Path) -> HeadlessSource {
        HeadlessSource::new(root.to_path_buf(), false, false, None)
    }

    #[cfg(feature = "lang-rust")]
    fn two_sections(root: &Path) -> String {
        let mut src = fresh(root);
        let a = section("outline a.rs", &mut src).unwrap();
        let b = section("defs beta", &mut src).unwrap();
        format!("{a}\n{b}")
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn two_requests_two_sections_in_order() {
        let dir = tmp("two");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let (code, out, err) = call(&["--root", dir.to_str().unwrap(), "outline a.rs", "defs beta"], &settings(&dir), None);
        assert_eq!(code, 0);
        assert_eq!(err, "");
        assert_eq!(out, two_sections(&dir));
        assert!(out.contains("\n\n# defs beta"), "{out}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn cache_file_is_read_and_left_byte_identical() {
        let dir = tmp("cache");
        let a = dir.join("a.rs");
        std::fs::write(&a, "fn alpha() {}\n").unwrap();
        let meta = std::fs::metadata(&a).unwrap();
        let sym = Symbol { name: "cached_only".into(), kind: "function", line: 0, col: 0, start_line: 0, end_line: 0, depth: 0 };
        let cache_dir = dir.join("cache");
        let file = cache::file(&cache_dir, &dir);
        let entry =
            FileSymbols { mtime: Some(meta.modified().unwrap()), size: meta.len(), symbols: vec![sym], refs: vec![], imports: vec![] };
        cache::save(&file, &dir, &[("a.rs".into(), entry)]).unwrap();
        let before = (std::fs::read(&file).unwrap(), std::fs::metadata(&file).unwrap().modified().unwrap());
        let (code, out, err) = call(&["--root", dir.to_str().unwrap(), "defs cached_only"], &settings(&dir), None);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.contains("\na.rs:1"), "{out}");
        let after = (std::fs::read(&file).unwrap(), std::fs::metadata(&file).unwrap().modified().unwrap());
        assert_eq!(before, after);
        assert_eq!(std::fs::read_dir(cache_dir.join("index")).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn unknown_verb_exits_2_and_prints_the_valid_section() {
        let dir = tmp("verb");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let (code, out, err) = call(&["--root", dir.to_str().unwrap(), "outline a.rs", "frobnicate x"], &settings(&dir), None);
        assert_eq!(code, 2);
        assert_eq!(err, "jetl --query: unknown verb: frobnicate x\n");
        assert_eq!(out, section("outline a.rs", &mut fresh(&dir)).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn stdin_lines_skip_blank_ones() {
        let dir = tmp("stdin");
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let (code, out, err) = call(&["--root", dir.to_str().unwrap()], &settings(&dir), Some("outline a.rs\n\n   \ndefs beta\n"));
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out, two_sections(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_requests_exits_2() {
        let dir = tmp("none");
        let root = dir.to_str().unwrap();
        for input in [None, Some("")] {
            let (code, out, err) = call(&["--root", root], &settings(&dir), input);
            assert_eq!((code, out.as_str()), (2, ""));
            assert_eq!(err, "jetl --query: no requests (see jetl --help)\n");
        }
        let (code, out, err) = call(&["--root"], &settings(&dir), None);
        assert_eq!((code, out.as_str()), (2, ""));
        assert_eq!(err, "jetl --query: --root needs a directory\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn big_file_is_indexed_in_query_mode() {
        let dir = tmp("big");
        let text = format!("fn big() {{}}\n{}\n", "/".repeat(crate::symbols::index::MAX_FILE_BYTES as usize));
        std::fs::write(dir.join("a.rs"), text).unwrap();
        let (code, out, err) = call(&["--root", dir.to_str().unwrap(), "defs big"], &settings(&dir), None);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(out.starts_with("# defs big (1)"), "{out}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn grep_scopes_and_unsafe_paths() {
        let dir = tmp("grep");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.txt"), "k\n").unwrap();
        std::fs::write(dir.join("b.txt"), "k\n").unwrap();
        let re = regex::Regex::new("k").unwrap();
        let mut src = fresh(&dir);
        let rels = |h: Vec<crate::query::GrepHit>| h.into_iter().map(|h| h.rel).collect::<Vec<_>>();
        assert_eq!(rels(src.grep(Some("src"), &re)), ["src/a.txt"]);
        assert_eq!(rels(src.grep(Some("src/a.txt"), &re)), ["src/a.txt"]);
        assert_eq!(rels(src.grep(None, &re)), ["b.txt", "src/a.txt"]);
        assert!(src.grep(Some("../x"), &re).is_empty());
        assert_eq!(src.kind(".."), None);
        assert_eq!(src.kind("/etc"), None);
        assert_eq!(src.text("../x"), None);
        assert_eq!(src.kind("src"), Some(PathKind::Dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn answer_via_falls_back_on_stale_socket() {
        let root = tmp("stale");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let rt = root.join("rt");
        crate::ipc::ensure_dir(&rt).unwrap();
        drop(std::os::unix::net::UnixListener::bind(crate::ipc::socket_path(&rt, &root, &crate::ipc::exe_path())).unwrap());
        let st = Settings { show_hidden: false, show_ignored: false, cache_dir: None };
        let lines = vec!["grep alpha".to_string()];
        let want = headless(&root, &lines, &st);
        let got = answer_via(Some(&rt), &root, &lines, &st, &mut |rt, r, l| {
            crate::ipc::client::ask_with(rt, r, l, "b", &mut || Err(std::io::Error::other("no spawn")))
        });
        assert_eq!(got, want);
        let got = answer_via(None, &root, &lines, &st, &mut |_, _, _| panic!("ask must not run"));
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(&root);
    }
}
