//! File helpers.

use std::path::{Component, Path, PathBuf};

/// Write via a temp file in the same directory, then rename over the target.
/// The written file keeps the original's permissions; failing to copy them
/// does not fail the save and comes back as `Ok(Some(error))`.
/// A symlink stays a symlink: the file it resolves to is written (a dangling
/// link's target is created).
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<Option<std::io::Error>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let target = write_target(path)?;
    let path = target.as_path();
    let dir = path.parent().unwrap_or(Path::new("."));
    // Unique per call, so overlapping writes to one path never share a temp file.
    let tmp = dir.join(format!(
        ".{}.{}.{}.jetl-tmp",
        path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let res = write_and_rename(&tmp, path, text);
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Most links followed by hand when a link does not resolve (Linux `MAXSYMLINKS`).
const MAX_LINK_HOPS: usize = 40;

/// The file a write to `path` lands on: `path` itself unless it is a symlink,
/// else what the link chain resolves to, which may not exist yet.
fn write_target(path: &Path) -> std::io::Result<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {}
        _ => return Ok(path.to_path_buf()),
    }
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return Ok(resolved);
    }
    // Dangling link or a loop: follow the chain by hand.
    let mut cur = path.to_path_buf();
    for _ in 0..MAX_LINK_HOPS {
        let link = std::fs::read_link(&cur)?;
        let next = if link.is_absolute() { link } else { cur.parent().unwrap_or(Path::new(".")).join(link) };
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => cur = next,
            Ok(_) => return Ok(next),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(next),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

fn write_and_rename(tmp: &Path, path: &Path, text: &str) -> std::io::Result<Option<std::io::Error>> {
    use std::io::Write;
    {
        let mut f = std::fs::File::create(tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    // Preserve permissions of the original file when it exists.
    let perm_err = std::fs::metadata(path).ok().and_then(|meta| std::fs::set_permissions(tmp, meta.permissions()).err());
    std::fs::rename(tmp, path)?;
    // Best effort: the rename already happened, and some file systems refuse a directory fsync.
    #[cfg(unix)]
    {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(perm_err)
}

/// Rename `path` to `<name>.bad-<unix seconds>` (then `-1`, `-2`, ... when taken) in
/// its directory and return the new path. Rename only: the bytes are never copied.
pub fn move_aside(path: &Path) -> std::io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .into_owned();
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut candidate = dir.join(format!("{name}.bad-{stamp}"));
    let mut n = 0u32;
    // A dangling link counts as taken.
    while std::fs::symlink_metadata(&candidate).is_ok() {
        n += 1;
        candidate = dir.join(format!("{name}.bad-{stamp}-{n}"));
    }
    std::fs::rename(path, &candidate)?;
    Ok(candidate)
}

static HELD: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Mark `path` as a state file nothing may write in this process: a store calls it when
/// [`move_aside`] failed on a file it could not read, so writing would destroy it. The path
/// is compared as given; the mark lasts until the process ends.
pub fn hold(path: &Path) {
    let mut held = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !held.iter().any(|p| p == path) {
        held.push(path.to_path_buf());
    }
}

/// Whether [`hold`] was called for `path` in this process.
pub fn held(path: &Path) -> bool {
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|p| p == path)
}

/// `p` without `.` components and with `..` applied, so a file reached as
/// `./src/a.rs` opens the same tab as `src/a.rs`.
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// A regular file with an execute bit (unix); a regular file elsewhere.
pub fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// The first executable file named `name` in a `PATH` directory.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| is_executable(p))
}

/// Expand a leading `~` to the home directory (`$HOME`).
pub fn expand_tilde(p: &str) -> PathBuf {
    expand_tilde_in(p, std::env::var_os("HOME").map(PathBuf::from).as_deref())
}

/// `p` with a leading `~` or `~/` replaced by `home` (unchanged without
/// one; `~user` is not expanded).
pub fn expand_tilde_in(p: &str, home: Option<&Path>) -> PathBuf {
    if p == "~" {
        if let Some(h) = home {
            return h.to_path_buf();
        }
    } else if let Some(rest) = p.strip_prefix("~/")
        && let Some(h) = home
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_drops_dot_and_applies_dotdot() {
        let n = |s: &str| normalize(Path::new(s));
        assert_eq!(n("./src/a.rs"), PathBuf::from("src/a.rs"));
        assert_eq!(n("a/../b"), PathBuf::from("b"));
        assert_eq!(n("/x/./y/../z"), PathBuf::from("/x/z"));
        assert_eq!(n("src/a.rs"), PathBuf::from("src/a.rs"));
    }

    #[test]
    fn concurrent_atomic_writes_never_corrupt_the_target() {
        let dir = std::env::temp_dir().join(format!("jetl-fs-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("data.json");
        let a = "a".repeat(5000);
        let b = "bb".repeat(40);
        for _ in 0..200 {
            std::thread::scope(|s| {
                s.spawn(|| write_atomic(&target, &a).unwrap());
                s.spawn(|| write_atomic(&target, &b).unwrap());
            });
            let got = std::fs::read_to_string(&target).unwrap();
            assert!(got == a || got == b, "torn write, len {}", got.len());
        }
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".jetl-tmp"))
            .collect();
        assert!(left.is_empty(), "temp file left: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_write_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("jetl-fs-fail-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("target")).unwrap();
        // Renaming a file over a directory fails.
        assert!(write_atomic(&dir.join("target"), "x").is_err());
        let left =
            std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".jetl-tmp")).count();
        assert_eq!(left, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn link_case_dir(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-fs-link-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn is_link(p: &Path) -> bool {
        std::fs::symlink_metadata(p).unwrap().file_type().is_symlink()
    }

    #[cfg(unix)]
    fn temp_files(dirs: &[&Path]) -> Vec<String> {
        dirs.iter()
            .flat_map(|d| std::fs::read_dir(d).unwrap())
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".jetl-tmp"))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_through_a_link_keeps_the_link() {
        use std::os::unix::fs::symlink;
        let dir = link_case_dir("plain");
        // (a) relative link.
        std::fs::write(dir.join("t.txt"), "old").unwrap();
        symlink("t.txt", dir.join("link.txt")).unwrap();
        // (b) chain across directories.
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b/t.txt"), "old").unwrap();
        symlink("../b/l2", dir.join("a/l1")).unwrap();
        symlink("t.txt", dir.join("b/l2")).unwrap();
        // (c) absolute target.
        std::fs::write(dir.join("t2.txt"), "old").unwrap();
        symlink(dir.join("t2.txt"), dir.join("abs.txt")).unwrap();

        write_atomic(&dir.join("link.txt"), "new").unwrap();
        assert!(is_link(&dir.join("link.txt")));
        assert_eq!(std::fs::read_link(dir.join("link.txt")).unwrap(), Path::new("t.txt"));
        assert_eq!(std::fs::read_to_string(dir.join("t.txt")).unwrap(), "new");

        write_atomic(&dir.join("a/l1"), "new").unwrap();
        assert!(is_link(&dir.join("a/l1")));
        assert!(is_link(&dir.join("b/l2")));
        assert_eq!(std::fs::read_link(dir.join("a/l1")).unwrap(), Path::new("../b/l2"));
        assert_eq!(std::fs::read_link(dir.join("b/l2")).unwrap(), Path::new("t.txt"));
        assert_eq!(std::fs::read_to_string(dir.join("b/t.txt")).unwrap(), "new");

        write_atomic(&dir.join("abs.txt"), "new").unwrap();
        assert!(is_link(&dir.join("abs.txt")));
        assert_eq!(std::fs::read_link(dir.join("abs.txt")).unwrap(), dir.join("t2.txt"));
        assert_eq!(std::fs::read_to_string(dir.join("t2.txt")).unwrap(), "new");

        let (a, b) = (dir.join("a"), dir.join("b"));
        let left = temp_files(&[&dir, &a, &b]);
        assert!(left.is_empty(), "temp file left: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_through_a_dangling_link_keeps_the_link() {
        use std::os::unix::fs::symlink;
        let dir = link_case_dir("dangling");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        symlink("../b/l2", dir.join("a/l1")).unwrap();
        symlink("missing.txt", dir.join("b/l2")).unwrap();
        write_atomic(&dir.join("a/l1"), "new").unwrap();
        assert!(is_link(&dir.join("a/l1")));
        assert!(is_link(&dir.join("b/l2")));
        assert_eq!(std::fs::read_to_string(dir.join("b/missing.txt")).unwrap(), "new");

        symlink("y", dir.join("x")).unwrap();
        symlink("x", dir.join("y")).unwrap();
        assert!(write_atomic(&dir.join("x"), "z").is_err());
        assert!(is_link(&dir.join("x")));
        assert!(is_link(&dir.join("y")));
        let left = temp_files(&[&dir, &dir.join("a"), &dir.join("b")]);
        assert!(left.is_empty(), "temp file left: {left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_through_a_link_to_another_dir_keeps_the_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = link_case_dir("otherdir");
        let (ro, rw) = (dir.join("ro"), dir.join("rw"));
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&rw).unwrap();
        std::fs::write(rw.join("t.txt"), "old").unwrap();
        symlink("../rw/t.txt", ro.join("link.txt")).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::File::create(ro.join("probe")).is_ok() {
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let res = write_atomic(&ro.join("link.txt"), "new");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        res.unwrap();
        assert!(is_link(&ro.join("link.txt")));
        assert_eq!(std::fs::read_to_string(rw.join("t.txt")).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hold_marks_only_that_path() {
        let dir = std::env::temp_dir().join(format!("jetl-fs-hold-{}", std::process::id()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        assert!(!held(&a));
        hold(&a);
        assert!(held(&a));
        assert!(!held(&b));
    }

    #[cfg(unix)]
    fn aside_dir(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-fs-aside-{}-{case}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn move_aside_keeps_the_bytes_next_to_the_file() {
        let dir = aside_dir("keep");
        let file = dir.join("x.json");
        std::fs::write(&file, "old").unwrap();
        let aside = move_aside(&file).unwrap();
        assert!(!file.exists(), "nothing is left at the old path");
        assert_eq!(aside.parent().unwrap(), dir);
        let name = aside.file_name().unwrap().to_str().unwrap();
        let stamp = name.strip_prefix("x.json.bad-").expect("name pattern");
        assert!(stamp.parse::<u64>().is_ok(), "stamp {stamp}");
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), "old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn move_aside_never_replaces_an_earlier_one() {
        let dir = aside_dir("twice");
        let file = dir.join("x.json");
        std::fs::write(&file, "1").unwrap();
        let first = move_aside(&file).unwrap();
        std::fs::write(&file, "2").unwrap();
        let second = move_aside(&file).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "1");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn which_finds_sh() {
        assert!(which("sh").is_some());
        assert!(which("jetl-no-such-tool-xyz").is_none());
    }
}
