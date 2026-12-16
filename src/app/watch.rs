//! Changes made outside jetl: starting the watcher and acting on its
//! batches (tree, git state, open buffers).

use std::path::{Path, PathBuf};

use super::App;
use crate::editor::DiskChange;
use crate::event::{AppMsg, Level};
use crate::files::watch::{self, Changes, Watcher};

/// Watches the symlink targets outside the root of the open tabs (see
/// [`App::watch_link_targets`]): the tab paths the targets were computed
/// from, the targets the newest watcher covers, and the watchers with the
/// targets each covers (the newest last; an older one is kept while it alone
/// covers a wanted target). A target only an older watcher covers is not in
/// `targets`, so the next tab change retries it.
#[derive(Debug, Default)]
pub(super) struct LinkWatch {
    tabs: Vec<PathBuf>,
    targets: Vec<PathBuf>,
    watchers: Vec<(Watcher, Vec<PathBuf>)>,
}

impl LinkWatch {
    #[cfg(test)]
    pub(super) fn targets(&self) -> &[PathBuf] {
        &self.targets
    }

    #[cfg(test)]
    pub(super) fn watching(&self) -> bool {
        !self.watchers.is_empty()
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.watchers.len()
    }
}

/// The held watchers to keep: every wanted target the new watcher does not cover stays covered by
/// at least one kept watcher, newest first. A watcher is kept whole, so two kept watchers may both
/// cover one target. Held order is kept in the result.
fn still_needed<W>(held: Vec<(W, Vec<PathBuf>)>, wanted: &[PathBuf], watched: &[PathBuf]) -> Vec<(W, Vec<PathBuf>)> {
    let mut uncovered: Vec<&PathBuf> = wanted.iter().filter(|p| !watched.contains(p)).collect();
    let mut kept = Vec::new();
    for (w, covered) in held.into_iter().rev() {
        if covered.iter().any(|p| uncovered.contains(&p)) {
            uncovered.retain(|u| !covered.contains(u));
            kept.push((w, covered));
        }
    }
    kept.reverse();
    kept
}

/// The canonical targets of the symlink tabs that lie outside the root, sorted and deduplicated.
fn link_targets(buffers: &[crate::editor::buffer::Buffer], root: &Path) -> Vec<PathBuf> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut targets: Vec<PathBuf> = buffers
        .iter()
        .filter_map(|b| b.path.as_deref())
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .filter(|t| !t.starts_with(&root))
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

impl App {
    /// (Re)start watching the current root, off the main thread; the
    /// previous watch stops. Without a watcher, focus gain refreshes instead.
    pub fn start_watcher(&mut self) {
        self.watcher = None;
        self.link_watch = LinkWatch::default();
        self.lsp_set_watch_files(self.config.files.watch);
        if !self.config.files.watch {
            return;
        }
        let (root, generation, tx) = (self.workspace.root.clone(), self.workspace.generation, self.bus_tx.clone());
        tokio::task::spawn_blocking(move || {
            let result = watch::start(&root, generation, tx.clone());
            let _ = tx.send(AppMsg::WatcherStarted { generation, result });
        });
    }

    /// Watch the targets outside the root of open symlink tabs, so a write
    /// there reaches `fs_changed` like an in-root change. Cheap per loop
    /// turn: it touches the file system only when the open tab paths changed.
    pub(crate) fn watch_link_targets(&mut self) {
        if !self.config.files.watch {
            self.link_watch = LinkWatch::default();
            return;
        }
        let tabs: Vec<PathBuf> = self.editor.buffers.iter().filter_map(|b| b.path.clone()).collect();
        if tabs == self.link_watch.tabs {
            return;
        }
        self.link_watch.tabs = tabs;
        let targets = link_targets(&self.editor.buffers, &self.workspace.root);
        if targets == self.link_watch.targets {
            // The wanted set is the newest watcher's: a watcher kept for a target that is no
            // longer wanted is released without starting a new one.
            if self.link_watch.watchers.len() > 1 {
                let newest = self.link_watch.watchers.pop();
                let mut watchers = still_needed(std::mem::take(&mut self.link_watch.watchers), &targets, &self.link_watch.targets);
                watchers.extend(newest);
                self.link_watch.watchers = watchers;
            }
            return;
        }
        if targets.is_empty() {
            self.link_watch.watchers.clear();
            self.link_watch.targets = targets;
        } else {
            // Start the new watcher before dropping the old ones, so a write to a retained
            // target is never unwatched. An old watcher stays while it alone covers a wanted
            // target whose folder the new one could not watch. The stored set is the new
            // watcher's, so such a target is retried on the next tab change. On failure keep
            // everything, so the next tab change retries.
            match watch::start_targets(&targets, self.workspace.generation, self.bus_tx.clone()) {
                Ok((w, watched)) => {
                    let mut watchers = still_needed(std::mem::take(&mut self.link_watch.watchers), &targets, &watched);
                    watchers.push((w, watched.clone()));
                    self.link_watch.watchers = watchers;
                    // A write between the tab's read and this registration, or a batch the
                    // replaced watcher still held, is caught here by the mtime check. A kept
                    // watcher never stopped, so only the new one's targets need it.
                    let tabs = linked_tabs(&self.editor.buffers, &watched);
                    self.link_watch.targets = watched;
                    self.disk_changed(tabs);
                }
                Err(e) => {
                    tracing::warn!("cannot watch symlink targets outside the project: {e:#}");
                }
            }
        }
    }

    pub(super) fn watcher_started(&mut self, result: anyhow::Result<Watcher>) {
        match result {
            Ok(w) => self.watcher = Some(w),
            Err(e) => {
                self.lsp_set_watch_files(false);
                self.notify(Level::Warn, format!("File watching unavailable ({e:#}); refreshing when the terminal regains focus"))
            }
        }
    }

    pub(super) fn fs_changed(&mut self, mut changes: Changes) {
        let renames = std::mem::take(&mut changes.renames);
        self.history_moved(renames);
        let events = std::mem::take(&mut changes.events);
        self.lsp_watched(events);
        if changes.git || !changes.paths.is_empty() {
            self.git.refresh_status();
        }
        if changes.git {
            self.git.load_branches();
            self.git.load_worktrees();
        }
        let yman_dir = self.yman.root.join(".yman");
        if changes.git || changes.paths.iter().any(|p| p.starts_with(&yman_dir)) {
            self.yman.refresh();
        }
        let parents: std::collections::HashSet<&Path> = changes.paths.iter().filter_map(|p| p.parent()).collect();
        if parents.into_iter().any(|d| self.project.lists(d)) {
            self.refresh_tree();
        }
        self.symbols_changed(&changes.paths);
        let run_file = crate::run::edit::project_file(&self.workspace.root);
        let launch_file = crate::dap::launch_json::path(&self.workspace.root);
        if changes.paths.iter().any(|p| [&run_file, &launch_file].iter().any(|f| p == *f || Some(p.as_path()) == f.parent())) {
            self.load_run_tasks();
            self.run_configs_file_changed();
        }
        self.coverage_fs_changed(&changes.paths);
        let linked = linked_tabs(&self.editor.buffers, &changes.paths);
        self.disk_changed(changes.paths.into_iter().chain(linked));
    }

    /// Route changed paths through each open tab: reload a clean one, raise the conflict for a dirty one.
    fn disk_changed(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            match self.editor.on_disk_change(&path) {
                DiskChange::None => {}
                DiskChange::Reload => self.read_changed(path),
                DiskChange::Conflict(i) => {
                    // Never replace a dialog or palette the user is working in.
                    if self.dialog.is_none() && self.palette.is_none() {
                        self.dialog = self.editor.conflict_dialog(i);
                    } else {
                        let name = &self.editor.buffers[i].name;
                        self.notify(Level::Warn, format!("{name} changed on disk; saving it will ask what to do"));
                    }
                }
            }
        }
    }

    /// Read a clean tab's file again; `disk_text` swaps it in.
    fn read_changed(&mut self, path: PathBuf) {
        let (generation, tx) = (self.workspace.generation, self.bus_tx.clone());
        tokio::task::spawn_blocking(move || {
            let mtime = crate::editor::buffer::file_mtime(&path);
            let result = std::fs::read(&path);
            let _ = tx.send(AppMsg::DiskText { generation, path, mtime, result });
        });
    }

    pub(super) fn disk_text(&mut self, path: PathBuf, mtime: Option<std::time::SystemTime>, result: std::io::Result<Vec<u8>>) {
        // Coarse mtimes: two writes inside one timestamp tick are not told apart.
        if mtime != crate::editor::buffer::file_mtime(&path) {
            // The file changed after this read began: its text is not the file's. Read it again.
            if self.editor.index_of(&path).is_some() {
                self.read_changed(path);
            }
            return;
        }
        let is_image = self.editor.index_of(&path).is_some_and(|i| self.editor.buffers[i].image.is_some());
        let result = match result {
            Ok(bytes) if is_image => {
                let mut sink = Vec::new();
                if self.editor.reload_clean_bytes(&path, bytes, mtime, &mut sink) {
                    tracing::info!("reloaded image {} after an outside change", path.display());
                }
                for c in sink {
                    self.history.capture(c);
                }
                return;
            }
            other => other,
        };
        let text = match result.map(String::from_utf8) {
            Ok(Ok(text)) => text,
            Ok(Err(_)) => return tracing::debug!("{} is no longer UTF-8; not reloaded", path.display()),
            Err(e) => return tracing::debug!("reload {}: {e}", path.display()),
        };
        let mut sink = Vec::new();
        if self.editor.reload_clean(&path, text, mtime, &mut sink) {
            tracing::info!("reloaded {} after an outside change", path.display());
        }
        for c in sink {
            self.history.capture(c);
        }
    }
}

/// Paths of open tabs that are symlinks resolving to one of the `changed` paths. The watcher reports a
/// write under the target's own name, never the link's, so such a tab would miss its change.
fn linked_tabs(buffers: &[crate::editor::buffer::Buffer], changed: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if changed.is_empty() {
        return out;
    }
    for p in buffers.iter().filter_map(|b| b.path.as_ref()) {
        let is_link = p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
        if !is_link || changed.contains(p) || out.contains(p) {
            continue;
        }
        let Ok(target) = std::fs::canonicalize(p) else { continue };
        // The root may be given in a non-canonical form; the file-name filter keeps `canonicalize` off most paths.
        let hit = changed
            .iter()
            .any(|c| *c == target || (c.file_name() == target.file_name() && std::fs::canonicalize(c).is_ok_and(|c| c == target)));
        if hit {
            out.push(p.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    // Mutations caught: keep every old watcher (fails b, c), drop every old watcher
    // (fails a, d), keep when the target is merely in `watched` (fails b), walk oldest
    // first (fails duplicates, overlap), never remove a kept watcher's paths from the
    // uncovered set (fails duplicates, overlap).
    #[test]
    fn still_needed_keeps_only_watchers_of_uncovered_targets() {
        let (a, b, c) = (p("/a"), p("/b"), p("/c"));
        let kept = |held: Vec<(u8, Vec<PathBuf>)>, wanted: &[PathBuf], watched: &[PathBuf]| -> Vec<u8> {
            still_needed(held, wanted, watched).into_iter().map(|(w, _)| w).collect()
        };
        let all = [a.clone(), b.clone(), c.clone()];
        assert_eq!(kept(vec![(1, vec![a.clone(), b.clone()])], &all, &[b.clone(), c.clone()]), vec![1]);
        assert!(kept(vec![(1, vec![a.clone(), b.clone()])], &all, &all).is_empty());
        assert!(kept(vec![(1, vec![p("/x")])], &[a.clone(), b.clone()], std::slice::from_ref(&a)).is_empty());
        assert_eq!(kept(vec![(1, vec![a.clone()]), (2, vec![b.clone()])], &[a.clone(), b.clone()], std::slice::from_ref(&a)), vec![2]);
        // duplicates: the newer watcher alone covers the uncovered target
        assert_eq!(kept(vec![(1, vec![a.clone()]), (2, vec![a.clone()])], &[a.clone(), b.clone()], std::slice::from_ref(&b)), vec![2]);
        // overlap
        assert_eq!(kept(vec![(1, vec![a.clone(), b.clone()]), (2, vec![a.clone(), c.clone()])], &all, &[b.clone(), c.clone()]), vec![2]);
        // order kept
        assert_eq!(kept(vec![(1, vec![a.clone()]), (2, vec![b.clone()])], &all, std::slice::from_ref(&c)), vec![1, 2]);
        // both kept: each covers its own uncovered target, and both cover `a`
        let held = vec![(1, vec![a.clone(), b.clone()]), (2, vec![a.clone(), c.clone()])];
        assert_eq!(kept(held, &all, &[]), vec![1, 2]);
    }
}
