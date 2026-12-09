//! Session file format: per-root sessions with open tabs in order with their
//! pins, caret and scroll, the split editor's groups, tool window layout and
//! expanded tree folders, stored as JSON in `paths.sessions_dir()/<fnv hash of root>.json`.
//! The editor sets of other git branches live in the same file (`BranchSet`).
//! The editor set follows the checked-out branch: `Session::follow_branch` at load.
//! Not `dap/session.rs`, which is the debug-session state machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::editor::buffer::BreakpointSpec;
use crate::editor::split::Axis;
use crate::event::Level;
use crate::git::panel::GitTab;
use crate::ui::focus::{Side, ToolWindowId};
use crate::util::hash::fnv1a64;

/// Open tabs, layout and tree state of one root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// Format version; see [`SESSION_VERSION`]. A file without it reads as 0.
    #[serde(default)]
    pub version: u32,
    pub root: PathBuf,
    /// Tabs in display order.
    pub files: Vec<SessionFile>,
    #[serde(default)]
    pub active: Option<usize>,
    /// Indices into `files`, most recently used first.
    #[serde(default)]
    pub recent: Vec<usize>,
    /// `None` in sessions saved before it existed: the layout stays as is.
    #[serde(default)]
    pub layout: Option<SessionLayout>,
    /// Expanded tree directories relative to the root, parents first.
    #[serde(default)]
    pub expanded: Vec<PathBuf>,
    /// The split editor: written only with more than one tab group. `files`
    /// still lists every tab once, so sessions without it load as one group.
    #[serde(default)]
    pub splits: Option<SessionSplits>,
    /// Numbered bookmarks of files without a tab.
    #[serde(default)]
    pub closed_bookmarks: Vec<SessionBookmark>,
    /// Bookmarks without a digit of files without a tab, lettered ones included (a field of its own, so
    /// sessions stay readable by builds that know only numbered ones, which keep a letter as a plain bookmark).
    #[serde(default)]
    pub closed_plain_bookmarks: Vec<SessionClosedFile>,
    /// The lettered bookmarks of files without a tab; their lines are also in `closed_plain_bookmarks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_bookmark_letters: Vec<SessionLetterBookmark>,
    /// The group of the closed bookmarks outside the default group, digit, letter or plain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_bookmark_groups: Vec<SessionGroupBookmark>,
    /// The name of the default bookmark group; `None` is `Bookmarks`. Per root, never per branch set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark_default_group: Option<String>,
    /// The named bookmark groups in manual order, only those in use. Per root, never per branch set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmark_group_order: Vec<String>,
    /// Breakpoint lines of files without a tab, with their specs in `specs`; never their state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_breakpoints: Vec<SessionClosedFile>,
    /// The debugger's watch expressions, in the order they were added; per root, never per branch set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watches: Vec<String>,
    /// Each debug adapter's exception filters as it last declared them, by adapter name, with the user's choices; per root.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exception_filters: BTreeMap<String, Vec<SavedFilter>>,
    /// The Run window's selected configuration, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_config: Option<String>,
    /// The branch whose editor set the top-level `files`, `active`, `recent`
    /// and `splits` hold; `None` before git reported one or outside git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The editor sets of the other branches, by short branch name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub branches: BTreeMap<String, BranchSet>,
}

/// One of a debug adapter's exception breakpoint filters as it last declared them, with the user's choice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFilter {
    pub filter: String,
    pub label: String,
    pub on: bool,
}

/// One branch's editor set: the tabs with their state, the active and
/// recent ones, and the split groups. Layout, tree and bookmarks of
/// closed files stay per root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BranchSet {
    pub files: Vec<SessionFile>,
    pub active: Option<usize>,
    pub recent: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub splits: Option<SessionSplits>,
}

impl BranchSet {
    /// Every bookmark group name stored in this set's files, repeats allowed.
    pub fn bookmark_groups(&self) -> impl Iterator<Item = &str> {
        self.files.iter().flat_map(|f| f.bookmark_groups.iter().map(|(g, _)| g.as_str()))
    }

    /// Rename the bookmark group `old` in every file's stored groups, or drop it when `new` is `None`
    /// (its bookmarks fall back to the default group, which is never stored).
    pub fn rename_bookmark_group(&mut self, old: &str, new: Option<&str>) {
        for file in &mut self.files {
            match new {
                Some(n) => file.bookmark_groups.iter_mut().filter(|(g, _)| g == old).for_each(|(g, _)| *g = n.to_string()),
                None => file.bookmark_groups.retain(|(g, _)| g != old),
            }
        }
    }
}

/// Session file format version. Bump only for a change older builds would
/// misread; additive optional fields and new enum variants in tolerant
/// fields need no bump.
pub const SESSION_VERSION: u32 = 1;

/// Only the format version of a session file, read before the full parse so a
/// newer build's file is recognised even when its shape does not parse here.
#[derive(Deserialize)]
struct VersionProbe {
    #[serde(default)]
    version: u32,
}

/// Why [`Session::read`] did not return a session.
enum Unreadable {
    Bad(String),
    /// The file's format version is above `SESSION_VERSION`.
    Newer(u32),
}

/// Orders session writes: background saves and the synchronous one on
/// quit and root switch. Holds the sequence number of the last write; an
/// older one arriving late is dropped.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionWriter {
    last: Arc<Mutex<u64>>,
    /// Set when a write failed; the next tick writes again.
    failed: Arc<AtomicBool>,
    /// The error of the current failure streak; cleared by a successful write.
    error: Arc<Mutex<Option<String>>>,
}

impl SessionWriter {
    /// Write `session` unless a save with a higher `seq` already landed;
    /// true when it wrote.
    pub(crate) fn write(&self, seq: u64, session: &Session, dir: &Path) -> Result<bool> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if seq <= *last {
            return Ok(false);
        }
        if let Err(e) = session.save(dir) {
            self.failed.store(true, Ordering::Relaxed);
            *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(format!("{e:#}"));
            return Err(e);
        }
        *last = seq;
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(true)
    }

    /// The error of the current failure streak, if any.
    pub(crate) fn failing(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// True once after a failed write.
    pub(crate) fn take_failed(&self) -> bool {
        self.failed.swap(false, Ordering::Relaxed)
    }
}

/// A file read for a session restore or a branch swap, with the mtime taken just before the read.
#[derive(Debug)]
pub struct ReadFile {
    /// `file_mtime` before the read, so a write that lands later stays visible to `changed_on_disk`.
    /// `None`: the file could not be stamped.
    pub mtime: Option<std::time::SystemTime>,
    pub bytes: std::io::Result<Vec<u8>>,
}

impl ReadFile {
    /// Stamp `path`, then read it.
    pub fn read(path: &Path) -> Self {
        let mtime = crate::editor::buffer::file_mtime(path);
        Self { mtime, bytes: std::fs::read(path) }
    }
}

/// Test helper: files without a stamp.
#[cfg(test)]
pub(crate) fn unstamped(files: Vec<std::io::Result<Vec<u8>>>) -> Vec<ReadFile> {
    files.into_iter().map(|bytes| ReadFile { mtime: None, bytes }).collect()
}

/// The plain bookmarks or the breakpoints of a file without a tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionClosedFile {
    pub path: PathBuf,
    /// Bookmarked or breakpoint lines, 0-based.
    pub lines: Vec<usize>,
    /// The spec (condition, log message, hit count, disabled) of some of the breakpoint `lines`; always empty for
    /// bookmarks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub specs: Vec<SessionBreakpointSpec>,
}

/// The spec of the breakpoint on a line; a key is left out when it holds its default (no text, enabled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionBreakpointSpec {
    /// 0-based.
    pub line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hit_condition: Option<String>,
    #[serde(skip_serializing_if = "is_true")]
    pub enabled: bool,
}

impl Default for SessionBreakpointSpec {
    /// Written by hand: a derived `Default` would make a spec without an `enabled` key disabled.
    fn default() -> Self {
        SessionBreakpointSpec { line: 0, condition: None, log_message: None, hit_condition: None, enabled: true }
    }
}

fn is_true(b: &bool) -> bool {
    *b
}

/// The non-plain specs among `marks`, in the order given (lines ascending).
pub(crate) fn session_specs<'a>(marks: impl Iterator<Item = (usize, &'a BreakpointSpec)>) -> Vec<SessionBreakpointSpec> {
    marks
        .filter(|(_, s)| !s.is_plain())
        .map(|(line, s)| SessionBreakpointSpec {
            line,
            condition: s.condition.clone(),
            log_message: s.log_message.clone(),
            hit_condition: s.hit_condition.clone(),
            enabled: s.enabled,
        })
        .collect()
}

/// The specs of a session file as the editor holds them: a field with a control character is dropped, the texts are
/// trimmed, and a spec left plain is dropped.
pub(crate) fn loaded_specs(specs: &[SessionBreakpointSpec]) -> Vec<(usize, BreakpointSpec)> {
    let clean = |text: &Option<String>, line: usize, what: &str| {
        let text = text.as_deref()?;
        if text.chars().any(char::is_control) {
            tracing::info!("session: dropping the {what} of the breakpoint on line {} (a control character)", line + 1);
            return None;
        }
        BreakpointSpec::text(text)
    };
    specs
        .iter()
        .map(|s| {
            (
                s.line,
                BreakpointSpec {
                    condition: clean(&s.condition, s.line, "condition"),
                    log_message: clean(&s.log_message, s.line, "log message"),
                    hit_condition: clean(&s.hit_condition, s.line, "hit count"),
                    enabled: s.enabled,
                },
            )
        })
        .filter(|(_, spec)| !spec.is_plain())
        .collect()
}

/// A numbered bookmark of a file without a tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionBookmark {
    pub digit: u8,
    pub path: PathBuf,
    /// 0-based.
    pub line: usize,
}

/// A lettered bookmark of a file without a tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLetterBookmark {
    pub letter: char,
    pub path: PathBuf,
    /// 0-based.
    pub line: usize,
}

/// A bookmark of a file without a tab that is in a named group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionGroupBookmark {
    pub group: String,
    pub path: PathBuf,
    /// 0-based.
    pub line: usize,
}

/// The bookmarks of closed files a session lists, merged per (path, line): plain first, then digits, then
/// letters; a group entry sets the group of a bookmark that exists and never makes one.
pub(crate) fn closed_bookmarks_of(session: &Session, default: &str) -> Vec<(PathBuf, usize, crate::editor::Bookmark)> {
    use crate::editor::{Bookmark, Mnemonic, group_name};
    let mut merged: std::collections::BTreeMap<(PathBuf, usize), Bookmark> = Default::default();
    let mut put = |path: &Path, line: usize, bookmark: Bookmark| match merged.entry((path.to_path_buf(), line)) {
        std::collections::btree_map::Entry::Vacant(e) => {
            e.insert(bookmark);
        }
        std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().merge(bookmark),
    };
    for f in &session.closed_plain_bookmarks {
        for &line in &f.lines {
            put(&f.path, line, Bookmark::default());
        }
    }
    for b in &session.closed_bookmarks {
        if let Some(m) = Mnemonic::digit(b.digit) {
            put(&b.path, b.line, Bookmark { mnemonic: Some(m), group: None });
        }
    }
    for b in &session.closed_bookmark_letters {
        if let Some(m) = Mnemonic::letter(b.letter) {
            put(&b.path, b.line, Bookmark { mnemonic: Some(m), group: None });
        }
    }
    for g in &session.closed_bookmark_groups {
        if let (Some(b), Ok(group)) = (merged.get_mut(&(g.path.clone(), g.line)), group_name(&g.group, default)) {
            b.group = group;
        }
    }
    merged.into_iter().map(|((path, line), b)| (path, line, b)).collect()
}

/// The editor's split tree and the focused group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSplits {
    pub tree: SessionNode,
    /// The focused group's place among the leaves, in layout order.
    pub focused: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionNode {
    Leaf(SessionGroup),
    Split { axis: Axis, ratio: u16, a: Box<SessionNode>, b: Box<SessionNode> },
}

/// One tab group's tabs in order and the shown one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGroup {
    pub views: Vec<SessionView>,
    pub active: Option<usize>,
}

/// A tab of a group: an index into `Session::files` and its own caret and
/// scroll.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionView {
    pub file: usize,
    pub line: usize,
    pub col: usize,
    pub scroll_line: usize,
    pub scroll_col: usize,
    pub pinned: bool,
    /// The view's collapsed folds.
    pub folds: Vec<SessionFold>,
    /// Soft wrap when toggled away from the configured default; `None`
    /// follows the config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wrap: Option<bool>,
}

/// Tool windows, their sizes, the Git tab and the tree's visibility toggles.
/// `files.show_hidden` and `files.show_ignored` set the toggles at startup;
/// a saved layout overrides them, a root without one keeps the current ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLayout {
    /// Tool window open on each side.
    #[serde(default, deserialize_with = "known_tool_window")]
    pub left: Option<ToolWindowId>,
    pub left_w: u16,
    #[serde(default, deserialize_with = "known_tool_window")]
    pub bottom: Option<ToolWindowId>,
    pub bottom_h: u16,
    pub git_tab: GitTab,
    pub show_hidden: bool,
    pub show_ignored: bool,
    /// Right-side window (none before side choice).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "known_tool_window")]
    pub right: Option<ToolWindowId>,
    /// Its width; missing keeps the current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_w: Option<u16>,
    /// Windows moved off their default side, in strip order.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "known_sides")]
    pub sides: Vec<(ToolWindowId, Side)>,
    /// The Tasks window (none before it existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<SessionTasks>,
    /// Tool strip order when it is not the default.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "known_tool_windows")]
    pub order: Vec<ToolWindowId>,
    /// Unpinned tool windows (all are Pinned before 0.9).
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "known_tool_windows")]
    pub unpinned: Vec<ToolWindowId>,
    /// Windows in their side's second pane; older builds put them on the first.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "known_tool_windows")]
    pub split: Vec<ToolWindowId>,
    /// Left Bottom window.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "known_tool_window")]
    pub left2: Option<ToolWindowId>,
    /// Bottom Right window.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "known_tool_window")]
    pub bottom2: Option<ToolWindowId>,
    /// Right Bottom window.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "known_tool_window")]
    pub right2: Option<ToolWindowId>,
    /// Rows of the Left Bottom pane; missing: half the side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left2_h: Option<u16>,
    /// Columns of the Bottom Right pane; missing: half the side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bottom2_w: Option<u16>,
    /// Rows of the Right Bottom pane; missing: half the side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right2_h: Option<u16>,
    /// Undocked (slide-over) tool windows; older builds dock them Pinned.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "known_tool_windows")]
    pub undocked: Vec<ToolWindowId>,
}

/// Tool windows kept out of every saved slot, side and split field (sessions and
/// named layouts): Tasks has its own session field, TODO and Hierarchy are rebuilt on demand.
pub(crate) const NOT_PLACED: [ToolWindowId; 3] = [ToolWindowId::Tasks, ToolWindowId::Todo, ToolWindowId::Hierarchy];

impl SessionLayout {
    /// The placement part (what a named layout stores).
    pub fn placement(&self) -> crate::layouts::LayoutPlacement {
        crate::layouts::LayoutPlacement {
            left: self.left,
            left_w: self.left_w,
            bottom: self.bottom,
            bottom_h: self.bottom_h,
            right: self.right,
            right_w: self.right_w,
            sides: self.sides.clone(),
            order: self.order.clone(),
            unpinned: self.unpinned.clone(),
            split: self.split.clone(),
            left2: self.left2,
            bottom2: self.bottom2,
            right2: self.right2,
            left2_h: self.left2_h,
            bottom2_w: self.bottom2_w,
            right2_h: self.right2_h,
            undocked: self.undocked.clone(),
        }
    }
}

/// A list of tool window ids, without the ones this build does not know
/// (a newer build's windows), so they do not drop the whole session.
pub(crate) fn known_tool_windows<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ToolWindowId>, D::Error> {
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
}

/// A tool window slot; an id this build does not know leaves it empty.
pub(crate) fn known_tool_window<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<ToolWindowId>, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

/// `sides` pairs, without the ones naming a tool window this build does not know.
pub(crate) fn known_sides<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(ToolWindowId, Side)>, D::Error> {
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
}

/// The Tasks window: where it sits, whether it is shown, its filters and
/// selected task. Kept out of `left`, `bottom`, `right` and `sides` so
/// builds without the Tasks window still read the layout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionTasks {
    pub shown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    /// In its side's second pane.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub split: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub filter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    pub show_closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    pub path: PathBuf,
    /// Caret line and character column, 0-based.
    pub line: usize,
    pub col: usize,
    pub scroll_line: usize,
    pub scroll_col: usize,
    /// Bookmarked lines, 0-based.
    #[serde(default)]
    pub bookmarks: Vec<usize>,
    /// The numbered ones among `bookmarks`: (digit, line). Sessions saved
    /// before numbered bookmarks have none.
    #[serde(default)]
    pub bookmark_digits: Vec<(u8, usize)>,
    /// The lettered ones among `bookmarks`: (letter, line).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmark_letters: Vec<(char, usize)>,
    /// The ones among `bookmarks` outside the default group: (group, line).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmark_groups: Vec<(String, usize)>,
    /// Lines with a breakpoint, 0-based; never their state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakpoints: Vec<usize>,
    /// The condition or log message of some of the `breakpoints`; plain ones are not listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakpoint_specs: Vec<SessionBreakpointSpec>,
    /// Pinned tabs come first in `files`.
    #[serde(default)]
    pub pinned: bool,
    /// The collapsed folds of the view the file was shown in.
    #[serde(default)]
    pub folds: Vec<SessionFold>,
    /// Soft wrap when toggled away from the configured default; `None`
    /// follows the config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<bool>,
}

/// A collapsed fold of a view: its anchors as 0-based lines and character
/// columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFold {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

impl Session {
    /// The top-level editor fields as a set.
    pub fn editor_set(&self) -> BranchSet {
        BranchSet { files: self.files.clone(), active: self.active, recent: self.recent.clone(), splits: self.splits.clone() }
    }

    /// Replace the top-level editor fields by `set`.
    pub fn set_editor_set(&mut self, set: BranchSet) {
        let BranchSet { files, active, recent, splits } = set;
        (self.files, self.active, self.recent, self.splits) = (files, active, recent, splits);
    }

    /// Make the top-level editor set the one of `current`, the branch
    /// checked out now (`None`, detached HEAD: the set stays and so does
    /// `branch`). The set of the recorded branch moves into `branches`; a
    /// branch without a stored set keeps the current one; a session without
    /// a recorded branch adopts `current`. Then stored sets of branches not
    /// in `local` are dropped (`None`: the listing failed, nothing is dropped).
    pub fn follow_branch(&mut self, current: Option<String>, local: Option<&[String]>) {
        if let Some(now) = current
            && let Some(old) = self.branch.replace(now.clone())
            && old != now
        {
            let outgoing = self.editor_set();
            self.branches.insert(old, outgoing);
            if let Some(set) = self.branches.remove(&now) {
                self.set_editor_set(set);
            }
        }
        if let Some(local) = local {
            self.branches.retain(|k, _| local.contains(k));
        }
        if let Some(b) = &self.branch {
            self.branches.remove(b);
        }
    }

    pub fn file_for(sessions_dir: &Path, root: &Path) -> PathBuf {
        sessions_dir.join(format!("{:016x}.json", fnv1a64(root.as_os_str().as_encoded_bytes())))
    }

    /// `Ok(None)`: no file, or one that belongs to another root. `Err(Bad)`:
    /// the file is unreadable (an I/O error, invalid UTF-8 or JSON).
    /// `Err(Newer)`: it was written by a newer build.
    fn read(sessions_dir: &Path, root: &Path) -> std::result::Result<Option<Session>, Unreadable> {
        let file = Self::file_for(sessions_dir, root);
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Unreadable::Bad(e.to_string())),
        };
        if let Ok(p) = serde_json::from_str::<VersionProbe>(&text)
            && p.version > SESSION_VERSION
        {
            return Err(Unreadable::Newer(p.version));
        }
        match serde_json::from_str::<Session>(&text) {
            Ok(s) if s.root == root => Ok(Some(s)),
            Ok(s) => {
                tracing::warn!("session {} belongs to {}; ignoring", file.display(), s.root.display());
                Ok(None)
            }
            Err(e) => Err(Unreadable::Bad(format!("invalid JSON: {e}"))),
        }
    }

    /// The saved session of `root`. A missing file is silent; unreadable or
    /// invalid JSON is logged and ignored. Never moves anything; the restore
    /// path uses [`Session::load_or_move_aside`].
    pub fn load(sessions_dir: &Path, root: &Path) -> Option<Session> {
        match Self::read(sessions_dir, root) {
            Ok(s) => s,
            Err(Unreadable::Bad(reason)) => {
                tracing::warn!("session {}: {reason}; ignoring", Self::file_for(sessions_dir, root).display());
                None
            }
            Err(Unreadable::Newer(found)) => {
                tracing::warn!("session {} is from a newer jetl (format {found}); ignoring", Self::file_for(sessions_dir, root).display());
                None
            }
        }
    }

    /// Like [`Session::load`], but an unreadable file is renamed aside
    /// (`util::fs::move_aside`) before anything can save over it. The second
    /// value is the notice for the user. When the move fails too, the file is
    /// held (`util::fs::hold`): [`Session::save`] writes nothing, and later
    /// calls neither retry the move nor send a notice.
    pub(crate) fn load_or_move_aside(sessions_dir: &Path, root: &Path) -> (Option<Session>, Option<(Level, String)>) {
        match Self::read(sessions_dir, root) {
            Ok(s) => (s, None),
            Err(Unreadable::Newer(found)) => {
                let file = Self::file_for(sessions_dir, root);
                let notice = (
                    Level::Warn,
                    format!(
                        "Session file {} is from a newer jetl (format {found}, this build reads up to {SESSION_VERSION}); left it in place and started empty, and will not save over it",
                        file.display()
                    ),
                );
                tracing::warn!("{}", notice.1);
                (None, Some(notice))
            }
            Err(Unreadable::Bad(reason)) => {
                let file = Self::file_for(sessions_dir, root);
                if crate::util::fs::held(&file) {
                    tracing::warn!("session {}: {reason}; held, not moved aside", file.display());
                    return (None, None);
                }
                let notice = match crate::util::fs::move_aside(&file) {
                    Ok(aside) => (
                        Level::Warn,
                        format!(
                            "Session file {} could not be read ({reason}); moved it to {} and started empty",
                            file.display(),
                            aside.display()
                        ),
                    ),
                    Err(e) => {
                        crate::util::fs::hold(&file);
                        (
                            Level::Error,
                            format!(
                                "Session file {} could not be read ({reason}) or moved aside ({e}); the session will not be saved until jetl restarts",
                                file.display()
                            ),
                        )
                    }
                };
                tracing::warn!("{}", notice.1);
                (None, Some(notice))
            }
        }
    }

    /// Write atomically through `util::fs::write_atomic` (a unique temp file per call, then rename).
    /// A held file (`util::fs::hold`) is not written: `Ok(())`.
    pub fn save(&self, sessions_dir: &Path) -> Result<()> {
        let file = Self::file_for(sessions_dir, &self.root);
        if crate::util::fs::held(&file) {
            tracing::debug!("session {}: held, not written", file.display());
            return Ok(());
        }
        std::fs::create_dir_all(sessions_dir).with_context(|| format!("create {}", sessions_dir.display()))?;
        if let Ok(old) = std::fs::read_to_string(&file)
            && let Ok(p) = serde_json::from_str::<VersionProbe>(&old)
            && p.version > SESSION_VERSION
        {
            tracing::debug!("session {} is from a newer jetl (format {}); not saving over it", file.display(), p.version);
            return Ok(());
        }
        let text = if self.version == SESSION_VERSION {
            serde_json::to_string_pretty(self)?
        } else {
            serde_json::to_string_pretty(&Session { version: SESSION_VERSION, ..self.clone() })?
        };
        if let Some(e) = crate::util::fs::write_atomic(&file, &text).with_context(|| format!("write {}", file.display()))? {
            tracing::debug!("session {}: permissions not copied: {e}", file.display());
        }
        Ok(())
    }
}
