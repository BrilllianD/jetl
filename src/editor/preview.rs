//! The Markdown preview tab: a read-only pathless buffer holding a file's
//! rendered text (`ui::markdown::render`), coloured by the render's spans
//! instead of tree-sitter, re-rendered when its source changes.

use std::ops::Range;

use ratatui::layout::Rect;
use ratatui::style::Style;
use serde::{Deserialize, Serialize};

use super::Editor;
use super::buffer::{Buffer, BufferId};
use super::selection::Selection;
use super::syntax::Highlights;
use super::undo::{Change, TxKind, UndoStack};
use crate::config::theme::Theme;
use crate::ctx::Ctx;
use crate::event::{Effect, Level};
use crate::ui::markdown::{Marks, Rendered};

/// What a preview tab shows: the buffer it renders, the version of that
/// buffer it rendered and the styles of its text.
#[derive(Debug, Clone)]
pub struct MarkdownPreview {
    pub source: BufferId,
    /// The source's `Buffer::version` at the last render; `u64::MAX` marks
    /// the preview stale (a theme change), so the next tick renders again.
    pub version: u64,
    /// Sorted, non-overlapping char ranges of the preview's text.
    pub spans: Vec<(Range<usize>, Style)>,
    /// The render's line map, links and anchors.
    pub marks: Marks,
}

impl MarkdownPreview {
    /// The spans that meet the lines `lines` of `rope`, as the view's
    /// highlights.
    pub fn highlights(&self, rope: &ropey::Rope, lines: Range<usize>) -> Highlights {
        let end_line = lines.end.min(rope.len_lines());
        let start_line = lines.start.min(end_line);
        let start = rope.line_to_char(start_line);
        let end = if end_line >= rope.len_lines() { rope.len_chars() } else { rope.line_to_char(end_line) };
        let first = self.spans.partition_point(|(r, _)| r.end <= start);
        let spans = self.spans[first..].iter().take_while(|(r, _)| r.start < end).cloned().collect();
        Highlights { spans }
    }
}

/// How a Markdown tab shows: its source, source and preview side by side,
/// or the preview alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkdownMode {
    #[default]
    Source,
    Split,
    Preview,
}

/// The least width of a Split pane; a body narrower than twice this plus the
/// separator column draws the focused side alone.
pub const SPLIT_MIN: u16 = 20;

/// `[source, separator, preview]` of a Split tab's `body`, or `None` when
/// it is too narrow for two panes.
pub fn split_panes(body: Rect) -> Option<[Rect; 3]> {
    let w = body.width;
    if w < 2 * SPLIT_MIN + 1 {
        return None;
    }
    let left = (w - 1) / 2;
    let right = w - 1 - left;
    let pane = |x: u16, width: u16| Rect::new(x, body.y, width, body.height);
    Some([pane(body.x, left), pane(body.x + left, 1), pane(body.x + left + 1, right)])
}

/// The pane of a faced tab that keys go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Source,
    Preview,
}

/// The preview a Markdown tab carries: a buffer with no view of its own,
/// shown in the tab's place (Preview) or beside it (Split).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdFace {
    pub preview: BufferId,
    /// Split or Preview, never Source.
    pub mode: MarkdownMode,
    /// Where keys go; in Preview mode always `Side::Preview`.
    pub side: Side,
    /// (source top line, preview top line) after the last scroll sync.
    pub synced: Option<(usize, usize)>,
}

/// Whether `b` is a Markdown file: its language, or else its extension.
pub fn is_markdown(b: &Buffer) -> bool {
    b.language().is_some_and(|d| d.name == "markdown")
        || b.path.as_deref().and_then(|p| p.extension()).is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// Every style over the theme's text colour, so a span with only a
/// modifier (bold, italic) does not fall back to the terminal's colour.
fn preview_spans(spans: Vec<(Range<usize>, Style)>, theme: &Theme) -> Vec<(Range<usize>, Style)> {
    spans.into_iter().map(|(r, s)| (r, Style::default().fg(theme.fg).patch(s))).collect()
}

impl Editor {
    /// Test only: face the focused group's shown tab, which must be `source`
    /// and unfaced, with a fresh preview in Preview mode; returns the
    /// preview's index.
    #[cfg(test)]
    pub fn open_markdown_preview(&mut self, source: BufferId, rendered: Rendered, theme: &Theme) -> usize {
        let g = self.focused_group();
        debug_assert_eq!(g.tab_id(), Some(source));
        let active = g.active.expect("a shown tab");
        debug_assert!(g.views[active].md.is_none(), "the shown tab has a face already");
        let id = self.new_markdown_preview(source, rendered, theme);
        self.face_markdown(self.focused, active, id, MarkdownMode::Preview);
        self.index_of_id(id).expect("the preview was just pushed")
    }

    /// Push the preview buffer of `source` showing `rendered`, with no view
    /// and no activation; returns its id.
    pub fn new_markdown_preview(&mut self, source: BufferId, rendered: Rendered, theme: &Theme) -> BufferId {
        let (name, version) = match self.index_of_id(source).map(|i| &self.buffers[i]) {
            Some(b) => (b.path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()), b.version()),
            None => (None, 0),
        };
        let id = self.next_id;
        self.next_id += 1;
        let mut buf = Buffer::from_text(id, None, &rendered.text, false);
        buf.name = format!("Preview {}", name.as_deref().unwrap_or("untitled"));
        buf.read_only = true;
        buf.indent = super::indent::FileSettings::default().indent(buf.rope(), self.tab_width);
        buf.view.wrap.on = true;
        buf.preview = Some(MarkdownPreview { source, version, spans: preview_spans(rendered.spans, theme), marks: rendered.marks });
        self.buffers.push(buf);
        id
    }

    /// Give tab `slot` of group `g` the face `preview` in `mode`. A tab that
    /// has a face keeps its preview and takes the new mode.
    pub fn face_markdown(&mut self, g: super::groups::GroupId, slot: usize, preview: BufferId, mode: MarkdownMode) {
        debug_assert!(mode != MarkdownMode::Source, "a face is Split or Preview");
        if mode == MarkdownMode::Source {
            return;
        }
        let side = if mode == MarkdownMode::Split { Side::Source } else { Side::Preview };
        let Some(v) = self.group_mut(g).and_then(|gr| gr.views.get_mut(slot)) else { return };
        match &mut v.md {
            Some(f) => {
                f.mode = mode;
                f.side = side;
                f.synced = None;
            }
            None => v.md = Some(MdFace { preview, mode, side, synced: None }),
        }
    }

    /// Remove the face of tab `slot` of group `g`; the caller closes the
    /// returned preview.
    pub fn unface(&mut self, g: super::groups::GroupId, slot: usize) -> Option<BufferId> {
        self.group_mut(g)?.views.get_mut(slot)?.md.take().map(|f| f.preview)
    }

    /// The preview buffer of `source`, if one is open.
    #[cfg(test)]
    pub fn markdown_preview_of(&self, source: BufferId) -> Option<BufferId> {
        self.buffers.iter().find(|b| b.preview.as_ref().is_some_and(|p| p.source == source)).map(|b| b.id)
    }

    /// Show buffer `id`: in the focused group when it has the tab, else in
    /// the first group that does, else as a new tab in the focused group.
    pub fn focus_buffer_tab(&mut self, id: BufferId) {
        let Some(at) = self.index_of_id(id) else { return };
        if self.focused_group().slot_of(id).is_none()
            && let Some((g, slot)) = self.group_ids().into_iter().find_map(|g| Some((g, self.group(g)?.slot_of(id)?)))
        {
            self.activate_slot(g, slot);
            return;
        }
        self.activate_index(at);
    }

    /// Render again every preview whose source changed since (or that a
    /// theme change marked stale). True when any was rendered.
    pub fn refresh_markdown_previews(&mut self, theme: &Theme) -> bool {
        let due: Vec<(usize, String, u64)> = self
            .buffers
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let p = b.preview.as_ref()?;
                let src = &self.buffers[self.index_of_id(p.source)?];
                (src.version() != p.version).then(|| (i, src.text(), src.version()))
            })
            .collect();
        let any = !due.is_empty();
        for (i, text, version) in due {
            let r = crate::ui::markdown::render(&text, theme);
            let b = &mut self.buffers[i];
            b.set_preview_text(&r.text);
            if let Some(p) = b.preview.as_mut() {
                p.spans = preview_spans(r.spans, theme);
                p.marks = r.marks;
                p.version = version;
            }
        }
        any
    }
}

/// One frame's scroll sync of a drawn Split tab (C11).
pub(super) struct ScrollSync {
    source: BufferId,
    preview: BufferId,
    expect: Option<usize>,
    /// The preview's top before its own draw, noted on both paths after the
    /// follow step: a scroll that draw makes (a caret moved past the edge, a
    /// resize) is recorded as unsettled and asks for one more frame.
    preview_pre: Option<usize>,
}

/// Move the top of `b` to `line` and pin its follow key, so the render does
/// not scroll it back to its caret.
fn pin_top(b: &mut Buffer, line: usize) {
    use super::rows::Row;
    b.view.set_top(Row::line(line.min(b.len_lines() - 1)));
    // Size (0, 0): no caret is on screen at that size, so a pane that also
    // resized on this frame is not scrolled back to its caret by `view::render`.
    b.view.follow_key = Some((b.view.sel().head, b.version(), 0, 0));
}

impl Editor {
    /// Before either pane of a Split tab is drawn: when the preview moved
    /// since the last sync and the source did not, the source follows it.
    /// None (nothing written) when the preview is stale.
    pub(super) fn scroll_sync_start(&mut self, source: BufferId, face: &MdFace) -> Option<ScrollSync> {
        let si = self.index_of_id(source)?;
        let pi = self.index_of_id(face.preview)?;
        let p = self.buffers[pi].preview.as_ref().filter(|p| p.version == self.buffers[si].version())?;
        let (st, pt) = (self.buffers[si].view.scroll_line, self.buffers[pi].view.scroll_line);
        let expect = match face.synced {
            None => None,
            Some((ss, ps)) if st == ss && pt != ps => {
                let line = p.marks.source_line(pt);
                let b = &mut self.buffers[si];
                pin_top(b, line);
                Some(b.view.scroll_line)
            }
            Some((ss, _)) => Some(ss),
        };
        Some(ScrollSync { source, preview: face.preview, expect, preview_pre: None })
    }

    /// After the source is drawn: a source whose top moved moves the preview.
    pub(super) fn scroll_sync_follow(&mut self, s: &ScrollSync) {
        let (Some(si), Some(pi)) = (self.index_of_id(s.source), self.index_of_id(s.preview)) else { return };
        let st = self.buffers[si].view.scroll_line;
        if s.expect == Some(st) {
            return;
        }
        let Some(line) = self.buffers[pi].preview.as_ref().map(|p| p.marks.preview_line(st)) else { return };
        pin_top(&mut self.buffers[pi], line);
    }

    /// After the follow step, before the preview is drawn (focused, or aside on the source's own
    /// draw): note its top.
    pub(super) fn scroll_sync_hold_preview(&self, s: &mut ScrollSync) {
        s.preview_pre = self.index_of_id(s.preview).map(|pi| self.buffers[pi].view.scroll_line);
    }

    /// After both panes are drawn: remember both tops.
    pub(super) fn scroll_sync_end(&mut self, gi: usize, s: &ScrollSync) {
        let (Some(si), Some(pi)) = (self.index_of_id(s.source), self.index_of_id(s.preview)) else { return };
        let tops = (self.buffers[si].view.scroll_line, s.preview_pre.unwrap_or(self.buffers[pi].view.scroll_line));
        let moved = s.preview_pre.is_some_and(|pre| pre != self.buffers[pi].view.scroll_line);
        let g = &mut self.groups[gi];
        if let Some(f) = g.active.and_then(|a| g.views.get_mut(a)).and_then(|v| v.md.as_mut())
            && f.preview == s.preview
        {
            f.synced = Some(tops);
            self.frame_sync_pending |= moved;
        }
    }

    /// Whether a drawn Split pair needs one more frame to settle; reading clears it.
    pub fn take_sync_pending(&mut self) -> bool {
        std::mem::take(&mut self.frame_sync_pending)
    }
}

/// A plain press on char `ch` of a preview buffer: follows the link whose text covers it.
/// An anchor target moves the caret and top to the heading; any other target is pushed as
/// `Effect::MarkdownLink`. False (nothing changed) without a preview or a link at `ch`.
pub(super) fn link_press(b: &mut Buffer, ch: usize, cx: &mut Ctx) -> bool {
    let Some(p) = b.preview.as_ref() else { return false };
    let Some(target) = p.marks.link_at(ch).map(str::to_owned) else { return false };
    let source = p.source;
    if let Some(slug) = target.strip_prefix('#') {
        match p.marks.anchor_line(slug) {
            Some(line) => {
                let line = line.min(b.len_lines() - 1);
                let at = b.rope().line_to_char(line);
                b.view.set_sel(Selection::point(at));
                pin_top(b, line);
            }
            None => cx.notify(Level::Info, format!("No heading for #{slug}")),
        }
    } else {
        cx.effects.push(Effect::MarkdownLink { source, target });
    }
    true
}

impl Buffer {
    /// Replace a preview's text, keeping its first visible line and caret
    /// line. The edit is not undoable and leaves the buffer clean. Shared
    /// with Find results tabs (`search_tab`).
    pub(super) fn set_preview_text(&mut self, text: &str) {
        let old = self.text();
        if old == text {
            return;
        }
        let (line, col) = self.cursor_line_col();
        let scroll = self.view.scroll_line;
        let shown = self.view.follow_key.filter(|k| (k.0, k.1) == (self.view.sel().head, self.version())).is_some();
        self.read_only = false;
        self.apply_then(vec![Change::replace(0, old, text)], TxKind::Other, |rope| {
            let l = line.min(rope.len_lines() - 1);
            let len = rope.line(l).chars().filter(|&c| c != '\n' && c != '\r').count();
            Selection::point(rope.line_to_char(l) + col.min(len))
        });
        self.read_only = true;
        self.undo = UndoStack::new();
        self.saved_state = self.undo.state_id();
        self.view.scroll_line = super::rows::Rows::new(&self.view.folds, self.len_lines()).visible(scroll);
        self.view.scroll_seg = 0;
        if shown {
            self.view.follow_key = self.view.follow_key.map(|(_, _, w, h)| (self.view.sel().head, self.version(), w, h));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::style::Modifier;

    use super::*;
    use crate::ctx::with_cx;

    fn buf(path: Option<&str>) -> Buffer {
        Buffer::from_text(1, path.map(PathBuf::from), "", false)
    }

    #[test]
    fn split_panes_share_the_body() {
        let widths = |w: u16| split_panes(Rect::new(0, 0, w, 5)).map(|r| r.map(|p| p.width));
        let p = split_panes(Rect::new(0, 0, 81, 5)).unwrap();
        assert_eq!([p[0].width, p[1].width, p[2].width], [40, 1, 40]);
        assert_eq!([p[0].x, p[1].x, p[2].x], [0, 40, 41]);
        assert_eq!(widths(82), Some([40, 1, 41]));
        assert_eq!(widths(41), Some([20, 1, 20]));
        assert_eq!(widths(40), None);
        for w in [41, 81, 82] {
            let [a, b, c] = widths(w).unwrap();
            assert_eq!(a + b + c, w);
            assert_eq!(a + c, w - 1);
        }
        let p = split_panes(Rect::new(5, 2, 81, 7)).unwrap();
        assert_eq!([p[0].x, p[1].x, p[2].x], [5, 45, 46]);
        assert!(p.iter().all(|r| r.y == 2 && r.height == 7));
    }

    #[test]
    fn markdown_files_are_told_by_extension() {
        assert!(is_markdown(&buf(Some("a.md"))));
        assert!(is_markdown(&buf(Some("b.markdown"))));
        assert!(is_markdown(&buf(Some("C.MD"))));
        // With language detection off, only the extension decides.
        let mut plain = buf(Some("C.MD"));
        plain.language_choice = crate::editor::buffer::LanguageChoice::Plain;
        assert!(is_markdown(&plain));
        assert!(!is_markdown(&buf(Some("a.rs"))));
        assert!(!is_markdown(&buf(None)));
    }

    #[test]
    fn highlights_keep_only_the_spans_of_the_window() {
        let rope = ropey::Rope::from_str("aa\nbb\ncc\ndd");
        let (s0, s3) = (Style::default().fg(ratatui::style::Color::Red), Style::default().fg(ratatui::style::Color::Blue));
        let p = MarkdownPreview { source: 0, version: 0, spans: vec![(0..2, s0), (9..11, s3)], marks: Marks::default() };
        assert!(p.highlights(&rope, 1..3).spans.is_empty());
        assert_eq!(p.highlights(&rope, 0..1).spans, vec![(0..2, s0)]);
        assert_eq!(p.highlights(&rope, 3..4).spans, vec![(9..11, s3)]);
        assert_eq!(p.highlights(&rope, 0..99).spans.len(), 2);
    }

    #[test]
    fn spans_take_the_text_colour_unless_they_have_their_own() {
        let theme = Theme::default();
        let own = Style::default().fg(ratatui::style::Color::Red);
        let out = preview_spans(vec![(0..1, Style::default().add_modifier(Modifier::BOLD)), (1..2, own)], &theme);
        assert_eq!(out[0].1, Style::default().fg(theme.fg).add_modifier(Modifier::BOLD));
        assert_eq!(out[1].1, own);
    }

    fn src_text() -> String {
        let filler = (0..40).map(|i| format!("para {i}\n\n")).collect::<String>();
        format!("see [x](#b) and [w](https://e.com) and [f](docs/a.md) and [n](#nope)\n\n{filler}# b\n")
    }

    /// An editor with the source open and its preview made; (editor, source id, preview id).
    fn fixture() -> (Editor, BufferId, BufferId) {
        let theme = Theme::default();
        let mut ed = Editor::new(&crate::config::Config::default());
        let text = src_text();
        ed.open_text(PathBuf::from("/tmp/a.md"), &text, false, &theme);
        let src = ed.focused_group().tab_id().unwrap();
        let pv = ed.new_markdown_preview(src, crate::ui::markdown::render(&text, &theme), &theme);
        (ed, src, pv)
    }

    fn link_start(ed: &Editor, pv: BufferId, target: &str) -> usize {
        let b = &ed.buffers[ed.index_of_id(pv).unwrap()];
        b.preview.as_ref().unwrap().marks.links.iter().find(|(_, t)| t == target).unwrap().0.start
    }

    fn press_at(ed: &mut Editor, id: BufferId, ch: usize) -> (bool, Vec<Effect>) {
        let i = ed.index_of_id(id).unwrap();
        let mut res = false;
        let fx = with_cx(|cx| res = link_press(&mut ed.buffers[i], ch, cx));
        (res, fx)
    }

    #[test]
    fn link_press_jumps_to_an_anchor() {
        let (mut ed, _, pv) = fixture();
        let i = ed.index_of_id(pv).unwrap();
        let l = ed.buffers[i].preview.as_ref().unwrap().marks.anchor_line("b").unwrap();
        assert!(l > 20, "{l}");
        let ch = link_start(&ed, pv, "#b");
        let (ok, fx) = press_at(&mut ed, pv, ch);
        assert!(ok);
        assert!(fx.is_empty(), "{fx:?}");
        let b = &ed.buffers[i];
        assert_eq!(b.view.sel().head, b.rope().line_to_char(l));
        assert_eq!(b.view.scroll_line, l);
    }

    #[test]
    fn link_press_without_heading_toasts() {
        let (mut ed, _, pv) = fixture();
        let i = ed.index_of_id(pv).unwrap();
        let before = (ed.buffers[i].view.sel(), ed.buffers[i].view.scroll_line);
        let ch = link_start(&ed, pv, "#nope");
        let (ok, fx) = press_at(&mut ed, pv, ch);
        assert!(ok);
        assert!(matches!(fx.as_slice(), [Effect::Notify(Level::Info, t)] if t == "No heading for #nope"), "{fx:?}");
        assert_eq!((ed.buffers[i].view.sel(), ed.buffers[i].view.scroll_line), before);
    }

    #[test]
    fn link_press_pushes_other_targets() {
        let (mut ed, src, pv) = fixture();
        assert_ne!(src, pv);
        for t in ["https://e.com", "docs/a.md"] {
            let ch = link_start(&ed, pv, t);
            let (ok, fx) = press_at(&mut ed, pv, ch);
            assert!(ok);
            assert!(matches!(fx.as_slice(), [Effect::MarkdownLink { source, target }] if *source == src && target == t), "{fx:?}");
        }
        // The space after "see" is outside every link; the source buffer has no preview.
        let (ok, fx) = press_at(&mut ed, pv, 3);
        assert!(!ok && fx.is_empty(), "{fx:?}");
        let (ok, fx) = press_at(&mut ed, src, 5);
        assert!(!ok && fx.is_empty(), "{fx:?}");
    }

    /// The editor with the tab faced as a Preview; (editor, source id, preview id).
    fn faced() -> (Editor, BufferId, BufferId) {
        let theme = Theme::default();
        let mut ed = Editor::new(&crate::config::Config::default());
        let text = src_text();
        ed.open_text(PathBuf::from("/tmp/a.md"), &text, false, &theme);
        let src = ed.focused_group().tab_id().unwrap();
        ed.open_markdown_preview(src, crate::ui::markdown::render(&text, &theme), &theme);
        let pv = ed.active_buffer().unwrap().id;
        (ed, src, pv)
    }

    fn draw(ed: &mut Editor, w: u16, h: u16) {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, w, 1), Rect::new(0, 1, w, h - 1), true, &theme)).unwrap();
    }

    /// The screen cell of preview char `ch` (short ASCII lines, no wrap).
    fn cell(ed: &Editor, pv: BufferId, ch: usize) -> (u16, u16) {
        let b = &ed.buffers[ed.index_of_id(pv).unwrap()];
        let line = b.rope().char_to_line(ch);
        let col = ch - b.rope().line_to_char(line);
        let ta = ed.text_area();
        (ta.x + col as u16, ta.y + (line - b.view.scroll_line) as u16)
    }

    fn press(ed: &mut Editor, at: (u16, u16), clicks: u8, mods: crossterm::event::KeyModifiers) -> Vec<Effect> {
        use crossterm::event::{MouseButton, MouseEventKind};
        let m = crate::editor::Mouse { kind: MouseEventKind::Down(MouseButton::Left), x: at.0, y: at.1, clicks, mods };
        with_cx(|cx| ed.handle_mouse(&m, Rect::default(), cx))
    }

    #[test]
    fn a_plain_press_on_a_link_follows_it() {
        use crossterm::event::KeyModifiers;
        let (mut ed, src, pv) = faced();
        draw(&mut ed, 80, 30);
        let i = ed.index_of_id(pv).unwrap();
        let caret = ed.buffers[i].view.sel();
        let at = cell(&ed, pv, link_start(&ed, pv, "https://e.com"));
        let fx = press(&mut ed, at, 1, KeyModifiers::NONE);
        assert!(
            matches!(fx.as_slice(), [Effect::MarkdownLink { source, target }] if *source == src && target == "https://e.com"),
            "{fx:?}"
        );
        assert_eq!(ed.buffers[i].view.sel(), caret);
        assert!(ed.drag.is_none());
        let at = cell(&ed, pv, link_start(&ed, pv, "#b"));
        press(&mut ed, at, 1, KeyModifiers::NONE);
        draw(&mut ed, 80, 30);
        let b = &ed.buffers[i];
        let l = b.preview.as_ref().unwrap().marks.anchor_line("b").unwrap();
        assert_eq!(b.view.sel().head, b.rope().line_to_char(l));
        assert_eq!(b.view.scroll_line, l);
    }

    fn link_cell(ed: &mut Editor, pv: BufferId) -> (usize, usize, (u16, u16)) {
        draw(ed, 80, 30);
        let i = ed.index_of_id(pv).unwrap();
        let ch = link_start(ed, pv, "https://e.com");
        (i, ch, cell(ed, pv, ch))
    }

    fn follows(fx: &[Effect]) -> bool {
        fx.iter().any(|e| matches!(e, Effect::MarkdownLink { .. }))
    }

    #[test]
    fn a_ctrl_press_on_a_link_does_not_follow() {
        use crossterm::event::KeyModifiers;
        let (mut ed, _, pv) = faced();
        let (_, _, at) = link_cell(&mut ed, pv);
        let fx = press(&mut ed, at, 1, KeyModifiers::CONTROL);
        assert!(fx.iter().any(|e| matches!(e, Effect::Lsp(_))), "{fx:?}");
        assert!(!follows(&fx));
    }

    #[test]
    fn a_shift_press_on_a_link_extends_and_does_not_follow() {
        use crossterm::event::KeyModifiers;
        let (mut ed, _, pv) = faced();
        let (i, _, at) = link_cell(&mut ed, pv);
        // A plain press elsewhere puts the caret at the start; Shift extends from it.
        let home = cell(&ed, pv, 0);
        let fx = press(&mut ed, home, 1, KeyModifiers::NONE);
        assert!(!follows(&fx));
        let fx = press(&mut ed, at, 1, KeyModifiers::SHIFT);
        assert!(!follows(&fx), "{fx:?}");
        assert!(!ed.buffers[i].view.sel().is_empty(), "Shift extended the selection");
    }

    #[test]
    fn a_double_press_on_a_link_selects_the_word_and_does_not_follow() {
        use crossterm::event::KeyModifiers;
        let (mut ed, _, pv) = faced();
        let (i, ch, at) = link_cell(&mut ed, pv);
        let fx = press(&mut ed, at, 2, KeyModifiers::NONE);
        assert!(!follows(&fx), "{fx:?}");
        let s = ed.buffers[i].view.sel();
        assert_eq!(s.range(), ch..ch + 1, "the word is selected: {s:?}");
        assert_eq!(ed.buffers[i].rope().slice(s.range()).to_string(), "w");
    }

    #[test]
    fn a_split_preview_pane_press_follows() {
        use crossterm::event::KeyModifiers;
        let theme = Theme::default();
        let mut ed = Editor::new(&crate::config::Config::default());
        let text = src_text();
        ed.open_text(PathBuf::from("/tmp/a.md"), &text, false, &theme);
        let src = ed.focused_group().tab_id().unwrap();
        let pv = ed.new_markdown_preview(src, crate::ui::markdown::render(&text, &theme), &theme);
        let slot = ed.focused_group().active.unwrap();
        ed.face_markdown(ed.focused, slot, pv, MarkdownMode::Split);
        draw(&mut ed, 100, 30);
        let (_, pane) = ed.focused_group().aside_pane().expect("a split");
        // A cell on the first line right of its text: outside every link; the press flips the side.
        let fx = press(&mut ed, (pane.right() - 2, pane.y), 1, KeyModifiers::NONE);
        assert!(fx.is_empty(), "{fx:?}");
        draw(&mut ed, 100, 30);
        let side = |ed: &Editor| ed.focused_group().views[slot].md.as_ref().unwrap().side;
        assert_eq!(side(&ed), Side::Preview);
        let at = cell(&ed, pv, link_start(&ed, pv, "https://e.com"));
        let fx = press(&mut ed, at, 1, KeyModifiers::NONE);
        assert!(
            matches!(fx.as_slice(), [Effect::MarkdownLink { source, target }] if *source == src && target == "https://e.com"),
            "{fx:?}"
        );
        assert_eq!(side(&ed), Side::Preview);
    }

    fn split_ed() -> (Editor, BufferId, BufferId) {
        let theme = Theme::default();
        let mut ed = Editor::new(&crate::config::Config::default());
        let text = src_text();
        ed.open_text(PathBuf::from("/tmp/a.md"), &text, false, &theme);
        let src = ed.focused_group().tab_id().unwrap();
        let pv = ed.new_markdown_preview(src, crate::ui::markdown::render(&text, &theme), &theme);
        let slot = ed.focused_group().active.unwrap();
        ed.face_markdown(ed.focused, slot, pv, MarkdownMode::Split);
        (ed, src, pv)
    }

    fn top(ed: &Editor, id: BufferId) -> usize {
        ed.buffers[ed.index_of_id(id).unwrap()].view.scroll_line
    }

    fn source_line_of_preview_top(ed: &Editor, pv: BufferId) -> usize {
        let p = ed.buffers[ed.index_of_id(pv).unwrap()].preview.as_ref().unwrap();
        p.marks.source_line(top(ed, pv))
    }

    #[test]
    fn split_sync_asks_for_a_frame_after_a_focused_preview_scrolls() {
        use crossterm::event::KeyModifiers;
        let (mut ed, src, pv) = split_ed();
        draw(&mut ed, 100, 30);
        let (_, pane) = ed.focused_group().aside_pane().expect("a split");
        press(&mut ed, (pane.right() - 2, pane.y), 1, KeyModifiers::NONE);
        draw(&mut ed, 100, 30);
        assert!(!ed.take_sync_pending());
        let i = ed.index_of_id(pv).unwrap();
        let len = ed.buffers[i].rope().len_chars();
        ed.buffers[i].view.set_sel(Selection::point(len));
        draw(&mut ed, 100, 30);
        assert!(top(&ed, pv) > 0);
        assert_eq!(top(&ed, src), 0);
        assert!(ed.take_sync_pending());
        draw(&mut ed, 100, 30);
        let want = source_line_of_preview_top(&ed, pv);
        assert_ne!(want, 0);
        assert_eq!(top(&ed, src), want);
        draw(&mut ed, 100, 30);
        assert!(!ed.take_sync_pending());
    }

    #[test]
    fn split_sync_follows_an_aside_preview_that_scrolls_on_resize() {
        let (mut ed, src, pv) = split_ed();
        draw(&mut ed, 100, 30);
        let i = ed.index_of_id(pv).unwrap();
        let at = ed.buffers[i].rope().line_to_char(20);
        ed.buffers[i].view.set_sel(Selection::point(at));
        draw(&mut ed, 100, 30);
        assert_eq!(top(&ed, pv), 0);
        assert!(!ed.take_sync_pending());
        draw(&mut ed, 100, 14);
        assert!(top(&ed, pv) > 0);
        assert!(ed.take_sync_pending());
        draw(&mut ed, 100, 14);
        let want = source_line_of_preview_top(&ed, pv);
        assert_ne!(want, 0);
        assert_eq!(top(&ed, src), want);
        draw(&mut ed, 100, 14);
        assert!(!ed.take_sync_pending());
    }

    fn drag(ed: &mut Editor, at: (u16, u16)) -> Vec<Effect> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
        let m =
            crate::editor::Mouse { kind: MouseEventKind::Drag(MouseButton::Left), x: at.0, y: at.1, clicks: 1, mods: KeyModifiers::NONE };
        with_cx(|cx| ed.handle_mouse(&m, Rect::default(), cx))
    }

    #[test]
    fn key_check_link_press_beside_selects() {
        use crate::editor::DragMode;
        use crossterm::event::KeyModifiers;
        let (mut ed, _, pv) = faced();
        draw(&mut ed, 80, 30);
        let i = ed.index_of_id(pv).unwrap();
        let (r, l) = {
            let m = &ed.buffers[i].preview.as_ref().unwrap().marks;
            (m.links.iter().find(|(_, t)| t == "#b").unwrap().0.clone(), m.anchor_line("b").unwrap())
        };
        // A plain press on the link text follows the anchor.
        let at = cell(&ed, pv, r.start);
        let fx = press(&mut ed, at, 1, KeyModifiers::NONE);
        assert!(fx.is_empty(), "{fx:?}");
        let head = ed.buffers[i].rope().line_to_char(l);
        assert_eq!(ed.buffers[i].view.sel(), Selection::point(head));
        draw(&mut ed, 80, 30);
        assert_eq!(ed.buffers[i].view.scroll_line, l);

        // A press on the char just past the link text selects and starts a drag.
        ed.buffers[i].view.set_top(crate::editor::rows::Row::line(0));
        draw(&mut ed, 80, 30);
        let beside = cell(&ed, pv, r.end);
        let fx = press(&mut ed, beside, 1, KeyModifiers::NONE);
        assert!(fx.is_empty(), "{fx:?}");
        assert_eq!(ed.buffers[i].view.sel(), Selection::point(r.end));
        assert!(matches!(ed.drag, Some((_, DragMode::Char))), "{:?}", ed.drag);
        assert_eq!(ed.buffers[i].view.scroll_line, 0);
        let fx = drag(&mut ed, (beside.0 + 3, beside.1));
        assert!(fx.is_empty(), "{fx:?}");
        let s = ed.buffers[i].view.sel();
        assert_eq!((s.anchor, s.head), (r.end, r.end + 3), "{s:?}");

        // Ctrl and Shift on the link do not follow it.
        ed.buffers[i].view.set_top(crate::editor::rows::Row::line(0));
        draw(&mut ed, 80, 30);
        let at = cell(&ed, pv, r.start);
        let fx = press(&mut ed, at, 1, KeyModifiers::CONTROL);
        assert!(fx.iter().any(|e| matches!(e, Effect::Lsp(_))), "{fx:?}");
        assert_eq!(ed.buffers[i].view.scroll_line, 0);
        ed.buffers[i].view.set_sel(Selection::point(0));
        press(&mut ed, at, 1, KeyModifiers::SHIFT);
        let s = ed.buffers[i].view.sel();
        assert_eq!((s.anchor, s.head), (0, r.start), "{s:?}");
        assert_eq!(ed.buffers[i].view.scroll_line, 0);

        // A press on "see", then a drag across the link, grows the selection.
        let see = cell(&ed, pv, 0);
        let fx = press(&mut ed, see, 1, KeyModifiers::NONE);
        assert!(fx.is_empty(), "{fx:?}");
        let over = cell(&ed, pv, r.end + 1);
        let fx = drag(&mut ed, over);
        assert!(fx.is_empty(), "{fx:?}");
        let s = ed.buffers[i].view.sel();
        assert_eq!((s.anchor, s.head), (0, r.end + 1), "{s:?}");
        assert_eq!(ed.buffers[i].view.scroll_line, 0);
    }
}
