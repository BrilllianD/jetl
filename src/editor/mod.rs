//! Editor: a tab strip of buffers plus the text view.

pub mod blame;
mod bookmarks;
mod breakpoints;
pub use bookmarks::{Bookmark, BookmarkTarget, Mnemonic, group_name};
pub use breakpoints::{BreakpointEntry, ExecutionPoint, breakpoint_glyph};
pub mod brackets;
pub(crate) mod breadcrumbs;
pub mod buffer;
mod carets;
mod column;
pub(crate) mod diff_tab;
pub mod expand;
mod find;
pub mod fold;
pub mod format;
pub mod groups;
pub mod gutter;
pub(crate) mod image_tab;
pub mod indent;
pub mod inlay;
mod io;
pub use io::{CLEAN_RELOAD_TURN, CleanText, DiskChange, read_clean};
pub mod merge;
pub mod nav;
mod numbers;
pub mod patch;
pub mod preview;
pub mod rows;
pub mod search;
pub(crate) mod search_tab;
pub mod selection;
pub mod semantic;
pub mod snippet;
pub mod snippet_vars;
pub mod split;
mod sticky;
pub mod syntax;
pub mod undo;
pub mod view;
pub mod view_state;
pub mod wrap;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::actions::EditorAction;
use crate::config::theme::Theme;
use crate::config::{Autosave, Config, FileIcons};
use crate::ctx::Ctx;
use crate::event::{AfterSave, Effect, Level, Mouse};
use crate::ui::dialog::{Dialog, DialogId};
use buffer::{BreakpointMark, Buffer, BufferId, CaseChange, LineOrder};
use find::{LastSearch, refresh_search, render_find_bar};
use groups::{GroupId, TabGroup};
use nav::{NavPos, NavRing};
use rows::{Row, Rows};
use search::Field;
use selection::{Selection, Selections, apply_motion_all, line_range, word_at};
use split::{SplitNode, SplitterHit};
use undo::{TxKind, UndoMark};
use view::RenderOpts;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Char,
    Word(usize, usize),
    Line(usize, usize),
    /// Alt held on the press (a caret was added or removed there), at this
    /// (line, visual column). Moving to another cell makes it a column drag
    /// from there.
    AltPending((usize, usize)),
    /// A column block from this (line, visual column) to the pointer.
    Column((usize, usize)),
}

/// What [`Editor::path_setup`] works out from a path, for [`adopt_path`].
pub(super) struct PathSetup {
    lang: Option<&'static syntax::LanguageDef>,
    syntax: Option<syntax::Syntax>,
    mtime: Option<std::time::SystemTime>,
    settings: indent::FileSettings,
    wrap: bool,
}

/// Make `b` the buffer of `path`: its name, language (detected again, a
/// language picked by hand is dropped), highlighting, mtime, `.editorconfig`
/// settings, indent and soft wrap. The text and undo history stay.
pub(super) fn adopt_path(b: &mut Buffer, path: PathBuf, s: PathSetup, tab_width: usize) {
    b.name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    b.path = Some(path);
    b.base_path = None;
    b.language_choice = buffer::LanguageChoice::Auto;
    b.syntax = s.syntax;
    b.detected_language = s.lang;
    b.disk_mtime = s.mtime;
    b.indent = s.settings.indent(b.rope(), tab_width);
    b.settings = s.settings;
    b.view.wrap.on = s.wrap;
    b.fold_cache = None;
    b.changed_since_render = true;
}

/// [`adopt_path`] for a buffer whose file was renamed or moved to `path`
/// (`s` from [`Editor::path_setup`], `wrap_before` the soft wrap the old
/// path gave): what the new path decides differently is taken from it,
/// what it decides the same stays as it was (a language picked by hand and
/// the parse tree, an indent picked by hand, soft wrap toggled by hand).
/// The mtime stays too: the file moved, it was not written.
fn adopt_moved_path(b: &mut Buffer, path: PathBuf, mut s: PathSetup, tab_width: usize, wrap_before: bool) {
    let same_lang = s.lang.map(|d| d.name) == b.detected_language.map(|d| d.name);
    let same_settings = s.settings == b.settings;
    let same_wrap = s.wrap == wrap_before;
    let (choice, indent, wrap) = (b.language_choice, b.indent, b.view.wrap.on);
    s.mtime = b.disk_mtime;
    if same_lang {
        s.syntax = b.syntax.take();
    }
    let base = b.base_path.take().or_else(|| b.path.clone());
    adopt_path(b, path, s, tab_width);
    b.base_path = base.filter(|p| Some(p) != b.path.as_ref());
    if same_lang {
        b.language_choice = choice;
    }
    if same_settings {
        b.indent = indent;
    }
    if same_wrap {
        b.view.wrap.on = wrap;
    }
}

pub struct Editor {
    /// The open documents; tab order lives in the groups.
    pub buffers: Vec<Buffer>,
    /// Number of the last `clean_reload_requests`; older results are dropped.
    clean_reload_seq: u64,
    /// Texts of the current `clean_reload_seq` still to apply, a budget per loop turn.
    clean_reload_queue: std::collections::VecDeque<CleanText>,
    /// A group drawn by the last `render` left its buffer's parse pending; the loop draws again.
    frame_parse_pending: bool,
    /// A Split preview's own draw moved its top this frame; the source follows on the next one.
    frame_sync_pending: bool,
    /// The preview tab: its buffer and the buffer's `version()` when it was
    /// marked. Read through `preview()`, which drops it once the buffer
    /// changed.
    preview_tab: Option<(BufferId, u64)>,
    /// The panes; at least one, each a leaf of `tree`.
    groups: Vec<TabGroup>,
    tree: SplitNode,
    /// The bars between the groups as last drawn.
    splitters: Vec<SplitterHit>,
    /// The group keys and the mouse act on.
    focused: GroupId,
    /// The group whose body a dragged tab hovers: it shows a ghost tab.
    tab_drop: Option<GroupId>,
    next_group: GroupId,
    /// The action the find bar's last raw key ran (`handle_find_key`), for the
    /// keyboard macro recorder to take (`take_find_action`).
    find_action: Option<EditorAction>,
    /// Most recently used buffer ids, most recent first.
    mru: Vec<BufferId>,
    next_id: BufferId,
    tab_width: usize,
    scrolloff: usize,
    hscrolloff: usize,
    auto_close: bool,
    highlight_occurrences: bool,
    indent_guides: bool,
    /// `editor.rulers` as applied (cleaned: no 0, ascending, no duplicates).
    rulers: Vec<usize>,
    /// `editor.bracket_pair_colours` as applied.
    bracket_pair_colours: bool,
    /// `editor.inline_blame` as applied.
    inline_blame: bool,
    breadcrumbs: bool,
    sticky_scroll: bool,
    trim_trailing_whitespace: bool,
    final_newline: bool,
    autosave: Autosave,
    autosave_idle: Duration,
    /// When a buffer version last changed, as seen by [`Editor::autosave_due`].
    last_edit: Instant,
    /// A text drag and the group it started in.
    drag: Option<(GroupId, DragMode)>,
    /// Alt+Shift+press: the carets before it, which the dragged column
    /// block is added to.
    alt_base: Option<Selections>,
    /// Files larger than this open without syntax highlighting.
    max_highlight_bytes: usize,
    /// `editor.max_tabs`: see [`Editor::enforce_tab_limit`].
    max_tabs: usize,
    /// `editor.soft_wrap` and `editor.soft_wrap_files`: whether a file
    /// opens wrapped ([`Editor::soft_wrap_for`]).
    soft_wrap: bool,
    soft_wrap_files: Vec<String>,
    /// `editor.soft_wrap_extra_indent`: see [`wrap::wrap_line`].
    soft_wrap_extra_indent: usize,
    /// `[format]`: formatters per language and whether saves run them.
    pub format: crate::config::FormatConfig,
    last_search: Option<LastSearch>,
    /// Back/forward history of caret positions.
    nav: NavRing,
    /// A closed file being reopened by back/forward or a numbered
    /// bookmark, and where to put the caret once it loads.
    pending_nav: Option<(PathBuf, nav::PendingAt)>,
    /// Bookmarks of files without a tab: path to line and bookmark, as in
    /// `Buffer::bookmarks` (see `bookmarks.rs`).
    closed_bookmarks: std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<usize, Bookmark>>,
    /// The name the default bookmark group shows; `None` is `DEFAULT_GROUP`. Per root; its bookmarks keep
    /// `group: None` (see `bookmarks.rs`).
    bookmark_default_group: Option<String>,
    /// The named bookmark groups in manual order; a group in use but not listed sorts after them.
    bookmark_group_order: Vec<String>,
    /// Breakpoint lines and their specs of files without a tab (see `breakpoints.rs`); a breakpoint's state is
    /// never kept.
    closed_breakpoints: std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<usize, buffer::BreakpointSpec>>,
    /// Where a paused debug session is, drawn in every view of that file.
    execution_point: Option<ExecutionPoint>,
    /// The lcov report's line coverage (`[coverage] lcov`); `App` sets it.
    coverage: Option<crate::coverage::Coverage>,
    /// The line of a stack frame chosen in the Debug window, drawn in every view of that file.
    selected_frame: Option<ExecutionPoint>,
    /// The last copy made at several carets: the clipboard text and each
    /// caret's piece, so pasting it at as many carets splits it again.
    multi_clip: Option<(String, Vec<String>)>,
    /// Column selection mode: a plain drag and Shift+arrows make blocks.
    /// Not saved with the session.
    column_mode: bool,
    /// Overwrite mode (Insert): typing replaces the char under the caret.
    /// One for every buffer; not saved with the session.
    overwrite: bool,
    /// The conflict resolver, while open (its panes are the groups then).
    merge: Option<merge::MergeSession>,
    /// A completion snippet's tabstops while Tab walks them.
    pub(crate) snippet: Option<snippet::SnippetSession>,
    /// The groups' area as last drawn (the resolver picks two or three
    /// panes by its width).
    center: Rect,
    /// The rect another window draws over the editor this frame (an Undocked
    /// tool window), set by `ui::render`; the terminal cursor stays out of it.
    pub(crate) covered: Rect,
    /// Whether image cells use the 256-colour palette (no truecolour), set by `ui::render`.
    pub image_ansi256: bool,
    /// The layout options a new diff tab starts with (the Git window's, set by `App` before opening one).
    pub(crate) diff_opts: crate::ui::diff::DiffOpts,
    /// `ui.file_icons`, set by `App::sync_file_icons` (not by `apply_config`).
    pub file_icons: FileIcons,
}

/// Shown in a group without tabs, as phrases that wrap as a whole.
const EMPTY_HINT: [&str; 3] = ["No files open.", "Alt+1 opens the Project view;", "Ctrl+Shift+N finds a file."];

/// Shown in place of a pinned tab's close button (one column wide).
const PIN_MARK: &str = "⚲";

/// Indent dialog items: 0 is a tab, else that many spaces.
const INDENT_CHOICES: [usize; 4] = [0, 2, 4, 8];

/// A jump moving the caret by more than this many lines is remembered for
/// back/forward.
const NAV_JUMP_LINES: usize = 10;

fn nav_pos(b: &Buffer) -> NavPos {
    NavPos { id: b.id, path: b.path.clone(), pos: b.view.sel().head }
}

/// Where Alt+Down (`forward`) or Alt+Up goes from caret `line`: the name
/// (0-based line, char column) of the first callable symbol whose name is
/// on a later line, or of the last one on an earlier line. `symbols` is in
/// document order (`ScopeCache::symbols`); nested ones count.
fn method_target(symbols: &[crate::symbols::Symbol], line: usize, forward: bool) -> Option<(usize, usize)> {
    let callable = symbols.iter().filter(|s| crate::symbols::graph::CALLABLE.contains(&s.kind));
    if forward {
        callable.filter(|s| s.line > line).map(|s| (s.line, s.col)).min()
    } else {
        callable.filter(|s| s.line < line).map(|s| (s.line, s.col)).max()
    }
}

impl Editor {
    pub fn new(config: &Config) -> Self {
        let mut ed = Self {
            buffers: Vec::new(),
            clean_reload_seq: 0,
            clean_reload_queue: std::collections::VecDeque::new(),
            frame_parse_pending: false,
            frame_sync_pending: false,
            preview_tab: None,
            find_action: None,
            groups: vec![TabGroup::new(0)],
            tree: SplitNode::Leaf(0),
            splitters: Vec::new(),
            focused: 0,
            tab_drop: None,
            next_group: 1,
            mru: Vec::new(),
            next_id: 1,
            // The config fields are set by `apply_config` below.
            file_icons: FileIcons::None,
            tab_width: 0,
            scrolloff: 0,
            hscrolloff: 0,
            auto_close: false,
            highlight_occurrences: false,
            indent_guides: false,
            rulers: Vec::new(),
            bracket_pair_colours: false,
            inline_blame: false,
            breadcrumbs: false,
            sticky_scroll: false,
            trim_trailing_whitespace: false,
            final_newline: false,
            autosave: Autosave::Off,
            autosave_idle: Duration::ZERO,
            last_edit: Instant::now(),
            drag: None,
            alt_base: None,
            max_highlight_bytes: 0,
            max_tabs: 0,
            soft_wrap: false,
            soft_wrap_files: Vec::new(),
            soft_wrap_extra_indent: 0,
            format: Default::default(),
            last_search: None,
            nav: NavRing::default(),
            pending_nav: None,
            closed_bookmarks: Default::default(),
            bookmark_default_group: None,
            bookmark_group_order: Vec::new(),
            closed_breakpoints: Default::default(),
            execution_point: None,
            coverage: None,
            selected_frame: None,
            multi_clip: None,
            column_mode: false,
            overwrite: false,
            merge: None,
            snippet: None,
            center: Rect::default(),
            covered: Rect::default(),
            image_ansi256: false,
            diff_opts: crate::ui::diff::DiffOpts { unified: None, collapse: true },
        };
        ed.apply_config(config);
        ed
    }

    /// Take the `[editor]` and `[format]` settings from `config` (startup
    /// and hot reload). Never touches a view: open tabs keep their wrap,
    /// indentation and folds; files opened afterwards use the new defaults.
    pub fn apply_config(&mut self, config: &Config) {
        // Exhaustive, so a new `[editor]` key must be handled here.
        let crate::config::EditorConfig {
            tab_width,
            max_highlight_bytes,
            scrolloff,
            hscrolloff,
            auto_close,
            highlight_occurrences,
            indent_guides,
            rulers,
            bracket_pair_colours,
            inline_blame,
            breadcrumbs,
            sticky_scroll,
            // Read by the app where used (`app/snippets.rs`).
            snippets: _,
            // Read by `App::open_markdown_in_mode`.
            markdown_open: _,
            trim_trailing_whitespace,
            final_newline,
            autosave,
            autosave_idle_ms,
            max_tabs,
            soft_wrap,
            soft_wrap_files,
            soft_wrap_extra_indent,
        } = &config.editor;
        self.tab_width = *tab_width;
        self.max_highlight_bytes = *max_highlight_bytes;
        self.scrolloff = *scrolloff;
        self.hscrolloff = *hscrolloff;
        self.auto_close = *auto_close;
        self.highlight_occurrences = *highlight_occurrences;
        self.indent_guides = *indent_guides;
        self.rulers = rulers.iter().copied().filter(|&c| c > 0).collect();
        self.rulers.sort_unstable();
        self.rulers.dedup();
        self.bracket_pair_colours = *bracket_pair_colours;
        self.inline_blame = *inline_blame;
        if !self.inline_blame {
            for b in &mut self.buffers {
                if b.blame.as_ref().is_some_and(|s| !s.column) {
                    b.blame = None;
                }
            }
        }
        self.breadcrumbs = *breadcrumbs;
        self.sticky_scroll = *sticky_scroll;
        self.trim_trailing_whitespace = *trim_trailing_whitespace;
        self.final_newline = *final_newline;
        if self.autosave != *autosave {
            // Turning on idle autosave waits a full interval from now.
            self.last_edit = Instant::now();
        }
        self.autosave = *autosave;
        self.autosave_idle = Duration::from_millis(*autosave_idle_ms);
        self.max_tabs = *max_tabs;
        self.soft_wrap = *soft_wrap;
        self.soft_wrap_files.clone_from(soft_wrap_files);
        self.soft_wrap_extra_indent = *soft_wrap_extra_indent;
        self.format.clone_from(&config.format);
    }

    pub fn active_buffer(&self) -> Option<&Buffer> {
        self.active().and_then(|i| self.buffers.get(i))
    }
    /// The lines the focused group's active buffer shows (hidden ones
    /// between included), as last drawn; empty before the first draw.
    pub fn visible_lines(&self) -> std::ops::Range<usize> {
        let h = self.text_area().height as usize;
        let Some(b) = self.active_buffer().filter(|_| h > 0) else { return 0..0 };
        let rows = b.rows();
        let last = rows.iter_from(b.view.top()).take(h).last();
        b.view.scroll_line..last.map_or(b.view.scroll_line, |r| r.line + 1)
    }
    pub fn active_buffer_mut(&mut self) -> Option<&mut Buffer> {
        self.active().and_then(move |i| self.buffers.get_mut(i))
    }
    pub fn active_path(&self) -> Option<&Path> {
        self.active_buffer().and_then(|b| b.path.as_deref())
    }
    /// Unsaved edits in a file's buffer (the resolver's scratch buffers do
    /// not count).
    pub fn has_dirty(&self) -> bool {
        self.buffers.iter().any(|b| b.dirty() && !self.is_merge_buffer(b.id))
    }
    pub fn index_of(&self, path: &Path) -> Option<usize> {
        self.buffers.iter().position(|b| b.path.as_deref() == Some(path))
    }
    /// The action the find bar's last key ran, once.
    pub fn take_find_action(&mut self) -> Option<EditorAction> {
        self.find_action.take()
    }

    /// Mark every buffer's undo stack before a keyboard macro plays.
    pub fn undo_marks(&mut self) -> Vec<(BufferId, UndoMark)> {
        self.buffers.iter_mut().map(|b| (b.id, b.undo_mark())).collect()
    }

    /// Fold what a macro did to each buffer into one undo step; a buffer
    /// opened since has no mark and folds from the start. Returns how many
    /// buffers were folded.
    pub fn squash_undo(&mut self, marks: &[(BufferId, UndoMark)]) -> usize {
        let mut n = 0;
        for b in &mut self.buffers {
            let m = marks.iter().find(|(id, _)| *id == b.id).map(|(_, m)| *m).unwrap_or_default();
            if b.squash_undo_since(m) {
                n += 1;
            }
        }
        n
    }

    pub fn index_of_id(&self, id: BufferId) -> Option<usize> {
        self.buffers.iter().position(|b| b.id == id)
    }

    /// The buffer shown in the preview tab. It is a preview only while it
    /// has a path, no unsaved edits and the version it was marked at: any
    /// edit (even one undone) promotes it to a normal tab for good.
    pub fn preview(&self) -> Option<BufferId> {
        let (id, v) = self.preview_tab?;
        let b = self.buffers.iter().find(|b| b.id == id)?;
        (b.path.is_some() && !b.dirty() && b.version() == v).then_some(id)
    }

    /// Mark the tab of buffer `id` as the preview, or clear the mark with
    /// `None`. An unknown buffer, one without a path and one pinned in any
    /// group are not marked. Opens, closes and activates nothing.
    pub fn set_preview(&mut self, id: Option<BufferId>) {
        self.preview_tab = id.and_then(|id| {
            let b = self.buffers.iter().find(|b| b.id == id)?;
            let pinned = self.groups.iter().any(|g| g.views.iter().any(|v| v.id == id && v.pinned));
            (b.path.is_some() && !pinned).then(|| (id, b.version()))
        });
    }
    /// Open paths with the path whose HEAD version is their git base after
    /// an uncommitted rename (`Buffer::base_path`).
    pub fn open_bases(&self) -> Vec<(PathBuf, Option<PathBuf>)> {
        self.buffers.iter().filter_map(|b| Some((b.path.clone()?, b.base_path.clone()))).collect()
    }
    /// Buffer ids, most recently active first (all groups).
    pub fn mru_ids(&self) -> &[BufferId] {
        &self.mru
    }
    pub fn recent_paths(&self) -> Vec<PathBuf> {
        self.mru.iter().filter_map(|id| self.buffers.iter().find(|b| b.id == *id)).filter_map(|b| b.path.clone()).collect()
    }

    /// Show `text` in a read-only tab named `name` that belongs to no file;
    /// returns its index. A tab of that name is refreshed in place, so
    /// opening the same text twice never leaves two tabs.
    pub fn open_text_tab(&mut self, name: &str, text: &str) -> usize {
        let reuse = self.buffers.iter().position(|b| {
            b.path.is_none() && b.read_only && b.name == name && b.preview.is_none() && b.search_tab.is_none() && b.diff.is_none()
        });
        let id = reuse.map_or_else(
            || {
                self.next_id += 1;
                self.next_id - 1
            },
            |at| self.buffers[at].id,
        );
        let mut buf = Buffer::from_text(id, None, text, false);
        buf.name = name.to_string();
        buf.read_only = true;
        buf.indent = indent::FileSettings::default().indent(buf.rope(), self.tab_width);
        buf.view.wrap.on = false;
        let at = match reuse {
            Some(at) => {
                self.buffers[at] = buf;
                at
            }
            None => {
                self.buffers.push(buf);
                self.buffers.len() - 1
            }
        };
        self.activate_index(at);
        at
    }

    /// Add a loaded file as a new tab and make it active. The language
    /// comes from the path, else a shebang or modeline; its highlighting is
    /// attached only below `max_highlight_bytes`. The
    /// indent and save options come from `.editorconfig` (looked up here,
    /// once per open: a failed open per ancestor directory without one),
    /// the text and the config.
    pub fn open_text(&mut self, path: PathBuf, text: &str, lossy: bool, theme: &Theme) -> usize {
        if let Some(i) = self.index_of(&path) {
            self.activate_index(i);
            return i;
        }
        let id = self.next_id;
        self.next_id += 1;
        let setup = self.path_setup(&path, text, theme);
        let pending = self.pending_nav.take_if(|(p, _)| *p == path).map(|(_, pos)| pos);
        let parked = self.unpark_bookmarks(&path);
        let parked_breakpoints = self.unpark_breakpoints(&path);
        // A file not on disk yet has no line ending of its own.
        let le = setup.settings.end_of_line.filter(|_| setup.mtime.is_none() && text.is_empty());
        let mut buf = Buffer::from_text(id, None, text, lossy);
        let last = buf.rope().len_lines() - 1;
        for (line, bookmark) in parked {
            // Lines past the end (the file shrank) land on the last one; a
            // mnemonic wins over a plain bookmark there (`Bookmark::merge`).
            match buf.bookmarks.entry(line.min(last)) {
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(bookmark);
                }
                std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().merge(bookmark),
            }
        }
        for (line, spec) in parked_breakpoints {
            // Lines past the end land on the last one, as bookmarks do; the first of two keeps its spec.
            buf.breakpoints.entry(line.min(last)).or_insert_with(|| BreakpointMark { spec, ..Default::default() });
        }
        adopt_path(&mut buf, path, setup, self.tab_width);
        if let Some(le) = le {
            buf.line_ending = le;
        }
        self.buffers.push(buf);
        let at = self.buffers.len() - 1;
        match pending {
            // Reopened by back/forward, which already updated the history.
            Some(nav::PendingAt::Pos(pos)) => {
                self.set_active(at);
                self.buffers[at].goto_pos(pos);
            }
            Some(nav::PendingAt::Line(line)) => {
                self.set_active(at);
                self.buffers[at].goto_line(line, 0);
            }
            None => self.activate_index(at),
        }
        at
    }

    /// What a buffer takes from its file's path and text: the language (the
    /// path, else a shebang or modeline; highlighting only below
    /// `max_highlight_bytes`), the file's mtime, `.editorconfig` and soft
    /// wrap. Shared by [`Editor::open_text`] and Save As.
    pub(super) fn path_setup(&self, path: &Path, text: &str, theme: &Theme) -> PathSetup {
        // Only the first and last lines are read for a shebang or modeline.
        let lang = syntax::detect_text(path, text);
        let syntax = lang.filter(|_| text.len() <= self.max_highlight_bytes).and_then(|d| syntax::Syntax::new(d, theme));
        PathSetup {
            lang,
            syntax,
            mtime: buffer::file_mtime(path),
            settings: indent::FileSettings::for_path(path),
            wrap: self.soft_wrap_for(Some(path)),
        }
    }

    /// The first untitled buffer with unsaved edits in tab order (the
    /// resolver's buffers do not count), among `within` when given.
    pub fn untitled_dirty(&self, within: Option<&[BufferId]>) -> Option<BufferId> {
        self.tab_order().into_iter().map(|i| &self.buffers[i]).find_map(|b| {
            let wanted = b.path.is_none() && b.dirty() && !self.is_merge_buffer(b.id);
            (wanted && within.is_none_or(|ids| ids.contains(&b.id))).then_some(b.id)
        })
    }

    /// Add an empty buffer without a file, named `name`, as a new tab and
    /// make it active.
    pub fn open_untitled(&mut self, name: &str) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let mut buf = Buffer::from_text(id, None, "", false);
        buf.name = name.to_string();
        buf.indent = indent::FileSettings::default().indent(buf.rope(), self.tab_width);
        buf.view.wrap.on = self.soft_wrap_for(None);
        self.buffers.push(buf);
        let at = self.buffers.len() - 1;
        self.activate_index(at);
        at
    }

    /// Show `text` (a unified diff) in a read-only, pathless patch tab
    /// named `title`; a tab already open for the same `spans` is activated.
    pub fn open_patch(&mut self, title: &str, spans: Vec<crate::git::model::DiffSpan>, text: &str) -> usize {
        if let Some(at) = self.buffers.iter().position(|b| b.patch.as_ref().is_some_and(|p| p.spans == spans)) {
            self.activate_index(at);
            return at;
        }
        self.push_patch(title, spans, text)
    }

    fn push_patch(&mut self, title: &str, spans: Vec<crate::git::model::DiffSpan>, text: &str) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        let mut buf = Buffer::from_text(id, None, text, false);
        buf.name = title.to_string();
        let mut parsed = patch::Patch::parse(text);
        parsed.spans = spans;
        buf.patch = Some(parsed);
        buf.read_only = true;
        buf.indent = indent::FileSettings::default().indent(buf.rope(), self.tab_width);
        buf.view.wrap.on = false;
        self.buffers.push(buf);
        let at = self.buffers.len() - 1;
        self.activate_index(at);
        at
    }

    /// Whether a file at `path` opens soft-wrapped: all do with
    /// `editor.soft_wrap`, else those `editor.soft_wrap_files` matches.
    pub fn soft_wrap_for(&self, path: Option<&Path>) -> bool {
        let name = path.and_then(Path::file_name).map(|n| n.to_string_lossy()).unwrap_or_default();
        self.soft_wrap
            || self.soft_wrap_files.iter().any(|m| match m.strip_prefix('*') {
                Some(suffix) => name.len() > suffix.len() && name.ends_with(suffix),
                None => *m == name,
            })
    }

    /// `editor.indent_guides` as applied.
    #[cfg(test)]
    pub fn indent_guides(&self) -> bool {
        self.indent_guides
    }

    /// `editor.bracket_pair_colours` as applied.
    #[cfg(test)]
    pub fn bracket_pair_colours(&self) -> bool {
        self.bracket_pair_colours
    }

    /// `editor.rulers` as applied (cleaned).
    #[cfg(test)]
    pub fn rulers(&self) -> &[usize] {
        &self.rulers
    }

    /// `editor.scrolloff` as applied.
    #[cfg(test)]
    pub fn scrolloff(&self) -> usize {
        self.scrolloff
    }

    /// Take the capture styles of every buffer (the conflict resolver's
    /// panes included) from `theme` again (hot reload).
    pub fn restyle(&mut self, theme: &Theme) {
        for b in &mut self.buffers {
            if let Some(s) = b.syntax.as_mut() {
                s.restyle(theme);
            }
        }
        for b in &mut self.buffers {
            if let Some(p) = b.preview.as_mut() {
                p.version = u64::MAX;
            }
        }
        for b in &mut self.buffers {
            if let Some(t) = b.diff.as_mut() {
                t.pane.restyle();
            }
        }
        for g in &mut self.groups {
            g.sticky.forget_styles();
        }
    }

    /// Put back a session's caret, scroll and folds for tab `i` (clamped
    /// to the file as it is now). The first render still keeps the caret
    /// visible, unfolding what hides it.
    pub fn restore_view(
        &mut self,
        i: usize,
        (line, col): (usize, usize),
        (scroll_line, scroll_col): (usize, usize),
        folds: &[crate::session::SessionFold],
        wrap: Option<bool>,
    ) {
        let Some(b) = self.buffers.get_mut(i) else { return };
        if let Some(w) = wrap {
            b.view.wrap.on = w;
        }
        b.goto_line(line, col);
        b.view.folds = fold::Folds::from_session(folds, b.rope());
        b.view.scroll_line = Rows::new(&b.view.folds, b.rope().len_lines()).visible(scroll_line);
        b.view.scroll_seg = 0;
        b.view.scroll_col = scroll_col;
    }

    /// Restore tab recency from a session (`recent` most recent first; tabs
    /// not listed keep their order after them), then activate `active`.
    pub fn restore_recent(&mut self, recent: &[PathBuf], active: Option<&Path>) {
        let mut ids: Vec<BufferId> = recent.iter().filter_map(|p| self.index_of(p)).map(|i| self.buffers[i].id).collect();
        for id in &self.mru {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        self.mru = ids;
        if let Some(i) = active.and_then(|p| self.index_of(p)) {
            self.set_active(i);
        }
    }

    /// Forget the back/forward history (a session was restored or the root
    /// changed).
    pub fn clear_nav(&mut self) {
        self.nav.clear();
        self.pending_nav = None;
    }

    /// Remember the active buffer's caret for back/forward (before a jump
    /// that may not move far, such as go to definition).
    pub fn push_nav_here(&mut self) {
        if let Some(here) = self.active_buffer().map(nav_pos) {
            self.nav.push(here);
        }
    }

    /// Where the caret is and has been: the active caret first, then the
    /// back/forward history ([`NavRing::recent`]).
    pub fn recent_positions(&self) -> Vec<NavPos> {
        self.active_buffer().map(nav_pos).into_iter().chain(self.nav.recent().cloned()).collect()
    }

    /// Remember the active buffer's caret when `from` (taken before an
    /// action) is more than [`NAV_JUMP_LINES`] lines from it.
    fn note_jump(&mut self, from: Option<NavPos>) {
        let (Some(from), Some(b)) = (from, self.active_buffer()) else { return };
        if from.id != b.id {
            return;
        }
        let line = |p: usize| b.rope().char_to_line(p.min(b.rope().len_chars()));
        if line(from.pos).abs_diff(line(b.view.sel().head)) > NAV_JUMP_LINES {
            self.nav.push(from);
        }
    }

    /// Ctrl+Alt+Left / Ctrl+Alt+Right: return to the previous (next)
    /// position, reopening its file when it was closed.
    fn nav_step(&mut self, back: bool, cx: &mut Ctx) {
        let here = self.active_buffer().map(nav_pos);
        let buffers = &self.buffers;
        let usable = |p: &NavPos| p.path.is_some() || buffers.iter().any(|b| b.id == p.id);
        let target = if back { self.nav.back(here, usable) } else { self.nav.forward(here, usable) };
        let Some(p) = target else {
            cx.notify(Level::Info, if back { "No earlier position" } else { "No later position" });
            return;
        };
        let found = self.buffers.iter().position(|b| b.id == p.id).or_else(|| p.path.as_deref().and_then(|path| self.index_of(path)));
        match (found, p.path) {
            (Some(i), _) => {
                self.set_active(i);
                self.buffers[i].goto_pos(p.pos);
            }
            (None, Some(path)) => {
                self.pending_nav = Some((path.clone(), nav::PendingAt::Pos(p.pos)));
                cx.effects.push(Effect::OpenFile(path));
            }
            (None, None) => {}
        }
    }

    /// Follow a rename of `from` (a file or a directory) to `to`: tabs of
    /// it or under it keep their text, history, carets, folds and dirty
    /// state under the new path, and take its name, language,
    /// `.editorconfig` settings and soft wrap where the new path decides
    /// them differently ([`adopt_moved_path`]). The language server follows
    /// in `App::lsp_sync`, as after Save As.
    pub fn retarget(&mut self, from: &Path, to: &Path, theme: &Theme) {
        for i in 0..self.buffers.len() {
            let b = &self.buffers[i];
            let Some(old) = b.path.as_deref() else { continue };
            let Some(moved) = nav::moved_path(old, from, to) else { continue };
            let wrap_before = self.soft_wrap_for(Some(old));
            let setup = self.path_setup(&moved, &b.text(), theme);
            adopt_moved_path(&mut self.buffers[i], moved, setup, self.tab_width, wrap_before);
        }
        if let Some((p, _)) = &mut self.pending_nav
            && let Some(moved) = nav::moved_path(p, from, to)
        {
            *p = moved;
        }
        self.nav.retarget(from, to);
        self.retarget_closed(from, to);
    }

    /// Close the tabs of `path` or under it, unsaved edits included (the
    /// file was deleted).
    pub fn close_under(&mut self, path: &Path) -> usize {
        let mut closed = 0;
        while let Some(i) = self.buffers.iter().position(|b| b.path.as_deref().is_some_and(|p| p.starts_with(path))) {
            self.force_close(i);
            closed += 1;
        }
        self.drop_closed_under(path);
        closed
    }

    pub fn goto_line(&mut self, line: usize, col: usize) {
        let from = self.active_buffer().map(nav_pos);
        if let Some(b) = self.active_buffer_mut() {
            b.goto_line(line.saturating_sub(1), col.saturating_sub(1));
        }
        self.note_jump(from);
    }

    /// Overwrite mode is on (Insert toggles it).
    pub fn overwrite(&self) -> bool {
        self.overwrite
    }

    pub fn status_position(&self) -> Option<String> {
        let b = self.active_buffer()?;
        let (line, _) = b.cursor_line_col();
        let tab = self.tab_display(b);
        let col = if b.view.wrap.on { view::visual_col(b.rope(), b.view.sel().head, tab) } else { b.view.sel().head_col(b.rope(), tab) };
        let chars: usize = b.view.sels.iter().map(|s| s.range().len()).sum();
        let carets = b.view.sels.len();
        let mut s = match (carets, chars) {
            (1, 0) => format!("Ln {}, Col {}", line + 1, col + 1),
            (1, n) => format!("Ln {}, Col {} ({n} chars)", line + 1, col + 1),
            (k, 0) => format!("Ln {}, Col {} ({k} carets)", line + 1, col + 1),
            (k, n) => format!("Ln {}, Col {} ({k} carets, {n} chars)", line + 1, col + 1),
        };
        if self.column_mode {
            s.push_str(" Column");
        }
        Some(s)
    }

    pub fn status_line_ending(&self) -> Option<String> {
        self.active_buffer().map(|b| b.line_ending.label().to_string())
    }

    /// Indentation of the active buffer for the status bar: "Tab" or
    /// "N spaces".
    pub fn status_indent(&self) -> Option<String> {
        self.active_buffer().map(|b| b.indent.label())
    }

    /// Columns per tab stop when drawing buffer `b`: `editor.tab_width`
    /// unless its `.editorconfig` sets one.
    fn tab_display(&self, b: &Buffer) -> usize {
        b.settings.tab_display(b.indent).unwrap_or(self.tab_width)
    }

    /// Indent choices for the active buffer (status bar click); the items
    /// match [`INDENT_CHOICES`].
    pub fn indent_dialog(&self) -> Option<Dialog> {
        let b = self.active_buffer()?;
        let items = INDENT_CHOICES.iter().map(|w| if *w == 0 { "Tab".to_string() } else { format!("{w} spaces") }).collect();
        Some(Dialog::choice(DialogId::Indent(b.id), "Indent", &format!("Indent with (now {}):", b.indent.label()), items))
    }

    /// Set buffer `id`'s indent to item `i` of [`Editor::indent_dialog`];
    /// tabs keep the buffer's tab display width. The text is left as is.
    pub fn set_indent(&mut self, id: BufferId, i: usize) {
        let Some(&w) = INDENT_CHOICES.get(i) else { return };
        let Some(bi) = self.buffers.iter().position(|b| b.id == id) else { return };
        let tab = self.tab_display(&self.buffers[bi]);
        self.buffers[bi].indent = if w == 0 { indent::IndentStyle::tabs(tab) } else { indent::IndentStyle::spaces(w) };
    }

    pub fn status_language(&self) -> Option<String> {
        self.active_buffer().map(|b| b.language().map_or("Plain text", |d| d.name).to_string())
    }

    /// Choice of LF / CRLF for the active buffer (status bar click).
    pub fn line_ending_dialog(&self) -> Option<Dialog> {
        let b = self.active_buffer()?;
        let msg = format!("Convert line endings (now {}):", b.line_ending.label());
        Some(Dialog::choice(DialogId::LineEnding(b.id), "Line Separators", &msg, vec!["LF".into(), "CRLF".into()]))
    }

    /// Convert buffer `id` to line ending `le` as one undoable edit.
    pub fn set_line_ending(&mut self, id: BufferId, le: buffer::LineEnding) {
        if let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) {
            b.convert_line_endings(le);
        }
    }

    /// Choice of plain text and every known language for the active buffer.
    pub fn language_dialog(&self) -> Option<Dialog> {
        let b = self.active_buffer()?;
        let now = b.language().map_or("Plain text", |d| d.name);
        let items = std::iter::once("Plain text".to_string()).chain(syntax::LANGUAGES.iter().map(|l| l.name.to_string())).collect();
        Some(Dialog::choice(DialogId::Language(b.id), "Language", &format!("Highlight as (now {now}):"), items))
    }

    /// Override the language of buffer `id` (`None` is plain text). Files
    /// above `max_highlight_bytes` get the language but no highlighting.
    pub fn set_language(&mut self, id: BufferId, def: Option<&'static syntax::LanguageDef>, theme: &Theme) {
        let max = self.max_highlight_bytes;
        let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) else { return };
        let syn = def.filter(|_| b.rope().len_bytes() <= max).and_then(|d| syntax::Syntax::new(d, theme));
        b.set_language(def, syn);
    }

    /// Set the HEAD text the gutter compares against; marks are recomputed
    /// on the next [`Editor::update_gutters`].
    /// HEAD text of `path` from blob request `seq`; an older request that
    /// finishes after a newer one is ignored.
    pub fn set_diff_base(&mut self, path: &Path, seq: u64, text: Option<String>) {
        let Some(i) = self.index_of(path) else { return };
        let b = &mut self.buffers[i];
        if seq < b.diff_base_seq {
            return;
        }
        b.diff_base_seq = seq;
        if text.is_none() {
            b.gutter.clear();
        }
        b.diff_base = text;
        b.gutter_version = u64::MAX;
    }

    /// Show or hide the blame column of the active buffer; showing it asks
    /// for the blame (`GitRequest::LoadBlame`).
    pub fn toggle_blame(&mut self, cx: &mut Ctx) {
        let inline = self.inline_blame;
        let Some(b) = self.active_buffer_mut() else { return };
        match b.blame.as_mut() {
            // Inline blame keeps using the data the column hid.
            Some(s) if s.column => {
                if inline {
                    s.column = false;
                } else {
                    b.blame = None;
                }
                return;
            }
            Some(s) => {
                s.column = true;
                if s.data.is_some() {
                    return;
                }
            }
            None => {}
        }
        let Some(path) = b.path.clone() else {
            cx.notify(Level::Info, "Blame needs a file");
            return;
        };
        if b.blame.is_none() {
            b.blame = Some(blame::BlameState { column: true, ..blame::BlameState::new() });
        }
        let fallback = b.base_path.clone();
        cx.effects.push(Effect::Git(crate::git::GitRequest::LoadBlame(path, fallback)));
    }

    /// The active buffer's path (and rename fallback) when inline blame
    /// wants its data and nothing asked yet. Called at tick rate; asks once
    /// per buffer (a state without data keeps a failed request quiet).
    pub fn want_inline_blame(&mut self) -> Option<(PathBuf, Option<PathBuf>)> {
        if !self.inline_blame {
            return None;
        }
        let i = self.active()?;
        let b = &self.buffers[i];
        if b.blame.is_some() || b.patch.is_some() || self.is_merge_buffer(b.id) {
            return None;
        }
        let path = b.path.clone()?;
        let b = &mut self.buffers[i];
        b.blame = Some(blame::BlameState::new());
        Some((path, b.base_path.clone()))
    }

    /// Paths of buffers showing blame (reloaded when HEAD moves).
    pub fn blame_bases(&self) -> Vec<(PathBuf, Option<PathBuf>)> {
        self.buffers.iter().filter(|b| b.blame.is_some()).filter_map(|b| Some((b.path.clone()?, b.base_path.clone()))).collect()
    }

    /// A blame result for `path` from request `seq`; an older request that
    /// finishes after a newer one is ignored. An error hides the column and
    /// comes back for a notification; inline-only blame fails quietly.
    pub fn set_blame(&mut self, path: &Path, seq: u64, result: anyhow::Result<crate::git::Blame>) -> Option<String> {
        let i = self.index_of(path)?;
        let b = &mut self.buffers[i];
        let state = b.blame.as_mut()?;
        if seq < state.seq {
            return None;
        }
        state.seq = seq;
        match result {
            Ok(data) => {
                state.data = Some(data);
                state.map_version = u64::MAX;
                b.gutter_version = u64::MAX;
                None
            }
            Err(e) if state.column => {
                b.blame = None;
                Some(format!("Blame: {e:#}"))
            }
            Err(_) => {
                // Inline only: keep the state so it is not asked again until HEAD moves.
                state.data = None;
                None
            }
        }
    }

    /// Recompute gutter marks (and blame line maps) of buffers edited since
    /// the last call (run from the app tick, which debounces typing).
    /// Returns true when any changed.
    pub fn update_gutters(&mut self) -> bool {
        let limit = self.max_highlight_bytes;
        let mut changed = false;
        for b in &mut self.buffers {
            if let (Some(state), Some(base)) = (&b.blame, &b.diff_base)
                && state.data.is_some()
                && state.map_version != b.version()
            {
                let map = if b.rope().len_bytes() <= limit && base.len() <= limit { blame::line_map(base, &b.text()) } else { Vec::new() };
                let version = b.version();
                if let Some(state) = &mut b.blame {
                    (state.map, state.map_version) = (map, version);
                }
                changed = true;
            }
            if b.gutter_version == b.version() {
                continue;
            }
            b.gutter_version = b.version();
            let marks = match &b.diff_base {
                Some(base) if b.rope().len_bytes() <= limit && base.len() <= limit => gutter::compute(base, &b.text()),
                _ => Vec::new(),
            };
            if marks != b.gutter {
                b.gutter = marks;
                changed = true;
            }
        }
        changed
    }

    pub fn handle_action(&mut self, a: &EditorAction, cx: &mut Ctx) -> bool {
        use EditorAction as E;
        if self.merge_guard(a, cx) {
            return true;
        }
        match a {
            E::NextTabstop | E::PrevTabstop => {
                self.snippet_step(*a == E::NextTabstop);
                return true;
            }
            // Ends the snippet session, then does its usual step.
            E::Escape => self.snippet = None,
            _ => {}
        }
        if let Some(done) = self.diff_tab_action(a, cx) {
            return done;
        }
        if let Some(done) = self.image_tab_action(a) {
            return done;
        }
        if let Some(done) = self.search_tab_action(a, cx) {
            return done;
        }
        match a {
            E::NextTab | E::PrevTab => {
                let (g, group) = (self.focused, self.focused_group());
                if let Some(i) = group.active {
                    let n = group.views.len();
                    self.activate_slot(g, if *a == E::NextTab { (i + 1) % n } else { (i + n - 1) % n });
                }
                return true;
            }
            E::CloseTab => {
                if let Some(slot) = self.focused_group().active {
                    self.close_slot(self.focused, slot, cx);
                }
                return true;
            }
            E::CloseAllTabs => {
                // With one group that is every buffer, asked about at once.
                if self.groups.len() == 1 {
                    self.close_all(cx);
                } else {
                    let ids = self.focused_group().views.iter().map(|v| v.id).collect();
                    self.close_tabs(ids, cx);
                }
                return true;
            }
            E::CloseOtherTabs => {
                let group = self.focused_group();
                let ids =
                    group.views.iter().enumerate().filter(|(i, v)| !v.pinned && Some(*i) != group.active).map(|(_, v)| v.id).collect();
                self.close_tabs(ids, cx);
                return true;
            }
            E::CloseUnpinnedTabs => {
                let ids = self.focused_group().views.iter().filter(|v| !v.pinned).map(|v| v.id).collect();
                self.close_tabs(ids, cx);
                return true;
            }
            E::TogglePinTab => {
                if let Some(slot) = self.focused_group().active {
                    let pinned = self.is_pinned_slot(self.focused, slot);
                    self.set_pinned_slot(self.focused, slot, !pinned);
                }
                return true;
            }
            E::MoveTabLeft | E::MoveTabRight => {
                self.step_tab(*a == E::MoveTabRight);
                return true;
            }
            E::SplitRight | E::SplitDown => {
                self.split(if *a == E::SplitRight { split::Axis::Horizontal } else { split::Axis::Vertical }, cx);
                return true;
            }
            E::NextGroup | E::PrevGroup => {
                self.cycle_group(*a == E::NextGroup);
                return true;
            }
            E::FocusGroupLeft | E::FocusGroupRight | E::FocusGroupUp | E::FocusGroupDown => {
                let axis =
                    if matches!(a, E::FocusGroupLeft | E::FocusGroupRight) { split::Axis::Horizontal } else { split::Axis::Vertical };
                self.focus_group_toward(axis, matches!(a, E::FocusGroupRight | E::FocusGroupDown));
                return true;
            }
            E::Unsplit => {
                self.unsplit(self.focused);
                return true;
            }
            E::UnsplitAll => {
                self.unsplit_all();
                return true;
            }
            E::MoveTabToOppositeGroup => {
                self.move_to_opposite(cx);
                return true;
            }
            E::Switcher | E::SwitcherBack => {
                if let Some(id) = self.mru.get(1).copied()
                    && let Some(i) = self.buffers.iter().position(|b| b.id == id)
                {
                    self.activate_index(i);
                }
                return true;
            }
            E::SaveAll => {
                self.save_all_with(cx, self.format.on_save);
                // Then the untitled buffers, one prompt at a time, unless a
                // file changed on disk is being asked about.
                if !cx.effects.iter().any(|e| matches!(e, Effect::Dialog(_)))
                    && let Some(id) = self.untitled_dirty(None)
                {
                    cx.effects.push(Effect::SaveAs { id, then: AfterSave::SaveAll });
                }
                return true;
            }
            E::Save => {
                // An untitled buffer asks where to save it.
                if let Some(b) = self.tab_index().map(|i| &self.buffers[i]).filter(|b| b.path.is_none()) {
                    cx.effects.push(Effect::SaveAs { id: b.id, then: AfterSave::Nothing });
                } else if let Some(i) = self.tab_index() {
                    self.save_with(i, cx, self.format.on_save);
                }
                return true;
            }
            E::SaveAs => {
                if let Some(b) = self.tab_index().map(|i| &self.buffers[i]) {
                    cx.effects.push(Effect::SaveAs { id: b.id, then: AfterSave::Nothing });
                }
                return true;
            }
            E::Format => {
                self.format_active(cx);
                return true;
            }
            E::GotoLine => {
                if self.active().is_some() {
                    cx.effects.push(Effect::Dialog(Dialog::input(DialogId::GotoLine, "Go to Line", "[Line] [:column]:", "", "OK")));
                }
                return true;
            }
            E::NavBack | E::NavForward => {
                self.nav_step(*a == E::NavBack, cx);
                return true;
            }
            E::ShowBookmarks => {
                self.show_bookmarks(cx);
                return true;
            }
            E::ToggleNumberedBookmark => {
                self.choose_mnemonic(cx);
                return true;
            }
            E::GotoNumberedBookmark(d) => {
                if let Some(m) = Mnemonic::digit(*d) {
                    self.goto_mnemonic(m, cx);
                }
                return true;
            }
            E::GotoLetterBookmark(c) => {
                if let Some(m) = Mnemonic::letter(*c) {
                    self.goto_mnemonic(m, cx);
                }
                return true;
            }
            E::MoveBookmarkToGroup => {
                self.choose_group(cx);
                return true;
            }
            E::RenameBookmarkGroup => {
                self.choose_group_to_rename(cx);
                return true;
            }
            E::DeleteBookmarkGroup => {
                self.choose_group_to_delete(cx);
                return true;
            }
            E::ToggleBreakpoint => {
                self.toggle_breakpoints_at_carets(cx);
                return true;
            }
            E::LineEndingLf | E::LineEndingCrlf => {
                if let Some(id) = self.active_buffer().map(|b| b.id) {
                    self.set_line_ending(id, if *a == E::LineEndingLf { buffer::LineEnding::Lf } else { buffer::LineEnding::CrLf });
                }
                return true;
            }
            E::ToggleBlame => {
                self.toggle_blame(cx);
                return true;
            }
            E::SetLanguage => {
                if let Some(d) = self.language_dialog() {
                    cx.effects.push(Effect::Dialog(d));
                }
                return true;
            }
            E::ToggleColumnMode => {
                if self.column_mode || self.active_buffer().is_none_or(Buffer::blocks_supported) {
                    self.column_mode ^= true;
                } else {
                    cx.notify(Level::Info, "Column selection does not work with soft wrap");
                }
                return true;
            }
            E::ToggleOverwrite => {
                self.overwrite ^= true;
                return true;
            }
            E::ToggleSoftWrap => {
                let Some(b) = self.active_buffer_mut() else { return true };
                let v = &mut b.view;
                v.wrap.on ^= true;
                // Virtual space is off under soft wrap; a block would pad again once it is off.
                v.sels.clear_virt();
                v.block = None;
                // Desired columns change meaning (chars or row x).
                for (_, d) in v.sels.iter_mut_desired() {
                    *d = None;
                }
                (v.scroll_col, v.scroll_seg, v.follow_key) = (0, 0, None);
                if v.wrap.on && self.column_mode {
                    self.column_mode = false;
                    cx.notify(Level::Info, "Column selection mode is off: it does not work with soft wrap");
                }
                return true;
            }
            _ => {}
        }
        // Jumps far enough away are remembered for back/forward.
        let jump_from =
            if matches!(a, E::GotoBracket | E::FindNext | E::FindPrev | E::NextChange | E::PrevChange | E::NextMethod | E::PrevMethod) {
                self.active_buffer().map(nav_pos)
            } else {
                None
            };
        let rows = self.text_area().height as usize;
        let auto_close = self.auto_close;
        let overwrite = self.overwrite;
        let Some(ai) = self.active() else { return false };
        let tab_width = self.tab_display(&self.buffers[ai]);
        let b = &mut self.buffers[ai];
        // Any other action ends an expand/shrink sequence; scrolling and
        // copying leave the selection alone, so they keep it.
        if !matches!(a, E::ExpandSelection | E::ShrinkSelection | E::Copy | E::ScrollUp(_) | E::ScrollDown(_)) {
            b.view.expand_stack.clear();
        }
        b.virtual_pad =
            if matches!(a, E::InsertChar(_) | E::InsertText(_) | E::InsertTab) { b.virtual_pads(tab_width) } else { Vec::new() };
        let pairs = || if auto_close { brackets::pairs(b.language().map(|d| d.name)) } else { &[] };
        match a {
            E::InsertChar(c) if overwrite => b.overwrite_char(*c, pairs()),
            E::InsertChar(c) => b.insert_char(*c, pairs()),
            E::InsertText(s) => {
                let lf = to_lf(s);
                let s = if b.line_ending == buffer::LineEnding::CrLf { lf.replace('\n', "\r\n") } else { lf };
                match paste_pieces(b, &s, self.multi_clip.as_ref()) {
                    Some(pieces) => b.insert_pieces(&pieces),
                    None => b.insert(&s, TxKind::Other),
                }
            }
            E::InsertNewline => {
                let colon = b.language().is_some_and(|d| d.indent_after_colon);
                b.newline_smart(colon);
            }
            E::InsertTab => {
                let spans = |s: &Selection| b.rope().char_to_line(s.range().start) != b.rope().char_to_line(s.range().end);
                if b.view.sels.iter().any(spans) {
                    b.indent_lines();
                } else {
                    b.insert_tab(tab_width);
                }
            }
            E::Unindent => b.unindent_lines(),
            E::MoveLineUp => b.move_lines(true),
            E::MoveLineDown => b.move_lines(false),
            E::JoinLines => b.join_lines(),
            E::ToggleCase => b.toggle_case(),
            E::ToUpperCase => b.change_case(CaseChange::Upper),
            E::ToLowerCase => b.change_case(CaseChange::Lower),
            E::SortLines => b.reorder_lines(LineOrder::Sort),
            E::ReverseLines => b.reorder_lines(LineOrder::Reverse),
            E::IncrementNumber | E::DecrementNumber => {
                if !b.step_numbers(if *a == E::IncrementNumber { 1 } else { -1 }) {
                    cx.notify(Level::Info, "No number at the caret");
                }
            }
            E::Backspace => {
                let p = pairs();
                if !b.virtual_delete(true, false, p, tab_width) {
                    b.backspace_pairs(p);
                }
            }
            E::Delete => {
                if !b.virtual_delete(false, false, &[], tab_width) {
                    b.delete_forward();
                }
            }
            E::DeleteWordBack => {
                if !b.virtual_delete(true, true, &[], tab_width) {
                    b.delete_word_back();
                }
            }
            E::DeleteWordForward => {
                if !b.virtual_delete(false, true, &[], tab_width) {
                    b.delete_word_forward();
                }
            }
            E::Move(m, extend) => {
                let page = rows.saturating_sub(1).max(1);
                // In column selection mode Shift+arrows, Home and End move
                // the block's corner instead, and plain arrows step through
                // virtual space.
                let block = self.column_mode && *extend && b.blocks_supported() && b.extend_block(*m, page, tab_width);
                if !block && self.column_mode && !*extend && b.blocks_supported() {
                    b.move_virtual(*m, page, tab_width);
                } else if !block {
                    let rope = b.rope().clone();
                    let rows = Rows::view(&b.view.folds, &b.view.wrap, &b.view.fillers, &rope, b.version())
                        .with_inlays(&b.inlays, &b.inline_values);
                    apply_motion_all(&rope, &rows, &mut b.view.sels, *m, *extend, page, tab_width);
                }
                // A moved caret ends an Add Next Occurrence run.
                b.view.occ_stack.clear();
                b.view.occ_whole_word = false;
                b.undo.break_group = true;
            }
            E::Undo => {
                if !b.undo() {
                    cx.notify(Level::Info, "Nothing to undo");
                }
            }
            E::Redo => {
                if !b.redo() {
                    cx.notify(Level::Info, "Nothing to redo");
                }
            }
            E::DuplicateLine => b.duplicate_line(),
            E::DeleteLine => b.delete_line(),
            E::SelectAll => b.select_all(),
            E::SelectLine => b.select_line(),
            E::Copy | E::Cut => {
                let pieces = b.clip_pieces();
                let text = join_pieces(&pieces, b.line_ending.as_str());
                self.multi_clip = (pieces.len() > 1).then(|| (text.clone(), pieces));
                cx.effects.push(Effect::Clipboard(text));
                if *a == E::Cut {
                    b.cut_carets();
                }
            }
            // The app reads the clipboard (`App::paste`) and inserts it as
            // `InsertText`.
            E::Paste => {}
            E::Escape => {
                // The find bar goes first, then the other carets (the primary
                // keeps its selection), then the selection.
                if b.view.search.is_some() {
                    self.close_find();
                } else if b.view.sels.is_multi() {
                    b.view.sels.collapse_to_primary();
                    b.view.occ_stack.clear();
                    b.undo.break_group = true;
                } else {
                    let mut s = b.view.sel();
                    s.collapse();
                    b.view.set_sel(s);
                }
            }
            E::ScrollUp(n) | E::ScrollDown(n) => {
                let delta = if matches!(a, E::ScrollUp(_)) { -(*n as isize) } else { *n as isize };
                let top = b.rows().step_row(b.view.top(), delta);
                b.view.set_top(top);
            }
            E::Find => self.open_find(false),
            E::Replace => self.open_find(true),
            E::FindNext => self.find_step(true, cx),
            E::FindPrev => self.find_step(false, cx),
            E::ReplaceOne => self.replace_one(cx),
            E::ReplaceAll => self.replace_all(cx),
            E::FindToggleCase | E::FindToggleWord | E::FindToggleRegex => {
                if let Some(s) = &mut b.view.search {
                    match a {
                        E::FindToggleCase => s.case_sensitive ^= true,
                        E::FindToggleWord => s.whole_word ^= true,
                        _ => s.regex ^= true,
                    }
                    refresh_search(b);
                    self.remember_search();
                }
            }
            E::FindTogglePreserveCase => {
                if let Some(s) = &mut b.view.search {
                    s.preserve_case ^= true;
                    let warn = s.preserve_case && !s.preserve_applies();
                    if warn {
                        cx.notify(Level::Info, "Preserve case is off while a regex replacement uses groups ($1, ${name})");
                    }
                    self.remember_search();
                }
            }
            E::FindToggleField => {
                if let Some(s) = &mut b.view.search {
                    if s.show_replace {
                        s.field = if s.field == Field::Query { Field::Replace } else { Field::Query };
                    }
                    s.focused = true;
                }
            }
            E::ToggleComment => {
                let lang = b.language();
                match (lang.and_then(|d| d.line_comment), lang.and_then(|d| d.block_comment)) {
                    (Some(t), _) => b.toggle_line_comment(t),
                    // CSS, HTML and XML have no line comment; JetBrains
                    // comments the lines with a block comment instead.
                    (None, Some((open, close))) => b.toggle_block_comment_lines(open, close),
                    (None, None) => cx.notify(Level::Info, "No line comment for this file type"),
                }
            }
            E::ToggleBlockComment => match b.language().and_then(|d| d.block_comment) {
                Some((open, close)) => b.toggle_block_comment(open, close),
                None => cx.notify(Level::Info, "No block comment for this file type"),
            },
            E::GotoBracket => {
                let rope = b.rope().clone();
                if let Some(s) = &mut b.syntax {
                    s.reparse(&rope);
                }
                let mut moved = false;
                for (s, d) in b.view.sels.iter_mut_desired() {
                    let tree = b.syntax.as_ref().and_then(|syn| syn.tree_at_char(&rope, s.head));
                    if let Some((_, other)) = brackets::pair_at(&rope, tree, s.head) {
                        s.set_head(other, false);
                        *d = None;
                        moved = true;
                    }
                }
                if moved {
                    b.view.sels.normalize();
                    b.undo.break_group = true;
                }
            }
            E::RevertChange => {
                if b.diff_base.is_none() {
                    cx.notify(Level::Info, "No HEAD version to revert to");
                } else if !b.revert_change_at_caret() {
                    cx.notify(Level::Info, "No change at the caret");
                }
            }
            E::NextChange | E::PrevChange => {
                let forward = *a == E::NextChange;
                if !b.goto_change(forward) {
                    cx.notify(Level::Info, if forward { "No more changes below" } else { "No more changes above" });
                }
            }
            E::NextMethod | E::PrevMethod => {
                let forward = *a == E::NextMethod;
                if !breadcrumbs::has_scopes(b) {
                    cx.notify(Level::Info, "No method navigation for this language");
                } else {
                    let line = b.cursor_line_col().0;
                    let (rope, version) = (b.rope().clone(), b.version());
                    if let Some(s) = &mut b.syntax {
                        s.reparse(&rope);
                    }
                    let syms = b.scopes.symbols(b.syntax.as_mut(), &rope, version);
                    match method_target(syms, line, forward) {
                        Some((l, c)) => b.goto_line(l, c),
                        None => cx.notify(Level::Info, if forward { "No more methods below" } else { "No more methods above" }),
                    }
                }
            }
            E::ExpandSelection => b.expand_selection(),
            E::ShrinkSelection => b.shrink_selection(),
            E::AddNextOccurrence => {
                if !b.add_next_occurrence() {
                    cx.notify(Level::Info, "No more occurrences");
                }
            }
            E::UnselectOccurrence => b.unselect_occurrence(),
            E::SelectAllOccurrences => {
                if let Some(n) = b.select_all_occurrences() {
                    cx.notify(Level::Info, format!("{n} occurrences; carets on the first {}", selection::MAX_CARETS));
                }
            }
            E::CloneCaretAbove | E::CloneCaretBelow => b.clone_caret(*a == E::CloneCaretAbove, tab_width),
            E::FoldCollapse
            | E::FoldCollapseRecursive
            | E::FoldExpand
            | E::FoldExpandRecursive
            | E::FoldCollapseAll
            | E::FoldExpandAll
            | E::FoldSelection => {
                match a {
                    E::FoldCollapse | E::FoldCollapseRecursive => b.fold_collapse(*a == E::FoldCollapseRecursive),
                    E::FoldExpand | E::FoldExpandRecursive => b.fold_expand(*a == E::FoldExpandRecursive),
                    E::FoldCollapseAll => b.fold_collapse_all(),
                    E::FoldExpandAll => b.view.folds.clear(),
                    _ => b.fold_selection(),
                }
                // The rows above the caret changed: keep it in view.
                b.view.follow_key = None;
            }
            E::ToggleBookmark => b.toggle_bookmark(),
            E::NextTab
            | E::PrevTab
            | E::CloseTab
            | E::CloseAllTabs
            | E::CloseOtherTabs
            | E::CloseUnpinnedTabs
            | E::TogglePinTab
            | E::MoveTabLeft
            | E::MoveTabRight
            | E::Switcher
            | E::SwitcherBack
            | E::SplitRight
            | E::SplitDown
            | E::NextGroup
            | E::PrevGroup
            | E::FocusGroupLeft
            | E::FocusGroupRight
            | E::FocusGroupUp
            | E::FocusGroupDown
            | E::Unsplit
            | E::UnsplitAll
            | E::MoveTabToOppositeGroup
            | E::Save
            | E::SaveAs
            | E::SaveAll
            | E::Format
            | E::GotoLine
            | E::NavBack
            | E::NavForward
            | E::ShowBookmarks
            | E::ToggleNumberedBookmark
            | E::ToggleBreakpoint
            | E::GotoNumberedBookmark(_)
            | E::GotoLetterBookmark(_)
            | E::MoveBookmarkToGroup
            | E::RenameBookmarkGroup
            | E::DeleteBookmarkGroup
            | E::LineEndingLf
            | E::LineEndingCrlf
            | E::SetLanguage
            | E::ToggleBlame
            | E::ToggleColumnMode
            | E::ToggleOverwrite
            | E::ToggleSoftWrap
            | E::Merge(_)
            | E::NextTabstop
            | E::PrevTabstop
            | E::ExpandSnippet
            | E::SurroundWith
            | E::PipeSelection
            | E::CompareWithClipboard
            | E::CompareWithFile
            | E::MarkdownPreview
            | E::MarkdownToggleView => {}
            // Only a diff tab handles these (`diff_tab_action`).
            E::DiffNextFile | E::DiffPrevFile => return false,
            // `App::perform` takes the keyboard macro actions (`app/macros.rs`).
            E::MacroRecord | E::MacroPlay | E::MacroSaveAs | E::MacroRename | E::MacroDelete | E::MacroPlayNamed(_) => return false,
        }
        // A motion or edit that put a caret into a fold unfolds it.
        if let Some(b) = self.active_buffer_mut() {
            b.reveal_carets();
        }
        self.note_jump(jump_from);
        true
    }

    pub fn handle_mouse(&mut self, m: &Mouse, area: Rect, cx: &mut Ctx) -> bool {
        let handled = self.mouse(m, area, cx);
        if handled {
            self.search_tab_click(m, cx);
        }
        if let Some(b) = self.active_buffer_mut() {
            b.reveal_carets();
        }
        handled
    }

    /// One mouse event. In a drawn Split tab the pane under the pointer takes
    /// it: a press on the separator column is eaten, but a wheel there is not,
    /// it scrolls the focused pane like any event outside the aside pane.
    fn mouse(&mut self, m: &Mouse, _area: Rect, cx: &mut Ctx) -> bool {
        // A drawn Split tab: the pane under the pointer takes the event.
        let p = ratatui::layout::Position::new(m.x, m.y);
        let down = matches!(m.kind, MouseEventKind::Down(_));
        if let Some(rects) = self.focused_group().split_rects() {
            if down && rects[1].contains(p) {
                return true;
            }
            if let Some((id, _)) = self.focused_group().aside_pane().filter(|(_, pane)| pane.contains(p)) {
                if down {
                    self.focused_group_mut().flip_side();
                } else if matches!(
                    m.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
                ) {
                    let Some(i) = self.index_of_id(id) else { return false };
                    return wheel(&mut self.buffers[i], m.kind);
                }
            }
        }
        // The conflict resolver's glyphs left of the gutter.
        if m.kind == MouseEventKind::Down(MouseButton::Left) && self.merge_mouse(m.x, m.y, cx.theme) {
            return true;
        }
        if let Some(done) = self.diff_tab_mouse(m) {
            return done;
        }
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            if self.focused_group().find_area.contains(ratatui::layout::Position::new(m.x, m.y)) {
                self.click_find_bar(m, cx);
                return true;
            }
            // The breadcrumb row: a crumb goes to its definition's name; the rest
            // of the row does nothing (the text row under it is out of view).
            if self.focused_group().crumbs_area.contains(ratatui::layout::Position::new(m.x, m.y)) {
                let hit = self.focused_group().crumb_hits.iter().find(|h| h.x0 <= m.x && m.x < h.x1).copied();
                if let Some(h) = hit {
                    self.goto_line(h.line + 1, h.col + 1);
                }
                return true;
            }
            // A pinned sticky scroll row goes to its definition's name.
            if let Some(p) = self.focused_group().sticky.hit(m.x, m.y) {
                self.goto_line(p.name_line + 1, p.name_col + 1);
                return true;
            }
            // A click in the text hands keyboard focus back to the text.
            if let Some(s) = self.active_buffer_mut().and_then(|b| b.view.search.as_mut()) {
                s.focused = false;
            }
        }
        let (g, text_area) = (self.focused, self.text_area());
        let Some(ai) = self.active() else { return false };
        let tab_width = self.tab_display(&self.buffers[ai]);
        let in_merge = self.merge.is_some();
        let b = &mut self.buffers[ai];
        // The row on screen row `y` (the last one below the text).
        let row_at = |b: &Buffer, y: u16| -> Row {
            let rows = b.rows();
            rows.at_offset(b.view.top(), y.saturating_sub(text_area.y) as usize).unwrap_or(rows.last_row())
        };
        let line_at = |b: &Buffer, y: u16| -> usize { row_at(b, y).line };
        // The char under the pointer; in the gutter, the row's first char.
        let pos_at = |b: &Buffer, x: u16, y: u16| -> (usize, bool) {
            let (rows, row) = (b.rows(), row_at(b, y));
            if x < text_area.x {
                return (rows.seg_range(b.rope(), row).start, false);
            }
            let scroll_col = if rows.wraps() { 0 } else { b.view.scroll_col };
            view::row_x_to_char(b.rope(), &rows, row, (x - text_area.x) as usize + scroll_col, tab_width)
        };
        // The (line, visual column) under the pointer for column blocks;
        // the column is not clamped to the line.
        // Text columns: hints on the line are taken out of the screen column.
        let cell_at = |b: &Buffer, x: u16, y: u16| -> (usize, usize) {
            let line = line_at(b, y);
            let rx = x.saturating_sub(text_area.x) as usize + b.view.scroll_col;
            (line, view::text_col_at(b.rope(), &b.rows(), line, rx, tab_width))
        };
        // A click in the blame column shows that line's commit (on its
        // first row: the others show none).
        if m.kind == MouseEventKind::Down(MouseButton::Left)
            && let Some(blame) = b.blame.as_ref().filter(|s| s.column)
            && m.x < text_area.x.saturating_sub(view::gutter_width(b, 0)) + blame::WIDTH
            && m.y >= text_area.y
            && m.y < text_area.bottom()
        {
            let row = row_at(b, m.y);
            if let Some(c) = blame.commit_at(row.line).filter(|_| row.seg == 0) {
                cx.effects.push(Effect::Git(crate::git::GitRequest::ShowCommit(c.sha.clone())));
            }
            return true;
        }
        // A click on a git mark offers the change commands for that line.
        if m.kind == MouseEventKind::Down(MouseButton::Left) && m.x + 3 == text_area.x && m.y >= text_area.y && m.y < text_area.bottom() {
            let Row { line, seg } = row_at(b, m.y);
            if seg == 0 && gutter::mark_at(&b.gutter, line).is_some() {
                b.view.set_sel(Selection::point(b.rope().line_to_char(line)));
                use crate::actions::{Action, EditorAction as E};
                use crate::ui::menu::{ContextMenu, MenuItem};
                let items = vec![
                    MenuItem::new("Revert Change", Action::Editor(E::RevertChange)),
                    MenuItem::new("Next Change", Action::Editor(E::NextChange)),
                    MenuItem::new("Previous Change", Action::Editor(E::PrevChange)),
                ];
                cx.effects.push(Effect::ContextMenu(ContextMenu::new(items, m.x, m.y + 1)));
                return true;
            }
        }
        // The fold marker column collapses or expands there (on a line's
        // first row, not on a Markdown preview, whose text does not fold);
        // a click on a fold's placeholder (after the header's
        // last row) expands it, the caret at the header's end.
        let row_here = |b: &Buffer| (m.y >= text_area.y).then(|| b.rows().at_offset(b.view.top(), (m.y - text_area.y) as usize)).flatten();
        if m.kind == MouseEventKind::Down(MouseButton::Left)
            && m.y < text_area.bottom()
            && let Some(row) = row_here(b)
        {
            let line = row.line;
            // The mark cell toggles a breakpoint on a line's first row; the caret
            // stays. With a modifier it is a plain press in the gutter.
            if m.x + 4 == text_area.x && row.seg == 0 && m.mods.is_empty() {
                match breakpoints::refusal(in_merge, b) {
                    Some(hint) => cx.notify(Level::Info, hint),
                    None => b.toggle_breakpoint_at(line),
                }
                return true;
            }
            if m.x + 2 == text_area.x {
                if row.seg == 0 && b.preview.is_none() {
                    b.toggle_fold(line);
                }
                return true;
            }
            let end = b.rope().line_to_char(line) + selection::line_len_no_eol(b.rope(), line);
            let rows = b.rows();
            let scroll_col = if rows.wraps() { 0 } else { b.view.scroll_col };
            let rope = b.rope().clone();
            let end_row = view::char_to_row_x(&rope, &rows, end, false, tab_width).0;
            let end_x = view::text_end_x(&rope, &rows, line, tab_width);
            let past_end = m.x >= text_area.x && end_row == row && (m.x - text_area.x) as usize + scroll_col >= end_x;
            if past_end && b.view.folds.expand_at(line, &rope, false) {
                b.view.set_sel(Selection::point(end));
                b.undo.break_group = true;
                return true;
            }
        }
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (p, up) = pos_at(b, m.x, m.y);
                // Alt+click: a caret there, or away with the one there.
                self.alt_base = None;
                if m.mods.contains(KeyModifiers::ALT) && m.x >= text_area.x {
                    if m.mods.contains(KeyModifiers::SHIFT) {
                        self.alt_base = Some(b.view.sels.clone());
                    }
                    // Past a wrapped row's end `p` is the next row's first
                    // char: only a caret drawn on the clicked row is there.
                    // Past a line's end (soft wrap off) the caret goes on the
                    // clicked cell, in virtual space.
                    let virt = b.virtual_caret(cell_at(b, m.x, m.y), tab_width);
                    let hit = if let Some(v) = &virt {
                        let vc = v.head_col(b.rope(), tab_width);
                        b.view.sels.iter().position(|s| s.is_empty() && s.head == v.head && s.head_col(b.rope(), tab_width) == vc)
                    } else if up {
                        b.view
                            .sels
                            .iter()
                            .position(|s| if s.is_empty() { s.head == p && s.upstream } else { s.range().start < p && p <= s.range().end })
                    } else {
                        b.view.sels.index_at(p)
                    };
                    match hit.filter(|_| b.view.sels.is_multi()) {
                        Some(i) => b.view.sels.remove(i),
                        None => {
                            b.view.sels.push(virt.unwrap_or(Selection { upstream: up, ..Selection::point(p) }), true);
                        }
                    }
                    b.undo.break_group = true;
                    self.drag = Some((g, DragMode::AltPending(cell_at(b, m.x, m.y))));
                    return true;
                }
                // Past a wrapped row's end `p` is the next row's first char:
                // what is looked up there is the char before.
                let at = click_target(b, p, up, b.rows().seg_range(b.rope(), row_at(b, m.y)).start);
                // A plain press on a Markdown preview's link text follows the link.
                if m.clicks == 1
                    && m.mods.is_empty()
                    && !up
                    && m.x >= text_area.x
                    && m.y < text_area.bottom()
                    && row_here(b).is_some()
                    && preview::link_press(b, p, cx)
                {
                    self.drag = None;
                    return true;
                }
                let from = nav_pos(b);
                if b.rope().char_to_line(b.view.sel().head).abs_diff(b.rope().char_to_line(p)) > NAV_JUMP_LINES {
                    self.nav.push(from);
                }
                // Ctrl+click: the caret to the clicked char, then go to
                // what is defined there.
                if m.mods.contains(KeyModifiers::CONTROL) && m.clicks == 1 && m.x >= text_area.x {
                    b.view.set_sel(Selection::point(at));
                    b.undo.break_group = true;
                    cx.effects.push(Effect::Lsp(crate::lsp::LspRequest::Definition));
                    return true;
                }
                let extend = m.mods.contains(KeyModifiers::SHIFT);
                match m.clicks {
                    2 => {
                        let r = word_at(b.rope(), at);
                        b.view.set_sel(Selection::new(r.start, r.end));
                        self.drag = Some((g, DragMode::Word(r.start, r.end)));
                    }
                    3 => {
                        let r = view_line_range(b, p);
                        b.view.set_sel(Selection::new(r.start, r.end));
                        self.drag = Some((g, DragMode::Line(r.start, r.end)));
                    }
                    // Column selection mode: a drag makes a block, Shift+click
                    // moves the block's corner.
                    _ if self.column_mode && b.blocks_supported() => {
                        let head = cell_at(b, m.x, m.y);
                        let anchor = if extend { b.current_block(tab_width).anchor } else { head };
                        if extend {
                            b.set_block(view_state::Block { anchor, head }, tab_width);
                        } else {
                            b.view.set_sel(b.virtual_caret(head, tab_width).filter(|_| m.x >= text_area.x).unwrap_or(Selection::point(p)));
                        }
                        self.drag = Some((g, DragMode::Column(anchor)));
                    }
                    _ => {
                        let mut s = b.view.sel();
                        s.set_head(p, extend);
                        s.upstream = up;
                        b.view.set_sel(s);
                        self.drag = Some((g, DragMode::Char));
                    }
                }
                b.undo.break_group = true;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // Only a drag that started in this group's text selects
                // (not one that started on a find bar button).
                let Some((_, mode)) = self.drag.filter(|(dg, _)| *dg == g) else { return true };
                // Soft wrap off: a pointer over the gutter or at the right edge
                // scrolls one column per event; the head follows to the edge cell.
                if !b.rows().wraps() {
                    if m.x < text_area.x {
                        b.view.scroll_col = b.view.scroll_col.saturating_sub(1);
                    } else if m.x + 1 >= text_area.right() {
                        let widest = b
                            .rows()
                            .iter_from(b.view.top())
                            .take(text_area.height as usize)
                            .map(|r| {
                                let end = b.rope().line_to_char(r.line) + selection::line_len_no_eol(b.rope(), r.line);
                                view::visual_col(b.rope(), end, tab_width)
                            })
                            .max()
                            .unwrap_or(0);
                        if b.view.scroll_col + (text_area.width as usize) < widest + 1 {
                            b.view.scroll_col += 1;
                        }
                    }
                }
                let x = m.x.clamp(text_area.x, text_area.right().saturating_sub(1));
                let (p, up) = pos_at(b, x, m.y);
                match mode {
                    DragMode::Word(s, e) => {
                        let row_start = b.rows().seg_range(b.rope(), row_at(b, m.y)).start;
                        let w = word_at(b.rope(), click_target(b, p, up, row_start));
                        b.view.set_sel(if p < s { Selection::new(e, w.start) } else { Selection::new(s, w.end.max(e)) });
                    }
                    DragMode::Line(s, e) => {
                        let r = view_line_range(b, p);
                        b.view.set_sel(if r.start < s { Selection::new(e, r.start) } else { Selection::new(s, r.end.max(e)) });
                    }
                    DragMode::Char => {
                        let mut s = b.view.sel();
                        s.set_head(p, true);
                        s.upstream = up;
                        b.view.set_sel(s);
                    }
                    // Alt+drag: a column block once the pointer leaves the
                    // pressed cell (Alt+Shift+drag too).
                    DragMode::AltPending(anchor) | DragMode::Column(anchor) => {
                        let head = cell_at(b, x, m.y);
                        if matches!(mode, DragMode::AltPending(_)) && (head == anchor || !b.blocks_supported()) {
                            return true;
                        }
                        b.set_block(view_state::Block { anchor, head }, tab_width);
                        if let Some(base) = &self.alt_base {
                            for s in base.iter() {
                                b.view.sels.push(*s, false);
                            }
                        }
                        self.drag = Some((g, DragMode::Column(anchor)));
                    }
                }
                // Auto-scroll while dragging past the edges.
                let delta = if m.y < text_area.y { -1 } else { (m.y >= text_area.bottom()) as isize };
                if delta != 0 {
                    let top = b.rows().step_row(b.view.top(), delta);
                    b.view.set_top(top);
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                self.alt_base = None;
                true
            }
            _ => wheel(b, m.kind),
        }
    }

    /// The wheel over group `g` when it is not the focused one: its view
    /// scrolls, focus stays.
    pub fn scroll_group(&mut self, g: GroupId, m: &Mouse) {
        let Some(slot) = self.group(g).and_then(|x| x.active) else { return };
        self.make_live(g, slot);
        let p = ratatui::layout::Position::new(m.x, m.y);
        let target = self.group(g).and_then(|x| match x.aside_pane() {
            Some((id, pane)) if pane.contains(p) => Some(id),
            _ => x.active_id(),
        });
        if let Some(i) = target.and_then(|id| self.index_of_id(id)) {
            wheel(&mut self.buffers[i], m.kind);
        }
        if let Some(slot) = self.focused_group().active {
            self.make_live(self.focused, slot);
        }
    }

    /// The wheel over group `g`'s tab bar scrolls the tabs.
    pub fn handle_tab_mouse(&mut self, g: GroupId, m: &Mouse) -> bool {
        let Some(group) = self.group_mut(g) else { return false };
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => {
                group.tab_scroll = group.tab_scroll.saturating_sub(1);
                true
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => {
                group.tab_scroll = (group.tab_scroll + 1).min(group.views.len().saturating_sub(1));
                true
            }
            _ => false,
        }
    }

    /// Set (or drop) the loaded lcov report; `render_group` looks a buffer's file up in it.
    pub fn set_coverage(&mut self, c: Option<crate::coverage::Coverage>) {
        self.coverage = c;
    }

    #[cfg(test)]
    pub fn coverage(&self) -> Option<&crate::coverage::Coverage> {
        self.coverage.as_ref()
    }

    /// Hide the coverage of `path` until the report is loaded again; true when the report listed it.
    pub fn coverage_mark_stale(&mut self, path: &Path) -> bool {
        self.coverage.as_mut().is_some_and(|c| c.mark_stale(path))
    }

    /// Draw the groups over the centre: `tabs` (one row, none in zen mode)
    /// above `area`. Each group gets a tab bar of that height over its text.
    /// The focused group is drawn last, so its tab stays the live view of
    /// its buffer between frames.
    ///
    /// With the conflict resolver open its header takes the top row, and
    /// the pane leading the linked scroll is drawn first so the others can
    /// follow it.
    pub fn render(&mut self, frame: &mut Frame, tabs: Rect, area: Rect, focused: bool, theme: &Theme) {
        self.sync_parked();
        let mut center = Rect::new(area.x, tabs.y, area.width, tabs.height + area.height);
        self.center = center;
        if self.merge.is_some() {
            self.merge_fit(center.width);
            let header = Rect::new(center.x, center.y, center.width, center.height.min(1));
            self.render_merge_header(frame, header, theme);
            (center.y, center.height) = (center.y + header.height, center.height - header.height);
        }
        let mut leaves = Vec::new();
        self.splitters.clear();
        self.tree.layout(center, &mut leaves, &mut self.splitters);
        let screen = frame.buffer_mut();
        for bar in &self.splitters {
            screen.set_style(bar.rect, theme.splitter);
            let (cells, glyph): (Vec<(u16, u16)>, _) = match bar.axis {
                split::Axis::Horizontal => ((bar.rect.y..bar.rect.bottom()).map(|y| (bar.rect.x, y)).collect(), "│"),
                split::Axis::Vertical => ((bar.rect.x..bar.rect.right()).map(|x| (x, bar.rect.y)).collect(), "─"),
            };
            for c in cells {
                screen[c].set_symbol(glyph);
            }
        }
        let master = self.merge_master();
        if self.merge.is_some() {
            self.merge_fill(theme);
        }
        let shows = |ed: &Editor, g: GroupId| ed.group(g).and_then(TabGroup::active_id);
        match master {
            Some(id) => leaves.sort_by_key(|(g, _)| shows(self, *g) != Some(id)),
            None => leaves.sort_by_key(|(g, _)| *g == self.focused),
        }
        let decors: std::collections::HashMap<BufferId, view::LineDecor> = match &self.merge {
            Some(m) => m.ids.iter().filter_map(|id| Some((*id, self.merge_decor(*id, theme)?))).collect(),
            None => leaves
                .iter()
                .filter_map(|(g, _)| shows(self, *g))
                .filter_map(|id| Some((id, self.buffers[self.index_of_id(id)?].patch.as_ref()?.decor(theme))))
                .collect(),
        };
        for (n, (g, r)) in leaves.into_iter().enumerate() {
            let Some(gi) = self.group_index(g) else { continue };
            if let Some(slot) = self.groups[gi].active {
                self.make_live(g, slot);
            }
            let strip = tabs.height.min(r.height);
            let tabs_r = Rect::new(r.x, r.y, r.width, strip);
            let body = Rect::new(r.x, r.y + strip, r.width, r.height - strip);
            let shown = shows(self, g);
            let follow = master.is_none_or(|id| shown == Some(id));
            let decor = shown.and_then(|id| decors.get(&id));
            self.render_group(frame, gi, tabs_r, body, focused && g == self.focused, (follow, decor), theme);
            if n == 0
                && let Some(id) = master
            {
                self.merge_follow(id);
            }
        }
        if master.is_some() {
            self.merge_paint_splitters(frame, &decors);
            self.merge_note_tops();
        }
    }

    /// Draw group `gi` (an index into `groups`): its tab bar in `tabs`, its
    /// shown tab in `area`. `focused` is whether keys go to it; `follow`
    /// whether the view scrolls to a caret that moved, `decor` the
    /// resolver's marks.
    #[allow(clippy::too_many_arguments)]
    fn render_group(
        &mut self,
        frame: &mut Frame,
        gi: usize,
        tabs: Rect,
        area: Rect,
        focused: bool,
        (follow, decor): (bool, Option<&view::LineDecor>),
        theme: &Theme,
    ) {
        // The dragged tab is the shown one of the focused group it came from.
        let ghost = (self.tab_drop == Some(self.groups[gi].id))
            .then(|| {
                let g = self.focused_group();
                let v = g.views.get(g.active?)?;
                Some(groups::tab_label(v, &self.buffers[self.index_of_id(v.id)?]).into_owned())
            })
            .flatten();
        let icons = self.file_icons;
        let preview = self.preview();
        let group = &mut self.groups[gi];
        render_tabs(group, &self.buffers, (ghost.as_deref(), preview), icons, frame, tabs, theme);
        group.tab_area = tabs;
        group.last_area = Rect::new(area.x, tabs.y, area.width, tabs.height + area.height);
        group.caret_cell = None;
        group.aside = None;
        group.find_hits.clear();
        group.find_area = Rect::default();
        group.crumbs_area = Rect::default();
        group.crumb_hits.clear();
        group.sticky.rows.clear();
        let screen = frame.buffer_mut();
        screen.set_style(area, Style::default().bg(theme.bg));
        let Some(i) = group.active_id().and_then(|id| self.buffers.iter().position(|b| b.id == id)) else {
            group.text_area = area;
            if area.height > 2 && area.width > 10 {
                // Centred lines, broken between the phrases (or words) so a
                // narrow pane cuts nothing.
                let max = area.width.saturating_sub(2) as usize;
                let mut lines = crate::util::text::wrap_phrases(&EMPTY_HINT, max);
                let h = area.height as usize;
                if lines.len() > h {
                    lines.truncate(h);
                    let last = format!("{} …", lines[h - 1]);
                    lines[h - 1] = crate::util::text::fit(&last, max);
                }
                // One line sits on the middle row, as before; more centre on it.
                let top = area.y + (area.height + 1 - lines.len() as u16) / 2;
                for (row, line) in lines.iter().enumerate() {
                    let x = area.x + area.width.saturating_sub(line.width() as u16) / 2;
                    screen.set_stringn(x, top + row as u16, line, max, theme.dim);
                }
            }
            return;
        };
        if self.buffers[i].diff.is_some() {
            group.text_area = area;
            if let Some(t) = self.buffers[i].diff.as_deref_mut() {
                t.render(screen, area, focused, theme);
            }
            return;
        }
        if self.buffers[i].image.is_some() {
            group.text_area = area;
            let ansi256 = self.image_ansi256;
            if let Some(t) = self.buffers[i].image.as_deref_mut() {
                t.render(screen, area, ansi256, theme);
            }
            return;
        }
        // A Split tab: separator between the panes, the focused side drawn
        // by the pipeline below in its pane, the other one plain.
        let mut aside = None;
        let mut sync = None;
        let mut area = area;
        let face = group.views.get(group.active.unwrap_or(usize::MAX)).and_then(|v| v.md.clone().map(|f| (v.id, f)));
        if let Some((tab, f)) = face
            && f.mode == preview::MarkdownMode::Split
            && let Some([src, sep, prev]) = preview::split_panes(area)
        {
            let screen = frame.buffer_mut();
            screen.set_style(sep, theme.splitter);
            for y in sep.y..sep.bottom() {
                screen[(sep.x, y)].set_symbol("│");
            }
            let (focus, other, other_id) = match f.side {
                preview::Side::Source => (src, prev, f.preview),
                preview::Side::Preview => (prev, src, tab),
            };
            sync = self.scroll_sync_start(tab, &f);
            if f.side == preview::Side::Preview {
                self.render_aside(frame, gi, other_id, other, follow, theme);
                if let Some(s) = &mut sync {
                    self.scroll_sync_follow(s);
                    self.scroll_sync_hold_preview(s);
                }
            } else {
                aside = Some((other_id, other));
            }
            area = focus;
        }
        let execution_line =
            self.execution_point.as_ref().filter(|p| self.buffers[i].path.as_deref() == Some(p.path.as_path())).map(|p| p.line);
        let frame_line = self.selected_frame.as_ref().filter(|p| self.buffers[i].path.as_deref() == Some(p.path.as_path())).map(|p| p.line);
        let coverage = {
            let b = &self.buffers[i];
            self.coverage
                .as_ref()
                .filter(|_| decor.is_none() && b.preview.is_none() && b.patch.is_none() && !b.dirty())
                .and_then(|c| b.path.as_deref().and_then(|p| c.file(p)))
        };
        let opts = RenderOpts {
            focused,
            decor,
            execution_line,
            frame_line,
            coverage,
            ..self.pane_opts(&self.buffers[i], &self.rulers, theme, follow)
        };
        let crumbs_on = self.breadcrumbs && self.merge.is_none();
        let sticky_on = self.sticky_scroll && self.merge.is_none();
        // The find bar takes the top rows; the text view gets the rest so
        // `text_area` (and with it mouse mapping) stays exact.
        let group = &mut self.groups[gi];
        let b = &mut self.buffers[i];
        let mut text_rect = area;
        let mut bar_focused = false;
        let (search_rope, search_version) = (b.rope().clone(), b.version());
        // One budgeted parse per drawn group, before any tree reader; the readers skip their own while it is pending.
        if let Some(s) = &mut b.syntax {
            s.frame_parse(&search_rope);
            self.frame_parse_pending |= s.parse_pending();
        }
        if let Some(s) = b.view.search.as_mut() {
            // Matches follow buffer edits; recomputed only on change.
            s.update(&search_rope, search_version);
            let h = if s.show_replace { 2 } else { 1 }.min(area.height);
            group.find_area = Rect::new(area.x, area.y, area.width, h);
            text_rect = Rect::new(area.x, area.y + h, area.width, area.height - h);
            bar_focused = focused && s.focused;
            group.find_hits = render_find_bar(frame, group.find_area, s, bar_focused, self.covered, theme);
        }
        // The breadcrumb row takes the bottom row; `view::render` scrolls the
        // caret into what is left, so `text_area` stays exact.
        let mut crumbs = None;
        if crumbs_on && text_rect.height >= 2 && breadcrumbs::has_scopes(b) {
            let line = b.cursor_line_col().0;
            let (rope, version) = (b.rope().clone(), b.version());
            let syms = b.scopes.symbols(b.syntax.as_mut(), &rope, version);
            let path = crate::symbols::enclosing(syms, line);
            let texts = breadcrumbs::crumbs(&path);
            let targets: Vec<(usize, usize)> = path.iter().map(|s| (s.line, s.col)).collect();
            text_rect.height -= 1;
            crumbs = Some((Rect::new(text_rect.x, text_rect.bottom(), text_rect.width, 1), texts, targets));
        }
        let out = view::render(b, frame.buffer_mut(), text_rect, &opts);
        group.text_area = out.text_area;
        group.caret_cell = out.cursor;
        if let Some((row, texts, targets)) = crumbs {
            group.crumb_hits = breadcrumbs::paint(frame.buffer_mut(), row, &texts, &targets, theme);
            group.crumbs_area = row;
        }
        // Sticky scroll paints over the top text rows; `text_area` stays the
        // whole view, and the pinned rects take the click (`mouse`).
        if sticky_on && breadcrumbs::has_scopes(b) {
            sticky::draw(frame.buffer_mut(), b, text_rect, out.text_area, opts.tab_width, theme, &mut group.sticky);
        }
        if focused
            && !bar_focused
            && let Some((x, y)) = out.cursor
            && !self.covered.contains(ratatui::layout::Position::new(x, y))
        {
            frame.set_cursor_position((x, y));
        }
        if let Some(s) = &mut sync
            && aside.is_some()
        {
            self.scroll_sync_follow(s);
            self.scroll_sync_hold_preview(s);
        }
        if let Some((id, pane)) = aside {
            self.render_aside(frame, gi, id, pane, follow, theme);
        }
        if let Some(s) = &sync {
            self.scroll_sync_end(gi, s);
        }
    }

    /// The `RenderOpts` every pane of buffer `b` shares: settings and what
    /// the buffer kind switches off. Focus, decorations and debug or coverage
    /// marks are the caller's. `rulers` is `&self.rulers`, passed in so the
    /// result borrows that field only, not `self`.
    fn pane_opts<'a>(&self, b: &Buffer, rulers: &'a [usize], theme: &'a Theme, follow: bool) -> RenderOpts<'a> {
        RenderOpts {
            focused: false,
            tab_width: self.tab_display(b),
            wrap_extra_indent: self.soft_wrap_extra_indent,
            scrolloff: self.scrolloff,
            hscrolloff: self.hscrolloff,
            occurrences: self.highlight_occurrences,
            indent_guides: self.indent_guides && b.preview.is_none() && b.search_tab.is_none(),
            rulers: if b.preview.is_none() && b.patch.is_none() && b.search_tab.is_none() { rulers } else { &[] },
            bracket_colours: self.bracket_pair_colours && b.preview.is_none() && b.patch.is_none(),
            fold_marks: b.preview.is_none() && b.search_tab.is_none(),
            inline_blame: self.inline_blame,
            theme,
            follow,
            decor: None,
            execution_line: None,
            frame_line: None,
            coverage: None,
        }
    }

    /// Draw the unfocused pane of a Split tab: buffer `id` in `pane`, no
    /// find bar, breadcrumbs, sticky rows or cursor. Its text rect goes to
    /// `TabGroup::aside`.
    fn render_aside(&mut self, frame: &mut Frame, gi: usize, id: BufferId, pane: Rect, follow: bool, theme: &Theme) {
        let Some(i) = self.index_of_id(id) else {
            return;
        };
        let opts = RenderOpts { focused: false, ..self.pane_opts(&self.buffers[i], &self.rulers, theme, follow) };
        let b = &mut self.buffers[i];
        let rope = b.rope().clone();
        if let Some(s) = &mut b.syntax {
            s.frame_parse(&rope);
            self.frame_parse_pending |= s.parse_pending();
        }
        let out = view::render(b, frame.buffer_mut(), pane, &opts);
        self.groups[gi].aside = Some((id, out.text_area));
    }
}

/// The clipboard text for `pieces` copied at several carets: one after the
/// other, a line break between those that do not end with one.
fn join_pieces(pieces: &[String], eol: &str) -> String {
    let mut out = String::new();
    for (i, p) in pieces.iter().enumerate() {
        if i > 0 && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(p);
    }
    out
}

/// What each caret of `b` gets when `s` (in the buffer's line ending) is
/// pasted, or `None` for all of `s` at every caret: the pieces of a copy
/// made at as many carets (`multi_clip`, its text and pieces), else one
/// line of `s` per caret when it has exactly that many lines.
/// `s` with `\r\n` and a lone `\r` turned into `\n`.
fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn paste_pieces(b: &Buffer, s: &str, multi_clip: Option<&(String, Vec<String>)>) -> Option<Vec<String>> {
    let n = b.view.sels.len();
    if n < 2 {
        return None;
    }
    let eol = b.line_ending.as_str();
    let lf = to_lf;
    if let Some((text, pieces)) = multi_clip
        && pieces.len() == n
        && lf(text) == lf(s)
    {
        return Some(pieces.iter().map(|p| lf(p).replace('\n', eol)).collect());
    }
    let body = s.strip_suffix(eol).unwrap_or(s);
    let lines: Vec<String> = body.split(eol).map(str::to_string).collect();
    (lines.len() == n).then_some(lines)
}

/// The line of `p` with its line break, as a triple click selects it; a
/// folded line takes the lines its fold hides along.
fn view_line_range(b: &Buffer, p: usize) -> std::ops::Range<usize> {
    let line = b.rope().char_to_line(p.min(b.rope().len_chars()));
    let r = line_range(b.rope(), line);
    match Rows::new(&b.view.folds, b.rope().len_lines()).next(line) {
        Some(n) => r.start..b.rope().line_to_char(n),
        None if b.view.folds.header_at(line).is_some() => r.start..b.rope().len_chars(),
        None => r,
    }
}

/// The char a word click at `p` looks up. Past a wrapped row's end (`up`)
/// `p` is the next row's first char, so it is the last non-blank char of the
/// clicked row (from `row_start`), or the char before `p` when the row holds
/// only blanks.
fn click_target(b: &Buffer, p: usize, up: bool, row_start: usize) -> usize {
    if !up {
        return p;
    }
    (row_start..p).rev().find(|&i| !matches!(b.rope().char(i), ' ' | '\t')).unwrap_or(p.saturating_sub(1))
}

/// The wheel over a view: three rows up or down, four columns sideways
/// (none when wrapped).
fn wheel(b: &mut Buffer, kind: MouseEventKind) -> bool {
    if let Some(t) = b.diff.as_deref_mut() {
        return t.wheel(kind);
    }
    let wraps = b.rows().wraps();
    let step = |b: &Buffer, d: isize| b.rows().step_row(b.view.top(), d);
    match kind {
        MouseEventKind::ScrollUp => b.view.set_top(step(b, -3)),
        MouseEventKind::ScrollDown => b.view.set_top(step(b, 3)),
        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight if wraps => {}
        MouseEventKind::ScrollLeft => b.view.scroll_col = b.view.scroll_col.saturating_sub(4),
        MouseEventKind::ScrollRight => b.view.scroll_col += 4,
        _ => return false,
    }
    true
}

/// Draw `group`'s tab bar into `area` and record its hit rects by slot.
fn render_tabs(
    group: &mut TabGroup,
    buffers: &[Buffer],
    (ghost, preview): (Option<&str>, Option<BufferId>),
    icons: FileIcons,
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
) {
    let screen = frame.buffer_mut();
    screen.set_style(area, theme.tab);
    group.tab_hits.clear();
    if area.is_empty() || group.views.is_empty() {
        return;
    }
    let tabs: Vec<(&groups::View, &Buffer)> =
        group.views.iter().filter_map(|v| buffers.iter().find(|b| b.id == v.id).map(|b| (v, b))).collect();
    if tabs.len() != group.views.len() {
        return;
    }
    // Keep the active tab visible by advancing the scroll offset.
    let icon_w: u16 = if icons == FileIcons::None { 0 } else { 2 };
    let widths: Vec<u16> = tabs.iter().map(|(v, b)| groups::tab_label(v, b).width() as u16 + 5 + icon_w).collect();
    group.tab_scroll = group.tab_scroll.min(tabs.len() - 1);
    if let Some(a) = group.active {
        if a < group.tab_scroll {
            group.tab_scroll = a;
        }
        loop {
            let total: u16 = widths[group.tab_scroll..=a].iter().sum();
            if total <= area.width || group.tab_scroll >= a {
                break;
            }
            group.tab_scroll += 1;
        }
    }
    let mut x = area.x;
    if group.tab_scroll > 0 {
        screen.set_string(x, area.y, "‹", theme.dim);
        x += 1;
    }
    for (i, (v, b)) in tabs.iter().enumerate().skip(group.tab_scroll) {
        let w = widths[i];
        if x + w > area.right() {
            if x < area.right() {
                screen.set_string(area.right() - 1, area.y, "›", theme.dim);
            }
            break;
        }
        let active = group.active == Some(i);
        let style = if active { theme.tab_active } else { theme.tab };
        let rect = Rect::new(x, area.y, w, 1);
        screen.set_style(rect, style);
        let mut cx = x + 1;
        if b.dirty() {
            screen.set_string(cx, area.y, "*", theme.tab_dirty.bg(style.bg.unwrap_or(theme.panel_bg)));
        } else {
            screen.set_string(cx, area.y, " ", style);
        }
        cx += 1;
        if let Some((icon, st)) = crate::ui::file_icons::span(&b.name, false, icons, style, theme) {
            screen.set_string(cx, area.y, &icon, st);
            cx += 2;
        }
        let name_style = if preview == Some(b.id) { style.add_modifier(Modifier::ITALIC) } else { style };
        let label = groups::tab_label(v, b);
        screen.set_stringn(cx, area.y, &label, (area.right() - cx) as usize, name_style);
        cx += label.width() as u16 + 1;
        let close_style = if active { style } else { theme.dim.bg(theme.panel_bg) };
        // A pinned tab shows a pin in place of its close button; a click
        // on it unpins.
        screen.set_string(cx, area.y, if v.pinned { PIN_MARK } else { "×" }, close_style);
        group.tab_hits.close.push((i, Rect::new(cx, area.y, 1, 1)));
        group.tab_hits.tabs.push((i, rect));
        x += w;
    }
    // A dragged tab hovering the body shows where it would land.
    if let Some(name) = ghost
        && x < area.right()
    {
        let text = format!(" + {name} ");
        screen.set_stringn(x, area.y, &text, (area.right() - x) as usize, theme.tab_active);
    }
}

#[cfg(test)]
mod tests {
    use super::io::idle_autosave_due;
    use super::*;
    use crate::actions::Motion;
    use crate::ctx::TestCtx;
    use crate::history::{Capture, CaptureText, Kind, Request};
    use crossterm::event::{KeyCode, KeyEvent};

    /// Run `f` with a throwaway `Ctx`; returns the notifications it produced.
    fn with_cx(f: impl FnOnce(&mut Ctx)) -> Vec<String> {
        crate::ctx::with_cx(f).into_iter().filter_map(|e| if let Effect::Notify(_, t) = e { Some(t) } else { None }).collect()
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn tab_icons_widen_the_tab() {
        use crate::ui::tabs::TabHit;
        let mut ed = Editor::new(&Config::default());
        let theme = Theme::default();
        ed.open_text(PathBuf::from("/tmp/main.rs"), "", false, &theme);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 6)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 5), true, &theme)).unwrap().buffer.clone()
        };
        let row =
            |b: &ratatui::buffer::Buffer| -> String { (0..40).map(|x| b[(x, 0)].symbol()).collect::<String>().trim_end().to_string() };
        let id = ed.focused_group().id;
        let screen = draw(&mut ed);
        assert_eq!(row(&screen), "  main.rs ×");
        assert_eq!(ed.hit_test(10, 0), Some(groups::EditorHit::Tab(id, TabHit::Close(0))));
        ed.file_icons = FileIcons::Ascii;
        let screen = draw(&mut ed);
        assert_eq!(row(&screen), "  R main.rs ×");
        assert_eq!(ed.hit_test(12, 0), Some(groups::EditorHit::Tab(id, TabHit::Close(0))));
        assert_eq!(ed.hit_test(10, 0), Some(groups::EditorHit::Tab(id, TabHit::Tab(0))));
        assert_eq!(screen[(2, 0)].fg, theme.capture_style("keyword").unwrap().fg.unwrap());
        assert_eq!(Some(screen[(2, 0)].bg), theme.tab_active.bg);
    }

    #[test]
    fn breadcrumbs_row_under_the_text() {
        let mut c = Config::default();
        c.editor.breadcrumbs = true;
        let mut ed = Editor::new(&c);
        let theme = Theme::default();
        let src = "impl A {\n    fn b() {\n        x();\n    }\n}\n\nfn c() {}\n";
        ed.open_text(PathBuf::from("/tmp/crumbs.rs"), src, false, &theme);
        let at = |ed: &Editor, line: usize, col: usize| ed.active_buffer().unwrap().rope().line_to_char(line) + col;
        let p = at(&ed, 2, 8);
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(p));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 6)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 5), true, &theme)).unwrap().buffer.clone()
        };
        let screen = draw(&mut ed);
        assert_eq!(ed.text_area().height, 4);
        assert_eq!(ed.focused_group().crumbs_area, Rect::new(0, 5, 40, 1));
        let row: String = (0..40).map(|x| screen[(x, 5)].symbol()).collect();
        assert_eq!(row.trim(), "impl A › fn b");
        let sep = row.chars().position(|c| c == '›').unwrap() as u16;
        assert_eq!(screen[(sep, 5)].fg, theme.dim.fg.unwrap());
        assert_eq!(screen[(sep, 5)].bg, theme.breadcrumbs.bg.unwrap());
        let (_, cy) = ed.focused_group().caret_cell.unwrap();
        assert!((1..5).contains(&cy));
        let x0 = ed.text_area().x;
        let press = |ed: &mut Editor, x: u16, y: u16| {
            let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x, y, clicks: 1, mods: KeyModifiers::NONE };
            with_cx(|cx| {
                ed.handle_mouse(&m, Rect::default(), cx);
                let up = Mouse { kind: MouseEventKind::Up(MouseButton::Left), ..m };
                ed.handle_mouse(&up, Rect::default(), cx);
            });
        };
        press(&mut ed, x0 + 4, 2);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (1, 4));
        let before = ed.active_buffer().unwrap().view.sels.as_slice().to_vec();
        let cell = |c: char| row.chars().position(|r| r == c).unwrap() as u16;
        let sep = cell('›');
        for x in [0, sep - 1, sep, sep + 1, 39] {
            press(&mut ed, x, 5);
            assert_eq!(ed.active_buffer().unwrap().view.sels.as_slice(), before, "x {x}");
        }
        press(&mut ed, cell('b'), 5);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (1, 7));
        let p = at(&ed, 2, 8);
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(p));
        draw(&mut ed);
        press(&mut ed, cell('i'), 5);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (0, 5));
        // Outside every definition the row stays, blank.
        let p = at(&ed, 5, 0);
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(p));
        let screen = draw(&mut ed);
        let row: String = (0..40).map(|x| screen[(x, 5)].symbol()).collect();
        assert_eq!(row.trim(), "");
        assert_eq!((ed.focused_group().crumbs_area.height, ed.text_area().height), (1, 4));
        ed.apply_config(&Config::default());
        draw(&mut ed);
        assert_eq!(ed.text_area().height, 5);
        assert_eq!(ed.focused_group().crumbs_area, Rect::default());
        // Plain text gets no row.
        ed.apply_config(&c);
        ed.open_text(PathBuf::from("/tmp/notes.txt"), "a\nb\n", false, &theme);
        draw(&mut ed);
        assert_eq!(ed.text_area().height, 5);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn breadcrumbs_click_in_a_cut_row_and_a_split_pane() {
        let mut c = Config::default();
        c.editor.breadcrumbs = true;
        let theme = Theme::default();
        let src = "impl A {\n    fn b() {\n        x();\n    }\n}\n\nfn c() {}\n";
        let fresh = || {
            let mut ed = Editor::new(&c);
            ed.open_text(PathBuf::from("/tmp/crumbs.rs"), src, false, &theme);
            let p = ed.active_buffer().unwrap().rope().line_to_char(2) + 8;
            ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(p));
            ed
        };
        let draw = |ed: &mut Editor, w: u16, h: u16| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| ed.render(f, Rect::new(0, 0, w, 1), Rect::new(0, 1, w, h - 1), true, &theme)).unwrap().buffer.clone()
        };
        let press = |ed: &mut Editor, x: u16, y: u16| {
            let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x, y, clicks: 1, mods: KeyModifiers::NONE };
            with_cx(|cx| {
                ed.handle_mouse(&m, Rect::default(), cx);
                let up = Mouse { kind: MouseEventKind::Up(MouseButton::Left), ..m };
                ed.handle_mouse(&up, Rect::default(), cx);
            });
        };
        // (a) A cut row: the `…` does nothing, the visible rest of the crumb goes.
        let mut ed = fresh();
        let screen = draw(&mut ed, 12, 6);
        let row: Vec<&str> = (0..12).map(|x| screen[(x, 5)].symbol()).collect();
        assert_eq!(&row[..2], [" ", "…"]);
        let before = ed.active_buffer().unwrap().view.sels.as_slice().to_vec();
        press(&mut ed, 1, 5);
        assert_eq!(ed.active_buffer().unwrap().view.sels.as_slice(), before);
        let x0 = ed.focused_group().crumb_hits[0].x0;
        press(&mut ed, x0, 5);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (0, 5));
        // (b) Split panes: each press goes to its own pane's crumb.
        let mut ed = fresh();
        with_cx(|cx| {
            ed.handle_action(&EditorAction::SplitRight, cx);
        });
        draw(&mut ed, 80, 12);
        let g = ed.focused_group();
        assert_eq!(g.crumb_hits.len(), 2);
        assert!(g.crumb_hits.iter().all(|h| h.x0 >= g.last_area.x));
        let (y, hit) = (g.crumbs_area.y, g.crumb_hits[1]);
        press(&mut ed, hit.x0, y);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (1, 7));
        ed.focus_group(ed.group_ids()[0]);
        draw(&mut ed, 80, 12);
        let g = ed.focused_group();
        let (y, hit) = (g.crumbs_area.y, g.crumb_hits[0]);
        press(&mut ed, hit.x0, y);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (0, 5));
    }

    #[cfg(feature = "lang-rust")]
    fn row_text(screen: &ratatui::buffer::Buffer, x0: u16, y: u16) -> String {
        row_text_to(screen, x0, y, 40)
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn sticky_scroll_pins_headers_and_a_click_jumps() {
        let c = Config::parse("[editor]\nsticky_scroll = true\nscrolloff = 0\n").unwrap();
        let mut ed = Editor::new(&c);
        let theme = Theme::default();
        let src = "impl A {\n    fn b() {\n        x();\n        x();\n        x();\n        x();\n        x();\n    }\n}\n";
        ed.open_text(PathBuf::from("/tmp/sticky.rs"), src, false, &theme);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 9), true, &theme)).unwrap().buffer.clone()
        };
        let place = |ed: &mut Editor, line: usize, col: usize, top: usize| {
            let b = ed.active_buffer_mut().unwrap();
            let p = b.rope().line_to_char(line) + col;
            b.view.set_sel(Selection::point(p));
            b.view.set_top(Row::line(top));
        };
        let press = |ed: &mut Editor, x: u16, y: u16| {
            let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x, y, clicks: 1, mods: KeyModifiers::NONE };
            with_cx(|cx| {
                ed.handle_mouse(&m, Rect::default(), cx);
                let up = Mouse { kind: MouseEventKind::Up(MouseButton::Left), ..m };
                ed.handle_mouse(&up, Rect::default(), cx);
            });
        };
        // (a) one pin.
        place(&mut ed, 4, 8, 3);
        let screen = draw(&mut ed);
        let x0 = ed.text_area().x;
        assert_eq!(ed.focused_group().sticky.rows.len(), 1);
        assert!(row_text(&screen, x0, 1).starts_with("impl A {"));
        assert_eq!(screen[(x0, 1)].bg, theme.sticky_scroll.bg.unwrap());
        assert_eq!(screen[(x0 - 5, 1)].symbol(), "1");
        assert_eq!(ed.focused_group().caret_cell.unwrap().1, 2);
        // (b) two pins; the caret row stays uncovered and the text area whole.
        place(&mut ed, 5, 8, 3);
        let screen = draw(&mut ed);
        assert_eq!(ed.focused_group().sticky.rows.len(), 2);
        assert!(row_text(&screen, x0, 1).starts_with("impl A {"));
        assert!(row_text(&screen, x0, 2).starts_with("    fn b() {"));
        assert_eq!(ed.focused_group().caret_cell.unwrap().1, 3);
        assert_eq!(ed.text_area().height, 9);
        // (c) a click below the pins lands on the char under it (line 6).
        press(&mut ed, x0 + 8, 4);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (6, 8));
        draw(&mut ed);
        // (d) a click on a pin goes to the definition's name.
        place(&mut ed, 5, 8, 3);
        draw(&mut ed);
        press(&mut ed, x0 + 4, 2);
        assert_eq!(ed.active_buffer().unwrap().cursor_line_col(), (1, 7));
        let screen = draw(&mut ed);
        assert_eq!(ed.active_buffer().unwrap().view.top(), Row::line(1));
        assert!(ed.focused_group().sticky.rows.is_empty());
        // Indent guides replace the first blanks of an unpinned row.
        assert!(row_text(&screen, x0, 1).contains("  fn b() {"));
        assert_ne!(screen[(x0, 1)].bg, theme.sticky_scroll.bg.unwrap());
        // (e) off again.
        ed.apply_config(&Config::default());
        place(&mut ed, 5, 8, 3);
        let screen = draw(&mut ed);
        assert!(ed.focused_group().sticky.rows.is_empty());
        assert!(row_text(&screen, x0, 1).contains("x();"));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn sticky_scroll_shares_the_pane_with_the_find_bar_and_breadcrumbs() {
        let c = Config::parse("[editor]\nsticky_scroll = true\nbreadcrumbs = true\nscrolloff = 0\n").unwrap();
        let mut ed = Editor::new(&c);
        let theme = Theme::default();
        let src = "impl A {\n    fn b() {\n        x();\n        x();\n        x();\n        x();\n        x();\n    }\n}\n";
        ed.open_text(PathBuf::from("/tmp/sticky_all.rs"), src, false, &theme);
        let b = ed.active_buffer_mut().unwrap();
        let p = b.rope().line_to_char(5) + 8;
        b.view.set_sel(Selection::point(p));
        b.view.set_top(Row::line(3));
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Find, cx);
        });
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        let screen = term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 11), true, &theme)).unwrap().buffer.clone();
        let g = ed.focused_group();
        let (find, text, crumbs) = (g.find_area, ed.text_area(), g.crumbs_area);
        assert_eq!((find.y, find.height), (1, 1));
        assert_eq!(text.y, 2);
        assert_eq!(crumbs.y, text.bottom());
        assert_eq!(crumbs.y, 11);
        let rows: Vec<Rect> = g.sticky.rows.iter().map(|(r, _)| *r).collect();
        assert_eq!(rows, [Rect::new(0, 2, 40, 1), Rect::new(0, 3, 40, 1)]);
        let x0 = text.x;
        assert!(row_text(&screen, x0, 2).starts_with("impl A {"));
        assert!(row_text(&screen, x0, 3).starts_with("    fn b() {"));
        assert_eq!(screen[(x0, 2)].bg, theme.sticky_scroll.bg.unwrap());
        // The find bar is untouched and the crumbs row keeps its background.
        assert!(!row_text(&screen, x0, 1).starts_with("impl A {"));
        assert_eq!(screen[(x0 + 1, 11)].bg, theme.breadcrumbs.bg.unwrap());
        assert_eq!(ed.focused_group().caret_cell.unwrap().1, 4);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn sticky_scroll_pin_follows_the_horizontal_scroll() {
        let c = Config::parse("[editor]\nsticky_scroll = true\nscrolloff = 0\n").unwrap();
        let mut ed = Editor::new(&c);
        let theme = Theme::default();
        let src = "impl Alpha {\n    fn b() {\n        x();\n        x();\n        x();\n        x();\n    }\n}\n";
        ed.open_text(PathBuf::from("/tmp/sticky_hscroll.rs"), src, false, &theme);
        let b = ed.active_buffer_mut().unwrap();
        let p = b.rope().line_to_char(4) + 10;
        b.view.set_sel(Selection::point(p));
        b.view.set_top(Row::line(2));
        b.view.scroll_col = 3;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        let screen = term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 9), true, &theme)).unwrap().buffer.clone();
        assert_eq!(ed.active_buffer().unwrap().view.scroll_col, 3);
        let x0 = ed.text_area().x;
        assert_eq!(ed.focused_group().sticky.rows.len(), 2);
        assert!(row_text(&screen, x0, 1).starts_with("l Alpha {"));
        assert!(row_text(&screen, x0, 2).starts_with(" fn b() {"));
        assert_eq!(screen[(x0, 1)].bg, theme.sticky_scroll.bg.unwrap());
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn sticky_scroll_pins_the_first_row_of_a_wrapped_header() {
        let c = Config::parse("[editor]\nsoft_wrap = true\nsoft_wrap_files = []\nsticky_scroll = true\nscrolloff = 0\n").unwrap();
        let mut ed = Editor::new(&c);
        let theme = Theme::default();
        let src = "fn alpha(first: i32, second: i32, third: i32) {\n    x();\n    x();\n    x();\n    x();\n    x();\n}\n";
        ed.open_text(PathBuf::from("/tmp/sticky_wrap.rs"), src, false, &theme);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 10)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 30, 1), Rect::new(0, 1, 30, 9), true, &theme)).unwrap().buffer.clone()
        };
        draw(&mut ed);
        assert!(ed.active_buffer().unwrap().rows().text_segs(0) >= 2);
        let set = |ed: &mut Editor| {
            let b = ed.active_buffer_mut().unwrap();
            let p = b.rope().line_to_char(4) + 4;
            b.view.set_sel(Selection::point(p));
            b.view.set_top(Row { line: 0, seg: 1 });
        };
        set(&mut ed);
        let screen = draw(&mut ed);
        let x0 = ed.text_area().x;
        assert_eq!(ed.focused_group().sticky.rows.len(), 1);
        assert!(row_text_to(&screen, x0, 1, 30).starts_with("fn alpha("));
        assert_eq!(screen[(x0, 1)].bg, theme.sticky_scroll.bg.unwrap());
        let row2: Vec<String> = (0..2).map(|k| row_text_to(&screen, x0, 2 + k, 30)).collect();
        // Same top with the key off: row 2 and the one after are unchanged.
        let mut off = Config::parse("[editor]\nsoft_wrap = true\nsoft_wrap_files = []\nscrolloff = 0\n").unwrap();
        off.editor.sticky_scroll = false;
        ed.apply_config(&off);
        set(&mut ed);
        let screen = draw(&mut ed);
        assert!(ed.focused_group().sticky.rows.is_empty());
        let plain: Vec<String> = (0..2).map(|k| row_text_to(&screen, x0, 2 + k, 30)).collect();
        assert_eq!(row2, plain);
    }

    #[cfg(feature = "lang-rust")]
    fn row_text_to(screen: &ratatui::buffer::Buffer, x0: u16, y: u16, w: u16) -> String {
        (x0..w).map(|x| screen[(x, y)].symbol()).collect()
    }

    fn editor_with(name: &str, text: &str) -> Editor {
        let mut ed = Editor::new(&Config::default());
        ed.open_text(PathBuf::from(format!("/tmp/{name}")), text, false, &Theme::default());
        ed
    }

    // Catches: render not calling frame_parse first (a reader then full-parses), the flag never set, or a hidden buffer setting it.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn render_leaves_a_cut_parse_pending_and_flags_it() {
        use crate::editor::undo::{Change, TxKind};
        let theme = Theme::default();
        let text: String = (0..2000).map(|k| format!("fn f{k}() {{\n    let x = {k};\n}}\n")).collect();
        let mut ed = editor_with("a.rs", &text);
        ed.breadcrumbs = true;
        ed.sticky_scroll = true;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 39), true, &theme)).unwrap();
        };
        draw(&mut ed);
        assert!(!ed.take_parse_pending(), "the first parse runs to the end");
        let i = 0;
        ed.buffers[i].syntax.as_mut().unwrap().set_frame_budget(std::time::Duration::ZERO);
        ed.buffers[i].apply(vec![Change::replace(0, "", "fn g() {\n}\n{")], Selection::point(0), TxKind::Other);
        draw(&mut ed);
        assert!(ed.buffers[i].syntax.as_ref().unwrap().parse_pending(), "precondition: the edit cut the parse");
        assert!(ed.take_parse_pending());
        assert!(!ed.take_parse_pending());
        ed.open_text(PathBuf::from("/tmp/b.rs"), "fn h() {}\n", false, &theme);
        draw(&mut ed);
        assert!(ed.buffers[i].syntax.as_ref().unwrap().parse_pending(), "the hidden buffer is still pending");
        assert!(!ed.take_parse_pending(), "a hidden buffer sets nothing");
    }

    // Key check of the budgeted parse (yman 656): a 10k-change transaction and an edit while pending, drawn through
    // `render`, settle to what a one-shot parse of the same text gives, in every reader.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn budgeted_render_settles_to_the_one_shot_result() {
        use crate::editor::buffer::LineEnding;
        use crate::editor::undo::{Change, TxKind};
        let theme = Theme::default();
        let setup = |text: &str| {
            let mut ed = editor_with("a.rs", text);
            ed.breadcrumbs = true;
            ed.sticky_scroll = true;
            ed
        };
        let draw = |ed: &mut Editor| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
            term.draw(|f| ed.render(f, Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 39), true, &theme)).unwrap();
        };
        let pending = |ed: &Editor| ed.buffers[0].syntax.as_ref().unwrap().parse_pending();
        let mut ed = setup(&super::buffer::timing_text().0);
        draw(&mut ed);
        assert!(!ed.take_parse_pending(), "the first parse runs to the end");
        ed.buffers[0].syntax.as_mut().unwrap().set_frame_budget(std::time::Duration::ZERO);
        let version = ed.buffers[0].version();
        ed.buffers[0].convert_line_endings(LineEnding::CrLf);
        draw(&mut ed);
        assert!(ed.take_parse_pending(), "the render left the parse pending and flagged the loop");
        assert!(pending(&ed), "the render made only a bounded step");
        ed.buffers[0].apply(vec![Change::replace(0, "", "fn g() {\n}\n{")], Selection::point(0), TxKind::Other);
        draw(&mut ed);
        assert!(pending(&ed), "precondition: the edit cut the parse");
        assert!(ed.take_parse_pending());
        assert_ne!(ed.buffers[0].version(), version);
        draw(&mut ed);
        assert!(pending(&ed), "precondition: the first resumed draw is one more bounded step");
        // The zero budget made the preconditions; settling runs at the real frame budget.
        ed.buffers[0].syntax.as_mut().unwrap().set_frame_budget(super::syntax::FRAME_PARSE_BUDGET);
        let mut draws = 0;
        loop {
            draw(&mut ed);
            draws += 1;
            assert!(draws < 100_000, "the parse never settled");
            if !ed.take_parse_pending() {
                break;
            }
            // A reader of the compared window caches from the old tree while pending; completion must drop it.
            let rope = ed.buffers[0].rope().clone();
            let s = ed.buffers[0].syntax.as_mut().unwrap();
            s.highlights(&rope, 0, 40);
            s.bracket_depths(&rope, 0, 40);
        }
        assert!(!pending(&ed));
        assert!(draws > 1, "settling must cross at least one pending frame at FRAME_PARSE_BUDGET");
        let text = ed.buffers[0].text();
        let mut fresh = setup(&text);
        draw(&mut fresh);
        assert!(!fresh.take_parse_pending());
        assert_eq!(fresh.buffers[0].text(), text, "precondition: the fresh buffer holds the same text");
        let symbols = |ed: &mut Editor| {
            let b = &mut ed.buffers[0];
            let rope = b.rope().clone();
            let v = b.version();
            b.scopes.symbols(b.syntax.as_mut(), &rope, v).iter().map(|s| (s.name.to_string(), s.line)).collect::<Vec<_>>()
        };
        let expected_symbols = symbols(&mut fresh);
        let expected_folds = fresh.buffers[0].fold_candidates(0..40);
        assert!(expected_symbols.iter().any(|(n, _)| n == "g"), "precondition: the edit added g");
        let fresh_rope = fresh.buffers[0].rope().clone();
        assert!(expected_folds.iter().any(|f| matches!(f.lines(&fresh_rope), Some((0, _)))), "precondition: fn g adds a fold at line 0");
        assert_eq!(symbols(&mut ed), expected_symbols);
        assert_eq!(ed.buffers[0].fold_candidates(0..40), expected_folds);
        let (re, rf) = (ed.buffers[0].rope().clone(), fresh.buffers[0].rope().clone());
        let (a, b) = (ed.buffers[0].syntax.as_mut().unwrap(), fresh.buffers[0].syntax.as_mut().unwrap());
        assert_eq!(a.highlights(&re, 0, 40).spans, b.highlights(&rf, 0, 40).spans);
        assert_eq!(a.bracket_depths(&re, 0, 40), b.bracket_depths(&rf, 0, 40));
        assert_eq!(a.tree().unwrap().root_node().to_sexp(), b.tree().unwrap().root_node().to_sexp());
    }

    // Sticky colours read from a pending parse's old tree are not kept (yman 679): once the parse settles the pinned
    // rows carry the colours of a fresh render of the same text.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn sticky_colours_after_a_pending_parse_match_a_fresh_render() {
        use crate::editor::undo::{Change, TxKind};
        let theme = Theme::default();
        let text: String =
            (0..1000).map(|k| format!("impl S{k} {{\n    fn f{k}() {{\n{}    }}\n}}\n", "        x();\n".repeat(10))).collect();
        let setup = |text: &str| {
            let c = Config::parse("[editor]\nsticky_scroll = true\nscrolloff = 0\n").unwrap();
            let mut ed = Editor::new(&c);
            ed.open_text(PathBuf::from("/tmp/sticky.rs"), text, false, &theme);
            ed
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 39), true, &theme)).unwrap().buffer.clone()
        };
        let place = |ed: &mut Editor| {
            let b = ed.active_buffer_mut().unwrap();
            let p = b.rope().line_to_char(14 * 500 + 9) + 8;
            b.view.set_sel(Selection::point(p));
            b.view.set_top(Row::line(14 * 500 + 3));
        };
        let mut ed = setup(&text);
        place(&mut ed);
        draw(&mut ed);
        assert_eq!(ed.focused_group().sticky.rows.len(), 2, "precondition: impl and fn are pinned");
        ed.buffers[0].syntax.as_mut().unwrap().set_frame_budget(std::time::Duration::ZERO);
        let at = ed.buffers[0].rope().line_to_char(14 * 500 + 1) + "    fn f500(".len();
        ed.buffers[0].apply(vec![Change::replace(at, "", "x: u8")], Selection::point(at), TxKind::Other);
        place(&mut ed);
        let pending_screen = draw(&mut ed);
        assert!(ed.buffers[0].syntax.as_ref().unwrap().parse_pending(), "precondition: the edit cut the parse");
        assert_eq!(ed.focused_group().sticky.rows.len(), 2);
        let pending_fn_row = ed.focused_group().sticky.rows[1].0;
        let mut n = 0;
        let mut settled = None;
        while ed.take_parse_pending() {
            n += 1;
            assert!(n < 100_000, "the parse never settled");
            // The last draw of the loop is the one that cleared the pending flag.
            settled = Some(draw(&mut ed));
        }
        let settled = settled.expect("at least one pending draw");
        assert!(!ed.buffers[0].syntax.as_ref().unwrap().parse_pending());
        let mut fresh = setup(&ed.buffers[0].text());
        place(&mut fresh);
        let expected = draw(&mut fresh);
        let rows: Vec<Rect> = ed.focused_group().sticky.rows.iter().map(|(r, _)| *r).collect();
        assert_eq!(rows.len(), 2);
        let x0 = ed.text_area().x;
        let cells = |s: &ratatui::buffer::Buffer, r: Rect| -> Vec<(String, ratatui::style::Style)> {
            (x0..r.right()).map(|x| (s[(x, r.y)].symbol().to_string(), s[(x, r.y)].style())).collect()
        };
        let fn_row = rows[1];
        let (pending_cells, expected_cells) = (cells(&pending_screen, pending_fn_row), cells(&expected, fn_row));
        let text_of = |c: &[(String, ratatui::style::Style)]| c.iter().map(|(s, _)| s.clone()).collect::<String>();
        assert_eq!(text_of(&pending_cells), text_of(&expected_cells), "precondition: the pending header shows the new text");
        assert_ne!(
            pending_cells.iter().map(|c| c.1).collect::<Vec<_>>(),
            expected_cells.iter().map(|c| c.1).collect::<Vec<_>>(),
            "precondition: the old tree colours the edited header differently"
        );
        for r in rows {
            assert_eq!(cells(&settled, r), cells(&expected, r), "pinned row {}", r.y);
        }
    }

    // Key check of the scope cache (yman 678): a Replace All drawn through `render` with breadcrumbs and sticky on
    // keeps the last settled symbols and walks no tree while the parse is pending, then walks once and matches a
    // fresh editor.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn scopes_after_a_pending_replace_all_match_a_fresh_parse() {
        let theme = Theme::default();
        let text: String =
            (0..1000).map(|k| format!("impl S{k} {{\n    fn f{k}() {{\n{}    }}\n}}\n", "        x();\n".repeat(10))).collect();
        let setup = |text: &str| {
            let c = Config::parse("[editor]\nsticky_scroll = true\nscrolloff = 0\n").unwrap();
            let mut ed = Editor::new(&c);
            ed.breadcrumbs = true;
            ed.open_text(PathBuf::from("/tmp/scopes.rs"), text, false, &theme);
            ed
        };
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 39), true, &theme)).unwrap().buffer.clone()
        };
        let place = |ed: &mut Editor| {
            let b = ed.active_buffer_mut().unwrap();
            let p = b.rope().line_to_char(14 * 500 + 9) + 8;
            b.view.set_sel(Selection::point(p));
            b.view.set_top(Row::line(14 * 500 + 3));
        };
        let symbols = |ed: &mut Editor| {
            let b = &mut ed.buffers[0];
            let rope = b.rope().clone();
            let v = b.version();
            b.scopes
                .symbols(b.syntax.as_mut(), &rope, v)
                .iter()
                .map(|s| (s.name.to_string(), s.start_line, s.end_line, s.line, s.col))
                .collect::<Vec<_>>()
        };
        let mut ed = setup(&text);
        place(&mut ed);
        draw(&mut ed);
        assert_eq!(ed.focused_group().sticky.rows.len(), 2, "precondition: impl and fn are pinned");
        let before = symbols(&mut ed);
        let n0 = ed.buffers[0].scopes.extracts;
        ed.buffers[0].syntax.as_mut().unwrap().set_frame_budget(std::time::Duration::ZERO);
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            let s = ed.active_buffer_mut().unwrap().view.search.as_mut().unwrap();
            s.query.set_text("fn f");
            s.replace.set_text("fn renamed_f");
            ed.handle_action(&EditorAction::ReplaceAll, cx);
        });
        ed.active_buffer_mut().unwrap().view.search = None;
        place(&mut ed);
        draw(&mut ed);
        assert!(ed.buffers[0].syntax.as_ref().unwrap().parse_pending(), "precondition: the edit cut the parse");
        let mut pending_draws = 0;
        let mut settled = None;
        while ed.take_parse_pending() {
            pending_draws += 1;
            assert!(pending_draws < 100_000, "the parse never settled");
            let got = symbols(&mut ed);
            assert_eq!(ed.buffers[0].scopes.extracts, n0, "no tree walk while pending");
            assert_eq!(got, before, "while pending the last settled symbols stay");
            settled = Some(draw(&mut ed));
        }
        assert!(pending_draws >= 1);
        // The last draw of the loop is the one that cleared the pending flag: it must already show the new scopes.
        let settled = settled.unwrap();
        assert!(!ed.buffers[0].syntax.as_ref().unwrap().parse_pending());
        assert_eq!(ed.buffers[0].scopes.extracts, n0 + 1, "one walk per edit, in the draw that settled the parse");
        let after = symbols(&mut ed);
        assert_ne!(after, before, "precondition: the names changed");
        let mut fresh = setup(&ed.buffers[0].text());
        place(&mut fresh);
        let expected = draw(&mut fresh);
        assert_eq!(after, symbols(&mut fresh));
        let rows: Vec<Rect> = ed.focused_group().sticky.rows.iter().map(|(r, _)| *r).collect();
        assert_eq!(rows.len(), 2);
        let x0 = ed.text_area().x;
        let cells = |s: &ratatui::buffer::Buffer, r: Rect| -> Vec<(String, ratatui::style::Style)> {
            (x0..r.right()).map(|x| (s[(x, r.y)].symbol().to_string(), s[(x, r.y)].style())).collect()
        };
        let crumbs = ed.focused_group().crumbs_area;
        for r in rows.iter().copied().chain(std::iter::once(crumbs)) {
            assert_eq!(cells(&settled, r), cells(&expected, r), "row {}", r.y);
        }
        let text_of = |r: Rect| cells(&settled, r).into_iter().map(|(s, _)| s).collect::<String>();
        assert!(text_of(rows[1]).contains("renamed_f500"), "{}", text_of(rows[1]));
        assert!(text_of(crumbs).contains("renamed_f500"), "{}", text_of(crumbs));
    }

    #[test]
    fn insert_toggles_overwrite_for_every_buffer() {
        let mut ed = editor_with("a.txt", "abc\n");
        assert!(!ed.overwrite());
        act(&mut ed, EditorAction::ToggleOverwrite);
        assert!(ed.overwrite());
        act(&mut ed, EditorAction::InsertChar('X'));
        assert_eq!(ed.buffers[0].text(), "Xbc\n");
        act(&mut ed, EditorAction::InsertText("YZ".into()));
        assert_eq!(ed.buffers[0].text(), "XYZbc\n");
        act(&mut ed, EditorAction::InsertNewline);
        assert_eq!(ed.buffers[0].text(), "XYZ\nbc\n");
        ed.open_text(PathBuf::from("/tmp/b.txt"), "def\n", false, &Theme::default());
        assert!(ed.overwrite());
        act(&mut ed, EditorAction::ToggleOverwrite);
        assert!(!ed.overwrite());
        let i = ed.buffers.len() - 1;
        act(&mut ed, EditorAction::InsertChar('Q'));
        assert!(ed.buffers[i].text().contains('Q') && ed.buffers[i].text().len() == 5, "{:?}", ed.buffers[i].text());
    }

    #[test]
    fn sort_lines_action_dispatches() {
        let mut ed = editor_with("sort.txt", "b\na\n");
        act(&mut ed, EditorAction::SortLines);
        assert_eq!(ed.buffers[0].text(), "a\nb\n");
    }

    #[test]
    fn increment_and_decrement_actions_dispatch() {
        let mut ed = editor_with("a.txt", "v = 7\n");
        act(&mut ed, EditorAction::IncrementNumber);
        assert_eq!(ed.buffers[0].text(), "v = 8\n");
        act(&mut ed, EditorAction::DecrementNumber);
        act(&mut ed, EditorAction::DecrementNumber);
        assert_eq!(ed.buffers[0].text(), "v = 6\n");
    }

    #[test]
    fn no_number_toasts() {
        let mut ed = editor_with("a.txt", "abc\n");
        let toasts = with_cx(|cx| {
            ed.handle_action(&EditorAction::IncrementNumber, cx);
        });
        assert_eq!(toasts, ["No number at the caret"]);
        assert_eq!(ed.buffers[0].text(), "abc\n");
    }

    #[test]
    fn number_keys_are_bound_in_the_editor() {
        use crate::actions::Action;
        use crate::config::keymap::{default_keymap, parse_chord};
        let km = default_keymap();
        let inc = parse_chord("ctrl-alt-a").unwrap();
        let dec = parse_chord("ctrl-alt-x").unwrap();
        let editor = km.table("editor").unwrap();
        assert_eq!(editor.bindings.get(&inc), Some(&Action::Editor(EditorAction::IncrementNumber)));
        assert_eq!(editor.bindings.get(&dec), Some(&Action::Editor(EditorAction::DecrementNumber)));
        let git = km.table("git").unwrap();
        assert_ne!(git.bindings.get(&inc), Some(&Action::Editor(EditorAction::IncrementNumber)));
        assert!(git.bindings.contains_key(&inc));
    }

    #[test]
    fn status_reports_a_virtual_column() {
        let mut ed = editor_with("s.log", "abcdefgh\nab\n");
        ed.buffers[0].view.set_sel(Selection::virtual_point(11, 6));
        assert_eq!(ed.status_position().as_deref(), Some("Ln 2, Col 7"));
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn find_bar_leaves_the_action_it_ran_for_the_recorder() {
        let mut ed = editor_with("a.txt", "foo bar foo");
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Find, cx);
            assert!(ed.handle_find_key(key(KeyCode::Char('f'), KeyModifiers::NONE), cx));
            assert_eq!(ed.take_find_action(), None);
            assert!(ed.handle_find_key(key(KeyCode::Enter, KeyModifiers::NONE), cx));
            assert_eq!(ed.take_find_action(), Some(EditorAction::FindNext));
            assert_eq!(ed.take_find_action(), None);
        });
    }

    #[test]
    fn find_bar_typing_selects_and_steps_with_wrap() {
        let mut ed = editor_with("a.txt", "foo bar foo baz foo");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::Find, cx);
            assert!(ed.find_focused());
            for c in "foo".chars() {
                assert!(ed.handle_find_key(key(KeyCode::Char(c), KeyModifiers::NONE), cx));
            }
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 0..3);
            assert!(ed.handle_find_key(key(KeyCode::Enter, KeyModifiers::NONE), cx));
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 8..11);
            assert!(ed.handle_find_key(key(KeyCode::Enter, KeyModifiers::SHIFT), cx));
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 0..3);
            // Shift+Enter from the first match wraps to the last.
            assert!(ed.handle_find_key(key(KeyCode::Enter, KeyModifiers::SHIFT), cx));
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 16..19);
            // Ctrl+S is not consumed by the bar.
            assert!(!ed.handle_find_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), cx));
            // Alt+C toggles case sensitivity.
            assert!(ed.handle_find_key(key(KeyCode::Char('c'), KeyModifiers::ALT), cx));
            assert!(ed.active_buffer().unwrap().view.search.as_ref().unwrap().case_sensitive);
            // Esc closes the bar and leaves the match selected.
            assert!(ed.handle_find_key(key(KeyCode::Esc, KeyModifiers::NONE), cx));
            assert!(ed.active_buffer().unwrap().view.search.is_none());
            assert!(!ed.find_focused());
            // F3 with the bar closed reuses the last query.
            ed.handle_action(&EditorAction::FindNext, cx);
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 0..3);
            assert!(ed.active_buffer().unwrap().view.search.is_none());
        });
        assert_eq!(notes.iter().filter(|n| *n == "Search wrapped").count(), 2);
    }

    #[test]
    fn find_bar_preserve_case_replace() {
        let alt = |c| key(KeyCode::Char(c), KeyModifiers::ALT);
        let typ = |ed: &mut Editor, cx: &mut Ctx, text: &str| {
            for c in text.chars() {
                assert!(ed.handle_find_key(key(KeyCode::Char(c), KeyModifiers::NONE), cx));
            }
        };
        let text = |ed: &Editor| ed.active_buffer().unwrap().rope().to_string();
        let mut ed = editor_with("a.txt", "foo Foo FOO foo_bar");
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            typ(&mut ed, cx, "foo");
            assert!(ed.handle_find_key(key(KeyCode::Tab, KeyModifiers::NONE), cx));
            typ(&mut ed, cx, "bar");
            assert!(ed.handle_find_key(alt('p'), cx));
            assert!(ed.active_buffer().unwrap().view.search.as_ref().unwrap().preserve_case);
            ed.handle_action(&EditorAction::ReplaceAll, cx);
            assert_eq!(text(&ed), "bar Bar BAR bar_bar");
            ed.handle_action(&EditorAction::Undo, cx);
            assert_eq!(text(&ed), "foo Foo FOO foo_bar", "one transaction");
        });
        // Regex with a group reference: preserve case is off in effect.
        let mut ed = editor_with("a.txt", "foo FOO");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            assert!(ed.handle_find_key(alt('x'), cx));
            typ(&mut ed, cx, "(f)oo");
            assert!(ed.handle_find_key(key(KeyCode::Tab, KeyModifiers::NONE), cx));
            typ(&mut ed, cx, "${1}x");
            assert!(ed.handle_find_key(alt('p'), cx));
            ed.handle_action(&EditorAction::ReplaceAll, cx);
            assert_eq!(text(&ed), "fx Fx");
        });
        let warn = "Preserve case is off while a regex replacement uses groups ($1, ${name})";
        assert_eq!(notes.iter().filter(|n| *n == warn).count(), 1);
        // Replace one shapes the selected match only.
        let mut ed = editor_with("a.txt", "foo Foo");
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            typ(&mut ed, cx, "foo");
            assert!(ed.handle_find_key(key(KeyCode::Tab, KeyModifiers::NONE), cx));
            typ(&mut ed, cx, "bar");
            assert!(ed.handle_find_key(alt('p'), cx));
            ed.handle_action(&EditorAction::FindNext, cx);
            assert_eq!(ed.active_buffer().unwrap().view.sel().range(), 4..7);
            ed.handle_action(&EditorAction::ReplaceOne, cx);
            assert_eq!(text(&ed), "foo Bar");
        });
    }

    #[test]
    fn escape_closes_find_then_drops_carets_then_the_selection() {
        let mut ed = editor_with("a.txt", "one two three");
        act(&mut ed, EditorAction::Find);
        let b = ed.active_buffer_mut().unwrap();
        b.view.sels = selection::Selections::new(vec![Selection::point(1), Selection::new(4, 7)], 1);
        act(&mut ed, EditorAction::Escape);
        let b = ed.active_buffer().unwrap();
        assert!(b.view.search.is_none());
        assert_eq!(b.view.sels.len(), 2, "the find bar goes first");
        act(&mut ed, EditorAction::Escape);
        assert_eq!(ed.active_buffer().unwrap().view.sels.as_slice(), [Selection::new(4, 7)], "the primary keeps its selection");
        act(&mut ed, EditorAction::Escape);
        assert_eq!(ed.active_buffer().unwrap().view.sels.as_slice(), [Selection::point(7)]);
    }

    fn clipboard(fx: &[Effect]) -> Option<&str> {
        fx.iter().find_map(|e| if let Effect::Clipboard(t) = e { Some(t.as_str()) } else { None })
    }

    #[test]
    fn paste_turns_a_lone_cr_into_the_line_ending() {
        let mut ed = editor_with("a.txt", "");
        act(&mut ed, EditorAction::InsertText("a\rb\r\nc".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "a\nb\nc");
        let mut ed = editor_with("b.txt", "x\r\n");
        ed.active_buffer_mut().unwrap().view.sels = selection::Selections::new(vec![Selection::point(0)], 0);
        act(&mut ed, EditorAction::InsertText("a\rb".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "a\r\nbx\r\n");
    }

    #[test]
    fn copy_and_paste_at_several_carets() {
        let mut ed = editor_with("a.txt", "a1\nb2\nc3\n");
        let sels = |v: Vec<Selection>| selection::Selections::new(v, 0);
        ed.active_buffer_mut().unwrap().view.sels = sels(vec![Selection::new(1, 2), Selection::new(4, 5), Selection::new(7, 8)]);
        let fx = act(&mut ed, EditorAction::Copy);
        assert_eq!(clipboard(&fx), Some("1\n2\n3"));
        // Back at the line starts: each caret gets its own piece.
        ed.active_buffer_mut().unwrap().view.sels = sels(vec![Selection::point(0), Selection::point(3), Selection::point(6)]);
        act(&mut ed, EditorAction::InsertText("1\n2\n3".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "1a1\n2b2\n3c3\n");
        // Text from elsewhere with one line per caret is split too.
        act(&mut ed, EditorAction::InsertText("x\ny\nz\n".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "1xa1\n2yb2\n3zc3\n");
        // Otherwise all of it goes to every caret.
        act(&mut ed, EditorAction::InsertText("-".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "1x-a1\n2y-b2\n3z-c3\n");
        // Cut with empty carets takes their lines, once each.
        ed.active_buffer_mut().unwrap().view.sels = sels(vec![Selection::point(0), Selection::point(1), Selection::point(13)]);
        let fx = act(&mut ed, EditorAction::Cut);
        assert_eq!(clipboard(&fx), Some("1x-a1\n3z-c3\n"));
        assert_eq!(ed.active_buffer().unwrap().text(), "2y-b2\n");
    }

    #[test]
    fn carets_render_as_cells_and_alt_click_adds_and_removes() {
        let mut ed = editor_with("a.txt", "abc\nde\nxyz\n");
        ed.active_buffer_mut().unwrap().view.sels =
            selection::Selections::new(vec![Selection::new(0, 2), Selection::point(6), Selection::point(9)], 2);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 6)).unwrap();
        let theme = Theme::default();
        let mut draw = |ed: &mut Editor, focused: bool| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 5), focused, &theme)).unwrap().buffer.clone()
        };
        let screen = draw(&mut ed, true);
        let x0 = ed.text_area().x;
        let reversed = |x: u16, y: u16| screen[(x, y)].modifier.contains(ratatui::style::Modifier::REVERSED);
        assert_eq!(screen[(x0, 1)].bg, theme.selection_bg, "the selection");
        assert_eq!(screen[(x0 + 1, 1)].bg, theme.selection_bg);
        assert!(reversed(x0 + 2, 1), "the selection's head");
        assert!(reversed(x0 + 2, 2), "a caret at the line end: the cell after the text");
        assert!(!reversed(x0 + 2, 3), "the primary is the terminal cursor");
        assert_eq!(ed.focused_group().caret_cell, Some((x0 + 2, 3)));
        assert_eq!(ed.status_position().as_deref(), Some("Ln 3, Col 3 (3 carets, 2 chars)"));
        // Without focus every caret of a multi-caret view is a cell.
        let screen = draw(&mut ed, false);
        assert!(screen[(x0 + 2, 3)].modifier.contains(ratatui::style::Modifier::REVERSED));
        // Alt+click on a caret removes it, elsewhere adds one (the primary).
        let alt_click = |ed: &mut Editor, x: u16, y: u16| {
            let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x, y, clicks: 1, mods: KeyModifiers::ALT };
            with_cx(|cx| {
                ed.handle_mouse(&m, Rect::default(), cx);
                let up = Mouse { kind: MouseEventKind::Up(MouseButton::Left), ..m };
                ed.handle_mouse(&up, Rect::default(), cx);
            });
        };
        alt_click(&mut ed, x0 + 2, 2);
        assert_eq!(ed.active_buffer().unwrap().view.sels.heads().collect::<Vec<_>>(), [2, 9]);
        alt_click(&mut ed, x0, 2);
        let sels = &ed.active_buffer().unwrap().view.sels;
        assert_eq!((sels.heads().collect::<Vec<_>>(), sels.primary()), (vec![2, 4, 9], Selection::point(4)));
        // A plain click goes back to one caret.
        let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x: x0, y: 1, clicks: 1, mods: KeyModifiers::NONE };
        with_cx(|cx| {
            ed.handle_mouse(&m, Rect::default(), cx);
        });
        assert_eq!(ed.active_buffer().unwrap().view.sels.as_slice(), [Selection::point(0)]);
    }

    /// Send mouse events with `mods` to `ed`: a press at the first cell,
    /// motion over the others, a release at the last.
    fn mouse_path(ed: &mut Editor, mods: KeyModifiers, cells: &[(u16, u16)]) {
        let ev = |kind, (x, y): (u16, u16)| Mouse { kind, x, y, clicks: 1, mods };
        with_cx(|cx| {
            ed.handle_mouse(&ev(MouseEventKind::Down(MouseButton::Left), cells[0]), Rect::default(), cx);
            for &c in &cells[1..] {
                ed.handle_mouse(&ev(MouseEventKind::Drag(MouseButton::Left), c), Rect::default(), cx);
            }
            ed.handle_mouse(&ev(MouseEventKind::Up(MouseButton::Left), cells[cells.len() - 1]), Rect::default(), cx);
        });
    }

    fn sel_texts(ed: &Editor) -> Vec<String> {
        let b = ed.active_buffer().unwrap();
        b.view.sels.iter().map(|s| b.rope().slice(s.range()).to_string()).collect()
    }

    /// A drawn editor of `text` in a 40x8 terminal; returns the text area origin.
    fn drawn(text: &str) -> (Editor, u16, u16) {
        let mut ed = editor_with("a.cfg", text);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        let ta = ed.text_area();
        (ed, ta.x, ta.y)
    }

    #[test]
    fn drag_past_the_edges_scrolls_sideways() {
        let (mut ed, x0, y0) = drawn(&"x".repeat(200));
        let ta = ed.text_area();
        let right = ta.right() - 1;
        let drag = |ed: &mut Editor, x: u16| {
            let m = Mouse { kind: MouseEventKind::Drag(MouseButton::Left), x, y: y0, clicks: 1, mods: KeyModifiers::NONE };
            with_cx(|cx| {
                ed.handle_mouse(&m, Rect::default(), cx);
            });
        };
        let press = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x: x0 + 2, y: y0, clicks: 1, mods: KeyModifiers::NONE };
        with_cx(|cx| {
            ed.handle_mouse(&press, Rect::default(), cx);
        });
        for _ in 0..5 {
            drag(&mut ed, right);
        }
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.view.scroll_col, 5);
        assert_eq!(b.view.sels.primary().head, 5 + (ta.width as usize - 1));
        for _ in 0..3 {
            drag(&mut ed, x0 - 1);
        }
        let b = ed.active_buffer().unwrap();
        assert_eq!((b.view.scroll_col, b.view.sels.primary().head), (2, 2));
    }

    #[test]
    fn drag_at_the_edge_does_not_scroll_a_line_that_fits() {
        let (mut ed, x0, y0) = drawn("short\n");
        let right = ed.text_area().right() - 1;
        mouse_path(&mut ed, KeyModifiers::NONE, &[(x0, y0), (right, y0), (right, y0)]);
        assert_eq!(ed.active_buffer().unwrap().view.scroll_col, 0);
    }

    #[test]
    fn alt_drag_makes_a_column_block_and_alt_click_still_adds_carets() {
        let mut ed = editor_with("a.cfg", "\tab日本語x\n\tab日本語x\nab\n\tab日本語x\n");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        let (x0, y0) = (ed.text_area().x, ed.text_area().y);
        // Cells to columns and back: from col 5 (b) on the first line to
        // col 7 (the right half of 日) on the last, through the short line.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 5, y0), (x0 + 6, y0 + 2), (x0 + 7, y0 + 3)]);
        assert_eq!(sel_texts(&ed), ["b日", "b日", "", "b日"]);
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.view.sels.primary_index(), 3);
        assert_eq!(b.view.block, Some(view_state::Block { anchor: (0, 5), head: (3, 7) }));
        // Each caret head maps back to the cell its line was cut at.
        let heads: Vec<usize> = b.view.sels.heads().map(|h| view::visual_col(b.rope(), h, 4)).collect();
        assert_eq!(heads, [8, 8, 2, 8]);
        // A plain Alt+drag replaces the carets, right to left past the line
        // ends.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 30, y0 + 1), (x0 + 12, y0)]);
        assert_eq!(sel_texts(&ed), ["x", "x"]);
        assert!(ed.active_buffer().unwrap().view.sels.iter().all(|s| s.head < s.anchor));
        // Typing goes to every line, one undo step.
        act(&mut ed, EditorAction::InsertChar('Q'));
        assert_eq!(ed.active_buffer().unwrap().text(), "\tab日本語Q\n\tab日本語Q\nab\n\tab日本語x\n");
        act(&mut ed, EditorAction::Undo);
        assert_eq!(sel_texts(&ed), ["x", "x"]);
        // Alt+click without moving keeps adding a caret.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0, y0 + 2)]);
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 3);
        // A motion report on the pressed cell is not a drag either.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 1, y0 + 3), (x0 + 1, y0 + 3)]);
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 4);
    }

    #[test]
    fn alt_shift_drag_adds_a_block_to_existing_carets() {
        let mut ed = editor_with("a.cfg", "one\ntwo\nthree\nfour\nfive\n");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        let (x0, y0) = (ed.text_area().x, ed.text_area().y);
        // A second caret on line 0, then a block over lines 2-3.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 1, y0)]);
        mouse_path(&mut ed, KeyModifiers::ALT | KeyModifiers::SHIFT, &[(x0, y0 + 2), (x0 + 2, y0 + 3)]);
        assert_eq!(sel_texts(&ed), ["", "", "th", "fo"], "the carets on line 0 stay");
        assert_eq!(ed.active_buffer().unwrap().view.sels.heads().take(2).collect::<Vec<_>>(), [0, 1]);
        // Without Shift the block replaces the carets.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0, y0 + 1), (x0 + 2, y0 + 2)]);
        assert_eq!(sel_texts(&ed), ["tw", "th"]);
    }

    /// A drawn editor of the column-block text; returns the text area origin.
    fn drawn_block_text() -> (Editor, u16, u16) {
        let mut ed = editor_with("a.cfg", "\tab日本語x\n\tab日本語x\nab\n\tab日本語x\n");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        let (x0, y0) = (ed.text_area().x, ed.text_area().y);
        (ed, x0, y0)
    }

    #[test]
    fn alt_shift_drag_right_to_left_past_line_ends_adds_to_plain_carets() {
        let (mut ed, x0, y0) = drawn_block_text();
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 5, y0), (x0 + 6, y0 + 2), (x0 + 7, y0 + 3)]);
        act(&mut ed, EditorAction::InsertChar('Q'));
        act(&mut ed, EditorAction::Undo);
        assert_eq!(ed.active_buffer().unwrap().view.block, None);
        assert_eq!(sel_texts(&ed), ["b日", "b日", "", "b日"]);
        mouse_path(&mut ed, KeyModifiers::ALT | KeyModifiers::SHIFT, &[(x0 + 30, y0 + 1), (x0 + 12, y0)]);
        assert_eq!(sel_texts(&ed), ["b日", "x", "b日", "x", "", "b日"]);
    }

    #[test]
    fn alt_shift_drag_right_to_left_past_line_ends_after_a_click() {
        let (mut ed, x0, y0) = drawn_block_text();
        mouse_path(&mut ed, KeyModifiers::NONE, &[(x0 + 1, y0 + 2)]);
        mouse_path(&mut ed, KeyModifiers::ALT | KeyModifiers::SHIFT, &[(x0 + 30, y0 + 1), (x0 + 12, y0)]);
        assert_eq!(sel_texts(&ed), ["x", "x", ""]);
        assert_eq!(ed.active_buffer().unwrap().view.sels.heads().collect::<Vec<_>>(), [6, 14, 17]);
    }

    #[test]
    fn moving_resets_add_next_occurrence() {
        let mut ed = editor_with("a.cfg", "foo foo_x foo\n");
        act(&mut ed, EditorAction::Move(Motion::Right, false));
        act(&mut ed, EditorAction::AddNextOccurrence);
        act(&mut ed, EditorAction::AddNextOccurrence);
        let v = &ed.active_buffer().unwrap().view;
        assert!(v.occ_whole_word && !v.occ_stack.is_empty());
        act(&mut ed, EditorAction::Move(Motion::Right, false));
        let v = &ed.active_buffer().unwrap().view;
        assert!(!v.occ_whole_word && v.occ_stack.is_empty());
    }

    #[test]
    fn column_mode_keys_drag_and_status() {
        let mut ed = editor_with("a.cfg", "one\ntwo\nx\nfour\n");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        let (x0, y0) = (ed.text_area().x, ed.text_area().y);
        act(&mut ed, EditorAction::Move(Motion::Right, false));
        act(&mut ed, EditorAction::ToggleColumnMode);
        assert_eq!(ed.status_position().as_deref(), Some("Ln 1, Col 2 Column"));
        for _ in 0..3 {
            act(&mut ed, EditorAction::Move(Motion::Down, true));
        }
        assert_eq!(ed.status_position().as_deref(), Some("Ln 4, Col 2 (4 carets) Column"));
        act(&mut ed, EditorAction::Move(Motion::LineEnd, true));
        assert_eq!(sel_texts(&ed), ["ne", "wo", "", "our"]);
        act(&mut ed, EditorAction::Move(Motion::Left, true));
        act(&mut ed, EditorAction::Move(Motion::Left, true));
        act(&mut ed, EditorAction::Move(Motion::Left, true));
        act(&mut ed, EditorAction::InsertText("_".into()));
        assert_eq!(ed.active_buffer().unwrap().text(), "o_ne\nt_wo\nx_\nf_our\n");
        // A plain drag is a block; Shift+click moves its corner.
        mouse_path(&mut ed, KeyModifiers::NONE, &[(x0, y0), (x0 + 2, y0 + 1)]);
        assert_eq!(sel_texts(&ed), ["o_", "t_"]);
        mouse_path(&mut ed, KeyModifiers::SHIFT, &[(x0 + 3, y0 + 3)]);
        assert_eq!(sel_texts(&ed), ["o_n", "t_w", "x_", "f_o"]);
        // Off again: Shift+Down extends the selection as usual.
        act(&mut ed, EditorAction::ToggleColumnMode);
        act(&mut ed, EditorAction::Escape);
        act(&mut ed, EditorAction::Escape);
        act(&mut ed, EditorAction::Move(Motion::Down, true));
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 1);
        assert_eq!(ed.status_position().as_deref(), Some("Ln 5, Col 1 (3 chars)"));
    }

    const VIRT_TEXT: &str = "abcdefgh\nab\nabcdefgh\n";

    fn head_virt(ed: &Editor) -> (usize, Option<usize>) {
        let s = ed.active_buffer().unwrap().view.sel();
        (s.head, s.virt.head)
    }

    #[test]
    fn alt_click_past_a_line_end_adds_a_virtual_caret() {
        let (mut ed, x0, y0) = drawn(VIRT_TEXT);
        let click = |ed: &mut Editor| mouse_path(ed, KeyModifiers::ALT, &[(x0 + 6, y0 + 1)]);
        click(&mut ed);
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 2);
        assert_eq!(head_virt(&ed), (11, Some(6)));
        assert_eq!(ed.status_position().as_deref(), Some("Ln 2, Col 7 (2 carets)"));
        act(&mut ed, EditorAction::InsertChar('X'));
        assert_eq!(ed.active_buffer().unwrap().text(), "Xabcdefgh\nab    X\nabcdefgh\n");
        act(&mut ed, EditorAction::Undo);
        assert_eq!(ed.active_buffer().unwrap().text(), VIRT_TEXT);
        assert_eq!(head_virt(&ed), (11, Some(6)));
        click(&mut ed);
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 1);
        click(&mut ed);
        act(&mut ed, EditorAction::DeleteWordBack);
        assert_eq!(ed.active_buffer().unwrap().text(), VIRT_TEXT);
        assert_eq!(head_virt(&ed), (11, None));
    }

    #[test]
    fn alt_click_past_a_hinted_line_end_keeps_text_columns() {
        let (mut ed, x0, y0) = drawn(VIRT_TEXT);
        let hint = inlay::Inlay::new(11, ": u", false, false, false).unwrap();
        ed.active_buffer_mut().unwrap().inlays.set(vec![hint], 0, 0..3);
        let theme = Theme::default();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 7), true, &theme)).unwrap();
        // "ab" and the 3-cell hint end at screen column 5; column 8 is 3 cells past.
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 8, y0 + 1)]);
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 2);
        assert_eq!(head_virt(&ed), (11, Some(5)), "a text column (2 + 3), not the screen column");
        act(&mut ed, EditorAction::InsertChar('X'));
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.text(), "Xabcdefgh\nab   X\nabcdefgh\n");
        assert_eq!(b.inlays.all()[0].at, 16, "the hint stays at the line end, after the first X and the padding");
    }

    #[test]
    fn column_mode_ignores_hints() {
        let (mut ed, _, _) = drawn("abcdefgh\nabcdefgh\n");
        ed.active_buffer_mut().unwrap().inlays.set(vec![inlay::Inlay::new(2, "<hint>", false, false, false).unwrap()], 0, 0..2);
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(4));
        act(&mut ed, EditorAction::ToggleColumnMode);
        act(&mut ed, EditorAction::Move(Motion::Down, true));
        assert_eq!(ed.active_buffer().unwrap().view.sels.heads().collect::<Vec<_>>(), [4, 13]);
    }

    #[test]
    fn column_mode_click_and_arrows_use_virtual_space() {
        let (mut ed, x0, y0) = drawn(VIRT_TEXT);
        act(&mut ed, EditorAction::ToggleColumnMode);
        mouse_path(&mut ed, KeyModifiers::NONE, &[(x0 + 6, y0 + 1)]);
        let status = |ed: &Editor| ed.status_position().unwrap();
        assert_eq!(status(&ed), "Ln 2, Col 7 Column");
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), 1);
        let mv = |ed: &mut Editor, m| {
            act(ed, EditorAction::Move(m, false));
        };
        mv(&mut ed, Motion::Right);
        assert_eq!(status(&ed), "Ln 2, Col 8 Column");
        for _ in 0..5 {
            mv(&mut ed, Motion::Left);
        }
        assert_eq!(status(&ed), "Ln 2, Col 3 Column");
        assert_eq!(head_virt(&ed), (11, None));
        mv(&mut ed, Motion::Left);
        assert_eq!(status(&ed), "Ln 2, Col 2 Column");
        mv(&mut ed, Motion::Right);
        mv(&mut ed, Motion::Right);
        assert_eq!(status(&ed), "Ln 2, Col 4 Column");
        assert_eq!(head_virt(&ed), (11, Some(3)));
        mv(&mut ed, Motion::Up);
        assert_eq!(status(&ed), "Ln 1, Col 4 Column");
        assert_eq!(head_virt(&ed), (3, None));
        mv(&mut ed, Motion::Down);
        assert_eq!(status(&ed), "Ln 2, Col 4 Column");
        assert_eq!(head_virt(&ed), (11, Some(3)));
        mv(&mut ed, Motion::Down);
        assert_eq!(status(&ed), "Ln 3, Col 4 Column");
        assert_eq!(head_virt(&ed), (15, None));
        mv(&mut ed, Motion::Up);
        act(&mut ed, EditorAction::InsertChar('Y'));
        assert_eq!(ed.active_buffer().unwrap().text(), "abcdefgh\nab Y\nabcdefgh\n");
    }

    #[test]
    fn up_down_from_a_virtual_caret_outside_column_mode() {
        let (mut ed, x0, y0) = drawn(VIRT_TEXT);
        mouse_path(&mut ed, KeyModifiers::ALT, &[(x0 + 6, y0 + 1)]);
        act(&mut ed, EditorAction::Escape);
        assert_eq!(head_virt(&ed), (11, Some(6)));
        act(&mut ed, EditorAction::Move(Motion::Down, false));
        assert_eq!(head_virt(&ed), (18, None));
        act(&mut ed, EditorAction::Move(Motion::Up, false));
        assert_eq!(head_virt(&ed), (11, None));
    }

    #[test]
    fn replace_all_at_the_match_cap_says_so() {
        let mut ed = editor_with("a.txt", &"a".repeat(100_001));
        let effects = crate::ctx::with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            let s = ed.active_buffer_mut().unwrap().view.search.as_mut().unwrap();
            s.query.set_text("a");
            s.replace.set_text("b");
            ed.handle_action(&EditorAction::ReplaceAll, cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text().matches('a').count(), 1);
        let msg = "Replaced the first 100000 occurrences; run Replace All again for the rest";
        assert!(effects.iter().any(|e| matches!(e, Effect::Notify(Level::Warn, t) if t == msg)), "{effects:?}");
    }

    #[test]
    fn replace_all_is_one_undo_step() {
        let mut ed = editor_with("a.txt", "foo foo foo");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            let b = ed.active_buffer_mut().unwrap();
            let s = b.view.search.as_mut().unwrap();
            s.query.set_text("foo");
            s.replace.set_text("quux");
            let before = b.undo.len();
            ed.handle_action(&EditorAction::ReplaceAll, cx);
            let b = ed.active_buffer_mut().unwrap();
            assert_eq!(b.text(), "quux quux quux");
            assert_eq!(b.undo.len(), before + 1);
            assert!(b.undo());
            assert_eq!(b.text(), "foo foo foo");
        });
        assert!(notes.contains(&"Replaced 3 occurrences".to_string()));
    }

    /// Prints the main-thread cost of Replace All ("arg" to "argument", 10 000
    /// matches, search included) and of its undo, 40 000 semantic tokens. Run
    /// in release:
    /// `cargo test --release --lib replace_all_10k_timing -- --ignored --nocapture`.
    #[cfg(feature = "lang-rust")]
    #[test]
    #[ignore]
    fn replace_all_10k_timing() {
        use std::time::Instant;
        let (text, tokens) = super::buffer::timing_text();
        let original: Vec<_> = tokens.iter().map(|(r, _)| r.clone()).collect();
        let (mut applies, mut reparses, mut undos) = (Vec::new(), Vec::new(), Vec::new());
        // Per run: (total, scope walk) of the first, longest and last frame; longest pending total; count.
        let (mut firsts, mut longests, mut lasts) = (Vec::new(), Vec::new(), Vec::new());
        let (mut pendings, mut counts) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            let mut ed = editor_with("a.rs", &text);
            {
                let b = ed.active_buffer_mut().unwrap();
                b.semantic.set(tokens.clone());
                let rope = b.rope().clone();
                b.syntax.as_mut().expect("rust syntax").reparse(&rope);
                assert!(b.syntax.as_ref().unwrap().tree().is_some());
            }
            let mut times = (0.0, 0.0, 0.0);
            let notes = with_cx(|cx| {
                ed.handle_action(&EditorAction::Replace, cx);
                let b = ed.active_buffer_mut().unwrap();
                let s = b.view.search.as_mut().unwrap();
                s.query.set_text("arg");
                s.replace.set_text("argument");
                let before = b.undo.len();
                let t = Instant::now();
                ed.handle_action(&EditorAction::ReplaceAll, cx);
                times.0 = t.elapsed().as_secs_f64() * 1000.0;
                let b = ed.active_buffer_mut().unwrap();
                assert_eq!(b.text().matches("argument").count(), 10_000);
                assert_eq!(b.undo.len(), before + 1);
                assert_eq!(b.semantic.in_range(0..usize::MAX).count(), 40_000);
                let (r, kind) = b.semantic.in_range(0..usize::MAX).find(|(_, k)| *k == "parameter").unwrap();
                assert_eq!(b.rope().slice(r).to_string(), "argument");
                assert_eq!(kind, "parameter");
                let rope_now = b.rope().clone();
                let t = Instant::now();
                b.syntax.as_mut().unwrap().reparse(&rope_now);
                times.1 = t.elapsed().as_secs_f64() * 1000.0;
                let t = Instant::now();
                assert!(b.undo());
                times.2 = t.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(b.text(), text);
                let after: Vec<_> = b.semantic.in_range(0..usize::MAX).map(|(r, _)| r).collect();
                assert_eq!(after, original);
                // The whole editor frame after the same edit: budgeted parse, then every reader the draw runs.
                ed.handle_action(&EditorAction::ReplaceAll, cx);
            });
            assert!(notes.contains(&"Replaced 10000 occurrences".to_string()), "{notes:?}");
            applies.push(times.0);
            reparses.push(times.1);
            undos.push(times.2);
            ed.active_buffer_mut().unwrap().syntax.as_mut().unwrap().set_frame_budget(super::syntax::FRAME_PARSE_BUDGET);
            ed.breadcrumbs = true;
            ed.sticky_scroll = true;
            let theme = Theme::default();
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 50)).unwrap();
            let mut frames = Vec::new();
            loop {
                let walk_before = ed.buffers[0].scopes.extract_time;
                let t = Instant::now();
                term.draw(|f| ed.render(f, Rect::new(0, 0, 120, 1), Rect::new(0, 1, 120, 49), true, &theme)).unwrap();
                let total = t.elapsed().as_secs_f64() * 1000.0;
                let walk = (ed.buffers[0].scopes.extract_time - walk_before).as_secs_f64() * 1000.0;
                frames.push((total, walk));
                if !ed.take_parse_pending() {
                    break;
                }
            }
            firsts.push(frames[0]);
            longests.push(frames.iter().cloned().fold((0.0, 0.0), |m, x| if x.0 > m.0 { x } else { m }));
            lasts.push(*frames.last().unwrap());
            if frames.len() > 2 {
                pendings.push(frames[1..frames.len() - 1].iter().cloned().fold((0.0, 0.0), |m, x| if x.0 > m.0 { x } else { m }));
            }
            counts.push(frames.len() as f64);
        }
        let median = |v: &mut Vec<f64>| {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v[v.len() / 2]
        };
        let trio = |v: &Vec<(f64, f64)>| {
            (
                median(&mut v.iter().map(|p| p.0).collect()),
                median(&mut v.iter().map(|p| p.1).collect()),
                median(&mut v.iter().map(|p| p.0 - p.1).collect()),
            )
        };
        let (a, r, u) = (median(&mut applies), median(&mut reparses), median(&mut undos));
        let (f, l, c) = (trio(&firsts), trio(&longests), trio(&lasts));
        let n = median(&mut counts);
        let p = if pendings.is_empty() {
            "none".to_string()
        } else {
            let (t, w, rest) = trio(&pendings);
            format!("{t:.2} ({w:.2}, rest {rest:.2})")
        };
        eprintln!(
            "replace all, 10k matches, 40000 tokens: apply {a:.2} ms, reparse {r:.2} ms, undo {u:.2} ms (median of 5); frame total (scope walk, rest): first {:.2} ({:.2}, {:.2}), longest {:.2} ({:.2}, {:.2}), completion {:.2} ({:.2}, {:.2}), largest pending {p}, frames {n}",
            f.0, f.1, f.2, l.0, l.1, l.2, c.0, c.1, c.2
        );
    }

    #[test]
    fn replace_on_a_read_only_tab_says_so() {
        let mut ed = editor_with("a.txt", "foo foo");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            let b = ed.active_buffer_mut().unwrap();
            let s = b.view.search.as_mut().unwrap();
            s.query.set_text("foo");
            s.replace.set_text("bar");
            ed.active_buffer_mut().unwrap().read_only = true;
            ed.handle_action(&EditorAction::ReplaceAll, cx);
            ed.handle_action(&EditorAction::ReplaceOne, cx);
            let b = ed.active_buffer_mut().unwrap();
            assert_eq!(b.text(), "foo foo");
        });
        assert!(!notes.iter().any(|n| n.starts_with("Replaced")), "no Replaced toast on a read-only tab: {notes:?}");
        assert_eq!(
            notes.iter().filter(|n| n.as_str() == "Replace needs a writable editor").count(),
            2,
            "both Replace and Replace All say why: {notes:?}"
        );
    }

    #[test]
    fn replace_one_with_regex_groups_moves_to_next() {
        let mut ed = editor_with("a.txt", "a1 a2 b3");
        with_cx(|cx| {
            ed.handle_action(&EditorAction::Replace, cx);
            let b = ed.active_buffer_mut().unwrap();
            let s = b.view.search.as_mut().unwrap();
            s.regex = true;
            s.query.set_text(r"\ba(\d)");
            s.replace.set_text("<$1>");
            s.field = Field::Replace;
            refresh_search(b);
            assert_eq!(b.view.sel().range(), 0..2);
            assert!(ed.handle_find_key(key(KeyCode::Enter, KeyModifiers::NONE), cx));
            let b = ed.active_buffer().unwrap();
            assert_eq!(b.text(), "<1> a2 b3");
            assert_eq!(b.view.sel().range(), 4..6);
        });
    }

    #[test]
    fn large_file_opens_without_syntax() {
        let big = "let x = 1;\n".repeat(5_000_000 / 11 + 1);
        let ed = editor_with("big.rs", &big);
        assert!(ed.active_buffer().unwrap().syntax.is_none());
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn small_rust_file_gets_syntax_and_comment_toggle() {
        let mut ed = editor_with("small.rs", "fn main() {}\n");
        assert!(ed.active_buffer().unwrap().syntax.is_some());
        with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleComment, cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "// fn main() {}\n");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn enter_in_braces_and_closer_dedent() {
        let mut ed = editor_with("a.rs", "fn f() {\n    let s = \"{\";\n");
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(8));
        with_cx(|cx| {
            // Auto-close types `{}` and Enter splits it over three lines.
            ed.handle_action(&EditorAction::InsertNewline, cx);
            ed.handle_action(&EditorAction::InsertText("if x ".into()), cx);
            ed.handle_action(&EditorAction::InsertChar('{'), cx);
            ed.handle_action(&EditorAction::InsertNewline, cx);
        });
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.text(), "fn f() {\n    if x {\n        \n    }\n    let s = \"{\";\n");
        assert_eq!(b.cursor_line_col(), (2, 8));
        // `}` on a blank line dedents to the opener's line; the `{` in the
        // string literal is skipped.
        let mut ed = editor_with("a.rs", "fn f() {\n    let s = \"{\";\n    ");
        let end = ed.active_buffer().unwrap().len_chars();
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(end));
        with_cx(|cx| {
            ed.handle_action(&EditorAction::InsertChar('}'), cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "fn f() {\n    let s = \"{\";\n}");
        // Typing `}` at an existing closer steps over it, line unchanged.
        let mut ed = editor_with("a.rs", "fn f() {\n    }");
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(13));
        with_cx(|cx| {
            ed.handle_action(&EditorAction::InsertChar('}'), cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "fn f() {\n    }");
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 14);
    }

    #[cfg(feature = "lang-css")]
    #[test]
    fn css_ctrl_slash_falls_back_to_block_comment() {
        let mut ed = editor_with("a.css", "a {\n    color: red;\n}\n");
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(10));
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleComment, cx);
        });
        assert!(notes.is_empty(), "{notes:?}");
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.text(), "a {\n    /* color: red; */\n}\n");
        assert_eq!(b.view.sel().head, 13, "caret stays on the same character");
        with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleComment, cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "a {\n    color: red;\n}\n");
        // A selection over two lines becomes one block from the first indent.
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::new(2, 10));
        with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleComment, cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "/* a {\n    color: red; */\n}\n");
        assert!(ed.active_buffer_mut().unwrap().undo());
        assert_eq!(ed.active_buffer().unwrap().text(), "a {\n    color: red;\n}\n", "one undo step");
    }

    #[test]
    fn block_comment_without_delimiters_notifies() {
        let mut ed = editor_with("a.txt", "plain");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleBlockComment, cx);
        });
        assert_eq!(notes, vec!["No block comment for this file type".to_string()]);
        assert_eq!(ed.active_buffer().unwrap().text(), "plain");
    }

    #[cfg(feature = "lang-python")]
    #[test]
    fn python_colon_indents() {
        let mut ed = editor_with("a.py", "def f():");
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(8));
        with_cx(|cx| {
            ed.handle_action(&EditorAction::InsertNewline, cx);
        });
        assert_eq!(ed.active_buffer().unwrap().text(), "def f():\n    ");
    }

    #[test]
    fn save_conflict_reload_takes_the_disk_text_undoably() {
        let dir = std::env::temp_dir().join(format!("jetl-test-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "a\n").unwrap();
        std::fs::write(&b, "b\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(a.clone(), "a\n", false, &Theme::default());
        ed.open_text(b.clone(), "b\n", false, &Theme::default());
        ed.buffers[0].insert("mine ", TxKind::Typing);
        ed.buffers[1].insert("mine ", TxKind::Typing);
        std::fs::write(&a, "theirs a\n").unwrap();
        std::fs::write(&b, "theirs b\n").unwrap();
        bump_mtime(&a);
        bump_mtime(&b);
        let notes = with_cx(|cx| {
            assert!(!ed.save_all(cx));
            let dialogs: Vec<_> = cx.effects.iter().filter(|e| matches!(e, Effect::Dialog(_))).collect();
            assert_eq!(dialogs.len(), 1, "one dialog; the other conflict only warns");
            ed.reload_from_disk(ed.buffers[0].id, cx);
        });
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(ed.buffers[0].text(), "theirs a\n");
        assert!(!ed.buffers[0].dirty());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "theirs b\n");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].text(), "mine a\n");
        // A file deleted meanwhile is recreated without asking.
        std::fs::remove_file(&b).unwrap();
        with_cx(|cx| assert!(ed.save(1, cx)));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "mine b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_config_changes_defaults_not_views() {
        let mut ed = editor_with("a.rs", "fn main() {}\n");
        ed.open_text(PathBuf::from("/tmp/n.md"), "notes\n", false, &Theme::default());
        assert!(!ed.buffers[0].view.wrap.on && ed.buffers[1].view.wrap.on);
        let config = Config::parse("[editor]\nsoft_wrap = true\nsoft_wrap_files = []\nscrolloff = 9\n").unwrap();
        ed.apply_config(&config);
        assert!(!ed.buffers[0].view.wrap.on, "an open tab keeps its wrap");
        assert!(ed.buffers[1].view.wrap.on);
        assert!(ed.soft_wrap_for(Some(Path::new("b.rs"))));
        assert_eq!(ed.scrolloff, 9);
        ed.apply_config(&Config::parse("[editor]\nsoft_wrap_files = []\n").unwrap());
        assert!(!ed.soft_wrap_for(Some(Path::new("c.md"))));
        assert!(ed.buffers[1].view.wrap.on);
    }

    #[test]
    fn turning_idle_autosave_on_waits() {
        let mut ed = editor_with("a.txt", "one\n");
        ed.buffers[0].insert("x", TxKind::Typing);
        // The edit was made long ago, while autosave was off.
        ed.last_edit = Instant::now() - Duration::from_secs(60);
        ed.buffers[0].autosave_seen = ed.buffers[0].version();
        let now = Instant::now();
        assert!(!ed.autosave_due(now));
        ed.apply_config(&Config::parse("[editor]\nautosave = \"idle\"\n").unwrap());
        let now = Instant::now();
        assert!(!ed.autosave_due(now), "no save at once");
        assert!(ed.autosave_due(now + Duration::from_secs(2)));
    }

    #[test]
    fn idle_autosave_waits_for_the_pause() {
        let t0 = Instant::now();
        let idle = Duration::from_millis(1500);
        let at = |ms| t0 + Duration::from_millis(ms);
        assert!(!idle_autosave_due(Autosave::Idle, t0, at(1499), idle, true));
        assert!(idle_autosave_due(Autosave::Idle, t0, at(1500), idle, true));
        assert!(!idle_autosave_due(Autosave::Idle, t0, at(5000), idle, false), "nothing to save");
        assert!(!idle_autosave_due(Autosave::Off, t0, at(5000), idle, true));
        assert!(!idle_autosave_due(Autosave::Focus, t0, at(5000), idle, true));
        // A clock that appears to run backwards is not a pause.
        assert!(!idle_autosave_due(Autosave::Idle, at(10), t0, idle, true));
    }

    #[test]
    fn autosave_is_quiet_and_holds_back_on_conflict_and_failure() {
        let dir = std::env::temp_dir().join(format!("jetl-test-autosave-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "one\n", false, &Theme::default());
        let t = TestCtx::at(&dir);
        let mut cx = t.cx();

        ed.buffers[0].insert("x", TxKind::Typing);
        ed.autosave(&mut cx);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xone\n");
        assert!(!ed.buffers[0].dirty());
        // The text written goes to local history as an autosave.
        assert!(matches!(
            cx.effects.as_slice(),
            [
                Effect::History(Request::Capture(Capture { path: p, text: CaptureText::Text(t), kind: Kind::Autosave, .. })),
                Effect::FileSaved { quiet: true, .. }
            ] if *p == path && t == "xone\n"
        ));

        // Changed on disk under unsaved edits: warn once, keep the disk text.
        std::fs::write(&path, "theirs\n").unwrap();
        bump_mtime(&path);
        cx.effects.clear();
        ed.buffers[0].insert("y", TxKind::Typing);
        ed.autosave(&mut cx);
        ed.autosave(&mut cx);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        assert_eq!(cx.effects.iter().filter(|e| matches!(e, Effect::Notify(Level::Warn, _))).count(), 1);
        assert!(!ed.buffers[0].autosave_candidate());
        // An explicit save asks; Overwrite writes and lifts the hold.
        cx.effects.clear();
        assert!(!ed.save(0, &mut cx));
        let id = ed.buffers[0].id;
        assert!(matches!(cx.effects.as_slice(), [Effect::Dialog(d)] if d.id == DialogId::OverwriteExternal(id)));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "theirs\n");
        assert!(ed.overwrite_file(id, &mut cx));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xyone\n");
        assert!(!ed.buffers[0].autosave_conflict);

        // A failed write waits for the next edit.
        let _ = std::fs::remove_dir_all(&dir);
        ed.buffers[0].insert("z", TxKind::Typing);
        assert!(ed.buffers[0].autosave_candidate());
        ed.buffers[0].disk_mtime = None;
        ed.autosave(&mut cx);
        assert!(ed.buffers[0].dirty());
        assert!(!ed.buffers[0].autosave_candidate());
        ed.buffers[0].insert("w", TxKind::Typing);
        assert!(ed.buffers[0].autosave_candidate());

        // Untitled buffers are never candidates.
        let mut untitled = Buffer::from_text(9, None, "", false);
        untitled.insert("q", TxKind::Typing);
        assert!(!untitled.autosave_candidate());
    }

    #[test]
    fn discard_captures_ignore_history_seen_and_filter_by_id() {
        let mut ed = editor_with("a.txt", "one\n");
        let theme = Theme::default();
        ed.open_text(PathBuf::from("/tmp/b.txt"), "two\n", false, &theme);
        ed.open_text(PathBuf::from("/tmp/c.txt"), "clean\n", false, &theme);
        ed.buffers[0].insert("x", TxKind::Typing);
        ed.buffers[1].insert("y", TxKind::Typing);
        let mut untitled = Buffer::from_text(99, None, "", false);
        untitled.insert("q", TxKind::Typing);
        ed.buffers.push(untitled);
        // Already taken by the timer: still returned.
        assert_eq!(ed.unsaved_captures(50).len(), 2);
        let paths = |c: Vec<Capture>| -> Vec<(PathBuf, String)> {
            c.into_iter()
                .map(|c| match c {
                    Capture { path, text: CaptureText::Rope(r), kind: Kind::BeforeGit, detail: Some(d) }
                        if d == crate::history::DISCARD_DETAIL =>
                    {
                        (path, r.to_string())
                    }
                    other => panic!("unexpected {other:?}"),
                })
                .collect()
        };
        let all = paths(ed.discard_captures(None, 50));
        assert_eq!(all, [(PathBuf::from("/tmp/a.txt"), "xone\n".to_string()), (PathBuf::from("/tmp/b.txt"), "ytwo\n".to_string())]);
        let only_b = ed.buffers[1].id;
        assert_eq!(paths(ed.discard_captures(Some(&[only_b]), 50)), [(PathBuf::from("/tmp/b.txt"), "ytwo\n".to_string())]);
        assert!(ed.discard_captures(None, 3).is_empty(), "over the size cap");
    }

    #[test]
    fn unsaved_captures_take_changed_titled_buffers_once() {
        let mut ed = editor_with("a.txt", "one\n");
        let theme = Theme::default();
        ed.open_text(PathBuf::from("/tmp/b.txt"), "clean\n", false, &theme);
        ed.open_text(PathBuf::from("/tmp/big.txt"), "big\n", false, &theme);
        ed.buffers[2].insert(&"x".repeat(100), TxKind::Typing);
        let mut untitled = Buffer::from_text(99, None, "", false);
        untitled.insert("q", TxKind::Typing);
        ed.buffers.push(untitled);
        ed.buffers[0].insert("x", TxKind::Typing);
        let taken = |ed: &mut Editor| -> Vec<(PathBuf, String)> {
            ed.unsaved_captures(50)
                .into_iter()
                .map(|c| match c {
                    Capture { path, text: CaptureText::Rope(r), kind: Kind::Unsaved, .. } => (path, r.to_string()),
                    other => panic!("unexpected {other:?}"),
                })
                .collect()
        };
        assert_eq!(taken(&mut ed), [(PathBuf::from("/tmp/a.txt"), "xone\n".to_string())]);
        assert!(taken(&mut ed).is_empty(), "nothing changed since");
        // The large one is not retried while unchanged.
        assert_eq!(ed.buffers[2].history_seen, ed.buffers[2].version());
        ed.buffers[0].insert("y", TxKind::Typing);
        assert_eq!(taken(&mut ed), [(PathBuf::from("/tmp/a.txt"), "xyone\n".to_string())]);
        // Undone back to the saved text: clean, nothing to take.
        assert!(ed.buffers[0].undo());
        assert!(!ed.buffers[0].dirty());
        assert!(taken(&mut ed).is_empty());
        // A read-only pane is left out.
        ed.buffers[1].insert("z", TxKind::Typing);
        ed.buffers[1].read_only = true;
        assert!(taken(&mut ed).is_empty());
        ed.buffers[1].read_only = false;
        assert_eq!(taken(&mut ed), [(PathBuf::from("/tmp/b.txt"), "zclean\n".to_string())]);
    }

    fn caret(ed: &Editor) -> (String, usize) {
        let b = ed.active_buffer().unwrap();
        (b.name.clone(), b.cursor_line_col().0)
    }

    #[test]
    fn nav_back_and_forward_over_jumps_and_tabs() {
        let text = "x\n".repeat(100);
        let mut ed = editor_with("a.txt", &text);
        // A short move is not remembered; a far goto line is.
        ed.goto_line(5, 1);
        ed.goto_line(60, 1);
        ed.open_text(PathBuf::from("/tmp/b.txt"), &text, false, &Theme::default());
        assert_eq!(caret(&ed), ("b.txt".into(), 0));
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::NavBack, cx);
            assert_eq!(caret(&ed), ("a.txt".into(), 59));
            ed.handle_action(&EditorAction::NavBack, cx);
            assert_eq!(caret(&ed), ("a.txt".into(), 4));
            ed.handle_action(&EditorAction::NavBack, cx);
            ed.handle_action(&EditorAction::NavForward, cx);
            assert_eq!(caret(&ed), ("a.txt".into(), 59));
            ed.handle_action(&EditorAction::NavForward, cx);
            assert_eq!(caret(&ed), ("b.txt".into(), 0));
        });
        assert_eq!(notes, vec!["No earlier position".to_string()]);
    }

    #[test]
    fn recent_positions_start_at_the_caret() {
        let text = "x\n".repeat(100);
        let mut ed = editor_with("a.txt", &text);
        ed.goto_line(60, 1);
        ed.open_text(PathBuf::from("/tmp/b.txt"), &text, false, &Theme::default());
        let got: Vec<(Option<PathBuf>, usize)> = ed.recent_positions().into_iter().map(|p| (p.path, p.pos)).collect();
        assert_eq!(got[0], (Some(PathBuf::from("/tmp/b.txt")), 0));
        assert_eq!(got[1].1, 118, "a.txt at line 60");
        assert_eq!(got[1].0.as_deref().and_then(Path::file_name), Some(std::ffi::OsStr::new("a.txt")));
    }

    #[test]
    fn nav_back_reopens_a_closed_file_at_its_caret() {
        let text = "x\n".repeat(30);
        let mut ed = editor_with("a.txt", &text);
        ed.goto_line(20, 1);
        ed.open_text(PathBuf::from("/tmp/b.txt"), &text, false, &Theme::default());
        ed.show_slot(0);
        ed.force_close(0);
        assert_eq!(caret(&ed).0, "b.txt");
        let t = TestCtx::new();
        let mut cx = t.cx();
        ed.handle_action(&EditorAction::NavBack, &mut cx);
        assert!(matches!(cx.effects.as_slice(), [Effect::OpenFile(p)] if p == Path::new("/tmp/a.txt")));
        // The app loads the file; it opens at the remembered caret.
        ed.open_text(PathBuf::from("/tmp/a.txt"), &text, false, &t.theme);
        assert_eq!(caret(&ed), ("a.txt".into(), 19));
        ed.handle_action(&EditorAction::NavForward, &mut cx);
        assert_eq!(caret(&ed).0, "b.txt");
    }

    #[test]
    fn bookmarks_dialog_lists_and_jumps() {
        let mut ed = editor_with("a.txt", "one\ntwo\nthree\n");
        ed.goto_line(2, 1);
        with_cx(|cx| {
            ed.handle_action(&EditorAction::ToggleBookmark, cx);
            ed.handle_action(&EditorAction::ShowBookmarks, cx);
            let Some(Effect::Dialog(d)) = cx.effects.pop() else { panic!("no dialog") };
            let crate::ui::dialog::DialogKind::Choice { items, .. } = &d.kind else { panic!() };
            assert_eq!(items, &vec!["◆ a.txt:2 two".to_string()]);
            let DialogId::Bookmarks(t) = d.id else { panic!() };
            ed.goto_line(3, 1);
            ed.goto_bookmark_target(&t[0], cx);
            assert_eq!(caret(&ed).1, 1);
            ed.handle_action(&EditorAction::NavBack, cx);
            assert_eq!(caret(&ed).1, 2);
        });
    }

    #[test]
    fn editorconfig_drives_indent_save_and_new_file_line_ending() {
        let dir = std::env::temp_dir().join(format!("jetl-test-editor-ec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".editorconfig"), "root = true\n[*.c]\nindent_style = tab\ntab_width = 8\ntrim_trailing_whitespace = false\ninsert_final_newline = false\nend_of_line = crlf\n").unwrap();
        let path = dir.join("a.c");
        std::fs::write(&path, "int x;\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "int x;\n", false, &Theme::default());
        assert_eq!(ed.status_indent().as_deref(), Some("Tab"));
        assert_eq!(ed.tab_display(&ed.buffers[0]), 8);
        assert_eq!(ed.buffers[0].line_ending, buffer::LineEnding::Lf, "an existing file keeps its line ending");
        with_cx(|cx| {
            ed.buffers[0].goto_line(1, 0);
            ed.handle_action(&EditorAction::InsertTab, cx);
            ed.buffers[0].insert("y; ", TxKind::Typing);
            ed.buffers[0].goto_line(0, 0);
            assert!(ed.save(0, cx));
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "int x;\n\ty; ", "no trim, no final newline");
        // A file not on disk yet takes the line ending; a 2-space file without
        // settings detects its indent, and the dialog switches it.
        ed.open_text(dir.join("new.c"), "", false, &Theme::default());
        assert_eq!(ed.active_buffer().unwrap().line_ending, buffer::LineEnding::CrLf);
        ed.open_text(dir.join("b.txt"), "a\n  b\n    c\n  d\n    e\n", false, &Theme::default());
        assert_eq!(ed.status_indent().as_deref(), Some("2 spaces"));
        let id = ed.active_buffer().unwrap().id;
        ed.set_indent(id, 0);
        assert_eq!(ed.active_buffer().unwrap().indent, indent::IndentStyle::tabs(4));
        ed.set_indent(id, 3);
        assert_eq!(ed.status_indent().as_deref(), Some("8 spaces"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(feature = "lang-python", feature = "lang-rust"))]
    #[test]
    fn shebang_sets_language_unless_overridden() {
        let mut ed = editor_with("script", "#!/usr/bin/env python3\nprint(1)\n");
        assert_eq!(ed.status_language().as_deref(), Some("python"));
        assert_eq!(ed.buffers[0].syntax.as_ref().map(|s| s.def.name), Some("python"));
        let id = ed.buffers[0].id;
        ed.set_language(id, syntax::language_for_name("rust"), &Theme::default());
        assert_eq!(ed.status_language().as_deref(), Some("rust"), "the language picked by hand wins");
        ed.set_language(id, None, &Theme::default());
        assert_eq!(ed.status_language().as_deref(), Some("Plain text"));
        // Too large for highlighting: the shebang still names the language
        // (line comments toggle with `#`).
        let mut config = Config::default();
        config.editor.max_highlight_bytes = 8;
        let mut ed = Editor::new(&config);
        ed.open_text(PathBuf::from("/tmp/big-script"), "#!/usr/bin/env python3\nprint(1)\n", false, &Theme::default());
        assert!(ed.buffers[0].syntax.is_none());
        assert_eq!(ed.buffers[0].language().and_then(|d| d.line_comment), Some("#"));
    }

    fn names(ed: &Editor) -> Vec<String> {
        ed.check_invariants();
        ed.tab_names()
    }

    /// An editor with tabs `a.txt`, `b.txt`, … opened in that order (the
    /// last one active) under `config`.
    fn editor_tabs(config: &Config, n: usize) -> Editor {
        let mut ed = Editor::new(config);
        for c in ('a'..).take(n) {
            ed.open_text(PathBuf::from(format!("/tmp/{c}.txt")), "x\n", false, &Theme::default());
        }
        ed
    }

    fn act(ed: &mut Editor, a: EditorAction) -> Vec<Effect> {
        crate::ctx::with_cx(|cx| ed.handle_action(&a, cx))
    }

    #[test]
    fn tabs_move_and_pinned_tabs_stay_first() {
        let mut ed = editor_tabs(&Config::default(), 4);
        assert_eq!(names(&ed), ["a.txt", "b.txt", "c.txt", "d.txt"]);
        act(&mut ed, EditorAction::MoveTabLeft);
        act(&mut ed, EditorAction::MoveTabLeft);
        assert_eq!(names(&ed), ["a.txt", "d.txt", "b.txt", "c.txt"]);
        assert_eq!(ed.active_buffer().unwrap().name, "d.txt", "the moved tab stays active");
        // Pinning c moves it to the front; d follows it.
        ed.show_slot(3);
        act(&mut ed, EditorAction::TogglePinTab);
        assert_eq!(names(&ed), ["c.txt", "a.txt", "d.txt", "b.txt"]);
        ed.show_slot(2);
        act(&mut ed, EditorAction::TogglePinTab);
        assert_eq!(names(&ed), ["c.txt", "d.txt", "a.txt", "b.txt"]);
        // Pinned tabs move only among themselves, the others after them.
        act(&mut ed, EditorAction::MoveTabRight);
        assert_eq!(names(&ed), ["c.txt", "d.txt", "a.txt", "b.txt"]);
        act(&mut ed, EditorAction::MoveTabLeft);
        assert_eq!(names(&ed), ["d.txt", "c.txt", "a.txt", "b.txt"]);
        ed.show_slot(2);
        act(&mut ed, EditorAction::MoveTabLeft);
        assert_eq!(names(&ed), ["d.txt", "c.txt", "a.txt", "b.txt"]);
        // A new tab never opens among the pinned ones.
        ed.show_slot(0);
        ed.open_text(PathBuf::from("/tmp/e.txt"), "", false, &Theme::default());
        assert_eq!(names(&ed), ["d.txt", "c.txt", "e.txt", "a.txt", "b.txt"]);
        // Close others keeps the active tab and the pinned ones.
        ed.show_slot(3);
        assert!(act(&mut ed, EditorAction::CloseOtherTabs).is_empty());
        assert_eq!(names(&ed), ["d.txt", "c.txt", "a.txt"]);
        assert_eq!(ed.active_buffer().unwrap().name, "a.txt");
        // Unpinning moves the tab to the start of the others.
        ed.show_slot(0);
        act(&mut ed, EditorAction::TogglePinTab);
        assert_eq!(names(&ed), ["c.txt", "d.txt", "a.txt"]);
        assert!(!ed.focused_group().views[1].pinned && ed.focused_group().views[0].pinned);
        // Close all but pinned, then close all.
        act(&mut ed, EditorAction::CloseUnpinnedTabs);
        assert_eq!(names(&ed), ["c.txt"]);
        act(&mut ed, EditorAction::CloseAllTabs);
        assert!(ed.buffers.is_empty());
    }

    #[test]
    fn close_others_asks_about_unsaved_tabs() {
        let mut ed = editor_tabs(&Config::default(), 3);
        ed.show_slot(1);
        act(&mut ed, EditorAction::InsertText("dirty ".into()));
        ed.show_slot(0);
        let fx = act(&mut ed, EditorAction::CloseOtherTabs);
        let ids = match fx.as_slice() {
            [Effect::Dialog(d)] => match &d.id {
                DialogId::CloseTabsDirty(ids) => ids.clone(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert_eq!(ids, [ed.buffers[1].id, ed.buffers[2].id]);
        assert_eq!(ed.buffers.len(), 3, "nothing closes before the answer");
        ed.force_close_ids(&ids);
        assert_eq!(names(&ed), ["a.txt"]);
    }

    #[test]
    fn tab_drag_moves_once_the_pointer_reaches_the_new_place() {
        let mut ed = editor_tabs(&Config::default(), 3);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 5)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 80, 1), Rect::new(0, 1, 80, 4), true, &Theme::default())).unwrap();
        };
        // Rename b so the tabs differ in width: a (10), bbbbbbbbbb (15), c (10).
        ed.buffers[1].name = "bbbbbbbbbb".into();
        draw(&mut ed);
        let a = ed.buffers[0].id;
        assert_eq!(ed.focused_group().tab_hits.rect_of(1), Some(Rect::new(10, 0, 15, 1)));
        // Over the start of b: a would land at 15..25, so it stays.
        ed.drag_tab(0, a, 12, 0);
        assert_eq!(names(&ed), ["a.txt", "bbbbbbbbbb", "c.txt"]);
        ed.drag_tab(0, a, 16, 0);
        assert_eq!(names(&ed), ["bbbbbbbbbb", "a.txt", "c.txt"]);
        // Stale hit rects are ignored until the next frame.
        ed.drag_tab(0, a, 30, 0);
        assert_eq!(names(&ed), ["bbbbbbbbbb", "a.txt", "c.txt"]);
        draw(&mut ed);
        ed.drag_tab(0, a, 30, 0);
        assert_eq!(names(&ed), ["bbbbbbbbbb", "c.txt", "a.txt"]);
        // Back to the front in one move.
        draw(&mut ed);
        ed.drag_tab(0, a, 1, 0);
        assert_eq!(names(&ed), ["a.txt", "bbbbbbbbbb", "c.txt"]);
        // A pinned tab cannot be dragged past the unpinned ones.
        ed.set_pinned(0, true);
        draw(&mut ed);
        ed.drag_tab(0, a, 30, 0);
        assert_eq!(names(&ed), ["a.txt", "bbbbbbbbbb", "c.txt"]);
    }

    #[test]
    fn tab_limit_closes_the_least_recent_clean_unpinned_tab() {
        let mut config = Config::default();
        config.editor.max_tabs = 3;
        let mut ed = editor_tabs(&config, 3);
        // Recency, oldest first: b, then a (pinned), c (dirty), d.
        ed.show_slot(1);
        ed.show_slot(0);
        act(&mut ed, EditorAction::TogglePinTab);
        ed.show_slot(2);
        act(&mut ed, EditorAction::InsertText("dirty ".into()));
        ed.open_text(PathBuf::from("/tmp/d.txt"), "", false, &Theme::default());
        assert_eq!(ed.enforce_tab_limit(), 1);
        assert_eq!(names(&ed), ["a.txt", "c.txt", "d.txt"]);
        // Only pinned, dirty and active tabs are left: the limit gives way.
        ed.show_slot(2);
        act(&mut ed, EditorAction::InsertText("dirty ".into()));
        ed.open_text(PathBuf::from("/tmp/e.txt"), "", false, &Theme::default());
        assert_eq!(ed.enforce_tab_limit(), 0);
        assert_eq!(names(&ed), ["a.txt", "c.txt", "d.txt", "e.txt"]);
        // No limit by default.
        let mut ed = editor_tabs(&Config::default(), 20);
        assert_eq!((ed.enforce_tab_limit(), ed.buffers.len()), (0, 20));
    }

    #[test]
    fn reloads_hand_the_replaced_text_to_local_history() {
        let dir = std::env::temp_dir().join(format!("jetl-test-editor-reload-sink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "old\n", false, &Theme::default());
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        std::fs::write(&path, "new\n").unwrap();
        let mut sink = Vec::new();
        assert!(ed.reload_clean(&path, "new\n".into(), crate::editor::buffer::file_mtime(&path), &mut sink));
        assert_eq!(ed.buffers[0].text(), "new\n");
        let [Capture { path: p, text: CaptureText::Rope(r), kind: Kind::BeforeReload, .. }] = sink.as_slice() else {
            panic!("one capture: {sink:?}")
        };
        assert_eq!((p, r.to_string()), (&path, "old\n".to_string()));
        // The same text again: nothing replaced, nothing captured.
        sink.clear();
        std::fs::write(&path, "newer\n").unwrap();
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        ed.buffers[0].insert("x", TxKind::Typing);
        assert!(
            !ed.reload_clean(&path, "newer\n".into(), crate::editor::buffer::file_mtime(&path), &mut sink),
            "unsaved edits are not reloaded"
        );
        let (seq, reads) = ed.clean_reload_requests();
        assert_eq!(ed.apply_clean_reloads(seq, read_clean(reads), &mut sink), 0);
        ed.buffers[0].undo();
        let (seq, reads) = ed.clean_reload_requests();
        assert_eq!(ed.apply_clean_reloads(seq, read_clean(reads), &mut sink), 1);
        assert!(matches!(sink.as_slice(), [Capture { text: CaptureText::Rope(r), .. }] if r == "new\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Moves the file's mtime 5 s on, so a stamp comparison sees a change without a sleep.
    fn bump_mtime(p: &Path) {
        let at = crate::editor::buffer::file_mtime(p).unwrap() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(p).unwrap().set_modified(at).unwrap();
    }

    fn mark_preview(ed: &mut Editor, name: &str) -> BufferId {
        let id = ed.buffers.iter().find(|b| b.name == name).unwrap().id;
        ed.set_preview(Some(id));
        id
    }

    #[test]
    fn preview_ends_on_an_edit_even_after_undo() {
        let mut ed = editor_tabs(&Config::default(), 2);
        let id = mark_preview(&mut ed, "b.txt");
        assert_eq!(ed.preview(), Some(id));
        act(&mut ed, EditorAction::InsertChar('x'));
        assert_eq!(ed.preview(), None);
        act(&mut ed, EditorAction::Undo);
        assert!(!ed.active_buffer().unwrap().dirty());
        assert_eq!(ed.preview(), None);
        let id = mark_preview(&mut ed, "a.txt");
        assert_eq!(ed.preview(), Some(id));
        ed.set_preview(Some(9999));
        assert_eq!(ed.preview(), None, "an unknown id replaces the mark");
        let id = mark_preview(&mut ed, "a.txt");
        assert_eq!(ed.preview(), Some(id));
        ed.set_preview(None);
        assert_eq!(ed.preview(), None);
    }

    #[test]
    fn pinning_the_preview_promotes_it() {
        let mut ed = editor_tabs(&Config::default(), 2);
        let id = mark_preview(&mut ed, "b.txt");
        act(&mut ed, EditorAction::TogglePinTab);
        assert_eq!(ed.preview(), None);
        act(&mut ed, EditorAction::TogglePinTab);
        assert_eq!(ed.preview(), None);
        act(&mut ed, EditorAction::TogglePinTab);
        ed.set_preview(Some(id));
        assert_eq!(ed.preview(), None);
    }

    #[test]
    fn closing_the_preview_clears_it() {
        let mut ed = editor_tabs(&Config::default(), 2);
        mark_preview(&mut ed, "b.txt");
        ed.close_under(Path::new("/tmp/b.txt"));
        assert_eq!(ed.preview(), None);
    }

    #[test]
    fn a_clean_reload_keeps_the_preview() {
        let dir = reload_dir("reload-keeps-preview");
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "old\n", false, &Theme::default());
        let id = mark_preview(&mut ed, "a.txt");
        let mut sink = Vec::new();
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        assert!(ed.reload_clean(&path, "new\n".into(), crate::editor::buffer::file_mtime(&path), &mut sink));
        assert_eq!(ed.buffers[0].text(), "new\n");
        assert_eq!(ed.preview(), Some(id));
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        assert!(ed.reload_clean_bytes(&path, b"newer\n".to_vec(), crate::editor::buffer::file_mtime(&path), &mut sink));
        assert_eq!(ed.buffers[0].text(), "newer\n");
        assert_eq!(ed.preview(), Some(id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_during_a_clean_reload_is_reloaded_next() {
        // Mutation caught: a post-read `file_mtime` stat in `replace_with_disk_text` or the
        // reload makes `disk_mtime` equal t3, so the write after the read goes unnoticed.
        use std::time::{Duration, UNIX_EPOCH};
        let dir = reload_dir("reload-write-during");
        let set_mtime = |p: &Path, t| std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        let t2 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let t3 = t2 + Duration::from_secs(5);
        for bytes in [false, true] {
            let p = dir.join(if bytes { "b.txt" } else { "a.txt" });
            std::fs::write(&p, "v1\n").unwrap();
            let mut ed = Editor::new(&Config::default());
            ed.open_text(p.clone(), "v1\n", false, &Theme::default());
            ed.buffers[0].disk_mtime = Some(UNIX_EPOCH);
            // The read sees v2 and takes its stamp first.
            std::fs::write(&p, "v2\n").unwrap();
            set_mtime(&p, t2);
            let read_at = crate::editor::buffer::file_mtime(&p);
            // A write lands after the read, before the reload.
            std::fs::write(&p, "v3\n").unwrap();
            set_mtime(&p, t3);
            let mut sink = Vec::new();
            let done = if bytes {
                ed.reload_clean_bytes(&p, b"v2\n".to_vec(), read_at, &mut sink)
            } else {
                ed.reload_clean(&p, "v2\n".into(), read_at, &mut sink)
            };
            assert!(done, "bytes={bytes}");
            assert_eq!(ed.buffers[0].text(), "v2\n", "bytes={bytes}");
            assert_eq!(ed.buffers[0].disk_mtime, Some(t2), "bytes={bytes}");
            assert!(ed.buffers[0].changed_on_disk(), "bytes={bytes}");
            assert_eq!(ed.on_disk_change(&p), DiskChange::Reload, "bytes={bytes}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_tab_title_is_italic() {
        let mut ed = editor_tabs(&Config::default(), 2);
        let theme = Theme::default();
        mark_preview(&mut ed, "a.txt");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 6)).unwrap();
        let mut draw = |ed: &mut Editor| {
            term.draw(|f| ed.render(f, Rect::new(0, 0, 40, 1), Rect::new(0, 1, 40, 5), true, &theme)).unwrap().buffer.clone()
        };
        let italic = |s: &ratatui::buffer::Buffer, x: u16| s[(x, 0)].modifier.contains(Modifier::ITALIC);
        let screen = draw(&mut ed);
        let wa = "a.txt".len() as u16 + 5;
        assert_eq!(screen[(2, 0)].symbol(), "a");
        assert_eq!(screen[(wa + 2, 0)].symbol(), "b");
        assert!(italic(&screen, 2));
        assert!(!italic(&screen, wa + 2));
        // The `*` and close cells of the preview tab stay upright.
        assert!(!italic(&screen, 1));
        assert!(!italic(&screen, wa - 2));
        ed.set_preview(None);
        let screen = draw(&mut ed);
        assert!(!italic(&screen, 2));
    }

    fn reload_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reload_clean_bytes_takes_invalid_utf8_lossily() {
        let dir = reload_dir("reload-bytes-lossy");
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "old\n", false, &Theme::default());
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        let mut sink = Vec::new();
        assert!(ed.reload_clean_bytes(&path, b"a\xffb\n".to_vec(), crate::editor::buffer::file_mtime(&path), &mut sink));
        let b = &ed.buffers[0];
        assert_eq!(b.text(), "a\u{FFFD}b\n");
        assert!(b.lossy && !b.dirty());
        let [Capture { text: CaptureText::Rope(r), kind: Kind::BeforeReload, .. }] = sink.as_slice() else {
            panic!("one capture: {sink:?}")
        };
        assert_eq!(r.to_string(), "old\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_clean_bytes_clears_lossy_for_valid_utf8() {
        let dir = reload_dir("reload-bytes-valid");
        let path = dir.join("a.txt");
        std::fs::write(&path, "x\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "a\u{FFFD}\n", true, &Theme::default());
        assert!(ed.buffers[0].lossy);
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        assert!(ed.reload_clean_bytes(&path, b"fine\n".to_vec(), crate::editor::buffer::file_mtime(&path), &mut Vec::new()));
        assert_eq!(ed.buffers[0].text(), "fine\n");
        assert!(!ed.buffers[0].lossy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_clean_bytes_takes_file_created_after_open() {
        let dir = reload_dir("reload-bytes-created");
        let path = dir.join("a.txt");
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "", false, &Theme::default());
        assert!(ed.buffers[0].disk_mtime.is_none());
        std::fs::write(&path, "new\n").unwrap();
        assert!(ed.reload_clean_bytes(&path, b"new\n".to_vec(), crate::editor::buffer::file_mtime(&path), &mut Vec::new()));
        assert_eq!(ed.buffers[0].text(), "new\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_reload_eligibility_follows_the_supplied_stamp() {
        // Mutation caught: eligibility through `changed_on_disk()` (a fresh stat) instead of the
        // supplied pre-read stamp: (a) and (c) refuse, (b) accepts.
        use std::time::{Duration, UNIX_EPOCH};
        let dir = reload_dir("reload-eligibility");
        let set_mtime = |p: &Path, t| std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        let t1 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let t2 = t1 + Duration::from_secs(5);
        for bytes in [false, true] {
            let reload = |ed: &mut Editor, p: &Path, text: &str, m| {
                if bytes {
                    ed.reload_clean_bytes(p, text.as_bytes().to_vec(), m, &mut Vec::new())
                } else {
                    ed.reload_clean(p, text.into(), m, &mut Vec::new())
                }
            };
            // (a) The file's stamp equals the tab's, the supplied one differs: reloaded.
            let p = dir.join(format!("a{bytes}.txt"));
            std::fs::write(&p, "old\n").unwrap();
            set_mtime(&p, t1);
            let mut ed = Editor::new(&Config::default());
            ed.open_text(p.clone(), "old\n", false, &Theme::default());
            ed.buffers[0].disk_mtime = Some(t1);
            assert!(reload(&mut ed, &p, "new\n", Some(t2)), "a bytes={bytes}");
            assert_eq!(ed.buffers[0].text(), "new\n", "a bytes={bytes}");
            assert_eq!(ed.buffers[0].disk_mtime, Some(t2), "a bytes={bytes}");
            // (b) The file's stamp differs from the tab's, the supplied one equals it: refused.
            let p = dir.join(format!("b{bytes}.txt"));
            std::fs::write(&p, "old\n").unwrap();
            set_mtime(&p, t2);
            let mut ed = Editor::new(&Config::default());
            ed.open_text(p.clone(), "old\n", false, &Theme::default());
            ed.buffers[0].disk_mtime = Some(t1);
            assert!(!reload(&mut ed, &p, "new\n", Some(t1)), "b bytes={bytes}");
            assert_eq!(ed.buffers[0].text(), "old\n", "b bytes={bytes}");
            // (c) A tab opened on a missing path, the file written since: loaded.
            let p = dir.join(format!("c{bytes}.txt"));
            let mut ed = Editor::new(&Config::default());
            ed.open_text(p.clone(), "", false, &Theme::default());
            assert!(ed.buffers[0].disk_mtime.is_none());
            std::fs::write(&p, "new\n").unwrap();
            let m = crate::editor::buffer::file_mtime(&p);
            assert!(reload(&mut ed, &p, "new\n", m), "c bytes={bytes}");
            assert_eq!(ed.buffers[0].text(), "new\n", "c bytes={bytes}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_clean_bytes_skips_binary() {
        let dir = reload_dir("reload-bytes-binary");
        let path = dir.join("a.bin");
        std::fs::write(&path, "old\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "old\n", false, &Theme::default());
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        let mut sink = Vec::new();
        assert!(!ed.reload_clean_bytes(&path, b"a\0b\n".to_vec(), crate::editor::buffer::file_mtime(&path), &mut sink));
        assert_eq!(ed.buffers[0].text(), "old\n");
        assert!(sink.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_reload_apply_skips_stale_results() {
        let dir = reload_dir("clean-reload-apply");
        let (pa, pb) = (dir.join("a.txt"), dir.join("b.txt"));
        let mut ed = Editor::new(&Config::default());
        for p in [&pa, &pb] {
            std::fs::write(p, "old\n").unwrap();
            ed.open_text(p.clone(), "old\n", false, &Theme::default());
        }
        let rewrite = |new: &str| {
            for p in [&pa, &pb] {
                std::fs::write(p, new).unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
                f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10)).unwrap();
            }
        };
        let mut sink = Vec::new();

        // A file whose mtime equals the tab's is not read.
        let (_, reads) = ed.clean_reload_requests();
        assert_eq!(reads.len(), 2);
        assert!(read_clean(reads).is_empty());

        rewrite("new\n");
        let (old_seq, reads) = ed.clean_reload_requests();
        let old_texts = read_clean(reads);
        assert_eq!(old_texts.len(), 2);
        // Tab A is edited and undone: its version moved, it is clean again.
        ed.buffers[0].insert("x", TxKind::Typing);
        ed.buffers[0].undo();
        let (seq, reads) = ed.clean_reload_requests();
        assert_ne!(seq, old_seq);
        assert_eq!(ed.apply_clean_reloads(old_seq, old_texts, &mut sink), 0, "an older request is dropped");
        assert_eq!(ed.buffers[0].text(), "old\n");

        // A fresh request, read and apply reloads both.
        let texts = read_clean(reads);
        assert_eq!(ed.apply_clean_reloads(seq, texts, &mut sink), 2);
        assert_eq!((ed.buffers[0].text(), ed.buffers[1].text()), ("new\n".to_string(), "new\n".to_string()));

        // The version of tab A moved after the request: only B reloads.
        rewrite("newer\n");
        let (seq, reads) = ed.clean_reload_requests();
        let texts = read_clean(reads);
        ed.buffers[0].insert("x", TxKind::Typing);
        ed.buffers[0].undo();
        assert_eq!(ed.apply_clean_reloads(seq, texts, &mut sink), 1);
        assert_eq!((ed.buffers[0].text(), ed.buffers[1].text()), ("new\n".to_string(), "newer\n".to_string()));

        // The file moved again between the read and the apply: skipped.
        rewrite("newest\n");
        let (seq, reads) = ed.clean_reload_requests();
        let mut texts = read_clean(reads);
        for t in &mut texts {
            t.mtime = Some(std::time::UNIX_EPOCH);
        }
        assert_eq!(ed.apply_clean_reloads(seq, texts, &mut sink), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_reload_spread_matches_one_shot() {
        use std::time::{Duration, Instant, SystemTime};
        let dir = reload_dir("clean-reload-spread");
        let names = ["a", "b", "c", "d"];
        let paths: Vec<PathBuf> = names.iter().map(|n| dir.join(format!("{n}.txt"))).collect();
        let mut one = Editor::new(&Config::default());
        let mut spread = Editor::new(&Config::default());
        for p in &paths {
            std::fs::write(p, "old\n").unwrap();
            for ed in [&mut one, &mut spread] {
                ed.open_text(p.clone(), "old\n", false, &Theme::default());
            }
        }
        // Each call writes `<prefix>-<x>` into file x, its mtime `secs` ahead.
        let rewrite = |prefix: &str, secs: u64| {
            for (n, p) in names.iter().zip(&paths) {
                std::fs::write(p, format!("{prefix}-{n}\n")).unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
                f.set_modified(SystemTime::now() + Duration::from_secs(secs)).unwrap();
            }
        };
        let passed = || Instant::now() - Duration::from_millis(1);
        let texts_of = |ed: &Editor| ed.buffers.iter().map(|b| b.text()).collect::<Vec<_>>();
        let mut sink = Vec::new();

        // Spread over turns equals one shot; a passed deadline is one tab a turn.
        rewrite("new", 10);
        let (seq, reads) = one.clean_reload_requests();
        assert_eq!(one.apply_clean_reloads(seq, read_clean(reads), &mut sink), 4);
        let (seq, reads) = spread.clean_reload_requests();
        assert!(spread.queue_clean_reloads(seq, read_clean(reads)));
        let mut turns = 0;
        while spread.clean_reloads_pending() {
            assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 1);
            turns += 1;
        }
        assert_eq!(turns, 4);
        let want: Vec<String> = names.iter().map(|n| format!("new-{n}\n")).collect();
        assert_eq!(texts_of(&one), want);
        assert_eq!(texts_of(&spread), want);

        // A tab dirtied between turns is skipped and answers a conflict.
        rewrite("newer", 20);
        let (seq, reads) = spread.clean_reload_requests();
        assert!(spread.queue_clean_reloads(seq, read_clean(reads)));
        assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 1);
        spread.buffers[2].insert("x", TxKind::Typing);
        assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 1, "b");
        assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 0, "c is skipped");
        assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 1, "d");
        assert!(!spread.clean_reloads_pending());
        let t = texts_of(&spread);
        assert_eq!((t[0].as_str(), t[1].as_str(), t[3].as_str()), ("newer-a\n", "newer-b\n", "newer-d\n"));
        assert!(spread.buffers[2].dirty());
        assert!(t[2].contains('x') && t[2].contains("new-c"), "c keeps its edit: {:?}", t[2]);
        assert_eq!(spread.on_disk_change(&paths[2]), DiskChange::Conflict(2));

        // A new request drops what waits; its older number queues nothing.
        rewrite("newest", 30);
        let (old_seq, reads) = spread.clean_reload_requests();
        let old_texts = read_clean(reads.clone());
        assert!(spread.queue_clean_reloads(old_seq, read_clean(reads)));
        assert_eq!(spread.apply_queued_clean_reloads(passed(), |c| sink.push(c)), 1);
        assert!(spread.clean_reloads_pending());
        let _ = spread.clean_reload_requests();
        assert!(!spread.clean_reloads_pending(), "a new request drops the queue");
        assert!(!spread.queue_clean_reloads(old_seq, old_texts));
        assert!(!spread.clean_reloads_pending());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tab_dirty_at_the_reads_version_is_not_reloaded() {
        // Mutation caught: `b.dirty()` removed from `apply_one_clean_reload` and from the gate of
        // `reload_clean_bytes` (the outer term alone is redundant with the inner one).
        let dir = reload_dir("reload-dirty-at-version");
        let p = dir.join("a.txt");
        std::fs::write(&p, "old\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(p.clone(), "old\n", false, &Theme::default());
        ed.buffers[0].insert("x", TxKind::Typing);
        ed.buffers[0].mark_saved();
        assert!(!ed.buffers[0].dirty());
        // The file counts as changed.
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        let (seq, reads) = ed.clean_reload_requests();
        assert_eq!(reads.len(), 1);
        let version = reads[0].version;
        std::fs::write(&p, "new\n").unwrap();
        let texts = read_clean(reads);
        assert_eq!(texts.len(), 1);
        // A formatted save of an earlier state landing after an undo (`io.rs`, save path): state 0
        // is the empty undo stack, so the tab is dirty and its version did not move.
        ed.buffers[0].mark_saved_at(0);
        assert_eq!(ed.buffers[0].version(), version);
        assert!(ed.buffers[0].dirty());
        assert!(ed.queue_clean_reloads(seq, texts));
        let mut sink = Vec::new();
        let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
        assert_eq!(ed.apply_queued_clean_reloads(past, |c| sink.push(c)), 0);
        assert_eq!(ed.buffers[0].text(), "xold\n");
        assert!(sink.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_reload_capture_counts_inside_the_turn_budget() {
        // Mutation caught: captures handed over after the loop. A slow capture must end the turn
        // after the first tab; with captures deferred the loop never feels it and applies all.
        use std::time::{Duration, Instant};
        let dir = reload_dir("reload-capture-budget");
        let mut ed = Editor::new(&Config::default());
        for n in ["a", "b", "c"] {
            let p = dir.join(format!("{n}.txt"));
            std::fs::write(&p, "old\n").unwrap();
            ed.open_text(p.clone(), "old\n", false, &Theme::default());
            std::fs::write(&p, "new\n").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::now() + Duration::from_secs(10)).unwrap();
        }
        let (seq, reads) = ed.clean_reload_requests();
        assert!(ed.queue_clean_reloads(seq, read_clean(reads)));
        let mut captured = 0;
        let n = ed.apply_queued_clean_reloads(Instant::now() + Duration::from_millis(500), |_| {
            captured += 1;
            std::thread::sleep(Duration::from_millis(600));
        });
        assert_eq!(n, 1, "the slow capture used the budget");
        assert_eq!(captured, 1);
        assert!(ed.clean_reloads_pending());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cargo test --release --lib reload_clean_50_tabs_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn reload_clean_50_tabs_timing() {
        use std::time::{Duration, Instant, SystemTime};
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let dir = reload_dir("reload-clean-timing");
        let mut text = String::new();
        for i in 0..10_000 {
            text.push_str(&format!("    let value_{i} = compute_{i}(arg, other);\n"));
        }
        let mut ed = Editor::new(&Config::default());
        for i in 0..50 {
            let path = dir.join(format!("t{i:02}.rs"));
            std::fs::write(&path, &text).unwrap();
            let n = ed.open_text(path, &text, false, &Theme::default());
            let mut tokens = Vec::with_capacity(40_000);
            let mut at = 0;
            for l in 0..10_000 {
                let line = format!("    let value_{l} = compute_{l}(arg, other);\n");
                let find = |w: &str| at + line.find(w).unwrap();
                for (w, len) in [("let", 3), ("value_", format!("value_{l}").len()), ("compute_", format!("compute_{l}").len()), ("arg", 3)]
                {
                    let s = find(w);
                    tokens.push((s..s + len, "variable".to_string()));
                }
                at += line.chars().count();
            }
            ed.buffers[n].semantic.set(tokens);
            ed.buffers[n].disk_mtime = std::fs::metadata(dir.join(format!("t{i:02}.rs"))).unwrap().modified().ok();
        }
        let rewritten = text.clone() + "    let last = 1;\n";
        for (label, rewrite, expect) in [("all rewritten", true, 50), ("none rewritten", false, 0)] {
            if rewrite {
                for i in 0..50 {
                    let path = dir.join(format!("t{i:02}.rs"));
                    std::fs::write(&path, &rewritten).unwrap();
                    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                    f.set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
                }
            }
            let mut sink = Vec::new();
            let t = Instant::now();
            let (seq, reads) = ed.clean_reload_requests();
            let request = t.elapsed();
            let t = Instant::now();
            let texts = read_clean(reads);
            let read = t.elapsed();
            let t = Instant::now();
            let n = ed.apply_clean_reloads(seq, texts, &mut sink);
            let apply = t.elapsed();
            assert_eq!(n, expect, "{label}");
            eprintln!(
                "{label}: request {:.2} ms, read (off loop) {:.2} ms, apply (main thread) {:.2} ms, before (old sync: read + apply) {:.2} ms",
                ms(request),
                ms(read),
                ms(apply),
                ms(read + apply)
            );
        }
        // All rewritten again, applied in turns of `CLEAN_RELOAD_TURN`.
        let again = rewritten.clone() + "    let again = 2;\n";
        for i in 0..50 {
            let path = dir.join(format!("t{i:02}.rs"));
            std::fs::write(&path, &again).unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.set_modified(SystemTime::now() + Duration::from_secs(20)).unwrap();
        }
        // The turn includes the capture of each replaced text.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let history = crate::history::Handle::spawn(dir.join("history"), crate::history::LocalHistoryConfig::default(), tx);
        let (seq, reads) = ed.clean_reload_requests();
        let texts = read_clean(reads);
        assert!(ed.queue_clean_reloads(seq, texts));
        let (mut total, mut turns, mut longest) = (0, 0, Duration::ZERO);
        while ed.clean_reloads_pending() {
            let t = Instant::now();
            total += ed.apply_queued_clean_reloads(t + CLEAN_RELOAD_TURN, |c| history.capture(c));
            longest = longest.max(t.elapsed());
            turns += 1;
        }
        assert_eq!(total, 50, "all rewritten, spread");
        eprintln!("all rewritten, spread: {turns} turns, longest turn (main thread) {:.2} ms", ms(longest));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_reload_request_drops_the_queue() {
        let dir = reload_dir("clean-reload-queue-drop");
        let mut ed = Editor::new(&Config::default());
        for n in ["a.txt", "b.txt"] {
            let p = dir.join(n);
            std::fs::write(&p, "old\n").unwrap();
            ed.open_text(p.clone(), "old\n", false, &Theme::default());
            std::fs::write(&p, "new\n").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10)).unwrap();
        }
        let (seq, reads) = ed.clean_reload_requests();
        assert!(ed.queue_clean_reloads(seq, read_clean(reads)));
        let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
        assert_eq!(ed.apply_queued_clean_reloads(past, |_| {}), 1);
        assert!(ed.clean_reloads_pending());
        let _ = ed.clean_reload_requests();
        assert!(!ed.clean_reloads_pending(), "a new request drops what waits");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_text_is_one_undoable_edit() {
        let mut ed = editor_with("restore.txt", "now\n");
        assert!(ed.restore_text(0, "then\n"));
        assert!(!ed.restore_text(0, "then\n"), "already the same");
        let b = &ed.buffers[0];
        assert_eq!(b.text(), "then\n");
        assert!(b.dirty() && !b.recovered, "an ordinary edit");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].text(), "now\n");
        assert!(!ed.buffers[0].dirty());
    }

    #[test]
    fn restore_changes_is_one_undoable_edit_on_the_text_it_was_made_for() {
        let mut ed = editor_with("changes.txt", "A\nb\nC\nD\n");
        let d = crate::git::diff::DiffDoc::build(b"a\nb\nc\n", b"A\nb\nC\nD\n", 4);
        let spans = [d.block_lines(0).unwrap(), d.block_lines(1).unwrap()];
        let changes = crate::editor::gutter::revert_spans(&d.old, &d.new, &spans);
        // Another text: refused, nothing changed.
        assert!(!ed.restore_changes(0, "A\nb\n", changes.clone()));
        assert_eq!(ed.buffers[0].text(), "A\nb\nC\nD\n");
        assert!(ed.restore_changes(0, &d.new.concat(), changes));
        let b = &ed.buffers[0];
        assert_eq!(b.text(), "a\nb\nc\n");
        assert_eq!(b.cursor_line_col(), (0, 0), "the caret at the topmost change");
        assert!(b.dirty() && !b.recovered, "an ordinary edit");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].text(), "A\nb\nC\nD\n");
    }

    #[test]
    fn recover_text_is_undoable_and_holds_autosave() {
        let dir = std::env::temp_dir().join(format!("jetl-test-editor-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "disk\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), "disk\n", false, &Theme::default());
        assert!(ed.recover_text(0, "recovered\n"));
        assert!(!ed.recover_text(0, "recovered\n"), "already the same");
        let b = &ed.buffers[0];
        assert_eq!(b.text(), "recovered\n");
        assert!(b.dirty() && b.recovered);
        assert!(!b.autosave_candidate(), "no autosave before an explicit save");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk\n");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].text(), "disk\n");
        assert!(!ed.buffers[0].dirty(), "undo goes back to the file's text");
        assert!(ed.buffers[0].redo());
        with_cx(|cx| assert!(ed.save(0, cx)));
        assert!(!ed.buffers[0].recovered && !ed.buffers[0].dirty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "recovered\n");
        let i = ed.open_untitled("scratch");
        let b = &ed.buffers[i];
        assert_eq!((b.path.as_deref(), b.name.as_str()), (None, "scratch"));
        assert_eq!(ed.active(), Some(i));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn save_as_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-save-as-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn save_as_gives_an_untitled_buffer_its_path() {
        let dir = save_as_dir("untitled");
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_untitled("notes (recovered)");
        ed.buffers[i].insert("fn main() {}\n", TxKind::Typing);
        ed.buffers[i].recovered = true;
        let path = dir.join("a.rs");
        let mut fx = Vec::new();
        let notes = with_cx(|cx| {
            assert!(ed.save_as(i, path.clone(), cx, false, false));
            fx = std::mem::take(&mut cx.effects);
        });
        assert!(notes.is_empty(), "{notes:?}");
        let b = &ed.buffers[i];
        assert_eq!((b.path.as_deref(), b.name.as_str()), (Some(path.as_path()), "a.rs"));
        assert_eq!(b.language().map(|l| l.name), Some("rust"));
        assert!(b.syntax.is_some() && b.disk_mtime.is_some());
        assert!(!b.dirty() && !b.recovered);
        assert!(matches!(
            fx.as_slice(),
            [
                Effect::History(Request::Capture(Capture { path: h, text: CaptureText::Text(t), kind: Kind::SaveAs, .. })),
                Effect::FileSaved { path: p, quiet: false }
            ] if *p == path && *h == path && t == "fn main() {}\n"
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fn main() {}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_as_drops_the_lines_parked_for_the_new_path() {
        let dir = save_as_dir("parked");
        let mut ed = Editor::new(&Config::default());
        let path = dir.join("a.txt");
        ed.restore_closed_breakpoints(&[(path.clone(), vec![1])]);
        let i = ed.open_untitled("untitled");
        ed.buffers[i].insert("one\ntwo\n", TxKind::Typing);
        with_cx(|cx| assert!(ed.save_as(i, path.clone(), cx, false, false)));
        assert!(ed.closed_breakpoints().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn save_as_with_format_asks_the_new_paths_formatter() {
        let dir = save_as_dir("format");
        let mut config = Config::default();
        config.format.commands.insert("rust".into(), vec!["fmt".into(), "{path}".into()]);
        let mut ed = Editor::new(&config);
        let i = ed.open_untitled("untitled");
        ed.buffers[i].insert("fn main() {}\n", TxKind::Typing);
        let path = dir.join("a.rs");
        let mut fx = Vec::new();
        with_cx(|cx| {
            assert!(ed.save_as(i, path.clone(), cx, true, false));
            fx = std::mem::take(&mut cx.effects);
        });
        let b = &ed.buffers[i];
        match fx.as_slice() {
            [Effect::History(Request::Capture(_)), Effect::FileSaved { path: p, .. }, Effect::Format(req)] => {
                assert_eq!(*p, path);
                let want = vec!["fmt".to_string(), path.display().to_string()];
                assert_eq!(req.via, format::Formatter::Command(want));
                assert!(req.save);
                assert_eq!(req.snapshot.path.as_deref(), Some(path.as_path()));
                assert_eq!(req.snapshot.state, b.saved_state);
            }
            other => panic!("{other:?}"),
        }
        let format_count = |fx: &[Effect]| fx.iter().filter(|e| matches!(e, Effect::Format(_))).count();
        // Without `format`: no request.
        let i = ed.open_untitled("untitled 2");
        ed.buffers[i].insert("fn b() {}\n", TxKind::Typing);
        with_cx(|cx| {
            assert!(ed.save_as(i, dir.join("b.rs"), cx, false, false));
            fx = std::mem::take(&mut cx.effects);
        });
        assert_eq!(format_count(&fx), 0);
        // A clean buffer is a plain copy.
        with_cx(|cx| {
            assert!(ed.save_as(i, dir.join("c.rs"), cx, true, false));
            fx = std::mem::take(&mut cx.effects);
        });
        assert_eq!(format_count(&fx), 0);
        // A target without a language has no formatter.
        ed.buffers[i].insert("x", TxKind::Typing);
        with_cx(|cx| {
            assert!(ed.save_as(i, dir.join("d.txt"), cx, true, false));
            fx = std::mem::take(&mut cx.effects);
        });
        assert_eq!(format_count(&fx), 0);
        assert_eq!(std::fs::read_to_string(dir.join("d.txt")).unwrap(), "fn b() {}\nx\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn format_result_for_a_moved_buffer_is_not_applied() {
        let dir = save_as_dir("format-moved");
        let (a, b) = (dir.join("a.rs"), dir.join("b.rs"));
        std::fs::write(&a, "fn a() {}\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_text(a.clone(), "fn a() {}\n", false, &Theme::default());
        ed.buffers[i].insert("x", TxKind::Typing);
        let req = ed.format_request(i, true).unwrap();
        std::fs::rename(&a, &b).unwrap();
        ed.retarget(&a, &b, &Theme::default());
        let id = ed.buffers[i].id;
        with_cx(|cx| ed.format_done(id, true, req.snapshot, Ok("X".into()), cx));
        let buf = &ed.buffers[i];
        assert_eq!(buf.text(), "xfn a() {}\n", "not applied to the moved buffer");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "xfn a() {}\n", "the snapshot is saved");
        assert!(!buf.dirty());
        assert!(!a.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn format_done_writes_nothing_already_saved() {
        let dir = save_as_dir("format-saved");
        let a = dir.join("a.rs");
        std::fs::write(&a, "fn a() {}\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_text(a.clone(), "fn a() {}\n", false, &Theme::default());
        ed.buffers[i].insert("x", TxKind::Typing);
        let req = ed.format_request(i, true).unwrap();
        let (id, snap) = (ed.buffers[i].id, req.snapshot);
        // Saved meanwhile (a quit dialog, a close), then the file goes.
        with_cx(|cx| assert!(ed.save(i, cx)));
        std::fs::remove_file(&a).unwrap();
        let notes = with_cx(|cx| ed.format_done(id, true, snap.clone(), Ok(snap.text.clone()), cx));
        assert!(notes.is_empty(), "{notes:?}");
        assert!(!a.exists(), "not written again");
        let failure = crate::util::format::Failure { summary: "fmt: bad".into(), stderr: String::new() };
        let notes = with_cx(|cx| ed.format_done(id, true, snap, Err(failure), cx));
        assert_eq!(notes, ["Format a.rs: fmt: bad; saved unformatted"]);
        assert!(!a.exists(), "not written after a failure either");
        assert!(!ed.buffers[i].dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_as_of_a_file_writes_a_copy_and_follows_it() {
        let dir = save_as_dir("copy");
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "a\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_text(a.clone(), "a\n", false, &Theme::default());
        ed.buffers[i].insert("mine ", TxKind::Typing);
        with_cx(|cx| assert!(ed.save_as(i, b.clone(), cx, false, false)));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\n", "the old file is left alone");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "mine a\n");
        assert_eq!(ed.buffers[i].path.as_deref(), Some(b.as_path()));
        assert_eq!(ed.index_of(&a), None);
        assert!(!ed.buffers[i].dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn retarget_detects_the_language_again_and_keeps_the_rest() {
        let dir = save_as_dir("retarget-lang");
        let (a, b) = (dir.join("a.txt"), dir.join("a.rs"));
        std::fs::write(&a, "fn main() {}\n").unwrap();
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_text(a.clone(), "fn main() {}\n", false, &Theme::default());
        ed.buffers[i].insert("// mine\n", TxKind::Typing);
        ed.buffers[i].goto_line(1, 3);
        // The file changed on disk since it was loaded: the conflict stays.
        let stamp = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(7);
        ed.buffers[i].disk_mtime = Some(stamp);
        assert!(ed.buffers[i].view.wrap.on && ed.buffers[i].language().is_none());
        std::fs::rename(&a, &b).unwrap();
        ed.retarget(&a, &b, &Theme::default());
        let buf = &ed.buffers[i];
        assert_eq!((buf.path.as_deref(), buf.name.as_str()), (Some(b.as_path()), "a.rs"));
        assert_eq!(buf.language().map(|l| l.name), Some("rust"));
        assert_eq!(buf.syntax.as_ref().map(|s| s.def.name), Some("rust"));
        assert_eq!(ed.status_language().as_deref(), Some("rust"));
        assert!(!buf.view.wrap.on, "*.txt wraps, *.rs does not");
        assert_eq!(buf.disk_mtime, Some(stamp));
        assert_eq!(buf.text(), "// mine\nfn main() {}\n");
        assert_eq!(buf.view.sel().head, 11);
        assert!(buf.dirty());
        assert!(ed.buffers[i].undo());
        assert_eq!(ed.buffers[i].text(), "fn main() {}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn retarget_within_a_language_keeps_what_was_picked_by_hand() {
        let dir = save_as_dir("retarget-keep");
        let (a, b) = (dir.join("a.rs"), dir.join("b.rs"));
        let text = "fn main() {\n    one();\n    two();\n}\n";
        std::fs::write(&a, text).unwrap();
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_text(a.clone(), text, false, &Theme::default());
        let id = ed.buffers[i].id;
        assert!(ed.buffers[i].toggle_fold(0));
        ed.buffers[i].view.wrap.on = true;
        ed.set_indent(id, 0);
        let folds = ed.buffers[i].view.folds.hidden().to_vec();
        assert!(!folds.is_empty());
        ed.retarget(&a, &b, &Theme::default());
        let buf = &ed.buffers[i];
        assert_eq!(buf.name, "b.rs");
        assert_eq!(buf.view.folds.hidden(), folds);
        assert!(buf.view.wrap.on, "wrap toggled by hand");
        assert_eq!(buf.indent, indent::IndentStyle::tabs(4), "indent picked by hand");
        assert!(buf.syntax.is_some() && !buf.dirty());
        // A language picked by hand stays while the path agrees with the
        // old one, and gives way when it does not.
        ed.set_language(id, None, &Theme::default());
        let c = dir.join("c.rs");
        ed.retarget(&b, &c, &Theme::default());
        assert_eq!(ed.status_language().as_deref(), Some("Plain text"));
        ed.retarget(&c, &dir.join("c.txt"), &Theme::default());
        assert_eq!(ed.buffers[i].language_choice, buffer::LanguageChoice::Auto);
        assert!(ed.buffers[i].view.wrap.on, "*.txt wraps");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn retarget_of_a_directory_sets_up_every_buffer_under_it() {
        let dir = save_as_dir("retarget-dir");
        std::fs::write(dir.join(".editorconfig"), "root = true\n[tabs/**]\nindent_style = tab\n").unwrap();
        let (from, to) = (dir.join("spaces"), dir.join("tabs"));
        std::fs::create_dir_all(&from).unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(from.join("x.rs"), "fn x() {}\n", false, &Theme::default());
        ed.open_text(from.join("sub/y.txt"), "y\n", false, &Theme::default());
        ed.open_text(dir.join("z.rs"), "fn z() {}\n", false, &Theme::default());
        assert!(ed.buffers.iter().all(|b| b.indent == indent::IndentStyle::spaces(4)));
        std::fs::rename(&from, &to).unwrap();
        ed.retarget(&from, &to, &Theme::default());
        let got: Vec<_> = ed.buffers.iter().map(|b| (b.path.clone().unwrap(), b.language().map(|l| l.name), b.indent)).collect();
        assert_eq!(
            got,
            [
                (to.join("x.rs"), Some("rust"), indent::IndentStyle::tabs(4)),
                (to.join("sub/y.txt"), None, indent::IndentStyle::tabs(4)),
                (dir.join("z.rs"), Some("rust"), indent::IndentStyle::spaces(4)),
            ]
        );
        assert!(ed.buffers[1].view.wrap.on && !ed.buffers[0].view.wrap.on);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_as_leaves_the_buffer_as_it_was() {
        let dir = save_as_dir("fail");
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_untitled("untitled");
        ed.buffers[i].insert("text\n", TxKind::Typing);
        let notes = with_cx(|cx| assert!(!ed.save_as(i, dir.join("missing/x.txt"), cx, false, false)));
        assert_eq!(notes.len(), 1, "{notes:?}");
        let b = &ed.buffers[i];
        assert_eq!((b.path.as_deref(), b.name.as_str()), (None, "untitled"));
        assert!(b.dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_of_an_untitled_buffer_asks_for_a_path() {
        let mut ed = editor_with("a.txt", "a\n");
        ed.buffers[0].insert("x", TxKind::Typing);
        let j = ed.open_untitled("untitled");
        let id = ed.buffers[j].id;
        ed.buffers[j].insert("u", TxKind::Typing);
        let mut fx = Vec::new();
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::Save, cx);
            fx = std::mem::take(&mut cx.effects);
        });
        assert!(notes.is_empty(), "no 'buffer has no file path': {notes:?}");
        assert!(matches!(fx.as_slice(), [Effect::SaveAs { id: x, then: AfterSave::Nothing }] if *x == id));
        assert_eq!(ed.untitled_dirty(None), Some(id));
        assert_eq!(ed.untitled_dirty(Some(&[ed.buffers[0].id])), None);
    }

    #[test]
    fn unicode_separators_are_not_line_breaks() {
        let mut ed = editor_with("a.txt", "one\u{c}two\nthree\u{2028}four\nend\n");
        assert_eq!(ed.buffers[0].len_lines(), 4);
        act(&mut ed, EditorAction::Move(Motion::LineEnd, false));
        assert_eq!(ed.buffers[0].view.sel().head, 7, "the end of one^Ltwo");
        assert_eq!(ed.buffers[0].cursor_line_col(), (0, 7));
        ed.buffers[0].view.set_sel(Selection::point(3));
        act(&mut ed, EditorAction::Move(Motion::Right, false));
        assert_eq!(ed.buffers[0].view.sel().head, 4, "over the form feed");
        assert_eq!(ed.buffers[0].cursor_line_col(), (0, 4));
        ed.buffers[0].view.set_sel(Selection::point(10));
        act(&mut ed, EditorAction::DuplicateLine);
        assert_eq!(ed.buffers[0].text(), "one\u{c}two\nthree\u{2028}four\nthree\u{2028}four\nend\n");
        act(&mut ed, EditorAction::Undo);
        ed.buffers[0].view.set_sel(Selection::point(1));
        act(&mut ed, EditorAction::DeleteLine);
        assert_eq!(ed.buffers[0].text(), "three\u{2028}four\nend\n");
    }

    #[test]
    fn save_keeps_unicode_separators_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("jetl-test-seps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seps.txt");
        let final_newline = Config::default().editor.final_newline;
        let save = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let text = std::str::from_utf8(bytes).unwrap();
            let mut ed = Editor::new(&Config::default());
            ed.open_text(path.clone(), text, false, &Theme::default());
            ed.buffers[0].insert("x", TxKind::Typing);
            ed.buffers[0].backspace();
            assert!(ed.buffers[0].dirty());
            // The cleanup keeps the whitespace of caret lines: the caret on line 1.
            let end = text.find("end").unwrap();
            ed.buffers[0].view.set_sel(Selection::point(text[..end].chars().count()));
            with_cx(|cx| assert!(ed.save(0, cx)));
            std::fs::read(&path).unwrap()
        };
        let got = save(b"a\x0bb\x0cc\xc2\x85d\xe2\x80\xa8e\xe2\x80\xa9f \nend");
        let want: &[u8] = if final_newline {
            b"a\x0bb\x0cc\xc2\x85d\xe2\x80\xa8e\xe2\x80\xa9f\nend\n"
        } else {
            b"a\x0bb\x0cc\xc2\x85d\xe2\x80\xa8e\xe2\x80\xa9f\nend"
        };
        assert_eq!(got, want, "the space trimmed, no separator touched");
        let clean = b"a\x0bb\x0cc\xc2\x85d\xe2\x80\xa8e\xe2\x80\xa9f\nend\n";
        assert_eq!(save(clean), clean);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paste_into_a_block_pads_short_lines() {
        let mut ed = editor_with("virtual.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 4), head: (2, 4) }, tw);
        act(&mut ed, EditorAction::InsertText("1\n2\n3".into()));
        assert_eq!(ed.buffers[0].rope().to_string(), "abcd1ef\nab  2\nabcd3ef\n");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].rope().to_string(), "abcdef\nab\nabcdef\n");
    }

    #[test]
    fn tab_in_a_block_pads_short_lines() {
        let mut ed = editor_with("virtual-tab.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].indent = indent::IndentStyle::spaces(4);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 5), head: (2, 5) }, tw);
        act(&mut ed, EditorAction::InsertTab);
        assert_eq!(ed.buffers[0].rope().to_string(), "abcde   f\nab      \nabcde   f\n");
        assert!(ed.buffers[0].view.sels.iter().all(|s| selection::pos_to_line_col(ed.buffers[0].rope(), s.head).1 == 8));
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].rope().to_string(), "abcdef\nab\nabcdef\n");
    }

    #[test]
    fn tab_in_a_wide_block_aligns_every_caret() {
        let mut ed = editor_with("virtual-tab-wide.log", "abcdefgh\nabcdefgh\nab\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].indent = indent::IndentStyle::spaces(4);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 5), head: (2, 6) }, tw);
        act(&mut ed, EditorAction::InsertTab);
        assert_eq!(ed.buffers[0].rope().to_string(), "abcde   gh\nabcde   gh\nab      \n");
        assert!(ed.buffers[0].view.sels.iter().all(|s| selection::pos_to_line_col(ed.buffers[0].rope(), s.head).1 == 8));
    }

    #[test]
    fn hard_tab_in_a_block_pads_short_lines() {
        let mut ed = editor_with("virtual-tab-hard.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].indent = indent::IndentStyle::tabs(4);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 5), head: (2, 5) }, tw);
        act(&mut ed, EditorAction::InsertTab);
        assert_eq!(ed.buffers[0].rope().to_string(), "abcde\tf\nab   \t\nabcde\tf\n");
        assert!(ed.buffers[0].undo());
        assert_eq!(ed.buffers[0].rope().to_string(), "abcdef\nab\nabcdef\n");
    }

    #[test]
    fn enter_in_a_block_does_not_pad() {
        let mut ed = editor_with("virtual-enter.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 4), head: (2, 4) }, tw);
        act(&mut ed, EditorAction::InsertNewline);
        assert_eq!(ed.buffers[0].rope().to_string(), "abcd\nef\nab\n\nabcd\nef\n");
    }

    #[test]
    fn backspace_in_a_block_keeps_short_lines() {
        let mut ed = editor_with("virtual-bs.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 4), head: (2, 4) }, tw);
        act(&mut ed, EditorAction::Backspace);
        act(&mut ed, EditorAction::Delete);
        assert_eq!(ed.buffers[0].rope().to_string(), "abcf\nab\nabcf\n");
        act(&mut ed, EditorAction::InsertChar('X'));
        assert_eq!(ed.buffers[0].rope().to_string(), "abcXf\nab X\nabcXf\n");
    }

    #[test]
    fn turning_soft_wrap_on_ends_virtual_space() {
        let mut ed = editor_with("wrap-gap.log", "abcdef\nab\nabcdef\n");
        let tw = ed.tab_display(&ed.buffers[0]);
        ed.buffers[0].set_block(view_state::Block { anchor: (0, 4), head: (2, 4) }, tw);
        act(&mut ed, EditorAction::ToggleSoftWrap);
        assert!(ed.buffers[0].view.block.is_none());
        assert!(ed.buffers[0].view.sels.iter().all(|s| !s.is_virtual()));
        act(&mut ed, EditorAction::InsertChar('X'));
        assert_eq!(ed.buffers[0].rope().to_string(), "abcdXef\nabX\nabcdXef\n");
    }

    fn sym(kind: &'static str, line: usize, col: usize, start_line: usize) -> crate::symbols::Symbol {
        crate::symbols::Symbol { name: "n".into(), kind, line, col, start_line, end_line: line + 5, depth: 0 }
    }

    #[test]
    fn method_target_picks_callables_by_name_line() {
        // Document order (by definition start); the nested `inner` starts
        // before `outer` but its name is on a later line.
        let syms = [
            sym("impl", 1, 5, 1),
            sym("method", 2, 7, 2),
            sym("struct", 4, 7, 4),
            sym("method", 9, 8, 0),
            sym("function", 6, 3, 6),
            sym("constructor", 12, 4, 12),
        ];
        let fwd = |l| method_target(&syms, l, true);
        let back = |l| method_target(&syms, l, false);
        assert_eq!(fwd(0), Some((2, 7)));
        assert_eq!(fwd(2), Some((6, 3)), "same line is skipped");
        assert_eq!(fwd(3), Some((6, 3)), "the struct is not a target");
        assert_eq!(fwd(6), Some((9, 8)), "min by name line, not list order");
        assert_eq!(fwd(9), Some((12, 4)));
        assert_eq!(fwd(12), None);
        assert_eq!(back(13), Some((12, 4)));
        assert_eq!(back(12), Some((9, 8)), "max by name line, not list order");
        assert_eq!(back(9), Some((6, 3)));
        assert_eq!(back(6), Some((2, 7)));
        assert_eq!(back(2), None);
        assert_eq!(back(0), None);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn method_jumps_go_to_names_and_back() {
        let mut src = String::from("fn a() {}\n\nstruct S;\nimpl S {\n    fn b() {}\n    fn c() {}\n}\nstruct T {\n    x: i32,\n}\n");
        src.push_str(&"\n".repeat(14));
        src.push_str("fn d() {}\n");
        let mut ed = editor_with("m.rs", &src);
        let names = [(0, 3), (4, 7), (5, 7), (24, 3)];
        for (l, c) in names.iter().skip(1) {
            act(&mut ed, EditorAction::NextMethod);
            assert_eq!(ed.buffers[0].cursor_line_col(), (*l, *c));
        }
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::NextMethod, cx);
        });
        assert_eq!(notes, ["No more methods below"]);
        assert_eq!(ed.buffers[0].cursor_line_col(), (24, 3));
        for (l, c) in names.iter().rev().skip(1) {
            act(&mut ed, EditorAction::PrevMethod);
            assert_eq!(ed.buffers[0].cursor_line_col(), (*l, *c));
        }
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::PrevMethod, cx);
        });
        assert_eq!(notes, ["No more methods above"]);
        assert_eq!(ed.buffers[0].cursor_line_col(), (0, 3));
        // A far jump is remembered: Back returns to where it began.
        act(&mut ed, EditorAction::NextMethod);
        act(&mut ed, EditorAction::NextMethod);
        act(&mut ed, EditorAction::NextMethod);
        assert_eq!(ed.buffers[0].cursor_line_col(), (24, 3));
        act(&mut ed, EditorAction::NavBack);
        assert_eq!(ed.buffers[0].cursor_line_col().0, 5);
    }

    #[test]
    fn method_jumps_need_a_tags_language() {
        let mut ed = editor_with("a.txt", "fn a() {}\n");
        let notes = with_cx(|cx| {
            ed.handle_action(&EditorAction::NextMethod, cx);
        });
        assert_eq!(notes, ["No method navigation for this language"]);
        assert_eq!(ed.buffers[0].cursor_line_col(), (0, 0));
    }

    #[test]
    fn method_keys_are_editor_only() {
        use crate::actions::{Action, GitAction, HistoryAction};
        let km = crate::config::keymap::default_keymap();
        let b = |a: Action, ctx: &str| km.bindings_for(&a, &[ctx]);
        assert_eq!(b(Action::Editor(EditorAction::NextMethod), "editor"), ["Alt+Down"]);
        assert_eq!(b(Action::Editor(EditorAction::PrevMethod), "editor"), ["Alt+Up"]);
        assert!(b(Action::Git(GitAction::LineUp), "git").contains(&"Alt+Up".to_string()));
        assert!(b(Action::Git(GitAction::LineDown), "git").contains(&"Alt+Down".to_string()));
        assert!(b(Action::History(HistoryAction::LineUp), "local_history").contains(&"Alt+Up".to_string()));
        assert!(b(Action::History(HistoryAction::LineDown), "local_history").contains(&"Alt+Down".to_string()));
    }
}
