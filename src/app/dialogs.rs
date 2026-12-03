//! Dialog answers.

use super::{App, Ctx};
use crate::editor::{Mnemonic, group_name};
use crate::event::{AfterSave, Level};
use crate::files::ops::{FsOp, check_name};
use crate::git::model::BranchOp;
use crate::git::{BranchInfo, GitRequest};
use crate::ui::dialog::{BreakpointField, Dialog, DialogId, DialogKind, DialogResult, PathHint};
use crate::ui::focus::PanelId;

impl App {
    fn edit_log_filter(&mut self, edit: impl FnOnce(&mut crate::git::LogFilter)) {
        let mut cx = ctx!(self);
        self.git_panel.edit_log_filter(edit, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    /// The Ctrl+F choice in the Log tab: open that part's dialog, or clear.
    fn log_filter_kind(&mut self, i: usize) {
        if i == 4 {
            return self.edit_log_filter(|f| *f = Default::default());
        }
        let mut cx = ctx!(self);
        self.git_panel.open_log_filter_dialog(i, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    /// A branch or tag name typed in a dialog, or `None` (with a warning)
    /// when git would take it for an option or split it.
    fn ref_name(&mut self, text: &str, what: &str) -> Option<String> {
        let name = text.trim().to_string();
        if name.is_empty() || name.starts_with('-') || name.contains(char::is_whitespace) {
            self.notify(Level::Warn, format!("Invalid {what} name {name:?}"));
            return None;
        }
        Some(name)
    }

    /// Run one branch operation (the branches popup, a branch submenu).
    pub(super) fn branch_op(&mut self, b: BranchInfo, op: BranchOp) {
        let name = b.name.clone();
        let current = self.branch_label().unwrap_or_else(|| "HEAD".into());
        match op {
            BranchOp::Checkout => self.switch_branch(name),
            BranchOp::CheckoutTracking => self.git_request(GitRequest::CheckoutTracking(name)),
            BranchOp::NewFrom => {
                let msg = format!("Create and switch to a new branch from '{name}':");
                self.dialog = Some(Dialog::input(DialogId::NewBranchAt { rev: name }, "New Branch", &msg, "", "Create"));
            }
            BranchOp::Merge => {
                let msg = format!("Merge '{name}' into '{current}'?\nConflicts stop it halfway.");
                self.dialog = Some(Dialog::confirm(DialogId::MergeBranch { name }, "Merge", &msg, &["Merge", "Cancel"]));
            }
            BranchOp::Compare => {
                self.layout.show(crate::ui::focus::ToolWindowId::Git);
                self.focus.set(crate::ui::focus::PanelId::Git);
                let mut cx = ctx!(self);
                self.git_panel.show_log_rev(format!("HEAD..{name}"), &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            BranchOp::Push => self.git_request(GitRequest::Push),
            BranchOp::Rebase => {
                let msg =
                    format!("Rebase '{current}' onto '{name}'?\nThis rewrites the commits of '{current}'; conflicts stop it halfway.");
                self.dialog = Some(Dialog::confirm(DialogId::RebaseOnto { onto: name }, "Rebase", &msg, &["Rebase", "Cancel"]));
            }
            BranchOp::Rename => {
                let msg = format!("Rename branch '{name}' to:");
                self.dialog =
                    Some(Dialog::input(DialogId::RenameBranch { from: name.clone() }, "Rename Branch", &msg, &name, "Rename").selected());
            }
            BranchOp::Delete => {
                let msg = format!("Delete branch '{name}'?");
                self.dialog =
                    Some(Dialog::confirm(DialogId::DeleteBranch { name, force: false }, "Delete Branch", &msg, &["Delete", "Cancel"]));
            }
        }
    }

    pub(super) fn confirm_delete_tag(&mut self, tag: String) {
        let msg = format!("Delete tag '{tag}'?\nThis cannot be undone.");
        self.dialog = Some(Dialog::confirm(DialogId::DeleteTag { tags: vec![tag] }, "Delete Tag", &msg, &["Delete", "Cancel"]));
    }

    pub(super) fn request_quit(&mut self) {
        if !self.quit_merge() {
            return;
        }
        if self.editor.has_dirty() {
            if self.config.files.hot_exit {
                match self.hot_exit_write() {
                    Ok(_) => {
                        self.should_quit = true;
                        return;
                    }
                    Err(e) => self.notify(Level::Error, format!("Hot exit failed ({e}); choose how to quit")),
                }
            }
            self.dialog = Some(Dialog::confirm(
                DialogId::QuitDirty,
                "Unsaved changes",
                "Some files have unsaved changes.",
                &["Save all and exit", "Discard and exit", "Cancel"],
            ));
        } else {
            self.should_quit = true;
        }
    }

    /// Tab in an input dialog with path completion (Save As, the worktree path): complete the
    /// path before the cursor against its folder, read here on the main
    /// thread (one `read_dir`; Save As touches the same path synchronously
    /// at Enter). The first Tab that adds nothing to an ambiguous path says
    /// how many match; the next one lists them.
    pub(super) fn complete_dialog_path(&mut self) {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let Some(d) = &mut self.dialog else { return };
        let (Some(pc), DialogKind::Input { input, .. }) = (&mut d.paths, &mut d.kind) else { return };
        // Tab completes the text; it never replaces a selection with the completion's tail.
        input.deselect();
        let before: String = input.text.chars().take(input.cursor).collect();
        let again = std::mem::replace(&mut pc.tabbed, true);
        pc.hint = match crate::files::complete::complete(&before, &pc.base, home.as_deref(), pc.folders_only) {
            Err(e) => Some(PathHint::Note(format!("Cannot read the folder: {e}"))),
            Ok(c) if c.matches.is_empty() => Some(PathHint::Note("No match".into())),
            Ok(c) => {
                input.insert_str(&c.insert);
                match c.matches.len() {
                    1 => None,
                    _ if again && c.insert.is_empty() => Some(PathHint::List(c.matches)),
                    n => Some(PathHint::Note(format!("{n} matches; Tab again lists them"))),
                }
            }
        };
    }

    pub(crate) fn finish_dialog(&mut self, id: DialogId, res: DialogResult) {
        self.dirty_frame = true;
        if let DialogId::LspMessageRequest { server, name, id, actions } = &id {
            return self.finish_lsp_message(*server, name, id.clone(), actions, &res);
        }
        if self.finish_merge_dialog(&id, &res)
            || self.finish_recovery_dialog(&id, &res)
            || self.finish_settings_dialog(&id, &res)
            || self.finish_run_configs_dialog(&id, &res)
            || self.finish_git_ops_dialog(&id, &res)
            || self.finish_tasks_dialog(&id, &res)
            || self.finish_layouts_dialog(&id, &res)
            || self.finish_macro_dialog(&id, &res)
        {
            return;
        }
        match (id, res) {
            // A failed save or a disk conflict keeps the app open; untitled
            // buffers are asked about one at a time (`save_as.rs`).
            (DialogId::QuitDirty, DialogResult::Button(0)) => self.save_then(AfterSave::Quit),
            (DialogId::QuitDirty, DialogResult::Button(1)) => {
                self.snapshot_discarded(None);
                self.quit_discards = true;
                self.should_quit = true;
            }
            (DialogId::CloseTabDirty(id), DialogResult::Button(0)) => self.save_then(AfterSave::CloseTab(id)),
            (DialogId::CloseTabDirty(id), DialogResult::Button(1)) => {
                self.snapshot_discarded(Some(&[id]));
                if let Some(i) = self.editor.index_of_id(id) {
                    self.editor.force_close(i);
                }
            }
            (DialogId::CloseAllDirty, DialogResult::Button(0)) => self.save_then(AfterSave::CloseAll),
            (DialogId::CloseAllDirty, DialogResult::Button(1)) => {
                self.snapshot_discarded(None);
                self.editor.force_close_all();
            }
            (DialogId::CloseTabsDirty(ids), DialogResult::Button(0)) => self.save_then(AfterSave::CloseTabs(ids)),
            (DialogId::CloseTabsDirty(ids), DialogResult::Button(1)) => {
                self.snapshot_discarded(Some(&ids));
                self.editor.force_close_ids(&ids);
            }
            (DialogId::SaveAs { id, then }, DialogResult::Text(t)) => self.finish_save_as(id, t, then),
            (DialogId::SaveAsOverwrite { id, path, then }, DialogResult::Button(0)) => self.save_as_write(id, path, then),
            (DialogId::ReplaceInFiles, DialogResult::Button(0)) => self.replace_in_files(),
            (DialogId::OverwriteExternal(id), DialogResult::Button(0)) => {
                // The outside change about to be overwritten.
                if let Some(path) = self.editor.index_of_id(id).and_then(|i| self.editor.buffers[i].path.clone()) {
                    self.capture_disk(&path, crate::history::Kind::BeforeOverwrite);
                }
                let mut cx = ctx!(self);
                self.editor.overwrite_file(id, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            (DialogId::SaveLossy(id), DialogResult::Button(0)) => {
                let format = self.editor.format.on_save;
                let mut cx = ctx!(self);
                self.editor.save_lossy(id, &mut cx, format);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            (DialogId::OverwriteExternal(id), DialogResult::Button(1)) => {
                let mut cx = ctx!(self);
                self.editor.reload_from_disk(id, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            (DialogId::GotoLine, DialogResult::Text(t)) => {
                let mut it = t.trim().split(':');
                let line = it.next().and_then(|s| s.trim().parse::<usize>().ok());
                let col = it.next().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(1);
                match line {
                    Some(l) => self.editor.goto_line(l, col),
                    None => self.notify(Level::Warn, "Go to line: expected [line][:column]"),
                }
            }
            (DialogId::Bookmarks(targets), DialogResult::Choice(i)) => {
                if let Some(t) = targets.get(i) {
                    let mut cx = ctx!(self);
                    self.editor.goto_bookmark_target(t, &mut cx);
                    let fx = cx.effects;
                    self.apply_effects(fx);
                    self.focus.set(PanelId::Editor);
                }
            }
            (DialogId::Bookmarks(targets), DialogResult::Reorder { item, down, filter }) => {
                if let Some(t) = targets.get(item) {
                    if let Some(group) = self.editor.bookmark_group_of(t) {
                        self.editor.move_bookmark_group(&group, down);
                    }
                    let mut cx = ctx!(self);
                    self.editor.show_bookmarks_at(Some(t), &filter, &mut cx);
                    let fx = cx.effects;
                    self.apply_effects(fx);
                    self.request_session_save();
                }
            }
            (DialogId::BookmarkMnemonic(id, line), DialogResult::Button(d)) => {
                if let Some(m) = u8::try_from(d).ok().and_then(Mnemonic::digit) {
                    self.editor.set_bookmark_mnemonic(id, line, m);
                }
            }
            (DialogId::BookmarkMnemonic(id, line), DialogResult::Letter(c)) => {
                if let Some(m) = Mnemonic::letter(c) {
                    self.editor.set_bookmark_mnemonic(id, line, m);
                }
            }
            (DialogId::BookmarkGroup { buffer, line, groups }, DialogResult::Choice(i)) => {
                if let Some(g) = groups.get(i) {
                    self.editor.move_bookmark_to_group(buffer, line, group_name(g, self.editor.default_group()).ok().flatten());
                } else if i == groups.len() {
                    self.dialog = Some(Dialog::input(
                        DialogId::NewBookmarkGroup { buffer, line },
                        "New Bookmark Group",
                        "Name of the new group:",
                        "",
                        "Create",
                    ));
                }
            }
            (DialogId::NewBookmarkGroup { buffer, line }, DialogResult::Text(t)) => match group_name(&t, self.editor.default_group()) {
                Ok(group) => self.editor.move_bookmark_to_group(buffer, line, group),
                Err(e) => self.notify(Level::Warn, e),
            },
            (DialogId::RenameBookmarkGroupPick(groups), DialogResult::Choice(i)) => {
                if let Some(old) = groups.get(i) {
                    let shown = old.clone().unwrap_or_else(|| self.editor.default_group().to_string());
                    let message = format!("New name of '{shown}':");
                    self.dialog = Some(
                        Dialog::input(DialogId::RenameBookmarkGroup(old.clone()), "Rename Bookmark Group", &message, &shown, "Rename")
                            .selected(),
                    );
                }
            }
            (DialogId::RenameBookmarkGroup(old), DialogResult::Text(t)) => match self.editor.rename_bookmark_group(old.as_deref(), &t) {
                Err(e) => self.notify(Level::Warn, e),
                Ok(()) => {
                    if let Some(old) = old {
                        self.rewrite_stored_bookmark_group(&old, Some(t.trim()));
                    }
                }
            },
            (DialogId::DeleteBookmarkGroupPick(groups), DialogResult::Choice(i)) => {
                if let Some(name) = groups.get(i) {
                    let message = format!("Delete the group '{name}'?\nIts bookmarks move to '{}'.", self.editor.default_group());
                    self.dialog = Some(Dialog::confirm(
                        DialogId::DeleteBookmarkGroup(name.clone()),
                        "Delete Bookmark Group",
                        &message,
                        &["Delete", "Cancel"],
                    ));
                }
            }
            (DialogId::DeleteBookmarkGroup(name), DialogResult::Button(0)) => {
                self.editor.delete_bookmark_group(&name);
                self.rewrite_stored_bookmark_group(&name, None);
            }
            (DialogId::LineEnding(id), DialogResult::Choice(i)) => {
                let le = if i == 0 { crate::editor::buffer::LineEnding::Lf } else { crate::editor::buffer::LineEnding::CrLf };
                self.editor.set_line_ending(id, le);
            }
            (DialogId::Indent(id), DialogResult::Choice(i)) => self.editor.set_indent(id, i),
            (DialogId::LspRename(t), DialogResult::Text(name)) => self.lsp_rename_to(t, name),
            (DialogId::LspRename(t), DialogResult::TextChecked(name, in_text)) => self.lsp_rename_checked(t, name, in_text),
            (DialogId::TextRename(t), DialogResult::Text(name)) => self.text_rename_to(t, name),
            (DialogId::LspCodeAction(t), DialogResult::Choice(i)) => self.lsp_code_action_chosen(t, i),
            (DialogId::PipeSelection(id), DialogResult::Text(t)) => self.pipe_answer(id, t),
            (DialogId::SurroundWith { buffer, version, prefixes }, DialogResult::Choice(i)) => {
                self.surround_chosen(buffer, version, prefixes.get(i).cloned())
            }
            (DialogId::Language(id), DialogResult::Choice(i)) => {
                let def = i.checked_sub(1).and_then(|i| crate::editor::syntax::LANGUAGES.get(i));
                self.editor.set_language(id, def, &self.theme);
            }
            (DialogId::NewBranchName, DialogResult::Text(t)) => {
                let name = t.trim().to_string();
                if name.is_empty() || name.starts_with('-') || name.contains(char::is_whitespace) {
                    self.notify(Level::Warn, format!("Invalid branch name {name:?}"));
                } else {
                    self.git_request(GitRequest::NewBranchFromHead(name));
                }
            }
            (DialogId::LogFilterKind, DialogResult::Choice(i)) => self.log_filter_kind(i),
            (DialogId::LogFilterText, DialogResult::Text(t)) => self.edit_log_filter(|f| f.text = t.trim().to_string()),
            (DialogId::LogFilterAuthor, DialogResult::Text(t)) => self.edit_log_filter(|f| f.author = t.trim().to_string()),
            (DialogId::LogFilterPath, DialogResult::Text(t)) => {
                let path = t.trim().trim_start_matches("./").trim_end_matches('/').to_string();
                self.edit_log_filter(|f| f.path = if path == "." { String::new() } else { path })
            }
            (DialogId::LogBranch(revs), DialogResult::Choice(i)) => {
                if let Some(rev) = revs.get(i).cloned() {
                    self.edit_log_filter(|f| f.rev = rev);
                }
            }
            (DialogId::NewBranchAt { rev }, DialogResult::Text(t)) => {
                if let Some(name) = self.ref_name(&t, "branch") {
                    self.git_request(GitRequest::NewBranchAt { name, rev });
                }
            }
            (DialogId::BranchOps { branch, ops }, DialogResult::Choice(i)) => {
                if let Some(op) = ops.get(i).copied() {
                    self.branch_op(branch, op);
                }
            }
            (DialogId::RenameBranch { from }, DialogResult::Text(t)) => {
                if let Some(to) = self.ref_name(&t, "branch")
                    && to != from
                {
                    self.git_request(GitRequest::RenameBranch { from, to });
                }
            }
            (DialogId::DeleteBranch { name, force }, DialogResult::Button(0)) => self.git_request(GitRequest::DeleteBranch { name, force }),
            (DialogId::MergeBranch { name }, DialogResult::Button(0)) => self.git_request(GitRequest::Merge(name)),
            (DialogId::RebaseOnto { onto }, DialogResult::Button(0)) => self.git_request(GitRequest::Rebase(onto)),
            (DialogId::InteractiveRebase, DialogResult::Rebase(plan)) => self.git_request(GitRequest::InteractiveRebase(plan)),
            (DialogId::NewTag { sha }, DialogResult::Text(t)) => {
                if let Some(name) = self.ref_name(&t, "tag") {
                    self.git_request(GitRequest::NewTag { name, sha });
                }
            }
            (DialogId::DeleteTag { tags }, DialogResult::Choice(i)) => {
                if let Some(tag) = tags.get(i) {
                    self.confirm_delete_tag(tag.clone());
                }
            }
            (DialogId::DeleteTag { tags }, DialogResult::Button(0)) => {
                if let Some(tag) = tags.into_iter().next() {
                    self.git_request(GitRequest::DeleteTag(tag));
                }
            }
            (DialogId::RevertCommit { sha }, DialogResult::Button(0)) => self.git_request(crate::git::GitRequest::Revert(sha)),
            (DialogId::StashMessage { untracked }, DialogResult::Text(message)) => {
                self.git_request(crate::git::GitRequest::Stash(crate::git::repo::StashOp::Push { message, untracked }))
            }
            (DialogId::StashDrop { oid }, DialogResult::Button(0)) => {
                self.git_request(crate::git::GitRequest::Stash(crate::git::repo::StashOp::Drop { oid }))
            }
            (DialogId::DiscardHunk { patch }, DialogResult::Button(0)) => {
                let op = crate::git::GitOp::Discard;
                self.git_request(crate::git::GitRequest::ApplyPatch { patch, cached: false, reverse: true, op })
            }
            (DialogId::GitDiscard(items), DialogResult::Button(0)) => self.git_request(crate::git::GitRequest::Discard(items)),
            (DialogId::PushSetUpstream { branch, remote }, DialogResult::Button(0)) => {
                self.git_request(crate::git::GitRequest::PushUpstream { branch, remote })
            }
            (DialogId::PushUpstreamRemote { branch, remotes }, DialogResult::Choice(i)) => {
                if let Some(remote) = remotes.get(i) {
                    self.git_request(crate::git::GitRequest::PushUpstream { branch, remote: remote.clone() });
                }
            }
            (DialogId::SwitchRootDirty(root), DialogResult::Button(0)) => self.save_then(AfterSave::SwitchRoot(root)),
            (DialogId::SwitchRootDirty(root), DialogResult::Button(1)) => {
                self.snapshot_discarded(None);
                if !self.config.worktree.switch_closes_tabs {
                    self.close_dirty_tabs();
                }
                self.do_switch_root(root);
            }
            (DialogId::TreeNewKind(dir), DialogResult::Choice(2)) => self.new_from_template(dir),
            (DialogId::TreeNewKind(dir), DialogResult::Choice(i)) => {
                self.dialog = Some(crate::files::tree::new_entry_dialog(&dir, &self.workspace.root, i == 1));
            }
            (DialogId::TreeTemplate { dir, templates }, DialogResult::Choice(i)) => {
                if let Some(t) = templates.get(i) {
                    let rel = dir.strip_prefix(&self.workspace.root).unwrap_or(&dir).display().to_string();
                    let rel = if rel.is_empty() { "." } else { &rel };
                    let msg = format!("New file from {} in {rel}/:", t.name);
                    let initial = if std::path::Path::new(&t.name).extension().is_some() { "" } else { t.name.as_str() };
                    let id = DialogId::TreeTemplateName { dir: dir.clone(), template: t.clone() };
                    self.dialog = Some(Dialog::input(id, "New from Template", &msg, initial, "Create"));
                }
            }
            (DialogId::TreeTemplateName { dir, template }, DialogResult::Text(t)) => self.template_named(dir, template, t),
            (DialogId::TreeNew { dir, is_dir }, DialogResult::Text(t)) => match check_name(&t, true) {
                Ok(()) => self.run_fs_op(FsOp::Create { path: dir.join(t.trim()), is_dir, overwrite: false }),
                Err(e) => self.notify(Level::Warn, format!("New {}: {e}", if is_dir { "directory" } else { "file" })),
            },
            (DialogId::TreeRename(path), DialogResult::Text(t)) => match check_name(&t, false) {
                Ok(()) if path.file_name().is_some_and(|n| n == t.trim()) => {}
                Ok(()) => self.run_fs_op(FsOp::Rename { to: path.with_file_name(t.trim()), from: path, overwrite: false }),
                Err(e) => self.notify(Level::Warn, format!("Rename: {e}")),
            },
            (DialogId::TreeDelete(path), DialogResult::Button(0)) => self.run_fs_op(FsOp::Delete { path, recursive: true }),
            (DialogId::NewScratch, DialogResult::Choice(i)) => self.create_scratch(i),
            (DialogId::DeleteScratch(path), DialogResult::Button(b)) => self.finish_delete_scratch(path, b == 0),
            (DialogId::DeleteScratch(path), DialogResult::Cancel) => self.finish_delete_scratch(path, false),
            (DialogId::PutLabel(path), DialogResult::Text(t)) => self.finish_put_label(path, &t),
            (DialogId::RemoveLabel { name, entries }, DialogResult::Button(b)) => self.finish_remove_label(name, entries, b == 0),
            (DialogId::RemoveLabel { name, entries }, DialogResult::Cancel) => self.finish_remove_label(name, entries, false),
            (DialogId::RevertLabel { at, name, members }, DialogResult::Button(0)) => {
                let items = members.into_iter().map(|(path, e)| (path, e.blob)).collect();
                self.history.blobs(at, name, items);
            }
            (DialogId::Info, _) => {}
            (DialogId::LspConfirmEdit(seq), DialogResult::Button(b)) => self.lsp_confirm_edit(seq, b == 0),
            (DialogId::LspConfirmEdit(seq), DialogResult::Cancel) => self.lsp_confirm_edit(seq, false),
            (DialogId::DebugArtifact { seq }, DialogResult::Choice(i)) => self.debug_artifact_chosen(seq, Some(i)),
            (DialogId::DebugArtifact { seq }, DialogResult::Cancel) => self.debug_artifact_chosen(seq, None),
            (DialogId::DebugEvaluate, DialogResult::TextChecked(text, add)) => self.debug_evaluate(text, add),
            (DialogId::DebugBreakpoint { path, line }, DialogResult::Choice(i)) => {
                let field = match i {
                    0 => Some(BreakpointField::Condition),
                    1 => Some(BreakpointField::LogMessage),
                    2 => Some(BreakpointField::HitCount),
                    _ => None,
                };
                if let Some(field) = field {
                    self.debug_breakpoint_field(path, line, field);
                }
            }
            (DialogId::DebugBreakpointText { path, line, field }, DialogResult::Text(t)) => {
                self.debug_set_breakpoint_text(path, line, field, &t)
            }
            (_, DialogResult::Cancel) => {}
            (
                id @ (DialogId::WorktreeCreateKind
                | DialogId::WorktreeNewBranchName
                | DialogId::WorktreeExistingBranch(_)
                | DialogId::WorktreePath { .. }
                | DialogId::WorktreeSwitchAfterCreate(_)
                | DialogId::WorktreeRemove { .. }),
                res,
            ) => self.finish_worktree_dialog(id, res),
            (id, res) => tracing::debug!("dialog {id:?} -> {res:?} (no handler yet)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::app::tests::test_app;
    use crate::ui::dialog::DialogKind;

    /// Type `z` into the open input dialog; what the field then reads.
    fn typed_z(app: &mut App) -> String {
        app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        match app.dialog.as_ref().map(|d| &d.kind) {
            Some(DialogKind::Input { input, .. }) => input.text.clone(),
            _ => panic!("no input dialog"),
        }
    }

    #[tokio::test]
    async fn rename_branch_opens_with_the_name_selected() {
        let (mut app, dir) = test_app("rename-branch-selected");
        let b = BranchInfo { name: "dev".into(), upstream: None, ahead: 0, behind: 0, current: false, remote: false };
        app.branch_op(b, BranchOp::Rename);
        assert_eq!(typed_z(&mut app), "z");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rename_bookmark_group_opens_with_the_name_selected() {
        let (mut app, dir) = test_app("rename-group-selected");
        app.finish_dialog(DialogId::RenameBookmarkGroupPick(vec![None]), DialogResult::Choice(0));
        assert_eq!(typed_z(&mut app), "z");
        let _ = std::fs::remove_dir_all(dir);
    }
}
