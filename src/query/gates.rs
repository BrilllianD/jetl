//! Reads `.jetl/gates.toml` and runs the gate chain (this module does I/O, unlike `src/query/mod.rs`).

use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

use serde::Deserialize;

use crate::config::theme::error_summary;
use crate::git::cli::{args, git_blocking};
use crate::util::proc::{GroupGuard, kill_group};
use crate::workspace::fnv1a64;

pub const GATE_FILE: &str = ".jetl/gates.toml";
pub const TAIL_LINES: usize = 80;
/// Verdicts the daemon remembers.
pub const CACHE_ENTRIES: usize = 8;
/// Untracked files above this size are keyed by size and mtime, not content.
pub const KEY_MAX_FILE_BYTES: u64 = 8 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Gate {
    pub name: String,
    pub run: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub name: String,
    pub status: Status,
    pub secs: Option<f64>,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateRun {
    NoFile,
    BadFile(String),
    Ran(Vec<Outcome>),
}

impl GateRun {
    pub fn passed(&self) -> bool {
        match self {
            GateRun::Ran(v) => v.iter().all(|o| o.status == Status::Pass),
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct GateFile {
    #[serde(default)]
    gate: Vec<Gate>,
}

pub fn load(root: &Path) -> Result<Option<Vec<Gate>>, String> {
    let text = match std::fs::read_to_string(root.join(GATE_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let file: GateFile = toml::from_str(&text).map_err(|e| error_summary(&e.to_string()))?;
    Ok(Some(file.gate))
}

#[derive(Debug, Default)]
struct GroupState {
    pid: Option<u32>,
    closed: bool,
}

/// The process group of the gate running now; `close` kills it and refuses later gates.
///
/// `default()` is the headless group: gates stay in the caller's process group (a terminal Ctrl-C reaches them)
/// and `close` has no group to kill. `own_session()` is the daemon's: each gate leads a session and group of its
/// own, which `close` can kill.
#[derive(Debug, Default)]
pub struct GateGroup {
    state: Mutex<GroupState>,
    own_session: bool,
}

impl GateGroup {
    pub fn own_session() -> Self {
        Self { state: Mutex::default(), own_session: true }
    }

    /// Marks the group closed and SIGKILLs the running gate's process group, if any.
    pub fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        if let Some(pid) = st.pid.take() {
            kill_group(pid);
        }
    }

    fn set_pid(&self, pid: Option<u32>) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pid = pid;
    }
}

pub fn run(root: &Path, group: &GateGroup) -> GateRun {
    match load(root) {
        Ok(None) => GateRun::NoFile,
        Err(msg) => GateRun::BadFile(msg),
        Ok(Some(gates)) => GateRun::Ran(run_gates(root, &gates, group)),
    }
}

pub fn run_gates(root: &Path, gates: &[Gate], group: &GateGroup) -> Vec<Outcome> {
    let mut failed = false;
    gates
        .iter()
        .map(|g| {
            if failed {
                return Outcome { name: g.name.clone(), status: Status::Skip, secs: None, output: String::new() };
            }
            let (ok, secs, output) = run_one(root, g, group);
            failed = !ok;
            let status = if ok { Status::Pass } else { Status::Fail };
            Outcome { name: g.name.clone(), status, secs: Some(secs), output }
        })
        .collect()
}

fn run_one(root: &Path, gate: &Gate, group: &GateGroup) -> (bool, f64, String) {
    let start = Instant::now();
    let go = || -> std::io::Result<(bool, String)> {
        let (mut reader, writer) = std::io::pipe()?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(&gate.run).current_dir(root).stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
        #[cfg(unix)]
        if group.own_session {
            use std::os::unix::process::CommandExt;
            // SAFETY: the closure only calls setsid, which is async-signal-safe; the gate leads its own
            // session and process group, so its pid is its group id.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        let mut st = group.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Ok((false, "gate not started: the daemon is shutting down".into()));
        }
        let spawned = cmd.spawn();
        // The command holds the pipe writers; without the drop `read_to_end` never sees EOF.
        drop(cmd);
        let mut child = spawned?;
        // Only a group the gate leads may be killed; without setsid the pid is not a group id.
        let leader = group.own_session.then(|| child.id());
        st.pid = leader;
        drop(st);
        let mut guard = GroupGuard::new(leader);
        let mut buf = Vec::new();
        let read = reader.read_to_end(&mut buf);
        // Closed before `wait`: a child still writing gets SIGPIPE instead of blocking forever.
        drop(reader);
        let status = child.wait();
        group.set_pid(None);
        if status.is_ok() {
            guard.disarm();
        }
        read?;
        let status = status?;
        Ok((status.success(), String::from_utf8_lossy(&buf).into_owned()))
    };
    match go() {
        Ok((ok, out)) => (ok, start.elapsed().as_secs_f64(), out),
        Err(e) => (false, start.elapsed().as_secs_f64(), format!("cannot run sh: {e}")),
    }
}

fn word(s: Status) -> &'static str {
    match s {
        Status::Pass => "pass",
        Status::Fail => "fail",
        Status::Skip => "skip",
    }
}

pub fn render(header: &str, run: &GateRun, cached: bool) -> String {
    let mut s = format!("{header}\n");
    match run {
        GateRun::NoFile => s.push_str(&format!("no gate file: {GATE_FILE}\n")),
        GateRun::BadFile(msg) => s.push_str(&format!("{GATE_FILE}: {msg}\n")),
        GateRun::Ran(v) => {
            let verdict = if run.passed() { "pass" } else { "fail" };
            let how = if cached { "cached" } else { "ran" };
            s.push_str(&format!("verdict: {verdict} ({how})\n"));
            for o in v {
                s.push_str(&format!("{} {}", o.name, word(o.status)));
                if let Some(secs) = o.secs {
                    s.push_str(&format!(" {secs:.1}s"));
                }
                s.push('\n');
            }
            for o in v.iter().filter(|o| o.status == Status::Fail) {
                s.push_str(&format!("## {}\n", o.name));
                let lines: Vec<&str> = o.output.trim_end_matches('\n').lines().collect();
                for l in &lines[lines.len().saturating_sub(TAIL_LINES)..] {
                    s.push_str(l);
                    s.push('\n');
                }
            }
        }
    }
    s
}

type StatusEntry = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Parse `git ls-files -s -z`: the paths of gitlink entries (mode 160000), sorted, one per path over conflict stages.
fn gitlinks(out: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    for rec in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        if rec.split(|b| *b == b' ').next() == Some(&b"160000"[..]) {
            paths.push(rec[tab + 1..].to_vec());
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Parse `git status --porcelain=v1 -z`: (XY, path, original path or empty), sorted by path.
fn status_entries(out: &[u8]) -> Vec<StatusEntry> {
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut entries = Vec::new();
    while let Some(f) = fields.next() {
        if f.len() < 4 {
            continue;
        }
        let xy = f[..2].to_vec();
        let orig = if matches!(xy[0], b'R' | b'C') || matches!(xy[1], b'R' | b'C') {
            fields.next().map(<[u8]>::to_vec).unwrap_or_default()
        } else {
            Vec::new()
        };
        entries.push((xy, f[3..].to_vec(), orig));
    }
    entries.sort_by(|a, b| a.1.cmp(&b.1));
    entries
}

/// Append a fingerprint of what `path` is and holds; never opens a non-regular file.
fn digest(path: &Path, buf: &mut Vec<u8>) -> std::io::Result<()> {
    use std::io::ErrorKind::NotFound;
    use std::os::unix::ffi::OsStrExt;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == NotFound => {
            buf.push(b'm');
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let ty = meta.file_type();
    if ty.is_dir() {
        buf.push(b'd');
    } else if ty.is_symlink() {
        buf.push(b'l');
        buf.extend_from_slice(std::fs::read_link(path)?.as_os_str().as_bytes());
        buf.push(0);
    } else if !ty.is_file() {
        buf.push(b'o');
    } else if meta.len() > KEY_MAX_FILE_BYTES {
        let nanos = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        buf.push(b's');
        buf.extend_from_slice(&meta.len().to_le_bytes());
        buf.extend_from_slice(&nanos.to_le_bytes());
    } else {
        match std::fs::read(path) {
            Ok(bytes) => {
                buf.push(b'f');
                buf.extend_from_slice(&fnv1a64(&bytes).to_le_bytes());
            }
            Err(e) if e.kind() == NotFound => buf.push(b'm'),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Deepest chain of nested repositories (or submodules) the key follows.
const NESTED_MAX_DEPTH: u8 = 4;

/// Fingerprint of the work tree for the result cache: HEAD, the gate file and the
/// content of every changed, staged and untracked (not ignored) file; a nested
/// repository or submodule is keyed by its own HEAD, status and content, and every
/// submodule in the index by whether it is checked out. `None`
/// when the tree cannot be keyed (not a git work tree, unreadable path, a
/// directory entry that is not a repository, a submodule directory that is not
/// checked out but holds files, nesting too deep): do not cache.
pub fn tree_key(root: &Path) -> Option<u64> {
    let mut buf = Vec::new();
    digest(&root.join(GATE_FILE), &mut buf).ok()?;
    buf.extend_from_slice(&repo_key(root, 0)?.to_le_bytes());
    Some(fnv1a64(&buf))
}

/// Git for the cache key: a repository's `core.fsmonitor` hook may lie about changes or run code of a nested repository.
fn key_git(dir: &Path, a: &[&str]) -> anyhow::Result<crate::git::cli::CliOutput> {
    git_blocking(dir, &args(&[&["-c", "core.fsmonitor=false"], a].concat()))
}

/// Key of one repository at `dir`: HEAD plus every status entry with its content;
/// a directory entry recurses into the nested repository it holds, and so does every checked-out gitlink of the index;
/// a gitlink directory with no `.git` that holds any entry gives `None`.
fn repo_key(dir: &Path, depth: u8) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let top = key_git(dir, &["rev-parse", "--show-toplevel"]).ok().filter(|o| o.ok)?;
    let top = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(top.stdout.strip_suffix(b"\n").unwrap_or(&top.stdout)));
    // a plain directory entry inside a repository reports the parent as toplevel and
    // would otherwise be keyed as the parent again, hiding its content
    if depth > 0 && std::fs::canonicalize(&top).ok()? != std::fs::canonicalize(dir).ok()? {
        return None;
    }
    let mut buf = Vec::new();
    let head = key_git(dir, &["rev-parse", "-q", "--verify", "HEAD"]).ok()?;
    if head.ok {
        buf.extend_from_slice(head.stdout.trim_ascii());
    } else {
        buf.extend_from_slice(b"unborn");
    }
    buf.push(b'\n');
    let status =
        key_git(dir, &["--no-optional-locks", "status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignore-submodules=none"])
            .ok()
            .filter(|o| o.ok)?;
    for (xy, path, orig) in status_entries(&status.stdout) {
        buf.extend_from_slice(&xy);
        buf.extend_from_slice(&path);
        buf.push(0);
        buf.extend_from_slice(&orig);
        buf.push(0);
        let full = top.join(std::ffi::OsStr::from_bytes(&path));
        if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            if depth + 1 > NESTED_MAX_DEPTH {
                return None;
            }
            buf.push(b'r');
            buf.extend_from_slice(&repo_key(&full, depth + 1)?.to_le_bytes());
            continue;
        }
        digest(&full, &mut buf).ok()?;
    }
    // status hides a submodule that is clean, deinitialised, or ignored by its parent's config: take every gitlink from the index
    let ls = key_git(&top, &["ls-files", "-s", "-z"]).ok().filter(|o| o.ok)?;
    for path in gitlinks(&ls.stdout) {
        let full = top.join(std::ffi::OsStr::from_bytes(&path));
        buf.push(b'g');
        buf.extend_from_slice(&path);
        buf.push(0);
        match std::fs::symlink_metadata(full.join(".git")) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // git status hides files in a gitlink directory with no .git, so the key cannot cover them
                match std::fs::read_dir(&full) {
                    Ok(mut entries) => {
                        if entries.next().is_some() {
                            return None;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                buf.push(b'0');
                continue;
            }
            // an unreadable checkout must not share the key of a deinitialised one
            Err(_) => return None,
        }
        if depth + 1 > NESTED_MAX_DEPTH {
            return None;
        }
        buf.push(b'1');
        buf.extend_from_slice(&repo_key(&full, depth + 1)?.to_le_bytes());
    }
    Some(fnv1a64(&buf))
}

/// The newest [`CACHE_ENTRIES`] passing verdicts, keyed by [`tree_key`]; FIFO by store time.
#[derive(Debug, Default)]
pub struct GateCache {
    entries: VecDeque<(u64, GateRun)>,
}

impl GateCache {
    pub fn new() -> GateCache {
        GateCache::default()
    }

    pub fn get(&self, key: u64) -> Option<&GateRun> {
        self.entries.iter().find(|(k, _)| *k == key).map(|(_, r)| r)
    }

    pub fn put(&mut self, key: u64, run: GateRun) {
        self.entries.retain(|(k, _)| *k != key);
        self.entries.push_back((key, run));
        while self.entries.len() > CACHE_ENTRIES {
            self.entries.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(what: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("jetl-gates-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(root: &Path, text: &str) {
        std::fs::create_dir_all(root.join(".jetl")).unwrap();
        std::fs::write(root.join(GATE_FILE), text).unwrap();
    }

    fn gate(name: &str, run: &str) -> Gate {
        Gate { name: name.into(), run: run.into() }
    }

    #[test]
    fn status_entries_parse_renames() {
        let e = status_entries(b"R  new\0old\0?? u\0 M m\0");
        assert_eq!(e.len(), 3);
        assert_eq!(e[0], (b" M".to_vec(), b"m".to_vec(), vec![]));
        assert_eq!(e[1], (b"R ".to_vec(), b"new".to_vec(), b"old".to_vec()));
        assert_eq!(e[2], (b"??".to_vec(), b"u".to_vec(), vec![]));
    }

    #[test]
    fn digest_marks_kinds() {
        let d = root("digest");
        let one = |p: &Path| {
            let mut b = Vec::new();
            digest(p, &mut b).unwrap();
            b
        };
        assert_eq!(one(&d.join("nope")), b"m");
        assert_eq!(one(&d), b"d");
        std::fs::write(d.join("a"), "x").unwrap();
        std::fs::write(d.join("b"), "x").unwrap();
        std::fs::write(d.join("c"), "y").unwrap();
        let a = one(&d.join("a"));
        assert_eq!((a[0], a.len()), (b'f', 9));
        assert_eq!(a, one(&d.join("b")));
        assert_ne!(a, one(&d.join("c")));
    }

    fn repo(what: &str) -> std::path::PathBuf {
        let d = root(what);
        let run = |a: &[&str]| {
            let out =
                crate::git::cli::test_git().arg("-C").arg(&d).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        std::fs::write(d.join("a.txt"), "1").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-qm", "one"]);
        d
    }

    #[test]
    fn tree_key_ignores_fsmonitor_hook() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo("fsmon");
        let marker = root("fsmon-mark").join("ran");
        let hook = root("fsmon-hook").join("hook");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\nprintf 'tok\\0'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = |a: &[&str]| {
            let out = crate::git::cli::test_git().arg("-C").arg(&d).args(a).output().unwrap();
            assert!(out.status.success(), "git {a:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["config", "core.fsmonitor", hook.to_str().unwrap()]);
        git(&["config", "core.fsmonitorHookVersion", "2"]);
        git(&["update-index", "--fsmonitor"]);
        git(&["status"]);
        let _ = std::fs::remove_file(&marker);
        let k1 = tree_key(&d);
        std::fs::write(d.join("a.txt"), "2").unwrap();
        let k2 = tree_key(&d);
        // catches: repo_key running git without -c core.fsmonitor=false
        assert!(!marker.exists(), "fsmonitor hook ran");
        assert!(k1.is_some() && k2.is_some());
        assert_ne!(k1, k2);
    }

    #[test]
    fn tree_key_outside_git_is_none() {
        let d = root("nogit");
        // a temp dir may sit inside a work tree on odd setups; GIT_CEILING_DIRECTORIES is not set here
        if crate::git::cli::git_blocking(&d, &args(&["rev-parse", "--show-toplevel"])).map(|o| o.ok).unwrap_or(false) {
            return;
        }
        assert_eq!(tree_key(&d), None);
    }

    #[test]
    fn tree_key_follows_content() {
        let d = repo("key");
        let k1 = tree_key(&d).unwrap();
        assert_eq!(tree_key(&d), Some(k1));
        std::fs::write(d.join("a.txt"), "2").unwrap();
        let k2 = tree_key(&d).unwrap();
        assert_ne!(k1, k2);
        std::fs::write(d.join("a.txt"), "3").unwrap();
        let k3 = tree_key(&d).unwrap();
        assert!(k3 != k1 && k3 != k2);
        std::fs::create_dir_all(d.join("b")).unwrap();
        std::fs::write(d.join("b/c.txt"), "u").unwrap();
        let k4 = tree_key(&d).unwrap();
        assert!(![k1, k2, k3].contains(&k4));
        write(&d, "[[gate]]\nname = \"x\"\nrun = \"true\"\n");
        let k5 = tree_key(&d).unwrap();
        assert!(![k1, k2, k3, k4].contains(&k5));
        std::fs::write(d.join("a.txt"), "1").unwrap();
        std::fs::remove_dir_all(d.join("b")).unwrap();
        std::fs::remove_dir_all(d.join(".jetl")).unwrap();
        assert_eq!(tree_key(&d), Some(k1));
    }

    #[test]
    fn tree_key_nested_repo_follows_content() {
        let d = repo("nested");
        let n = d.join("sub");
        std::fs::create_dir_all(&n).unwrap();
        let git = |args: &[&str]| {
            let out = crate::git::cli::test_git()
                .arg("-C")
                .arg(&n)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(n.join("f"), "x").unwrap();
        let k1 = tree_key(&d);
        assert!(k1.is_some());
        assert_eq!(tree_key(&d), k1);
        std::fs::write(n.join("f"), "y").unwrap();
        let k2 = tree_key(&d);
        assert!(k2.is_some());
        assert_ne!(k2, k1);
        std::fs::write(n.join("f"), "x").unwrap();
        assert_eq!(tree_key(&d), k1);
        git(&["add", "f"]);
        git(&["commit", "-qm", "one"]);
        let k3 = tree_key(&d);
        assert!(k3.is_some());
        git(&["commit", "--allow-empty", "-qm", "two"]);
        let k4 = tree_key(&d);
        assert!(k4.is_some());
        assert_ne!(k4, k3);
    }

    #[test]
    fn gitlinks_parses_ls_files() {
        let h = "1f054332c3b699d773cf116b15430c585063294f";
        let input = format!(
            "160000 {h} 0\tx\ty\0160000 {h} 0\tsub dir\0160000 {h} 0\tZ\0160000 {h} 3\tc\0100644 {h} 0\ta.txt\0160000 {h} 2\tc\0160001 {h} 0\tz\0160000 {h} 1\tc\0"
        );
        // catches: splitting the path at the last tab or the first space, matching the mode by prefix ("16"), skipping dedup of conflict stages, encounter-order dedup without sort, a case-insensitive sort
        assert_eq!(gitlinks(input.as_bytes()), vec![b"Z".to_vec(), b"c".to_vec(), b"sub dir".to_vec(), b"x\ty".to_vec()]);
    }

    fn git(dir: &Path, args: &[&str]) {
        let out =
            crate::git::cli::test_git().arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// Outer repo `d` holding submodule `sub` holding submodule `deep`, each with file `f` = "x"; both `.gitmodules` say `ignore = all`.
    fn submodule_tree(what: &str) -> std::path::PathBuf {
        let d = repo(what);
        let sub = d.join("sub");
        let deep = sub.join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        git(&deep, &["init", "-q"]);
        std::fs::write(deep.join("f"), "x").unwrap();
        git(&deep, &["add", "f"]);
        git(&deep, &["commit", "-qm", "one"]);
        git(&sub, &["init", "-q"]);
        std::fs::write(sub.join("f"), "x").unwrap();
        std::fs::write(sub.join(".gitmodules"), "[submodule \"deep\"]\n\tpath = deep\n\turl = ./deep\n\tignore = all\n").unwrap();
        git(&sub, &["add", "f", ".gitmodules", "deep"]);
        git(&sub, &["commit", "-qm", "one"]);
        std::fs::write(d.join(".gitmodules"), "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n").unwrap();
        git(&d, &["add", ".gitmodules", "sub"]);
        git(&d, &["commit", "-qm", "sub"]);
        d
    }

    #[test]
    fn tree_key_sees_hidden_grandchild_submodule() {
        let d = submodule_tree("hiddendeep");
        let k1 = tree_key(&d);
        assert!(k1.is_some());
        std::fs::write(d.join("sub/deep/f"), "y").unwrap();
        let k2 = tree_key(&d);
        // catches: gitlinks taken only from status entries (the child status hides deep under ignore = all)
        assert!(k2.is_some());
        assert_ne!(k2, k1);
        std::fs::write(d.join("sub/deep/f"), "x").unwrap();
        assert_eq!(tree_key(&d), k1);
    }

    #[test]
    fn tree_key_follows_submodule_checkout() {
        let d = submodule_tree("subcheckout");
        let k1 = tree_key(&d);
        assert!(k1.is_some());
        assert_eq!(tree_key(&d), k1);
        std::fs::write(d.join("sub/deep/f"), "y").unwrap();
        let k2 = tree_key(&d);
        assert!(k2.is_some());
        assert_ne!(k2, k1);
        std::fs::write(d.join("sub/deep/f"), "x").unwrap();
        assert_eq!(tree_key(&d), k1);
        git(&d, &["submodule", "absorbgitdirs"]);
        assert_eq!(tree_key(&d), k1);
        git(&d, &["submodule", "deinit", "-f", "sub"]);
        assert!(!d.join("sub/.git").exists());
        let k3 = tree_key(&d);
        // catches: gitlinks taken only from status entries; presence tested by is_dir
        assert!(k3.is_some());
        assert!(k3 != k1 && k3 != k2);
    }

    #[test]
    fn tree_key_in_repo_subdirectory_sees_hidden_submodule() {
        let d = submodule_tree("subdirroot");
        let proj = d.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("g"), "x").unwrap();
        git(&d, &["add", "proj"]);
        git(&d, &["commit", "-qm", "proj"]);
        let k1 = tree_key(&proj);
        assert!(k1.is_some());
        std::fs::write(d.join("sub/deep/f"), "y").unwrap();
        let k2 = tree_key(&proj);
        // catches: ls-files run in the project subdirectory instead of the toplevel (gitlinks outside it vanish)
        assert!(k2.is_some());
        assert_ne!(k2, k1);
    }

    #[test]
    fn tree_key_unreadable_submodule_checkout_is_none() {
        use std::os::unix::fs::PermissionsExt;
        let d = submodule_tree("subunreadable");
        assert!(tree_key(&d).is_some());
        let sub = d.join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::symlink_metadata(sub.join(".git")).is_ok();
        let k = tree_key(&d);
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        // catches: any error on the checkout probe encoded as an absent checkout
        // (skipped as vacuous when the process can still read the directory, e.g. root)
        if readable {
            return;
        }
        assert!(k.is_none());
    }

    #[test]
    fn tree_key_gitlink_dir_with_files_is_none() {
        let d = submodule_tree("gitlinkfiles");
        git(&d, &["submodule", "deinit", "-f", "sub"]);
        assert!(!d.join("sub/.git").exists());
        assert!(d.join("sub").is_dir());
        let k0 = tree_key(&d);
        assert!(k0.is_some());
        std::fs::write(d.join("sub/f"), "x").unwrap();
        assert_eq!(tree_key(&d), None);
        std::fs::remove_file(d.join("sub/f")).unwrap();
        assert_eq!(tree_key(&d), k0);
        std::fs::write(d.join("sub/.hidden"), "x").unwrap();
        assert_eq!(tree_key(&d), None);
        std::fs::remove_file(d.join("sub/.hidden")).unwrap();
        std::fs::remove_dir(d.join("sub")).unwrap();
        assert!(tree_key(&d).is_some());
        // catches: a gitlink dir with no .git keyed as absent whatever it holds (the None branch removed);
        // an empty deinitialised dir no longer cached; hidden entries skipped
    }

    #[test]
    fn tree_key_sees_submodule_with_ignore_config() {
        let d = repo("ignoresub");
        let n = d.join("sub");
        std::fs::create_dir_all(&n).unwrap();
        git(&n, &["init", "-q"]);
        std::fs::write(n.join("f"), "x").unwrap();
        git(&n, &["add", "f"]);
        git(&n, &["commit", "-qm", "one"]);
        std::fs::write(d.join(".gitmodules"), "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n").unwrap();
        git(&d, &["add", ".gitmodules", "sub"]);
        git(&d, &["commit", "-qm", "sub"]);
        let k1 = tree_key(&d);
        assert!(k1.is_some());
        std::fs::write(n.join("f"), "y").unwrap();
        let k2 = tree_key(&d);
        assert!(k2.is_some());
        assert_ne!(k2, k1);
    }

    #[test]
    fn tree_key_nested_repo_name_keeps_trailing_space() {
        let d = repo("spacesub");
        let n = d.join("sub ");
        std::fs::create_dir_all(&n).unwrap();
        let out = crate::git::cli::test_git().arg("-C").arg(&n).args(["init", "-q"]).output().unwrap();
        assert!(out.status.success());
        std::fs::write(n.join("f"), "x").unwrap();
        assert!(tree_key(&d).is_some());
    }

    #[test]
    fn tree_key_unborn_head_is_some() {
        let d = root("unborn");
        let out = crate::git::cli::test_git().arg("-C").arg(&d).args(["init", "-q"]).output().unwrap();
        assert!(out.status.success());
        std::fs::write(d.join("f"), "x").unwrap();
        assert!(tree_key(&d).is_some());
    }

    #[test]
    fn cache_keeps_eight_newest() {
        let mut c = GateCache::new();
        for k in 0..=8 {
            c.put(k, GateRun::NoFile);
        }
        assert!(c.get(0).is_none());
        assert!(c.get(1).is_some() && c.get(8).is_some());
        c.put(8, GateRun::BadFile("x".into()));
        assert_eq!(c.get(8), Some(&GateRun::BadFile("x".into())));
        assert_eq!(c.entries.len(), CACHE_ENTRIES);
    }

    #[test]
    fn load_missing_file_is_none() {
        let r = root("missing");
        assert_eq!(load(&r), Ok(None));
        assert_eq!(run(&r, &GateGroup::default()), GateRun::NoFile);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn load_bad_toml_is_err() {
        let r = root("bad");
        write(&r, "[[gate]]\nname = ");
        assert!(load(&r).is_err());
        assert!(matches!(run(&r, &GateGroup::default()), GateRun::BadFile(_)));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn load_reads_gates_in_order() {
        let r = root("order");
        write(&r, "[[gate]]\nname = \"a\"\nrun = \"true\"\n\n[[gate]]\nname = \"b\"\nrun = \"false\"\n");
        assert_eq!(load(&r), Ok(Some(vec![gate("a", "true"), gate("b", "false")])));
        let _ = std::fs::remove_dir_all(&r);
        let own = load(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap().unwrap();
        let names: Vec<&str> = own.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["fmt", "clippy", "test", "msrv", "lang-rust"]);
    }

    #[test]
    fn chain_stops_at_first_failure() {
        let r = root("chain");
        let out = run_gates(&r, &[gate("a", "true"), gate("b", "false"), gate("c", "touch marker")], &GateGroup::default());
        let st: Vec<Status> = out.iter().map(|o| o.status).collect();
        assert_eq!(st, [Status::Pass, Status::Fail, Status::Skip]);
        assert!(out[0].secs.is_some() && out[1].secs.is_some() && out[2].secs.is_none());
        assert!(!r.join("marker").exists());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn closed_group_starts_no_gate() {
        let r = root("closed");
        let g = GateGroup::default();
        g.close();
        let out = run_gates(&r, &[gate("a", "touch marker"), gate("b", "true")], &g);
        let st: Vec<Status> = out.iter().map(|o| o.status).collect();
        assert_eq!(st, [Status::Fail, Status::Skip]);
        assert_eq!(out[0].output, "gate not started: the daemon is shutting down");
        assert!(!r.join("marker").exists());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gate_leads_its_own_group() {
        let r = root("leader");
        let out = run_gates(&r, &[gate("g", "cut -d' ' -f1,5 /proc/$$/stat")], &GateGroup::own_session());
        assert_eq!(out[0].status, Status::Pass);
        let words: Vec<&str> = out[0].output.split_whitespace().collect();
        assert_eq!(words.len(), 2);
        assert_eq!(words[0], words[1]);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_group_keeps_the_callers_process_group() {
        let r = root("inherit");
        let out = run_gates(&r, &[gate("g", "cut -d' ' -f5 /proc/$$/stat")], &GateGroup::default());
        assert_eq!(out[0].status, Status::Pass);
        // SAFETY: getpgrp takes no arguments.
        let mine = unsafe { libc::getpgrp() };
        assert_eq!(out[0].output.trim(), mine.to_string());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn gate_runs_in_root_and_combines_output() {
        let r = root("combine");
        std::fs::write(r.join("here"), "").unwrap();
        let out = run_gates(&r, &[gate("g", "echo out; echo err >&2; test -f here")], &GateGroup::default());
        assert_eq!(out[0].status, Status::Pass);
        assert!(out[0].output.contains("out") && out[0].output.contains("err"));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn failing_output_keeps_last_80_lines() {
        let r = root("tail");
        let out = run_gates(&r, &[gate("g", "seq 1 100; exit 1")], &GateGroup::default());
        let text = render("# gates", &GateRun::Ran(out), false);
        assert!(text.contains("## g\n21\n"));
        assert!(text.contains("100\n"));
        assert!(!text.contains("\n20\n"));
        assert!(text.ends_with("100\n"));
        let _ = std::fs::remove_dir_all(&r);
    }

    fn outcome(name: &str, status: Status, secs: Option<f64>, output: &str) -> Outcome {
        Outcome { name: name.into(), status, secs, output: output.into() }
    }

    #[test]
    fn render_exact_text() {
        let run = GateRun::Ran(vec![
            outcome("a", Status::Pass, Some(1.26), ""),
            outcome("b", Status::Fail, Some(0.04), "x\ny\n"),
            outcome("c", Status::Skip, None, ""),
        ]);
        assert_eq!(render("# gates", &run, false), "# gates\nverdict: fail (ran)\na pass 1.3s\nb fail 0.0s\nc skip\n## b\nx\ny\n");
        assert!(render("# gates", &run, true).contains("verdict: fail (cached)\n"));
    }

    #[test]
    fn render_no_file_and_bad_file() {
        assert_eq!(render("# gates", &GateRun::NoFile, false), "# gates\nno gate file: .jetl/gates.toml\n");
        assert_eq!(render("# gates", &GateRun::BadFile("boom".into()), false), "# gates\n.jetl/gates.toml: boom\n");
        let empty = GateRun::Ran(vec![]);
        assert_eq!(render("# gates", &empty, false), "# gates\nverdict: pass (ran)\n");
        assert!(empty.passed());
        assert!(!GateRun::NoFile.passed() && !GateRun::BadFile(String::new()).passed());
    }
}
