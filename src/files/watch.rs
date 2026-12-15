//! Filesystem watcher: one debounced, recursive watch on the project root
//! (plus a linked worktree's git directory and the common git directory's
//! `HEAD`, `refs/` and `worktrees/`, which live outside it).
//! Each batch becomes an `AppMsg::FsChanged` tagged with the workspace
//! generation; the app refreshes the tree, git state and open buffers.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify_debouncer_full::notify::event::{AccessKind, AccessMode, EventKind, ModifyKind, RenameMode};
use notify_debouncer_full::notify::{Event, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use tokio::sync::mpsc::UnboundedSender;

use crate::event::AppMsg;

/// How long a burst of events is gathered (also the config watcher's).
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(150);

/// Keeps the watch alive; dropping it stops watching.
pub struct Watcher {
    _debouncer: Debouncer<RecommendedWatcher, RecommendedCache>,
}

impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Watcher")
    }
}

/// Changes of one batch, split by what they affect.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Files and directories of the working tree.
    pub paths: Vec<PathBuf>,
    /// HEAD, the index or refs changed.
    pub git: bool,
    /// Moves inside the root reported as one event (`old`, `new`).
    pub renames: Vec<(PathBuf, PathBuf)>,
    /// Per-path created/changed/deleted events under the root, for language
    /// servers' `workspace/didChangeWatchedFiles`.
    pub events: Vec<(PathBuf, FileChange)>,
}

/// What happened to a path, as language servers see it (LSP `FileChangeType`
/// 1, 2, 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChange {
    Created,
    Changed,
    Deleted,
}

/// Start watching `root`. Blocking: inotify adds a watch per directory, so
/// call it off the main thread.
pub fn start(root: &Path, generation: u64, tx: UnboundedSender<AppMsg>) -> anyhow::Result<Watcher> {
    let git_dirs = git_dirs(root);
    let (root_c, dirs_c) = (root.to_path_buf(), git_dirs.clone());
    let ignored = ignore_matcher(root);
    let mut debouncer = new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| match res {
        Ok(events) => {
            let changes = batch_changes(&root_c, &dirs_c, &ignored, events.iter().map(|e| &e.event));
            if !changes.paths.is_empty() || changes.git || !changes.renames.is_empty() {
                let _ = tx.send(AppMsg::FsChanged { generation, changes });
            }
        }
        Err(errors) => {
            for e in errors {
                tracing::warn!("watcher: {e}");
            }
        }
    })?;
    debouncer.watch(root, RecursiveMode::Recursive)?;
    // A linked worktree's HEAD and index live in the main repository, its
    // refs (yman's `refs/yman/local` included) and the other worktrees in
    // the common git directory.
    for (d, mode) in outside_watches(root, &git_dirs) {
        if let Err(e) = debouncer.watch(&d, mode) {
            tracing::warn!("watcher: cannot watch {}: {e}", d.display());
        }
    }
    Ok(Watcher { _debouncer: debouncer })
}

/// Watch the folders language servers registered that lie outside the
/// project root. Blocking, like [`start`]. A folder that cannot be watched
/// is logged and skipped; `Err` when none could be.
pub fn start_outside(dirs: &[(PathBuf, bool)], generation: u64, tx: UnboundedSender<AppMsg>) -> anyhow::Result<Watcher> {
    let mut debouncer = new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| match res {
        Ok(events) => {
            let events = events_of(
                None,
                &[],
                &HashSet::new(),
                events.iter().filter(|e| changes_content(&e.kind)).map(|e| (&e.kind, e.paths.as_slice())),
            );
            if !events.is_empty() {
                let _ = tx.send(AppMsg::LspWatched { generation, events });
            }
        }
        Err(errors) => {
            for e in errors {
                tracing::warn!("outside watcher: {e}");
            }
        }
    })?;
    let mut watched = 0;
    let mut last_err = None;
    for (dir, recursive) in dirs {
        let mode = if *recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        match debouncer.watch(dir, mode) {
            Ok(()) => watched += 1,
            Err(e) => {
                tracing::warn!("outside watcher: cannot watch {}: {e}", dir.display());
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) if watched == 0 => Err(e.into()),
        _ => Ok(Watcher { _debouncer: debouncer }),
    }
}

/// Watch the files of `files` (symlink targets outside the root) through
/// their parent folders, non-recursively, so a save by rename over a file
/// is seen too. Each batch sends `FsChanged` with only those exact paths.
/// Synchronous is fine: one watch per distinct folder, no tree walk. A
/// folder that cannot be watched is logged and skipped; `Err` when none could be.
/// Returns the watcher and the files whose folder is watched, in input order.
pub fn start_targets(files: &[PathBuf], generation: u64, tx: UnboundedSender<AppMsg>) -> anyhow::Result<(Watcher, Vec<PathBuf>)> {
    let wanted: HashSet<PathBuf> = files.iter().cloned().collect();
    let mut debouncer = new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| match res {
        Ok(events) => {
            let mut paths: Vec<PathBuf> = Vec::new();
            for p in events.iter().filter(|e| changes_content(&e.kind)).flat_map(|e| e.paths.iter()) {
                if wanted.contains(p) && !paths.contains(p) {
                    paths.push(p.clone());
                }
            }
            if !paths.is_empty() {
                let _ = tx.send(AppMsg::FsChanged { generation, changes: Changes { paths, ..Default::default() } });
            }
        }
        Err(errors) => {
            for e in errors {
                tracing::warn!("target watcher: {e}");
            }
        }
    })?;
    let mut dirs: Vec<&Path> = files.iter().filter_map(|f| f.parent()).collect();
    dirs.sort();
    dirs.dedup();
    let mut ok: Vec<&Path> = Vec::new();
    let mut last_err = None;
    for dir in dirs {
        match debouncer.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => ok.push(dir),
            Err(e) => {
                tracing::warn!("target watcher: cannot watch {}: {e}", dir.display());
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) if ok.is_empty() => Err(e.into()),
        _ => {
            let covered = files.iter().filter(|f| f.parent().is_some_and(|d| ok.contains(&d))).cloned().collect();
            Ok((Watcher { _debouncer: debouncer }, covered))
        }
    }
}

/// The root `.gitignore` and `.git/info/exclude` as one matcher.
fn ignore_matcher(root: &Path) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    // A missing file is not an error.
    let _ = b.add(root.join(".gitignore"));
    let _ = b.add(root.join(".git").join("info").join("exclude"));
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

/// One debounced batch to `Changes`. Paths under a directory `ignored`
/// matches are dropped before the classifiers run.
fn batch_changes<'a>(root: &Path, git_dirs: &[PathBuf], ignored: &Gitignore, events: impl Iterator<Item = &'a Event> + Clone) -> Changes {
    let content = || events.clone().filter(|e| changes_content(&e.kind));
    let mut verdict: HashMap<&Path, bool> = HashMap::new();
    let mut dropped: HashSet<&Path> = HashSet::new();
    for p in content().flat_map(|e| e.paths.iter()) {
        if !p.starts_with(root) || git_dirs.iter().any(|d| p.starts_with(d)) {
            continue;
        }
        // The matcher panics for a path outside its root; only a parent
        // strictly below the root is asked.
        let Some(parent) = p.parent().filter(|d| *d != root && d.starts_with(root)) else {
            continue;
        };
        let hit = *verdict.entry(parent).or_insert_with(|| ignored.matched_path_or_any_parents(parent, true).is_ignore());
        if hit {
            dropped.insert(p.as_path());
        }
    }
    let kept = || content().filter(|e| !e.paths.iter().any(|p| dropped.contains(p.as_path())));
    let mut changes = classify(root, git_dirs, content().flat_map(|e| e.paths.iter()).filter(|p| !dropped.contains(p.as_path())));
    changes.renames = renames_of(root, git_dirs, kept().map(|e| (&e.kind, e.paths.as_slice())));
    changes.events = events_of(Some(root), git_dirs, &dropped, content().map(|e| (&e.kind, e.paths.as_slice())));
    changes
}

/// The change one path of an event stands for; `i` is its index in the event.
fn change_of(kind: &EventKind, i: usize, path: &Path) -> FileChange {
    match kind {
        EventKind::Create(_) => FileChange::Created,
        EventKind::Remove(_) => FileChange::Deleted,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            if i == 0 {
                FileChange::Deleted
            } else {
                FileChange::Created
            }
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => FileChange::Deleted,
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => FileChange::Created,
        EventKind::Modify(ModifyKind::Name(_)) => {
            if path.symlink_metadata().is_ok() {
                FileChange::Created
            } else {
                FileChange::Deleted
            }
        }
        _ => FileChange::Changed,
    }
}

/// Per-path events of one batch, merged in arrival order. Under `Some(root)`
/// only paths inside it and outside `git_dirs` count; with `None` (the
/// outside watcher) paths with a `.git` component are dropped.
fn events_of<'a>(
    root: Option<&Path>,
    git_dirs: &[PathBuf],
    dropped: &HashSet<&Path>,
    events: impl Iterator<Item = (&'a EventKind, &'a [PathBuf])>,
) -> Vec<(PathBuf, FileChange)> {
    use FileChange::{Changed, Created, Deleted};
    let mut out: Vec<Option<(PathBuf, FileChange)>> = Vec::new();
    let mut slot: HashMap<PathBuf, usize> = HashMap::new();
    for (kind, paths) in events {
        for (i, p) in paths.iter().enumerate() {
            let keep = match root {
                Some(r) => p.starts_with(r) && !git_dirs.iter().any(|d| p.starts_with(d)),
                None => !p.components().any(|c| c.as_os_str() == ".git"),
            };
            if !keep || dropped.contains(p.as_path()) {
                continue;
            }
            let new = change_of(kind, i, p);
            match slot.get(p).copied() {
                None => {
                    slot.insert(p.clone(), out.len());
                    out.push(Some((p.clone(), new)));
                }
                Some(at) => {
                    let Some((_, old)) = out[at].as_ref() else { continue };
                    let merged = match (*old, new) {
                        (Created, Changed) => Some(Created),
                        (Created, Deleted) => None,
                        (Deleted, Created) | (Deleted, Changed) => Some(Changed),
                        (Changed, Created) => Some(Changed),
                        (_, k) => Some(k),
                    };
                    match merged {
                        Some(k) => out[at] = Some((p.clone(), k)),
                        None => {
                            out[at] = None;
                            slot.remove(p);
                        }
                    }
                }
            }
        }
    }
    out.into_iter().flatten().collect()
}

/// Whether an event can change what a file holds. inotify also reports
/// opens and reads, which jetl itself causes (git status, find in files,
/// the symbol index); reacting to them would loop.
pub(crate) fn changes_content(kind: &EventKind) -> bool {
    !matches!(kind, EventKind::Access(a) if *a != AccessKind::Close(AccessMode::Write))
}

/// Renames reported with both paths (`RenameMode::Both`), both inside
/// `root` and outside the git directories.
fn renames_of<'a>(
    root: &Path,
    git_dirs: &[PathBuf],
    events: impl Iterator<Item = (&'a EventKind, &'a [PathBuf])>,
) -> Vec<(PathBuf, PathBuf)> {
    let inside = |p: &PathBuf| p.starts_with(root) && !git_dirs.iter().any(|d| p.starts_with(d));
    events
        .filter(|(kind, _)| matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::Both))))
        .filter_map(|(_, paths)| match paths {
            [from, to] if inside(from) && inside(to) => Some((from.clone(), to.clone())),
            _ => None,
        })
        .collect()
}

/// The common git directory of a linked worktree's git dir, from its
/// `commondir` file (relative to `git_dir`, or absolute).
fn common_dir(git_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let rel = text.trim();
    if rel.is_empty() {
        return None;
    }
    let p = git_dir.join(rel);
    Some(std::fs::canonicalize(&p).unwrap_or(p))
}

/// The main worktree of a linked worktree `root`: the parent of its common
/// git dir, when that dir is named `.git`. `None` for a plain repository, a
/// bare common dir or a non-git root.
pub fn main_worktree(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(root.join(".git")).ok()?;
    let target = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let linked = std::fs::canonicalize(&target).unwrap_or(target);
    let common = common_dir(&linked)?;
    if common.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// What `start` watches besides the root: git dirs outside it
/// non-recursively, and a linked worktree's common `refs/` and
/// `worktrees/` recursively (never `objects/`).
fn outside_watches(root: &Path, git_dirs: &[PathBuf]) -> Vec<(PathBuf, RecursiveMode)> {
    let outside: Vec<&PathBuf> = git_dirs.iter().filter(|d| !d.starts_with(root)).collect();
    let mut recursive: Vec<PathBuf> = Vec::new();
    for d in &outside {
        if let Some(c) = common_dir(d) {
            for sub in [c.join("refs"), c.join("worktrees")] {
                if !recursive.contains(&sub) {
                    recursive.push(sub);
                }
            }
        }
    }
    let mut out: Vec<(PathBuf, RecursiveMode)> = outside
        .into_iter()
        .filter(|d| !recursive.iter().any(|r| d.starts_with(r)))
        .map(|d| (d.clone(), RecursiveMode::NonRecursive))
        .collect();
    out.extend(recursive.into_iter().map(|r| (r, RecursiveMode::Recursive)));
    out
}

/// Git directories whose changes mean a git refresh: `root/.git`, or for a
/// linked worktree the directory its `.git` file points to and the common git
/// directory named by that directory's `commondir`.
fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let dot = root.join(".git");
    let mut dirs = vec![dot.clone()];
    if let Ok(text) = std::fs::read_to_string(&dot)
        && let Some(target) = text.trim().strip_prefix("gitdir:")
    {
        let target = root.join(target.trim());
        let linked = std::fs::canonicalize(&target).unwrap_or(target);
        dirs.push(linked.clone());
        if let Some(common) = common_dir(&linked)
            && !dirs.contains(&common)
        {
            dirs.push(common);
        }
    }
    dirs
}

/// Split changed paths into working tree paths (deduplicated) and a git
/// flag. Inside a git directory only HEAD, the index, refs and the
/// worktree list count; objects, logs and lock files do not.
fn classify<'a>(root: &Path, git_dirs: &[PathBuf], paths: impl Iterator<Item = &'a PathBuf>) -> Changes {
    let mut out = Changes::default();
    let mut seen: HashSet<&Path> = HashSet::new();
    for p in paths {
        if let Some(rel) = git_dirs.iter().find_map(|d| p.strip_prefix(d).ok()) {
            let s = rel.to_string_lossy();
            let interesting = matches!(s.as_ref(), "HEAD" | "index" | "MERGE_HEAD" | "packed-refs" | "FETCH_HEAD")
                || s.starts_with("refs/")
                || s.starts_with("worktrees/");
            // yman's read-only commands rewrite its worktree index; counting
            // that would make every tracker load trigger the next. Its
            // mutations also move `refs/yman/local`, which does count.
            let yman_index = s == "worktrees/-yman/index";
            out.git |= interesting && !yman_index && !s.ends_with(".lock");
        } else if p.starts_with(root) && seen.insert(p.as_path()) {
            out.paths.push(p.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_metadata_is_filtered_and_paths_deduplicated() {
        let root = Path::new("/p");
        let dirs = [root.join(".git"), PathBuf::from("/main/.git/worktrees/p"), PathBuf::from("/main/.git")];
        let c = |v: &[&str]| {
            let paths: Vec<PathBuf> = v.iter().map(PathBuf::from).collect();
            classify(root, &dirs, paths.iter())
        };
        assert_eq!(c(&["/p/.git/objects/ab/cdef", "/p/.git/index.lock", "/p/.git/logs/HEAD"]), Changes::default());
        assert!(c(&["/p/.git/index"]).git);
        assert!(c(&["/p/.git/refs/heads/main"]).git);
        assert!(c(&["/main/.git/worktrees/p/HEAD"]).git, "linked worktree git dir");
        assert_eq!(c(&["/p/.git/worktrees/-yman/index", "/p/.git/worktrees/-yman/index.lock"]), Changes::default(), "yman reads");
        assert!(c(&["/p/.git/refs/yman/local"]).git, "yman writes");
        assert!(c(&["/p/.git/worktrees/-yman/HEAD"]).git);
        assert!(c(&["/main/.git/refs/yman/local"]).git, "common dir yman writes");
        assert!(c(&["/main/.git/worktrees/-yman/HEAD"]).git);
        assert!(c(&["/main/.git/packed-refs"]).git);
        assert_eq!(
            c(&["/main/.git/worktrees/-yman/index", "/main/.git/worktrees/-yman/index.lock"]),
            Changes::default(),
            "common dir yman reads"
        );
        assert_eq!(c(&["/main/.git/objects/ab/cdef", "/main/.git/logs/refs/heads/main"]), Changes::default());
        let both = c(&["/p/src/a.rs", "/p/src/a.rs", "/p/.git/HEAD", "/elsewhere/x"]);
        assert_eq!(both, Changes { paths: vec![PathBuf::from("/p/src/a.rs")], git: true, ..Default::default() });
    }

    #[tokio::test]
    async fn start_targets_reports_only_its_files() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("jetl-test-start-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (t, other) = (dir.join("t.txt"), dir.join("other.txt"));
        std::fs::write(&t, "0").unwrap();
        std::fs::write(&other, "0").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_w, watched) = start_targets(std::slice::from_ref(&t), 7, tx).unwrap();
        assert_eq!(watched, std::slice::from_ref(&t));
        let mut seen: Vec<Changes> = Vec::new();
        async fn until_t(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>, t: &Path, seen: &mut Vec<Changes>) {
            loop {
                match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                    Ok(Some(AppMsg::FsChanged { generation, changes })) => {
                        assert_eq!(generation, 7);
                        let hit = changes.paths.iter().any(|p| p == t);
                        seen.push(changes);
                        if hit {
                            return;
                        }
                    }
                    other => panic!("no batch naming {} in time: {:?}", t.display(), other.map(|m| m.is_some())),
                }
            }
        }
        // Wait until a whole debounce window passes with nothing new, so a late
        // batch of one phase cannot satisfy the next. A closed channel ends the wait too.
        async fn quiet(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>, seen: &mut Vec<Changes>) {
            while let Ok(Some(m)) = tokio::time::timeout(DEBOUNCE * 4, rx.recv()).await {
                if let AppMsg::FsChanged { changes, .. } = m {
                    seen.push(changes);
                }
            }
        }
        // Phase 1: a write to the target and to a file next to it.
        std::fs::write(&other, "1").unwrap();
        std::fs::write(&t, "1").unwrap();
        until_t(&mut rx, &t, &mut seen).await;
        quiet(&mut rx, &mut seen).await;
        // Phase 2: a save by rename over the target.
        let tmp = dir.join("t.tmp");
        std::fs::write(&tmp, "2").unwrap();
        std::fs::rename(&tmp, &t).unwrap();
        until_t(&mut rx, &t, &mut seen).await;
        quiet(&mut rx, &mut seen).await;
        // Phase 3: the renamed-in file is a new inode: a later in-place write is still
        // seen. Only its own batch can satisfy this wait (mutation: the write below
        // removed or never seen).
        std::fs::write(&t, "3").unwrap();
        until_t(&mut rx, &t, &mut seen).await;
        assert!(seen.iter().all(|c| !c.git && c.renames.is_empty() && c.events.is_empty()));
        assert!(seen.iter().all(|c| c.paths.iter().all(|p| *p == t)), "only the target is reported: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_targets_returns_only_the_watched_targets() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("jetl-test-start-targets-part-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = dir.join("t.txt");
        std::fs::write(&t, "0").unwrap();
        let gone = dir.join("missing").join("x.txt");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // Mutation caught: returning every requested file instead of the watched ones.
        let (_w, watched) = start_targets(&[gone.clone(), t.clone()], 1, tx.clone()).unwrap();
        assert_eq!(watched, [t]);
        assert!(start_targets(&[gone], 1, tx).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renames_need_both_paths_inside_the_root() {
        let root = Path::new("/p");
        let dirs = [root.join(".git")];
        let both = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let from = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        let v = |a: &[&str]| a.iter().map(PathBuf::from).collect::<Vec<_>>();
        let run = |kind: &EventKind, paths: &[PathBuf]| renames_of(root, &dirs, std::iter::once((kind, paths)));
        assert_eq!(run(&both, &v(&["/p/a.txt", "/p/b.txt"])), vec![(PathBuf::from("/p/a.txt"), PathBuf::from("/p/b.txt"))]);
        assert!(run(&from, &v(&["/p/a.txt"])).is_empty());
        assert!(run(&from, &v(&["/p/a.txt", "/p/b.txt"])).is_empty());
        assert!(run(&both, &v(&["/p/.git/x", "/p/b.txt"])).is_empty());
        assert!(run(&both, &v(&["/p/a.txt", "/elsewhere/b.txt"])).is_empty());
        assert!(run(&both, &v(&["/p/a.txt"])).is_empty());
    }

    #[test]
    fn event_kinds_are_classified() {
        use notify_debouncer_full::notify::event::{CreateKind, DataChange, RemoveKind};
        let p = Path::new("/nonexistent-jetl/x");
        let name = |m| EventKind::Modify(ModifyKind::Name(m));
        assert_eq!(change_of(&EventKind::Create(CreateKind::File), 0, p), FileChange::Created);
        assert_eq!(change_of(&EventKind::Remove(RemoveKind::File), 0, p), FileChange::Deleted);
        assert_eq!(change_of(&name(RenameMode::Both), 0, p), FileChange::Deleted);
        assert_eq!(change_of(&name(RenameMode::Both), 1, p), FileChange::Created);
        assert_eq!(change_of(&name(RenameMode::From), 0, p), FileChange::Deleted);
        assert_eq!(change_of(&name(RenameMode::To), 0, p), FileChange::Created);
        assert_eq!(change_of(&name(RenameMode::Any), 0, p), FileChange::Deleted, "missing path");
        assert_eq!(change_of(&name(RenameMode::Any), 0, Path::new("/")), FileChange::Created, "existing path");
        assert_eq!(change_of(&EventKind::Modify(ModifyKind::Data(DataChange::Any)), 0, p), FileChange::Changed);
        assert_eq!(change_of(&EventKind::Modify(ModifyKind::Any), 0, p), FileChange::Changed);
        assert_eq!(change_of(&EventKind::Access(AccessKind::Close(AccessMode::Write)), 0, p), FileChange::Changed);
        assert_eq!(change_of(&EventKind::Any, 0, p), FileChange::Changed);
        assert_eq!(change_of(&EventKind::Other, 0, p), FileChange::Changed);
    }

    #[test]
    fn events_merge_per_path() {
        use FileChange::{Changed, Created, Deleted};
        use notify_debouncer_full::notify::event::{CreateKind, RemoveKind};
        let create = EventKind::Create(CreateKind::File);
        let remove = EventKind::Remove(RemoveKind::File);
        let modify = EventKind::Modify(ModifyKind::Any);
        let root = Path::new("/p");
        let dirs = [root.join(".git")];
        let a = vec![PathBuf::from("/p/a")];
        let run = |root: Option<&Path>, seq: &[(&EventKind, &[PathBuf])]| events_of(root, &dirs, &HashSet::new(), seq.iter().copied());
        let one = |first: &EventKind, second: &EventKind| run(Some(root), &[(first, &a), (second, &a)]);
        let at = |k| vec![(PathBuf::from("/p/a"), k)];
        assert_eq!(run(Some(root), &[(&modify, &a)]), at(Changed));
        assert_eq!(one(&create, &modify), at(Created));
        assert_eq!(one(&create, &remove), vec![]);
        assert_eq!(one(&remove, &create), at(Changed));
        assert_eq!(one(&remove, &modify), at(Changed));
        assert_eq!(one(&modify, &remove), at(Deleted));
        assert_eq!(one(&modify, &create), at(Changed));
        assert_eq!(one(&create, &create), at(Created));
        assert_eq!(one(&remove, &remove), at(Deleted));
        // First-seen order of paths, filtering.
        let b = vec![PathBuf::from("/p/b")];
        let junk = vec![PathBuf::from("/p/.git/index"), PathBuf::from("/elsewhere/x")];
        let got = run(Some(root), &[(&modify, &b), (&modify, &junk), (&create, &a), (&modify, &b)]);
        assert_eq!(got, vec![(PathBuf::from("/p/b"), Changed), (PathBuf::from("/p/a"), Created)]);
        // Outside watcher: no root filter, .git paths dropped.
        let mixed = vec![PathBuf::from("/q/dep/.git/HEAD"), PathBuf::from("/q/dep/lib.rs")];
        assert_eq!(run(None, &[(&modify, &mixed)]), vec![(PathBuf::from("/q/dep/lib.rs"), Changed)]);
    }

    #[test]
    fn opens_and_reads_are_not_changes() {
        use notify_debouncer_full::notify::event::{CreateKind, ModifyKind};
        assert!(!changes_content(&EventKind::Access(AccessKind::Open(AccessMode::Any))));
        assert!(!changes_content(&EventKind::Access(AccessKind::Close(AccessMode::Read))));
        assert!(changes_content(&EventKind::Access(AccessKind::Close(AccessMode::Write))));
        assert!(changes_content(&EventKind::Modify(ModifyKind::Any)));
        assert!(changes_content(&EventKind::Create(CreateKind::File)));
    }

    #[tokio::test]
    async fn reports_a_write_and_a_git_change() {
        let dir = std::env::temp_dir().join(format!("jetl-test-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _w = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || start(&dir, 7, tx)
        })
        .await
        .unwrap()
        .unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        std::fs::write(dir.join(".git/refs/heads/main"), "0000").unwrap();
        let (mut paths, mut git) = (Vec::new(), false);
        while !(git && paths.contains(&dir.join("a.txt"))) {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(AppMsg::FsChanged { generation: 7, changes })) => {
                    paths.extend(changes.paths);
                    git |= changes.git;
                }
                other => panic!("expected FsChanged, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // FSEvents never reports `RenameMode::Both`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reports_a_rename_as_a_pair() {
        let dir = std::env::temp_dir().join(format!("jetl-test-watch-mv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _w = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || start(&dir, 7, tx)
        })
        .await
        .unwrap()
        .unwrap();
        std::fs::rename(dir.join("a.txt"), dir.join("b.txt")).unwrap();
        let want = (dir.join("a.txt"), dir.join("b.txt"));
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(AppMsg::FsChanged { changes, .. })) if changes.renames.contains(&want) => break,
                Ok(Some(_)) => {}
                other => panic!("expected the rename pair, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linked_worktree_git_dir_is_found() {
        let dir = std::env::temp_dir().join(format!("jetl-test-gitdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("main/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(dir.join("main/.git/refs")).unwrap();
        std::fs::create_dir_all(dir.join("wt")).unwrap();
        std::fs::write(dir.join("wt/.git"), format!("gitdir: {}\n", dir.join("main/.git/worktrees/wt").display())).unwrap();
        std::fs::write(dir.join("main/.git/worktrees/wt/commondir"), "../..\n").unwrap();
        let dirs = git_dirs(&dir.join("wt"));
        assert_eq!(dirs[1], std::fs::canonicalize(dir.join("main/.git/worktrees/wt")).unwrap());
        assert_eq!(dirs.len(), 3);
        assert_eq!(dirs[2], std::fs::canonicalize(dir.join("main/.git")).unwrap());
        assert_eq!(git_dirs(&dir.join("main")).len(), 1);
        let wt = std::fs::canonicalize(dir.join("wt")).unwrap();
        let common = dirs[2].clone();
        assert_eq!(
            outside_watches(&wt, &dirs),
            vec![
                (common.clone(), RecursiveMode::NonRecursive),
                (common.join("refs"), RecursiveMode::Recursive),
                (common.join("worktrees"), RecursiveMode::Recursive),
            ]
        );
        let main = std::fs::canonicalize(dir.join("main")).unwrap();
        assert!(outside_watches(&main, &git_dirs(&main)).is_empty());
        std::fs::remove_file(dir.join("main/.git/worktrees/wt/commondir")).unwrap();
        assert_eq!(git_dirs(&dir.join("wt")).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn main_worktree_of_a_linked_worktree() {
        let dir = std::env::temp_dir().join(format!("jetl-test-mainwt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("main/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(dir.join("wt")).unwrap();
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        let wt_git = format!("gitdir: {}\n", dir.join("main/.git/worktrees/wt").display());
        std::fs::write(dir.join("wt/.git"), &wt_git).unwrap();
        std::fs::write(dir.join("main/.git/worktrees/wt/commondir"), "../..\n").unwrap();
        assert_eq!(main_worktree(&dir.join("wt")), Some(std::fs::canonicalize(dir.join("main")).unwrap()));
        assert_eq!(main_worktree(&dir.join("main")), None);
        assert_eq!(main_worktree(&dir.join("plain")), None);
        std::fs::create_dir_all(dir.join("bare.git/worktrees/b")).unwrap();
        std::fs::write(dir.join("bare.git/worktrees/b/commondir"), "../..\n").unwrap();
        std::fs::write(dir.join("wt/.git"), format!("gitdir: {}\n", dir.join("bare.git/worktrees/b").display())).unwrap();
        assert_eq!(main_worktree(&dir.join("wt")), None);
        std::fs::write(dir.join("wt/.git"), &wt_git).unwrap();
        std::fs::remove_file(dir.join("main/.git/worktrees/wt/commondir")).unwrap();
        assert_eq!(main_worktree(&dir.join("wt")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reports_a_common_dir_change_from_a_linked_worktree() {
        let dir = std::env::temp_dir().join(format!("jetl-test-watch-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("main/.git/refs/yman")).unwrap();
        std::fs::create_dir_all(dir.join("main/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(dir.join("main/.git/worktrees/-yman")).unwrap();
        std::fs::create_dir_all(dir.join("wt")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let wt = dir.join("wt");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", dir.join("main/.git/worktrees/wt").display())).unwrap();
        std::fs::write(dir.join("main/.git/worktrees/wt/commondir"), "../..\n").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _w = tokio::task::spawn_blocking({
            let wt = wt.clone();
            move || start(&wt, 7, tx)
        })
        .await
        .unwrap()
        .unwrap();
        std::fs::write(dir.join("main/.git/worktrees/-yman/index"), "i").unwrap();
        std::fs::write(dir.join("main/.git/refs/yman/local"), "0000").unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(AppMsg::FsChanged { generation: 7, changes })) if changes.git => break,
                Ok(Some(_)) => {}
                other => panic!("expected a git FsChanged, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_directories_are_dropped_before_classification() {
        use notify_debouncer_full::notify::event::CreateKind;
        let root = std::env::temp_dir().join(format!("jetl-test-watch-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dirs = [root.join(".git")];
        let at = |rel: &str| root.join(rel);
        let events = [
            Event::new(EventKind::Create(CreateKind::File)).add_path(at("target/debug/a.o")),
            Event::new(EventKind::Create(CreateKind::Folder)).add_path(at("target")),
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(at("src/x.log")),
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(at("src/main.rs")),
            Event::new(EventKind::Modify(ModifyKind::Any)).add_path(at(".git/index")),
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both))).add_path(at("target/y")).add_path(at("src/y")),
        ];
        // No .gitignore: nothing is dropped.
        let none = batch_changes(&root, &dirs, &ignore_matcher(&root), events.iter());
        assert_eq!(none.paths.len(), 6, "{:?}", none.paths);
        assert_eq!(none.renames, vec![(at("target/y"), at("src/y"))]);
        std::fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        let got = batch_changes(&root, &dirs, &ignore_matcher(&root), events.iter());
        let want_paths = vec![at("target"), at("src/x.log"), at("src/main.rs"), at("src/y")];
        assert_eq!(
            got,
            Changes {
                events: vec![
                    (at("target"), FileChange::Created),
                    (at("src/x.log"), FileChange::Changed),
                    (at("src/main.rs"), FileChange::Changed),
                    (at("src/y"), FileChange::Created),
                ],
                paths: want_paths,
                git: true,
                renames: vec![],
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore]
    fn watch_cargo_build_batch_timing() {
        use notify_debouncer_full::notify::event::CreateKind;
        let root = std::env::temp_dir().join(format!("jetl-test-watch-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let mut events: Vec<Event> = (0..20_000)
            .map(|i| Event::new(EventKind::Create(CreateKind::File)).add_path(root.join(format!("target/debug/deps/f{i:05}.o"))))
            .collect();
        events.extend((0..10).map(|i| Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join(format!("src/s{i}.rs")))));
        let dirs = [root.join(".git")];
        let ignored = ignore_matcher(&root);
        let mut times = Vec::new();
        let mut last = Changes::default();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            last = batch_changes(&root, &dirs, &ignored, events.iter());
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        eprintln!("batch_changes: {:.1} ms (median of 5; runs {times:.1?})", times[2]);
        assert_eq!(last.paths.len(), 10);
        assert_eq!(last.events.len(), 10);
        let _ = std::fs::remove_dir_all(&root);
    }
}
