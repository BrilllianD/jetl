//! Git summaries for the `status` and `diff` requests, run synchronously through `git::cli`.

use std::path::Path;
use std::sync::Arc;

use crate::git::cli::{args, git_blocking};
use crate::symbols::enclosing;
use crate::symbols::index::FileSymbols;

/// `status` entry rows shown before the rest is cut.
pub const STATUS_MAX_ROWS: usize = 200;
/// `diff` rows (file and definition rows alike) shown before the rest is cut.
pub const DIFF_MAX_ROWS: usize = 200;

/// stdout of `git <argv>` in `root`; the error is the one line shown after `git: `.
fn run(root: &Path, argv: &[&str]) -> Result<Vec<u8>, String> {
    let out = git_blocking(root, &args(argv)).map_err(|e| e.to_string())?;
    if out.ok {
        return Ok(out.stdout);
    }
    let first = out.stderr.lines().map(str::trim).find(|l| !l.is_empty());
    Err(first.unwrap_or("git failed").to_string())
}

/// The `status` section: branch row, then porcelain rows capped at [`STATUS_MAX_ROWS`].
pub fn status(header: &str, root: &Path) -> String {
    let mut s = format!("{header}\n");
    let out = match run(root, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"]) {
        Ok(o) => o,
        Err(m) => {
            s.push_str(&format!("git: {m}\n"));
            return s;
        }
    };
    let (branch, entries) = parse_status(&out);
    if let Some(b) = branch {
        s.push_str(&b);
        s.push('\n');
    }
    for row in entries.iter().take(STATUS_MAX_ROWS) {
        s.push_str(row);
        s.push('\n');
    }
    if entries.len() > STATUS_MAX_ROWS {
        s.push_str(&format!("\u{2026} {} more\n", entries.len() - STATUS_MAX_ROWS));
    }
    s
}

/// All rows, uncapped: the branch row first (when the output has a head), then one per entry.
#[cfg(test)]
fn status_rows(out: &[u8]) -> Vec<String> {
    let (branch, entries) = parse_status(out);
    branch.into_iter().chain(entries).collect()
}

fn parse_status(out: &[u8]) -> (Option<String>, Vec<String>) {
    let text = String::from_utf8_lossy(out);
    let mut head: Option<String> = None;
    let mut ab: Option<(String, String)> = None;
    let mut entries = Vec::new();
    let mut records = text.split('\0');
    while let Some(rec) = records.next() {
        if let Some(h) = rec.strip_prefix("# branch.head ") {
            head = Some(if h == "(detached)" { "HEAD detached".to_string() } else { h.to_string() });
        } else if let Some(v) = rec.strip_prefix("# branch.ab ") {
            let mut it = v.split(' ');
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                ab = Some((a.trim_start_matches('+').to_string(), b.trim_start_matches('-').to_string()));
            }
        } else if rec.starts_with("# ") || rec.is_empty() {
            // other headers
        } else if let Some(rest) = rec.strip_prefix("? ") {
            entries.push(format!("?? {rest}"));
        } else if rec.starts_with("1 ") {
            let f: Vec<&str> = rec.splitn(9, ' ').collect();
            if f.len() == 9 {
                entries.push(format!("{} {}", xy(f[1]), f[8]));
            }
        } else if rec.starts_with("2 ") {
            let orig = records.next().unwrap_or("");
            let f: Vec<&str> = rec.splitn(10, ' ').collect();
            if f.len() == 10 {
                entries.push(format!("{} {orig} -> {}", xy(f[1]), f[9]));
            }
        } else if rec.starts_with("u ") {
            let f: Vec<&str> = rec.splitn(11, ' ').collect();
            if f.len() == 11 {
                entries.push(format!("{} {}", xy(f[1]), f[10]));
            }
        }
    }
    let branch = head.map(|h| match ab {
        Some((a, b)) => format!("branch {h} ahead {a} behind {b}"),
        None => format!("branch {h}"),
    });
    (branch, entries)
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Binary,
    Deleted,
}

/// One file of `git diff` output; hunks are `(a, b, c, d)` of `@@ -a,b +c,d @@`, omitted counts as 1.
#[derive(Debug, PartialEq, Eq)]
struct FileDiff {
    path: String,
    kind: Kind,
    hunks: Vec<(usize, usize, usize, usize)>,
}

type FileFn<'a> = &'a mut dyn FnMut(&str) -> Option<Arc<FileSymbols>>;

/// The `diff` section: worktree against HEAD, one row per file, then rows per innermost definition.
pub fn diff(header: &str, root: &Path, path: Option<&str>, file: FileFn) -> String {
    let mut s = format!("{header}\n");
    let mut argv = vec!["diff", "HEAD", "--no-color", "--no-ext-diff", "--unified=0", "--relative", "--src-prefix=a/", "--dst-prefix=b/"];
    if let Some(p) = path {
        argv.push("--");
        argv.push(p);
    }
    let out = match run(root, &argv) {
        Ok(o) => o,
        Err(m) => {
            s.push_str(&format!("git: {m}\n"));
            return s;
        }
    };
    let files = parse_diff(&String::from_utf8_lossy(&out));
    if files.is_empty() {
        s.push_str("none\n");
        return s;
    }
    for row in cap_rows(diff_rows(&files, file)) {
        s.push_str(&row);
        s.push('\n');
    }
    s
}

/// The first [`DIFF_MAX_ROWS`] rows, then `… K more in M files`; rows are `(file path, text)`.
fn cap_rows(rows: Vec<(String, String)>) -> Vec<String> {
    if rows.len() <= DIFF_MAX_ROWS {
        return rows.into_iter().map(|r| r.1).collect();
    }
    let mut files: Vec<&str> = Vec::new();
    for (p, _) in &rows[DIFF_MAX_ROWS..] {
        if !files.contains(&p.as_str()) {
            files.push(p);
        }
    }
    let n = files.len();
    let more = format!("\u{2026} {} more in {n} file{}", rows.len() - DIFF_MAX_ROWS, if n == 1 { "" } else { "s" });
    let mut out: Vec<String> = rows.into_iter().take(DIFF_MAX_ROWS).map(|r| r.1).collect();
    out.push(more);
    out
}

/// All rows, uncapped, each tagged with its file path. `file` is asked once per text file with hunks.
fn diff_rows(files: &[FileDiff], file: FileFn) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for f in files {
        let (a, d) = f.hunks.iter().fold((0, 0), |(a, d), h| (a + h.3, d + h.1));
        match f.kind {
            Kind::Deleted => {
                rows.push((f.path.clone(), format!("{} deleted", f.path)));
                continue;
            }
            Kind::Binary => {
                rows.push((f.path.clone(), format!("{} binary", f.path)));
                continue;
            }
            Kind::Text => rows.push((f.path.clone(), format!("{} +{a} -{d}", f.path))),
        }
        if f.hunks.is_empty() {
            continue;
        }
        let Some(fs) = file(&f.path) else { continue };
        let label = |line0: Option<usize>| match line0.and_then(|l| enclosing(&fs.symbols, l).last().copied()) {
            Some(sym) => format!("{}:{}", sym.name, sym.start_line + 1),
            None => "(top level)".to_string(),
        };
        let mut groups: Vec<(String, usize, usize)> = Vec::new();
        let mut bump = |l: String, da: usize, dd: usize| match groups.iter_mut().find(|g| g.0 == l) {
            Some(g) => {
                g.1 += da;
                g.2 += dd;
            }
            None => groups.push((l, da, dd)),
        };
        for &(_, b, c, d) in &f.hunks {
            for i in 0..d {
                bump(label(c.checked_sub(1).map(|c| c + i)), 1, 0);
            }
            bump(label(c.checked_sub(1)), 0, b);
        }
        for (l, a, d) in groups {
            if a > 0 || d > 0 {
                rows.push((f.path.clone(), format!("  {l} +{a} -{d}")));
            }
        }
    }
    rows
}

fn parse_diff(out: &str) -> Vec<FileDiff> {
    /// The block being read.
    #[derive(Default)]
    struct Cur {
        header_path: String,
        path: Option<String>,
        rename_to: Option<String>,
        deleted: bool,
        binary: bool,
        in_hunks: bool,
        hunks: Vec<(usize, usize, usize, usize)>,
    }
    impl Cur {
        fn done(self) -> FileDiff {
            let kind = if self.deleted {
                Kind::Deleted
            } else if self.binary {
                Kind::Binary
            } else {
                Kind::Text
            };
            let path = self.path.or(self.rename_to).unwrap_or(self.header_path);
            FileDiff { path, kind, hunks: self.hunks }
        }
    }
    let mut files = Vec::new();
    let mut cur: Option<Cur> = None;
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            files.extend(cur.take().map(Cur::done));
            cur = Some(Cur { header_path: header_name(rest), ..Cur::default() });
            continue;
        }
        let Some(c) = cur.as_mut() else { continue };
        if line.starts_with("@@ ") {
            c.in_hunks = true;
            c.hunks.extend(hunk(line));
        } else if c.in_hunks {
            // hunk body
        } else if let Some(p) = line.strip_prefix("+++ b/") {
            c.path = Some(p.trim_end_matches('\t').to_string());
        } else if line == "+++ /dev/null" || line.starts_with("deleted file mode ") {
            c.deleted = true;
        } else if let Some(p) = line.strip_prefix("--- a/") {
            if c.path.is_none() {
                c.path = Some(p.trim_end_matches('\t').to_string());
            }
        } else if let Some(p) = line.strip_prefix("rename to ") {
            c.rename_to = Some(p.to_string());
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            c.binary = true;
        }
    }
    files.extend(cur.map(Cur::done));
    files
}

/// The path out of `a/X b/X` (the part of a `diff --git` line after the prefix).
fn header_name(rest: &str) -> String {
    if rest.len() >= 4 && rest.len() & 1 == 0 {
        let n = (rest.len() - 4) / 2;
        if rest.get(..2) == Some("a/") && rest.get(2 + n..n + 5) == Some(" b/") {
            return rest[2..2 + n].to_string();
        }
    }
    match rest.find(" b/") {
        Some(i) => rest[..i].trim_start_matches("a/").to_string(),
        None => rest.to_string(),
    }
}

/// `@@ -a[,b] +c[,d] @@` as `(a, b, c, d)`.
fn hunk(line: &str) -> Option<(usize, usize, usize, usize)> {
    let mut it = line.strip_prefix("@@ ")?.split(' ');
    let range = |s: &str, sign: char| -> Option<(usize, usize)> {
        let s = s.strip_prefix(sign)?;
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (a, b) = range(it.next()?, '-')?;
    let (c, d) = range(it.next()?, '+')?;
    Some((a, b, c, d))
}

fn xy(s: &str) -> String {
    s.replace('.', " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::cli::test_git;

    pub(crate) fn temp_repo(what: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-qgit-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        dir
    }

    pub(crate) fn git(dir: &Path, a: &[&str]) {
        let out = test_git().args(a).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{a:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    pub(crate) fn commit_all(dir: &Path) {
        git(dir, &["add", "-A"]);
        git(dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "i"]);
    }

    #[test]
    fn status_rows_parse() {
        let sha = "1".repeat(40);
        let mut s = String::new();
        s.push_str(&format!("# branch.oid {sha}\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0"));
        s.push_str(&format!("1 .M N... 100644 100644 100644 {sha} {sha} src/a.rs\0"));
        s.push_str(&format!("2 R. N... 100644 100644 100644 {sha} {sha} R100 new.rs\0old.rs\0"));
        s.push_str("? dir/\0");
        assert_eq!(
            status_rows(s.as_bytes()),
            ["branch main ahead 2 behind 1", " M src/a.rs", "R  old.rs -> new.rs", "?? dir/"].map(String::from)
        );
        assert_eq!(status_rows(b"# branch.head main\0"), ["branch main".to_string()]);
        assert_eq!(status_rows(b"# branch.head (detached)\0"), ["branch HEAD detached".to_string()]);
        let u = format!("u UU N... 1 2 3 4 {sha} {sha} {sha} conflict.rs\0");
        assert_eq!(status_rows(u.as_bytes()), ["UU conflict.rs".to_string()]);
    }

    #[test]
    fn status_on_temp_repo() {
        let root = temp_repo("status");
        std::fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        commit_all(&root);
        std::fs::write(root.join("a.rs"), "fn a() { 1 }\n").unwrap();
        std::fs::write(root.join("b.rs"), "x\n").unwrap();
        assert_eq!(status("# status", &root), "# status\nbranch main\n M a.rs\n?? b.rs\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_cap() {
        let root = temp_repo("status-cap");
        for i in 0..205 {
            std::fs::write(root.join(format!("f{i:03}.txt")), "x\n").unwrap();
        }
        let out = status("# status", &root);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1 + 1 + 200 + 1, "{out}");
        assert_eq!(lines[1], "branch main");
        assert_eq!(lines[2], "?? f000.txt");
        assert_eq!(lines[202], "\u{2026} 5 more");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_outside_a_repo() {
        let dir = std::env::temp_dir().join(format!("jetl-qgit-norepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = status("# status", &dir);
        assert!(out.lines().nth(1).is_some_and(|l| l.starts_with("git: ")), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_status_like_headless() {
        use crate::ipc::server::tests::{exchange, opts, start};
        use crate::ipc::{Hello, PROTOCOL};
        use crate::query::cli::Settings;

        let root = temp_repo("daemon-status");
        std::fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
        commit_all(&root);
        std::fs::write(root.join("a.rs"), "fn a() { 1 }\n").unwrap();
        std::fs::write(root.join("b.rs"), "x\n").unwrap();
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let hello = Hello { hello: PROTOCOL, build: "b".into() };
        let got = tokio::task::spawn_blocking(move || exchange(&sock, hello, &[vec!["status".to_string()]]).1.remove(0)).await.unwrap();
        let st = Settings { show_hidden: false, show_ignored: false, cache_dir: None };
        let want = crate::query::cli::headless(&root, &["status".to_string()], &st);
        assert_eq!(got.code, 0);
        assert_eq!(got, want);
        assert!(got.out.contains(" M a.rs"), "{}", got.out);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn sym(name: &str, start: usize, end: usize) -> crate::symbols::Symbol {
        crate::symbols::Symbol { name: name.into(), kind: "function", line: start, col: 0, start_line: start, end_line: end, depth: 0 }
    }

    #[test]
    fn parse_diff_kinds() {
        let out = "\
diff --git a/src/m.rs b/src/m.rs
index 1..2 100644
--- a/src/m.rs
+++ b/src/m.rs
@@ -3 +3,2 @@ fn x
-old
+new
+new2
@@ -10,2 +11,0 @@
-gone
-gone2
diff --git a/old.rs b/old.rs
deleted file mode 100644
index 1..0
--- a/old.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-a
-b
diff --git a/img.png b/img.png
index 1..2 100644
Binary files a/img.png and b/img.png differ
diff --git a/x.rs b/y.rs
similarity index 100%
rename from x.rs
rename to y.rs
";
        let d = |path: &str, kind, hunks: &[(usize, usize, usize, usize)]| FileDiff { path: path.into(), kind, hunks: hunks.to_vec() };
        assert_eq!(
            parse_diff(out),
            [
                d("src/m.rs", Kind::Text, &[(3, 1, 3, 2), (10, 2, 11, 0)]),
                d("old.rs", Kind::Deleted, &[(1, 2, 0, 0)]),
                d("img.png", Kind::Binary, &[]),
                d("y.rs", Kind::Text, &[]),
            ]
        );
    }

    fn texts(rows: Vec<(String, String)>) -> Vec<String> {
        rows.into_iter().map(|r| r.1).collect()
    }

    #[test]
    fn diff_rows_group_by_definition() {
        let files = [FileDiff { path: "a.rs".into(), kind: Kind::Text, hunks: vec![(3, 1, 3, 2), (8, 0, 8, 1), (12, 2, 12, 0)] }];
        let fs =
            Arc::new(FileSymbols { mtime: None, size: 0, symbols: vec![sym("f", 2, 6), sym("g", 10, 14)], refs: vec![], imports: vec![] });
        let got = texts(diff_rows(&files, &mut |_| Some(fs.clone())));
        assert_eq!(got, ["a.rs +3 -3", "  f:3 +2 -1", "  (top level) +1 -0", "  g:11 +0 -2"].map(String::from));
        assert_eq!(texts(diff_rows(&files, &mut |_| None)), ["a.rs +3 -3".to_string()]);
    }

    #[test]
    fn diff_cap() {
        let files: Vec<FileDiff> =
            (0..250).map(|i| FileDiff { path: format!("f{i}.rs"), kind: Kind::Text, hunks: vec![(1, 1, 1, 1)] }).collect();
        let rows = cap_rows(diff_rows(&files, &mut |_| None));
        assert_eq!(rows.len(), 201);
        assert_eq!(rows[199], "f199.rs +1 -1");
        assert_eq!(rows[200], "\u{2026} 50 more in 50 files");
        let one = cap_rows((0..201).map(|_| ("a.rs".to_string(), "r".to_string())).collect());
        assert_eq!(one[200], "\u{2026} 1 more in 1 file");
    }

    fn diff_repo(what: &str) -> std::path::PathBuf {
        let root = temp_repo(what);
        std::fs::write(root.join("a.rs"), "fn one() {\n    1\n}\n\nfn two() {\n    2\n}\n").unwrap();
        commit_all(&root);
        std::fs::write(root.join("a.rs"), "fn one() {\n    1\n}\n\nfn two() {\n    3\n}\n// end\n").unwrap();
        root
    }

    #[test]
    fn diff_on_temp_repo() {
        use crate::query::Source;
        use crate::query::cli::HeadlessSource;
        let root = diff_repo("diff");
        let mut src = HeadlessSource::new(root.clone(), false, false, None);
        let mut f = |rel: &str| src.file(rel);
        let want = "# diff\na.rs +2 -1\n  two:5 +1 -1\n  (top level) +1 -0\n";
        assert_eq!(diff("# diff", &root, None, &mut f), want);
        assert_eq!(diff("# diff a.rs", &root, Some("a.rs"), &mut f), want.replace("# diff\n", "# diff a.rs\n"));
        commit_all(&root);
        assert_eq!(diff("# diff", &root, None, &mut f), "# diff\nnone\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_diff_like_headless() {
        use crate::ipc::server::tests::{exchange, opts, start};
        use crate::ipc::{Hello, PROTOCOL};
        use crate::query::cli::Settings;

        let root = diff_repo("daemon-diff");
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let hello = Hello { hello: PROTOCOL, build: "b".into() };
        let got = tokio::task::spawn_blocking(move || exchange(&sock, hello, &[vec!["diff".to_string()]]).1.remove(0)).await.unwrap();
        let st = Settings { show_hidden: false, show_ignored: false, cache_dir: None };
        let want = crate::query::cli::headless(&root, &["diff".to_string()], &st);
        assert_eq!(got.code, 0);
        assert_eq!(got, want);
        assert!(got.out.contains("  two:5 +1 -1"), "{}", got.out);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
