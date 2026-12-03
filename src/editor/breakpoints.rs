//! Breakpoints across buffers and the marks of closed files, stored like
//! bookmarks: a line's mark lives in `Buffer::breakpoints` and follows edits,
//! and it carries its `BreakpointSpec` (condition, log message, hit count, enabled), so the spec
//! follows too; when a file's last tab closes its lines and specs wait in
//! `Editor::closed_breakpoints` and go back into the buffer when the file
//! opens again. View Breakpoints lists `breakpoint_entries`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ratatui::style::Style;

use super::Editor;
use super::buffer::{BpState, BreakpointMark, BreakpointSpec, Buffer};
use crate::config::theme::Theme;
use crate::ctx::Ctx;
use crate::event::Level;

/// The line a paused debug session is on; 0-based, as the marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPoint {
    pub path: PathBuf,
    pub line: usize,
}

/// A breakpoint as View Breakpoints lists it: an open file's mark as it is, or a closed file's line with its spec and
/// no adapter state (`open` false, state `Idle`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakpointEntry {
    pub path: PathBuf,
    pub line: usize,
    pub mark: BreakpointMark,
    pub open: bool,
}

/// Why a tab takes no breakpoint: the hint to show, or `None`.
pub(super) fn refusal(in_merge: bool, b: &Buffer) -> Option<&'static str> {
    if in_merge {
        Some(super::merge::BUSY)
    } else if b.preview.is_some() {
        Some("A Markdown preview has no source lines: set the breakpoint in the file")
    } else if b.path.is_none() {
        Some("A breakpoint needs a file: this tab has none")
    } else {
        None
    }
}

/// The gutter glyph of a breakpoint and its style; also what a list of breakpoints shows. A plain one is a disc, a
/// conditional one or one with a hit count a bullseye, a log point (with or without a condition) a square; filled
/// while idle or verified, hollow while pending or failed. A disabled one is always filled, whatever its state, in the
/// `dim` colour: it is kept, not sent, so it has no state to show.
pub fn breakpoint_glyph(state: BpState, spec: &BreakpointSpec, theme: &Theme) -> (&'static str, Style) {
    let (filled, hollow) = if spec.log_message.is_some() {
        ("■", "□")
    } else if spec.condition.is_some() || spec.hit_condition.is_some() {
        ("◉", "◎")
    } else {
        ("●", "○")
    };
    if !spec.enabled {
        let style = match theme.dim.fg {
            Some(c) => theme.breakpoint.fg(c),
            None => theme.dim,
        };
        return (filled, style);
    }
    match state {
        BpState::Idle | BpState::Verified => (filled, theme.breakpoint),
        BpState::Pending | BpState::Failed => (hollow, theme.breakpoint_unverified),
    }
}

impl Editor {
    pub fn set_execution_point(&mut self, point: Option<ExecutionPoint>) {
        self.execution_point = point;
    }

    pub fn execution_point(&self) -> Option<&ExecutionPoint> {
        self.execution_point.as_ref()
    }

    /// The line of a chosen stack frame, when it is not the execution point; not a mark, does not follow edits.
    pub fn set_selected_frame(&mut self, frame: Option<ExecutionPoint>) {
        self.selected_frame = frame;
    }

    pub fn selected_frame(&self) -> Option<&ExecutionPoint> {
        self.selected_frame.as_ref()
    }

    /// Ctrl+F8: toggle a breakpoint on every caret's line, once per line.
    pub(super) fn toggle_breakpoints_at_carets(&mut self, cx: &mut Ctx) {
        let in_merge = self.merge.is_some();
        let Some(b) = self.active_buffer_mut() else { return };
        if let Some(hint) = refusal(in_merge, b) {
            cx.notify(Level::Info, hint);
            return;
        }
        let lines: BTreeSet<usize> = b.view.sels.iter().map(|s| b.rope().char_to_line(s.head)).collect();
        for line in lines {
            b.toggle_breakpoint_at(line);
        }
    }

    /// The breakpoints of every file with their specs, lines ascending: closed files, with open buffers
    /// that have a path and a mark over them. A file with no mark is absent.
    pub fn all_breakpoints(&self) -> BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> {
        let mut out: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> =
            self.closed_breakpoints.iter().map(|(p, l)| (p.clone(), l.iter().map(|(l, s)| (*l, s.clone())).collect())).collect();
        for b in &self.buffers {
            let Some(path) = &b.path else { continue };
            if b.breakpoints.is_empty() {
                out.remove(path);
            } else {
                out.insert(path.clone(), b.breakpoints.iter().map(|(l, m)| (*l, m.spec.clone())).collect());
            }
        }
        out
    }

    /// Every breakpoint, paths ascending then lines ascending: closed files, with open buffers that have a path and a
    /// mark over them (the walk of `all_breakpoints`).
    pub fn breakpoint_entries(&self) -> Vec<BreakpointEntry> {
        let entry =
            |path: &Path, line: usize, mark: BreakpointMark, open: bool| BreakpointEntry { path: path.to_path_buf(), line, mark, open };
        let mut out: BTreeMap<PathBuf, Vec<BreakpointEntry>> = self
            .closed_breakpoints
            .iter()
            .map(|(p, l)| {
                (p.clone(), l.iter().map(|(l, s)| entry(p, *l, BreakpointMark { spec: s.clone(), ..Default::default() }, false)).collect())
            })
            .collect();
        for b in &self.buffers {
            let Some(path) = &b.path else { continue };
            if b.breakpoints.is_empty() {
                out.remove(path);
            } else {
                out.insert(path.clone(), b.breakpoints.iter().map(|(l, m)| entry(path, *l, m.clone(), true)).collect());
            }
        }
        out.into_values().flatten().collect()
    }

    /// Removes the breakpoint on `line` of `path`, open or closed; a closed file left with none leaves the closed map.
    /// False, and nothing changes, when there is none.
    pub fn remove_breakpoint(&mut self, path: &Path, line: usize) -> bool {
        if let Some(i) = self.index_of(path) {
            return self.buffers[i].breakpoints.remove(&line).is_some();
        }
        let Some(lines) = self.closed_breakpoints.get_mut(path) else { return false };
        let removed = lines.remove(&line).is_some();
        if lines.is_empty() {
            self.closed_breakpoints.remove(path);
        }
        removed
    }

    /// The marks of the open buffer for `path`; `None` when it is not open.
    pub fn breakpoint_marks_mut(&mut self, path: &Path) -> Option<&mut BTreeMap<usize, BreakpointMark>> {
        self.index_of(path).map(|i| &mut self.buffers[i].breakpoints)
    }

    /// Every mark session `session` knows by `id`, in any open buffer with a path (only those were sent), with its file
    /// and line. Ids are per session.
    pub fn breakpoint_marks_by_id_mut(&mut self, session: u64, id: i64) -> impl Iterator<Item = (&Path, usize, &mut BreakpointMark)> {
        self.buffers.iter_mut().flat_map(move |b| {
            let path = b.path.as_deref();
            b.breakpoints
                .iter_mut()
                .filter(move |(_, m)| m.verdict(session).and_then(|v| v.id) == Some(id))
                .filter_map(move |(l, m)| Some((path?, *l, m)))
        })
    }

    /// A debug session is gone: its word on every mark goes.
    pub fn drop_breakpoint_verdicts(&mut self, session: u64) {
        for b in &mut self.buffers {
            for mark in b.breakpoints.values_mut() {
                mark.drop_verdict(session);
            }
        }
    }

    /// Every mark back to its default state, keeping its line and spec.
    pub fn reset_breakpoint_states(&mut self) {
        for b in &mut self.buffers {
            for mark in b.breakpoints.values_mut() {
                mark.forget_state();
            }
        }
    }

    /// Keep the breakpoints of buffer `i`, which is closing.
    pub(super) fn park_breakpoints(&mut self, i: usize) {
        let b = &self.buffers[i];
        let Some(path) = &b.path else { return };
        if b.breakpoints.is_empty() {
            self.closed_breakpoints.remove(path);
        } else {
            self.closed_breakpoints.insert(path.clone(), b.breakpoints.iter().map(|(l, m)| (*l, m.spec.clone())).collect());
        }
    }

    /// The lines and specs parked for `path`, taken out of the closed list (the file is opening).
    pub(super) fn unpark_breakpoints(&mut self, path: &Path) -> BTreeMap<usize, BreakpointSpec> {
        self.closed_breakpoints.remove(path).unwrap_or_default()
    }

    /// The breakpoints of closed files with their specs, by path, lines ascending.
    pub fn closed_breakpoint_marks(&self) -> Vec<(PathBuf, Vec<(usize, BreakpointSpec)>)> {
        self.closed_breakpoints.iter().map(|(p, l)| (p.clone(), l.iter().map(|(l, s)| (*l, s.clone())).collect())).collect()
    }

    /// Replace the breakpoints of closed files with these (a session loaded, or the root changed); an open file is
    /// skipped, and two entries of one path merge, the first spec of a line winning.
    pub fn restore_closed_breakpoint_marks(&mut self, files: &[(PathBuf, Vec<(usize, BreakpointSpec)>)]) {
        self.closed_breakpoints.clear();
        for (path, marks) in files {
            if marks.is_empty() || self.index_of(path).is_some() {
                continue;
            }
            let slot = self.closed_breakpoints.entry(path.clone()).or_default();
            for (line, spec) in marks {
                slot.entry(*line).or_insert_with(|| spec.clone());
            }
        }
    }

    /// The breakpoint lines of closed files, by path, lines sorted.
    pub fn closed_breakpoints(&self) -> Vec<(PathBuf, Vec<usize>)> {
        self.closed_breakpoints.iter().map(|(p, l)| (p.clone(), l.keys().copied().collect())).collect()
    }

    /// Replace the breakpoints of closed files, all plain (see `restore_closed_breakpoint_marks`).
    pub fn restore_closed_breakpoints(&mut self, files: &[(PathBuf, Vec<usize>)]) {
        let marks: Vec<_> =
            files.iter().map(|(p, lines)| (p.clone(), lines.iter().map(|l| (*l, BreakpointSpec::default())).collect())).collect();
        self.restore_closed_breakpoint_marks(&marks);
    }

    /// The spec of the breakpoint on `line` of `path`, open or closed; `None` when there is none.
    pub fn breakpoint_spec(&self, path: &Path, line: usize) -> Option<BreakpointSpec> {
        match self.index_of(path) {
            Some(i) => self.buffers[i].breakpoints.get(&line).map(|m| m.spec.clone()),
            None => self.closed_breakpoints.get(path)?.get(&line).cloned(),
        }
    }

    /// Sets it, open or closed; false, and nothing changes, when there is no breakpoint there.
    pub fn set_breakpoint_spec(&mut self, path: &Path, line: usize, spec: BreakpointSpec) -> bool {
        let slot = match self.index_of(path) {
            Some(i) => self.buffers[i].breakpoints.get_mut(&line).map(|m| &mut m.spec),
            None => self.closed_breakpoints.get_mut(path).and_then(|l| l.get_mut(&line)),
        };
        slot.map(|s| *s = spec).is_some()
    }

    /// The active tab's file and primary caret line, or why it takes no breakpoint (`refusal`'s hint, or
    /// "No file is open" without a tab).
    pub fn breakpoint_target(&self) -> Result<(PathBuf, usize), &'static str> {
        let b = self.active_buffer().ok_or("No file is open")?;
        if let Some(hint) = refusal(self.merge.is_some(), b) {
            return Err(hint);
        }
        let path = b.path.clone().ok_or("A breakpoint needs a file: this tab has none")?;
        Ok((path, b.rope().char_to_line(b.view.sel().head)))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
    use ratatui::layout::Rect;

    use super::*;
    use crate::actions::EditorAction;
    use crate::app::tests::{load, test_app};
    use crate::config::Config;
    use crate::config::theme::Theme;
    use crate::editor::buffer::{BpState, BpVerdict, BreakpointSpec};
    use crate::editor::gutter::{GutterMark, MarkKind};
    use crate::editor::selection::Selection;
    use crate::event::{Effect, Mouse};
    use crate::git::merge::MergeTexts;
    use crate::ui::focus::PanelId;
    use crate::ui::markdown::Rendered;
    use crate::workspace::Workspace;
    use ratatui::style::{Color, Style};

    fn editor(text: &str) -> Editor {
        let mut ed = Editor::new(&Config::default());
        ed.open_text(PathBuf::from("/tmp/a.log"), text, false, &Theme::default());
        ed
    }

    fn act(ed: &mut Editor, a: EditorAction) -> Vec<Effect> {
        let (config, theme, workspace) = (Config::default(), Theme::default(), Workspace::new(PathBuf::from("/tmp")));
        let (bus, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cx = Ctx { effects: Vec::new(), config: &config, theme: &theme, workspace: &workspace, bus };
        ed.handle_action(&a, &mut cx);
        cx.effects
    }

    fn press(ed: &mut Editor, kind: MouseEventKind, x: u16, y: u16, mods: KeyModifiers) -> Vec<Effect> {
        let (config, theme, workspace) = (Config::default(), Theme::default(), Workspace::new(PathBuf::from("/tmp")));
        let (bus, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cx = Ctx { effects: Vec::new(), config: &config, theme: &theme, workspace: &workspace, bus };
        ed.handle_mouse(&Mouse { kind, x, y, clicks: 1, mods }, Rect::default(), &mut cx);
        cx.effects
    }

    fn down(ed: &mut Editor, x: u16, y: u16) -> Vec<Effect> {
        press(ed, MouseEventKind::Down(MouseButton::Left), x, y, KeyModifiers::NONE)
    }

    fn draw(ed: &mut Editor, w: u16, h: u16) {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        let theme = Theme::default();
        term.draw(|f| ed.render(f, Rect::new(0, 0, w, 1), Rect::new(0, 1, w, h - 1), true, &theme)).unwrap();
    }

    fn keys(ed: &Editor) -> Vec<usize> {
        ed.active_buffer().unwrap().breakpoints.keys().copied().collect()
    }

    fn notes(fx: &[Effect]) -> Vec<(Level, String)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Notify(l, t) => Some((*l, t.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn toggle_covers_every_caret_line_once() {
        let mut ed = editor("l0 abc\nl1\nl2\nl3\n");
        let b = ed.active_buffer_mut().unwrap();
        b.view.sels.push(Selection::point(2), false);
        let p = b.rope().line_to_char(2);
        b.view.sels.push(Selection::point(p), false);
        let carets = b.view.sels.len();
        assert_eq!(carets, 3);
        act(&mut ed, EditorAction::ToggleBreakpoint);
        assert_eq!(keys(&ed), vec![0, 2]);
        act(&mut ed, EditorAction::ToggleBreakpoint);
        assert!(keys(&ed).is_empty());
        assert_eq!(ed.active_buffer().unwrap().view.sels.len(), carets);
    }

    #[test]
    fn a_press_on_the_mark_cell_toggles_and_leaves_the_caret() {
        let mut ed = editor("l0\nl1\nl2\nl3\n");
        draw(&mut ed, 40, 8);
        let t = ed.text_area();
        down(&mut ed, t.x - 4, t.y + 2);
        assert_eq!(keys(&ed), vec![2]);
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.cursor_line_col(), (0, 0));
        assert!(b.view.sels.iter().all(|s| s.is_empty()));
        press(&mut ed, MouseEventKind::Drag(MouseButton::Left), t.x + 3, t.y + 3, KeyModifiers::NONE);
        assert!(ed.active_buffer().unwrap().view.sels.iter().all(|s| s.is_empty()), "no drag selects");
        down(&mut ed, t.x - 4, t.y + 2);
        assert!(keys(&ed).is_empty());
    }

    #[test]
    fn a_press_elsewhere_in_the_gutter_behaves_as_before() {
        let mut ed = editor("head\n  one\n  two\nlast\n");
        draw(&mut ed, 40, 8);
        let t = ed.text_area();
        let caret = |ed: &Editor| ed.active_buffer().unwrap().cursor_line_col().0;
        // Number cell.
        down(&mut ed, t.x - 5, t.y + 3);
        assert_eq!((caret(&ed), keys(&ed)), (3, vec![]));
        // Git cell without a git mark.
        down(&mut ed, t.x - 3, t.y + 2);
        assert_eq!((caret(&ed), keys(&ed)), (2, vec![]));
        // Git cell with one: its menu.
        ed.active_buffer_mut().unwrap().gutter = vec![GutterMark { line: 1, kind: MarkKind::Modified }];
        draw(&mut ed, 40, 8);
        let fx = down(&mut ed, t.x - 3, t.y + 1);
        assert!(fx.iter().any(|e| matches!(e, Effect::ContextMenu(_))));
        assert!(keys(&ed).is_empty());
        // Fold cell.
        draw(&mut ed, 40, 8);
        down(&mut ed, t.x - 2, t.y);
        assert!(ed.active_buffer().unwrap().view.folds.header_at(0).is_some());
        assert!(keys(&ed).is_empty());
        // Space cell.
        down(&mut ed, t.x - 1, t.y + 3);
        assert!(keys(&ed).is_empty());
        // With a modifier the press is the plain one.
        let mut ed = editor("head\n  one\n  two\nlast\n");
        draw(&mut ed, 40, 8);
        press(&mut ed, MouseEventKind::Down(MouseButton::Left), t.x - 4, t.y + 3, KeyModifiers::SHIFT);
        let b = ed.active_buffer().unwrap();
        assert!(b.view.sels.iter().any(|s| !s.is_empty()), "shift extends the selection");
        assert!(keys(&ed).is_empty());
        for mods in [KeyModifiers::ALT, KeyModifiers::CONTROL] {
            press(&mut ed, MouseEventKind::Down(MouseButton::Left), t.x - 4, t.y + 2, mods);
            assert!(keys(&ed).is_empty(), "{mods:?}");
        }
    }

    #[test]
    fn a_press_below_the_text_or_on_a_wrapped_row_does_not_toggle() {
        let long = "word ".repeat(30);
        let mut ed = editor(&long);
        ed.active_buffer_mut().unwrap().view.wrap.on = true;
        draw(&mut ed, 30, 8);
        let t = ed.text_area();
        down(&mut ed, t.x - 4, t.y + 1);
        assert!(keys(&ed).is_empty(), "a continuation row");
        down(&mut ed, t.x - 4, t.y);
        assert_eq!(keys(&ed), vec![0]);
        let mut ed = editor("a\nb\n");
        draw(&mut ed, 30, 8);
        let t = ed.text_area();
        down(&mut ed, t.x - 4, t.y + 5);
        assert!(keys(&ed).is_empty(), "below the last line");
    }

    #[test]
    fn tabs_without_a_file_refuse_with_a_hint() {
        let theme = Theme::default();
        for which in 0..3 {
            let mut ed = editor("src\n");
            match which {
                0 => drop(ed.open_untitled("x")),
                1 => drop(ed.open_patch("p", Vec::new(), "x\n")),
                _ => {
                    let source = ed.active_buffer().unwrap().id;
                    ed.open_markdown_preview(source, Rendered { text: "a\nb".into(), spans: Vec::new() }, &theme);
                }
            }
            let hint = refusal(false, ed.active_buffer().unwrap()).expect("refuses");
            let fx = act(&mut ed, EditorAction::ToggleBreakpoint);
            assert_eq!(notes(&fx), vec![(Level::Info, hint.to_string())], "key, tab {which}");
            draw(&mut ed, 40, 8);
            let t = ed.text_area();
            let fx = down(&mut ed, t.x - 4, t.y);
            assert_eq!(notes(&fx), vec![(Level::Info, hint.to_string())], "press, tab {which}");
            let b = ed.active_buffer().unwrap();
            assert!(b.breakpoints.is_empty());
            assert_eq!(b.cursor_line_col(), (0, 0));
        }
    }

    #[test]
    fn the_conflict_resolver_refuses_with_a_hint() {
        let mut ed = Editor::new(&Config::default());
        let texts = MergeTexts { base: "a\n".into(), ours: "b\n".into(), theirs: "c\n".into() };
        ed.open_merge(
            PathBuf::from("/tmp/main.rs"),
            "main.rs".into(),
            texts,
            ["main".into(), "dev".into()],
            "a\n".into(),
            &Theme::default(),
        );
        draw(&mut ed, 100, 12);
        let fx = act(&mut ed, EditorAction::ToggleBreakpoint);
        assert_eq!(notes(&fx), vec![(Level::Info, super::super::merge::BUSY.to_string())]);
        let t = ed.text_area();
        let fx = down(&mut ed, t.x - 4, t.y);
        assert_eq!(notes(&fx), vec![(Level::Info, super::super::merge::BUSY.to_string())]);
        assert!(ed.all_breakpoints().is_empty());
    }

    #[test]
    fn closed_files_keep_their_breakpoints() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let a = PathBuf::from("/tmp/a.log");
        ed.open_text(a.clone(), "a0\na1\na2\na3\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1, 3]);
        ed.force_close(ed.index_of(&a).unwrap());
        assert_eq!(ed.closed_breakpoints(), vec![(a.clone(), vec![1, 3])]);
        // Reopened shorter: lines past the end land on the last one.
        ed.open_text(a.clone(), "a0\na1\na2", false, &theme);
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.breakpoints.keys().copied().collect::<Vec<_>>(), vec![1, 2]);
        assert!(b.breakpoints.values().all(|m| *m == BreakpointMark::default()));
        assert!(ed.closed_breakpoints().is_empty());
        // Two marks that land on one line merge.
        ed.force_close(ed.index_of(&a).unwrap());
        ed.restore_closed_breakpoints(&[(a.clone(), vec![2, 9])]);
        ed.open_text(a.clone(), "a0\na1\na2", false, &theme);
        assert_eq!(keys(&ed), vec![2]);
        // Close All parks them too; a rename follows; a delete drops them.
        ed.force_close_all();
        assert_eq!(ed.closed_breakpoints(), vec![(a.clone(), vec![2])]);
        let moved = PathBuf::from("/tmp/b.log");
        ed.retarget(&a, &moved, &theme);
        assert_eq!(ed.closed_breakpoints(), vec![(moved.clone(), vec![2])]);
        ed.close_under(&moved);
        assert!(ed.closed_breakpoints().is_empty());
    }

    fn cond(t: &str) -> BreakpointSpec {
        BreakpointSpec { condition: Some(t.into()), ..Default::default() }
    }

    fn log(t: &str) -> BreakpointSpec {
        BreakpointSpec { log_message: Some(t.into()), ..Default::default() }
    }

    #[test]
    fn a_spec_survives_close_reopen_close_all_and_a_rename() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let a = PathBuf::from("/tmp/a.log");
        ed.open_text(a.clone(), "a0\na1\na2\na3\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1, 3]);
        assert!(ed.set_breakpoint_spec(&a, 1, cond("i == 1")));
        assert!(ed.set_breakpoint_spec(&a, 3, log("i={i}")));
        ed.force_close(ed.index_of(&a).unwrap());
        assert_eq!(ed.closed_breakpoint_marks(), vec![(a.clone(), vec![(1, cond("i == 1")), (3, log("i={i}"))])]);
        // Reopened shorter: line 3 lands on the last line, 2, with its spec.
        ed.open_text(a.clone(), "a0\na1\na2", false, &theme);
        let b = ed.active_buffer().unwrap();
        assert_eq!((b.breakpoints[&1].spec.clone(), b.breakpoints[&2].spec.clone()), (cond("i == 1"), log("i={i}")));
        assert_eq!((b.breakpoints[&1].state, b.breakpoints[&1].id), (BpState::Idle, None));
        ed.force_close_all();
        assert_eq!(ed.closed_breakpoint_marks(), vec![(a.clone(), vec![(1, cond("i == 1")), (2, log("i={i}"))])]);
        let moved = PathBuf::from("/tmp/b.log");
        ed.retarget(&a, &moved, &theme);
        assert_eq!(ed.breakpoint_spec(&moved, 1), Some(cond("i == 1")));
        assert_eq!(ed.breakpoint_spec(&a, 1), None);
        ed.close_under(&moved);
        assert!(ed.closed_breakpoint_marks().is_empty());
    }

    #[test]
    fn specs_live_in_open_and_closed_files() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let a = PathBuf::from("/tmp/a.log");
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1]);
        assert_eq!(ed.breakpoint_spec(&a, 1), Some(BreakpointSpec::default()));
        assert!(!ed.set_breakpoint_spec(&a, 2, cond("x")), "no mark there");
        assert_eq!(ed.breakpoint_spec(&a, 2), None);
        assert!(ed.set_breakpoint_spec(&a, 1, cond("i == 1")));
        ed.force_close(ed.index_of(&a).unwrap());
        assert_eq!(ed.breakpoint_spec(&a, 1), Some(cond("i == 1")), "closed file");
        assert!(ed.set_breakpoint_spec(&a, 1, log("hit")));
        assert!(!ed.set_breakpoint_spec(&a, 0, log("hit")), "no mark in the closed file");
        assert_eq!(ed.breakpoint_spec(&a, 0), None);
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        assert_eq!(ed.active_buffer().unwrap().breakpoints[&1].spec, log("hit"));
        assert_eq!(ed.breakpoint_spec(&PathBuf::from("/tmp/none.log"), 0), None);
    }

    #[test]
    fn all_breakpoints_carries_specs() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (a, c) = (PathBuf::from("/tmp/a.log"), PathBuf::from("/tmp/c.log"));
        ed.open_text(c.clone(), "c0\nc1\nc2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[2, 0]);
        ed.set_breakpoint_spec(&c, 2, log("m"));
        ed.force_close(ed.index_of(&c).unwrap());
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1]);
        ed.set_breakpoint_spec(&a, 1, cond("k"));
        let plain = BreakpointSpec::default();
        assert_eq!(
            ed.all_breakpoints(),
            [(a.clone(), vec![(1, cond("k"))]), (c.clone(), vec![(0, plain), (2, log("m"))])].into_iter().collect()
        );
    }

    #[test]
    fn reset_keeps_specs() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let a = PathBuf::from("/tmp/a.log");
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[0, 2]);
        ed.set_breakpoint_spec(&a, 2, cond("i"));
        let m = ed.breakpoint_marks_mut(&a).unwrap().get_mut(&2).unwrap();
        m.state = BpState::Verified;
        m.id = Some(4);
        ed.reset_breakpoint_states();
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.breakpoints[&2], BreakpointMark { spec: cond("i"), ..Default::default() });
    }

    #[test]
    fn closed_marks_replace_and_skip_open_files() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (open, shut) = (PathBuf::from("/tmp/open.log"), PathBuf::from("/tmp/shut.log"));
        ed.open_text(open.clone(), "o\n", false, &theme);
        ed.restore_closed_breakpoint_marks(&[
            (open.clone(), vec![(0, cond("x"))]),
            (shut.clone(), vec![(3, cond("a")), (1, log("b"))]),
            (shut.clone(), vec![(1, cond("ignored"))]),
            (PathBuf::from("/tmp/empty.log"), vec![]),
        ]);
        assert_eq!(ed.closed_breakpoint_marks(), vec![(shut.clone(), vec![(1, log("b")), (3, cond("a"))])]);
        ed.restore_closed_breakpoint_marks(&[]);
        assert!(ed.closed_breakpoint_marks().is_empty());
    }

    #[test]
    fn breakpoint_target_follows_the_primary_caret_and_refuses() {
        let mut ed = editor("l0\nl1\nl2\nl3\n");
        let b = ed.active_buffer_mut().unwrap();
        let p = b.rope().line_to_char(2);
        b.view.sels.push(Selection::point(p), false);
        let head = b.view.sel().head;
        let line = b.rope().char_to_line(head);
        assert_eq!(ed.breakpoint_target(), Ok((PathBuf::from("/tmp/a.log"), line)));
        let b = ed.active_buffer_mut().unwrap();
        b.goto_line(3, 0);
        assert_eq!(ed.breakpoint_target(), Ok((PathBuf::from("/tmp/a.log"), 3)));
        assert_eq!(Editor::new(&Config::default()).breakpoint_target(), Err("No file is open"));
        let theme = Theme::default();
        for which in 0..3 {
            let mut ed = editor("src\n");
            match which {
                0 => drop(ed.open_untitled("x")),
                1 => drop(ed.open_patch("p", Vec::new(), "x\n")),
                _ => {
                    let source = ed.active_buffer().unwrap().id;
                    ed.open_markdown_preview(source, Rendered { text: "a\nb".into(), spans: Vec::new() }, &theme);
                }
            }
            let hint = refusal(false, ed.active_buffer().unwrap()).expect("refuses");
            assert_eq!(ed.breakpoint_target(), Err(hint), "tab {which}");
        }
    }

    #[test]
    fn glyphs_tell_the_kind_and_the_state() {
        let theme = Theme::default();
        let both = BreakpointSpec { condition: Some("c".into()), log_message: Some("m".into()), ..Default::default() };
        let kinds = [(BreakpointSpec::default(), "●", "○"), (cond("c"), "◉", "◎"), (log("m"), "■", "□"), (both, "■", "□")];
        for (spec, filled, hollow) in kinds {
            for state in [BpState::Idle, BpState::Verified] {
                assert_eq!(breakpoint_glyph(state, &spec, &theme), (filled, theme.breakpoint), "{spec:?} {state:?}");
            }
            for state in [BpState::Pending, BpState::Failed] {
                assert_eq!(breakpoint_glyph(state, &spec, &theme), (hollow, theme.breakpoint_unverified), "{spec:?} {state:?}");
            }
        }
    }

    #[test]
    fn a_hit_count_alone_is_a_bullseye() {
        let theme = Theme::default();
        let spec = BreakpointSpec { hit_condition: Some("3".into()), ..Default::default() };
        assert_eq!(breakpoint_glyph(BpState::Verified, &spec, &theme), ("◉", theme.breakpoint));
        assert_eq!(breakpoint_glyph(BpState::Failed, &spec, &theme), ("◎", theme.breakpoint_unverified));
    }

    #[test]
    fn a_disabled_breakpoint_is_filled_and_dim_in_every_state() {
        let mut theme = Theme { dim: Style::default().fg(Color::Indexed(244)), ..Theme::default() };
        let off = |s: BreakpointSpec| BreakpointSpec { enabled: false, ..s };
        let kinds = [(off(BreakpointSpec::default()), "●"), (off(cond("c")), "◉"), (off(log("m")), "■")];
        let dim = theme.breakpoint.fg(Color::Indexed(244));
        assert_ne!(dim, theme.breakpoint, "the test theme must tell the styles apart");
        for (spec, glyph) in kinds {
            for state in [BpState::Idle, BpState::Verified, BpState::Pending, BpState::Failed] {
                assert_eq!(breakpoint_glyph(state, &spec, &theme), (glyph, dim), "{spec:?} {state:?}");
            }
        }
        // A `dim` with no foreground: the style of `dim` itself.
        theme.dim = Style::default().add_modifier(ratatui::style::Modifier::DIM);
        assert_eq!(breakpoint_glyph(BpState::Verified, &off(cond("c")), &theme), ("◉", theme.dim));
    }

    #[test]
    fn an_open_buffer_with_no_marks_wins_over_lines_parked_for_its_path() {
        let parked = PathBuf::from("/tmp/parked.log");
        let mut ed = editor("one\ntwo\n");
        ed.restore_closed_breakpoints(&[(parked.clone(), vec![1])]);
        // Save As onto a path whose old file was closed with a breakpoint.
        ed.buffers[0].path = Some(parked.clone());
        assert!(ed.all_breakpoints().is_empty());
        ed.park_breakpoints(0);
        assert!(ed.closed_breakpoints().is_empty());
    }

    #[test]
    fn all_breakpoints_lists_open_and_closed_files() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (a, c) = (PathBuf::from("/tmp/a.log"), PathBuf::from("/tmp/c.log"));
        ed.open_text(c.clone(), "c0\nc1\nc2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[2, 0]);
        ed.force_close(ed.index_of(&c).unwrap());
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1]);
        ed.open_untitled("u");
        ed.active_buffer_mut().unwrap().breakpoints.insert(0, BreakpointMark::default());
        let plain = |lines: &[usize]| lines.iter().map(|l| (*l, BreakpointSpec::default())).collect::<Vec<_>>();
        assert_eq!(ed.all_breakpoints(), [(a.clone(), plain(&[1])), (c.clone(), plain(&[0, 2]))].into_iter().collect());
        let i = ed.index_of(&a).unwrap();
        ed.buffers[i].toggle_breakpoint_at(1);
        assert_eq!(ed.all_breakpoints(), [(c, plain(&[0, 2]))].into_iter().collect());
    }

    #[test]
    fn marks_mut_and_reset_keep_lines() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (a, gone) = (PathBuf::from("/tmp/a.log"), PathBuf::from("/tmp/gone.log"));
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[0, 2]);
        assert!(ed.breakpoint_marks_mut(&gone).is_none());
        let marks = ed.breakpoint_marks_mut(&a).unwrap();
        let m = marks.get_mut(&2).unwrap();
        m.state = BpState::Verified;
        m.id = Some(4);
        m.message = Some("hi".into());
        assert_eq!(ed.active_buffer().unwrap().breakpoints[&2].id, Some(4));
        ed.reset_breakpoint_states();
        let b = ed.active_buffer().unwrap();
        assert_eq!(b.breakpoints.keys().copied().collect::<Vec<_>>(), vec![0, 2]);
        assert!(b.breakpoints.values().all(|m| *m == BreakpointMark::default()));
    }

    #[test]
    fn marks_by_id_cover_every_buffer() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (a, b) = (PathBuf::from("/tmp/a.log"), PathBuf::from("/tmp/b.log"));
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[0, 2]);
        ed.open_text(b.clone(), "b0\nb1\nb2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1]);
        for (path, line, id) in [(&a, 0, 7), (&a, 2, 8), (&b, 1, 7)] {
            ed.breakpoint_marks_mut(path).unwrap().get_mut(&line).unwrap().set_verdict(1, BpVerdict { id: Some(id), ..Default::default() });
        }
        let mut seven: Vec<usize> = ed.breakpoint_marks_by_id_mut(1, 7).map(|(_, l, _)| l).collect();
        seven.sort();
        assert_eq!(seven, vec![0, 1]);
        assert_eq!(ed.breakpoint_marks_by_id_mut(1, 8).map(|(_, l, _)| l).collect::<Vec<_>>(), vec![2]);
        assert_eq!(ed.breakpoint_marks_by_id_mut(1, 9).count(), 0);
        assert_eq!(ed.breakpoint_marks_by_id_mut(2, 7).count(), 0);
    }

    #[tokio::test]
    async fn ctrl_f8_toggles_in_the_editor_only() {
        let (mut app, dir) = test_app("bp-ctrl-f8");
        load(&mut app, "a.log", "one\ntwo\n");
        app.focus.set(PanelId::Editor);
        let marks = |app: &crate::app::App| app.editor.active_buffer().unwrap().breakpoints.keys().copied().collect::<Vec<_>>();
        let f8 = || KeyEvent::new(KeyCode::F(8), KeyModifiers::CONTROL);
        app.handle_key(f8());
        assert_eq!(marks(&app), vec![0]);
        app.keyboard_enhanced = true;
        app.handle_key(f8());
        assert!(marks(&app).is_empty());
        app.focus.set(PanelId::Project);
        app.handle_key(f8());
        assert!(marks(&app).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_list_open_and_closed_files_in_order() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (z, zero, a) = (PathBuf::from("/tmp/z.log"), PathBuf::from("/tmp/0.log"), PathBuf::from("/tmp/a.log"));
        for (p, lines) in [(&z, vec![2]), (&zero, vec![0])] {
            ed.open_text(p.clone(), "x0\nx1\nx2\n", false, &theme);
            ed.active_buffer_mut().unwrap().set_breakpoints(&lines);
        }
        ed.set_breakpoint_spec(&z, 2, cond("z > 1"));
        ed.force_close(ed.index_of(&z).unwrap());
        ed.force_close(ed.index_of(&zero).unwrap());
        ed.open_text(a.clone(), "a0\na1\na2\na3\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1, 3]);
        ed.set_breakpoint_spec(&a, 3, cond("i == 3"));
        let m = ed.breakpoint_marks_mut(&a).unwrap().get_mut(&1).unwrap();
        m.state = BpState::Verified;
        m.adapter_line = Some(2);
        ed.open_untitled("u");
        ed.active_buffer_mut().unwrap().breakpoints.insert(0, BreakpointMark::default());
        let got: Vec<_> = ed.breakpoint_entries().into_iter().map(|e| (e.path, e.line, e.mark, e.open)).collect();
        let verified = BreakpointMark { state: BpState::Verified, adapter_line: Some(2), ..Default::default() };
        let idle = |spec| BreakpointMark { spec, ..Default::default() };
        assert_eq!(
            got,
            vec![
                (zero, 0, idle(BreakpointSpec::default()), false),
                (a.clone(), 1, verified, true),
                (a, 3, idle(cond("i == 3")), true),
                (z, 2, idle(cond("z > 1")), false),
            ]
        );
    }

    #[test]
    fn remove_breakpoint_in_open_and_closed_files() {
        let theme = Theme::default();
        let mut ed = Editor::new(&Config::default());
        let (a, c) = (PathBuf::from("/tmp/a.log"), PathBuf::from("/tmp/c.log"));
        ed.open_text(c.clone(), "c0\nc1\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[1]);
        ed.force_close(ed.index_of(&c).unwrap());
        ed.open_text(a.clone(), "a0\na1\na2\n", false, &theme);
        ed.active_buffer_mut().unwrap().set_breakpoints(&[0, 2]);
        assert!(ed.remove_breakpoint(&a, 2));
        assert!(!ed.remove_breakpoint(&a, 2), "already gone");
        assert!(!ed.remove_breakpoint(&a, 1), "no mark there");
        assert_eq!(keys(&ed), vec![0]);
        assert!(!ed.remove_breakpoint(&c, 0), "no mark in the closed file");
        assert_eq!(ed.closed_breakpoints(), vec![(c.clone(), vec![1])]);
        assert!(ed.remove_breakpoint(&c, 1));
        assert!(!ed.all_breakpoints().contains_key(&c));
        assert!(ed.closed_breakpoints().is_empty());
        assert!(!ed.remove_breakpoint(&PathBuf::from("/tmp/none.log"), 0));
    }
}
