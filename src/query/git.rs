//! Git summaries for the `status` and `diff` requests, run synchronously through `git::cli`.

use std::path::Path;

use crate::git::cli::{args, git_blocking};

/// `status` entry rows shown before the rest is cut.
pub const STATUS_MAX_ROWS: usize = 200;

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
}
