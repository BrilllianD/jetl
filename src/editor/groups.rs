//! Tab groups: each pane of the split editor shows its own tabs, each tab
//! a view of a buffer in `Editor::buffers`. One buffer can have a view in
//! several groups (at most one per group).

use ratatui::layout::Rect;

use super::buffer::Buffer;
use super::buffer::BufferId;
use super::find::FindHit;
use super::preview::{MarkdownMode, MdFace, Side};
use super::selection::{Selection, line_col_to_pos};
use super::split::{Axis, MIN_GROUP_H, MIN_GROUP_W, SplitNode};
use super::view_state::{Parked, ViewState};
use super::{Editor, nav_pos};
use crate::actions::{Action, EditorAction};
use crate::ctx::Ctx;
use crate::event::{Effect, Level};
use crate::session::{SessionNode, SessionSplits};
use crate::ui::dialog::{Dialog, DialogId};
use crate::ui::menu::{ContextMenu, MenuItem};
use crate::ui::tabs::{TabHit, TabHits};

pub type GroupId = u32;

/// A tab: a buffer shown in a group.
#[derive(Debug)]
pub struct View {
    pub id: BufferId,
    /// The view's caret, scroll and find bar while another view of the
    /// buffer is live; `None` while this one is (its state is then
    /// `Buffer::view`).
    pub parked: Option<Parked>,
    /// Pinned tabs come first in their group's tab bar and survive close
    /// others, close all but pinned and the tab limit.
    pub pinned: bool,
    /// The Markdown face of this tab: its preview buffer, which has no view
    /// of its own, and the mode and side shown. `None`: Source mode.
    pub md: Option<MdFace>,
}

/// One pane of the editor: a tab bar over a text view.
#[derive(Debug)]
pub struct TabGroup {
    pub id: GroupId,
    /// The tabs in bar order; pinned ones first.
    pub views: Vec<View>,
    /// Slot of the shown tab in `views`.
    pub active: Option<usize>,
    /// Buffer ids of this group's tabs, most recently shown first; closing
    /// the shown tab shows the next one here.
    pub mru: Vec<BufferId>,
    /// Tab bar hit rects by slot, as last drawn.
    pub tab_hits: TabHits,
    pub tab_scroll: usize,
    /// The tab bar as last drawn (no rows in zen mode).
    pub tab_area: Rect,
    /// The text cells of the view as last drawn (mouse mapping, page size).
    pub text_area: Rect,
    /// The whole group (tab bar, find bar and text view) as last drawn.
    pub last_area: Rect,
    pub find_area: Rect,
    /// The breadcrumb row as last drawn (`Rect::default()` when none); never part of `text_area`.
    pub crumbs_area: Rect,
    /// The crumbs' cells in the breadcrumb row as last drawn, with their symbols' names (a press goes there).
    pub(super) crumb_hits: Vec<super::breadcrumbs::CrumbHit>,
    /// Sticky scroll's pinned rows as last drawn (`editor.sticky_scroll`).
    pub(crate) sticky: super::sticky::Sticky,
    pub(super) find_hits: Vec<(FindHit, Rect)>,
    /// The screen cell of the caret as last drawn (`None` when it is
    /// scrolled out of view); popups at the caret anchor there.
    pub caret_cell: Option<(u16, u16)>,
    /// The unfocused pane of a drawn Split tab: its buffer and text rect as
    /// last drawn; `None` unless the shown tab is a drawn Split.
    pub aside: Option<(BufferId, Rect)>,
}

impl TabGroup {
    pub fn new(id: GroupId) -> Self {
        Self {
            id,
            views: Vec::new(),
            active: None,
            mru: Vec::new(),
            tab_hits: TabHits::default(),
            tab_scroll: 0,
            tab_area: Rect::default(),
            text_area: Rect::default(),
            last_area: Rect::default(),
            find_area: Rect::default(),
            crumbs_area: Rect::default(),
            crumb_hits: Vec::new(),
            sticky: Default::default(),
            find_hits: Vec::new(),
            caret_cell: None,
            aside: None,
        }
    }

    /// The body (below the tab bar) as `render_group` last got it.
    pub fn body(&self) -> Rect {
        let top = self.tab_area.height.min(self.last_area.height);
        Rect::new(self.last_area.x, self.last_area.y + top, self.last_area.width, self.last_area.height - top)
    }

    /// `[source, separator, preview]` of the drawn Split tab, else `None`.
    pub fn split_rects(&self) -> Option<[Rect; 3]> {
        self.aside?;
        super::preview::split_panes(self.body())
    }

    /// The last drawn `aside`, only while it still belongs to the shown tab
    /// in Split mode: its preview on the Source side, the tab itself on the
    /// Preview side. After a tab or mode change and before the next draw it is
    /// stale, and nothing may act on it.
    fn live_aside(&self) -> Option<(BufferId, Rect)> {
        let aside = self.aside?;
        let v = self.views.get(self.active?)?;
        let f = v.md.as_ref().filter(|f| f.mode == MarkdownMode::Split)?;
        let want = if f.side == Side::Source { f.preview } else { v.id };
        (aside.0 == want).then_some(aside)
    }

    /// The unfocused pane of a drawn Split tab: its buffer and the whole pane
    /// rect (gutter included).
    pub fn aside_pane(&self) -> Option<(BufferId, Rect)> {
        let (id, _) = self.live_aside()?;
        let side = self.views.get(self.active?)?.md.as_ref()?.side;
        let rects = self.split_rects()?;
        Some((id, if side == Side::Source { rects[2] } else { rects[0] }))
    }

    /// Hand focus to the other pane of a drawn Split tab: the sides swap, and
    /// so do `text_area` and the `aside` rect. Hit rects of the old pane go.
    pub fn flip_side(&mut self) {
        let Some((_, other)) = self.live_aside() else { return };
        let Some(slot) = self.active else { return };
        let Some(was) = self.active_id() else { return };
        let Some(md) = self.views.get_mut(slot).and_then(|v| v.md.as_mut()) else { return };
        md.side = if md.side == Side::Source { Side::Preview } else { Side::Source };
        self.aside = Some((was, self.text_area));
        self.text_area = other;
        self.caret_cell = None;
        self.find_area = Rect::default();
        self.find_hits.clear();
        self.crumbs_area = Rect::default();
        self.crumb_hits.clear();
        self.sticky.rows.clear();
    }

    pub fn slot_of(&self, id: BufferId) -> Option<usize> {
        self.views.iter().position(|v| v.id == id)
    }

    /// The buffer keys go to: the preview of a faced tab on its preview
    /// side, else the shown tab's own buffer.
    pub fn active_id(&self) -> Option<BufferId> {
        let v = self.views.get(self.active?)?;
        match &v.md {
            Some(f) if f.side == Side::Preview => Some(f.preview),
            _ => Some(v.id),
        }
    }

    /// The buffer of the shown tab itself (its identity), whatever side a
    /// Markdown face has focus on.
    pub fn tab_id(&self) -> Option<BufferId> {
        self.views.get(self.active?).map(|v| v.id)
    }

    /// Pinned tabs are always the first ones.
    pub fn pinned_count(&self) -> usize {
        self.views.iter().take_while(|v| v.pinned).count()
    }

    /// The slots tab `slot` may move to: pinned tabs stay among the pinned
    /// ones, the others after them.
    pub fn pin_range(&self, slot: usize) -> std::ops::Range<usize> {
        let n = self.pinned_count();
        if self.views.get(slot).is_some_and(|v| v.pinned) { 0..n } else { n..self.views.len() }
    }

    /// Note that buffer `id` was shown here.
    pub fn touch(&mut self, id: BufferId) {
        self.mru.retain(|x| *x != id);
        self.mru.insert(0, id);
    }

    /// Where tab `slot` goes when closed: the most recently shown other
    /// tab, else the one that takes its place.
    pub fn next_after_close(&self, slot: usize) -> Option<usize> {
        let id = self.views.get(slot)?.id;
        let n = self.views.len() - 1;
        if n == 0 {
            return None;
        }
        let pick =
            self.mru.iter().filter(|x| **x != id).find_map(|x| self.slot_of(*x)).unwrap_or(if slot < n { slot + 1 } else { slot - 1 });
        // Slots after the closed one shift down.
        Some(if pick > slot { pick - 1 } else { pick })
    }

    /// Move tab `from` to slot `to` (clamped), keeping the shown tab.
    /// Returns the new slot.
    pub fn move_tab(&mut self, from: usize, to: usize) -> usize {
        let to = to.min(self.views.len().saturating_sub(1));
        if from == to || from >= self.views.len() {
            return from;
        }
        let v = self.views.remove(from);
        self.views.insert(to, v);
        self.active = self.active.map(|a| match a {
            a if a == from => to,
            a if from < a && a <= to => a - 1,
            a if to <= a && a < from => a + 1,
            a => a,
        });
        to
    }
}

/// What is under the pointer in the editor area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorHit {
    /// The bar of the split with this preorder index.
    Splitter(usize),
    Tab(GroupId, TabHit),
    /// A tab bar off the tabs.
    Strip(GroupId),
    /// A group's find bar or text.
    Body(GroupId),
    /// The conflict resolver's header row, on a button or not.
    MergeHeader(Option<crate::actions::MergeAction>),
}

/// The slot a tab dropped at column `x` of `group`'s bar takes: before the
/// tab under the left half, after the one under the right half, at the end
/// past the last tab.
fn slot_under(group: &TabGroup, x: u16) -> usize {
    match group.tab_hits.tab_at_x(x).and_then(|i| group.tab_hits.rect_of(i).map(|r| (i, r))) {
        Some((i, r)) if x >= r.x + r.width / 2 => i + 1,
        Some((i, _)) => i,
        None => group.views.len(),
    }
}

/// The name a tab shows: the buffer's, with the mode named while a
/// Markdown tab shows only its preview.
pub(super) fn tab_label<'a>(v: &View, b: &'a Buffer) -> std::borrow::Cow<'a, str> {
    match &v.md {
        Some(f) if f.mode == MarkdownMode::Preview => format!("{} · Preview", b.name).into(),
        _ => std::borrow::Cow::Borrowed(&b.name),
    }
}

/// Take tab `slot` out of `group`; a shown tab hands over to the next one
/// ([`TabGroup::next_after_close`]).
pub(super) fn remove_view(group: &mut TabGroup, slot: usize) -> View {
    let was_active = group.active == Some(slot);
    let next = group.next_after_close(slot);
    let v = group.views.remove(slot);
    group.mru.retain(|x| *x != v.id);
    group.active = match group.active {
        _ if was_active => next,
        Some(a) if a > slot => Some(a - 1),
        a => a,
    };
    v
}

impl Editor {
    pub(super) fn group_index(&self, g: GroupId) -> Option<usize> {
        self.groups.iter().position(|x| x.id == g)
    }

    pub fn group(&self, g: GroupId) -> Option<&TabGroup> {
        self.groups.iter().find(|x| x.id == g)
    }

    pub(super) fn group_mut(&mut self, g: GroupId) -> Option<&mut TabGroup> {
        self.groups.iter_mut().find(|x| x.id == g)
    }

    /// The group keys go to; it always exists.
    pub fn focused_group(&self) -> &TabGroup {
        self.group(self.focused).expect("focused group exists")
    }

    pub(super) fn focused_group_mut(&mut self) -> &mut TabGroup {
        let g = self.focused;
        self.group_mut(g).expect("focused group exists")
    }

    /// Index in `buffers` of the focused group's shown tab.
    pub fn active(&self) -> Option<usize> {
        self.focused_group().active_id().and_then(|id| self.index_of_id(id))
    }

    /// Index in `buffers` of the focused group's shown tab itself, not the
    /// preview a Markdown face shows in its place.
    pub fn tab_index(&self) -> Option<usize> {
        self.focused_group().tab_id().and_then(|id| self.index_of_id(id))
    }

    /// The group and slot whose tab has `preview` as its Markdown face.
    pub fn face_of(&self, preview: BufferId) -> Option<(GroupId, usize)> {
        self.groups.iter().find_map(|g| Some((g.id, g.views.iter().position(|v| v.md.as_ref().is_some_and(|f| f.preview == preview))?)))
    }

    /// The focused group's text cells as last drawn.
    pub fn text_area(&self) -> Rect {
        self.focused_group().text_area
    }

    /// The gutter cells of each group as last drawn: what lies left of the
    /// text. Empty for a group with no gutter (no tab, a diff tab), and left out.
    pub fn gutter_rects(&self) -> Vec<Rect> {
        self.groups
            .iter()
            .map(|g| Rect::new(g.last_area.x, g.text_area.y, g.text_area.x.saturating_sub(g.last_area.x), g.text_area.height))
            .filter(|r| !r.is_empty())
            .collect()
    }

    /// The focused group's caret cell as last drawn; popups at the caret
    /// anchor there.
    pub fn caret_cell(&self) -> Option<(u16, u16)> {
        self.focused_group().caret_cell
    }

    /// Number of tabs showing buffer `id`, over all groups.
    pub(super) fn view_count(&self, id: BufferId) -> usize {
        self.groups.iter().filter(|g| g.slot_of(id).is_some()).count()
    }

    /// Buffers with a pinned tab in some group.
    pub fn pinned_ids(&self) -> Vec<BufferId> {
        self.session_layout().0.iter().flat_map(|g| g.views.iter().filter(|v| v.pinned).map(|v| v.id)).collect()
    }

    /// The splitter, tab, tab bar or group body at `x`, `y`, as last drawn.
    pub fn hit_test(&self, x: u16, y: u16) -> Option<EditorHit> {
        let p = ratatui::layout::Position::new(x, y);
        if let Some(a) = self.merge_header_hit(x, y) {
            return Some(EditorHit::MergeHeader(a));
        }
        if let Some(s) = self.splitters.iter().find(|s| s.rect.contains(p)) {
            return Some(EditorHit::Splitter(s.node));
        }
        let g = self.groups.iter().find(|g| g.last_area.contains(p))?;
        Some(match g.tab_hits.hit(x, y) {
            Some(h) => EditorHit::Tab(g.id, h),
            None if g.tab_area.contains(p) => EditorHit::Strip(g.id),
            None => EditorHit::Body(g.id),
        })
    }

    /// A drag of the bar of split `node` to `x`, `y`.
    pub fn drag_splitter(&mut self, node: usize, x: u16, y: u16) {
        if let Some(s) = self.splitters.iter().find(|s| s.node == node) {
            self.tree.set_ratio(node, s.ratio_at(x, y));
        }
    }

    /// Buffer indices in tab order: the groups in layout order, each buffer
    /// once (the layout the resolver put aside while it is open).
    pub fn tab_order(&self) -> Vec<usize> {
        let (groups, tree, _) = self.session_layout();
        let mut out = Vec::new();
        for g in tree.leaves().into_iter().filter_map(|g| groups.iter().find(|x| x.id == g)) {
            for v in &g.views {
                if let Some(i) = self.index_of_id(v.id).filter(|i| !out.contains(i)) {
                    out.push(i);
                }
            }
        }
        out
    }

    /// Show buffer `i` in the focused group, remembering the position left
    /// for back/forward.
    pub(super) fn activate_index(&mut self, i: usize) {
        if i >= self.buffers.len() {
            return;
        }
        if self.active() != Some(i)
            && let Some(here) = self.active_buffer().map(nav_pos)
        {
            self.nav.push(here);
        }
        self.set_active(i);
    }

    pub fn activate(&mut self, i: usize, _cx: &mut Ctx) {
        self.activate_index(i);
    }

    /// [`Editor::activate_index`] without touching the history: its tab in
    /// the focused group, else a new tab there. A diff tab has one view, so
    /// the group that shows it takes focus instead.
    pub(super) fn set_active(&mut self, i: usize) {
        let Some(id) = self.buffers.get(i).map(|b| b.id) else { return };
        // A diff tab has one view: the group that shows it takes focus.
        if let Some(g) = self.diff_home(id) {
            self.focus_group(g);
            if let Some(s) = self.focused_group().slot_of(id) {
                self.show(s);
            }
            return;
        }
        // A faced preview has no view: its tab shows, on the preview side.
        if let Some((g, slot)) = self.face_of(id) {
            self.focus_group(g);
            self.show(slot);
            if let Some(f) = self.group_mut(g).and_then(|gr| gr.views.get_mut(slot)).and_then(|v| v.md.as_mut()) {
                f.side = Side::Preview;
            }
            return;
        }
        let g = self.focused;
        let slot = match self.focused_group().slot_of(id) {
            Some(s) => s,
            None => self.add_view(g, id),
        };
        self.show(slot);
    }

    /// The group already showing buffer `id` when it is a diff buffer outside
    /// the focused group: a diff buffer never gets a second view.
    fn diff_home(&self, id: BufferId) -> Option<GroupId> {
        let i = self.index_of_id(id)?;
        self.buffers[i].diff.as_ref()?;
        self.groups.iter().find(|g| g.id != self.focused && g.slot_of(id).is_some()).map(|g| g.id)
    }

    /// Add a tab of buffer `id` to group `g` right after its shown tab, as
    /// JetBrains does, but never among the pinned tabs. Returns its slot.
    /// A buffer shown elsewhere gets a parked copy of its live caret and
    /// scroll.
    fn add_view(&mut self, g: GroupId, id: BufferId) -> usize {
        let parked = match self.index_of_id(id) {
            Some(i) if self.view_count(id) > 0 => {
                let b = &self.buffers[i];
                Some(Parked::park(b.view.fork(), b.rope(), &b.edit_log, b.version()))
            }
            _ => None,
        };
        let Some(group) = self.group_mut(g) else { return 0 };
        let at = group.active.map_or(group.views.len(), |a| a + 1).min(group.views.len()).max(group.pinned_count());
        group.views.insert(at, View { id, parked, pinned: false, md: None });
        if let Some(a) = group.active.filter(|a| *a >= at) {
            group.active = Some(a + 1);
        }
        at
    }

    /// Make tab `slot` of group `g` its buffer's live view: its parked state
    /// goes into `Buffer::view` and the state there is parked in the tab
    /// it belonged to.
    pub(super) fn make_live(&mut self, g: GroupId, slot: usize) {
        let Some(gi) = self.group_index(g) else { return };
        let Some(v) = self.groups[gi].views.get_mut(slot) else { return };
        let (id, Some(incoming)) = (v.id, v.parked.take()) else { return };
        let Some(b) = self.buffers.iter_mut().find(|b| b.id == id) else { return };
        let state = incoming.unpark(b.rope(), &b.edit_log, b.version());
        let out = Parked::park(std::mem::replace(&mut b.view, state), b.rope(), &b.edit_log, b.version());
        let owner = self.groups.iter_mut().enumerate().filter(|(i, _)| *i != gi).find_map(|(_, x)| {
            let s = x.slot_of(id)?;
            x.views[s].parked.is_none().then_some(&mut x.views[s])
        });
        match owner {
            Some(v) => v.parked = Some(out),
            None => debug_assert!(false, "buffer {id} had no live view"),
        }
    }

    /// Bring every parked view up to the edits made since the last frame,
    /// then forget them. Run at the start of each frame.
    pub(super) fn sync_parked(&mut self) {
        self.merge_catch_up();
        self.snippet_catch_up();
        let saved = self.merge.as_mut().map(|m| &mut m.saved.groups);
        for g in self.groups.iter_mut().chain(saved.into_iter().flatten()) {
            for v in &mut g.views {
                if let Some(p) = &mut v.parked
                    && let Some(b) = self.buffers.iter().find(|b| b.id == v.id)
                {
                    p.catch_up(b.rope(), &b.edit_log, b.version());
                }
            }
        }
        for b in &mut self.buffers {
            b.edit_log.clear();
        }
    }

    /// Show tab `slot` of the focused group.
    pub(super) fn show(&mut self, slot: usize) {
        self.make_live(self.focused, slot);
        let group = self.focused_group_mut();
        let Some(id) = group.views.get(slot).map(|v| v.id) else { return };
        group.active = Some(slot);
        group.touch(id);
        self.mru.retain(|x| *x != id);
        self.mru.insert(0, id);
        if let Some(i) = self.index_of_id(id) {
            self.buffers[i].undo.break_group = true;
        }
    }

    /// Move keyboard focus to group `g`; its shown tab becomes live.
    pub fn focus_group(&mut self, g: GroupId) {
        if g == self.focused || self.group(g).is_none() {
            return;
        }
        self.focused = g;
        if let Some(slot) = self.focused_group().active {
            self.show(slot);
        }
    }

    /// The groups in layout order.
    pub fn group_ids(&self) -> Vec<GroupId> {
        self.tree.leaves()
    }

    /// Alt+Tab / Alt+Shift+Tab: focus the next (previous) group in layout
    /// order.
    pub(super) fn cycle_group(&mut self, forward: bool) {
        let ids = self.tree.leaves();
        let Some(i) = ids.iter().position(|g| *g == self.focused) else { return };
        let n = ids.len();
        self.focus_group(ids[if forward { (i + 1) % n } else { (i + n - 1) % n }]);
    }

    /// Alt+W and an arrow: focus the nearest group on that side of the
    /// focused one, by the last layout; the caret row (column) picks among
    /// neighbours. No wrap-around.
    pub(super) fn focus_group_toward(&mut self, axis: Axis, forward: bool) {
        let drawn = !self.center.is_empty();
        let area = if drawn { self.center } else { Rect::new(0, 0, 400, 200) };
        let mut leaves = Vec::new();
        self.tree.layout(area, &mut leaves, &mut Vec::new());
        leaves.retain(|(_, r)| r.width > 0 && r.height > 0);
        let Some(c) = leaves.iter().find(|(g, _)| *g == self.focused).map(|(_, r)| *r) else { return };
        // (start, end) on the main axis and on the perpendicular one.
        let main = |r: Rect| match axis {
            Axis::Horizontal => (i32::from(r.x), i32::from(r.x) + i32::from(r.width)),
            Axis::Vertical => (i32::from(r.y), i32::from(r.y) + i32::from(r.height)),
        };
        let perp = |r: Rect| match axis {
            Axis::Horizontal => (i32::from(r.y), i32::from(r.y) + i32::from(r.height)),
            Axis::Vertical => (i32::from(r.x), i32::from(r.x) + i32::from(r.width)),
        };
        let (cm, cp) = (main(c), perp(c));
        let caret = self.focused_group().caret_cell.filter(|_| drawn);
        let reference = match (axis, caret) {
            (Axis::Horizontal, Some((_, y))) => i32::from(y),
            (Axis::Vertical, Some((x, _))) => i32::from(x),
            _ => (cp.0 + cp.1) / 2,
        };
        let best = leaves
            .iter()
            .filter(|(g, _)| *g != self.focused)
            .filter_map(|(g, r)| {
                let (m, p) = (main(*r), perp(*r));
                let distance = if forward { m.0 - cm.1 } else { cm.0 - m.1 };
                let overlap = p.1.min(cp.1) - p.0.max(cp.0);
                (distance >= 0 && overlap > 0).then(|| {
                    let holds_reference = p.0 <= reference && reference < p.1;
                    ((distance, !holds_reference, std::cmp::Reverse(overlap), p.0), *g)
                })
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, g)| g);
        if let Some(g) = best {
            self.focus_group(g);
        }
    }

    /// Split the focused group along `axis`: a new group to the right or
    /// below shows the same tab, with its caret and scroll, and takes focus.
    /// Refused when the group is too small to halve.
    pub(super) fn split(&mut self, axis: Axis, cx: &mut Ctx) {
        let group = self.focused_group();
        let Some(id) = group.tab_id() else {
            cx.notify(Level::Info, "Nothing to split: no tab open");
            return;
        };
        if self.index_of_id(id).is_some_and(|i| self.buffers[i].diff.is_some()) {
            cx.notify(Level::Info, "A diff tab cannot be split");
            return;
        }
        let r = group.last_area;
        let fits = match axis {
            Axis::Horizontal => r.width > 2 * MIN_GROUP_W,
            Axis::Vertical => r.height > 2 * MIN_GROUP_H,
        };
        // A group not drawn yet has no size to check.
        if !r.is_empty() && !fits {
            cx.notify(Level::Info, "Not enough room to split");
            return;
        }
        let new = self.next_group;
        self.next_group += 1;
        self.tree.split(self.focused, new, axis);
        // Right after its parent in `groups`, which is in no particular order.
        let at = self.group_index(self.focused).map_or(self.groups.len(), |i| i + 1);
        self.groups.insert(at, TabGroup::new(new));
        let slot = self.add_view(new, id);
        self.focused = new;
        self.show(slot);
    }

    /// Merge group `g` into the group beside it: its tabs move there (a
    /// buffer shown in both keeps the tab already there) and focus follows
    /// with the tab `g` showed. Nothing happens with one group.
    pub(super) fn unsplit(&mut self, g: GroupId) {
        let Some(target) = self.tree.sibling(g) else { return };
        let Some(gi) = self.group_index(g) else { return };
        let shown = self.groups[gi].tab_id();
        let views = std::mem::take(&mut self.groups[gi].views);
        let mut dropped = Vec::new();
        self.tree.remove(g);
        self.groups.remove(gi);
        let ti = self.group_index(target).expect("sibling group exists");
        for v in views {
            let t = &mut self.groups[ti];
            match t.slot_of(v.id) {
                // The duplicate goes; if it was the live view, the one kept
                // takes over.
                Some(s) => {
                    dropped.extend(v.md.as_ref().map(|f| f.preview));
                    if v.parked.is_none()
                        && let Some(p) = t.views[s].parked.take()
                        && let Some(b) = self.buffers.iter_mut().find(|b| b.id == v.id)
                    {
                        b.view = p.unpark(b.rope(), &b.edit_log, b.version());
                    }
                }
                None => {
                    let at = if v.pinned { t.pinned_count() } else { t.views.len() };
                    if t.active.is_some_and(|a| a >= at) {
                        t.active = t.active.map(|a| a + 1);
                    }
                    t.views.insert(at, v);
                    if t.active.is_none() {
                        t.active = Some(0);
                    }
                }
            }
        }
        if self.focused == g || !self.groups.iter().any(|x| x.id == self.focused) {
            self.focused = target;
            let slot = shown.and_then(|id| self.focused_group().slot_of(id)).or(self.focused_group().active);
            if let Some(slot) = slot {
                self.show(slot);
            }
        }
        for p in dropped {
            if let Some(at) = self.index_of_id(p) {
                self.force_close(at);
            }
        }
    }

    /// Move the focused group's shown tab to the group beside it (a new
    /// one to the right when there is one group); focus goes with it. The
    /// last tab of a group only moves into an existing group.
    pub(super) fn move_to_opposite(&mut self, cx: &mut Ctx) {
        let from = self.focused;
        let group = self.focused_group();
        let (Some(slot), n) = (group.active, group.views.len()) else { return };
        let id = group.views[slot].id;
        match self.tree.sibling(from) {
            Some(to) => {
                let s = match self.group(to).and_then(|g| g.slot_of(id)) {
                    Some(s) => s,
                    None => self.add_view(to, id),
                };
                self.focused = to;
                self.show(s);
            }
            None => {
                self.split(Axis::Horizontal, cx);
                if self.focused == from || n == 1 {
                    return;
                }
            }
        }
        if let Some(s) = self.group(from).and_then(|g| g.slot_of(id)) {
            // The face goes with the tab, onto the view that shows it now.
            let md = self.group_mut(from).and_then(|g| g.views[s].md.take());
            if let Some(f) = md {
                let dest = self.focused_group_mut();
                match dest.active.and_then(|a| dest.views.get_mut(a)) {
                    Some(v) if v.id == id && v.md.is_none() => v.md = Some(f),
                    _ => {
                        if let Some(at) = self.index_of_id(f.preview) {
                            self.force_close(at);
                        }
                    }
                }
            }
            if let Some(s) = self.group(from).and_then(|g| g.slot_of(id)) {
                self.drop_view(from, s);
            }
        }
    }

    /// The split tree.
    #[cfg(test)]
    pub fn split_tree(&self) -> &SplitNode {
        &self.tree
    }

    /// Index in `buffers` of the tab a session restores as active: the
    /// focused group's shown tab, of the layout the resolver put aside
    /// while it is open.
    pub fn session_active(&self) -> Option<usize> {
        let (groups, _, focused) = self.session_layout();
        groups.iter().find(|g| g.id == focused).and_then(TabGroup::tab_id).and_then(|id| self.index_of_id(id))
    }

    /// Lay the tabs out in a session's groups (`buffers` maps its files to
    /// buffer indices, `None` for files that did not open). Only a single
    /// group is replaced; tabs it had that the session does not place stay
    /// in the first group. Groups left without tabs collapse.
    pub fn restore_splits(&mut self, splits: &SessionSplits, buffers: &[Option<usize>]) {
        if self.groups.len() != 1 {
            return;
        }
        let old = self.groups.remove(0);
        let mut groups = Vec::new();
        let tree = self.session_node(&splits.tree, buffers, &mut groups);
        for v in old.views {
            if !groups.iter().any(|g: &TabGroup| g.slot_of(v.id).is_some()) {
                let g = &mut groups[0];
                g.active = g.active.or(Some(g.views.len()));
                g.views.push(v);
            }
        }
        // One live view per buffer: the first one in layout order.
        for b in &mut self.buffers {
            if groups.iter().any(|g| g.slot_of(b.id).is_some_and(|s| g.views[s].parked.is_none())) {
                continue;
            }
            if let Some(p) = groups.iter_mut().find_map(|g| g.slot_of(b.id).and_then(|s| g.views[s].parked.take())) {
                b.view = p.unpark(b.rope(), &b.edit_log, b.version());
            }
        }
        let leaves = tree.leaves();
        self.focused = leaves.get(splits.focused).copied().unwrap_or(leaves[0]);
        self.groups = groups;
        self.tree = tree;
        self.collapse_empty();
    }

    /// Build the groups of session node `n` into `groups`, every view
    /// parked with its saved caret and scroll.
    fn session_node(&mut self, n: &SessionNode, buffers: &[Option<usize>], groups: &mut Vec<TabGroup>) -> SplitNode {
        let sg = match n {
            SessionNode::Split { axis, ratio, a, b } => {
                let a = Box::new(self.session_node(a, buffers, groups));
                let b = Box::new(self.session_node(b, buffers, groups));
                return SplitNode::Split { axis: *axis, ratio: (*ratio).min(1000), a, b };
            }
            SessionNode::Leaf(sg) => sg,
        };
        let mut g = TabGroup::new(self.next_group);
        self.next_group += 1;
        for (k, sv) in sg.views.iter().enumerate() {
            let Some(b) = buffers.get(sv.file).copied().flatten().and_then(|i| self.buffers.get(i)) else { continue };
            if g.slot_of(b.id).is_some() {
                continue;
            }
            if sg.active == Some(k) {
                g.active = Some(g.views.len());
            }
            let sel = Selection::point(line_col_to_pos(b.rope(), sv.line, sv.col));
            let folds = super::fold::Folds::from_session(&sv.folds, b.rope());
            let scroll_line = super::rows::Rows::new(&folds, b.rope().len_lines()).visible(sv.scroll_line);
            let wrap = super::wrap::Wrap::new(sv.wrap.unwrap_or_else(|| self.soft_wrap_for(b.path.as_deref())));
            let state = ViewState { sels: sel.into(), scroll_line, scroll_col: sv.scroll_col, folds, wrap, ..Default::default() };
            let parked = Some(Parked::park(state, b.rope(), &b.edit_log, b.version()));
            g.views.push(View { id: b.id, parked, pinned: sv.pinned, md: None });
        }
        if g.active.is_none() && !g.views.is_empty() {
            g.active = Some(0);
        }
        let id = g.id;
        groups.push(g);
        SplitNode::Leaf(id)
    }

    /// Merge every group into one, keeping the focused tab shown.
    pub(super) fn unsplit_all(&mut self) {
        let shown = self.focused_group().tab_id();
        while self.groups.len() > 1 {
            self.unsplit(self.focused);
        }
        if let Some(slot) = shown.and_then(|id| self.focused_group().slot_of(id)) {
            self.show(slot);
        }
    }

    /// Remove the groups left without tabs (never the last one); focus
    /// moves on from a removed focused group.
    pub(super) fn collapse_empty(&mut self) {
        while self.groups.len() > 1 {
            let Some(g) = self.groups.iter().find(|x| x.views.is_empty()).map(|x| x.id) else { break };
            let next = self.tree.sibling(g);
            self.tree.remove(g);
            self.groups.retain(|x| x.id != g);
            if self.focused == g
                && let Some(next) = next
            {
                self.focused = next;
            }
        }
        if let Some(slot) = self.focused_group().active {
            self.show(slot);
        }
    }

    /// A click on tab `slot` of group `g`: focus the group and show the tab,
    /// remembering the position left for back/forward.
    pub fn activate_slot(&mut self, g: GroupId, slot: usize) {
        let Some(id) = self.group(g).and_then(|x| x.views.get(slot)).map(|v| v.id) else { return };
        if self.active_buffer().is_some_and(|b| b.id != id)
            && let Some(here) = self.active_buffer().map(nav_pos)
        {
            self.nav.push(here);
        }
        self.focused = g;
        self.show(slot);
    }

    /// Close tab `slot` of group `g`. The buffer stays open while another
    /// group shows it; its last tab asks first when it has unsaved changes.
    /// While the conflict resolver is open this cancels it.
    pub fn close_slot(&mut self, g: GroupId, slot: usize, cx: &mut Ctx) {
        // A resolver pane's tab closes the resolver.
        if self.merge.is_some() {
            return self.merge_cancel(false, cx);
        }
        let Some(id) = self.group(g).and_then(|x| x.views.get(slot)).map(|v| v.id) else { return };
        if self.view_count(id) > 1 {
            self.drop_view(g, slot);
            return;
        }
        let Some(i) = self.index_of_id(id) else { return };
        let b = &self.buffers[i];
        if b.dirty() {
            let msg = format!("{} has unsaved changes.", b.name);
            cx.effects.push(Effect::Dialog(Dialog::confirm(
                DialogId::CloseTabDirty(b.id),
                "Unsaved changes",
                &msg,
                &["Save", "Don't save", "Cancel"],
            )));
            return;
        }
        self.force_close(i);
    }

    /// Remove tab `slot` from group `g`, leaving its buffer open in the
    /// other groups that show it. A live tab hands over to one of those.
    fn drop_view(&mut self, g: GroupId, slot: usize) {
        let Some(gi) = self.group_index(g) else { return };
        let Some(id) = self.groups[gi].views.get(slot).map(|v| v.id) else { return };
        if g == self.focused
            && self.groups[gi].active == Some(slot)
            && let Some(here) = self.tab_index().map(|i| nav_pos(&self.buffers[i]))
        {
            self.nav.push(here);
        }
        let v = remove_view(&mut self.groups[gi], slot);
        if v.parked.is_none()
            && let Some(p) = self.groups.iter_mut().find_map(|x| x.slot_of(id).and_then(|s| x.views[s].parked.take()))
            && let Some(b) = self.buffers.iter_mut().find(|b| b.id == id)
        {
            b.view = p.unpark(b.rope(), &b.edit_log, b.version());
        }
        if let Some(f) = v.md
            && let Some(at) = self.index_of_id(f.preview)
        {
            self.force_close(at);
        }
        self.collapse_empty();
    }

    pub fn force_close(&mut self, i: usize) {
        if i >= self.buffers.len() {
            return;
        }
        let id = self.buffers[i].id;
        // A faced tab whose preview closes stays, in Source mode.
        if let Some((g, slot)) = self.face_of(id) {
            self.unface(g, slot);
        }
        // The same in the layout a conflict resolver put aside.
        if let Some(m) = &mut self.merge {
            for v in m.saved.groups.iter_mut().flat_map(|g| &mut g.views) {
                if v.md.as_ref().is_some_and(|f| f.preview == id) {
                    v.md = None;
                }
            }
        }
        self.park_bookmarks(i);
        self.park_breakpoints(i);
        // Back from the next tab reopens the closed one.
        if self.tab_index() == Some(i) {
            self.nav.push(nav_pos(&self.buffers[i]));
        }
        let mut previews = Vec::new();
        let saved = self.merge.as_mut().map(|m| &mut m.saved.groups);
        for g in self.groups.iter_mut().chain(saved.into_iter().flatten()) {
            if let Some(slot) = g.slot_of(id) {
                previews.extend(remove_view(g, slot).md.map(|f| f.preview));
            }
        }
        self.buffers.remove(i);
        self.mru.retain(|x| *x != id);
        // The faces of the closed tab's views go with it.
        for p in previews {
            if let Some(at) = self.index_of_id(p) {
                self.force_close(at);
            }
        }
        self.collapse_empty();
    }

    pub fn close_all(&mut self, cx: &mut Ctx) {
        if self.has_dirty() {
            cx.effects.push(Effect::Dialog(Dialog::confirm(
                DialogId::CloseAllDirty,
                "Unsaved changes",
                "Some files have unsaved changes.",
                &["Save all", "Don't save", "Cancel"],
            )));
            return;
        }
        self.force_close_all();
    }

    /// Close every buffer and go back to one empty group.
    pub fn force_close_all(&mut self) {
        for i in 0..self.buffers.len() {
            self.park_bookmarks(i);
            self.park_breakpoints(i);
        }
        self.buffers.clear();
        self.mru.clear();
        self.groups = vec![TabGroup::new(self.next_group)];
        self.tree = SplitNode::Leaf(self.next_group);
        self.focused = self.next_group;
        self.next_group += 1;
    }

    /// Close the tabs of `ids` in the focused group. Buffers another group
    /// still shows only lose this tab; for the others this asks first when
    /// any has unsaved changes.
    pub(super) fn close_tabs(&mut self, ids: Vec<BufferId>, cx: &mut Ctx) {
        let g = self.focused;
        let (shared, last): (Vec<BufferId>, Vec<BufferId>) = ids.into_iter().partition(|id| self.view_count(*id) > 1);
        for id in shared {
            if let Some(slot) = self.focused_group().slot_of(id) {
                self.drop_view(g, slot);
            }
        }
        self.close_ids(last, cx);
    }

    /// Close the buffers `ids`, asking first when any has unsaved changes.
    fn close_ids(&mut self, ids: Vec<BufferId>, cx: &mut Ctx) {
        if ids.is_empty() {
            return;
        }
        if self.buffers.iter().any(|b| b.dirty() && ids.contains(&b.id)) {
            cx.effects.push(Effect::Dialog(Dialog::confirm(
                DialogId::CloseTabsDirty(ids),
                "Unsaved changes",
                "Some of these files have unsaved changes.",
                &["Save", "Don't save", "Cancel"],
            )));
            return;
        }
        self.force_close_ids(&ids);
    }

    /// A branch swap: close the clean tabs of files not in `keep` (dirty,
    /// untitled and resolver buffers stay), then merge the groups left
    /// into one so the incoming set's splits can be laid out
    /// (`restore_splits` only replaces a single group). Returns how many
    /// closed.
    pub fn close_for_branch_swap(&mut self, keep: &[std::path::PathBuf]) -> usize {
        let ids: Vec<BufferId> = self
            .buffers
            .iter()
            .filter(|b| !b.dirty() && !self.is_merge_buffer(b.id) && b.path.as_ref().is_some_and(|p| !keep.contains(p)))
            .map(|b| b.id)
            .collect();
        self.force_close_ids(&ids);
        self.unsplit_all();
        ids.len()
    }

    /// Close the buffers `ids` that are still open, unsaved edits included.
    pub fn force_close_ids(&mut self, ids: &[BufferId]) {
        for id in ids {
            if let Some(i) = self.index_of_id(*id) {
                self.force_close(i);
            }
        }
    }

    /// Save the unsaved buffers among `ids`, then close those that are
    /// clean (a save that failed or needs an answer keeps its tab, and so
    /// does an untitled buffer, left to Save As).
    pub fn save_and_close_ids(&mut self, ids: &[BufferId], cx: &mut Ctx) {
        for id in ids {
            let Some(i) = self.index_of_id(*id) else { continue };
            let b = &self.buffers[i];
            if b.dirty() && b.path.is_none() {
                continue;
            }
            if !b.dirty() || self.save(i, cx) {
                self.force_close(i);
            }
        }
    }

    pub fn is_pinned_slot(&self, g: GroupId, slot: usize) -> bool {
        self.group(g).and_then(|x| x.views.get(slot)).is_some_and(|v| v.pinned)
    }

    /// Pin or unpin tab `slot` of group `g`. A pinned tab moves to the end
    /// of the pinned ones, an unpinned one to the start of the rest.
    /// Returns its new slot.
    pub fn set_pinned_slot(&mut self, g: GroupId, slot: usize, pinned: bool) -> usize {
        let Some(group) = self.group_mut(g) else { return slot };
        if slot >= group.views.len() || group.views[slot].pinned == pinned {
            return slot;
        }
        let n = group.pinned_count();
        let id = group.views[slot].id;
        group.views[slot].pinned = pinned;
        let at = group.move_tab(slot, if pinned { n } else { n - 1 });
        // A pinned tab is a normal tab; unpinning does not restore the mark.
        if pinned && self.preview_tab.is_some_and(|(p, _)| p == id) {
            self.preview_tab = None;
        }
        at
    }

    /// [`Editor::set_pinned_slot`] for buffer `i`'s tab in the focused group.
    pub fn set_pinned(&mut self, i: usize, pinned: bool) {
        let Some(id) = self.buffers.get(i).map(|b| b.id) else { return };
        if let Some(slot) = self.focused_group().slot_of(id) {
            self.set_pinned_slot(self.focused, slot, pinned);
        }
    }

    /// Alt+Shift+Left / Alt+Shift+Right: move the shown tab one place
    /// within its pin range.
    pub(super) fn step_tab(&mut self, right: bool) {
        let group = self.focused_group_mut();
        let Some(i) = group.active else { return };
        let range = group.pin_range(i);
        let to = if right { i + 1 } else { i.wrapping_sub(1) };
        if range.contains(&to) {
            group.move_tab(i, to);
        }
    }

    /// A tab drag of buffer `id` from group `g` to `x`, `y`. Over a tab bar
    /// of another group the tab moves there, to the slot under the pointer
    /// (never while the conflict resolver is open); over another group's
    /// body only a hint is set ([`Editor::drop_tab`] moves it). Anywhere
    /// else the tab moves to the tab under the pointer within its pin
    /// range, and only once the pointer is over the place it would take, so
    /// tabs of different widths do not swap back and forth. The hit rects
    /// are stale after a move until the next frame, so they are cleared.
    /// Returns the group the tab is in afterwards.
    pub fn drag_tab(&mut self, g: GroupId, id: BufferId, x: u16, y: u16) -> GroupId {
        let p = ratatui::layout::Position::new(x, y);
        let other = self.groups.iter().find(|o| o.id != g && o.last_area.contains(p)).map(|o| (o.id, o.tab_area.contains(p)));
        match other {
            Some((to, true)) if self.merge.is_none() => {
                self.tab_drop = None;
                let at = self.group(to).map(|t| slot_under(t, x));
                return self.move_tab_across(g, id, to, at);
            }
            Some((to, false)) if self.merge.is_none() => {
                self.tab_drop = Some(to);
                return g;
            }
            Some(_) => {
                self.tab_drop = None;
                return g;
            }
            None => self.tab_drop = None,
        }
        let Some(group) = self.group_mut(g) else { return g };
        let Some(cur) = group.slot_of(id) else { return g };
        let Some(over) = group.tab_hits.tab_at_x(x) else { return g };
        // `cur` is in its range, so the range is not empty.
        let range = group.pin_range(cur);
        let to = over.clamp(range.start, range.end - 1);
        if to == cur {
            return g;
        }
        let (Some(from_r), Some(to_r)) = (group.tab_hits.rect_of(cur), group.tab_hits.rect_of(to)) else { return g };
        let reached = if to > cur { x >= to_r.right().saturating_sub(from_r.width) } else { x < to_r.x + from_r.width };
        if reached {
            group.move_tab(cur, to);
            group.tab_hits.clear();
        }
        g
    }

    /// The release of a tab drag at `x`, `y`: over the body of the group
    /// the hint showed, the tab is appended to that group.
    pub fn drop_tab(&mut self, g: GroupId, id: BufferId, x: u16, y: u16) {
        let Some(to) = self.tab_drop.take() else { return };
        let p = ratatui::layout::Position::new(x, y);
        let over_body = self.group(to).is_some_and(|t| t.last_area.contains(p) && !t.tab_area.contains(p));
        if over_body && self.merge.is_none() {
            self.move_tab_across(g, id, to, None);
        }
    }

    /// Forget the hover hint of a tab drag whose release was lost.
    pub fn cancel_tab_drag(&mut self) {
        self.tab_drop = None;
    }

    /// Move buffer `id`'s tab from group `g` to group `to`, at slot `at`
    /// (clamped to the pin range; `None` appends). A target that shows the
    /// buffer already keeps its tab and the source one is dropped. The
    /// target is focused and shows the tab; an emptied source collapses.
    /// Returns the group the tab is in.
    fn move_tab_across(&mut self, g: GroupId, id: BufferId, to: GroupId, at: Option<usize>) -> GroupId {
        let Some(slot) = self.group(g).and_then(|x| x.slot_of(id)) else { return g };
        let Some(existing) = self.group(to).map(|t| t.slot_of(id)) else { return g };
        let shown = if let Some(ts) = existing {
            self.drop_view(g, slot);
            ts
        } else {
            let src = self.group_mut(g).expect("source group exists");
            let v = remove_view(src, slot);
            src.tab_hits.clear();
            let pinned = v.pinned;
            let t = self.group_mut(to).expect("target group exists");
            let n = t.pinned_count();
            let (lo, hi) = if pinned { (0, n) } else { (n, t.views.len()) };
            let at = at.unwrap_or(t.views.len()).clamp(lo, hi);
            t.views.insert(at, v);
            if let Some(a) = t.active.filter(|a| *a >= at) {
                t.active = Some(a + 1);
            }
            at
        };
        if let Some(t) = self.group_mut(to) {
            t.tab_hits.clear();
        }
        self.focused = to;
        self.show(shown);
        self.collapse_empty();
        to
    }

    /// Faced previews: tabs in the groups and in a resolver's saved layout.
    fn faces(&self) -> usize {
        let saved = self.merge.as_ref().map_or(&[][..], |m| &m.saved.groups[..]);
        self.groups.iter().chain(saved).flat_map(|g| &g.views).filter(|v| v.md.is_some()).count()
    }

    /// Close the least recently used buffers while more than
    /// `editor.max_tabs` are open (0: no limit). Only clean buffers without
    /// a pinned tab that no group shows are closed; when none is left the
    /// limit is exceeded. Called by the app after a file opens and after a
    /// session restore.
    pub fn enforce_tab_limit(&mut self) -> usize {
        let mut closed = 0;
        while self.max_tabs > 0 && self.buffers.len() - self.faces() > self.max_tabs {
            let shown: Vec<BufferId> = self.groups.iter().filter_map(TabGroup::tab_id).collect();
            let pinned = |id: BufferId| self.groups.iter().any(|g| g.views.iter().any(|v| v.id == id && v.pinned));
            let victim = self.mru.iter().rev().filter_map(|id| self.index_of_id(*id)).find(|&i| {
                let b = &self.buffers[i];
                !shown.contains(&b.id) && !pinned(b.id) && !b.dirty()
            });
            let Some(i) = victim else { break };
            tracing::debug!("tab limit {}: closing {}", self.max_tabs, self.buffers[i].name);
            self.force_close(i);
            closed += 1;
        }
        closed
    }

    /// Right-click on a tab (already shown): pin and close actions.
    pub fn tab_menu(&self, x: u16, y: u16, cx: &mut Ctx) {
        let group = self.focused_group();
        let Some(slot) = group.active else { return };
        let e = Action::Editor;
        let pinned = group.views[slot].pinned;
        let others = group.views.iter().enumerate().any(|(i, v)| !v.pinned && i != slot);
        let unpinned = group.views.iter().any(|v| !v.pinned);
        let split = self.groups.len() > 1;
        let items = vec![
            MenuItem::new(if pinned { "Unpin Tab" } else { "Pin Tab" }, e(EditorAction::TogglePinTab)),
            MenuItem::new("Close", e(EditorAction::CloseTab)),
            MenuItem::new("Close Other Tabs", e(EditorAction::CloseOtherTabs)).enabled(others),
            MenuItem::new("Close All but Pinned", e(EditorAction::CloseUnpinnedTabs)).enabled(unpinned),
            MenuItem::new("Close All Tabs", e(EditorAction::CloseAllTabs)),
            MenuItem::separator(),
            MenuItem::new("Split Right", e(EditorAction::SplitRight)),
            MenuItem::new("Split Down", e(EditorAction::SplitDown)),
            MenuItem::new("Move to Opposite Group", e(EditorAction::MoveTabToOppositeGroup)),
            MenuItem::new("Unsplit", e(EditorAction::Unsplit)).enabled(split),
        ];
        cx.effects.push(Effect::ContextMenu(ContextMenu::new(items, x, y)));
    }

    /// Panics when the groups and buffers disagree.
    #[cfg(test)]
    pub fn check_invariants(&self) {
        assert!(self.group(self.focused).is_some(), "focused group exists");
        let mut leaves = self.tree.leaves();
        let mut ids: Vec<GroupId> = self.groups.iter().map(|g| g.id).collect();
        leaves.sort_unstable();
        ids.sort_unstable();
        assert_eq!(leaves, ids, "the tree's leaves are the groups");
        assert!(self.groups.len() == 1 || self.groups.iter().all(|g| !g.views.is_empty()), "no empty group beside others");
        let saved = self.merge.as_ref().map_or(&[][..], |m| &m.saved.groups[..]);
        let all = || self.groups.iter().chain(saved);
        let faces: Vec<(BufferId, &MdFace)> = all().flat_map(|g| g.views.iter()).filter_map(|v| Some((v.id, v.md.as_ref()?))).collect();
        for &(tab, f) in &faces {
            let pi = self.index_of_id(f.preview).expect("a face's preview is open");
            assert_eq!(self.buffers[pi].preview.as_ref().map(|p| p.source), Some(tab), "a preview renders its tab");
            assert_ne!(f.mode, super::preview::MarkdownMode::Source, "a face is Split or Preview");
            assert!(f.mode != super::preview::MarkdownMode::Preview || f.side == Side::Preview, "Preview mode keeps keys on the preview");
            assert!(all().all(|g| g.slot_of(f.preview).is_none()), "a faced preview has no view");
            assert_eq!(faces.iter().filter(|(_, o)| o.preview == f.preview).count(), 1, "a preview is the face of one tab");
        }
        for b in &self.buffers {
            let faced = faces.iter().any(|(_, f)| f.preview == b.id);
            if faced {
                assert!(b.view.sels.is_normalized(), "{}: carets sorted and apart", b.name);
                continue;
            }
            assert!(all().any(|g| g.slot_of(b.id).is_some()), "{} has a tab", b.name);
            let live = all().filter(|g| g.slot_of(b.id).is_some_and(|s| g.views[s].parked.is_none())).count();
            assert_eq!(live, 1, "{} has one live view", b.name);
            assert!(b.view.sels.is_normalized(), "{}: carets sorted and apart", b.name);
        }
        let f = self.focused_group();
        assert!(f.active.is_none_or(|a| f.views[a].parked.is_none()), "the focused tab is live");
        if let Some(m) = &self.merge {
            assert!(self.groups.iter().flat_map(|g| &g.views).all(|v| m.ids.contains(&v.id)), "only the resolver's panes");
        }
        for g in all() {
            for (i, v) in g.views.iter().enumerate() {
                assert!(self.index_of_id(v.id).is_some(), "tab of a closed buffer");
                assert!(g.views[..i].iter().all(|w| w.id != v.id), "one tab per buffer and group");
                assert!(v.parked.as_ref().is_none_or(|p| p.state.sels.is_normalized()), "parked carets sorted and apart");
            }
            assert_eq!(g.active.is_some(), !g.views.is_empty(), "a group with tabs shows one");
            assert!(g.active.is_none_or(|a| a < g.views.len()));
            assert!(g.views.iter().skip(g.pinned_count()).all(|v| !v.pinned), "pinned tabs first");
        }
    }

    /// Show tab `slot` of the focused group, as a click on it does.
    #[cfg(test)]
    pub fn show_slot(&mut self, slot: usize) {
        self.activate_slot(self.focused, slot);
    }

    /// The tab names of the focused group, in bar order.
    #[cfg(test)]
    pub fn tab_names(&self) -> Vec<String> {
        let tabs = self.focused_group().views.iter().filter_map(|v| Some((v, &self.buffers[self.index_of_id(v.id)?])));
        tabs.map(|(v, b)| tab_label(v, b).into_owned()).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::backend::TestBackend;

    use super::*;
    use crate::config::Config;
    use crate::config::theme::Theme;
    use crate::ctx::{TestCtx, with_cx};
    use crate::editor::selection::Selection;
    use crate::editor::undo::{Change, TxKind};

    fn act(ed: &mut Editor, a: EditorAction) -> Vec<Effect> {
        let fx = with_cx(|cx| ed.handle_action(&a, cx));
        ed.check_invariants();
        fx
    }

    fn open(ed: &mut Editor, name: &str, text: &str) {
        ed.open_text(PathBuf::from(format!("/tmp/{name}")), text, false, &Theme::default());
        ed.check_invariants();
    }

    fn draw(ed: &mut Editor, w: u16, h: u16, zen: bool) -> ratatui::buffer::Buffer {
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        let tabs = Rect::new(0, 0, w, if zen { 0 } else { 1 });
        let area = Rect::new(0, tabs.height, w, h - tabs.height);
        let frame = term.draw(|f| ed.render(f, tabs, area, true, &Theme::default())).unwrap();
        ed.check_invariants();
        frame.buffer.clone()
    }

    fn row(screen: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..screen.area.width).map(|x| screen[(x, y)].symbol().to_string()).collect()
    }

    /// Face the shown tab with a fresh preview in `mode`; returns (source, preview).
    fn face(ed: &mut Editor, mode: super::super::preview::MarkdownMode) -> (BufferId, BufferId) {
        let theme = Theme::default();
        let source = ed.focused_group().tab_id().unwrap();
        let text = ed.buffers[ed.index_of_id(source).unwrap()].text();
        let preview = ed.new_markdown_preview(source, crate::ui::markdown::render(&text, &theme), &theme);
        let (g, slot) = (ed.focused, ed.focused_group().active.unwrap());
        ed.face_markdown(g, slot, preview, mode);
        ed.check_invariants();
        (source, preview)
    }

    #[test]
    fn split_tab_draws_two_panes() {
        use super::super::preview::MarkdownMode as M;
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let text: String = (0..60).map(|i| format!("para {i}\n\n")).collect();
        open(&mut ed, "a.md", &text);
        let (source, preview) = face(&mut ed, M::Split);
        let screen = draw(&mut ed, 81, 20, false);
        for y in 1..20 {
            let c = &screen[(40, y)];
            assert_eq!(c.symbol(), "│", "row {y}");
            assert_eq!((c.fg, c.bg), (theme.splitter.fg.unwrap_or_default(), theme.splitter.bg.unwrap_or_default()), "row {y}");
        }
        let first = |id| ed.buffers[ed.index_of_id(id).unwrap()].rope().line(0).to_string().trim_end().to_string();
        let (src_first, prev_first) = (first(source), first(preview));
        let (left, right): (String, String) = (
            (0..40).map(|x| screen[(x, 1)].symbol().to_string()).collect(),
            (41..81).map(|x| screen[(x, 1)].symbol().to_string()).collect(),
        );
        assert!(left.contains(&src_first), "{left:?}");
        assert!(right.contains(&prev_first), "{right:?}");
        assert!(ed.text_area().right() <= 40);
        let (id, r) = ed.focused_group().aside.unwrap();
        assert_eq!(id, preview);
        assert!(r.x > 41 && r.right() == 81);
        assert!(ed.focused_group().caret_cell.is_some_and(|(x, _)| x < 40));

        let slot = ed.focused_group().active.unwrap();
        ed.focused_group_mut().views[slot].md.as_mut().unwrap().side = Side::Preview;
        draw(&mut ed, 81, 20, false);
        assert!(ed.text_area().x > 41);
        let (id, r) = ed.focused_group().aside.unwrap();
        assert_eq!(id, source);
        assert!(r.right() <= 40);
        assert!(ed.focused_group().caret_cell.is_some_and(|(x, _)| x > 41));

        let screen = draw(&mut ed, 40, 20, false);
        assert!(ed.focused_group().aside.is_none());
        for y in 1..20 {
            assert!((19..=21).all(|x| screen[(x, y)].symbol() != "│"), "row {y}");
        }
        assert_eq!(ed.text_area().right(), 40);
        draw(&mut ed, 41, 20, false);
        assert!(ed.focused_group().aside.is_some());

        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", &text);
        face(&mut ed, M::Preview);
        draw(&mut ed, 81, 20, false);
        assert!(ed.focused_group().aside.is_none());
    }

    #[test]
    fn split_panes_take_their_own_pointer() {
        use super::super::preview::MarkdownMode as M;
        use crate::editor::fold::tests::editor::mouse;
        use crossterm::event::{KeyModifiers, MouseButton as B, MouseEventKind as K};
        let none = KeyModifiers::NONE;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "b.txt", "b\n");
        act(&mut ed, EditorAction::SplitRight);
        act(&mut ed, EditorAction::PrevGroup);
        let text: String = (0..60).map(|i| format!("para {i}\n\n")).collect();
        open(&mut ed, "a.md", &text);
        let (source, preview) = face(&mut ed, M::Split);
        let split_group = ed.focused;
        draw(&mut ed, 200, 20, false);
        let side = |ed: &Editor| {
            let g = ed.focused_group();
            g.views[g.active.unwrap()].md.as_ref().unwrap().side
        };
        let head = |ed: &Editor, id| ed.buffers[ed.index_of_id(id).unwrap()].view.sel().head;
        let top = |ed: &Editor, id| ed.buffers[ed.index_of_id(id).unwrap()].view.top();

        // (a) A press in the preview's gutter flips; the next press maps with the swapped rect.
        let (_, pane) = ed.focused_group().aside_pane().unwrap();
        let (_, text_rect) = ed.focused_group().aside.unwrap();
        assert!(pane.x < text_rect.x);
        let before = head(&ed, source);
        mouse(&mut ed, K::Down(B::Right), (pane.x, pane.y), none);
        ed.check_invariants();
        assert_eq!(side(&ed), Side::Preview);
        assert_eq!(head(&ed, source), before);
        let (_, src_rect) = ed.focused_group().aside.unwrap();
        mouse(&mut ed, K::Down(B::Left), (src_rect.x + 2, src_rect.y + 2), none);
        mouse(&mut ed, K::Up(B::Left), (src_rect.x + 2, src_rect.y + 2), none);
        ed.check_invariants();
        assert_eq!(side(&ed), Side::Source);
        let sb = &ed.buffers[ed.index_of_id(source).unwrap()];
        assert_eq!(sb.view.sel().head, sb.rope().line_to_char(2) + 2);

        // (b) The separator does nothing.
        draw(&mut ed, 200, 20, false);
        let sep = ed.focused_group().split_rects().unwrap()[1];
        let (s0, p0) = (head(&ed, source), head(&ed, preview));
        mouse(&mut ed, K::Down(B::Left), (sep.x, sep.y + 2), none);
        assert_eq!((side(&ed), head(&ed, source), head(&ed, preview)), (Side::Source, s0, p0));
        ed.check_invariants();
        // A wheel over the separator scrolls the focused pane, never the other.
        let (st, pt) = (top(&ed, source), top(&ed, preview));
        mouse(&mut ed, K::ScrollDown, (sep.x, sep.y + 2), none);
        ed.check_invariants();
        assert_ne!(top(&ed, source), st);
        assert_eq!(top(&ed, preview), pt);
        mouse(&mut ed, K::ScrollUp, (sep.x, sep.y + 2), none);
        ed.check_invariants();
        assert_eq!((top(&ed, source), top(&ed, preview)), (st, pt));

        // (c) A drag from the source pane into the preview pane stays in the source.
        let (_, prev_rect) = ed.focused_group().aside.unwrap();
        let tr = ed.text_area();
        mouse(&mut ed, K::Down(B::Left), (tr.x + 2, tr.y), none);
        mouse(&mut ed, K::Drag(B::Left), (prev_rect.x + 3, tr.y), none);
        mouse(&mut ed, K::Up(B::Left), (prev_rect.x + 3, tr.y), none);
        ed.check_invariants();
        assert_eq!(side(&ed), Side::Source);
        assert_eq!(head(&ed, preview), p0);
        let sb = &ed.buffers[ed.index_of_id(source).unwrap()];
        assert_eq!(sb.view.sel().head, sb.rope().line_to_char(0) + "para 0".len());

        // A press in the preview's text maps with the preview's rect.
        draw(&mut ed, 200, 20, false);
        let (_, prev_rect) = ed.focused_group().aside.unwrap();
        mouse(&mut ed, K::Down(B::Left), (prev_rect.x + 1, prev_rect.y), none);
        mouse(&mut ed, K::Up(B::Left), (prev_rect.x + 1, prev_rect.y), none);
        assert_eq!((side(&ed), head(&ed, preview)), (Side::Preview, 1));

        // (d) The wheel over an unfocused group goes to the pane under the pointer.
        let slot = ed.focused_group().active.unwrap();
        ed.focused_group_mut().views[slot].md.as_mut().unwrap().side = Side::Preview;
        draw(&mut ed, 200, 20, false);
        act(&mut ed, EditorAction::NextGroup);
        assert_ne!(ed.focused, split_group);
        let g = ed.group(split_group).unwrap();
        let [src_pane, _, prev_pane] = g.split_rects().unwrap();
        let wheel_at = |ed: &mut Editor, r: Rect| {
            let m = crate::event::Mouse { kind: K::ScrollDown, x: r.x + 1, y: r.y + 1, clicks: 1, mods: none };
            ed.scroll_group(split_group, &m);
        };
        let (st, pt) = (top(&ed, source), top(&ed, preview));
        wheel_at(&mut ed, src_pane);
        assert_ne!(top(&ed, source), st);
        assert_eq!(top(&ed, preview), pt);
        let st = top(&ed, source);
        wheel_at(&mut ed, prev_pane);
        assert_eq!(top(&ed, source), st);
        assert_ne!(top(&ed, preview), pt);
        ed.check_invariants();
    }

    #[test]
    fn a_stale_aside_takes_no_pointer_event() {
        use super::super::preview::MarkdownMode as M;
        use crate::editor::fold::tests::editor::mouse;
        use crossterm::event::{KeyModifiers, MouseEventKind as K};
        let none = KeyModifiers::NONE;
        let mut ed = Editor::new(&Config::default());
        let text: String = (0..60).map(|i| format!("para {i}\n\n")).collect();
        open(&mut ed, "a.md", &text);
        let (_, a_prev) = face(&mut ed, M::Split);
        open(&mut ed, "c.md", &text);
        let (c_src, c_prev) = face(&mut ed, M::Split);
        draw(&mut ed, 200, 20, false);
        let (id, r) = ed.focused_group().aside.unwrap();
        assert_eq!(id, c_prev);
        // Switch to the other faced tab with no redraw in between.
        ed.focused_group_mut().active = Some(0);
        ed.check_invariants();
        let top = |ed: &Editor, id| ed.buffers[ed.index_of_id(id).unwrap()].view.top();
        let tops = (top(&ed, c_src), top(&ed, c_prev), top(&ed, a_prev));
        mouse(&mut ed, K::ScrollDown, (r.x + 1, r.y + 1), none);
        ed.check_invariants();
        assert_eq!((top(&ed, c_src), top(&ed, c_prev), top(&ed, a_prev)), tops);
        assert!(ed.focused_group().aside_pane().is_none());
    }

    #[test]
    fn key_check_split_pointer_goes_to_the_pane_under_it() {
        use super::super::preview::MarkdownMode as M;
        use crate::editor::fold::tests::editor::mouse;
        use crossterm::event::{KeyModifiers, MouseButton as B, MouseEventKind as K};
        let none = KeyModifiers::NONE;
        let mut ed = Editor::new(&Config::default());
        let text: String = (0..120).map(|i| format!("alpha beta {i}\n\n")).collect();
        open(&mut ed, "a.md", &text);
        let (source, preview) = face(&mut ed, M::Split);
        draw(&mut ed, 81, 20, false);
        let side = |ed: &Editor| {
            let g = ed.focused_group();
            g.views[g.active.unwrap()].md.as_ref().unwrap().side
        };
        let head = |ed: &Editor, id| ed.buffers[ed.index_of_id(id).unwrap()].view.sel().head;
        let top = |ed: &Editor, id| ed.buffers[ed.index_of_id(id).unwrap()].view.top();

        // Step 1: the panes share the body.
        let [src, sep, prev] = ed.focused_group().split_rects().unwrap();
        assert_eq!(src.width + prev.width, 80);
        assert_eq!(sep.x, 40);

        // Step 2: a press in the preview flips and maps with the preview's rect.
        let k = 3u16;
        let first = ed.buffers[ed.index_of_id(preview).unwrap()].rope().line(0).to_string();
        assert!(first.trim_end().chars().count() > usize::from(k));
        let before = head(&ed, source);
        assert_eq!(before, 0);
        let (_, r) = ed.focused_group().aside.unwrap();
        mouse(&mut ed, K::Down(B::Left), (r.x + k, r.y), none);
        mouse(&mut ed, K::Up(B::Left), (r.x + k, r.y), none);
        ed.check_invariants();
        assert_eq!(side(&ed), Side::Preview);
        assert_eq!(head(&ed, preview), usize::from(k));
        assert_eq!(head(&ed, source), before);

        // Step 3: with no redraw, a press in the source maps with the source's rect.
        let (_, r) = ed.focused_group().aside.unwrap();
        mouse(&mut ed, K::Down(B::Left), (r.x + 2, r.y + 2), none);
        mouse(&mut ed, K::Up(B::Left), (r.x + 2, r.y + 2), none);
        ed.check_invariants();
        assert_eq!(side(&ed), Side::Source);
        let sb = &ed.buffers[ed.index_of_id(source).unwrap()];
        assert_eq!(sb.view.sel().head, sb.rope().line_to_char(2) + 2);
        assert_eq!(head(&ed, preview), usize::from(k));

        // Step 4: the wheel over the source pane moves only the source.
        draw(&mut ed, 81, 20, false);
        let (_, r) = ed.focused_group().aside.unwrap();
        mouse(&mut ed, K::Down(B::Left), (r.x + 1, r.y), none);
        mouse(&mut ed, K::Up(B::Left), (r.x + 1, r.y), none);
        assert_eq!(side(&ed), Side::Preview);
        draw(&mut ed, 81, 20, false);
        let (_, r) = ed.focused_group().aside.unwrap();
        let (st, pt) = (top(&ed, source), top(&ed, preview));
        mouse(&mut ed, K::ScrollDown, (r.x + 1, r.y + 1), none);
        ed.check_invariants();
        assert!(top(&ed, source).line > st.line);
        assert_eq!(top(&ed, preview), pt);
        assert_eq!(side(&ed), Side::Preview);

        // Step 5: too narrow for two panes.
        draw(&mut ed, 40, 20, false);
        assert!(ed.focused_group().aside.is_none());
        assert!(ed.focused_group().split_rects().is_none());
        assert_eq!(ed.text_area().right(), 40);
        let s = side(&ed);
        mouse(&mut ed, K::Down(B::Left), (5, 5), none);
        mouse(&mut ed, K::Down(B::Left), (35, 5), none);
        assert_eq!(side(&ed), s);
        draw(&mut ed, 41, 20, false);
        assert!(ed.focused_group().aside.is_some());
    }

    #[test]
    fn a_faced_tab_sends_keys_to_its_side() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n\ntext\n");
        let (source, preview) = face(&mut ed, M::Preview);
        assert_eq!(ed.active_buffer().unwrap().id, preview);
        assert_eq!(ed.tab_index(), ed.index_of_id(source));
        assert_eq!(ed.tab_order(), vec![ed.index_of_id(source).unwrap()]);
        assert_eq!(ed.buffers.len(), 2);
        let (g, slot) = (ed.focused, ed.focused_group().active.unwrap());
        ed.face_markdown(g, slot, preview, M::Split);
        ed.check_invariants();
        assert_eq!(ed.active_buffer().unwrap().id, source);
        assert_eq!(ed.focused_group().views[slot].md.as_ref().unwrap().preview, preview);
        act(&mut ed, EditorAction::InsertText("x".into()));
        assert!(ed.buffers[ed.index_of_id(source).unwrap()].text().contains('x'));
        assert_eq!(ed.unface(g, slot), Some(preview));
        assert!(ed.focused_group().views[slot].md.is_none());
        let at = ed.index_of_id(preview).unwrap();
        ed.force_close(at);
        ed.check_invariants();
        assert_eq!(ed.buffers.len(), 1);
    }

    #[test]
    fn a_preview_id_shows_its_faced_tab() {
        use super::super::preview::{MarkdownMode as M, Side};
        for mode in [M::Preview, M::Split] {
            let mut ed = Editor::new(&Config::default());
            open(&mut ed, "a.md", "# T\n");
            let (_, preview) = face(&mut ed, mode);
            open(&mut ed, "b.txt", "b\n");
            assert_ne!(ed.active_buffer().unwrap().id, preview);
            let at = ed.index_of_id(preview).unwrap();
            ed.activate_index(at);
            ed.check_invariants();
            assert_eq!(ed.active_buffer().unwrap().id, preview);
            assert_eq!(ed.focused_group().views.len(), 2);
            let slot = ed.focused_group().active.unwrap();
            assert_eq!(ed.focused_group().views[slot].md.as_ref().unwrap().side, Side::Preview);
        }
    }

    #[test]
    fn split_of_a_faced_tab_forks_the_source() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (source, _) = face(&mut ed, M::Preview);
        let old = ed.focused;
        act(&mut ed, EditorAction::SplitRight);
        let g = ed.focused_group();
        assert_eq!((g.tab_id(), g.active_id()), (Some(source), Some(source)));
        assert!(g.views[g.active.unwrap()].md.is_none());
        assert!(ed.group(old).unwrap().views[0].md.is_some());
        assert_eq!(ed.buffers.len(), 2);
    }

    #[test]
    #[should_panic(expected = "a preview is the face of one tab")]
    fn a_preview_faced_twice_fails_the_invariants() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (_, preview) = face(&mut ed, M::Preview);
        act(&mut ed, EditorAction::SplitRight);
        let face = MdFace { preview, mode: M::Preview, side: Side::Preview, synced: None };
        let g = ed.focused_group_mut();
        let slot = g.active.unwrap();
        g.views[slot].md = Some(face);
        ed.check_invariants();
    }

    #[test]
    fn closing_a_faced_tab_closes_its_preview() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "b.txt", "b\n");
        open(&mut ed, "a.md", "# T\n");
        let (source, _) = face(&mut ed, M::Preview);
        act(&mut ed, EditorAction::CloseTab);
        assert_eq!(ed.buffers.len(), 1);
        assert!(ed.markdown_preview_of(source).is_none());
        // Closing the preview alone leaves its tab in Source mode.
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (source, preview) = face(&mut ed, M::Preview);
        let at = ed.index_of_id(preview).unwrap();
        ed.force_close(at);
        ed.check_invariants();
        assert_eq!(ed.buffers.len(), 1);
        assert!(ed.focused_group().views[0].md.is_none());
        assert_eq!(ed.active_buffer().unwrap().id, source);
        assert_eq!(ed.active_buffer().unwrap().text(), "# T\n");
    }

    #[test]
    fn dropping_one_view_of_a_faced_source_keeps_the_source() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        act(&mut ed, EditorAction::SplitRight);
        act(&mut ed, EditorAction::PrevGroup);
        let (source, _) = face(&mut ed, M::Preview);
        act(&mut ed, EditorAction::CloseTab);
        ed.check_invariants();
        assert!(ed.markdown_preview_of(source).is_none());
        assert_eq!(ed.buffers.len(), 1);
        assert!(ed.groups.iter().flat_map(|g| &g.views).all(|v| v.md.is_none()));
        // Unsplit from the faced group drops the duplicate and its preview.
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        act(&mut ed, EditorAction::SplitRight);
        act(&mut ed, EditorAction::PrevGroup);
        let (source, _) = face(&mut ed, M::Preview);
        act(&mut ed, EditorAction::Unsplit);
        ed.check_invariants();
        assert!(ed.markdown_preview_of(source).is_none());
        assert_eq!(ed.buffers.len(), 1);
    }

    #[test]
    fn closing_a_preview_faced_tab_keeps_back_working() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "b.txt", "b\n");
        open(&mut ed, "a.md", "# T\n");
        face(&mut ed, M::Preview);
        act(&mut ed, EditorAction::CloseTab);
        let fx = act(&mut ed, EditorAction::NavBack);
        assert!(matches!(fx.as_slice(), [Effect::OpenFile(p)] if p == std::path::Path::new("/tmp/a.md")), "{fx:?}");
    }

    #[test]
    fn closing_a_preview_clears_the_face_saved_by_a_resolver() {
        use super::super::preview::MarkdownMode as M;
        use crate::git::merge::MergeTexts;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (_, preview) = face(&mut ed, M::Preview);
        let texts = MergeTexts { base: "a\n".into(), ours: "b\n".into(), theirs: "c\n".into() };
        ed.open_merge(PathBuf::from("/tmp/m.rs"), "m.rs".into(), texts, ["a".into(), "b".into()], String::new(), &Theme::default());
        ed.force_close(ed.index_of_id(preview).unwrap());
        ed.check_invariants();
        assert!(ed.merge.as_ref().unwrap().saved.groups.iter().flat_map(|g| &g.views).all(|v| v.md.is_none()));
    }

    #[test]
    fn tab_limit_counts_faces_saved_by_a_resolver() {
        use super::super::preview::MarkdownMode as M;
        use crate::git::merge::MergeTexts;
        let mut config = Config::default();
        config.editor.max_tabs = 5;
        let mut ed = Editor::new(&config);
        open(&mut ed, "b.txt", "b\n");
        open(&mut ed, "a.md", "# T\n");
        face(&mut ed, M::Preview);
        let texts = MergeTexts { base: "a\n".into(), ours: "b\n".into(), theirs: "c\n".into() };
        ed.open_merge(PathBuf::from("/tmp/m.rs"), "m.rs".into(), texts, ["a".into(), "b".into()], String::new(), &Theme::default());
        // b.txt, a.md and the resolver's three panes fit the limit; the preview does not count.
        assert_eq!(ed.buffers.len(), 6);
        assert_eq!(ed.enforce_tab_limit(), 0);
        assert!(ed.index_of(&PathBuf::from("/tmp/b.txt")).is_some());
    }

    #[test]
    fn closing_the_source_of_a_faced_tab_closes_both() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (source, _) = face(&mut ed, M::Preview);
        ed.force_close(ed.index_of_id(source).unwrap());
        ed.check_invariants();
        assert!(ed.buffers.is_empty());
    }

    #[test]
    fn move_to_opposite_carries_the_face() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "b.txt", "b\n");
        act(&mut ed, EditorAction::SplitRight);
        act(&mut ed, EditorAction::PrevGroup);
        open(&mut ed, "a.md", "# T\n");
        let (source, preview) = face(&mut ed, M::Preview);
        let left = ed.focused;
        act(&mut ed, EditorAction::MoveTabToOppositeGroup);
        ed.check_invariants();
        assert_ne!(ed.focused, left);
        let g = ed.focused_group();
        assert_eq!(g.views[g.active.unwrap()].md.as_ref().map(|f| f.preview), Some(preview));
        assert_eq!(ed.active_buffer().unwrap().id, preview);
        assert!(ed.group(left).unwrap().slot_of(source).is_none());
        assert_eq!(ed.buffers.len(), 3);
    }

    #[test]
    fn tab_limit_ignores_faced_previews() {
        use super::super::preview::MarkdownMode as M;
        let mut config = Config::default();
        config.editor.max_tabs = 2;
        let mut ed = Editor::new(&config);
        open(&mut ed, "b.txt", "b\n");
        open(&mut ed, "a.md", "# T\n");
        face(&mut ed, M::Preview);
        assert_eq!(ed.enforce_tab_limit(), 0);
        assert!(ed.index_of(&PathBuf::from("/tmp/b.txt")).is_some());
    }

    #[test]
    fn a_preview_mode_tab_names_its_mode() {
        use super::super::preview::MarkdownMode as M;
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.md", "# T\n");
        let (_, preview) = face(&mut ed, M::Preview);
        assert_eq!(ed.tab_names(), ["a.md · Preview"]);
        assert!(row(&draw(&mut ed, 60, 8, false), 0).contains("a.md · Preview"));
        let (g, slot) = (ed.focused, ed.focused_group().active.unwrap());
        ed.face_markdown(g, slot, preview, M::Split);
        let r = row(&draw(&mut ed, 60, 8, false), 0);
        assert!(r.contains("a.md") && !r.contains("· Preview"));
    }

    #[test]
    fn gutter_rects_follow_the_groups() {
        let mut ed = Editor::new(&Config::default());
        draw(&mut ed, 60, 12, false);
        assert!(ed.gutter_rects().is_empty());
        open(&mut ed, "a.txt", &lines(20));
        draw(&mut ed, 60, 12, false);
        let (area, text) = (ed.focused_group().last_area, ed.text_area());
        assert_eq!(ed.gutter_rects(), vec![Rect::new(area.x, text.y, text.x - area.x, text.height)]);
        assert!(ed.gutter_rects()[0].width > 0);
        act(&mut ed, EditorAction::SplitRight);
        draw(&mut ed, 60, 12, false);
        let rects = ed.gutter_rects();
        assert_eq!(rects.len(), 2);
        let second = ed.groups.iter().map(|g| g.last_area.x).max().unwrap();
        assert!(second > 0);
        assert!(rects.iter().any(|r| r.x == second));
    }

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn focus_moves_by_direction() {
        use EditorAction::{FocusGroupDown, FocusGroupLeft, FocusGroupRight, FocusGroupUp};
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", &lines(40));
        act(&mut ed, EditorAction::SplitRight);
        let r = ed.focused;
        act(&mut ed, EditorAction::SplitDown);
        let br = ed.focused;
        let l = ed.group_ids()[0];
        assert!(l != r && r != br);
        // Undrawn: the virtual area gives the same geometry.
        act(&mut ed, FocusGroupUp);
        assert_eq!(ed.focused, r);
        act(&mut ed, FocusGroupLeft);
        assert_eq!(ed.focused, l);
        for a in [FocusGroupUp, FocusGroupDown, FocusGroupLeft] {
            act(&mut ed, a);
            assert_eq!(ed.focused, l, "nothing on that side of the left group");
        }
        ed.focus_group(r);
        act(&mut ed, FocusGroupDown);
        assert_eq!(ed.focused, br);
        act(&mut ed, FocusGroupRight);
        assert_eq!(ed.focused, br, "no wrap-around");
        // Drawn: the caret row picks between the two right groups.
        draw(&mut ed, 100, 30, false);
        for (line, want) in [(0, r), (25, br)] {
            ed.focus_group(l);
            let i = ed.active().unwrap();
            ed.buffers[i].goto_line(line, 0);
            draw(&mut ed, 100, 30, false);
            act(&mut ed, FocusGroupRight);
            assert_eq!(ed.focused, want, "caret on line {line}");
        }
    }

    #[test]
    fn close_for_branch_swap_keeps_dirty_and_kept_tabs() {
        let mut ed = Editor::new(&Config::default());
        for n in ["a.txt", "b.txt", "c.txt"] {
            open(&mut ed, n, "x\n");
        }
        let b = ed.index_of(std::path::Path::new("/tmp/b.txt")).unwrap();
        ed.activate_index(b);
        act(&mut ed, EditorAction::InsertText("!".into()));
        act(&mut ed, EditorAction::SplitRight);
        let closed = ed.close_for_branch_swap(&[PathBuf::from("/tmp/a.txt")]);
        assert_eq!(closed, 1);
        let mut names = ed.tab_names();
        names.sort();
        assert_eq!(names, ["a.txt", "b.txt"]);
        assert_eq!(ed.group_ids().len(), 1);
        ed.check_invariants();
    }

    #[test]
    fn split_forks_the_view_and_edits_move_the_other_caret() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", "hello world\n");
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(6));
        let left = ed.focused;
        act(&mut ed, EditorAction::SplitRight);
        assert_ne!(ed.focused, left);
        assert_eq!(ed.group_ids(), [left, ed.focused]);
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 6, "the new view starts at the same caret");
        // Typing in the right group moves the left group's caret.
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(0));
        act(&mut ed, EditorAction::InsertText(">> ".into()));
        act(&mut ed, EditorAction::PrevGroup);
        assert_eq!(ed.focused, left);
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 9);
        // Undo in the left group puts the right group's caret back too.
        act(&mut ed, EditorAction::Undo);
        act(&mut ed, EditorAction::NextGroup);
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 0);
        assert_eq!(ed.buffers.len(), 1, "one buffer, two views");
    }

    #[test]
    fn an_edit_of_a_buffer_shown_elsewhere_maps_its_parked_views() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", "one two\n");
        act(&mut ed, EditorAction::SplitDown);
        open(&mut ed, "b.txt", "other\n");
        // a.txt's live view is in the first group now; the second shows b.
        let a = ed.index_of(&PathBuf::from("/tmp/a.txt")).unwrap();
        ed.buffers[a].view.set_sel(Selection::point(4));
        act(&mut ed, EditorAction::PrevGroup);
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(4));
        act(&mut ed, EditorAction::NextGroup);
        // A language server edit lands in a.txt, live in the first group.
        let b = &mut ed.buffers[a];
        b.apply(vec![Change::insert(0, "zero ")], b.view.sel(), TxKind::Other);
        act(&mut ed, EditorAction::PrevGroup);
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 4, "the live view keeps what the edit set");
        // The second group's view of a.txt was parked: shown again, it maps.
        let g = ed.focused;
        act(&mut ed, EditorAction::NextGroup);
        let slot = ed.focused_group().slot_of(ed.buffers[a].id).unwrap();
        ed.show(slot);
        ed.check_invariants();
        assert_eq!(ed.active_buffer().unwrap().view.sel().head, 9);
        assert_ne!(ed.focused, g);
    }

    #[test]
    fn disk_reload_maps_live_and_parked_carets_by_line() {
        let dir = std::env::temp_dir().join(format!("jetl-test-reload-groups-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        let old = lines(30);
        let new = format!("top 1\ntop 2\n{old}");
        std::fs::write(&path, &new).unwrap();
        let mut ed = Editor::new(&Config::default());
        ed.open_text(path.clone(), &old, false, &Theme::default());
        let at = ed.buffers[0].rope().line_to_char(10) + 2;
        ed.active_buffer_mut().unwrap().view.set_sel(Selection::point(at));
        let first = ed.focused;
        act(&mut ed, EditorAction::SplitRight);
        assert_ne!(ed.focused, first);
        ed.buffers[0].disk_mtime = Some(std::time::UNIX_EPOCH);
        let mut sink = Vec::new();
        assert!(ed.reload_clean(&path, new.clone(), crate::editor::buffer::file_mtime(&path), &mut sink));
        assert_eq!(ed.buffers[0].text(), new);
        let line = |ed: &Editor| ed.active_buffer().unwrap().cursor_line_col();
        // The live view (right group).
        assert_eq!(line(&ed), (12, 2));
        // The parked view (left group), brought up to date at the next frame.
        ed.sync_parked();
        act(&mut ed, EditorAction::PrevGroup);
        assert_eq!(ed.focused, first);
        assert_eq!(line(&ed), (12, 2));
        ed.check_invariants();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_tabs_with_views_elsewhere_and_unsplit() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", "a\n");
        open(&mut ed, "b.txt", "b\n");
        act(&mut ed, EditorAction::InsertText("dirty ".into()));
        act(&mut ed, EditorAction::SplitRight);
        open(&mut ed, "c.txt", "c\n");
        assert_eq!(ed.tab_names(), ["b.txt", "c.txt"]);
        // Closing the dirty buffer's tab here asks nothing: the left group
        // still shows it.
        ed.show_slot(0);
        assert!(act(&mut ed, EditorAction::CloseTab).is_empty());
        assert_eq!(ed.tab_names(), ["c.txt"]);
        // Its last tab asks.
        act(&mut ed, EditorAction::PrevGroup);
        ed.show_slot(1);
        let fx = act(&mut ed, EditorAction::CloseTab);
        assert!(matches!(fx.as_slice(), [Effect::Dialog(d)] if matches!(d.id, DialogId::CloseTabDirty(_))));
        // Unsplit merges the right group's tabs into the left one, once each.
        act(&mut ed, EditorAction::NextGroup);
        open(&mut ed, "a.txt", "a\n");
        act(&mut ed, EditorAction::Unsplit);
        assert_eq!(ed.groups.len(), 1);
        assert_eq!(ed.tab_names(), ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(ed.active_buffer().unwrap().name, "a.txt", "the merged group's tab stays shown");
        // Closing a group's last tab removes the group.
        act(&mut ed, EditorAction::SplitDown);
        act(&mut ed, EditorAction::CloseTab);
        assert_eq!(ed.groups.len(), 1);
        assert_eq!(ed.buffers.len(), 3);
    }

    #[test]
    fn tab_limit_counts_buffers_and_spares_shown_tabs() {
        let mut config = Config::default();
        config.editor.max_tabs = 2;
        let mut ed = Editor::new(&config);
        open(&mut ed, "a.txt", "a\n");
        act(&mut ed, EditorAction::SplitRight);
        open(&mut ed, "b.txt", "b\n");
        assert_eq!(ed.enforce_tab_limit(), 0, "two buffers in three tabs");
        open(&mut ed, "c.txt", "c\n");
        // a is shown in the left group, c on the right: b goes.
        assert_eq!(ed.enforce_tab_limit(), 1);
        assert!(ed.index_of(&PathBuf::from("/tmp/b.txt")).is_none());
        ed.check_invariants();
    }

    #[test]
    fn split_is_refused_when_too_small_and_unsplit_all_keeps_the_tab() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", "a\n");
        draw(&mut ed, 40, 10, false);
        let fx = act(&mut ed, EditorAction::SplitRight);
        assert!(matches!(fx.as_slice(), [Effect::Notify(_, t)] if t == "Not enough room to split"));
        act(&mut ed, EditorAction::SplitDown);
        draw(&mut ed, 40, 10, false);
        act(&mut ed, EditorAction::SplitDown);
        assert_eq!(ed.groups.len(), 2, "a 4-row group does not split again");
        open(&mut ed, "b.txt", "b\n");
        act(&mut ed, EditorAction::UnsplitAll);
        assert_eq!((ed.groups.len(), ed.active_buffer().unwrap().name.as_str()), (1, "b.txt"));
    }

    #[test]
    fn groups_render_side_by_side_with_their_own_scroll_and_cursor() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", &lines(100));
        open(&mut ed, "b.txt", "b\n");
        ed.show_slot(0);
        act(&mut ed, EditorAction::SplitRight);
        draw(&mut ed, 100, 30, false);
        act(&mut ed, EditorAction::ScrollDown(50));
        let screen = draw(&mut ed, 100, 30, false);
        let top = row(&screen, 0);
        assert!(top.starts_with("  a.txt ×   b.txt × "), "{top}");
        assert_eq!(ed.focused_group().last_area, Rect::new(50, 0, 50, 30));
        assert!(top.chars().skip(50).collect::<String>().starts_with("  a.txt × "), "{top}");
        assert_eq!(screen[(49, 0)].symbol(), "│");
        // Left: from line 1; right: scrolled to line 51.
        let body = row(&screen, 1);
        assert!(body.contains("line 0") && body.contains("line 50"), "{body}");
        // The cursor is in the focused (right) group only.
        let left = ed.groups[0].caret_cell.unwrap();
        let right = ed.focused_group().caret_cell;
        assert!(left.0 < 49 && right.is_none(), "the right caret is scrolled out");
        assert_ne!(screen[(left.0, left.1)].bg, Theme::default().current_line_bg);
        // With its caret in view the focused group gets the terminal cursor.
        ed.goto_line(60, 1);
        let mut term = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| ed.render(f, Rect::new(0, 0, 100, 1), Rect::new(0, 1, 100, 29), true, &Theme::default())).unwrap();
        use ratatui::backend::Backend;
        let cursor = term.backend_mut().get_cursor_position().unwrap();
        assert_eq!(Some((cursor.x, cursor.y)), ed.caret_cell());
        assert!(cursor.x > 50);
        // Zen mode: no tab bars, the split stays.
        let screen = draw(&mut ed, 100, 30, true);
        assert_eq!(screen[(49, 0)].symbol(), "│");
        assert!(row(&screen, 0).contains("line 0"));
    }

    #[test]
    fn move_to_opposite_group_splits_or_moves() {
        let mut ed = Editor::new(&Config::default());
        open(&mut ed, "a.txt", "a\n");
        // A group's only tab: the split keeps a copy.
        act(&mut ed, EditorAction::MoveTabToOppositeGroup);
        assert_eq!((ed.groups.len(), ed.buffers.len()), (2, 1));
        act(&mut ed, EditorAction::UnsplitAll);
        open(&mut ed, "b.txt", "b\n");
        act(&mut ed, EditorAction::MoveTabToOppositeGroup);
        assert_eq!(ed.tab_names(), ["b.txt"]);
        act(&mut ed, EditorAction::PrevGroup);
        assert_eq!(ed.tab_names(), ["a.txt"]);
        // Moved back, the right group loses its last tab and goes.
        act(&mut ed, EditorAction::NextGroup);
        act(&mut ed, EditorAction::MoveTabToOppositeGroup);
        assert_eq!(ed.groups.len(), 1);
        assert_eq!((ed.tab_names(), ed.active_buffer().unwrap().name.as_str()), (vec!["a.txt".to_string(), "b.txt".into()], "b.txt"));
    }

    #[test]
    fn a_diff_tab_keeps_one_view_across_groups() {
        use crate::git::model::DiffKey;
        let mut ed = Editor::new(&Config::default());
        let t = TestCtx::new();
        let mut cx = t.cx();
        let keys = vec![DiffKey::Commit { sha: "1a2b3c4d5e6f".into(), rel: "x.txt".into(), old: None }];
        let di = ed.open_diff_tab("Diff", keys.clone(), 0, &mut cx);
        let id = ed.buffers[di].id;
        // (a) a lone diff tab is not copied by move-to-opposite.
        let fx = act(&mut ed, EditorAction::MoveTabToOppositeGroup);
        assert!(fx.iter().any(|e| matches!(e, Effect::Notify(Level::Info, m) if m == "A diff tab cannot be split")));
        assert_eq!((ed.groups.len(), ed.view_count(id)), (1, 1));
        // (b) with the diff in group A and focus in B, reopening and the switcher path focus A.
        open(&mut ed, "a.txt", "a\n");
        act(&mut ed, EditorAction::SplitRight);
        let b = ed.focused;
        let a = ed.group_ids().into_iter().find(|g| *g != b).unwrap();
        ed.move_tab_across(b, id, a, None);
        ed.focus_group(b);
        assert_eq!(ed.view_count(id), 1);
        assert_eq!(ed.focused, b);
        let j = ed.open_diff_tab("Diff", keys, 0, &mut cx);
        assert_eq!((j, ed.focused, ed.view_count(id)), (di, a, 1));
        ed.focus_group(b);
        ed.activate_index(di);
        assert_eq!((ed.focused, ed.view_count(id)), (a, 1));
        ed.check_invariants();
    }
}
