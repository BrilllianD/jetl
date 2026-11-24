//! Recently opened project roots, newest first, stored as JSON in
//! `paths.recent_projects_file()`. The app records its root at startup and
//! on every root switch, and lists the others in the Recent Projects palette,
//! where Shift+Delete forgets one.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::event::Level;

/// Entries kept in the file.
pub const MAX: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentProject {
    pub root: PathBuf,
    /// Unix time in seconds.
    pub last_opened: u64,
}

/// Serializes read-modify-write of the file between background tasks. The
/// value counts the file states handed out: each [`update`] and [`forget`]
/// bumps it while holding the guard, so a higher version saw a later state.
static FILE_LOCK: Mutex<u64> = Mutex::new(0);

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Move `root` to the front with time `at`, newest first, without
/// duplicates, at most [`MAX`] entries. An older `at` (a late task) sorts
/// behind newer entries.
pub fn touch(list: &mut Vec<RecentProject>, root: &Path, at: u64) {
    list.retain(|p| p.root != root);
    list.insert(0, RecentProject { root: root.to_path_buf(), last_opened: at });
    // Stable: on equal times the entry just touched stays first.
    list.sort_by_key(|p| std::cmp::Reverse(p.last_opened));
    list.truncate(MAX);
}

/// Read the file. A missing file is `Ok` and empty; anything else that cannot
/// be turned into a list (a read error, invalid UTF-8 or JSON) is `Err` with
/// the reason.
fn read(file: &Path) -> std::result::Result<Vec<RecentProject>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))
}

/// The saved list. A missing file is silent; an unreadable one is logged and
/// reads as empty. Never moves anything: [`update`] does that before it writes.
pub fn load(file: &Path) -> Vec<RecentProject> {
    read(file).unwrap_or_else(|reason| {
        tracing::warn!("recent projects {}: {reason}; ignoring", file.display());
        Vec::new()
    })
}

/// Write atomically through `util::fs::write_atomic`: a unique temp file,
/// fsync, rename, so two jetl instances never share a temp file. A file held by
/// `util::fs::hold` (unreadable and not movable aside) is not written: `Ok(())`.
pub fn save(file: &Path, list: &[RecentProject]) -> Result<()> {
    if crate::util::fs::held(file) {
        tracing::debug!("recent projects {}: held, not written", file.display());
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(list)?;
    if let Some(e) = crate::util::fs::write_atomic(file, &text).with_context(|| format!("write {}", file.display()))? {
        tracing::debug!("recent projects {}: permissions not copied: {e}", file.display());
    }
    Ok(())
}

/// Blocking: record `root` (when given) at time `at`, and return the roots
/// that still exist as directories, newest first, with the version taken
/// under the file lock: a reply with a higher version saw a later state of
/// the file. When `root` is given and the file is unreadable, it is first
/// renamed aside (`util::fs::move_aside`) so the write does not replace it;
/// the third value is the notice for the user then. When the move fails too,
/// the file is held (`util::fs::hold`): it is never written again in this
/// process, and later calls neither retry the move nor send a notice.
pub fn update(file: &Path, root: Option<&Path>, at: u64) -> (u64, Vec<PathBuf>, Option<(Level, String)>) {
    let mut guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *guard += 1;
    let version = *guard;
    let mut notice = None;
    let mut list = match read(file) {
        Ok(list) => list,
        Err(reason) => {
            if root.is_some() && crate::util::fs::held(file) {
                tracing::warn!("recent projects {}: {reason}; held, not moved aside", file.display());
            } else if root.is_some() {
                let n = match crate::util::fs::move_aside(file) {
                    Ok(aside) => (
                        Level::Warn,
                        format!(
                            "Recent projects file {} could not be read ({reason}); moved it to {} and started empty",
                            file.display(),
                            aside.display()
                        ),
                    ),
                    Err(e) => {
                        crate::util::fs::hold(file);
                        (
                            Level::Error,
                            format!(
                                "Recent projects file {} could not be read ({reason}) or moved aside ({e}); recent projects will not be saved until jetl restarts",
                                file.display()
                            ),
                        )
                    }
                };
                tracing::warn!("{}", n.1);
                notice = Some(n);
            } else {
                tracing::warn!("recent projects {}: {reason}; ignoring", file.display());
            }
            Vec::new()
        }
    };
    if let Some(root) = root {
        touch(&mut list, root, at);
        if let Err(e) = save(file, &list) {
            tracing::warn!("saving recent projects: {e:#}");
        }
    }
    (version, listed(list), notice)
}

/// Blocking: drop `root` from the file and return the roots that still
/// exist as directories, newest first, with the outcome of the write. A
/// root that is not in the file writes nothing; a failed write lists the
/// file as it was. The version is taken under the file lock, as in
/// [`update`], also when nothing is written.
pub fn forget(file: &Path, root: &Path) -> (u64, Vec<PathBuf>, Result<()>) {
    let mut guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *guard += 1;
    let version = *guard;
    let list = load(file);
    let kept: Vec<RecentProject> = list.iter().filter(|p| p.root != root).cloned().collect();
    if kept.len() == list.len() {
        return (version, listed(list), Ok(()));
    }
    match save(file, &kept) {
        Ok(()) => (version, listed(kept), Ok(())),
        Err(e) => (version, listed(list), Err(e)),
    }
}

/// The roots that still exist as directories, in list order.
fn listed(list: Vec<RecentProject>) -> Vec<PathBuf> {
    list.into_iter().map(|p| p.root).filter(|r| r.is_dir()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(list: &[RecentProject]) -> Vec<&str> {
        list.iter().map(|p| p.root.to_str().unwrap()).collect()
    }

    #[test]
    fn touch_orders_dedups_and_caps() {
        let mut list = Vec::new();
        touch(&mut list, Path::new("/a"), 10);
        touch(&mut list, Path::new("/b"), 20);
        touch(&mut list, Path::new("/c"), 20);
        assert_eq!(roots(&list), ["/c", "/b", "/a"]);
        // Reopening moves to the front, once.
        touch(&mut list, Path::new("/a"), 30);
        assert_eq!(roots(&list), ["/a", "/c", "/b"]);
        assert_eq!(list[0].last_opened, 30);
        // A late task with an older time does not jump ahead.
        touch(&mut list, Path::new("/d"), 15);
        assert_eq!(roots(&list), ["/a", "/c", "/b", "/d"]);
        for i in 0..40 {
            touch(&mut list, &PathBuf::from(format!("/p{i}")), 100 + i);
        }
        assert_eq!(list.len(), MAX);
        assert_eq!(list[0].root, PathBuf::from("/p39"));
        assert_eq!(list[MAX - 1].root, PathBuf::from("/p10"));
    }

    #[test]
    fn missing_or_corrupt_file_reads_empty_and_update_keeps_existing_dirs() {
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        assert!(load(&file).is_empty());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{not json").unwrap();
        assert!(load(&file).is_empty());

        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(update(&file, Some(&a), 1).1, vec![a.clone()]);
        assert_eq!(update(&file, Some(&b), 2).1, [b.clone(), a.clone()]);
        assert_eq!(load(&file).len(), 2);
        // A deleted project stays in the file but is not listed.
        std::fs::remove_dir_all(&a).unwrap();
        assert_eq!(update(&file, None, 3).1, vec![b.clone()]);
        assert_eq!(load(&file).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_drops_one_root_and_reports_a_failed_write() {
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        for d in [&a, &b, &c] {
            std::fs::create_dir_all(d).unwrap();
        }
        update(&file, Some(&a), 1);
        update(&file, Some(&b), 2);
        update(&file, Some(&c), 3);
        let (_, roots, saved) = forget(&file, &b);
        assert!(saved.is_ok());
        assert_eq!(roots, [c.clone(), a.clone()]);
        assert_eq!(roots, load(&file).into_iter().map(|p| p.root).collect::<Vec<_>>());
        // An unknown root (or a missing file) writes nothing.
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(forget(&file, &b).1, [c.clone(), a.clone()]);
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), mtime);
        let (_, roots, saved) = forget(&dir.join("none.json"), &a);
        assert!(roots.is_empty() && saved.is_ok());
        assert!(!dir.join("none.json").exists());
        // A failed write keeps the file and lists it as it is.
        // A read-only state directory makes the temp file fail (skipped as root, which ignores the mode).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let state = file.parent().unwrap();
            std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o555)).unwrap();
            let probe = state.join("probe");
            if std::fs::File::create(&probe).is_ok() {
                let _ = std::fs::remove_file(&probe);
            } else {
                let (_, roots, saved) = forget(&file, &a);
                std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert!(saved.is_err());
                assert_eq!(roots, [c.clone(), a.clone()]);
                assert_eq!(load(&file).len(), 2);
            }
            std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_recent_projects_file_that_cannot_be_moved_aside_is_never_written() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (ro, rw) = (dir.join("ro"), dir.join("rw"));
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&rw).unwrap();
        let a = dir.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(rw.join("target.json"), "{not json").unwrap();
        let file = ro.join("recent_projects.json");
        symlink("../rw/target.json", &file).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if root || std::fs::File::create(ro.join("probe")).is_ok() {
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let first = update(&file, Some(&a), 1).2;
        let second = update(&file, Some(&a), 2).2;
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        let Some((Level::Error, text)) = first else { panic!("first notice: {first:?}") };
        assert!(text.starts_with(&format!("Recent projects file {} could not be read (", file.display())), "{text}");
        assert!(text.ends_with("; recent projects will not be saved until jetl restarts"), "{text}");
        assert!(second.is_none(), "{second:?}");
        assert_eq!(std::fs::read_to_string(rw.join("target.json")).unwrap(), "{not json");
        assert!(std::fs::symlink_metadata(&file).unwrap().file_type().is_symlink());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_recent_projects_file_is_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        let a = dir.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let original = br#"[{"root":"/x","last_opened":1}]"#;
        std::fs::write(&file, original).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&file).is_ok() {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let aside_of = || {
            std::fs::read_dir(file.parent().unwrap())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("recent_projects.json.bad-"))
        };
        update(&file, None, 1);
        assert!(file.exists());
        assert!(aside_of().is_none());
        update(&file, Some(&a), 2);
        let aside = aside_of();
        if let Some(p) = &aside {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let aside = aside.expect("the unreadable recent projects file was moved aside");
        assert_eq!(std::fs::read(&aside).unwrap(), original);
        assert_eq!(load(&file).into_iter().map(|p| p.root).collect::<Vec<_>>(), std::slice::from_ref(&a));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_gives_no_notice_and_no_aside_entry() {
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        let a = dir.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(!file.exists());
        let (_, _, notice) = update(&file, Some(&a), 1);
        assert!(notice.is_none(), "{notice:?}");
        let names: Vec<String> =
            std::fs::read_dir(file.parent().unwrap()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.contains(".bad-")), "{names:?}");
        assert_eq!(load(&file).into_iter().map(|p| p.root).collect::<Vec<_>>(), std::slice::from_ref(&a));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_never_writes_into_another_writers_temp_file() {
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-shared-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Another instance's half-written temp file: same path, a second link keeps its bytes visible.
        let theirs = dir.join("theirs.partial");
        std::fs::write(file.with_extension("json.tmp"), b"half-written").unwrap();
        std::fs::hard_link(file.with_extension("json.tmp"), &theirs).unwrap();
        let list = vec![RecentProject { root: PathBuf::from("/a"), last_opened: 1 }];
        save(&file, &list).unwrap();
        assert_eq!(std::fs::read(&theirs).unwrap(), b"half-written", "the other writer's temp inode was overwritten");
        assert_eq!(load(&file), list);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn versions_follow_lock_order() {
        let dir = std::env::temp_dir().join(format!("jetl-test-recent-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("state/recent_projects.json");
        let a = dir.join("a");
        std::fs::create_dir_all(&a).unwrap();
        let (v1, ..) = update(&file, Some(&a), 1);
        let (v2, _, _) = forget(&file, &a);
        let (v3, ..) = update(&file, None, 2);
        assert!(v1 < v2 && v2 < v3, "{v1} {v2} {v3}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
