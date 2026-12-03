//! Local history: snapshots of files taken on every save and before
//! operations that overwrite or delete them (git operations that rewrite
//! the work tree, a forced worktree remove, reloads, Save As over a file,
//! Overwrite, tree deletes)
//! and, when `snapshot_unsaved_secs` is set, of unsaved edits on a timer;
//! a rename in the Project tree carries a file's snapshots to its new path;
//! Put Label adds a named snapshot that prune keeps.
//! One global store (`Paths::history_dir`, see `store.rs`), shared by every
//! project and instance, with snapshots stored compressed. The Local History
//! tool window (`panel.rs`, File > Local History…) lists a file's snapshots
//! next to the diff of the selected one against the current text, or (its
//! project view, `project.rs`) the files of the project or a folder that
//! have history, deleted ones included.
//!
//! All store work runs on one named thread, `jetl-history`, fed through a
//! [`Handle`]. Jobs run in order, so the dedupe check, index appends and
//! prune never race within the process, and a list queued after a capture
//! sees it. The startup prune is the first job. A destructive operation
//! asks for a snapshot first and waits on the returned [`Ack`] (at most
//! [`ACK_TIMEOUT`]) before it touches the files.

pub mod panel;
pub mod project;
pub mod store;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tokio::sync::mpsc::UnboundedSender;

use crate::event::AppMsg;
pub use store::{Entry, FileState, Kind, RecentFile};

/// The longest a destructive operation waits for its snapshot.
/// How often a running jetl prunes the store (the startup prune is separate).
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// The detail of the snapshot taken before unsaved edits are discarded: the
/// row reads "Before discarding unsaved edits" (`Kind::BeforeGit`, so the
/// store format stays as it is).
pub const DISCARD_DETAIL: &str = "discarding unsaved edits";

pub const ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// At most this many files are snapshotted before one git operation or
/// one tree delete.
pub const MAX_FILES: usize = 500;

/// Before a folder delete, files inside git-ignored folders are snapshotted
/// only while their bytes in total stay within this many times `max_file_kb`.
pub const IGNORED_DIR_BUDGET: u64 = 8;

/// Any `snapshot_unsaved_secs` under this counts as this many seconds.
pub const MIN_UNSAVED_SECS: u64 = 10;

/// A label name is cut to this many chars (an index line stays short, so
/// its single `O_APPEND` write stays safe).
pub const MAX_LABEL_CHARS: usize = 100;

/// `[local_history]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct LocalHistoryConfig {
    /// Take snapshots at all (the store is still pruned).
    pub enabled: bool,
    /// Snapshots older than this many days are pruned.
    pub keep_days: u64,
    /// The oldest snapshots are pruned while the store holds more.
    pub max_total_mb: u64,
    /// Larger files are not snapshotted.
    pub max_file_kb: u64,
    /// Every this many seconds, snapshot the unsaved edits of open files;
    /// 0 is off, less than [`MIN_UNSAVED_SECS`] counts as that.
    pub snapshot_unsaved_secs: u64,
}

impl Default for LocalHistoryConfig {
    fn default() -> Self {
        Self { enabled: true, keep_days: 5, max_total_mb: 100, max_file_kb: 2048, snapshot_unsaved_secs: 0 }
    }
}

impl LocalHistoryConfig {
    pub(crate) fn max_file_bytes(&self) -> u64 {
        self.max_file_kb.saturating_mul(1024)
    }

    /// The period of snapshots of unsaved edits; `None` when off.
    pub fn unsaved_every(&self) -> Option<Duration> {
        (self.snapshot_unsaved_secs > 0).then(|| Duration::from_secs(self.snapshot_unsaved_secs.max(MIN_UNSAVED_SECS)))
    }
}

/// The text of a snapshot.
#[derive(Debug)]
pub enum CaptureText {
    Text(String),
    /// A buffer's rope (an O(1) clone on the main thread).
    Rope(ropey::Rope),
    Bytes(Vec<u8>),
}

impl CaptureText {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            CaptureText::Text(s) => s.into_bytes(),
            CaptureText::Rope(r) => r.to_string().into_bytes(),
            CaptureText::Bytes(b) => b,
        }
    }
}

/// One snapshot to take.
#[derive(Debug)]
pub struct Capture {
    pub path: PathBuf,
    pub text: CaptureText,
    pub kind: Kind,
    pub detail: Option<String>,
}

impl Capture {
    pub fn text(path: PathBuf, text: String, kind: Kind) -> Self {
        Self { path, text: CaptureText::Text(text), kind, detail: None }
    }

    pub fn rope(path: PathBuf, rope: ropey::Rope, kind: Kind) -> Self {
        Self { path, text: CaptureText::Rope(rope), kind, detail: None }
    }
}

/// What a panel or the editor asks of local history (`Effect::History`).
#[derive(Debug)]
pub enum Request {
    Capture(Capture),
    /// List a file's snapshots again (`HistoryMsg::List`).
    List(PathBuf),
    /// Scan for the files under a folder that have history
    /// (`HistoryMsg::Recent`).
    Recent(PathBuf),
    /// The diff of a snapshot (`DiffKey::Local`) against the current text,
    /// answered as `HistoryMsg::Diff` with `seq`.
    Diff {
        key: crate::git::DiffKey,
        seq: u64,
    },
    /// Put snapshot `id` back into the file's buffer (undoable).
    Revert {
        path: PathBuf,
        id: String,
    },
    /// Put the selected changes of the window's diff back into the file's
    /// buffer (one undoable edit).
    RevertChanges(Box<ChangesRevert>),
    /// Ask a name for a label on this file (Put Label).
    PutLabel(PathBuf),
    /// Ask before removing label `name`: these entries (one, or every file's
    /// of a label put on several), each with the file it is shown as.
    RemoveLabel {
        name: String,
        entries: Vec<(PathBuf, Entry)>,
    },
    /// Ask before putting every file of the label (put at `at`) back to its
    /// labelled text: the label's members, each with the file it is shown as.
    RevertLabel {
        at: u64,
        name: String,
        members: Vec<(PathBuf, Entry)>,
    },
}

/// Changes of a Local History diff to put back: they apply only to the text
/// the diff compared the snapshot with.
#[derive(Debug, Clone)]
pub struct ChangesRevert {
    pub path: PathBuf,
    /// The current text the diff was built from.
    pub base: String,
    /// One per change, last first (`editor::gutter::revert_spans`).
    pub changes: Vec<crate::editor::undo::Change>,
    /// The snapshot's date and label, for the message.
    pub title: String,
}

/// Results of the worker and of the diff loads (`AppMsg::LocalHistory`).
/// The store is global, so there is no generation: a list, a stored
/// snapshot or a label change matter while the Local History window shows
/// its path, a blob while the window has that snapshot selected, a diff
/// while it is the window's newest request.
#[derive(Debug)]
pub enum HistoryMsg {
    /// A snapshot of `path` (as it was queued) was stored.
    Stored { path: PathBuf },
    /// A snapshot against the current text (`App::load_local_diff`).
    Diff { key: crate::git::DiffKey, seq: u64, result: anyhow::Result<crate::git::diff::DiffDoc> },
    /// The snapshots of `path`, newest first.
    List { path: PathBuf, entries: Vec<Entry> },
    /// The files under `scope` (as asked) that have history, newest change
    /// first.
    Recent { scope: PathBuf, files: Vec<RecentFile> },
    /// A snapshot's text, for a revert.
    Blob { path: PathBuf, id: String, result: Result<Vec<u8>, String> },
    /// The texts of label `name` (put at `at`), one per member file, for a
    /// label revert.
    Blobs { at: u64, name: String, items: Vec<(PathBuf, Result<Vec<u8>, String>)> },
    /// A label was put on `path` (a file: 1; a folder: on how many files), or
    /// why not.
    Labelled { path: PathBuf, name: String, result: Result<usize, String> },
    /// Label `name` was removed from `paths`: how many entries went (0: they
    /// were gone already).
    LabelRemoved { paths: Vec<PathBuf>, name: String, result: Result<usize, String> },
    /// History was carried from each old path to its new one (renames made
    /// by git); only pairs that carried something.
    Moved { pairs: Vec<(PathBuf, PathBuf)> },
}

/// Done when the snapshot a destructive operation asked for is stored.
pub struct Ack(Receiver<()>);

impl Ack {
    /// Wait for the snapshot, at most [`ACK_TIMEOUT`]; a dead worker
    /// returns at once.
    pub fn wait(self) {
        if let Err(RecvTimeoutError::Timeout) = self.0.recv_timeout(ACK_TIMEOUT) {
            tracing::warn!("local history: snapshot not done in {ACK_TIMEOUT:?}; going on");
        }
    }
}

enum Job {
    Capture { capture: Capture, at: u64 },
    BeforeGit { root: PathBuf, label: String, at: u64, done: Sender<()> },
    BeforeDelete { path: PathBuf, at: u64, done: Sender<()> },
    Rename { from: PathBuf, to: PathBuf, at: u64 },
    Moved { pairs: Vec<(PathBuf, PathBuf)>, at: u64 },
    Label { path: PathBuf, text: Option<CaptureText>, name: String, at: u64 },
    LabelDir { root: PathBuf, dir: PathBuf, open: Vec<(PathBuf, CaptureText)>, name: String, at: u64 },
    RemoveLabel { name: String, entries: Vec<(PathBuf, Entry)> },
    List(PathBuf),
    Recent(PathBuf),
    Blob { path: PathBuf, id: String },
    Blobs { at: u64, name: String, items: Vec<(PathBuf, String)> },
    Prune,
    Flush(Sender<()>),
}

/// The app's side of the worker; clones share it. Dropping the last one
/// ends the thread once its queue is done.
#[derive(Clone)]
pub struct Handle {
    tx: Option<Sender<Job>>,
    settings: Arc<Mutex<LocalHistoryConfig>>,
    dir: PathBuf,
}

/// Unix milliseconds now.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// `YYYY-MM-DD HH:MM:SS` of Unix ms `at_ms`; `offset` gives seconds east
/// of UTC at a time (`ui::event_log::local_offset`, or a fixed one in
/// tests).
pub fn local_time(at_ms: u64, offset: impl Fn(i64) -> i64) -> String {
    let secs = i64::try_from(at_ms / 1000).unwrap_or(i64::MAX);
    let off = offset(secs);
    let date = crate::editor::blame::date(secs, i32::try_from(off / 60).unwrap_or(0));
    format!("{date} {}", crate::util::time::hms(secs + off))
}

impl Handle {
    /// Start the worker on the store `dir` (created by the first snapshot).
    pub fn spawn(dir: PathBuf, settings: LocalHistoryConfig, bus: UnboundedSender<AppMsg>) -> Self {
        let settings = Arc::new(Mutex::new(settings));
        let (tx, rx) = mpsc::channel();
        let worker = Worker { dir: dir.clone(), settings: settings.clone(), bus, cache: None };
        let spawned = std::thread::Builder::new().name("jetl-history".into()).spawn(move || worker.run(rx));
        let tx = match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                tracing::error!("local history: cannot start its thread: {e}");
                None
            }
        };
        Self { tx, settings, dir }
    }

    /// No worker: every request is dropped.
    pub fn disabled() -> Self {
        Self { tx: None, settings: Arc::new(Mutex::new(LocalHistoryConfig { enabled: false, ..Default::default() })), dir: PathBuf::new() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn settings(&self) -> LocalHistoryConfig {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn set_settings(&self, s: LocalHistoryConfig) {
        if let Ok(mut g) = self.settings.lock() {
            *g = s;
        }
    }

    /// Taking snapshots (a worker runs and `[local_history] enabled`).
    pub fn enabled(&self) -> bool {
        self.tx.is_some() && self.settings().enabled
    }

    fn send(&self, job: Job) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok())
    }

    /// Queue a snapshot, stamped now.
    pub fn capture(&self, capture: Capture) {
        if self.enabled() {
            self.send(Job::Capture { capture, at: now_ms() });
        }
    }

    /// Snapshot the changed files of `root`'s repository (staged, unstaged
    /// and untracked, as on disk) before git operation `label` runs.
    pub fn before_git(&self, root: &Path, label: &str) -> Option<Ack> {
        if !self.enabled() {
            return None;
        }
        let (done, ack) = mpsc::channel();
        self.send(Job::BeforeGit { root: root.to_path_buf(), label: label.to_string(), at: now_ms(), done }).then_some(Ack(ack))
    }

    /// Snapshot `path` (a file, or the files under a directory: those the
    /// tree shows first, then git-ignored ones) before it is deleted.
    pub fn before_delete(&self, path: &Path) -> Option<Ack> {
        if !self.enabled() {
            return None;
        }
        let (done, ack) = mpsc::channel();
        self.send(Job::BeforeDelete { path: path.to_path_buf(), at: now_ms(), done }).then_some(Ack(ack))
    }

    /// Carry `from`'s history to `to` after the Project tree renamed it
    /// (a file or a folder). Queue it after the rename succeeded and before
    /// the tabs follow, so snapshots of the old path queued before it are
    /// carried too.
    pub fn rename(&self, from: &Path, to: &Path) {
        if self.enabled() {
            self.send(Job::Rename { from: from.to_path_buf(), to: to.to_path_buf(), at: now_ms() });
        }
    }

    /// Carry the history of each `(old, new)` pair a git operation or
    /// another tool renamed: the worker checks that the old path is gone and
    /// the new one exists, and answers `HistoryMsg::Moved` with the pairs that
    /// carried something.
    pub fn moved(&self, pairs: Vec<(PathBuf, PathBuf)>) {
        if self.enabled() && !pairs.is_empty() {
            self.send(Job::Moved { pairs, at: now_ms() });
        }
    }

    /// Put label `name` on `path`: `text` (an open tab's, unsaved edits
    /// included), else the file on disk, read on the worker. Answered by
    /// `HistoryMsg::Labelled`; `false` (nothing queued) while local history is off.
    pub fn put_label(&self, path: PathBuf, text: Option<CaptureText>, name: String) -> bool {
        self.enabled() && self.send(Job::Label { path, text, name, at: now_ms() })
    }

    /// Put label `name` on the files under folder `dir`: the open tabs `open`
    /// (their text), the git-changed files and the files with history, all
    /// with one time. Answered by `HistoryMsg::Labelled` with the count;
    /// `false` (nothing queued) while local history is off.
    pub fn put_label_dir(&self, dir: PathBuf, open: Vec<(PathBuf, CaptureText)>, name: String, root: PathBuf) -> bool {
        self.enabled() && self.send(Job::LabelDir { root, dir, open, name, at: now_ms() })
    }

    /// Remove label `name`: `entries` (as listed, each with the path it is
    /// shown as); answered by `HistoryMsg::LabelRemoved`. Runs while local
    /// history is off too, as prune does.
    pub fn remove_label(&self, name: String, entries: Vec<(PathBuf, Entry)>) {
        self.send(Job::RemoveLabel { name, entries });
    }

    /// Ask for `path`'s snapshots (`HistoryMsg::List`); answered even when
    /// snapshots are off.
    pub fn list(&self, path: &Path) {
        self.send(Job::List(path.to_path_buf()));
    }

    /// Ask for the files under folder `scope` that have history
    /// (`HistoryMsg::Recent`); answered even when snapshots are off.
    pub fn recent(&self, scope: &Path) {
        self.send(Job::Recent(scope.to_path_buf()));
    }

    /// Ask for a snapshot's bytes (`HistoryMsg::Blob`).
    pub fn blob(&self, path: PathBuf, id: String) {
        self.send(Job::Blob { path, id });
    }

    /// Ask for the snapshots `items` (file, blob id) of label `name` put at
    /// `at` (`HistoryMsg::Blobs`).
    pub fn blobs(&self, at: u64, name: String, items: Vec<(PathBuf, String)>) {
        self.send(Job::Blobs { at, name, items });
    }

    /// Queue a prune with the current settings.
    pub fn prune(&self) {
        self.send(Job::Prune);
    }

    /// Wait (at most `timeout`) until the jobs queued so far are done; at
    /// quit, so queued snapshots are not lost. False when they were not
    /// done in time (no worker: nothing to wait for, true).
    pub fn flush(&self, timeout: Duration) -> bool {
        let (done, rx) = mpsc::channel();
        if self.send(Job::Flush(done)) && rx.recv_timeout(timeout).is_err() {
            tracing::warn!("local history: queue not drained in {timeout:?} at quit");
            return false;
        }
        true
    }
}

struct Worker {
    dir: PathBuf,
    settings: Arc<Mutex<LocalHistoryConfig>>,
    bus: UnboundedSender<AppMsg>,
    /// The index in brief for project view scans; made by the first one.
    cache: Option<store::IndexCache>,
}

impl Worker {
    fn run(mut self, rx: Receiver<Job>) {
        while let Ok(job) = rx.recv() {
            let s = self.settings.lock().map(|s| s.clone()).unwrap_or_default();
            match job {
                Job::Capture { capture, at } => {
                    if s.enabled {
                        self.record(&capture.path, &capture.text.into_bytes(), capture.kind, capture.detail, at, &s);
                    }
                }
                Job::BeforeGit { root, label, at, done } => {
                    if s.enabled {
                        self.before_git(&root, &label, at, &s);
                    }
                    let _ = done.send(());
                }
                Job::BeforeDelete { path, at, done } => {
                    if s.enabled {
                        self.before_delete(&path, at, &s);
                    }
                    let _ = done.send(());
                }
                Job::Rename { from, to, at } => {
                    if s.enabled {
                        self.rename(&from, &to, at, &s);
                    }
                }
                Job::Moved { pairs, at } => {
                    if s.enabled {
                        let pairs: Vec<_> = pairs
                            .into_iter()
                            .filter(|(from, to)| std::fs::symlink_metadata(from).is_err() && std::fs::symlink_metadata(to).is_ok())
                            .filter(|(from, to)| self.rename(from, to, at, &s).files > 0)
                            .collect();
                        if !pairs.is_empty() {
                            let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Moved { pairs }));
                        }
                    }
                }
                Job::Label { path, text, name, at } => {
                    let result = self.label(&path, text, &name, at, &s);
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Labelled { path, name, result }));
                }
                Job::LabelDir { root, dir, open, name, at } => {
                    let result = self.label_dir(&root, &dir, open, &name, at, &s);
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Labelled { path: dir, name, result }));
                }
                Job::RemoveLabel { name, entries } => {
                    let result = self.remove_labels(&entries);
                    let paths = entries.into_iter().map(|(p, _)| p).collect();
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::LabelRemoved { paths, name, result }));
                }
                Job::List(path) => {
                    let entries = store::list(&self.dir, &path);
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::List { path, entries }));
                }
                Job::Recent(scope) => {
                    let files = store::recent(&self.dir, &scope, self.cache.get_or_insert_with(Default::default));
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Recent { scope, files }));
                }
                Job::Blob { path, id } => {
                    let result = store::read_blob(&self.dir, &id).map_err(|e| e.to_string());
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Blob { path, id, result }));
                }
                Job::Blobs { at, name, items } => {
                    let items =
                        items.into_iter().map(|(path, id)| (path, store::read_blob(&self.dir, &id).map_err(|e| e.to_string()))).collect();
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Blobs { at, name, items }));
                }
                Job::Prune => {
                    let keep = s.keep_days.saturating_mul(86_400_000);
                    match store::prune(&self.dir, now_ms(), keep, s.max_total_mb.saturating_mul(1 << 20)) {
                        Ok(st) if st.locked => tracing::info!("local history: another instance is pruning"),
                        Ok(st) => {
                            let msg = format!(
                                "local history pruned: {} entries, {} blobs; {} moved to canonical keys; store holds {} KB",
                                st.entries,
                                st.blobs,
                                st.moved,
                                st.bytes / 1024
                            );
                            if st.entries + st.blobs + st.moved > 0 {
                                tracing::info!("{msg}");
                            } else {
                                tracing::debug!("{msg}");
                            }
                        }
                        Err(e) => tracing::warn!("local history prune: {e}"),
                    }
                }
                Job::Flush(done) => {
                    let _ = done.send(());
                }
            }
        }
    }

    /// Store a snapshot; a new or replaced entry is reported
    /// (`HistoryMsg::Stored`), so the Local History window can list again.
    fn record(&self, path: &Path, bytes: &[u8], kind: Kind, detail: Option<String>, at: u64, s: &LocalHistoryConfig) {
        match store::record(&self.dir, path, bytes, kind, detail, at, s.max_file_bytes()) {
            Ok(r) => {
                tracing::debug!("local history {}: {r:?}", path.display());
                if matches!(r, store::Recorded::Added(_) | store::Recorded::Replaced(_)) {
                    let _ = self.bus.send(AppMsg::LocalHistory(HistoryMsg::Stored { path: path.to_path_buf() }));
                }
            }
            Err(e) => tracing::warn!("local history {}: {e}", path.display()),
        }
    }

    fn rename(&self, from: &Path, to: &Path, at: u64, s: &LocalHistoryConfig) -> store::Carried {
        match store::rename(&self.dir, from, to, at, s.max_file_bytes(), |p| Self::read_file(p, s)) {
            Ok(c) => {
                tracing::debug!(
                    "local history: carried {} entries of {} files from {} to {}, moved {} labels{}",
                    c.entries,
                    c.files,
                    from.display(),
                    to.display(),
                    c.labels,
                    if c.unlocked { " (prune lock held)" } else { "" }
                );
                c
            }
            Err(e) => {
                tracing::warn!("local history rename {} -> {}: {e}", from.display(), to.display());
                store::Carried::default()
            }
        }
    }

    /// Remove label entries, each under the lock it takes; how many went.
    fn remove_labels(&self, entries: &[(PathBuf, Entry)]) -> Result<usize, String> {
        let mut removed = 0;
        for (_, entry) in entries {
            match store::remove_entry(&self.dir, entry) {
                Ok(store::Removal::Done) => removed += 1,
                Ok(store::Removal::Gone) => {}
                Ok(store::Removal::Locked) => return Err("another jetl instance is pruning local history; try again".to_string()),
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(removed)
    }

    /// Store label `name` of `path`: `text`, else the file on disk.
    fn label(&self, path: &Path, text: Option<CaptureText>, name: &str, at: u64, s: &LocalHistoryConfig) -> Result<usize, String> {
        if !s.enabled {
            return Err("local history is off".into());
        }
        let bytes = match text {
            Some(t) => t.into_bytes(),
            None => Self::read_for_label(path, s)?,
        };
        match store::record(&self.dir, path, &bytes, Kind::Label, Some(name.to_string()), at, s.max_file_bytes()) {
            Ok(store::Recorded::Added(_) | store::Recorded::Replaced(_)) => Ok(1),
            Ok(store::Recorded::Skipped(store::Skip::TooLarge)) => Err(too_large(s)),
            Ok(store::Recorded::Skipped(k)) => Err(k.reason().into()),
            Ok(store::Recorded::Same) => Err("nothing stored".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Label `name` at `at` on the files under `dir` (at most [`MAX_FILES`]):
    /// the `open` tabs' text, the git-changed files that are not deleted (not
    /// a git repo: none) and the present files with history, from disk. The
    /// number of files that got it; a file that cannot be labelled is skipped.
    fn label_dir(
        &mut self,
        root: &Path,
        dir: &Path,
        open: Vec<(PathBuf, CaptureText)>,
        name: &str,
        at: u64,
        s: &LocalHistoryConfig,
    ) -> Result<usize, String> {
        if !s.enabled {
            return Err("local history is off".into());
        }
        let mut paths = std::collections::BTreeSet::new();
        let mut texts: std::collections::HashMap<PathBuf, CaptureText> = std::collections::HashMap::new();
        for (p, t) in open {
            paths.insert(p.clone());
            texts.insert(p, t);
        }
        if let Ok(snap) = crate::git::repo::status(root) {
            let changed = snap.entries.into_iter().filter(|e| e.status != crate::git::model::FileStatus::Deleted);
            paths.extend(changed.map(|e| e.abs).filter(|p| p.starts_with(dir)));
        }
        let known = store::recent(&self.dir, dir, self.cache.get_or_insert_with(Default::default));
        paths.extend(known.into_iter().filter(|f| std::fs::metadata(&f.path).is_ok_and(|m| m.is_file())).map(|f| f.path));
        let mut labelled = 0;
        for path in paths.into_iter().take(MAX_FILES) {
            let bytes = match texts.remove(&path) {
                Some(t) => t.into_bytes(),
                None => match Self::read_for_label(&path, s) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::debug!("label {name}: skipping {}: {e}", path.display());
                        continue;
                    }
                },
            };
            match store::record(&self.dir, &path, &bytes, Kind::Label, Some(name.to_string()), at, s.max_file_bytes()) {
                Ok(store::Recorded::Added(_) | store::Recorded::Replaced(_)) => labelled += 1,
                Ok(other) => tracing::debug!("label {name}: {} not labelled: {other:?}", path.display()),
                Err(e) => tracing::debug!("label {name}: {}: {e}", path.display()),
            }
        }
        Ok(labelled)
    }

    /// The file a label is put on, from disk (symlinks followed): a regular
    /// file within the size limit, else why not.
    fn read_for_label(path: &Path, s: &LocalHistoryConfig) -> Result<Vec<u8>, String> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("the file does not exist".into()),
            Err(e) => return Err(e.to_string()),
        };
        if !meta.is_file() {
            return Err("it is not a regular file".into());
        }
        if meta.len() > s.max_file_bytes() {
            return Err(too_large(s));
        }
        std::fs::read(path).map_err(|e| e.to_string())
    }

    /// Read a file for a snapshot when it is a regular file within the size
    /// limit.
    fn read_file(path: &Path, s: &LocalHistoryConfig) -> Option<Vec<u8>> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() > s.max_file_bytes() {
            return None;
        }
        std::fs::read(path).ok()
    }

    fn before_git(&self, root: &Path, label: &str, at: u64, s: &LocalHistoryConfig) {
        let snap = match crate::git::repo::status(root) {
            Ok(snap) => snap,
            Err(e) => return tracing::debug!("local history before {label}: {e:#}"),
        };
        let mut seen = std::collections::HashSet::new();
        let paths = snap
            .entries
            .into_iter()
            .filter(|e| e.status != crate::git::model::FileStatus::Deleted)
            .map(|e| e.abs)
            .filter(|p| seen.insert(p.clone()))
            .take(MAX_FILES);
        for path in paths {
            if let Some(bytes) = Self::read_file(&path, s) {
                self.record(&path, &bytes, Kind::BeforeGit, Some(label.to_string()), at, s);
            }
        }
    }

    /// Snapshots one file of a deleted folder and marks it taken. `byte_budget` is
    /// `(used, limit)`: the file's bytes count toward `used` and past `limit` it is not
    /// recorded. Returns false once the walk must stop (budget spent or `MAX_FILES` reached).
    fn snap(
        &self,
        path: &Path,
        taken: &mut std::collections::HashSet<PathBuf>,
        byte_budget: Option<(&mut u64, u64)>,
        at: u64,
        s: &LocalHistoryConfig,
    ) -> bool {
        if let Some(bytes) = Self::read_file(path, s) {
            if let Some((used, limit)) = byte_budget {
                *used = used.saturating_add(bytes.len() as u64);
                if *used > limit {
                    return false;
                }
            }
            self.record(path, &bytes, Kind::BeforeDelete, None, at, s);
        }
        taken.insert(path.to_path_buf());
        taken.len() < MAX_FILES
    }

    fn before_delete(&self, path: &Path, at: u64, s: &LocalHistoryConfig) {
        let Ok(meta) = std::fs::symlink_metadata(path) else { return };
        if !meta.is_dir() {
            if let Some(bytes) = Self::read_file(path, s) {
                self.record(path, &bytes, Kind::BeforeDelete, None, at, s);
            }
            return;
        }
        use std::collections::HashSet;
        let is_file = |e: &ignore::DirEntry| e.file_type().is_some_and(|t| t.is_file());
        let mut taken: HashSet<PathBuf> = HashSet::new();
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        // Tier 1: the files the tree shows.
        for e in crate::files::walk::builder(path, true, false).build().flatten() {
            if e.file_type().is_some_and(|t| t.is_dir()) {
                dirs.insert(e.path().to_path_buf());
            } else if is_file(&e) && !self.snap(e.path(), &mut taken, None, at, s) {
                return;
            }
        }
        // Tier 2: git-ignored files in the folders the tree shows.
        let mut wb = crate::files::walk::builder(path, true, true);
        wb.filter_entry(move |e| {
            e.file_name() != ".git" && (e.depth() == 0 || !e.file_type().is_some_and(|t| t.is_dir()) || dirs.contains(e.path()))
        });
        for e in wb.build().flatten().filter(is_file) {
            if taken.contains(e.path()) {
                continue;
            }
            if !self.snap(e.path(), &mut taken, None, at, s) {
                return;
            }
        }
        // Tier 3: files inside ignored folders, within a byte budget.
        let budget = IGNORED_DIR_BUDGET.saturating_mul(s.max_file_bytes());
        let mut used = 0u64;
        for e in crate::files::walk::builder(path, true, true).build().flatten().filter(is_file) {
            if taken.contains(e.path()) {
                continue;
            }
            if !self.snap(e.path(), &mut taken, Some((&mut used, budget)), at, s) {
                return;
            }
        }
    }
}

fn too_large(s: &LocalHistoryConfig) -> String {
    format!("{} ({} KB)", store::Skip::TooLarge.reason(), s.max_file_kb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-history-mod-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn handle(dir: &Path) -> (Handle, tokio::sync::mpsc::UnboundedReceiver<AppMsg>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Handle::spawn(dir.join("history"), LocalHistoryConfig::default(), tx), rx)
    }

    /// The next message that is not a `Stored` report.
    fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>) -> Result<AppMsg, tokio::sync::mpsc::error::TryRecvError> {
        loop {
            match rx.try_recv() {
                Ok(AppMsg::LocalHistory(HistoryMsg::Stored { .. })) => {}
                other => return other,
            }
        }
    }

    fn listed(h: &Handle, rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>, path: &Path) -> Vec<Entry> {
        h.list(path);
        h.flush(Duration::from_secs(5));
        match next(rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::List { path: p, entries })) if p == path => entries,
            other => panic!("expected the list, got {other:?}"),
        }
    }

    #[test]
    fn a_list_queued_after_a_capture_sees_it() {
        let dir = temp("fifo");
        let (h, mut rx) = handle(&dir);
        let path = dir.join("a.txt");
        h.capture(Capture::text(path.clone(), "one\n".into(), Kind::Save));
        let l = listed(&h, &mut rx, &path);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].label(), "Saved");
        h.blob(path.clone(), l[0].blob.clone());
        h.flush(Duration::from_secs(5));
        match next(&mut rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::Blob { result: Ok(bytes), .. })) => assert_eq!(bytes, b"one\n"),
            other => panic!("expected the blob, got {other:?}"),
        }
        // A label revert's texts: one per member, a missing blob an error.
        h.blobs(7, "v1".into(), vec![(path.clone(), l[0].blob.clone()), (dir.join("gone.txt"), "0".repeat(64))]);
        h.flush(Duration::from_secs(5));
        match next(&mut rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::Blobs { at: 7, name, items })) => {
                assert_eq!(name, "v1");
                assert_eq!(items[0].1.as_deref(), Ok(&b"one\n"[..]));
                assert!(items[1].0.ends_with("gone.txt") && items[1].1.is_err());
            }
            other => panic!("expected the blobs, got {other:?}"),
        }
        // A compressible text is stored compressed and read back whole.
        let big = "fn main() { println!(\"hello\"); }\n".repeat(200);
        h.capture(Capture::text(path.clone(), big.clone(), Kind::Save));
        let l = listed(&h, &mut rx, &path);
        assert_eq!((l.len(), l[0].len), (2, big.len() as u64));
        assert!(h.dir().join("blobs-zlib").join(&l[0].blob[..2]).join(&l[0].blob).is_file());
        h.blob(path.clone(), l[0].blob.clone());
        h.flush(Duration::from_secs(5));
        match next(&mut rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::Blob { result: Ok(bytes), .. })) => assert_eq!(bytes, big.as_bytes()),
            other => panic!("expected the blob, got {other:?}"),
        }
        // Off: nothing more is taken, lists still answer.
        h.set_settings(LocalHistoryConfig { enabled: false, ..Default::default() });
        h.capture(Capture::text(path.clone(), "two\n".into(), Kind::Save));
        assert!(h.before_delete(&path).is_none());
        assert_eq!(listed(&h, &mut rx, &path).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stored_snapshot_is_reported_and_a_same_one_is_not() {
        let dir = temp("stored");
        let (h, mut rx) = handle(&dir);
        let path = dir.join("a.txt");
        h.capture(Capture::text(path.clone(), "one\n".into(), Kind::Save));
        h.capture(Capture::text(path.clone(), "one\n".into(), Kind::Save));
        h.flush(Duration::from_secs(5));
        let mut stored = Vec::new();
        while let Ok(m) = rx.try_recv() {
            match m {
                AppMsg::LocalHistory(HistoryMsg::Stored { path }) => stored.push(path),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(stored, [path]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_list_through_a_symlink_keeps_the_path_asked_with() {
        let dir = temp("symlink");
        let real = dir.join("a.txt");
        std::fs::write(&real, "one\n").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (h, mut rx) = handle(&dir);
        h.capture(Capture::text(real.clone(), "one\n".into(), Kind::Save));
        // `listed` checks the answer names `link`, not the target.
        assert_eq!(listed(&h, &mut rx, &link).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn before_git_stores_changed_files_before_the_ack() {
        let dir = temp("git");
        let root = dir.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let repo = git2::Repository::init(&root).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        crate::git::repo::tests::isolate(&root);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        std::fs::write(root.join("clean.txt"), "c\n").unwrap();
        crate::git::repo::stage_all(&root).unwrap();
        crate::git::repo::commit(&root, "init").unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        let (h, _rx) = handle(&dir);
        h.before_git(&root, "git switch main").expect("an ack").wait();
        let hist = h.dir().to_path_buf();
        let a = store::list(&hist, &root.join("a.txt"));
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].label(), "Before git switch main");
        assert_eq!(store::read_blob(&hist, &a[0].blob).unwrap(), b"changed\n");
        assert_eq!(store::list(&hist, &root.join("new.txt")).len(), 1);
        assert!(store::list(&hist, &root.join("clean.txt")).is_empty(), "clean files are in git already");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn before_delete_walks_a_directory() {
        let dir = temp("delete");
        let d = dir.join("d");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("x.txt"), "x").unwrap();
        std::fs::write(d.join("sub/y.txt"), "y").unwrap();
        std::fs::write(d.join("bin"), b"\0\0").unwrap();
        let (h, _rx) = handle(&dir);
        h.before_delete(&d).expect("an ack").wait();
        let hist = h.dir().to_path_buf();
        assert_eq!(store::list(&hist, &d.join("x.txt"))[0].label(), "Before delete");
        assert_eq!(store::list(&hist, &d.join("sub/y.txt")).len(), 1);
        assert!(store::list(&hist, &d.join("bin")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ignoring_repo(dir: &Path) -> PathBuf {
        let root = dir.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git2::Repository::init(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "*.env\nlocal.toml\ntarget/\n").unwrap();
        root
    }

    #[test]
    fn before_delete_takes_ignored_files_after_shown_ones() {
        let dir = temp("delete-ignored");
        let d = ignoring_repo(&dir).join("d");
        std::fs::create_dir_all(d.join("conf")).unwrap();
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join("x.txt"), "x").unwrap();
        std::fs::write(d.join("a.env"), "SECRET=1\n").unwrap();
        std::fs::write(d.join("conf/local.toml"), "k = 1\n").unwrap();
        for i in 0..MAX_FILES + 10 {
            std::fs::write(d.join(format!("target/f{i}.txt")), format!("{i}\n")).unwrap();
        }
        let (h, _rx) = handle(&dir);
        h.before_delete(&d).expect("an ack").wait();
        let hist = h.dir().to_path_buf();
        let env = store::list(&hist, &d.join("a.env"));
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].label(), "Before delete");
        assert_eq!(store::list(&hist, &d.join("conf/local.toml")).len(), 1);
        assert_eq!(store::list(&hist, &d.join("x.txt")).len(), 1);
        let in_target = (0..MAX_FILES + 10).filter(|i| !store::list(&hist, &d.join(format!("target/f{i}.txt"))).is_empty()).count();
        assert_eq!(in_target, MAX_FILES - 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn files_in_ignored_folders_stop_at_their_byte_budget() {
        let dir = temp("delete-budget");
        let d = ignoring_repo(&dir).join("d");
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join("x.txt"), "x").unwrap();
        for i in 0..20 {
            std::fs::write(d.join(format!("target/f{i:02}.txt")), format!("{i:02}").repeat(500)).unwrap();
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let h = Handle::spawn(dir.join("history"), LocalHistoryConfig { max_file_kb: 1, ..Default::default() }, tx);
        h.before_delete(&d).expect("an ack").wait();
        let hist = h.dir().to_path_buf();
        assert_eq!(store::list(&hist, &d.join("x.txt")).len(), 1);
        let taken = (0..20).filter(|i| !store::list(&hist, &d.join(format!("target/f{i:02}.txt"))).is_empty()).count();
        // `IGNORED_DIR_BUDGET` (8) x 1024 bytes holds eight 1000-byte files, not nine.
        assert_eq!(taken, 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moved_carries_only_pairs_that_are_gone_and_arrived() {
        let dir = temp("moved");
        let (a, b, c, d) = (dir.join("a.txt"), dir.join("b.txt"), dir.join("c.txt"), dir.join("d.txt"));
        std::fs::write(&a, "one\n").unwrap();
        std::fs::write(&c, "two\n").unwrap();
        let (h, mut rx) = handle(&dir);
        h.capture(Capture::text(a.clone(), "one\n".into(), Kind::Save));
        h.capture(Capture::text(c.clone(), "two\n".into(), Kind::Save));
        // a -> b: the old path is still there (a copy), so not carried.
        std::fs::write(&b, "one\n").unwrap();
        // c -> d: really moved.
        std::fs::rename(&c, &d).unwrap();
        h.moved(vec![(a.clone(), b.clone()), (c.clone(), d.clone())]);
        h.flush(Duration::from_secs(5));
        match next(&mut rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::Moved { pairs })) => assert_eq!(pairs, [(c, d.clone())]),
            other => panic!("expected the move, got {other:?}"),
        }
        assert!(listed(&h, &mut rx, &b).is_empty());
        assert_eq!(listed(&h, &mut rx, &d).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rename_queued_after_a_capture_carries_it() {
        let dir = temp("rename");
        let (a, b, c) = (dir.join("a.txt"), dir.join("b.txt"), dir.join("c.txt"));
        std::fs::write(&a, "one\n").unwrap();
        let (h, mut rx) = handle(&dir);
        h.capture(Capture::text(a.clone(), "one\n".into(), Kind::Save));
        std::fs::rename(&a, &b).unwrap();
        h.rename(&a, &b);
        let l = listed(&h, &mut rx, &b);
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].kind, l[0].detail.as_deref()), (Kind::Renamed, a.to_str()));
        assert_eq!(l[1].label(), "Saved");
        // Off: nothing is carried.
        h.set_settings(LocalHistoryConfig { enabled: false, ..Default::default() });
        std::fs::rename(&b, &c).unwrap();
        h.rename(&b, &c);
        assert!(listed(&h, &mut rx, &c).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_disabled_handle_does_nothing() {
        let h = Handle::disabled();
        assert!(!h.enabled());
        assert!(h.before_git(Path::new("/"), "x").is_none());
        assert!(h.before_delete(Path::new("/")).is_none());
        h.capture(Capture::text(PathBuf::from("/a"), String::new(), Kind::Save));
        h.rename(Path::new("/a"), Path::new("/b"));
        assert!(!h.put_label(PathBuf::from("/a"), None, "v1".into()));
        let label =
            Entry { v: 1, path: "/a".into(), at: 1, blob: String::new(), len: 0, lines: 0, kind: Kind::Label, detail: None, since: None };
        h.remove_label("v1".into(), vec![(PathBuf::from("/a"), label)]);
        h.recent(Path::new("/"));
        // `capture`, `rename`, `remove_label` and `recent` have no observable effect without a worker; they are called to prove they do not panic.
        assert!(h.flush(Duration::from_millis(10)));
        assert!(!h.settings().enabled);
        assert_eq!(h.dir(), Path::new(""));
        h.set_settings(LocalHistoryConfig::default());
        assert!(!h.enabled());
        assert!(h.before_delete(Path::new("/")).is_none());
        assert!(!h.put_label_dir(PathBuf::from("/"), Vec::new(), "v1".into(), PathBuf::from("/")));
    }

    /// The next `Labelled` / `LabelRemoved` answer, after a flush.
    fn answer(h: &Handle, rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppMsg>) -> HistoryMsg {
        h.flush(Duration::from_secs(5));
        match next(rx) {
            Ok(AppMsg::LocalHistory(m @ (HistoryMsg::Labelled { .. } | HistoryMsg::LabelRemoved { .. }))) => m,
            other => panic!("expected a label answer, got {other:?}"),
        }
    }

    fn label_result(m: HistoryMsg) -> Result<usize, String> {
        match m {
            HistoryMsg::Labelled { result, .. } => result,
            other => panic!("expected Labelled, got {other:?}"),
        }
    }

    fn removed_result(m: HistoryMsg) -> Result<usize, String> {
        match m {
            HistoryMsg::LabelRemoved { result, .. } => result,
            other => panic!("expected LabelRemoved, got {other:?}"),
        }
    }

    #[test]
    fn a_label_is_answered_and_reads_the_disk_without_text() {
        let dir = temp("label");
        let a = dir.join("a.txt");
        std::fs::write(&a, "disk\n").unwrap();
        let (h, mut rx) = handle(&dir);
        assert!(h.put_label(a.clone(), None, "v1".into()));
        assert_eq!(label_result(answer(&h, &mut rx)), Ok(1));
        let l = listed(&h, &mut rx, &a);
        assert_eq!(l[0].label(), "Label: v1");
        assert_eq!(store::read_blob(h.dir(), &l[0].blob).unwrap(), b"disk\n");
        assert!(h.put_label(a.clone(), Some(CaptureText::Text("tab\n".into())), "v2".into()));
        assert_eq!(label_result(answer(&h, &mut rx)), Ok(1));
        let l = listed(&h, &mut rx, &a);
        assert_eq!((l[0].label(), store::read_blob(h.dir(), &l[0].blob).unwrap()), ("Label: v2".into(), b"tab\n".to_vec()));
        // Not stored, and why.
        h.put_label(dir.join("missing.txt"), None, "x".into());
        let e = label_result(answer(&h, &mut rx)).unwrap_err();
        assert!(e.contains("does not exist"), "{e}");
        std::fs::write(dir.join("bin"), b"a\0b").unwrap();
        h.put_label(dir.join("bin"), None, "x".into());
        let e = label_result(answer(&h, &mut rx)).unwrap_err();
        assert!(e.contains("binary"), "{e}");
        h.put_label(dir.clone(), None, "x".into());
        let e = label_result(answer(&h, &mut rx)).unwrap_err();
        assert!(e.contains("not a regular file"), "{e}");
        // Removal.
        let v2 = listed(&h, &mut rx, &a)[0].clone();
        h.remove_label("v2".into(), vec![(a.clone(), v2.clone())]);
        assert_eq!(removed_result(answer(&h, &mut rx)), Ok(1));
        let l = listed(&h, &mut rx, &a);
        assert_eq!(l.iter().map(Entry::label).collect::<Vec<_>>(), ["Label: v1"]);
        h.remove_label("v2".into(), vec![(a.clone(), v2)]);
        assert_eq!(removed_result(answer(&h, &mut rx)), Ok(0));
        // Off: no label is put, but one is still removed.
        h.set_settings(LocalHistoryConfig { enabled: false, ..Default::default() });
        assert!(!h.put_label(a.clone(), None, "v3".into()));
        h.remove_label("v1".into(), vec![(a.clone(), l[0].clone())]);
        assert_eq!(removed_result(answer(&h, &mut rx)), Ok(1));
        assert!(listed(&h, &mut rx, &a).is_empty());
        // A label of several files goes in one request.
        let b = dir.join("b.txt");
        std::fs::write(&b, "b\n").unwrap();
        h.set_settings(LocalHistoryConfig::default());
        for p in [&a, &b] {
            h.put_label(p.clone(), None, "both".into());
            assert_eq!(label_result(answer(&h, &mut rx)), Ok(1));
        }
        let both = vec![(a.clone(), listed(&h, &mut rx, &a)[0].clone()), (b.clone(), listed(&h, &mut rx, &b)[0].clone())];
        h.remove_label("both".into(), both);
        match answer(&h, &mut rx) {
            HistoryMsg::LabelRemoved { paths, name, result } => {
                assert_eq!((paths, name, result), (vec![a.clone(), b.clone()], "both".into(), Ok(2)))
            }
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_label_covers_open_tabs_and_files_with_history() {
        let dir = temp("label-dir");
        let (src, other) = (dir.join("src"), dir.join("other.txt"));
        std::fs::create_dir_all(&src).unwrap();
        let (open, known, bare) = (src.join("open.txt"), src.join("known.txt"), src.join("bare.txt"));
        for p in [&known, &bare, &other] {
            std::fs::write(p, "disk\n").unwrap();
        }
        let (h, mut rx) = handle(&dir);
        h.capture(Capture::text(known.clone(), "old\n".into(), Kind::Save));
        h.capture(Capture::text(other.clone(), "old\n".into(), Kind::Save));
        assert!(h.put_label_dir(src.clone(), vec![(open.clone(), CaptureText::Text("tab\n".into()))], "v1".into(), dir.clone()));
        assert_eq!(label_result(answer(&h, &mut rx)), Ok(2));
        let mut label = |p: &Path| listed(&h, &mut rx, p).into_iter().find(|e| e.kind == Kind::Label);
        let (o, k) = (label(&open).unwrap(), label(&known).unwrap());
        assert_eq!((o.label(), o.at), ("Label: v1".to_string(), k.at));
        assert_eq!(store::read_blob(h.dir(), &o.blob).unwrap(), b"tab\n");
        assert_eq!(store::read_blob(h.dir(), &k.blob).unwrap(), b"disk\n");
        assert!(label(&bare).is_none() && label(&other).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scan_queued_after_a_capture_sees_it() {
        let dir = std::fs::canonicalize(temp("recent")).unwrap();
        let (h, mut rx) = handle(&dir);
        let a = dir.join("p/a.txt");
        h.capture(Capture::text(a.clone(), "one\n".into(), Kind::Save));
        h.recent(&dir.join("p"));
        h.flush(Duration::from_secs(5));
        match next(&mut rx) {
            Ok(AppMsg::LocalHistory(HistoryMsg::Recent { scope, files })) => {
                assert_eq!(scope, dir.join("p"));
                assert_eq!(files.iter().map(|f| (f.path.clone(), f.state.clone())).collect::<Vec<_>>(), [(a, FileState::Deleted)]);
            }
            other => panic!("expected the scan, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_defaults_and_parsing() {
        let c = crate::config::Config::parse("[local_history]\nkeep_days = 0\n").unwrap().local_history;
        assert_eq!(c, LocalHistoryConfig { keep_days: 0, ..Default::default() });
        assert_eq!(LocalHistoryConfig::default().max_file_bytes(), 2048 * 1024);
        assert_eq!(LocalHistoryConfig::default().unsaved_every(), None);
        let every = |secs: &str| {
            crate::config::Config::parse(&format!("[local_history]\nsnapshot_unsaved_secs = {secs}\n"))
                .unwrap()
                .local_history
                .unsaved_every()
        };
        assert_eq!(every("5"), Some(Duration::from_secs(10)));
        assert_eq!(every("90"), Some(Duration::from_secs(90)));
    }
}
