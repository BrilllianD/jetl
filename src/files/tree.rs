//! Project tool window: a lazily loaded, gitignore-aware file tree.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

use crate::actions::{Action, TreeAction};
use crate::config::FileIcons;
use crate::config::theme::Theme;
use crate::ctx::Ctx;
use crate::event::{Effect, Level, Mouse};
use crate::git::model::FileStatus;
use crate::ui::dialog::{Dialog, DialogId};
use crate::ui::menu::{ContextMenu, MenuItem};
use crate::ui::tool_window_block;
use crate::ui::widgets::list::ListState;

#[derive(Debug, Clone)]
pub struct Node {
    path: PathBuf,
    name: String,
    is_dir: bool,
    expanded: bool,
    children: Option<Vec<Node>>,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub expanded: bool,
    pub depth: usize,
}

/// Children of each directory a refresh re-read, sorted for display.
#[derive(Debug, Default)]
pub struct DirListing {
    dirs: HashMap<PathBuf, Vec<Node>>,
    /// Re-read directories whose listing failed, with the io error text.
    unreadable: HashMap<PathBuf, String>,
}

/// The directories a refresh re-reads (the root and every expanded one),
/// detached from the panel so the walk can run off the main thread.
#[derive(Debug)]
pub struct TreeRefresh {
    pub seq: u64,
    dirs: Vec<PathBuf>,
    show_hidden: bool,
    show_ignored: bool,
}

impl TreeRefresh {
    pub fn run(&self) -> DirListing {
        let mut out = DirListing::default();
        for d in &self.dirs {
            let (nodes, err) = read_children(d, self.show_hidden, self.show_ignored);
            out.dirs.insert(d.clone(), nodes);
            if let Some(e) = err {
                out.unreadable.insert(d.clone(), e);
            }
        }
        out
    }
}

pub struct ProjectPanel {
    root: PathBuf,
    nodes: Vec<Node>,
    rows: Vec<Row>,
    pub list: ListState,
    inner: Rect,
    show_hidden: bool,
    show_ignored: bool,
    /// Expanded directories whose last read failed, with the io error text.
    unreadable: HashMap<PathBuf, String>,
    /// Speed search: typed text narrows the rows to matching names (and
    /// their folders) among the loaded entries.
    filter: String,
    /// At most one refresh walk at a time.
    refresh: crate::util::coalesce::Coalesce,
    /// Last refresh requested and last one applied.
    refresh_seq: u64,
    applied_seq: u64,
    /// A path to select when a listing from a refresh numbered at least the
    /// first value lands (create and rename wait for the walk).
    pending_select: Option<(u64, PathBuf)>,
    /// Directories (absolute, below the root) to expand, with their parents,
    /// when a listing from a refresh numbered at least the first value lands
    /// (session restore waits for the walk).
    pending_expand: Option<(u64, Vec<PathBuf>)>,
    /// `ui.file_icons`, set by `App::sync_file_icons`.
    pub file_icons: FileIcons,
}

/// The sorted children of `dir`, and the io error text when `dir` itself
/// cannot be read (it is probed only after the walk met an error, so a bad
/// `.gitignore` or one bad entry never marks a readable folder).
fn read_children(dir: &Path, show_hidden: bool, show_ignored: bool) -> (Vec<Node>, Option<String>) {
    let mut out = Vec::new();
    let mut failed = false;
    for entry in crate::files::walk::builder(dir, show_hidden, show_ignored).max_depth(Some(1)).build() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!("tree: reading {}: {e}", dir.display());
                failed = true;
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path().to_path_buf();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir() || (t.is_symlink() && entry.path().is_dir()));
        out.push(Node { path, name, is_dir, expanded: false, children: None });
    }
    out.sort_by_cached_key(|n| (!n.is_dir, n.name.to_lowercase()));
    let err = if failed { std::fs::read_dir(dir).err().map(|e| e.to_string()) } else { None };
    (out, err)
}

impl ProjectPanel {
    pub fn new(root: PathBuf, show_hidden: bool, show_ignored: bool) -> Self {
        let mut p = Self {
            root: PathBuf::new(),
            nodes: Vec::new(),
            rows: Vec::new(),
            list: ListState::default(),
            inner: Rect::default(),
            show_hidden,
            show_ignored,
            unreadable: HashMap::new(),
            filter: String::new(),
            refresh: Default::default(),
            refresh_seq: 0,
            applied_seq: 0,
            pending_select: None,
            pending_expand: None,
            file_icons: FileIcons::None,
        };
        p.reroot(root);
        p.load_now();
        p
    }

    /// Start over at `root`: nothing is read here, the tree is empty until a
    /// refresh lands. The caller asks for one (`App::refresh_tree`); a walk
    /// requested before this call is dropped by the seq guard.
    pub fn reroot(&mut self, root: PathBuf) {
        self.root = root;
        self.refresh.reset();
        self.pending_select = None;
        self.pending_expand = None;
        self.nodes.clear();
        self.unreadable.clear();
        self.list = ListState::default();
        self.applied_seq = self.refresh_seq + 1;
        self.reflatten();
    }

    /// Read the root on this thread: the startup load, before the first frame.
    fn load_now(&mut self) {
        let req = self.begin_refresh().expect("fresh refresh state requests a walk");
        let listing = req.run();
        self.finish_refresh(req.seq, listing);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Start a refresh: the root and every expanded directory, to be read
    /// with [`TreeRefresh::run`] and merged by [`ProjectPanel::finish_refresh`].
    /// `None` while one is running; it then runs again when that finishes.
    pub fn begin_refresh(&mut self) -> Option<TreeRefresh> {
        self.refresh.request().then(|| self.refresh_request())
    }

    fn refresh_request(&mut self) -> TreeRefresh {
        let mut dirs = vec![self.root.clone()];
        dirs.extend(self.expanded_dirs());
        if let Some((_, targets)) = &self.pending_expand {
            let mut seen: HashSet<PathBuf> = dirs.iter().cloned().collect();
            for t in targets {
                let mut cur = self.root.clone();
                let Ok(rel) = t.strip_prefix(&self.root) else { continue };
                for c in rel.components() {
                    cur.push(c);
                    if seen.insert(cur.clone()) {
                        dirs.push(cur.clone());
                    }
                }
            }
        }
        self.refresh_seq += 1;
        TreeRefresh { seq: self.refresh_seq, dirs, show_hidden: self.show_hidden, show_ignored: self.show_ignored }
    }

    /// The expanded directories the tree shows, parents first. One inside a
    /// collapsed folder is left out.
    pub fn expanded_dirs(&self) -> Vec<PathBuf> {
        fn walk(nodes: &[Node], out: &mut Vec<PathBuf>) {
            for n in nodes.iter().filter(|n| n.is_dir && n.expanded) {
                out.push(n.path.clone());
                walk(n.children.as_deref().unwrap_or_default(), out);
            }
        }
        let mut out = Vec::new();
        walk(&self.nodes, &mut out);
        out
    }

    /// Carry expansion across a rename: every expanded directory at or below `from`
    /// is queued to expand at the same place below `to`. True when one was queued
    /// (the caller asks for a refresh).
    pub fn follow_rename(&mut self, from: &Path, to: &Path) -> bool {
        let moved: Vec<PathBuf> =
            self.expanded_dirs().into_iter().filter_map(|d| d.strip_prefix(from).ok().map(|rest| to.join(rest))).collect();
        self.queue_expand(moved)
    }

    /// Expand each directory in `dirs` (absolute) and its ancestors when the
    /// next walk lands (session restore). Nothing is read or stat'ed here:
    /// returns true when a directory below the root was queued, and the
    /// caller asks for a refresh. Missing directories and files are skipped
    /// when the listing lands.
    pub fn expand_paths(&mut self, dirs: &[PathBuf]) -> bool {
        self.queue_expand(dirs.iter().cloned())
    }

    /// Queue `targets` for [`ProjectPanel::merge_listing`]; only those
    /// strictly below the root count.
    fn queue_expand(&mut self, targets: impl IntoIterator<Item = PathBuf>) -> bool {
        let min = self.refresh_seq + 1;
        let mut queued = false;
        for t in targets {
            if t.strip_prefix(&self.root).is_ok_and(|r| r.components().next().is_some()) {
                let list = &mut self.pending_expand.get_or_insert_with(|| (min, Vec::new())).1;
                if !list.contains(&t) {
                    list.push(t);
                }
                queued = true;
            }
        }
        if queued && let Some((m, _)) = &mut self.pending_expand {
            *m = min.max(*m);
            // A waiting selection goes with the targets: an earlier walk must
            // not consume it while it skips them.
            if let Some((s, _)) = &mut self.pending_select {
                *s = (*m).max(*s);
            }
        }
        queued
    }

    /// Whether hidden and ignored entries show.
    pub fn visibility(&self) -> (bool, bool) {
        (self.show_hidden, self.show_ignored)
    }

    /// Set whether hidden and ignored entries show. Nothing is read here:
    /// returns true on a change, and the caller asks for a refresh. A walk
    /// requested with the old settings is dropped when it lands.
    pub fn set_visibility(&mut self, hidden: bool, ignored: bool) -> bool {
        if (hidden, ignored) == (self.show_hidden, self.show_ignored) {
            return false;
        }
        (self.show_hidden, self.show_ignored) = (hidden, ignored);
        self.applied_seq = self.refresh_seq + 1;
        true
    }

    /// Merge re-read directories, keeping expansion and the selected path.
    /// Directories expanded after the request keep the children they
    /// loaded; a refresh older than the last applied one is ignored.
    /// Returns the refresh to run next when one was asked for meanwhile.
    pub fn finish_refresh(&mut self, seq: u64, listing: DirListing) -> Option<TreeRefresh> {
        self.merge_refresh(seq, listing);
        self.refresh.done().then(|| self.refresh_request())
    }

    fn merge_refresh(&mut self, seq: u64, mut listing: DirListing) -> bool {
        if seq < self.applied_seq {
            return false;
        }
        self.applied_seq = seq;
        let targets = self.pending_expand.take_if(|(min, _)| seq >= *min).map(|(_, t)| t).unwrap_or_default();
        for dir in listing.dirs.keys() {
            self.unreadable.remove(dir);
        }
        self.unreadable.extend(std::mem::take(&mut listing.unreadable));
        self.merge_listing(listing, &targets);
        self.prune_unreadable();
        if let Some((_, p)) = self.pending_select.take_if(|(min, _)| seq >= *min) {
            self.select_path(&p);
        }
        true
    }

    /// A directory changed (after a file operation in it). Nothing is read
    /// here: returns true when the tree lists `dir`, and the caller asks for
    /// a refresh, which reads it again keeping expansion and selection.
    pub fn reload_dir(&mut self, dir: &Path) -> bool {
        if self.lists(dir) {
            true
        } else {
            if let Some(n) = self.node_mut(dir) {
                // Collapsed: forget the old listing; expanding reads it afresh.
                n.children = None;
            }
            false
        }
    }

    /// Select `path` now, or when the next refresh that can contain it lands.
    /// Returns true in the second case: its folder is queued for the walk and
    /// the caller asks for a refresh, after this call.
    pub fn select_when_listed(&mut self, path: &Path) -> bool {
        if self.select_path(path) {
            return false;
        }
        self.pending_select = Some((self.refresh_seq + 1, path.to_path_buf()));
        if let Some(parent) = path.parent() {
            self.queue_expand([parent.to_path_buf()]);
        }
        true
    }

    fn merge_listing(&mut self, listing: DirListing, targets: &[PathBuf]) {
        /// Children of an expanded node: its old ones merged, or, when it has
        /// none yet, its listing if the walk read it.
        fn children(old: Option<Vec<Node>>, dir: &Path, listing: &mut HashMap<PathBuf, Vec<Node>>) -> Option<Vec<Node>> {
            match old {
                Some(c) => Some(merge(c, dir, listing)),
                None => listing.contains_key(dir).then(|| merge(Vec::new(), dir, listing)),
            }
        }
        fn merge(old: Vec<Node>, dir: &Path, listing: &mut HashMap<PathBuf, Vec<Node>>) -> Vec<Node> {
            let Some(mut fresh) = listing.remove(dir) else {
                // Not re-read: keep as is, but descend for deeper listings.
                return old
                    .into_iter()
                    .map(|mut n| {
                        if n.expanded {
                            n.children = children(n.children.take(), &n.path, listing);
                        }
                        n
                    })
                    .collect();
            };
            let mut old: HashMap<PathBuf, Node> = old.into_iter().map(|n| (n.path.clone(), n)).collect();
            for n in &mut fresh {
                if let Some(o) = old.remove(&n.path)
                    && o.is_dir
                    && n.is_dir
                {
                    if o.expanded {
                        n.expanded = true;
                        n.children = children(o.children, &n.path, listing);
                    } else {
                        // Collapsed since the request: keep the listing, stay closed.
                        n.children = listing.remove(&n.path);
                    }
                }
            }
            fresh
        }
        let mut listing = listing.dirs;
        let selected = self.selected_row().map(|r| r.path.clone());
        let nodes = std::mem::take(&mut self.nodes);
        self.nodes = merge(nodes, &self.root.clone(), &mut listing);
        let mut targets: Vec<&PathBuf> = targets.iter().collect();
        targets.sort_by_key(|t| t.components().count());
        for t in targets {
            let Ok(rel) = t.strip_prefix(&self.root) else { continue };
            let mut chain = Vec::new();
            let mut cur = self.root.clone();
            let mut ok = true;
            for c in rel.components() {
                cur.push(c);
                match self.node_mut(&cur) {
                    Some(n) if n.is_dir => {
                        if n.children.is_none() {
                            n.children = listing.remove(&cur);
                        }
                        chain.push(cur.clone());
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                for d in chain {
                    if let Some(n) = self.node_mut(&d) {
                        n.expanded = true;
                    }
                }
            }
        }
        self.reflatten();
        if let Some(i) = selected.and_then(|p| self.rows.iter().position(|r| r.path == p)) {
            self.list.select(i);
        }
    }

    #[cfg(test)]
    pub fn row_names(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.name.clone()).collect()
    }

    #[cfg(test)]
    pub fn refresh_requests(&self) -> u64 {
        self.refresh.requests
    }

    /// Re-read every expanded directory on this thread.
    #[cfg(test)]
    pub fn refresh(&mut self) {
        let req = self.begin_refresh().expect("no refresh running");
        let listing = req.run();
        assert!(self.finish_refresh(req.seq, listing).is_none());
    }

    /// Whether the tree lists the entries of `dir` (the root or an expanded
    /// directory), so a change inside it shows.
    pub fn lists(&self, dir: &Path) -> bool {
        fn find<'a>(nodes: &'a [Node], path: &Path) -> Option<&'a Node> {
            let n = nodes.iter().find(|n| path.starts_with(&n.path))?;
            if n.path == path { Some(n) } else { find(n.children.as_deref()?, path) }
        }
        dir == self.root || find(&self.nodes, dir).is_some_and(|n| n.is_dir && n.expanded)
    }

    fn reflatten(&mut self) {
        fn walk(nodes: &[Node], depth: usize, out: &mut Vec<Row>) {
            for n in nodes {
                out.push(Row { path: n.path.clone(), name: n.name.clone(), is_dir: n.is_dir, expanded: n.expanded, depth });
                if n.is_dir
                    && n.expanded
                    && let Some(c) = &n.children
                {
                    walk(c, depth + 1, out);
                }
            }
        }
        /// Rows whose name contains `filter`, with the folders leading to
        /// them shown open; returns whether any row matched.
        fn walk_filtered(nodes: &[Node], depth: usize, filter: &str, out: &mut Vec<Row>) -> bool {
            let mut any = false;
            for n in nodes {
                let mut sub = Vec::new();
                let inner = n.children.as_deref().is_some_and(|c| walk_filtered(c, depth + 1, filter, &mut sub));
                if inner || n.name.to_lowercase().contains(filter) {
                    let expanded = n.expanded || inner;
                    out.push(Row { path: n.path.clone(), name: n.name.clone(), is_dir: n.is_dir, expanded, depth });
                    out.append(&mut sub);
                    any = true;
                }
            }
            any
        }
        let mut rows = Vec::new();
        if self.filter.is_empty() {
            walk(&self.nodes, 0, &mut rows);
        } else {
            walk_filtered(&self.nodes, 0, &self.filter.to_lowercase(), &mut rows);
        }
        self.rows = rows;
        self.list.set_len(self.rows.len());
    }

    /// Typing narrows the tree (speed search): printable keys extend the
    /// filter, Backspace shortens it, Esc clears it. False for other keys
    /// and for Space, Backspace and Esc with no filter (tree bindings).
    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return false;
        }
        match key.code {
            KeyCode::Char(' ') if self.filter.is_empty() => return false,
            KeyCode::Char(c) => self.filter.push(c),
            KeyCode::Backspace if !self.filter.is_empty() => {
                self.filter.pop();
            }
            KeyCode::Esc if !self.filter.is_empty() => self.filter.clear(),
            _ => return false,
        }
        let keep = self.selected_row().map(|r| r.path.clone());
        self.reflatten();
        // Select the first name that matches, else stay on the same entry.
        let f = self.filter.to_lowercase();
        let first = (!f.is_empty()).then(|| self.rows.iter().position(|r| r.name.to_lowercase().contains(&f))).flatten();
        if let Some(i) = first.or_else(|| keep.and_then(|p| self.rows.iter().position(|r| r.path == p))) {
            self.list.select(i);
        }
        true
    }

    #[cfg(test)]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// The directory new entries go to: the selected directory, or the
    /// selected file's directory, or the root.
    pub fn target_dir(&self) -> PathBuf {
        match self.selected_row() {
            Some(r) if r.is_dir => r.path.clone(),
            Some(r) => r.path.parent().map(Path::to_path_buf).unwrap_or_else(|| self.root.clone()),
            None => self.root.clone(),
        }
    }

    fn rel(&self, p: &Path) -> String {
        let rel = p.strip_prefix(&self.root).unwrap_or(p).to_string_lossy().replace('\\', "/");
        if rel.is_empty() { ".".into() } else { rel }
    }

    /// Menu for the selected row (`row`) or for empty space (`None`).
    fn context_menu(&self, row: Option<&Row>, x: u16, y: u16) -> ContextMenu {
        let t = |a| Action::Tree(a);
        let on_row = row.is_some();
        let check = |on: bool| if on { "[x]" } else { "[ ]" };
        ContextMenu::new(
            vec![
                MenuItem::new("New File…", t(TreeAction::NewFile)),
                MenuItem::new("New Directory…", t(TreeAction::NewDir)),
                MenuItem::new("New from Template…", t(TreeAction::NewFromTemplate)),
                MenuItem::new("Rename…", t(TreeAction::Rename)).enabled(on_row),
                MenuItem::new("Delete…", t(TreeAction::Delete)).enabled(on_row),
                MenuItem::new("Copy Path", t(TreeAction::CopyPath)).enabled(on_row),
                MenuItem::new("Copy Relative Path", t(TreeAction::CopyRelPath)).enabled(on_row),
                MenuItem::new("Show History", Action::Git(crate::actions::GitAction::FileHistory)).enabled(on_row),
                MenuItem::new("Local History", Action::App(crate::actions::AppAction::LocalHistory)).enabled(on_row),
                MenuItem::new("Local History: Put Label…", Action::App(crate::actions::AppAction::PutLabel)).enabled(on_row),
                MenuItem::new(format!("{} Show Hidden Files", check(self.show_hidden)), t(TreeAction::ToggleHidden)),
                MenuItem::new(format!("{} Show Ignored Files", check(self.show_ignored)), t(TreeAction::ToggleIgnored)),
                MenuItem::new("Refresh", t(TreeAction::Refresh)),
            ],
            x,
            y,
        )
    }

    fn file_action(&mut self, a: &TreeAction, cx: &mut Ctx) {
        let row = self.selected_row().cloned();
        match a {
            TreeAction::New => {
                let d = Dialog::choice(
                    DialogId::TreeNewKind(self.target_dir()),
                    "New",
                    "",
                    vec!["File".into(), "Directory".into(), "From Template…".into()],
                );
                cx.effects.push(Effect::Dialog(d));
            }
            TreeAction::NewFile | TreeAction::NewDir => {
                cx.effects.push(Effect::Dialog(new_entry_dialog(&self.target_dir(), &self.root, *a == TreeAction::NewDir)));
            }
            TreeAction::Rename => {
                let Some(r) = row else { return };
                let msg = format!("Rename {}:", self.rel(&r.path));
                let d = Dialog::input(DialogId::TreeRename(r.path.clone()), "Rename", &msg, &r.name, "Rename").selected();
                cx.effects.push(Effect::Dialog(d));
            }
            TreeAction::Delete => {
                let Some(r) = row else { return };
                let what = if r.is_dir { "directory" } else { "file" };
                let msg = format!(
                    "Delete the {what} {}{}?\nThis cannot be undone. Open tabs of it close; unsaved edits there are lost.",
                    self.rel(&r.path),
                    if r.is_dir { " and everything in it" } else { "" }
                );
                cx.effects.push(Effect::Dialog(Dialog::confirm(DialogId::TreeDelete(r.path), "Delete", &msg, &["Delete", "Cancel"])));
            }
            TreeAction::CopyPath | TreeAction::CopyRelPath => {
                let Some(r) = row else { return };
                let text = if *a == TreeAction::CopyPath {
                    r.path.to_str().map(str::to_string)
                } else {
                    r.path.strip_prefix(&self.root).unwrap_or(&r.path).to_str().map(|s| {
                        let s = s.replace('\\', "/");
                        if s.is_empty() { ".".into() } else { s }
                    })
                };
                let Some(text) = text else {
                    cx.notify(Level::Warn, "Cannot copy the path: it is not valid UTF-8");
                    return;
                };
                cx.notify(Level::Info, format!("Copied {text}"));
                cx.effects.push(Effect::Clipboard(text));
            }
            TreeAction::ToggleHidden | TreeAction::ToggleIgnored => {
                let (h, i) = self.visibility();
                let (what, now) = if *a == TreeAction::ToggleHidden { ("Hidden", !h) } else { ("Ignored", !i) };
                if *a == TreeAction::ToggleHidden {
                    self.set_visibility(now, i);
                } else {
                    self.set_visibility(h, now);
                }
                let state = if now { "shown" } else { "hidden" };
                cx.notify(Level::Info, format!("{what} files {state} in the Project tree"));
                cx.effects.push(Effect::RefreshTree);
            }
            TreeAction::ContextMenu => {
                let (x, y) = match self.list.selected.checked_sub(self.list.offset) {
                    Some(vi) if row.is_some() && (vi as u16) < self.inner.height => {
                        let depth = row.as_ref().map_or(0, |r| r.depth) as u16;
                        (self.inner.x + depth * 2 + 2, self.inner.y + vi as u16)
                    }
                    _ => (self.inner.x + 2, self.inner.y),
                };
                cx.effects.push(Effect::ContextMenu(self.context_menu(row.as_ref(), x, y)));
            }
            _ => {}
        }
    }

    fn node_mut(&mut self, path: &Path) -> Option<&mut Node> {
        fn find<'a>(nodes: &'a mut [Node], path: &Path) -> Option<&'a mut Node> {
            for n in nodes.iter_mut() {
                if n.path == path {
                    return Some(n);
                }
                if n.is_dir
                    && path.starts_with(&n.path)
                    && let Some(c) = &mut n.children
                    && let Some(f) = find(c, path)
                {
                    return Some(f);
                }
            }
            None
        }
        find(&mut self.nodes, path)
    }

    /// Mark `path` expanded or collapsed. Nothing is read: returns true when
    /// a directory was expanded (cached children show until the refresh the
    /// caller asks for re-reads it).
    fn set_expanded(&mut self, path: &Path, expanded: bool) -> bool {
        let mut unread = false;
        if let Some(n) = self.node_mut(path) {
            if !n.is_dir {
                return false;
            }
            let was = n.expanded;
            n.expanded = expanded;
            unread = expanded && (!was || n.children.is_none());
        }
        if !expanded {
            self.prune_unreadable();
        }
        self.reflatten();
        unread
    }

    /// Keep read errors only for the root and the expanded directories.
    fn prune_unreadable(&mut self) {
        let keep: HashSet<PathBuf> = self.expanded_dirs().into_iter().collect();
        let root = self.root.clone();
        self.unreadable.retain(|p, _| *p == root || keep.contains(p));
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.list.selected)
    }

    /// Expand ancestors of `path` (reading nothing) and select it when its
    /// row is listed.
    pub fn select_path(&mut self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.root) else { return false };
        let mut cur = self.root.clone();
        let comps: Vec<_> = rel.components().collect();
        for (i, c) in comps.iter().enumerate() {
            cur.push(c);
            if i + 1 < comps.len() {
                self.set_expanded(&cur.clone(), true);
            }
        }
        if let Some(i) = self.rows.iter().position(|r| r.path == path) {
            self.list.select(i);
            true
        } else {
            false
        }
    }

    fn open_or_toggle(&mut self, cx: &mut Ctx) {
        let Some(r) = self.selected_row().cloned() else { return };
        if r.is_dir {
            if self.set_expanded(&r.path, !r.expanded) {
                cx.effects.push(Effect::RefreshTree);
            }
        } else {
            cx.effects.push(Effect::OpenOrResolve(r.path));
        }
    }

    /// With `files.preview_on_select`, asks for the selected file as the preview tab.
    fn preview_selected(&self, cx: &mut Ctx) {
        if !cx.config.files.preview_on_select {
            return;
        }
        if let Some(r) = self.selected_row().filter(|r| !r.is_dir) {
            cx.effects.push(Effect::PreviewFile(r.path.clone()));
        }
    }

    pub fn handle_action(&mut self, a: &TreeAction, cx: &mut Ctx) -> bool {
        let before = self.selected_row().map(|r| r.path.clone());
        let page = self.list.viewport.max(1);
        match a {
            TreeAction::Up => self.list.up(1),
            TreeAction::Down => self.list.down(1),
            TreeAction::PageUp => self.list.up(page),
            TreeAction::PageDown => self.list.down(page),
            TreeAction::Home => self.list.home(),
            TreeAction::End => self.list.end(),
            TreeAction::Expand => {
                if let Some(r) = self.selected_row().cloned() {
                    if r.is_dir && !r.expanded {
                        if self.set_expanded(&r.path, true) {
                            cx.effects.push(Effect::RefreshTree);
                        }
                    } else if r.is_dir {
                        self.list.down(1);
                    }
                }
            }
            TreeAction::Collapse => {
                if let Some(r) = self.selected_row().cloned() {
                    if r.is_dir && r.expanded {
                        self.set_expanded(&r.path, false);
                    } else {
                        self.go_parent();
                    }
                }
            }
            TreeAction::Parent => self.go_parent(),
            TreeAction::Toggle => {
                if let Some(r) = self.selected_row().cloned()
                    && r.is_dir
                    && self.set_expanded(&r.path, !r.expanded)
                {
                    cx.effects.push(Effect::RefreshTree);
                }
            }
            TreeAction::Open => self.open_or_toggle(cx),
            TreeAction::Refresh => cx.effects.push(Effect::RefreshTree),
            TreeAction::New
            | TreeAction::NewFile
            | TreeAction::NewDir
            | TreeAction::Rename
            | TreeAction::Delete
            | TreeAction::CopyPath
            | TreeAction::CopyRelPath
            | TreeAction::ToggleHidden
            | TreeAction::ToggleIgnored
            | TreeAction::ContextMenu => self.file_action(a, cx),
            TreeAction::SelectInProject | TreeAction::NewFromTemplate => return false,
        }
        if self.selected_row().map(|r| &r.path) != before.as_ref() {
            self.preview_selected(cx);
        }
        true
    }

    fn go_parent(&mut self) {
        let Some(r) = self.selected_row() else { return };
        let depth = r.depth;
        if depth == 0 {
            return;
        }
        let mut i = self.list.selected;
        while i > 0 {
            i -= 1;
            if self.rows[i].depth < depth {
                self.list.select(i);
                return;
            }
        }
    }

    pub fn handle_mouse(&mut self, m: &Mouse, _area: Rect, cx: &mut Ctx) -> bool {
        match m.kind {
            MouseEventKind::Down(MouseButton::Right) => {
                let row = self.list.hit(self.inner, m.x, m.y).map(|i| {
                    self.list.select(i);
                    self.rows[i].clone()
                });
                cx.effects.push(Effect::ContextMenu(self.context_menu(row.as_ref(), m.x, m.y)));
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(i) = self.list.hit(self.inner, m.x, m.y) else { return false };
                self.list.select(i);
                let r = self.rows[i].clone();
                let arrow_x = self.inner.x + (r.depth * 2) as u16;
                let on_arrow = r.is_dir && m.x >= arrow_x && m.x < arrow_x + 2;
                if m.clicks >= 2 || on_arrow {
                    if r.is_dir {
                        if self.set_expanded(&r.path, !r.expanded) {
                            cx.effects.push(Effect::RefreshTree);
                        }
                    } else {
                        cx.effects.push(Effect::OpenOrResolve(r.path));
                    }
                } else if m.clicks == 1 {
                    self.preview_selected(cx);
                }
                true
            }
            MouseEventKind::ScrollUp => {
                self.list.scroll(-3);
                true
            }
            MouseEventKind::ScrollDown => {
                self.list.scroll(3);
                true
            }
            _ => false,
        }
    }

    pub fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        focused: bool,
        theme: &Theme,
        git_status: Option<&HashMap<PathBuf, FileStatus>>,
    ) {
        let title = format!(" Project: {} ", self.root.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
        let block = tool_window_block(&title, focused, theme);
        let mut inner = block.inner(area);
        frame.render_widget(block, area);
        // Speed search: the typed text sits on the last row.
        if !self.filter.is_empty() && inner.height > 1 {
            inner.height -= 1;
            let style = if self.rows.is_empty() { theme.warn } else { theme.dim };
            let text = format!("Filter: {}", self.filter);
            frame.buffer_mut().set_stringn(inner.x, inner.bottom(), &text, inner.width as usize, style);
        }
        self.inner = inner;
        self.list.set_viewport(inner.height as usize);
        let screen = frame.buffer_mut();
        if self.rows.is_empty()
            && inner.height > 0
            && let Some(e) = self.unreadable.get(&self.root)
        {
            let text = format!("(cannot read: {e})");
            screen.set_stringn(inner.x, inner.y, &text, inner.width as usize, Style::default().fg(theme.fg).add_modifier(Modifier::DIM));
        }
        for (vi, i) in self.list.visible().enumerate() {
            let r = &self.rows[i];
            let y = inner.y + vi as u16;
            let selected = i == self.list.selected;
            let base = if selected {
                if focused { theme.list_selected } else { theme.list_selected_unfocused }
            } else {
                Style::default().fg(theme.fg)
            };
            if selected {
                screen.set_style(Rect::new(inner.x, y, inner.width, 1), base);
            }
            let indent = (r.depth * 2) as u16;
            let mut x = inner.x + indent;
            if x >= inner.right() {
                continue;
            }
            let glyph = if r.is_dir { if r.expanded { "▾ " } else { "▸ " } } else { "  " };
            screen.set_stringn(x, y, glyph, (inner.right() - x) as usize, base.add_modifier(Modifier::DIM));
            x += 2;
            if x < inner.right()
                && let Some((icon, style)) = crate::ui::file_icons::span(&r.name, r.is_dir, self.file_icons, base, theme)
            {
                screen.set_stringn(x, y, &icon, (inner.right() - x) as usize, style);
                x += 2;
            }
            let mut name_style = base;
            if let Some(st) = git_status.and_then(|m| m.get(&r.path)) {
                let s = st.style(theme);
                if let Some(fg) = s.fg {
                    name_style = name_style.fg(fg);
                }
            } else if r.is_dir {
                name_style = name_style.add_modifier(Modifier::BOLD);
            }
            if x < inner.right() {
                let (nx, _) = screen.set_stringn(x, y, &r.name, (inner.right() - x) as usize, name_style);
                if r.is_dir
                    && r.expanded
                    && let Some(e) = self.unreadable.get(&r.path)
                    && nx < inner.right()
                {
                    let text = format!(" (cannot read: {e})");
                    screen.set_stringn(nx, y, &text, (inner.right() - nx) as usize, name_style.add_modifier(Modifier::DIM));
                }
            }
        }
    }
}

/// Name prompt for a new file or directory in `dir`.
pub fn new_entry_dialog(dir: &Path, root: &Path, is_dir: bool) -> Dialog {
    let rel = dir.strip_prefix(root).unwrap_or(dir).display().to_string();
    let (title, what) = if is_dir { ("New Directory", "directory") } else { ("New File", "file") };
    let msg = format!("New {what} in {}/ (a/b creates folders too):", if rel.is_empty() { "." } else { &rel });
    Dialog::input(DialogId::TreeNew { dir: dir.to_path_buf(), is_dir }, title, &msg, "", "Create")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_tree(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-tree-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["a/deep", "b", "c"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in ["a/deep/x.txt", "a/one.txt", "b/two.txt", "c/three.txt", "z.txt"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        std::fs::canonicalize(&dir).unwrap()
    }

    /// Restores 0o755 on the locked path and removes the tree, also when an assert panics.
    #[cfg(unix)]
    struct Cleanup {
        locked: PathBuf,
        root: PathBuf,
    }

    #[cfg(unix)]
    impl Drop for Cleanup {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.locked, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn names(p: &ProjectPanel) -> Vec<String> {
        p.rows.iter().map(|r| format!("{}{}", "  ".repeat(r.depth), r.name)).collect()
    }

    #[test]
    fn reroot_drops_older_walks() {
        let a = tmp_tree("reroot-a");
        let b = std::env::temp_dir().join(format!("jetl-test-tree-reroot-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&b);
        std::fs::create_dir_all(&b).unwrap();
        for f in ["n.txt", "m.txt"] {
            std::fs::write(b.join(f), "").unwrap();
        }
        let b = std::fs::canonicalize(&b).unwrap();
        let mut p = ProjectPanel::new(a.clone(), false, false);
        assert_eq!(p.row_names(), ["a", "b", "c", "z.txt"]);

        // Part 1: the old root's rows vanish at once.
        p.reroot(b.clone());
        assert!(p.row_names().is_empty());
        assert_eq!(p.root(), b);

        // Part 2: two quick reroots, the older walk lands last.
        p.reroot(a.clone());
        let r1 = p.begin_refresh().unwrap();
        let l1 = r1.run();
        p.reroot(b.clone());
        let r2 = p.begin_refresh().unwrap();
        let l2 = r2.run();
        p.finish_refresh(r2.seq, l2);
        p.finish_refresh(r1.seq, l1);
        assert_eq!(p.row_names(), ["m.txt", "n.txt"]);

        // Part 3: a late walk of the same path, rerooted again, never overwrites the newer listing.
        p.reroot(a.clone());
        let r1 = p.begin_refresh().unwrap();
        let (l1, l1_again) = (r1.run(), r1.run());
        p.reroot(b.clone());
        std::fs::write(a.join("new.txt"), "").unwrap();
        p.reroot(a.clone());
        p.finish_refresh(r1.seq, l1);
        assert!(p.row_names().is_empty(), "stale walk merged: {:?}", p.row_names());
        let r3 = p.begin_refresh().unwrap();
        let l3 = r3.run();
        p.finish_refresh(r3.seq, l3);
        p.finish_refresh(r1.seq, l1_again);
        assert!(p.row_names().contains(&"new.txt".to_string()), "{:?}", p.row_names());

        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    /// A fresh temp dir with 20000 empty files and 200 directories.
    fn tmp_20k(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-tree-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        fill_20k(&dir);
        std::fs::canonicalize(&dir).unwrap()
    }

    /// Fill `dir` with 20000 empty files and 200 directories.
    fn fill_20k(dir: &Path) {
        for i in 0..200 {
            std::fs::create_dir(dir.join(format!("d{i:03}"))).unwrap();
        }
        for i in 0..20_000 {
            std::fs::write(dir.join(format!("f{i:05}.rs")), "").unwrap();
        }
    }

    fn median_ms(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    /// Prints the cost of building the tree over a 20200-entry directory:
    /// `sync` (the whole on-loop build through `ProjectPanel::new`, walk and merge
    /// in one call; a stand-in for the old reroot, not the old code), `walk` alone, and
    /// the `main thread` cost of a reroot now (the call, the request and the
    /// merge; the walk runs off the loop). Run in release:
    /// `cargo test --release --lib tree_reroot_20k_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tree_reroot_20k_timing() {
        use std::time::Instant;
        let root = tmp_20k("reroot");
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let (mut sync, mut walk) = (Vec::new(), Vec::new());
        for _ in 0..5 {
            let t = Instant::now();
            let (nodes, _) = read_children(&root, false, false);
            walk.push(ms(t));
            assert_eq!(nodes.len(), 20_200);
            let t = Instant::now();
            let p = ProjectPanel::new(root.clone(), false, false);
            sync.push(ms(t));
            assert_eq!(p.row_names().len(), 20_200);
        }
        eprintln!(
            "reroot 20k: on-loop build (walk and merge in one call) median {:.2} ms, walk median {:.2} ms",
            median_ms(sync),
            median_ms(walk)
        );
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let mut main_thread = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            p.reroot(root.clone());
            let req = p.begin_refresh().unwrap();
            let mut main = ms(t);
            let listing = req.run();
            let t = Instant::now();
            assert!(p.finish_refresh(req.seq, listing).is_none());
            main += ms(t);
            main_thread.push(main);
            assert_eq!(p.row_names().len(), 20_200);
        }
        eprintln!("reroot 20k: main thread median {:.2} ms", median_ms(main_thread));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Prints the main-thread cost of `reload_dir` and of a visibility
    /// change over a 20200-entry directory: the call, the request and the
    /// merge (`main thread`; the walk itself runs off the loop). Run in release:
    /// `cargo test --release --lib tree_reload_20k_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tree_reload_20k_timing() {
        use std::time::Instant;
        let root = tmp_20k("reload");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let (mut reload, mut visibility) = (Vec::new(), Vec::new());
        for i in 0..5 {
            let t = Instant::now();
            assert!(p.reload_dir(&root));
            let req = p.begin_refresh().unwrap();
            let mut main = ms(t);
            let listing = req.run();
            let t = Instant::now();
            assert!(p.finish_refresh(req.seq, listing).is_none());
            main += ms(t);
            reload.push(main);
            assert_eq!(p.row_names().len(), 20_200);

            let t = Instant::now();
            assert!(p.set_visibility(i % 2 == 0, false));
            let req = p.begin_refresh().unwrap();
            let mut main = ms(t);
            let listing = req.run();
            let t = Instant::now();
            assert!(p.finish_refresh(req.seq, listing).is_none());
            main += ms(t);
            visibility.push(main);
            assert_eq!(p.row_names().len(), 20_200);
        }
        eprintln!("reload_dir 20k: main thread median {:.2} ms", median_ms(reload));
        eprintln!("visibility 20k: main thread median {:.2} ms", median_ms(visibility));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Prints the main-thread cost of expanding a 20200-entry folder, and of
    /// session `expand_paths` for it: the call, the request and the merge
    /// (`after`; the walk itself runs off the loop). Run in release:
    /// `cargo test --release --lib tree_expand_20k_timing -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn tree_expand_20k_timing() {
        use std::time::Instant;
        let root = std::env::temp_dir().join(format!("jetl-test-tree-expand-20k-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("big")).unwrap();
        fill_20k(&root.join("big"));
        let root = std::fs::canonicalize(&root).unwrap();
        let big = root.join("big");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        let (mut before, mut expand, mut restore) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..5 {
            // `before`: the read that expand and session restore did on the loop.
            let t = Instant::now();
            assert_eq!(read_children(&big, false, false).0.len(), 20_200);
            before.push(ms(t));
            p.set_expanded(&big, false);
            p.node_mut(&big).unwrap().children = None;
            let t = Instant::now();
            assert!(p.set_expanded(&big, true));
            let req = p.begin_refresh().unwrap();
            let mut main = ms(t);
            let listing = req.run();
            let t = Instant::now();
            assert!(p.finish_refresh(req.seq, listing).is_none());
            main += ms(t);
            expand.push(main);
            assert_eq!(p.row_names().len(), 20_201);

            let mut q = ProjectPanel::new(root.clone(), false, false);
            let t = Instant::now();
            assert!(q.expand_paths(std::slice::from_ref(&big)));
            let req = q.begin_refresh().unwrap();
            let mut main = ms(t);
            let listing = req.run();
            let t = Instant::now();
            assert!(q.finish_refresh(req.seq, listing).is_none());
            main += ms(t);
            restore.push(main);
            assert_eq!(q.row_names().len(), 20_201);
        }
        eprintln!("before tree expand and session expand_paths 20k: main thread median {:.2} ms", median_ms(before));
        eprintln!("after tree expand 20k: main thread median {:.2} ms", median_ms(expand));
        eprintln!("after tree session expand_paths 20k: main thread median {:.2} ms", median_ms(restore));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reveal_queued_during_a_walk_keeps_the_earlier_selection() {
        let root = tmp_tree("reveal-during-walk");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let target = root.join("a/deep/x.txt");
        assert!(p.select_when_listed(&target));
        let first = p.begin_refresh().unwrap();
        // Another reveal is queued while the first walk runs.
        assert!(p.expand_paths(&[root.join("b")]));
        let listing = first.run();
        let next = p.finish_refresh(first.seq, listing);
        assert!(next.is_none());
        let second = p.begin_refresh().unwrap();
        let listing = second.run();
        assert!(p.finish_refresh(second.seq, listing).is_none());
        assert_eq!(p.selected_row().map(|r| r.path.clone()), Some(target));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_expand_that_queues_nothing_leaves_the_waiting_selection() {
        let root = tmp_tree("expand-nothing");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let target = root.join("a/new.txt");
        assert!(p.select_when_listed(&target));
        let walk = p.begin_refresh().unwrap();
        std::fs::write(&target, "x").unwrap();
        // A restore with only the root queues nothing and asks for no refresh.
        assert!(!p.expand_paths(std::slice::from_ref(&root)));
        let listing = walk.run();
        assert!(p.finish_refresh(walk.seq, listing).is_none());
        assert_eq!(p.selected_row().map(|r| r.path.clone()), Some(target));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlinks_list_as_directories() {
        use std::os::unix::fs::symlink;
        let root = tmp_tree("symlinks");
        symlink(root.join("b"), root.join("link")).unwrap();
        symlink(root.join("z.txt"), root.join("zlink.txt")).unwrap();
        symlink(root.join("missing"), root.join("dangling")).unwrap();
        let mut p = ProjectPanel::new(root.clone(), false, false);
        assert_eq!(names(&p), ["a", "b", "c", "link", "dangling", "z.txt", "zlink.txt"]);
        assert!(p.rows.iter().find(|r| r.name == "link").unwrap().is_dir);
        assert!(!p.rows.iter().any(|r| r.name == "dangling" && r.is_dir));
        assert!(!p.rows.iter().any(|r| r.name == "zlink.txt" && r.is_dir));
        assert!(p.select_when_listed(&root.join("link/two.txt")));
        p.refresh();
        let n = names(&p);
        let i = n.iter().position(|s| s == "link").unwrap();
        assert_eq!(n[i + 1], "  two.txt");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_folder_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp_tree("locked");
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let _cleanup = Cleanup { locked: locked.clone(), root: root.clone() };
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            return;
        }
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.expand_paths(std::slice::from_ref(&locked));
        p.refresh();
        let err = p.unreadable.get(&locked).expect("unreadable recorded");
        assert!(err.contains("Permission denied"), "{err}");
        let theme = Theme::default();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 10)).unwrap();
        let buf = term.draw(|f| p.render(f, Rect::new(0, 0, 60, 10), true, &theme, None)).unwrap().buffer.clone();
        let y = 1 + p.rows.iter().position(|r| r.path == locked).unwrap() as u16;
        let line: String = (1..59).map(|x| buf[(x, y)].symbol()).collect();
        assert!(line.contains("(cannot read: "), "{line}");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.refresh();
        assert!(p.unreadable.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reexpanded_unreadable_folder_drops_old_children() {
        // Mutation caught: `set_expanded` returning `expanded && children.is_none()` (base code,
        // no refresh on re-expand, old children stay).
        use std::os::unix::fs::PermissionsExt;
        let root = tmp_tree("relock");
        let a = root.join("a");
        let _cleanup = Cleanup { locked: a.clone(), root: root.clone() };
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.expand_paths(std::slice::from_ref(&a));
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "  one.txt", "b", "c", "z.txt"]);
        assert!(!p.set_expanded(&a, false));
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&a).is_ok() {
            return;
        }
        assert!(p.set_expanded(&a, true));
        p.refresh();
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        let err = p.unreadable.get(&a).expect("unreadable recorded");
        assert!(err.contains("Permission denied"), "{err}");
        p.set_expanded(&a, false);
        assert!(!p.unreadable.contains_key(&a));
    }

    #[test]
    fn deleted_expanded_folder_leaves_no_unreadable_entry() {
        // Mutation caught: `prune_unreadable` called before `merge_listing` in `merge_refresh`
        // (a deleted expanded directory keeps its entry). Needs no permission change.
        let root = tmp_tree("deleted");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.expand_paths(&[root.join("b")]);
        p.refresh();
        std::fs::remove_dir_all(root.join("b")).unwrap();
        p.refresh();
        assert!(p.unreadable.is_empty(), "{:?}", p.unreadable);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_root_says_so() {
        // Mutations caught: the root-error draw block deleted (base code), and the block
        // checking `unreadable.is_empty()` instead of the root key.
        use std::os::unix::fs::PermissionsExt;
        let root = tmp_tree("locked-root");
        let _cleanup = Cleanup { locked: root.clone(), root: root.clone() };
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&root).is_ok() {
            return;
        }
        let mut p = ProjectPanel::new(root.clone(), false, false);
        assert!(p.rows.is_empty());
        assert!(p.unreadable.contains_key(&root));
        let theme = Theme::default();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 10)).unwrap();
        let mut row = |p: &mut ProjectPanel| -> String {
            let buf = term.draw(|f| p.render(f, Rect::new(0, 0, 60, 10), true, &theme, None)).unwrap().buffer.clone();
            (1..59).map(|x| buf[(x, 1)].symbol()).collect()
        };
        let line = row(&mut p);
        assert!(line.contains("(cannot read: "), "{line}");
        assert!(line.contains("Permission denied"), "{line}");
        p.filter = "q".into();
        p.reflatten();
        let line = row(&mut p);
        assert!(line.contains("(cannot read: "), "{line}");
        let err = p.unreadable.remove(&root).unwrap();
        p.unreadable.insert(root.join("nested"), err);
        let line = row(&mut p);
        assert!(!line.contains("cannot read"), "{line}");
    }

    #[test]
    fn renaming_an_expanded_folder_keeps_it_open() {
        let root = tmp_tree("rename-open");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.expand_paths(&[root.join("a/deep")]);
        p.refresh();
        std::fs::rename(root.join("a"), root.join("r")).unwrap();
        assert!(p.follow_rename(&root.join("a"), &root.join("r")));
        p.refresh();
        assert_eq!(p.expanded_dirs(), [root.join("r"), root.join("r/deep")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_paths_refuse_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;
        let root = tmp_tree("copy-bad");
        let bad = root.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
        std::fs::write(&bad, "").unwrap();
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.refresh();
        assert!(p.select_path(&bad));
        for a in [TreeAction::CopyPath, TreeAction::CopyRelPath] {
            let effects = crate::ctx::with_cx(|cx| {
                p.handle_action(&a, cx);
            });
            assert!(!effects.iter().any(|e| matches!(e, Effect::Clipboard(_))), "{a:?}");
            assert!(
                effects.iter().any(|e| matches!(e, Effect::Notify(Level::Warn, m) if m == "Cannot copy the path: it is not valid UTF-8")),
                "{a:?}: {effects:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn moving_onto_a_file_asks_for_a_preview_only_with_the_key_on() {
        let root = tmp_tree("preview-key");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.refresh();
        let mut t = crate::ctx::TestCtx::new();
        t.config.files.preview_on_select = true;
        let fx = t.run(|cx| {
            p.handle_action(&TreeAction::End, cx);
        });
        assert!(matches!(fx.as_slice(), [Effect::PreviewFile(f)] if *f == root.join("z.txt")), "{fx:?}");
        let fx = t.run(|cx| {
            p.handle_action(&TreeAction::End, cx);
        });
        assert!(fx.is_empty(), "{fx:?}");
        let fx = t.run(|cx| {
            p.handle_action(&TreeAction::Up, cx);
        });
        assert!(fx.is_empty(), "{fx:?}");
        t.config.files.preview_on_select = false;
        for a in [TreeAction::Home, TreeAction::End] {
            let fx = t.run(|cx| {
                p.handle_action(&a, cx);
            });
            assert!(fx.is_empty(), "{a:?}: {fx:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_single_click_on_a_file_asks_for_a_preview() {
        let root = tmp_tree("preview-click");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.refresh();
        let theme = Theme::default();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8)).unwrap();
        term.draw(|f| p.render(f, Rect::new(0, 0, 24, 8), true, &theme, None)).unwrap();
        let mut t = crate::ctx::TestCtx::new();
        t.config.files.preview_on_select = true;
        let click = |p: &mut ProjectPanel, y: u16, clicks: u8| {
            let m = Mouse { kind: MouseEventKind::Down(MouseButton::Left), x: 3, y, clicks, mods: crossterm::event::KeyModifiers::NONE };
            t.run(|cx| {
                p.handle_mouse(&m, Rect::new(0, 0, 24, 8), cx);
            })
        };
        let fx = click(&mut p, 4, 1);
        assert!(matches!(fx.as_slice(), [Effect::PreviewFile(f)] if *f == root.join("z.txt")), "{fx:?}");
        let fx = click(&mut p, 4, 2);
        assert!(matches!(fx.as_slice(), [Effect::OpenOrResolve(f)] if *f == root.join("z.txt")), "{fx:?}");
        let fx = click(&mut p, 2, 1);
        assert!(fx.is_empty(), "{fx:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn render_draws_file_icons() {
        let root = tmp_tree("icons");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let theme = Theme::default();
        let row = |buf: &ratatui::buffer::Buffer, y: u16| -> String {
            (1..23).map(|x| buf[(x, y)].symbol()).collect::<String>().trim_end().to_string()
        };
        for (mode, dir_row, file_row) in [
            (FileIcons::None, "▸ a", "  z.txt"),
            (FileIcons::Ascii, "▸ / a", "  - z.txt"),
            (FileIcons::Nerd, "▸ \u{f07b} a", "  \u{f15b} z.txt"),
        ] {
            p.file_icons = mode;
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8)).unwrap();
            let buf = term.draw(|f| p.render(f, Rect::new(0, 0, 24, 8), true, &theme, None)).unwrap().buffer.clone();
            assert_eq!(row(&buf, 1), dir_row, "{mode:?}");
            assert_eq!(row(&buf, 4), file_row, "{mode:?}");
            if mode == FileIcons::Ascii {
                assert_eq!(buf[(3, 1)].symbol(), "/");
                assert_eq!(buf[(3, 1)].fg, theme.capture_style("module").unwrap().fg.unwrap());
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refresh_keeps_expansion_and_selected_path() {
        let root = tmp_tree("keep");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.select_when_listed(&root.join("a/deep/x.txt"));
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "    x.txt", "  one.txt", "b", "c", "z.txt"]);
        // A new entry sorts in above the selection.
        std::fs::write(root.join("a/deep/w.txt"), "").unwrap();
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "    w.txt", "    x.txt", "  one.txt", "b", "c", "z.txt"]);
        assert_eq!(p.selected_row().unwrap().path, root.join("a/deep/x.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reveal_lists_every_level_in_one_walk() {
        let root = tmp_tree("reveal");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let x = root.join("a/deep/x.txt");
        assert!(p.select_when_listed(&x));
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "    x.txt", "  one.txt", "b", "c", "z.txt"]);
        assert_eq!(p.selected_row().unwrap().path, x);
        assert!(!p.select_when_listed(&x), "listed: selected at once");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expand_paths_and_visibility_keep_folders_open() {
        let root = tmp_tree("expand");
        std::fs::create_dir_all(root.join("a/.dot")).unwrap();
        let mut p = ProjectPanel::new(root.clone(), false, false);
        // Children before parents, a file and a missing folder are fine.
        assert!(p.expand_paths(&[root.join("a/deep"), root.join("a"), root.join("z.txt"), root.join("b/gone"), root.join("c")]));
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "    x.txt", "  one.txt", "b", "c", "  three.txt", "z.txt"]);
        assert_eq!(p.expanded_dirs(), [root.join("a"), root.join("a/deep"), root.join("c")]);
        p.set_visibility(true, false);
        p.refresh();
        assert_eq!(names(&p), ["a", "  .dot", "  deep", "    x.txt", "  one.txt", "b", "c", "  three.txt", "z.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn expand_waits_for_the_walk() {
        let root = tmp_tree("expand-wait");
        let (a, b) = (root.join("a"), root.join("b"));
        let mut p = ProjectPanel::new(root.clone(), false, false);
        assert!(p.set_expanded(&a, true));
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        assert!(p.rows.iter().find(|r| r.name == "a").unwrap().expanded);
        p.refresh();
        assert_eq!(names(&p), ["a", "  deep", "  one.txt", "b", "c", "z.txt"]);
        assert!(!p.set_expanded(&a, false));
        assert!(p.set_expanded(&a, true), "cached children show and a refresh re-reads them");
        assert_eq!(names(&p), ["a", "  deep", "  one.txt", "b", "c", "z.txt"]);
        assert!(p.set_expanded(&b, true));
        let req = p.begin_refresh().unwrap();
        let l = req.run();
        p.set_expanded(&b, false);
        assert!(p.finish_refresh(req.seq, l).is_none());
        let n = p.node_mut(&b).unwrap();
        assert!(!n.expanded && n.children.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reload_and_visibility_wait_for_the_walk() {
        let root = tmp_tree("wait");
        std::fs::write(root.join(".dot"), "").unwrap();
        let mut p = ProjectPanel::new(root.clone(), false, false);
        std::fs::write(root.join("n.txt"), "").unwrap();
        assert!(p.reload_dir(&root));
        assert!(!p.row_names().contains(&"n.txt".to_string()));
        p.select_when_listed(&root.join("n.txt"));
        p.refresh();
        assert!(p.row_names().contains(&"n.txt".to_string()));
        assert_eq!(p.selected_row().map(|r| r.name.clone()).as_deref(), Some("n.txt"));
        assert!(!p.reload_dir(&root.join("a")), "a is collapsed");
        // A walk requested before a visibility change is dropped.
        let old = p.begin_refresh().unwrap();
        let l = old.run();
        assert!(p.set_visibility(true, false));
        assert!(p.begin_refresh().is_none());
        let next = p.finish_refresh(old.seq, l).unwrap();
        assert!(!p.row_names().contains(&".dot".to_string()));
        assert!(p.finish_refresh(next.seq, next.run()).is_none());
        assert!(p.row_names().contains(&".dot".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn listing_fills_unread_and_collapsed_folders() {
        let root = tmp_tree("fill");
        let b = root.join("b");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        p.node_mut(&b).unwrap().expanded = true;
        p.reflatten();
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        p.refresh();
        assert_eq!(names(&p), ["a", "b", "  two.txt", "c", "z.txt"]);
        let req = p.begin_refresh().unwrap();
        let l = req.run();
        p.set_expanded(&b, false);
        p.node_mut(&b).unwrap().children = None;
        assert!(p.finish_refresh(req.seq, l).is_none());
        let n = p.node_mut(&b).unwrap();
        assert!(!n.expanded && n.children.is_some());
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refreshes_coalesce_and_late_results_merge_safely() {
        let root = tmp_tree("late");
        let mut p = ProjectPanel::new(root.clone(), false, false);
        let first = p.begin_refresh().unwrap();
        let first_listing = first.run();
        // Expanded while the walk runs: keeps the children it loaded.
        assert!(!p.select_path(&root.join("b/two.txt")), "b is expanded, not read yet");
        assert!(p.begin_refresh().is_none(), "one walk at a time");
        std::fs::write(root.join("b/new.txt"), "").unwrap();
        let second = p.finish_refresh(first.seq, first_listing).expect("the held-back refresh runs next");
        assert_eq!(names(&p), ["a", "b", "c", "z.txt"]);
        assert!(p.finish_refresh(second.seq, second.run()).is_none());
        assert_eq!(names(&p), ["a", "b", "  new.txt", "  two.txt", "c", "z.txt"]);
        // An older listing arriving late (its request was presumed lost) is ignored.
        assert!(!p.merge_refresh(first.seq, DirListing::default()));
        assert_eq!(names(&p), ["a", "b", "  new.txt", "  two.txt", "c", "z.txt"]);
        // A listing without `c` (requested before it was expanded) leaves it.
        let req = p.begin_refresh().unwrap();
        p.select_path(&root.join("c/three.txt"));
        p.finish_refresh(req.seq, req.run());
        assert_eq!(names(&p), ["a", "b", "  new.txt", "  two.txt", "c", "z.txt"]);
        p.refresh();
        assert_eq!(names(&p), ["a", "b", "  new.txt", "  two.txt", "c", "  three.txt", "z.txt"]);
        assert!(p.lists(&root.join("c")) && p.lists(&root) && !p.lists(&root.join("a")));
        let _ = std::fs::remove_dir_all(&root);
    }
}
