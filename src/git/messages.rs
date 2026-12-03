//! Commit message history per repository, newest first, stored as JSON in
//! `<state>/commit_messages/<fnv hash of the repository's git dir>.json`.
//! Worktrees of one repository share their git dir, so they share the
//! history. Every call is blocking (run it in `spawn_blocking`). An unreadable
//! file reads as empty; `record` first moves it aside (`util::fs::move_aside`),
//! and a file that cannot be moved either is held (`util::fs::hold`): never written again.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::event::Level;

/// Messages kept per repository.
pub const MAX: usize = 50;

/// Serializes read-modify-write of the files between background tasks.
static FILE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Serialize, Deserialize)]
struct History {
    /// The repository's git dir, to detect a hash collision.
    repo: PathBuf,
    messages: Vec<String>,
}

/// The git dir shared by all worktrees of the repository at `root`.
fn repo_key(root: &Path) -> Option<PathBuf> {
    let (repo, _) = super::repo::open(root).ok()?;
    let dir = repo.commondir();
    Some(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
}

fn file_for(dir: &Path, key: &Path) -> PathBuf {
    dir.join(format!("{:016x}.json", crate::util::hash::fnv1a64(key.as_os_str().as_encoded_bytes())))
}

fn read(file: &Path, key: &Path) -> std::result::Result<Vec<String>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    match serde_json::from_str::<History>(&text) {
        Ok(h) if h.repo == key => Ok(h.messages),
        Ok(_) => Ok(Vec::new()),
        Err(e) => Err(format!("invalid JSON: {e}")),
    }
}

/// Put `message` first, without duplicates, at most [`MAX`] entries.
pub fn push(list: &mut Vec<String>, message: &str) {
    let message = message.trim_end();
    if message.trim().is_empty() {
        return;
    }
    list.retain(|m| m != message);
    list.insert(0, message.to_string());
    list.truncate(MAX);
}

/// The history of the repository at `root`; empty outside a repository or
/// when the file is unreadable (logged; the file is left alone).
pub fn load(dir: &Path, root: &Path) -> Vec<String> {
    let Some(key) = repo_key(root) else { return Vec::new() };
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = file_for(dir, &key);
    read(&file, &key).unwrap_or_else(|reason| {
        tracing::warn!("commit messages {}: {reason}; ignoring", file.display());
        Vec::new()
    })
}

/// Add a message to the history of the repository at `root`. An unreadable
/// file is first renamed aside, so the write does not replace it; the first
/// value is then the notice for the user. The second is the result of the write.
/// When the move fails too, the file is held (`util::fs::hold`): this call and
/// later ones write nothing (`Ok`) and later ones send no notice.
pub fn record(dir: &Path, root: &Path, message: &str) -> (Option<(Level, String)>, Result<()>) {
    let Some(key) = repo_key(root) else { return (None, Ok(())) };
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = file_for(dir, &key);
    let mut notice = None;
    let mut messages = read(&file, &key).unwrap_or_else(|reason| {
        if crate::util::fs::held(&file) {
            tracing::warn!("commit messages {}: {reason}; held, not moved aside", file.display());
            return Vec::new();
        }
        let n = match crate::util::fs::move_aside(&file) {
            Ok(aside) => (
                Level::Warn,
                format!(
                    "Commit message history {} could not be read ({reason}); moved it to {} and started empty",
                    file.display(),
                    aside.display()
                ),
            ),
            Err(e) => {
                crate::util::fs::hold(&file);
                (
                    Level::Error,
                    format!(
                        "Commit message history {} could not be read ({reason}) or moved aside ({e}); commit messages will not be saved until jetl restarts",
                        file.display()
                    ),
                )
            }
        };
        tracing::warn!("{}", n.1);
        notice = Some(n);
        Vec::new()
    });
    push(&mut messages, message);
    if crate::util::fs::held(&file) {
        tracing::debug!("commit messages {}: held, not written", file.display());
        return (notice, Ok(()));
    }
    let saved = (|| {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let json = serde_json::to_string_pretty(&History { repo: key, messages })?;
        crate::util::fs::write_atomic(&file, &json).with_context(|| format!("write {}", file.display()))?;
        Ok(())
    })();
    (notice, saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::repo::tests::TempRepo;

    #[test]
    fn newest_first_without_duplicates_per_repository() {
        let r = TempRepo::new("messages");
        let other = TempRepo::new("messages-other");
        let dir = r.dir.join(".git/jetl-state");
        assert!(load(&dir, &r.dir).is_empty());
        record(&dir, &r.dir, "first\n").1.unwrap();
        record(&dir, &r.dir, "second").1.unwrap();
        record(&dir, &r.dir, "first").1.unwrap();
        record(&dir, &r.dir, "  ").1.unwrap();
        assert_eq!(load(&dir, &r.dir), ["first", "second"]);
        // A subdirectory is the same repository; another one is not.
        std::fs::create_dir_all(r.dir.join("sub")).unwrap();
        assert_eq!(load(&dir, &r.dir.join("sub")).len(), 2);
        assert!(load(&dir, &other.dir).is_empty());
        let mut list = Vec::new();
        for i in 0..MAX + 5 {
            push(&mut list, &i.to_string());
        }
        assert_eq!((list.len(), list[0].as_str()), (MAX, "54"));
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_message_history_that_cannot_be_moved_aside_is_never_written() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let r = TempRepo::new("messages-held");
        let base = std::env::temp_dir().join(format!("jetl-test-messages-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (ro, rw) = (base.join("ro"), base.join("rw"));
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&rw).unwrap();
        std::fs::write(rw.join("target.json"), "{not json").unwrap();
        let key = repo_key(&r.dir).unwrap();
        let file = file_for(&ro, &key);
        symlink("../rw/target.json", &file).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        // SAFETY: geteuid has no preconditions.
        let root = unsafe { libc::geteuid() } == 0;
        if root || std::fs::File::create(ro.join("probe")).is_ok() {
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        let first = record(&ro, &r.dir, "one");
        let second = record(&ro, &r.dir, "two");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(first.1.is_ok() && second.1.is_ok(), "{:?} {:?}", first.1, second.1);
        assert_eq!(std::fs::read_to_string(rw.join("target.json")).unwrap(), "{not json");
        assert!(std::fs::symlink_metadata(&file).unwrap().file_type().is_symlink());
        let Some((Level::Error, text)) = first.0 else { panic!("first notice: {:?}", first.0) };
        assert!(text.starts_with(&format!("Commit message history {} could not be read (", file.display())), "{text}");
        assert!(text.ends_with("; commit messages will not be saved until jetl restarts"), "{text}");
        assert!(second.0.is_none(), "{:?}", second.0);
        let _ = std::fs::remove_dir_all(&base);
    }
}
