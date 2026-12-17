//! Background results: `AppMsg` dispatch, git results, file loads.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{App, Ctx};
use crate::event::{AppMsg, Level};
use crate::files::ops::FsOp;
use crate::git::model::{InProgressKind, ProgressAction};
use crate::git::{BlobWhich, GitMsg, GitOp, GitRequest};
use crate::ui::dialog::{Dialog, DialogId};
use crate::ui::focus::PanelId;
use crate::ui::palette::Source;
use crate::util::seq::is_newest;
use crate::yman::{MutationDone, YmanMsg};

impl App {
    pub(super) fn handle_msg(&mut self, msg: AppMsg) {
        self.handle_msg_inner(msg);
        self.lsp_confirm_orphaned();
    }

    fn handle_msg_inner(&mut self, msg: AppMsg) {
        self.dirty_frame = true;
        match msg {
            AppMsg::ExitSignal { hangup } => self.exit_on_signal(hangup),
            AppMsg::ConfigChanged { files } => self.config_changed(files),
            AppMsg::FileLoaded { generation, path, mtime, result, focus, view } => {
                if generation != self.workspace.generation {
                    // Its queued revert, if any, already went with the root switch
                    // (`App::pending_reverts_dropped`); a `pending_revert` entry for the
                    // same path now belongs to the new root and is left alone.
                    tracing::debug!("dropping stale load of {}", path.display());
                } else if let Some(ticket) = view {
                    self.debug_file_loaded(ticket, path, mtime, result, focus);
                } else {
                    let fresh = self.editor.index_of(&path).is_none();
                    self.file_loaded(path.clone(), mtime, result, focus, None);
                    if fresh {
                        self.open_markdown_in_mode(&path);
                    }
                    // An explicit load of the preview's path (a double click during its read) promotes it.
                    if let Some(i) = self.editor.index_of(&path)
                        && self.editor.preview() == Some(self.editor.buffers[i].id)
                    {
                        self.editor.set_preview(None);
                    }
                }
            }
            AppMsg::PreviewLoaded { generation, ticket, path, mtime, result } => {
                if generation == self.workspace.generation && ticket == self.preview_ticket.load(Ordering::Relaxed) {
                    self.preview_loaded(path, mtime, result)
                } else {
                    tracing::debug!("dropping stale preview load of {}", path.display())
                }
            }
            AppMsg::Git(m) => self.on_git_msg(m),
            AppMsg::Yman(m) => {
                match m {
                    YmanMsg::Mutation { generation, done } if generation != self.yman.generation => {
                        self.stale_yman_mutation(generation, done)
                    }
                    m => {
                        if let Some(done) = self.yman.on_msg(m) {
                            self.finish_yman_mutation(done);
                        }
                    }
                }
                self.refresh_new_task_tags();
            }
            AppMsg::Worktrees { generation, seq, result } => {
                // Newest load only (util::seq::is_newest).
                if generation == self.workspace.generation && is_newest(seq, self.git.worktrees_seq.current()) {
                    self.worktrees.set_list(result, &self.workspace.root);
                } else {
                    tracing::debug!("dropping stale worktree list");
                }
            }
            AppMsg::Notify(level, text) => self.notify(level, text),
            AppMsg::SessionLoaded { generation, session, files } => self.session_loaded(generation, *session, files),
            AppMsg::BranchSetLoaded { generation, seq, set, files } => self.branch_set_loaded(generation, seq, set, files),
            AppMsg::TreeLoaded { generation, seq, dirs } => {
                if generation == self.workspace.generation {
                    if let Some(req) = self.project.finish_refresh(seq, dirs) {
                        self.spawn_tree_refresh(req);
                    }
                } else {
                    tracing::debug!("dropping stale tree listing");
                }
            }
            AppMsg::FileIndex { generation, seq, files } => self.file_index_loaded(generation, seq, files),
            AppMsg::Symbols { generation, seq, batch } => self.symbols_loaded(generation, seq, batch),
            AppMsg::ImportEdges { generation, edges } => self.import_edges_loaded(generation, edges),
            AppMsg::HierarchyIndexChildren { generation, tree, node, children } => {
                self.hierarchy_index_answer(generation, tree, node, children)
            }
            AppMsg::Scip { generation, seq, result } => self.scip_loaded(generation, seq, result),
            AppMsg::Coverage { generation, seq, result } => self.coverage_loaded(generation, seq, result),
            AppMsg::PaletteFiltered { generation, seq, rows } => self.palette_filtered(generation, seq, rows),
            AppMsg::Dependencies { generation, seq, report } => self.dependencies_checked(generation, seq, report),
            AppMsg::RecentProjects { seq, version, roots, error } => self.recent_projects_loaded(seq, version, roots, error),
            AppMsg::Layouts { version, layouts, error, done } => self.layouts_loaded(version, layouts, error, done),
            AppMsg::Macros { version, macros, error, done } => self.macros_loaded(version, macros, error, done),
            AppMsg::RenamePreview { generation, seq, result } => self.rename_preview_done(generation, seq, *result),
            AppMsg::FallbackUsages(f) => self.fallback_usages_done(*f),
            AppMsg::Find { generation, batch } if generation == self.workspace.generation => self.find.on_batch(batch),
            AppMsg::Todo { generation, batch } if generation == self.workspace.generation => self.todo.on_batch(batch),
            AppMsg::SearchTab { generation, tab, batch } if generation == self.workspace.generation => {
                self.editor.search_tab_batch(tab, batch);
            }
            AppMsg::ReplaceDone { generation, files, matches, errors } if generation == self.workspace.generation => {
                self.replace_done(files, matches, errors)
            }
            AppMsg::Find { .. } | AppMsg::SearchTab { .. } | AppMsg::ReplaceDone { .. } => tracing::debug!("dropping stale find result"),
            AppMsg::Todo { .. } => tracing::debug!("dropping stale TODO batch"),
            // Messages of a previous root are dropped; a stale watcher stops
            // when its message is dropped.
            AppMsg::FsChanged { generation, changes } if generation == self.workspace.generation => self.fs_changed(changes),
            AppMsg::WatcherStarted { generation, result } if generation == self.workspace.generation => self.watcher_started(result),
            AppMsg::LspWatched { generation, events } if generation == self.workspace.generation => self.lsp_watched(events),
            AppMsg::LspWatcherStarted { generation, dirs, result } if generation == self.workspace.generation => {
                self.lsp_watcher_started(dirs, result)
            }
            AppMsg::DiskText { generation, path, mtime, result } if generation == self.workspace.generation => {
                self.disk_text(path, mtime, result)
            }
            AppMsg::CleanTexts { generation, seq, texts } if generation == self.workspace.generation => self.clean_texts(seq, texts),
            AppMsg::FsChanged { .. }
            | AppMsg::WatcherStarted { .. }
            | AppMsg::LspWatched { .. }
            | AppMsg::LspWatcherStarted { .. }
            | AppMsg::DiskText { .. }
            | AppMsg::CleanTexts { .. } => {
                tracing::debug!("dropping stale watcher message");
            }
            AppMsg::FsOpDone { generation, op, is_dir, result } if generation == self.workspace.generation => {
                self.fs_op_done(op, is_dir, result)
            }
            // The tree and tabs are a previous root's, but the store (and the
            // Local History window) is global.
            AppMsg::FsOpDone { op: FsOp::Rename { from, to, .. }, result: Ok(()), .. } => self.history_renamed(&from, &to),
            AppMsg::FsOpDone { op, .. } => tracing::debug!("dropping file operation result of a previous root: {op:?}"),
            AppMsg::Paste { generation, seq, result } => self.paste_done(generation, seq, result),
            AppMsg::Compared { generation, seq, title, key, result } => self.compared(generation, seq, title, key, result),
            AppMsg::Formatted { generation, id, seq, result } => self.format_done(generation, id, seq, result),
            AppMsg::Piped { generation, id, seq, result } => self.pipe_done(generation, id, seq, result),
            AppMsg::RunOutput { generation, run, lines } => self.run_output(generation, run, lines),
            AppMsg::RunExited { generation, run, end } => self.run_exited(generation, run, end),
            AppMsg::RunTasks { generation, seq, tasks, error, warnings } => self.run_tasks_loaded(generation, seq, tasks, error, warnings),
            AppMsg::TerminalOutput { generation, id } => self.terminal_output(generation, id),
            AppMsg::Lsp(m) => self.lsp_msg(m),
            AppMsg::Dap(m) => self.dap_msg(m),
            AppMsg::DebugOutput { generation, session, lines } => self.debug_output(generation, session, lines),
            AppMsg::DebugAdapterMemory { generation, session, kb } => self.debug_adapter_memory_read(generation, session, kb),
            AppMsg::DebugReady { generation, seq, result } => self.debug_ready(generation, seq, *result),
            AppMsg::DebugProcesses { generation, seq, items, ptrace_scope } => self.debug_processes(generation, seq, items, ptrace_scope),
            AppMsg::DebugBuilt { generation, seq, end, artifacts } => self.debug_built(generation, seq, end, artifacts),
            AppMsg::Locations { generation, seq, title, items } => self.locations_loaded(generation, seq, title, items),
            AppMsg::QuickDefinition { generation, tag, heading, code, lang } => {
                self.quick_definition_loaded(generation, tag, heading, code, lang)
            }
            AppMsg::RecentLocations { generation, seq, items } => self.recent_locations_loaded(generation, seq, items),
            AppMsg::EditsApplied { generation, origin, done, errors, ops, failed, open, then }
                if generation == self.workspace.generation =>
            {
                self.edits_applied(origin, done, errors, ops, failed, open, then)
            }
            // As for FsOpDone: only the global history store follows.
            AppMsg::EditsApplied { ops, .. } => {
                for (op, _) in ops {
                    if let FsOp::Rename { from, to, .. } = op {
                        self.history_renamed(&from, &to);
                    }
                }
                tracing::debug!("dropping a workspace edit report of a previous root");
            }
            AppMsg::LocalHistory(m) => self.history_msg(m),
        }
    }

    pub(super) fn on_git_msg(&mut self, mut msg: GitMsg) {
        if let GitMsg::OpDone { id, renames, .. } = &mut msg {
            self.git.finish(*id);
            // Absolute paths and a move that happened: carried even when the
            // root switched meanwhile.
            let renames = std::mem::take(renames);
            self.history_moved(renames);
        }
        if msg.generation() != self.workspace.generation {
            // A failed operation of a previous root still reports; nothing else of it runs.
            if let GitMsg::OpDone { generation, label, ok: false, output, .. } = msg {
                let root = self.old_root(generation);
                self.notify(Level::Error, format!("{label} in {root}: {}", error_line(&output)));
            } else {
                tracing::debug!("dropping stale git result");
            }
            return;
        }
        match msg {
            GitMsg::Status { seq, result, .. } => {
                self.git.status_done();
                let prev_head = self.git.snapshot().map(|s| s.head.clone());
                let prev_sel = self.git_panel.selected_change(&self.git);
                if !self.git.apply_status(seq, result) {
                    return;
                }
                let mut cx = ctx!(self);
                self.git_panel.status_changed(prev_sel, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
                self.offer_conflicts();
                self.offer_next_conflict();
                let snap = self.git.snapshot();
                // A new HEAD changes every gutter base.
                if snap.map(|s| s.head.clone()) != prev_head {
                    for (p, base) in self.editor.open_bases() {
                        self.git.load_blob(p, BlobWhich::Head, base);
                    }
                    for (p, base) in self.editor.blame_bases() {
                        self.git.load_blame(p, base);
                    }
                }
                // The editor set follows the branch (also a new branch on the same commit).
                self.sync_branch_set();
            }
            GitMsg::Blob { seq, path, which: BlobWhich::Head, text, .. } => {
                self.editor.set_diff_base(&path, seq, text);
                self.editor.update_gutters();
            }
            GitMsg::Blob { .. } => {}
            GitMsg::Diff { key, result, .. } => {
                self.editor.set_diff(&key, &result);
                self.git_panel.set_diff(&key, result)
            }
            GitMsg::Branches { seq, result, .. } => {
                // Newest load only (util::seq::is_newest).
                if !is_newest(seq, self.git.branches_seq.current()) {
                    tracing::debug!("dropping older branch list");
                    return;
                }
                let worktree = std::mem::take(&mut self.worktrees.pending_existing);
                let palette = self.palette.as_mut().filter(|p| p.wants(Source::Branches));
                match result {
                    Ok(list) => {
                        if let Some(p) = palette {
                            p.set_branches(list.clone());
                        }
                        self.git_panel.branches = list;
                        self.branches_error_shown = false;
                        if worktree {
                            self.open_existing_branch_dialog();
                        }
                    }
                    // The worktree flow asked for this list; an open palette
                    // reloads it on every refresh, so it reports once.
                    Err(e) if worktree || (palette.is_some() && !self.branches_error_shown) => {
                        self.branches_error_shown = true;
                        self.notify(Level::Error, format!("Branches: {e:#}"));
                    }
                    Err(_) => {}
                }
            }
            GitMsg::Log { skip, filter, result, .. } => {
                let mut cx = ctx!(self);
                self.git_panel.set_log(skip, &filter, result, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            GitMsg::CommitsDiff { title, spans, result, .. } => match result {
                Ok(text) => self.open_patch(title, spans, text),
                Err(e) => self.notify(Level::Error, format!("Diff: {e:#}")),
            },
            GitMsg::CommitDetails { sha, result, .. } => {
                self.git_panel.set_details(&sha, result, self.git.snapshot().map_or(self.workspace.root.as_path(), |s| s.workdir.as_path()))
            }
            GitMsg::CommitsFiles { tab: Some(title), result, .. } => match result {
                Ok(rows) => self.open_diff_tab(title, rows.into_iter().map(|(_, k)| k).collect(), 0),
                Err(e) => self.notify(Level::Error, format!("Diff: {e:#}")),
            },
            GitMsg::CommitsFiles { spans, tab: None, result, .. } => self.git_panel.set_log_files(
                &spans,
                result,
                self.git.snapshot().map_or(self.workspace.root.as_path(), |s| s.workdir.as_path()),
            ),
            GitMsg::PushRemote { branch, result, .. } => self.push_remote_known(branch, result),
            GitMsg::RebasePlan { result, .. } => self.rebase_plan_loaded(result),
            GitMsg::HeadMessage { seq, result, .. } => {
                // Newest load only (util::seq::is_newest).
                if !is_newest(seq, self.git.head_message_seq.current()) {
                    tracing::debug!("dropping older head message");
                    return;
                }
                if let Err(e) = self.git_panel.set_head_message(result) {
                    self.notify(Level::Warn, e);
                }
            }
            GitMsg::CommitMessages { messages, .. } => self.git_panel.set_history(messages),
            GitMsg::Blame { seq, path, result, .. } => {
                if let Some(e) = self.editor.set_blame(&path, seq, result) {
                    self.notify(Level::Warn, e);
                }
                self.editor.update_gutters();
            }
            GitMsg::Stashes { seq, result, .. } => {
                // Newest load only (util::seq::is_newest).
                if !is_newest(seq, self.git.stashes_seq.current()) {
                    tracing::debug!("dropping older stash list");
                    return;
                }
                let mut cx = ctx!(self);
                self.git_panel.set_stashes(result, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            GitMsg::Shelf { version, result, done, .. } => {
                let mut cx = ctx!(self);
                self.git_panel.set_shelf(version, result, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
                if let Some(text) = done {
                    self.notify(Level::Info, text);
                }
            }
            GitMsg::ShelfPatch { id, title, result, .. } => match result {
                Ok(text) => {
                    let top = format!("shelf:{}:{id}", self.shelf_dir().display());
                    self.open_patch(title, vec![crate::git::model::DiffSpan { base: None, top, header: String::new() }], text);
                }
                Err(e) => self.notify(Level::Error, e),
            },
            GitMsg::Conflict { path, result, .. } => self.conflict_loaded(path, result),
            GitMsg::OpDone { op, label, ok, output, .. } => self.git_op_done(op, label, ok, output),
        }
    }

    /// A push failed for lack of an upstream: confirm the configured or only
    /// remote, or let the user pick one of several.
    fn push_remote_known(&mut self, branch: String, result: anyhow::Result<crate::git::repo::PushRemote>) {
        use crate::git::repo::PushRemote;
        match result {
            Ok(PushRemote::One(remote)) => {
                let msg = format!("Branch '{branch}' has no upstream.\nPush it and set the upstream to {remote}/{branch}?");
                self.dialog = Some(Dialog::confirm(DialogId::PushSetUpstream { branch, remote }, "Push", &msg, &["Push", "Cancel"]));
            }
            Ok(PushRemote::Choose(remotes)) => {
                let msg = format!("Branch '{branch}' has no upstream. Push it to:");
                self.dialog =
                    Some(Dialog::choice(DialogId::PushUpstreamRemote { branch, remotes: remotes.clone() }, "Push", &msg, remotes));
            }
            Ok(PushRemote::NoRemote) => {
                self.notify(Level::Error, "No remote configured; nothing to push to. Add one with `git remote add origin <url>`.")
            }
            Err(e) => self.notify(Level::Error, format!("Push: {e:#}")),
        }
    }

    /// The root `generation` ran under, for a toast about its late result.
    fn old_root(&self, generation: u64) -> String {
        self.workspace.root_of(generation).map(|r| r.display().to_string()).unwrap_or_else(|| "a previous project".to_string())
    }

    /// A yman write of a previous root: only a failure reports.
    fn stale_yman_mutation(&mut self, generation: u64, done: MutationDone) {
        match done.result {
            Err(e) => {
                let root = self.old_root(generation);
                self.notify(Level::Error, format!("{} in {root}: {}", done.label, e.message()));
            }
            Ok(_) => tracing::debug!("dropping stale yman write of {}", done.label),
        }
    }

    pub(super) fn git_op_done(&mut self, op: GitOp, label: String, ok: bool, output: String) {
        self.git_panel.log_op(&label, ok, &output);
        if self.worktree_op_done(&op, ok, &output) {
            // Reported (or a follow-up dialog opened) by the worktree flow.
        } else if ok {
            match &op {
                GitOp::Commit { push, amend } => {
                    self.git_panel.committed();
                    self.git.load_messages();
                    self.notify(Level::Info, format!("{} {output}", if *amend { "Amended" } else { "Committed" }));
                    if *push {
                        self.git_request(GitRequest::Push);
                    }
                }
                GitOp::Push | GitOp::PushUpstream(_) => self.notify(Level::Info, "Pushed"),
                GitOp::Pull => self.notify(Level::Info, "Pulled"),
                GitOp::Fetch => self.notify(Level::Info, "Fetched"),
                GitOp::Init => self.notify(Level::Info, "Initialized a Git repository"),
                GitOp::Switch(b) => self.notify(Level::Info, format!("Switched to {b}")),
                GitOp::NewBranch(b) => self.notify(Level::Info, format!("Created and switched to {b}")),
                GitOp::Checkout(sha) => self.notify(Level::Info, format!("Checked out {} (detached HEAD)", short(sha))),
                GitOp::CherryPick(sha) => self.notify(Level::Info, format!("Cherry-picked {}", short(sha))),
                GitOp::Revert(sha) => self.notify(Level::Info, format!("Reverted {}", short(sha))),
                GitOp::Reset { sha, mode } => self.notify(Level::Info, format!("Reset to {} ({})", short(sha), mode.name())),
                GitOp::Merge(b) => self.notify(Level::Info, format!("Merged {b}")),
                GitOp::Rebase(b) => self.notify(Level::Info, format!("Rebased onto {b}")),
                GitOp::InteractiveRebase(_) => self.notify(Level::Info, "Interactive rebase done"),
                GitOp::Progress { kind, action } => self.notify(Level::Info, action.done(*kind)),
                GitOp::RenameBranch(b) => self.notify(Level::Info, format!("Renamed the branch to {b}")),
                GitOp::DeleteBranch { name, .. } => self.notify(Level::Info, format!("Deleted branch {name}")),
                GitOp::Tag(t) => self.notify(Level::Info, format!("Created tag {t}")),
                GitOp::DeleteTag(t) => self.notify(Level::Info, format!("Deleted tag {t}")),
                GitOp::Discard | GitOp::Stash | GitOp::Shelve(_) | GitOp::Unshelve(_) => self.notify(Level::Info, output.clone()),
                GitOp::Resolve(rel) => {
                    if !output.is_empty() {
                        self.notify(Level::Info, output.clone());
                    }
                    self.resolved_conflict = Some(rel.clone());
                }
                GitOp::Stage | GitOp::Unstage => {}
                GitOp::WorktreeAdd { .. } | GitOp::WorktreeRemove { .. } | GitOp::WorktreePrune => {}
            }
            if op.touches_worktree() {
                self.reload_clean_tabs();
            }
        } else if op == GitOp::Push && (output.contains("has no upstream branch") || output.contains("No configured push destination")) {
            // No upstream (one remote) or no default remote (several): ask
            // where to push once the remote is known (GitMsg::PushRemote).
            self.git.load_push_remote(self.branch_label().unwrap_or_default());
        } else if let GitOp::DeleteBranch { name, force: false } = &op
            && output.contains("not fully merged")
        {
            let msg = format!("Branch '{name}' is not fully merged.\nDelete it anyway? Commits only it has may be lost.");
            let id = DialogId::DeleteBranch { name: name.clone(), force: true };
            self.dialog = Some(Dialog::confirm(id, "Delete Branch", &msg, &["Force Delete", "Cancel"]));
        } else if matches!(op, GitOp::Unshelve(_)) && output.contains("with conflicts") {
            // Git left conflict markers and U files; the next status opens Resolve Conflicts.
            self.notify(
                Level::Warn,
                "The shelved changes conflict with your files: resolve the U files (Git > Resolve Conflicts); the shelf entry is kept",
            );
            self.pending_conflicts = true;
        } else if matches!(
            op,
            GitOp::Merge(_)
                | GitOp::Rebase(_)
                | GitOp::InteractiveRebase(_)
                | GitOp::CherryPick(_)
                | GitOp::Revert(_)
                | GitOp::Stash
                | GitOp::Progress { action: ProgressAction::Continue | ProgressAction::Skip, .. }
        ) && output.contains("CONFLICT")
        {
            // Conflicted files show as U in the Commit tab; the next status
            // opens Resolve Conflicts.
            let what = match &op {
                GitOp::Rebase(_) | GitOp::InteractiveRebase(_) | GitOp::Progress { kind: InProgressKind::Rebase, .. } => {
                    "Rebase stopped on conflicts: resolve the U files (Git > Resolve Conflicts), then Git > Continue Operation (or Abort Operation)"
                }
                GitOp::Merge(_) => {
                    "Merge stopped on conflicts: resolve the U files (Git > Resolve Conflicts), then Git > Continue Operation (or Abort Operation)"
                }
                GitOp::Stash => {
                    "The stash conflicts with your files: resolve the U files (Git > Resolve Conflicts); the stash entry is kept, drop it when done"
                }
                _ => {
                    "Stopped on conflicts: resolve the U files (Git > Resolve Conflicts), then Git > Continue Operation (or Abort Operation)"
                }
            };
            self.notify(Level::Warn, what);
            self.pending_conflicts = true;
        } else if matches!(
            op,
            GitOp::Commit { .. } | GitOp::Stage | GitOp::Unstage | GitOp::Discard | GitOp::Stash | GitOp::Shelve(_) | GitOp::Unshelve(_)
        ) {
            self.notify(Level::Error, error_line(&output));
        } else {
            self.notify(Level::Error, format!("{label}: {}", error_line(&output)));
        }
        self.refresh_tree();
        self.git.refresh_status();
        self.git.load_branches();
        self.git.load_stashes();
        self.git.load_shelf(self.shelf_dir());
        // Branch switches and worktree operations both change the list.
        self.git.load_worktrees();
        if self.git_panel.log_loaded() && !matches!(op, GitOp::Stage | GitOp::Unstage) {
            let mut cx = ctx!(self);
            self.git_panel.request_log(&mut cx);
            let fx = cx.effects;
            self.apply_effects(fx);
        }
    }

    /// Point git at a new project root (worktree switch): bump the
    /// generation so in-flight results are dropped, forget the old state,
    /// and load the new one.
    pub fn git_root_changed(&mut self, root: PathBuf) {
        self.git.set_root(root, self.workspace.generation);
        self.git_panel.reset();
        self.resolved_conflict = None;
        for b in &mut self.editor.buffers {
            b.diff_base = None;
            b.gutter.clear();
        }
        self.git.refresh_status();
        self.git.load_branches();
        self.git.load_messages();
        self.git.load_stashes();
        self.git.load_shelf(self.shelf_dir());
        for (p, base) in self.editor.open_bases() {
            self.git.load_blob(p, BlobWhich::Head, base);
        }
        if self.git_panel.tab == crate::git::panel::GitTab::Log {
            let mut cx = ctx!(self);
            self.git_panel.request_log(&mut cx);
            let fx = cx.effects;
            self.apply_effects(fx);
        }
    }

    /// Show a Git window tab (session restore), loading the log if needed.
    pub fn set_git_tab(&mut self, tab: crate::git::panel::GitTab) {
        let mut cx = ctx!(self);
        self.git_panel.set_tab(tab, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    /// Open a file with the caret at a 0-based line and char column.
    pub fn open_file_at(&mut self, path: PathBuf, line: usize, col: usize) {
        self.open_file_goto(path, GotoTarget::Char { line, col });
    }

    /// Open a file with the caret at an LSP position (0-based line, UTF-16
    /// column), converted against the text once it is loaded.
    pub fn open_file_at_utf16(&mut self, path: PathBuf, pos: lsp_types::Position) {
        self.open_file_goto(path, GotoTarget::Utf16(pos));
    }

    fn open_file_goto(&mut self, path: PathBuf, target: GotoTarget) {
        if self.editor.merge_active() {
            return self.notify(Level::Info, crate::editor::merge::BUSY);
        }
        if self.editor.index_of(&path).is_some() {
            self.open_file(path, true);
            self.goto_target(target);
        } else {
            self.pending_goto = Some((path.clone(), target));
            self.open_file(path, true);
        }
    }

    /// Put the active buffer's caret at `target` (remembered for back).
    pub(super) fn goto_target(&mut self, target: GotoTarget) {
        let (line, col) = self.target_line_col(target);
        self.editor.goto_line(line + 1, col + 1);
    }

    /// `target` in the active buffer as a 0-based line and char column.
    fn target_line_col(&self, target: GotoTarget) -> (usize, usize) {
        match target {
            GotoTarget::Char { line, col } => (line, col),
            GotoTarget::Utf16(pos) => match self.editor.active_buffer() {
                Some(b) => crate::editor::selection::pos_to_line_col(b.rope(), crate::lsp::pos::char_index(b.rope(), pos)),
                None => (0, 0),
            },
        }
    }

    /// Open a patch tab (Git Log Show Diff as Patch) and focus the editor.
    pub(super) fn open_patch(&mut self, title: String, spans: Vec<crate::git::model::DiffSpan>, text: String) {
        if self.editor.merge_active() {
            return self.notify(Level::Info, crate::editor::merge::BUSY);
        }
        self.editor.open_patch(&title, spans, &text);
        self.focus.set(PanelId::Editor);
    }

    /// Open a diff tab (Git window Ctrl+D) with the Git window's layout and focus the editor.
    pub(super) fn open_diff_tab(&mut self, title: String, files: Vec<crate::git::model::DiffKey>, at: usize) {
        if self.editor.merge_active() {
            return self.notify(Level::Info, crate::editor::merge::BUSY);
        }
        if files.is_empty() {
            return self.notify(Level::Info, "No changes to show");
        }
        self.editor.diff_opts = self.git_panel.diff_opts();
        let mut cx = ctx!(self);
        self.editor.open_diff_tab(&title, files, at, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
        self.focus.set(PanelId::Editor);
    }

    /// Open a file: reuse the tab when already open, otherwise read it off
    /// the main loop and finish in `file_loaded`.
    pub fn open_file(&mut self, path: PathBuf, focus: bool) {
        if self.editor.merge_active() {
            return self.notify(Level::Info, crate::editor::merge::BUSY);
        }
        if let Some(i) = self.editor.index_of(&path) {
            // An explicit open promotes the preview tab.
            if self.editor.preview() == Some(self.editor.buffers[i].id) {
                self.editor.set_preview(None);
            }
            let mut cx = ctx!(self);
            self.editor.activate(i, &mut cx);
            if focus {
                self.focus.set(PanelId::Editor);
            }
            return;
        }
        self.read_file(path, focus, None);
    }

    /// Reads a file off the main loop, for `file_loaded` or, with a ticket, `debug_file_loaded`.
    pub(super) fn read_file(&self, path: PathBuf, focus: bool, view: Option<u64>) {
        let (tx, generation) = (self.bus_tx.clone(), self.workspace.generation);
        tokio::task::spawn_blocking(move || {
            let mtime = crate::editor::buffer::file_mtime(&path);
            let result = std::fs::read(&path);
            let _ = tx.send(AppMsg::FileLoaded { generation, path, mtime, result, focus, view });
        });
    }

    /// Open `path` as the preview tab without taking focus: an open tab is only activated,
    /// otherwise the file is read off the main loop and finished in `preview_loaded`.
    /// Every request takes a new ticket, so only the newest one's result is kept, and a read
    /// that is already superseded when its turn comes does not touch the disk. Nothing happens
    /// once the Project panel has lost focus.
    pub(super) fn preview_file(&mut self, path: PathBuf) {
        if self.editor.merge_active() {
            return;
        }
        let ticket = self.preview_ticket.fetch_add(1, Ordering::Relaxed) + 1;
        if !self.focus.is(PanelId::Project) {
            return;
        }
        if let Some(i) = self.editor.index_of(&path) {
            let mut cx = ctx!(self);
            self.editor.activate(i, &mut cx);
            return;
        }
        let (tx, generation, latest) = (self.bus_tx.clone(), self.workspace.generation, Arc::clone(&self.preview_ticket));
        tokio::task::spawn_blocking(move || {
            if let Some(msg) = read_preview(generation, ticket, &latest, path) {
                let _ = tx.send(msg);
            }
        });
    }

    /// Finish a preview read. Kept only while the key is on, the Project panel has focus and the
    /// Project tree still selects `path`, so a run of arrow keys leaves no stray tabs. The new tab is marked
    /// as the preview and the previous preview is closed only as `Editor::preview()`
    /// returns it, that is clean and never edited, so no unsaved work is lost.
    pub(super) fn preview_loaded(&mut self, path: PathBuf, mtime: Option<std::time::SystemTime>, result: std::io::Result<Vec<u8>>) {
        if !(self.config.files.preview_on_select
            && self.focus.is(PanelId::Project)
            && !self.editor.merge_active()
            && self.project.selected_row().is_some_and(|r| r.path == path))
        {
            return;
        }
        if let Some(i) = self.editor.index_of(&path) {
            let mut cx = ctx!(self);
            self.editor.activate(i, &mut cx);
            return;
        }
        self.file_loaded(path.clone(), mtime, result, false, None);
        let Some(i) = self.editor.index_of(&path) else { return };
        let id = self.editor.buffers[i].id;
        let prev = self.editor.preview();
        self.editor.set_preview(Some(id));
        if let Some(p) = prev.filter(|p| *p != id)
            && let Some(j) = self.editor.index_of_id(p)
        {
            self.editor.force_close(j);
        }
    }

    /// Opens the read-only image tab for bytes that decoded as an image.
    fn image_loaded(&mut self, path: PathBuf, mtime: Option<std::time::SystemTime>, image: crate::ui::image::Image, focus: bool) {
        let fresh = self.editor.index_of(&path).is_none();
        let i = self.editor.open_image(path.clone(), image, &self.theme);
        if fresh && mtime.is_some() {
            // The stamp of the read, not of the file now (see `file_loaded`).
            self.editor.buffers[i].disk_mtime = mtime;
        }
        // A text revert cannot apply to an image.
        self.pending_revert_failed(&path);
        self.pending_goto.take_if(|(p, _)| *p == path);
        self.editor.enforce_tab_limit();
        if focus {
            self.focus.set(PanelId::Editor);
        }
    }

    /// `target` is where the debugger wants the caret, and `None` takes `pending_goto`.
    pub(super) fn file_loaded(
        &mut self,
        path: PathBuf,
        mtime: Option<std::time::SystemTime>,
        result: std::io::Result<Vec<u8>>,
        focus: bool,
        target: Option<GotoTarget>,
    ) {
        let generation = self.workspace.generation;
        let template = self.pending_template.take_if(|p| p.path == path && p.generation == generation).map(|p| p.body);
        let bytes = match result {
            Ok(b) => b,
            Err(e) => {
                self.notify(Level::Error, format!("open {}: {e}", path.display()));
                self.pending_revert_failed(&path);
                return;
            }
        };
        if self.editor.merge_active() {
            self.notify(Level::Info, format!("{} not opened: {}", path.display(), crate::editor::merge::BUSY));
            return self.pending_revert_failed(&path);
        }
        // By content, never by extension: a corrupt image or a text file named `.png` goes on as before.
        let bytes = match crate::ui::image::decode(&bytes) {
            Ok(image) => return self.image_loaded(path, mtime, image, focus),
            Err(_) => bytes,
        };
        let Some((text, lossy)) = self.decode_file(&path, bytes) else {
            return self.pending_revert_failed(&path);
        };
        let fresh = self.editor.index_of(&path).is_none();
        let i = self.editor.open_text(path.clone(), &text, lossy, &self.theme);
        if fresh && mtime.is_some() {
            // The stamp of the read, not of the file now: a write since then must stay visible to `changed_on_disk`.
            // No stamp (the file could not be stamped) leaves the one `open_text` took.
            self.editor.buffers[i].disk_mtime = mtime;
        }
        if let Some(body) = template {
            self.template_apply(&body);
        }
        if self.is_conflicted(&path) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.notify(Level::Info, format!("{name} has conflicts: Git > Resolve Conflicts"));
        }
        self.editor.enforce_tab_limit();
        if let Some(pending) = self.pending_revert.remove(&path) {
            match pending {
                super::history::PendingRevert::Text(text) => self.apply_revert(&path, &text),
                super::history::PendingRevert::Member(text) => self.apply_revert_with(&path, &text, true),
                super::history::PendingRevert::Changes(rev) => self.apply_changes_revert(*rev),
            }
        }
        let target = target.or_else(|| self.pending_goto.take_if(|(p, _)| *p == path).map(|(_, t)| t));
        if let Some(target) = target {
            // Opening the tab remembered the position left; the new tab's
            // first caret is not worth going back to.
            let (line, col) = self.target_line_col(target);
            if let Some(b) = self.editor.active_buffer_mut() {
                b.goto_line(line, col);
            }
        }
        self.git.load_blob(path, BlobWhich::Head, None);
        if focus {
            self.focus.set(PanelId::Editor);
        }
    }

    /// File bytes as text and whether decoding was lossy; `None` (with a
    /// notification) for binary files.
    pub fn decode_file(&mut self, path: &std::path::Path, bytes: Vec<u8>) -> Option<(String, bool)> {
        let head = &bytes[..bytes.len().min(8192)];
        if head.contains(&0) {
            self.notify(Level::Warn, format!("{} looks binary; not opening", path.display()));
            return None;
        }
        let (text, lossy) = match String::from_utf8(bytes) {
            Ok(s) => (s, false),
            Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
        };
        if lossy {
            self.notify(Level::Warn, format!("{} is not valid UTF-8; shown with replacement characters", path.display()));
        }
        Some((text, lossy))
    }

    /// Read the clean tabs again off the loop after a git operation; `clean_texts` swaps them in.
    fn reload_clean_tabs(&mut self) {
        let (seq, reads) = self.editor.clean_reload_requests();
        if reads.is_empty() {
            return;
        }
        let (generation, tx) = (self.workspace.generation, self.bus_tx.clone());
        tokio::task::spawn_blocking(move || {
            let texts = crate::editor::read_clean(reads);
            let _ = tx.send(AppMsg::CleanTexts { generation, seq, texts });
        });
    }

    /// Only queues; the loop's ready branch applies the queue, one budget per iteration.
    fn clean_texts(&mut self, seq: u64, texts: Vec<crate::editor::CleanText>) {
        self.editor.queue_clean_reloads(seq, texts);
    }

    /// One budgeted apply of the queued clean reloads; the loop runs it again while some are pending.
    pub(super) fn clean_reload_turn(&mut self) {
        let history = &self.history;
        let n =
            self.editor.apply_queued_clean_reloads(std::time::Instant::now() + crate::editor::CLEAN_RELOAD_TURN, |c| history.capture(c));
        if n > 0 {
            self.dirty_frame = true;
            tracing::info!("reloaded {n} buffer(s) after a git operation");
        }
    }
}

/// The largest file a preview reads; a bigger one opens only on an explicit open.
const PREVIEW_MAX_BYTES: u64 = 8 << 20;

/// The read of one preview request: `None`, with the disk untouched, when a newer request
/// has taken the ticket since. A target that is no regular file (a FIFO would block the
/// worker) or is over `PREVIEW_MAX_BYTES` is not read either: selecting a row is no open.
fn read_preview(generation: u64, ticket: u64, latest: &AtomicU64, path: PathBuf) -> Option<AppMsg> {
    if latest.load(Ordering::Relaxed) != ticket {
        return None;
    }
    if std::fs::metadata(&path).is_ok_and(|m| !m.is_file() || m.len() > PREVIEW_MAX_BYTES) {
        return None;
    }
    let mtime = crate::editor::buffer::file_mtime(&path);
    let result = std::fs::read(&path);
    Some(AppMsg::PreviewLoaded { generation, ticket, path, mtime, result })
}

/// Where `open_file_at` and `open_file_at_utf16` put the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GotoTarget {
    /// 0-based line and char column.
    Char { line: usize, col: usize },
    /// An LSP position: 0-based line and UTF-16 column.
    Utf16(lsp_types::Position),
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

/// The most telling line of a failed command's output: the first `fatal:`
/// or `error:` line, else the first non-empty one.
fn error_line(output: &str) -> String {
    let lines = || output.lines().map(str::trim).filter(|l| !l.is_empty());
    lines().find(|l| l.starts_with("fatal:") || l.starts_with("error:")).or_else(|| lines().next()).unwrap_or("failed").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{handle_next, load, test_app};
    use crate::editor::undo::TxKind;
    use crate::event::Effect;
    use crate::git::model::ResetMode;
    use std::path::Path;

    /// Feed `OpDone` for `op` (current generation, id 1, no renames).
    fn done(app: &mut App, op: GitOp, label: &str, ok: bool, output: &str) {
        let generation = app.workspace.generation;
        app.handle_msg(AppMsg::Git(GitMsg::OpDone {
            generation,
            id: 1,
            op,
            label: label.into(),
            ok,
            output: output.into(),
            renames: Vec::new(),
        }));
    }

    #[tokio::test]
    async fn notify_message_reaches_the_log() {
        let (mut app, dir) = test_app("notify-msg");
        app.handle_msg(AppMsg::Notify(Level::Warn, "x".into()));
        let last = app.notifications.last().expect("a notification");
        assert_eq!(last.level, Level::Warn);
        assert_eq!(last.text, "x");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ctrl_d_in_changes_opens_a_diff_tab_fed_with_the_panel() {
        use crate::actions::{Action, GitAction};
        use crate::git::diff::DiffDoc;
        let (mut app, dir) = test_app("diff-tab-changes");
        let root = app.workspace.root.clone();
        crate::app::tests::init_repo(&app, &[("a.txt", "a\n")]);
        std::fs::write(root.join("a.txt"), "b\n").unwrap();
        crate::app::tests::feed_status(&mut app, 1);
        app.focus.set(PanelId::Git);
        let want = crate::git::model::DiffKey::Change { section: crate::git::model::Section::Unstaged, rel: "a.txt".into(), old: None };
        if app.git_panel.diff_key() != Some(&want) {
            app.perform(Action::Git(GitAction::Down));
        }
        assert_eq!(app.git_panel.diff_key(), Some(&want));
        app.perform(Action::Git(GitAction::ShowDiff));
        assert_eq!(app.focus.current, PanelId::Editor);
        let b = app.editor.active_buffer().unwrap();
        assert!(b.diff.is_some());
        assert_eq!(b.name, "Diff a.txt");
        let n = app.editor.buffers.len();
        let result = Ok(DiffDoc::build(b"a\n", b"b\n", 4));
        app.handle_msg(AppMsg::Git(GitMsg::Diff { generation: app.git.generation, key: want, result }));
        assert!(app.editor.active_buffer().unwrap().diff.as_ref().unwrap().pane.doc.is_some());
        assert!(app.git_panel.diff_loaded());
        app.focus.set(PanelId::Git);
        app.perform(Action::Git(GitAction::ShowDiff));
        assert_eq!(app.editor.buffers.len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_commits_files_tab_notifies_and_opens_no_tab() {
        let (mut app, dir) = test_app("commits-files-tab-err");
        let n = app.editor.buffers.len();
        app.handle_msg(AppMsg::Git(GitMsg::CommitsFiles {
            generation: app.git.generation,
            spans: Vec::new(),
            tab: Some("Diff abc".into()),
            result: Err(anyhow::anyhow!("boom")),
        }));
        assert_eq!(last(&app), (Level::Error, "Diff: boom".to_string()));
        assert_eq!(app.editor.buffers.len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The newest notification as (level, text).
    fn last(app: &App) -> (Level, String) {
        let n = app.notifications.last().expect("a notification");
        (n.level, n.text.clone())
    }

    #[tokio::test]
    async fn yman_reloads_on_watcher_and_focus() {
        use crate::yman::{TrackerState, YmanMsg, cli::yman_available};
        if !yman_available() {
            eprintln!("skipping: yman not on PATH");
            return;
        }
        // Removes the temp dir also when an assertion fails.
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let (mut app, dir) = test_app("yman-reload");
        let _cleanup = Cleanup(dir);
        let root = app.workspace.root.clone();
        let run = |mut cmd: std::process::Command, args: &[&str]| {
            let out = cmd
                .args(args)
                .current_dir(&root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?} {args:?}: {}", cmd.get_program(), String::from_utf8_lossy(&out.stderr));
        };
        run(crate::git::cli::test_git(), &["init", "-q"]);
        crate::git::repo::tests::isolate(&root);
        run(crate::git::cli::test_git(), &["config", "user.name", "t"]);
        run(crate::git::cli::test_git(), &["config", "user.email", "t@t"]);
        run(std::process::Command::new("yman"), &["init", "--offline"]);
        let is_snapshot = |m: &AppMsg| matches!(m, AppMsg::Yman(YmanMsg::Snapshot { .. }));
        let count = |app: &App| match &app.yman.state {
            TrackerState::Ready(s) => s.tasks.len(),
            other => panic!("not ready: {other:?}"),
        };
        app.yman.want();
        crate::app::tests::handle_next(&mut app, is_snapshot).await;
        assert_eq!(count(&app), 0);
        run(std::process::Command::new("yman"), &["add", "Second"]);
        app.fs_changed(crate::files::watch::Changes { git: true, ..Default::default() });
        crate::app::tests::handle_next(&mut app, is_snapshot).await;
        assert_eq!(count(&app), 1);
        run(std::process::Command::new("yman"), &["add", "Third"]);
        app.handle_term_event(crossterm::event::Event::FocusGained);
        crate::app::tests::handle_next(&mut app, is_snapshot).await;
        assert_eq!(count(&app), 2);
    }

    fn op_done_of(generation: u64, id: u64, ok: bool, output: &str) -> AppMsg {
        AppMsg::Git(GitMsg::OpDone {
            generation,
            id,
            op: GitOp::Push,
            label: "git push".into(),
            ok,
            output: output.into(),
            renames: Vec::new(),
        })
    }

    #[tokio::test]
    async fn stale_op_failures_notify_and_successes_drop() {
        let (mut app, dir) = test_app("msg-stale");
        app.git.busy.push((1, "git push".into()));
        let old = app.workspace.root.clone();
        let g = app.workspace.generation;
        app.workspace.switch_root(dir.join("other"));
        let before = app.notifications.len();
        app.handle_msg(op_done_of(g, 1, false, "fatal: boom"));
        assert!(app.git.busy.is_empty());
        assert_eq!(app.notifications.len(), before + 1);
        let n = app.notifications.last().unwrap();
        assert_eq!(n.level, Level::Error);
        assert!(n.text.contains(&old.display().to_string()) && n.text.contains("fatal: boom"), "{}", n.text);
        assert!(!app.pending_conflicts);
        app.git.busy.push((2, "git push".into()));
        app.handle_msg(op_done_of(g, 2, true, "ok"));
        assert_eq!(app.notifications.len(), before + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_yman_failures_notify() {
        use crate::yman::MutationKind;
        use crate::yman::cli::{YmanError, YmanOutput};
        let (mut app, dir) = test_app("msg-stale-yman");
        let old = app.workspace.root.clone();
        let g = app.workspace.generation;
        let other = dir.join("other");
        app.workspace.switch_root(other.clone());
        app.yman.set_root(other, app.workspace.generation);
        let before = app.notifications.len();
        let mutation = |result| {
            AppMsg::Yman(YmanMsg::Mutation {
                generation: g,
                done: MutationDone { kind: MutationKind::Add, label: "New task".into(), result },
            })
        };
        app.handle_msg(mutation(Ok(YmanOutput { code: Some(0), stdout: Vec::new(), stderr: String::new() })));
        assert_eq!(app.notifications.len(), before);
        app.handle_msg(mutation(Err(YmanError::Failed("boom".into()))));
        assert_eq!(app.notifications.len(), before + 1);
        let n = app.notifications.last().unwrap();
        assert_eq!(n.level, Level::Error);
        assert!(n.text.contains("New task") && n.text.contains(&old.display().to_string()) && n.text.contains("boom"), "{}", n.text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn successful_ops_toast_what_happened() {
        let (mut app, dir) = test_app("msg-success");
        let progress = |kind, action| GitOp::Progress { kind, action };
        let table = [
            (GitOp::Fetch, "", "Fetched"),
            (GitOp::Init, "Initialized empty Git repository in /x/.git/", "Initialized a Git repository"),
            (GitOp::Pull, "", "Pulled"),
            (GitOp::Push, "", "Pushed"),
            (GitOp::Switch("dev".into()), "", "Switched to dev"),
            (GitOp::Checkout("0123456789abcdef".into()), "", "Checked out 01234567 (detached HEAD)"),
            (GitOp::Reset { sha: "0123456789abcdef".into(), mode: ResetMode::Hard }, "", "Reset to 01234567 (hard)"),
            (GitOp::Rebase("main".into()), "", "Rebased onto main"),
            (GitOp::InteractiveRebase("01234567".into()), "", "Interactive rebase done"),
            (GitOp::Commit { push: false, amend: true }, "abc1234 msg", "Amended abc1234 msg"),
            (progress(InProgressKind::Rebase, ProgressAction::Continue), "", "Rebase finished"),
            (GitOp::Stash, "Saved working directory", "Saved working directory"),
        ];
        for (op, output, expected) in table {
            done(&mut app, op.clone(), "git", true, output);
            assert_eq!(last(&app), (Level::Info, expected.to_string()), "{op:?}");
        }

        let abort = ProgressAction::Abort.done(InProgressKind::Rebase);
        assert!(!abort.is_empty());
        done(&mut app, progress(InProgressKind::Rebase, ProgressAction::Abort), "git rebase --abort", true, "");
        assert_eq!(last(&app), (Level::Info, abort));

        let before = app.notifications.len();
        done(&mut app, GitOp::Resolve("a.txt".into()), "git checkout --ours", true, "");
        assert_eq!(app.notifications.len(), before);
        assert_eq!(app.resolved_conflict.as_deref(), Some("a.txt"));

        done(&mut app, GitOp::WorktreePrune, "git worktree prune", true, "");
        assert_eq!(last(&app), (Level::Info, "Nothing to prune".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn conflicts_warn_and_wait_for_the_status() {
        let (mut app, dir) = test_app("msg-conflicts");
        let out = "CONFLICT (content): Merge conflict in a.txt\nerror: could not apply 1234567";
        let progress = |kind, action| GitOp::Progress { kind, action };
        let rebase = "Rebase stopped on conflicts";
        let stopped = "Stopped on conflicts";
        let table = [
            (GitOp::Rebase("main".into()), rebase),
            (GitOp::InteractiveRebase("0123".into()), rebase),
            (progress(InProgressKind::Rebase, ProgressAction::Continue), rebase),
            (progress(InProgressKind::Rebase, ProgressAction::Skip), rebase),
            (GitOp::Merge("dev".into()), "Merge stopped on conflicts"),
            (GitOp::Stash, "The stash conflicts with your files"),
            (GitOp::CherryPick("0123".into()), stopped),
            (GitOp::Revert("0123".into()), stopped),
            (progress(InProgressKind::Merge, ProgressAction::Continue), stopped),
        ];
        for (op, prefix) in table {
            app.pending_conflicts = false;
            let before = app.notifications.len();
            done(&mut app, op.clone(), "git", false, out);
            assert_eq!(app.notifications.len(), before + 1, "{op:?}");
            let (level, text) = last(&app);
            assert_eq!(level, Level::Warn, "{op:?}");
            assert!(text.starts_with(prefix), "{op:?}: {text}");
            assert!(app.pending_conflicts, "{op:?}");
        }

        app.pending_conflicts = false;
        done(&mut app, progress(InProgressKind::Rebase, ProgressAction::Abort), "git rebase --abort", false, out);
        assert!(!app.pending_conflicts);
        assert_eq!(last(&app), (Level::Error, "git rebase --abort: error: could not apply 1234567".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failures_toast_the_telling_line() {
        let (mut app, dir) = test_app("msg-failures");
        let out = "hint: a\nerror: nothing added\nfatal: later";
        let bare = [GitOp::Commit { push: false, amend: false }, GitOp::Stage, GitOp::Unstage, GitOp::Discard];
        for op in bare {
            let before = app.notifications.len();
            done(&mut app, op.clone(), "git x", false, out);
            assert_eq!(app.notifications.len(), before + 1, "{op:?}");
            assert_eq!(last(&app), (Level::Error, "error: nothing added".to_string()), "{op:?}");
        }
        done(&mut app, GitOp::Pull, "git pull", false, out);
        assert_eq!(last(&app), (Level::Error, "git pull: error: nothing added".to_string()));
        done(&mut app, GitOp::Fetch, "git fetch --prune", false, "");
        assert_eq!(last(&app), (Level::Error, "git fetch --prune: failed".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn push_without_upstream_asks_for_the_remote() {
        let (mut app, dir) = test_app("msg-push");
        let before = app.notifications.len();
        for out in ["fatal: The current branch dev has no upstream branch.", "fatal: No configured push destination."] {
            done(&mut app, GitOp::Push, "git push", false, out);
            assert_eq!(app.notifications.len(), before, "{out}");
            assert!(app.dialog.is_none(), "{out}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deleting_an_unmerged_branch_offers_force() {
        let (mut app, dir) = test_app("msg-delete-branch");
        let before = app.notifications.len();
        let out = "error: The branch 'dev' is not fully merged.";
        done(&mut app, GitOp::DeleteBranch { name: "dev".into(), force: false }, "git branch -d dev", false, out);
        let id = app.dialog.as_ref().map(|d| d.id.clone());
        assert_eq!(id, Some(DialogId::DeleteBranch { name: "dev".into(), force: true }));
        assert_eq!(app.notifications.len(), before);

        app.dialog = None;
        done(&mut app, GitOp::DeleteBranch { name: "dev".into(), force: true }, "git branch -D dev", false, out);
        assert!(app.dialog.is_none());
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.starts_with("git branch -D dev"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clean_tabs_reload_only_after_worktree_ops_that_succeeded() {
        let (mut app, dir) = test_app("msg-reload");
        let path = load(&mut app, "a.txt", "one\n");
        let text = |app: &App| app.editor.buffers[app.editor.index_of(&path).unwrap()].rope().to_string();
        std::fs::write(&path, "two\n").unwrap();

        done(&mut app, GitOp::Fetch, "git fetch", true, "");
        assert_eq!(text(&app), "one\n");
        done(&mut app, GitOp::Pull, "git pull", false, "fatal: boom");
        assert_eq!(text(&app), "one\n");
        done(&mut app, GitOp::Pull, "git pull", true, "");
        handle_next(&mut app, |m| matches!(m, AppMsg::CleanTexts { .. })).await;
        crate::app::tests::drain_clean_reloads(&mut app);
        assert_eq!(text(&app), "two\n");
        let i = app.editor.index_of(&path).unwrap();
        assert!(!app.editor.buffers[i].dirty());

        app.editor.buffers[i].insert("x", TxKind::Typing);
        std::fs::write(&path, "three\n").unwrap();
        done(&mut app, GitOp::Pull, "git pull", true, "");
        assert_eq!(text(&app), "xtwo\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn git_op_reloads_clean_tabs_in_the_loop_turn_and_keeps_a_dirty_one() {
        use std::time::{Duration, SystemTime};
        let (mut app, dir) = test_app("msg-reload-turn");
        let root = app.workspace.root.clone();
        let a = load(&mut app, "a.txt", "a1\n");
        let c = load(&mut app, "c.txt", "c1\n");
        // Tab B opens on a missing file; the file appears after the open, before the read.
        let b = root.join("b.txt");
        app.editor.open_text(b.clone(), "", false, &app.theme);
        let text = |app: &App, p: &PathBuf| app.editor.buffers[app.editor.index_of(p).unwrap()].rope().to_string();
        let ci = app.editor.index_of(&c).unwrap();
        app.editor.buffers[ci].insert("x", TxKind::Typing);
        // The mtimes sit 10 s ahead so a coarse clock cannot hide the rewrite.
        for (p, s) in [(&a, "a2\n"), (&b, "b\n"), (&c, "c2\n")] {
            std::fs::write(p, s).unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
        }

        done(&mut app, GitOp::Pull, "git pull", true, "");
        handle_next(&mut app, |m| matches!(m, AppMsg::CleanTexts { .. })).await;
        // The arrival only queued: the loop's ready branch applies.
        assert_eq!(text(&app, &a), "a1\n");
        assert!(app.editor.clean_reloads_pending());

        crate::app::tests::drain_clean_reloads(&mut app);
        assert_eq!(text(&app, &a), "a2\n");
        assert_eq!(text(&app, &b), "b\n");
        assert!(!app.editor.buffers[app.editor.index_of(&b).unwrap()].dirty());
        assert_eq!(text(&app, &c), "xc1\n");
        assert!(app.editor.buffers[ci].dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clean_tab_edited_before_its_read_lands_is_not_reloaded() {
        let (mut app, dir) = test_app("msg-reload-edited");
        let path = load(&mut app, "a.txt", "one\n");
        std::fs::write(&path, "two\n").unwrap();
        done(&mut app, GitOp::Pull, "git pull", true, "");
        let i = app.editor.index_of(&path).unwrap();
        app.editor.buffers[i].insert("x", TxKind::Typing);
        handle_next(&mut app, |m| matches!(m, AppMsg::CleanTexts { .. })).await;
        crate::app::tests::drain_clean_reloads(&mut app);
        assert_eq!(app.editor.buffers[i].rope().to_string(), "xone\n");
        assert!(app.editor.buffers[i].dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_clean_texts_are_dropped() {
        let (mut app, dir) = test_app("msg-reload-stale");
        let path = load(&mut app, "a.txt", "one\n");
        std::fs::write(&path, "two\n").unwrap();
        let (seq, reads) = app.editor.clean_reload_requests();
        let texts = crate::editor::read_clean(reads);
        assert_eq!(texts.len(), 1);
        let generation = app.workspace.generation + 1;
        app.handle_msg(AppMsg::CleanTexts { generation, seq, texts });
        let i = app.editor.index_of(&path).unwrap();
        assert_eq!(app.editor.buffers[i].rope().to_string(), "one\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn explicit_open_promotes_the_preview_tab() {
        let (mut app, dir) = test_app("open-promotes-preview");
        let a = load(&mut app, "a.txt", "a\n");
        let b = load(&mut app, "b.txt", "b\n");
        let id = app.editor.buffers[app.editor.index_of(&a).unwrap()].id;
        app.editor.set_preview(Some(id));
        assert_eq!(app.editor.preview(), Some(id));
        app.open_file(b, true);
        assert_eq!(app.editor.preview(), Some(id));
        app.open_file(a, true);
        assert_eq!(app.editor.preview(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn list_tree(app: &mut App) {
        let req = app.project.begin_refresh().unwrap();
        app.handle_msg(AppMsg::TreeLoaded { generation: app.workspace.generation, seq: req.seq, dirs: req.run() });
    }

    async fn preview(app: &mut App, path: &Path) {
        assert!(app.project.select_path(path));
        app.apply_effects(vec![Effect::PreviewFile(path.to_path_buf())]);
        handle_next(app, |m| matches!(m, AppMsg::PreviewLoaded { .. })).await;
    }

    fn preview_app(name: &str) -> (App, PathBuf, PathBuf, PathBuf) {
        let (mut app, dir) = test_app(name);
        let root = app.workspace.root.clone();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        app.config.files.preview_on_select = true;
        list_tree(&mut app);
        app.focus.set(PanelId::Project);
        (app, dir, a, b)
    }

    #[tokio::test]
    async fn preview_file_opens_unfocused_and_replaces_the_clean_preview() {
        let (mut app, dir, a, b) = preview_app("preview-replaces");
        preview(&mut app, &a).await;
        let ia = app.editor.index_of(&a).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ia].id));
        assert_eq!(app.editor.active_buffer().map(|x| x.path.clone()), Some(Some(a.clone())));
        assert!(app.focus.is(PanelId::Project));
        preview(&mut app, &b).await;
        assert!(app.editor.index_of(&a).is_none());
        let ib = app.editor.index_of(&b).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ib].id));
        assert_eq!(app.editor.buffers.len(), 1);
        app.apply_effects(vec![Effect::PreviewFile(b.clone())]);
        assert_eq!(app.editor.buffers.len(), 1);
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ib].id));
        assert!(app.focus.is(PanelId::Project));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preview_on_select_markdown_stays_source() {
        let (mut app, dir, _a, _b) = preview_app("preview-md-source");
        app.config.editor.markdown_open = crate::editor::preview::MarkdownMode::Split;
        let readme = app.workspace.root.join("README.md");
        std::fs::write(&readme, "# T\n\nx\n").unwrap();
        list_tree(&mut app);
        preview(&mut app, &readme).await;
        let i = app.editor.index_of(&readme).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[i].id));
        assert!(app.editor.focused_group().views.iter().all(|v| v.md.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_png_opens_an_image_tab() {
        let (mut app, dir) = test_app("png-opens-image-tab");
        let p = app.workspace.root.join("pic.png");
        std::fs::write(&p, crate::editor::image_tab::test_png(2, 2, [255, 0, 0, 255])).unwrap();
        let mtime = crate::editor::buffer::file_mtime(&p);
        let before = app.notifications.len();
        app.open_file(p.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.buffers.len(), 1);
        let b = &app.editor.buffers[0];
        assert!(b.image.is_some());
        assert!(b.read_only);
        assert_eq!(b.disk_mtime, mtime);
        assert!(app.notifications[before..].iter().all(|n| n.level != Level::Warn && n.level != Level::Error));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_text_file_named_png_stays_editable() {
        let (mut app, dir) = test_app("png-lfs-pointer");
        let p = app.workspace.root.join("lfs.png");
        let text = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a2146\nsize 12\n";
        std::fs::write(&p, text).unwrap();
        app.open_file(p.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        let b = &app.editor.buffers[0];
        assert!(b.image.is_none());
        assert!(!b.read_only);
        app.perform(crate::actions::Action::Editor(crate::actions::EditorAction::InsertChar('x')));
        assert!(app.editor.buffers[0].dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn binaries_that_are_not_images_keep_the_warning() {
        let mut broken_png = b"\x89PNG\r\n\x1a\n".to_vec();
        broken_png.extend((0..64).map(|i| (i * 4) as u8));
        for (name, bytes) in [("broken.png", broken_png), ("bin.dat", b"\0\x01\x02".to_vec())] {
            let (mut app, dir) = test_app("binary-keeps-warning");
            let p = app.workspace.root.join(name);
            std::fs::write(&p, bytes).unwrap();
            app.open_file(p.clone(), true);
            handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
            assert!(app.editor.buffers.is_empty(), "{name}");
            let last = app.notifications.last().expect("a notification");
            assert!(last.text.ends_with("looks binary; not opening"), "{name}: {}", last.text);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn image_cells_follow_the_colour_mode() {
        use ratatui::style::Color;
        let (mut app, dir) = test_app("image-colour-mode");
        let p = app.workspace.root.join("pic.png");
        std::fs::write(&p, crate::editor::image_tab::test_png(2, 2, [255, 0, 0, 255])).unwrap();
        app.open_file(p.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert!(app.editor.buffers[0].image.is_some());
        for truecolor in [true, false] {
            app.theme_truecolor = truecolor;
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            term.draw(|f| crate::ui::render(&mut app, f)).unwrap();
            let cells: Vec<_> = term.backend().buffer().content().iter().filter(|c| c.symbol() == "\u{2580}").collect();
            assert!(!cells.is_empty());
            let rgb = cells.iter().any(|c| c.fg == Color::Rgb(255, 0, 0));
            let idx = cells.iter().any(|c| c.fg == Color::Indexed(196));
            assert_eq!((rgb, idx), (truecolor, !truecolor), "truecolor={truecolor}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opens a 2x2 red PNG, rewrites it with `bytes` and delivers the read.
    async fn rewrite_open_png(name: &str, bytes: Vec<u8>) -> (App, std::path::PathBuf, std::path::PathBuf) {
        let (mut app, dir) = test_app(name);
        let p = app.workspace.root.join("pic.png");
        std::fs::write(&p, crate::editor::image_tab::test_png(2, 2, [255, 0, 0, 255])).unwrap();
        app.open_file(p.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        std::fs::write(&p, bytes.clone()).unwrap();
        let old = app.editor.buffers[0].disk_mtime.unwrap() - std::time::Duration::from_secs(5);
        app.editor.buffers[0].disk_mtime = Some(old);
        let g = app.workspace.generation;
        let mtime = crate::editor::buffer::file_mtime(&p);
        app.handle_msg(AppMsg::DiskText { generation: g, path: p.clone(), mtime, result: Ok(bytes) });
        (app, dir, p)
    }

    #[tokio::test]
    async fn an_image_tab_reloads_new_bytes() {
        let new = crate::editor::image_tab::test_png(4, 3, [0, 0, 255, 255]);
        let (app, dir, p) = rewrite_open_png("png-reload", new).await;
        let t = app.editor.buffers[0].image.as_deref().expect("still an image tab");
        assert_eq!((t.image().width(), t.image().height()), (4, 3));
        assert_eq!(app.editor.buffers[0].disk_mtime, crate::editor::buffer::file_mtime(&p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn text_bytes_keep_the_old_image() {
        let (app, dir, _p) = rewrite_open_png("png-reload-text", b"hello".to_vec()).await;
        let t = app.editor.buffers[0].image.as_deref().expect("still an image tab");
        assert_eq!((t.image().width(), t.image().height()), (2, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_png_preview_is_the_preview_tab() {
        let (mut app, dir, _a, _b) = preview_app("preview-png");
        let p = app.workspace.root.join("pic.png");
        std::fs::write(&p, crate::editor::image_tab::test_png(2, 2, [0, 0, 255, 255])).unwrap();
        list_tree(&mut app);
        preview(&mut app, &p).await;
        let i = app.editor.index_of(&p).unwrap();
        assert!(app.editor.buffers[i].image.is_some());
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[i].id));
        app.open_file(p.clone(), true);
        assert_eq!(app.editor.preview(), None);
        let i = app.editor.index_of(&p).unwrap();
        assert!(app.editor.buffers[i].image.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_debugger_load_of_the_preview_file_leaves_it_the_preview() {
        let (mut app, dir, a, _b) = preview_app("preview-debug-load");
        preview(&mut app, &a).await;
        let id = app.editor.preview();
        assert!(id.is_some());
        // What `debug_file_loaded` calls after its checks.
        let target = Some(GotoTarget::Char { line: 0, col: 0 });
        app.file_loaded(a.clone(), crate::editor::buffer::file_mtime(&a), Ok(b"a\n".to_vec()), false, target);
        assert_eq!(app.editor.preview(), id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_preview_result_after_the_focus_left_the_tree_is_dropped() {
        let (mut app, dir, a, b) = preview_app("preview-focus-left");
        app.open_file(b.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        let before = app.editor.active_buffer().map(|x| x.path.clone());
        app.focus.set(PanelId::Project);
        assert!(app.project.select_path(&a));
        app.apply_effects(vec![Effect::PreviewFile(a.clone())]);
        app.focus.set(PanelId::Editor);
        handle_next(&mut app, |m| matches!(m, AppMsg::PreviewLoaded { .. })).await;
        assert!(app.editor.index_of(&a).is_none());
        assert_eq!(app.editor.buffers.len(), 1);
        assert_eq!(app.editor.active_buffer().map(|x| x.path.clone()), before);
        // The already-open branch obeys the same rule.
        app.open_file(a.clone(), true);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        app.focus.set(PanelId::Editor);
        assert!(app.project.select_path(&b));
        app.apply_effects(vec![Effect::PreviewFile(b.clone())]);
        assert_eq!(app.editor.active_buffer().map(|x| x.path.clone()), Some(Some(a.clone())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn only_the_newest_preview_ticket_is_kept() {
        let (mut app, dir, a, _b) = preview_app("preview-ticket");
        assert!(app.project.select_path(&a));
        app.apply_effects(vec![Effect::PreviewFile(a.clone()), Effect::PreviewFile(a.clone())]);
        let generation = app.workspace.generation;
        let msg = |ticket, text: &str| AppMsg::PreviewLoaded {
            generation,
            ticket,
            path: a.clone(),
            mtime: None,
            result: Ok(text.as_bytes().to_vec()),
        };
        app.handle_msg(msg(1, "stale\n"));
        assert!(app.editor.buffers.is_empty(), "the older request's result is dropped");
        app.handle_msg(msg(2, "fresh\n"));
        assert_eq!(app.editor.buffers.len(), 1);
        assert_eq!(app.editor.buffers[0].text(), "fresh\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_superseded_preview_read_touches_no_file() {
        let latest = AtomicU64::new(2);
        let missing = PathBuf::from("/nonexistent-jetl-preview/never-read.txt");
        assert!(read_preview(0, 1, &latest, missing.clone()).is_none());
        let Some(AppMsg::PreviewLoaded { ticket, result, .. }) = read_preview(0, 2, &latest, missing) else {
            panic!("the newest ticket reads");
        };
        assert_eq!(ticket, 2);
        assert!(result.is_err(), "the read happened and failed");
    }

    #[test]
    fn a_preview_skips_directories_and_files_over_the_limit() {
        let dir = std::env::temp_dir().join(format!("jetl-preview-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let latest = AtomicU64::new(1);
        assert!(read_preview(0, 1, &latest, dir.clone()).is_none(), "a directory is no regular file");
        let big = dir.join("big.txt");
        std::fs::File::create(&big).unwrap().set_len(PREVIEW_MAX_BYTES + 1).unwrap();
        assert!(read_preview(0, 1, &latest, big.clone()).is_none(), "over the limit");
        std::fs::File::options().write(true).open(&big).unwrap().set_len(PREVIEW_MAX_BYTES).unwrap();
        assert!(matches!(read_preview(0, 1, &latest, big), Some(AppMsg::PreviewLoaded { result: Ok(_), .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_preview_read_for_a_moved_selection_is_dropped() {
        let (mut app, dir, a, b) = preview_app("preview-moved");
        assert!(app.project.select_path(&a));
        app.apply_effects(vec![Effect::PreviewFile(a.clone())]);
        assert!(app.project.select_path(&b));
        handle_next(&mut app, |m| matches!(m, AppMsg::PreviewLoaded { .. })).await;
        assert!(app.editor.index_of(&a).is_none());
        assert!(app.editor.buffers.is_empty());
        app.config.files.preview_on_select = false;
        preview(&mut app, &a).await;
        assert!(app.editor.buffers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_explicit_load_after_the_preview_promotes_it() {
        let (mut app, dir, a, _b) = preview_app("preview-explicit");
        preview(&mut app, &a).await;
        assert!(app.editor.preview().is_some());
        let generation = app.workspace.generation;
        app.handle_msg(AppMsg::FileLoaded {
            generation,
            path: a.clone(),
            mtime: crate::editor::buffer::file_mtime(&a),
            result: Ok(b"a\n".to_vec()),
            focus: true,
            view: None,
        });
        assert_eq!(app.editor.preview(), None);
        assert_eq!(app.editor.buffers.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn key_check_previews_leave_one_tab_and_never_close_an_edited_one() {
        use crate::actions::{Action, EditorAction, TreeAction};
        async fn step(app: &mut App, a: TreeAction) {
            app.perform(Action::Tree(a));
            handle_next(app, |m| matches!(m, AppMsg::PreviewLoaded { .. })).await;
        }
        let (mut app, dir) = test_app("preview-key-check");
        let root = app.workspace.root.clone();
        let [a, b, c, d] = ["a.txt", "b.txt", "c.txt", "d.txt"].map(|n| root.join(n));
        for p in [&a, &b, &c, &d] {
            std::fs::write(p, "line\n").unwrap();
        }
        app.config.files.preview_on_select = true;
        list_tree(&mut app);
        app.focus.set(PanelId::Project);
        for want in [&b, &c, &d] {
            step(&mut app, TreeAction::Down).await;
            assert_eq!(app.editor.buffers.len(), 1);
            assert_eq!(app.editor.buffers[0].path.as_ref(), Some(want));
            assert_eq!(app.editor.preview(), Some(app.editor.buffers[0].id));
            assert!(app.focus.is(PanelId::Project));
        }
        app.perform(Action::Editor(EditorAction::InsertChar('x')));
        let id_d = app.editor.buffers[app.editor.index_of(&d).unwrap()].id;
        assert!(app.editor.buffers[app.editor.index_of(&d).unwrap()].dirty());
        assert_eq!(app.editor.preview(), None);
        step(&mut app, TreeAction::Up).await;
        assert_eq!(app.editor.buffers.len(), 2);
        assert!(app.editor.buffers[app.editor.index_of(&d).unwrap()].dirty());
        let ic = app.editor.index_of(&c).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ic].id));
        assert!(app.dialog.is_none());
        step(&mut app, TreeAction::Up).await;
        assert!(app.editor.index_of(&c).is_none());
        let ib = app.editor.index_of(&b).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ib].id));
        assert_eq!(app.editor.index_of_id(id_d).map(|i| app.editor.buffers[i].dirty()), Some(true));
        assert_eq!(app.editor.buffers.len(), 2);
        app.perform(Action::Tree(TreeAction::Open));
        assert_eq!(app.editor.preview(), None);
        app.focus.set(PanelId::Project);
        step(&mut app, TreeAction::Up).await;
        assert_eq!(app.editor.buffers.len(), 3);
        let ia = app.editor.index_of(&a).unwrap();
        assert_eq!(app.editor.preview(), Some(app.editor.buffers[ia].id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_line_prefers_fatal_and_error_lines() {
        assert_eq!(error_line("  \nhint: x\nfatal: y\nerror: z"), "fatal: y");
        assert_eq!(error_line("a\n\n b "), "a");
        assert_eq!(error_line(""), "failed");
        assert_eq!(error_line("   \n\t"), "failed");
        assert_eq!(short("0123456789"), "01234567");
        assert_eq!(short("abc"), "abc");
    }
}
