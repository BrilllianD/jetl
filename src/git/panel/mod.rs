//! Git tool window (bottom): tabs Commit | Log | Stash | Shelf | Console.
//!
//! Commit: change list grouped Staged / Unstaged / Untracked with stage
//! checkboxes, the diff of the selected entry, and the commit message box.
//! Log: a branch tree (HEAD, Local, Remote), `git log --graph` rows, details of the selected commit, and a diff
//! of a file in it. Stash: the stash list, files of a stash and their diff.
//! Shelf: the shelved patches and the files of one.
//! Console: output of CLI operations.
//!
//! This module holds the shared state, input routing, the header and the
//! console; the diff pane comes from `crate::ui::diff`; `commit.rs`, `log.rs`,
//! `stash.rs` and `shelf.rs` hold the tabs.
//!
//! The panel only holds state; all git work is requested through
//! `Effect::Git` and the results are fed back by the app.

use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::Frame;
use ratatui::buffer::Buffer as Screen;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::diff::DiffDoc;
use super::model::{BranchInfo, BranchOp, CommitDetails, DiffKey, DiffSpan, LogFilter, LogRow, ProgressAction, Section, StashEntry};
use super::{GitRequest, GitService};
use crate::actions::{Action, GitAction};
use crate::config::FileIcons;
use crate::config::theme::Theme;
use crate::ctx::Ctx;
use crate::event::{Effect, Level, Mouse};
use crate::ui::diff::{DiffOpts, DiffPane, DiffToggle, render_diff, render_diff_header};
use crate::ui::focus::PanelId;
use crate::ui::menu::MenuItem;
use crate::ui::tool_window_block;
use crate::ui::widgets::list::ListState;
use crate::ui::widgets::put;
use crate::ui::widgets::text_input::TextInput;

mod branches;
mod commit;
mod file_tree;
mod log;
mod shelf;
mod split;
mod stash;

use log::{CommitAction, LogFilterPart};
use split::{GitSplit, GitSplits};
use stash::StashAction;

/// Stored in sessions (`SessionLayout::git_tab`); add variants, never
/// rename them. "History" was the local history tab (now the Local History
/// window): a session saved on it opens on Commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GitTab {
    #[serde(alias = "History")]
    Commit,
    Log,
    Console,
    Stash,
    Shelf,
}

impl GitTab {
    /// The tabs in on-screen order (`render_header`), which is not the
    /// variant order: variants are stored in sessions.
    pub const ORDER: [GitTab; 5] = [GitTab::Commit, GitTab::Log, GitTab::Stash, GitTab::Shelf, GitTab::Console];

    /// The next tab to the right, or to the left, wrapping around.
    pub fn step(self, forward: bool) -> GitTab {
        let n = Self::ORDER.len();
        let i = Self::ORDER.iter().position(|t| *t == self).unwrap_or(0);
        Self::ORDER[if forward { (i + 1) % n } else { (i + n - 1) % n }]
    }
}

/// Which part of the window has keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Area {
    Changes,
    Diff,
    Message,
    Log,
    /// The Log tab's branch tree.
    Branches,
    Files,
    LogDiff,
    Stashes,
    StashFiles,
    StashDiff,
    /// The Shelf tab's entry list.
    Shelves,
    ShelfFiles,
    Console,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Btn {
    Tab(GitTab),
    Progress(ProgressAction),
    Amend,
    Refresh,
    Fetch,
    Pull,
    Push,
    StageAll,
    UnstageAll,
    Commit,
    CommitPush,
    Back,
    StashPush,
    StashUntracked,
    StashPop,
    StashApply,
    StashDrop,
    ShelfUnshelve,
    ShelfShow,
    ShelfDelete,
    Diff(DiffToggle),
    LogClearFilter,
    LogFilter(LogFilterPart),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListRow {
    Header(Section, usize),
    Entry(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsoleKind {
    Command,
    Output,
    Error,
}

pub struct GitPanel {
    pub tab: GitTab,
    area: Area,
    rows: Vec<ListRow>,
    list: ListState,
    pub message: TextInput,
    /// The next commit replaces HEAD.
    amend: bool,
    /// The HEAD message put in the box when amend turned on; cleared again
    /// when amend turns off unedited.
    amend_prefill: Option<String>,
    /// Earlier commit messages of the repository, newest first.
    history: Vec<String>,
    /// Position in `history` while recalling, and the text typed before.
    history_pos: Option<usize>,
    history_draft: String,
    diff: DiffPane,
    log: Vec<LogRow>,
    /// Lanes after the last listed commit, for the next page.
    log_graph: crate::git::graph::LogGraph,
    log_list: ListState,
    /// Selected Log rows besides the cursor row; empty means only the cursor.
    log_sel: std::collections::BTreeSet<usize>,
    /// The row a Shift range starts from.
    log_anchor: usize,
    log_loaded: bool,
    /// The filter of the log request in flight.
    log_loading: Option<LogFilter>,
    /// A reload asked for while a request of the same filter was in flight; sent when it lands.
    log_reload: bool,
    log_filter: LogFilter,
    /// `[git] log_all`, for the branch label.
    log_all: bool,
    log_end: bool,
    log_page: usize,
    details: Option<CommitDetails>,
    details_error: Option<String>,
    files_list: ListState,
    /// The details' files as a tree; `files_list` indexes its rows.
    log_tree: file_tree::FileTree,
    /// The spans of the several selected rows the details show or await;
    /// `None` with one row selected. Stale-result key of `set_log_files`.
    log_union: Option<Vec<DiffSpan>>,
    /// The diff key of each file of the union, parallel to `details.files`.
    log_keys: Vec<DiffKey>,
    log_diff: DiffPane,
    stashes: Vec<StashEntry>,
    /// Stash push includes untracked files (Stash tab toggle).
    stash_untracked: bool,
    stash_error: Option<String>,
    stash_list: ListState,
    stash_details: Option<CommitDetails>,
    stash_details_error: Option<String>,
    stash_files: ListState,
    stash_diff: DiffPane,
    shelf: Vec<crate::git::shelf::ShelfEntry>,
    /// The formatted time of each entry of `shelf`.
    shelf_when: Vec<String>,
    shelf_error: Option<String>,
    /// Version of the shelf list held; an older answer is dropped.
    shelf_version: u64,
    /// Local time offset in seconds (tests set a fixed one).
    pub shelf_offset: fn(i64) -> i64,
    shelf_list: ListState,
    shelf_files: ListState,
    /// Layout of every diff pane (Alt+U, Alt+F, or the header toggles).
    diff_opts: DiffOpts,
    console: Vec<(ConsoleKind, String)>,
    /// Lines scrolled up from the bottom of the console.
    console_scroll: usize,
    pub branches: Vec<BranchInfo>,
    branch_list: ListState,
    /// Collapsed header rows of the branch tree.
    branch_collapsed: std::collections::HashSet<branches::BranchRow>,
    /// `ui.file_icons`, set by `App::sync_file_icons`.
    pub file_icons: FileIcons,
    hits: Vec<(Btn, Rect)>,
    changes_rect: Rect,
    message_rect: Rect,
    diff_rect: Rect,
    log_rect: Rect,
    branches_rect: Rect,
    files_rect: Rect,
    stash_rect: Rect,
    stash_files_rect: Rect,
    shelf_rect: Rect,
    /// The rows of the shelf list: `shelf_rect` below the error line, if one is shown.
    shelf_rows_rect: Rect,
    shelf_files_rect: Rect,
    console_rect: Rect,
    /// Stored pane widths; `None` is today's formula.
    splits: GitSplits,
    /// Separator column of each shown split and the x of the pane left of it; rebuilt every render.
    seps: Vec<(GitSplit, Rect, u16)>,
    /// The split being dragged and its pane-left x.
    resizing: Option<(GitSplit, u16)>,
}

impl Default for GitPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl GitPanel {
    pub fn new() -> Self {
        Self {
            tab: GitTab::Commit,
            area: Area::Changes,
            rows: Vec::new(),
            list: ListState::default(),
            message: TextInput::new(true),
            amend: false,
            amend_prefill: None,
            history: Vec::new(),
            history_pos: None,
            history_draft: String::new(),
            diff: DiffPane::new(true),
            log: Vec::new(),
            log_graph: Default::default(),
            log_list: ListState::default(),
            log_sel: Default::default(),
            log_anchor: 0,
            log_loaded: false,
            log_loading: None,
            log_reload: false,
            log_filter: LogFilter::default(),
            log_all: false,
            log_end: false,
            log_page: 500,
            details: None,
            details_error: None,
            files_list: ListState::default(),
            log_tree: Default::default(),
            log_union: None,
            log_keys: Vec::new(),
            log_diff: DiffPane::new(true),
            stashes: Vec::new(),
            stash_untracked: false,
            stash_error: None,
            stash_list: ListState::default(),
            stash_details: None,
            stash_details_error: None,
            stash_files: ListState::default(),
            stash_diff: DiffPane::new(true),
            shelf: Vec::new(),
            shelf_when: Vec::new(),
            shelf_error: None,
            shelf_version: 0,
            shelf_offset: crate::ui::event_log::local_offset,
            shelf_list: ListState::default(),
            shelf_files: ListState::default(),
            diff_opts: DiffOpts { unified: None, collapse: true },
            console: Vec::new(),
            console_scroll: 0,
            branches: Vec::new(),
            branch_list: ListState::default(),
            branch_collapsed: Default::default(),
            file_icons: FileIcons::None,
            hits: Vec::new(),
            changes_rect: Rect::default(),
            message_rect: Rect::default(),
            diff_rect: Rect::default(),
            log_rect: Rect::default(),
            branches_rect: Rect::default(),
            files_rect: Rect::default(),
            stash_rect: Rect::default(),
            stash_files_rect: Rect::default(),
            shelf_rect: Rect::default(),
            shelf_rows_rect: Rect::default(),
            shelf_files_rect: Rect::default(),
            console_rect: Rect::default(),
            splits: GitSplits::default(),
            seps: Vec::new(),
            resizing: None,
        }
    }

    /// Forget everything about the previous root (phase 4 root switch). The
    /// commit message and console survive.
    pub fn reset(&mut self) {
        let message = std::mem::take(&mut self.message);
        let console = std::mem::take(&mut self.console);
        let tab = self.tab;
        let (log_page, log_all) = (self.log_page, self.log_all);
        let shelf_offset = self.shelf_offset;
        *self = Self::new();
        self.shelf_offset = shelf_offset;
        self.log_all = log_all;
        self.message = message;
        self.console = console;
        self.tab = tab;
        self.log_page = log_page;
        self.area = Self::default_area(tab);
    }

    /// The operations of branch `b` as menu rows: the Log menu's `Branch '<name>'` submenu and the
    /// branches pane's menu. Ops git refuses mid-operation are disabled while one blocks switching.
    pub(super) fn branch_op_items(&self, b: &BranchInfo, git: &GitService) -> Vec<MenuItem> {
        let current = git.snapshot().and_then(|s| s.branch.as_deref());
        let busy = git.in_progress().is_some_and(|ip| ip.kind.blocks_switching());
        BranchOp::for_branch(b, current)
            .into_iter()
            .map(|(op, label)| {
                let action = Action::Git(GitAction::BranchOp { branch: b.name.clone(), op });
                MenuItem::new(label, action).enabled(!(busy && op.refused_mid_operation()))
            })
            .collect()
    }

    pub fn log_loaded(&self) -> bool {
        self.log_loaded
    }

    pub fn set_log_page(&mut self, n: usize) {
        self.log_page = n.max(1);
    }

    pub fn set_log_all(&mut self, all: bool) {
        self.log_all = all;
    }

    /// The theme changed (hot reload): the diff panes compute their syntax
    /// colors again on the next render.
    pub fn theme_changed(&mut self) {
        for pane in [&mut self.diff, &mut self.log_diff, &mut self.stash_diff] {
            pane.restyle();
        }
    }

    fn default_area(tab: GitTab) -> Area {
        match tab {
            GitTab::Commit => Area::Changes,
            GitTab::Log => Area::Log,
            GitTab::Stash => Area::Stashes,
            GitTab::Shelf => Area::Shelves,
            GitTab::Console => Area::Console,
        }
    }

    pub fn set_diff(&mut self, key: &DiffKey, result: anyhow::Result<DiffDoc>) {
        match key {
            DiffKey::Change { .. } => self.diff.set(key, result),
            // A commit diff is shown by the Log tab or by the Stash tab
            // (stashes are commits); each pane ignores keys it does not show.
            DiffKey::Commit { .. } if self.stash_diff.key.as_ref() == Some(key) => self.stash_diff.set(key, result),
            DiffKey::Commit { .. } | DiffKey::Range { .. } => self.log_diff.set(key, result),
            // Local history diffs go to the Local History window.
            DiffKey::Local { .. } | DiffKey::Text { .. } => {}
        }
    }

    /// Details of a commit: the selected log commit or the selected stash.
    pub fn set_details(&mut self, sha: &str, result: anyhow::Result<CommitDetails>, root: &std::path::Path) {
        if self.selected_stash().is_some_and(|s| s.oid == sha) {
            self.set_stash_details(result);
        } else {
            self.set_log_details(sha, result, root);
        }
    }

    /// Record a finished operation in the console.
    pub fn log_op(&mut self, label: &str, ok: bool, output: &str) {
        self.console.push((ConsoleKind::Command, format!("$ {label}")));
        let kind = if ok { ConsoleKind::Output } else { ConsoleKind::Error };
        for line in output.lines() {
            self.console.push((kind, line.to_string()));
        }
        if !ok && output.trim().is_empty() {
            self.console.push((kind, "failed".into()));
        }
        if self.console.len() > 5000 {
            self.console.drain(..self.console.len() - 5000);
        }
        self.console_scroll = 0;
    }

    /// Switch tabs, loading the log the first time it shows.
    pub fn set_tab(&mut self, tab: GitTab, cx: &mut Ctx) {
        self.tab = tab;
        self.area = Self::default_area(tab);
        if tab == GitTab::Log && !self.log_loaded {
            self.request_log(cx);
        }
        if tab == GitTab::Console {
            self.console_scroll = 0;
        }
        if tab == GitTab::Shelf {
            cx.effects.push(Effect::Git(GitRequest::LoadShelf));
        }
    }

    /// The Git window's diff layout options (a new diff tab starts with them).
    pub(crate) fn diff_opts(&self) -> DiffOpts {
        self.diff_opts
    }

    fn push_diff_tab(&self, key: DiffKey, cx: &mut Ctx) {
        let title = crate::editor::diff_tab::file_title(&key);
        cx.effects.push(Effect::OpenDiffTab { title, files: vec![key], at: 0 });
    }

    /// `git.show_diff`: the selected file in a diff tab; in the Log list the selected commits.
    fn show_diff(&mut self, cx: &mut Ctx) {
        let key = match (self.tab, self.area) {
            (GitTab::Commit, Area::Changes | Area::Diff) => match self.change_diff_target(cx.git) {
                Some(Ok(k)) => Some(k),
                Some(Err(abs)) => return cx.effects.push(Effect::OpenOrResolve(abs)),
                None => None,
            },
            (GitTab::Log, Area::Log | Area::Branches) => return self.show_commits_diff(cx),
            (GitTab::Log, Area::Files) => self.log_file_key(),
            (GitTab::Log, Area::LogDiff) => self.log_diff.key.clone(),
            (GitTab::Stash, Area::StashFiles) => self.stash_file_key(),
            (GitTab::Stash, Area::StashDiff) => self.stash_diff.key.clone(),
            (GitTab::Shelf, _) => return self.show_shelf_patch(cx),
            _ => None,
        };
        match key {
            Some(k) => self.push_diff_tab(k, cx),
            None => cx.notify(Level::Info, "Select a file to show its diff"),
        }
    }

    pub fn handle_action(&mut self, a: &GitAction, cx: &mut Ctx) -> bool {
        use GitAction as G;
        match a {
            G::Refresh => {
                cx.effects.push(Effect::Git(GitRequest::Refresh));
                if self.tab == GitTab::Shelf {
                    cx.effects.push(Effect::Git(GitRequest::LoadShelf));
                }
            }
            G::ToggleStage => match (self.tab, self.area) {
                (GitTab::Commit, Area::Diff) => self.hunk_op(false, cx),
                (GitTab::Log, Area::Branches) => self.activate_branch_row(cx),
                (GitTab::Commit, _) => self.toggle_selected(cx),
                _ => {}
            },
            G::LogFilter => {
                if self.tab != GitTab::Log {
                    self.set_tab(GitTab::Log, cx);
                }
                let items = ["Branch", "Text in message", "Author", "Path", "Clear all filters"].map(String::from).to_vec();
                cx.effects.push(Effect::Dialog(crate::ui::dialog::Dialog::choice(
                    crate::ui::dialog::DialogId::LogFilterKind,
                    "Filter Log",
                    "",
                    items,
                )));
            }
            G::FileHistory | G::ResolveConflicts | G::Init => {}
            G::ContinueOperation => cx.effects.push(Effect::Git(GitRequest::Progress(ProgressAction::Continue))),
            G::SkipOperation => cx.effects.push(Effect::Git(GitRequest::Progress(ProgressAction::Skip))),
            G::AbortOperation => cx.effects.push(Effect::Git(GitRequest::Progress(ProgressAction::Abort))),
            G::ContextMenu => {
                if self.tab == GitTab::Log && self.area == Area::Branches {
                    self.branch_menu(None, cx)
                } else if self.tab == GitTab::Log && self.area == Area::Files {
                    self.log_file_menu(None, cx)
                } else {
                    self.log_context_menu(None, cx)
                }
            }
            G::BranchOp { branch, op } => match self.branches.iter().find(|b| b.name == *branch) {
                Some(b) => cx.effects.push(Effect::Git(GitRequest::BranchOp { branch: b.clone(), op: *op })),
                None => cx.notify(Level::Info, format!("Branch '{branch}' no longer exists")),
            },
            G::LogFileOp(op) => self.log_file_op(*op, cx),
            G::LogShowDiff => self.show_commits_diff(cx),
            G::LogShowPatch => self.show_commits_patch(cx),
            G::ShowDiff => self.show_diff(cx),
            G::CopySha => self.commit_action(CommitAction::CopySha, cx),
            G::LogCheckout => self.commit_action(CommitAction::Checkout, cx),
            G::LogNewBranch => self.commit_action(CommitAction::NewBranch, cx),
            G::LogCherryPick => self.commit_action(CommitAction::CherryPick, cx),
            G::LogRevert => self.commit_action(CommitAction::Revert, cx),
            G::LogReset => self.commit_action(CommitAction::Reset, cx),
            G::LogInteractiveRebase => self.commit_action(CommitAction::InteractiveRebase, cx),
            G::LogNewTag => self.commit_action(CommitAction::NewTag, cx),
            G::LogDeleteTag => self.commit_action(CommitAction::DeleteTag, cx),
            G::ToggleDiffLayout => self.toggle_diff_layout(),
            G::ToggleDiffCollapse => self.toggle_diff_collapse(),
            G::NextHunk | G::PrevHunk => {
                let forward = *a == G::NextHunk;
                if !self.diff_pane().step_block(forward) {
                    cx.notify(Level::Info, if forward { "No more changes below" } else { "No more changes above" });
                }
            }
            G::StageAll => cx.effects.push(Effect::Git(GitRequest::StageAll)),
            G::Discard => match (self.tab, self.area) {
                (GitTab::Commit, Area::Diff) => self.hunk_op(true, cx),
                (GitTab::Commit, _) => self.discard_selected(cx),
                _ => {}
            },
            G::UnstageAll => cx.effects.push(Effect::Git(GitRequest::UnstageAll)),
            G::Commit => self.commit(false, cx),
            G::CommitAndPush => self.commit(true, cx),
            G::ToggleAmend => self.toggle_amend(cx),
            G::MessageOlder | G::MessageNewer => {
                self.tab = GitTab::Commit;
                self.area = Area::Message;
                self.recall(*a == G::MessageOlder);
            }
            G::LineUp | G::LineDown | G::LineExtendUp | G::LineExtendDown if self.tab == GitTab::Commit && self.area == Area::Diff => {
                let forward = matches!(a, G::LineDown | G::LineExtendDown);
                let extend = matches!(a, G::LineExtendUp | G::LineExtendDown);
                if !self.diff.step_line(forward, extend) {
                    cx.notify(Level::Info, if forward { "No more changed lines below" } else { "No more changed lines above" });
                }
            }
            G::LineUp | G::LineDown => {
                self.tab = GitTab::Commit;
                self.area = Area::Message;
                self.recall(*a == G::LineUp);
            }
            G::LineExtendUp | G::LineExtendDown => {}
            G::CommitBox | G::FocusMessage => {
                self.tab = GitTab::Commit;
                self.area = Area::Message;
                cx.focus(PanelId::Git);
            }
            G::Push => cx.effects.push(Effect::Git(GitRequest::Push)),
            G::PushOptions => cx.effects.push(Effect::Git(GitRequest::PushDialog)),
            G::Pull => cx.effects.push(Effect::Git(GitRequest::Pull)),
            G::Fetch => cx.effects.push(Effect::Git(GitRequest::Fetch)),
            G::Branches => cx.effects.push(Effect::Git(GitRequest::BranchesPopup)),
            G::NewBranch => cx.effects.push(Effect::Git(GitRequest::NewBranch)),
            G::TabCommit => self.set_tab(GitTab::Commit, cx),
            G::TabLog => self.set_tab(GitTab::Log, cx),
            G::TabConsole => self.set_tab(GitTab::Console, cx),
            G::TabStash => self.set_tab(GitTab::Stash, cx),
            G::StashPush => self.stash_push(cx),
            G::StashIncludeUntracked => self.stash_untracked = !self.stash_untracked,
            G::Shelve => self.shelve_selected(cx),
            G::Unshelve | G::StashApply if self.tab == GitTab::Shelf => self.unshelve_selected(cx),
            G::DeleteShelfEntry | G::StashDrop if self.tab == GitTab::Shelf => self.delete_shelf_selected(cx),
            G::StashPop if self.tab == GitTab::Shelf => {}
            G::Unshelve => self.set_tab(GitTab::Shelf, cx),
            G::DeleteShelfEntry => self.set_tab(GitTab::Shelf, cx),
            G::StashPop | G::StashApply | G::StashDrop => {
                if self.tab != GitTab::Stash {
                    // Pick a stash first; Delete elsewhere does nothing.
                    if *a != G::StashDrop {
                        self.set_tab(GitTab::Stash, cx);
                    }
                } else {
                    let action = match a {
                        G::StashPop => StashAction::Pop,
                        G::StashApply => StashAction::Apply,
                        _ => StashAction::Drop,
                    };
                    self.stash_action(action, cx);
                }
            }
            G::Up => self.move_by(-1, cx),
            G::Down => self.move_by(1, cx),
            G::ExtendUp | G::ExtendDown => {
                let delta: isize = if *a == G::ExtendUp { -1 } else { 1 };
                if self.area == Area::Log && self.tab == GitTab::Log {
                    let to = self.log_list.selected.saturating_add_signed(delta).min(self.log.len().saturating_sub(1));
                    self.extend_log_selection(to, cx);
                } else {
                    self.move_by(delta, cx);
                }
            }
            G::PageUp => self.move_by(-(self.page() as isize), cx),
            G::PageDown => self.move_by(self.page() as isize, cx),
            G::Left => match self.area {
                Area::Diff => self.area = Area::Changes,
                Area::Files => self.files_left(),
                Area::LogDiff => self.close_log_diff(),
                Area::StashFiles => self.area = Area::Stashes,
                Area::StashDiff => self.close_stash_diff(),
                Area::ShelfFiles => self.area = Area::Shelves,
                Area::Log if self.branches_rect.width > 0 => self.area = Area::Branches,
                Area::Changes | Area::Message | Area::Branches | Area::Log | Area::Stashes | Area::Shelves | Area::Console => {}
            },
            G::Right => match self.area {
                Area::Changes if self.diff.key.is_some() => self.area = Area::Diff,
                Area::Branches => self.area = Area::Log,
                Area::Log if self.details.is_some() => self.area = Area::Files,
                Area::Files => self.files_right(cx),
                Area::Stashes if self.stash_details.is_some() => self.area = Area::StashFiles,
                Area::StashFiles => self.open_stash_file(cx),
                Area::Shelves if self.selected_shelf().is_some_and(|e| !e.files.is_empty()) => self.area = Area::ShelfFiles,
                _ => {}
            },
            G::OpenFile => match self.area {
                Area::Changes | Area::Diff => self.open_selected_file(cx),
                Area::Log => {
                    if self.details.as_ref().is_some_and(|d| !d.files.is_empty()) {
                        self.area = Area::Files;
                    }
                }
                Area::Branches => self.open_branch_row(cx),
                Area::Files => self.files_enter(cx),
                Area::Stashes => {
                    if self.stash_details.as_ref().is_some_and(|d| !d.files.is_empty()) {
                        self.area = Area::StashFiles;
                    }
                }
                Area::StashFiles => self.open_stash_file(cx),
                Area::Shelves => {
                    if self.selected_shelf().is_some_and(|e| !e.files.is_empty()) {
                        self.area = Area::ShelfFiles;
                    }
                }
                Area::ShelfFiles => self.show_shelf_patch(cx),
                Area::Message | Area::LogDiff | Area::StashDiff | Area::Console => {}
            },
            G::NextSection => {
                self.area = match self.area {
                    Area::Changes => Area::Diff,
                    Area::Diff => Area::Message,
                    Area::Message => Area::Changes,
                    Area::Log => Area::Files,
                    Area::Files if self.branches_rect.width > 0 => Area::Branches,
                    Area::Files => Area::Log,
                    Area::Branches => Area::Log,
                    Area::Stashes => Area::StashFiles,
                    Area::StashFiles => Area::Stashes,
                    Area::Shelves => Area::ShelfFiles,
                    Area::ShelfFiles => Area::Shelves,
                    a => a,
                }
            }
            G::Escape => match self.area {
                Area::Diff if self.diff.line.is_some() => {
                    self.diff.line = None;
                    self.diff.line_anchor = None;
                }
                Area::LogDiff => self.close_log_diff(),
                Area::StashDiff => self.close_stash_diff(),
                Area::Message | Area::Diff => self.area = Area::Changes,
                Area::Files | Area::Branches => self.area = Area::Log,
                Area::StashFiles => self.area = Area::Stashes,
                Area::ShelfFiles => self.area = Area::Shelves,
                _ => cx.focus(PanelId::Editor),
            },
        }
        true
    }

    fn page(&self) -> usize {
        let rows = match self.area {
            Area::Changes => self.list.viewport,
            Area::Diff => self.diff.page,
            Area::LogDiff => self.log_diff.page,
            Area::Log => self.log_list.viewport,
            Area::Branches => self.branch_list.viewport,
            Area::Files => self.files_list.viewport,
            Area::Stashes => self.stash_list.viewport,
            Area::StashFiles => self.stash_files.viewport,
            Area::StashDiff => self.stash_diff.page,
            Area::Shelves => self.shelf_list.viewport,
            Area::ShelfFiles => self.shelf_files.viewport,
            Area::Console | Area::Message => self.console_rect.height as usize,
        };
        rows.saturating_sub(1).max(1)
    }

    fn move_by(&mut self, delta: isize, cx: &mut Ctx) {
        let step = |l: &mut ListState| {
            if delta < 0 { l.up(delta.unsigned_abs()) } else { l.down(delta as usize) }
        };
        match self.area {
            Area::Changes => {
                step(&mut self.list);
                self.sync_diff(false, cx);
            }
            Area::Diff => self.diff.scroll_by(delta),
            Area::LogDiff => self.log_diff.scroll_by(delta),
            Area::Log => {
                step(&mut self.log_list);
                self.log_sel.clear();
                self.log_anchor = self.log_list.selected;
                self.sync_details(cx);
                self.maybe_page_log(cx);
            }
            Area::Branches => {
                self.branch_list.fit(self.branch_rows().len(), self.branch_list.viewport);
                step(&mut self.branch_list)
            }
            Area::Files => step(&mut self.files_list),
            Area::Stashes => {
                step(&mut self.stash_list);
                self.sync_stash_details(cx);
            }
            Area::StashFiles => step(&mut self.stash_files),
            Area::StashDiff => self.stash_diff.scroll_by(delta),
            Area::Shelves => {
                let before = self.shelf_list.selected;
                step(&mut self.shelf_list);
                if self.shelf_list.selected != before {
                    self.sync_shelf_files();
                }
            }
            Area::ShelfFiles => step(&mut self.shelf_files),
            Area::Console => self.console_scroll = self.console_scroll.saturating_add_signed(-delta).min(self.console.len()),
            Area::Message => {}
        }
    }

    #[expect(dead_code, reason = "read and restored by the session, run 42 Slice 3")]
    pub fn splits(&self) -> GitSplits {
        self.splits
    }

    #[expect(dead_code, reason = "read and restored by the session, run 42 Slice 3")]
    pub fn set_splits(&mut self, s: GitSplits) {
        self.splits = s;
    }

    pub fn handle_mouse(&mut self, m: &Mouse, _area: Rect, cx: &mut Ctx) -> bool {
        let p = Position::new(m.x, m.y);
        if matches!(m.kind, MouseEventKind::Down(_)) {
            self.resizing = None;
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((split, _, left)) = self.seps.iter().find(|(_, r, _)| r.contains(p)).copied() {
                    self.resizing = Some((split, left));
                    return true;
                }
                if let Some(btn) = self.hits.iter().find(|(_, r)| r.contains(p)).map(|(b, _)| *b) {
                    self.click_button(btn, cx);
                    return true;
                }
                self.click_tab(m, p, cx);
                true
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.tab == GitTab::Log {
                    self.click_log_tab(m, p, cx);
                }
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if self.resizing.is_some() => {
                if let Some((split, left)) = self.resizing {
                    self.splits.set(split, Some(m.x.saturating_sub(left)));
                }
                true
            }
            MouseEventKind::Up(_) if self.resizing.is_some() => {
                self.resizing = None;
                true
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d: isize = if m.kind == MouseEventKind::ScrollUp { -3 } else { 3 };
                if self.changes_rect.contains(p) {
                    self.list.scroll(d as i32);
                } else if self.diff_rect.contains(p) {
                    self.diff_pane().scroll_by(d);
                } else if self.stash_rect.contains(p) {
                    self.stash_list.scroll(d as i32);
                } else if self.stash_files_rect.contains(p) {
                    self.stash_files.scroll(d as i32);
                } else if self.shelf_rect.contains(p) {
                    self.shelf_list.scroll(d as i32);
                } else if self.shelf_files_rect.contains(p) {
                    self.shelf_files.scroll(d as i32);
                } else if self.branches_rect.contains(p) {
                    self.branch_list.scroll(d as i32);
                } else if self.log_rect.contains(p) {
                    self.log_list.scroll(d as i32);
                    self.maybe_page_log(cx);
                } else if self.files_rect.contains(p) {
                    self.files_list.scroll(d as i32);
                } else if self.console_rect.contains(p) {
                    self.console_scroll = self.console_scroll.saturating_add_signed(-d).min(self.console.len());
                } else if self.message_rect.contains(p) {
                    if d < 0 { self.message.up() } else { self.message.down() }
                }
                true
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                let inside = self.diff_rect.contains(p);
                let pane = self.diff_pane();
                if inside {
                    pane.hscroll = if m.kind == MouseEventKind::ScrollLeft { pane.hscroll.saturating_sub(4) } else { pane.hscroll + 4 };
                }
                true
            }
            _ => false,
        }
    }

    fn click_tab(&mut self, m: &Mouse, p: Position, cx: &mut Ctx) {
        match self.tab {
            GitTab::Commit => self.click_commit_tab(m, p, cx),
            GitTab::Log => self.click_log_tab(m, p, cx),
            GitTab::Stash => self.click_stash_tab(m, p, cx),
            GitTab::Shelf => self.click_shelf_tab(m, p, cx),
            GitTab::Console => self.area = Area::Console,
        }
    }

    /// Flip the diff panes between unified and side-by-side (from what the
    /// current tab shows); the choice then holds at any width.
    fn toggle_diff_layout(&mut self) {
        let unified = self.diff_pane().unified;
        self.diff_opts.unified = Some(!unified);
    }

    fn toggle_diff_collapse(&mut self) {
        self.diff_opts.collapse = !self.diff_opts.collapse;
    }

    /// The diff pane of the current tab.
    fn diff_pane(&mut self) -> &mut DiffPane {
        match self.tab {
            GitTab::Log => &mut self.log_diff,
            GitTab::Stash => &mut self.stash_diff,
            GitTab::Commit | GitTab::Shelf | GitTab::Console => &mut self.diff,
        }
    }

    fn click_button(&mut self, btn: Btn, cx: &mut Ctx) {
        let req = match btn {
            Btn::Tab(t) => return self.set_tab(t, cx),
            Btn::Commit => return self.commit(false, cx),
            Btn::Amend => return self.toggle_amend(cx),
            Btn::CommitPush => return self.commit(true, cx),
            Btn::Back if self.tab == GitTab::Stash => return self.close_stash_diff(),
            Btn::Back => return self.close_log_diff(),
            Btn::StashPush => return self.stash_push(cx),
            Btn::StashUntracked => {
                self.stash_untracked = !self.stash_untracked;
                return;
            }
            Btn::StashPop => return self.stash_action(StashAction::Pop, cx),
            Btn::StashApply => return self.stash_action(StashAction::Apply, cx),
            Btn::StashDrop => return self.stash_action(StashAction::Drop, cx),
            Btn::ShelfUnshelve => return self.unshelve_selected(cx),
            Btn::ShelfShow => return self.show_shelf_patch(cx),
            Btn::ShelfDelete => return self.delete_shelf_selected(cx),
            Btn::Diff(DiffToggle::Layout) => return self.toggle_diff_layout(),
            Btn::LogClearFilter => return self.set_log_filter(LogFilter::default(), cx),
            Btn::LogFilter(part) => return self.log_filter_dialog(part, cx),
            Btn::Diff(DiffToggle::Collapse) => return self.toggle_diff_collapse(),
            Btn::Refresh => GitRequest::Refresh,
            Btn::Fetch => GitRequest::Fetch,
            Btn::Pull => GitRequest::Pull,
            Btn::Push => GitRequest::Push,
            Btn::Progress(a) => GitRequest::Progress(a),
            Btn::StageAll => GitRequest::StageAll,
            Btn::UnstageAll => GitRequest::UnstageAll,
        };
        cx.effects.push(Effect::Git(req));
    }

    // ---- rendering -------------------------------------------------------

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool, theme: &Theme, git: &GitService) {
        let title = match git.branch_label() {
            Some(b) => format!(" Git: {b} "),
            None => " Git ".to_string(),
        };
        let block = tool_window_block(&title, focused, theme);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.clear();
        self.seps.clear();
        for r in [
            &mut self.changes_rect,
            &mut self.message_rect,
            &mut self.diff_rect,
            &mut self.log_rect,
            &mut self.branches_rect,
            &mut self.files_rect,
            &mut self.stash_rect,
            &mut self.stash_files_rect,
            &mut self.shelf_rect,
            &mut self.shelf_rows_rect,
            &mut self.shelf_files_rect,
            &mut self.console_rect,
        ] {
            *r = Rect::default();
        }
        if inner.height < 2 || inner.width < 10 {
            return;
        }
        self.render_header(frame.buffer_mut(), Rect::new(inner.x, inner.y, inner.width, 1), theme, git);
        let body = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
        match self.tab {
            GitTab::Commit => self.render_commit_tab(frame, body, focused, theme, git),
            GitTab::Log => self.render_log_tab(frame, body, focused, theme, git),
            GitTab::Stash => self.render_stash_tab(frame, body, focused, theme),
            GitTab::Shelf => self.render_shelf_tab(frame, body, focused, theme),
            GitTab::Console => self.render_console(frame.buffer_mut(), body, theme),
        }
    }

    /// Tabs on the left, toolbar buttons on the right.
    fn render_header(&mut self, buf: &mut Screen, r: Rect, theme: &Theme, git: &GitService) {
        buf.set_style(r, Style::default().bg(theme.panel_bg));
        let mut x = r.x;
        let stash = match self.stashes.len() {
            0 => " Stash ".to_string(),
            n => format!(" Stash ({n}) "),
        };
        let shelf = match self.shelf.len() {
            0 => " Shelf ".to_string(),
            n => format!(" Shelf ({n}) "),
        };
        let tabs = [
            (GitTab::Commit, " Commit "),
            (GitTab::Log, " Log "),
            (GitTab::Stash, stash.as_str()),
            (GitTab::Shelf, shelf.as_str()),
            (GitTab::Console, " Console "),
        ];
        for (tab, label) in tabs {
            let st = if self.tab == tab { theme.tab_active } else { theme.tab };
            let rect = put(buf, &mut x, r.y, r.right(), label, st);
            self.hits.push((Btn::Tab(tab), rect));
            x += 1;
        }
        if let Some(ip) = git.in_progress() {
            let label = format!(" {} ", ip.label());
            put(buf, &mut x, r.y, r.right(), &label, theme.warn.bg(theme.panel_bg));
            x += 1;
        }
        // As many tools as fit. Idle: Refresh (F5) goes first. An operation in progress: Skip goes first, then Abort, and Continue stays.
        let all: Vec<(Btn, &str)> = match git.in_progress().filter(|ip| ip.kind.args(ProgressAction::Continue).is_some()) {
            Some(ip) => {
                let mut v = vec![(Btn::Progress(ProgressAction::Continue), " Continue ")];
                if ip.kind.args(ProgressAction::Skip).is_some() {
                    v.push((Btn::Progress(ProgressAction::Skip), " Skip "));
                }
                v.push((Btn::Progress(ProgressAction::Abort), " Abort "));
                v
            }
            None => vec![(Btn::Refresh, " Refresh "), (Btn::Fetch, " Fetch "), (Btn::Pull, " Pull "), (Btn::Push, " Push ")],
        };
        let mut tools = all;
        let width = |tools: &[(Btn, &str)]| -> u16 { tools.iter().map(|(_, l)| l.width() as u16 + 1).sum() };
        while !tools.is_empty() && r.right() <= x + width(&tools) {
            let drop =
                [ProgressAction::Skip, ProgressAction::Abort].iter().find_map(|a| tools.iter().position(|(b, _)| *b == Btn::Progress(*a)));
            tools.remove(drop.unwrap_or(0));
        }
        let w = width(&tools);
        if !tools.is_empty() {
            let mut tx = r.right() - w;
            for &(b, label) in &tools {
                let rect = put(buf, &mut tx, r.y, r.right(), label, theme.title.bg(theme.panel_bg));
                self.hits.push((b, rect));
                tx += 1;
            }
        }
    }

    fn render_console(&mut self, buf: &mut Screen, r: Rect, theme: &Theme) {
        self.console_rect = r;
        if self.console.is_empty() {
            buf.set_stringn(r.x, r.y, "Output of git commands (fetch, pull, push, switch) appears here.", r.width as usize, theme.dim);
            return;
        }
        let h = r.height as usize;
        let max_scroll = self.console.len().saturating_sub(h);
        self.console_scroll = self.console_scroll.min(max_scroll);
        let end = self.console.len() - self.console_scroll;
        let start = end.saturating_sub(h);
        for (i, (kind, line)) in self.console[start..end].iter().enumerate() {
            let st = match kind {
                ConsoleKind::Command => theme.status_accent.add_modifier(Modifier::BOLD),
                ConsoleKind::Output => Style::default().fg(theme.fg),
                ConsoleKind::Error => theme.error,
            };
            buf.set_stringn(r.x, r.y + i as u16, line, r.width as usize, st);
        }
    }
}

#[cfg(test)]
mod step_tests {
    use super::GitTab;

    #[test]
    fn git_tab_step_wraps_in_screen_order() {
        let mut t = GitTab::Commit;
        let mut seen = vec![];
        for _ in 0..5 {
            t = t.step(true);
            seen.push(t);
        }
        assert_eq!(seen, [GitTab::Log, GitTab::Stash, GitTab::Shelf, GitTab::Console, GitTab::Commit]);
        assert_eq!(GitTab::Commit.step(false), GitTab::Console);
    }
}
