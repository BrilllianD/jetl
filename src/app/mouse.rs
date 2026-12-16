//! Mouse routing: overlays, drags, splitters, tabs, status bar, panels.

use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::overlay::Overlay;
use super::{App, Ctx, Drag, LastClick};
use crate::actions::{Action, EditorAction};
use crate::editor::groups::{EditorHit, GroupId};
use crate::event::Mouse;
use crate::ui::focus::{PanelId, ToolWindowId};
use crate::ui::layout::{Hit, StripButton, StripDrop};
use crate::ui::status_bar::StatusHit;
use crate::ui::tabs::TabHit;

/// The one open overlay that takes a mouse event. Not the key order: the
/// palette and the Switcher take the mouse from Settings and Run
/// Configurations, but not from a dialog, the main menu bar or a context menu.
/// Otherwise the first open variant of `Overlay::ALL`.
fn mouse_target(is_open: impl Fn(Overlay) -> bool) -> Option<Overlay> {
    let modal = [Overlay::Dialog, Overlay::MenuBar, Overlay::Menu].into_iter().any(&is_open);
    if !modal && let Some(o) = [Overlay::Palette, Overlay::Switcher].into_iter().find(|&o| is_open(o)) {
        return Some(o);
    }
    Overlay::ALL.into_iter().find(|&o| is_open(o))
}

impl App {
    fn overlay_contains(&self, o: Overlay, x: u16, y: u16) -> bool {
        match o {
            Overlay::Dialog => self.dialog.as_ref().is_some_and(|d| d.contains(x, y)),
            Overlay::Settings => self.settings.as_ref().is_some_and(|s| s.contains(x, y)),
            Overlay::RunConfigs => self.run_configs.as_ref().is_some_and(|s| s.contains(x, y)),
            Overlay::MenuBar => self.menu_bar.as_ref().is_some_and(|b| b.contains(x, y)),
            Overlay::Menu => self.menu.as_ref().is_some_and(|c| c.contains(x, y)),
            Overlay::Palette => self.palette.as_ref().is_some_and(|p| p.contains(x, y)),
            Overlay::Switcher => self.switcher.as_ref().is_some_and(|s| s.contains(x, y)),
        }
    }

    pub(super) fn resolve_clicks(&mut self, m: &MouseEvent) -> u8 {
        let MouseEventKind::Down(button) = m.kind else { return 0 };
        let now = Instant::now();
        let limit = Duration::from_millis(self.config.ui.double_click_ms);
        let count = match self.last_click {
            Some(lc) if lc.button == button && lc.x == m.column && lc.y == m.row && now.duration_since(lc.at) <= limit => {
                (lc.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some(LastClick { at: now, x: m.column, y: m.row, button, count });
        count
    }

    pub(super) fn handle_mouse(&mut self, m: MouseEvent) {
        let had_tabs = self.has_user_tabs();
        self.handle_mouse_inner(m);
        self.focus_tree_after_last_close(had_tabs);
    }

    fn handle_mouse_inner(&mut self, m: MouseEvent) {
        // Motion matters to drags and to the menus' hover highlight; other
        // motion only moves the strip tooltip, redrawn when it changes.
        if m.kind == MouseEventKind::Moved
            && self.drag.is_none()
            && !self.overlay_is_open(Overlay::Menu)
            && !self.overlay_is_open(Overlay::MenuBar)
        {
            let free = !self.overlay_open();
            let hover = if free { self.layout.strip_hit(m.column, m.row) } else { None };
            let toolbar = if free { self.layout.toolbar_hit(m.column, m.row) } else { None };
            if hover != self.strip_hover || toolbar != self.toolbar_hover {
                self.strip_hover = hover;
                self.toolbar_hover = toolbar;
                self.dirty_frame = true;
            }
            return;
        }
        self.dirty_frame = true;
        self.strip_hover = None;
        self.toolbar_hover = None;
        let clicks = self.resolve_clicks(&m);
        let mouse = Mouse { kind: m.kind, x: m.column, y: m.row, clicks, mods: m.modifiers };
        // A click on a toast closes it. Toasts are laid out around overlays;
        // the guard keeps a click on an overlay with its overlay in case a
        // rect is stale.
        let over_overlay = Overlay::ALL.into_iter().any(|o| self.overlay_contains(o, m.column, m.row));
        if matches!(m.kind, MouseEventKind::Down(_)) && !over_overlay && self.toasts.dismiss_at(m.column, m.row) {
            self.drag = None;
            return;
        }

        // An accepted completion waiting for its resolve goes in first.
        self.completion_flush();
        // The completion popup: the wheel moves its selection, a click on a
        // row accepts it, a click anywhere else closes it (and does what it
        // does there).
        if let Some(c) = &mut self.completion {
            let on = c.contains(m.column, m.row);
            let on_docs = c.docs_contains(m.column, m.row);
            match m.kind {
                MouseEventKind::ScrollUp if on_docs => return c.scroll_docs(-3),
                MouseEventKind::ScrollDown if on_docs => return c.scroll_docs(3),
                MouseEventKind::Down(_) if on_docs => return,
                MouseEventKind::ScrollUp if on => return c.scroll_by(-1),
                MouseEventKind::ScrollDown if on => return c.scroll_by(1),
                MouseEventKind::Down(MouseButton::Left) if on => {
                    if let Some(row) = c.row_at(m.column, m.row) {
                        c.state.selected = row;
                        self.completion_accept();
                    }
                    return;
                }
                MouseEventKind::Down(_) if on => return,
                MouseEventKind::Down(_) => self.completion_close(),
                _ => {}
            }
        }
        // A click on the Parameter Info popup does nothing (not the editor below it).
        if matches!(m.kind, MouseEventKind::Down(_)) && self.signature.as_ref().is_some_and(|s| s.contains(m.column, m.row)) {
            return;
        }
        // The hover popup scrolls under the wheel; a click anywhere closes
        // it (and does what it does there, unless it was on the popup).
        if let Some(h) = &mut self.hover {
            let on = h.contains(m.column, m.row);
            match m.kind {
                MouseEventKind::ScrollUp if on => return h.scroll_by(-3),
                MouseEventKind::ScrollDown if on => return h.scroll_by(3),
                MouseEventKind::Down(_) => {
                    self.hover = None;
                    if on {
                        return;
                    }
                }
                _ => {}
            }
        }
        // A release ends a drag under any overlay (one may have opened mid-drag).
        if matches!(m.kind, MouseEventKind::Up(_)) && self.overlay_open() {
            self.drag = None;
        }
        match mouse_target(|o| self.overlay_is_open(o)) {
            Some(Overlay::Palette) => {
                if let Some(res) = self.palette.as_mut().and_then(|p| p.handle_mouse(&mouse)) {
                    self.finish_palette(res);
                }
                self.workspace_symbols_sync();
                return;
            }
            Some(Overlay::Switcher) => {
                self.switcher_mouse(&mouse);
                return;
            }
            Some(Overlay::Dialog) => {
                if let Some(res) = self.dialog.as_mut().and_then(|d| d.handle_mouse(&mouse)) {
                    let d = self.dialog.take().unwrap();
                    self.finish_dialog(d.id, res);
                }
                return;
            }
            Some(Overlay::Settings) => {
                self.settings_mouse(&mouse);
                return;
            }
            Some(Overlay::RunConfigs) => {
                self.run_configs_mouse(&mouse);
                return;
            }
            Some(Overlay::MenuBar) => {
                self.main_menu_mouse(&mouse);
                return;
            }
            Some(Overlay::Menu) => {
                match self.menu.as_mut().and_then(|menu| menu.handle_mouse(&mouse)) {
                    Some(crate::ui::menu::MenuResult::Run(a)) => {
                        self.menu = None;
                        self.perform(a);
                        return;
                    }
                    Some(crate::ui::menu::MenuResult::Cancel) => {
                        self.menu = None;
                        // One right press on another item opens its menu: the press goes on
                        // below in this call (no recursion, so the click is counted once).
                        if m.kind != MouseEventKind::Down(MouseButton::Right) || mouse_target(|o| self.overlay_is_open(o)).is_some() {
                            return;
                        }
                    }
                    None => return,
                }
            }
            None => {}
        }

        // A press while a drag is active means its release was lost.
        if matches!(m.kind, MouseEventKind::Down(_)) {
            self.drag = None;
            self.editor.cancel_tab_drag();
        }
        // An active drag owns every event until the button is released.
        if let Some(drag) = self.drag {
            match m.kind {
                MouseEventKind::Up(_) => {
                    self.drag = None;
                    match drag {
                        Drag::Panel(p, area) => self.forward_mouse(p, area, &mouse),
                        Drag::Tab(g, id) => self.editor.drop_tab(g, id, m.column, m.row),
                        Drag::StripButton { tw, moved, .. } => self.release_strip_button(tw, moved, m.column, m.row),
                        _ => {}
                    }
                }
                MouseEventKind::Drag(_) | MouseEventKind::Moved => match drag {
                    Drag::Splitter(id) => self.layout.drag_splitter(id, m.column, m.row),
                    Drag::Panel(p, area) => self.forward_mouse(p, area, &mouse),
                    Drag::Tab(g, id) => {
                        let g2 = self.editor.drag_tab(g, id, m.column, m.row);
                        self.drag = Some(Drag::Tab(g2, id));
                    }
                    Drag::GroupSplitter(n) => self.editor.drag_splitter(n, m.column, m.row),
                    Drag::StripButton { tw, moved, .. } => {
                        let off = self.layout.strip_hit(m.column, m.row).map(|(b, _)| b) != Some(StripButton::Tool(tw));
                        self.drag = Some(Drag::StripButton { tw, x: m.column, y: m.row, moved: moved || off });
                    }
                },
                _ => {}
            }
            return;
        }

        let hit = self.layout.hit_test(m.column, m.row);
        // The editor area holds the groups: their splitters, tab bars and
        // text.
        if let Hit::Tabs(area) | Hit::Panel(PanelId::Editor, area) = hit
            && let Some(eh) = self.editor.hit_test(m.column, m.row)
        {
            return self.editor_area_mouse(eh, area, &mouse);
        }
        match m.kind {
            MouseEventKind::Down(button) => match hit {
                Hit::Splitter(id) if button == MouseButton::Left => self.drag = Some(Drag::Splitter(id)),
                Hit::Splitter(_) => {}
                Hit::Toolbar if button == MouseButton::Right => self.toolbar_menu(m.column, m.row),
                Hit::Toolbar => {
                    if button == MouseButton::Left
                        && let Some((b, r)) = self.layout.toolbar_hit(m.column, m.row)
                    {
                        self.perform(crate::ui::toolbar::press(b, r));
                    }
                }
                Hit::Strip => match self.layout.strip_hit(m.column, m.row) {
                    Some((StripButton::Menu, _)) => self.toggle_main_menu(),
                    Some((StripButton::Tool(tw), _)) if button == MouseButton::Right => self.tool_window_side_menu(tw, m.column, m.row),
                    Some((StripButton::Tool(tw), _)) if button == MouseButton::Left => {
                        self.drag = Some(Drag::StripButton { tw, x: m.column, y: m.row, moved: false })
                    }
                    Some((StripButton::Tool(_), _)) => {}
                    Some((StripButton::More, r)) => {
                        self.strip_more_menu(self.layout.rects.strip_right.contains(r.as_position()), m.column, m.row)
                    }
                    None => {}
                },
                Hit::Status => self.click_status(&mouse),
                Hit::Tabs(_) => self.focus.set(PanelId::Editor),
                Hit::Panel(p, area) => {
                    // A double-click on a tool window's top border, JetBrains'
                    // header, maximizes or restores it.
                    if button == MouseButton::Left
                        && mouse.clicks == 2
                        && m.row == area.y
                        && let Some(tw) = p.tool_window()
                    {
                        self.focus.set(p);
                        self.layout.toggle_maximize(tw);
                        return;
                    }
                    self.focus.set(p);
                    if button == MouseButton::Left {
                        self.drag = Some(Drag::Panel(p, area));
                    }
                    self.forward_mouse(p, area, &mouse);
                }
                Hit::None => {}
            },
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                if let Hit::Panel(p, area) = hit {
                    self.forward_mouse(p, area, &mouse);
                }
            }
            _ => {}
        }
    }

    /// A press or the wheel over the editor area (`area` is the layout's
    /// rect the editor gets mouse events in). A press focuses the group it
    /// lands in; the wheel scrolls whatever it is over without moving focus.
    fn editor_area_mouse(&mut self, hit: EditorHit, area: Rect, mouse: &Mouse) {
        let wheel = matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight
        );
        if wheel {
            match hit {
                EditorHit::Tab(g, _) | EditorHit::Strip(g) => {
                    self.editor.handle_tab_mouse(g, mouse);
                }
                EditorHit::Body(g) if g == self.editor.focused_group().id => self.forward_mouse(PanelId::Editor, area, mouse),
                EditorHit::Body(g) => self.editor.scroll_group(g, mouse),
                EditorHit::Splitter(_) | EditorHit::MergeHeader(_) => {}
            }
            return;
        }
        let MouseEventKind::Down(button) = mouse.kind else { return };
        self.focus.set(PanelId::Editor);
        match hit {
            EditorHit::MergeHeader(Some(a)) if button == MouseButton::Left => {
                let mut cx = ctx!(self);
                self.editor.merge_button(a, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            EditorHit::MergeHeader(_) => {}
            EditorHit::Splitter(n) if button == MouseButton::Left => self.drag = Some(Drag::GroupSplitter(n)),
            EditorHit::Splitter(_) => {}
            // A pinned tab's close button is its pin.
            EditorHit::Tab(g, TabHit::Close(i)) if self.editor.is_pinned_slot(g, i) => {
                self.editor.set_pinned_slot(g, i, false);
            }
            EditorHit::Tab(g, TabHit::Close(i)) => self.close_tab_slot(g, i),
            EditorHit::Tab(g, TabHit::Tab(i)) if button == MouseButton::Middle => self.close_tab_slot(g, i),
            EditorHit::Tab(g, TabHit::Tab(i)) if button == MouseButton::Right => {
                self.editor.activate_slot(g, i);
                let mut cx = ctx!(self);
                self.editor.tab_menu(mouse.x, mouse.y, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            // The press activates; dragging before the release moves the
            // tab.
            EditorHit::Tab(g, TabHit::Tab(i)) => {
                self.editor.activate_slot(g, i);
                self.drag = self.editor.active_buffer().map(|b| Drag::Tab(g, b.id));
            }
            EditorHit::Strip(g) => self.editor.focus_group(g),
            EditorHit::Body(g) => {
                self.editor.focus_group(g);
                if button == MouseButton::Left {
                    self.drag = Some(Drag::Panel(PanelId::Editor, area));
                }
                self.forward_mouse(PanelId::Editor, area, mouse);
            }
        }
    }

    /// The release of a strip button drag: a click toggles, a drag drops.
    fn release_strip_button(&mut self, tw: ToolWindowId, moved: bool, x: u16, y: u16) {
        if !moved {
            if self.layout.strip_hit(x, y).map(|(b, _)| b) == Some(StripButton::Tool(tw)) {
                self.toggle_tool_window(tw);
            }
        } else if let Some(drop) = self.layout.strip_drop_at(x, y, Some(tw)) {
            self.drop_strip_button(tw, drop);
        }
    }

    /// The drop target of the strip button being dragged, for the marker.
    pub(crate) fn strip_drop(&self) -> Option<StripDrop> {
        let Some(Drag::StripButton { tw, x, y, moved: true }) = self.drag else { return None };
        self.layout.strip_drop_at(x, y, Some(tw)).filter(|d| *d != StripDrop::Onto(tw))
    }

    pub(crate) fn forward_mouse(&mut self, p: PanelId, area: Rect, m: &Mouse) {
        let phase = self.debug.phase();
        let mut cx = ctx!(self);
        let _ = match p {
            PanelId::Editor => self.editor.handle_mouse(m, area, &mut cx),
            PanelId::Project => self.project.handle_mouse(m, area, &mut cx),
            PanelId::Worktrees => self.worktrees.handle_mouse(m, area, &mut cx),
            PanelId::Git => self.git_panel.handle_mouse(m, area, &mut cx),
            PanelId::Find => self.find.handle_mouse(m, area, &mut cx),
            PanelId::Structure => self.structure.handle_mouse(m, area, &mut cx),
            PanelId::EventLog => self.event_log.handle_mouse(m, &self.notifications, &mut cx),
            PanelId::Run => self.run_panel.handle_mouse(m, &mut cx),
            PanelId::Terminal => self.terminal.handle_mouse(m, &mut cx),
            PanelId::Problems => self.problems.handle_mouse(m, &self.lsp.diagnostics, self.editor.active_path(), &mut cx),
            PanelId::LocalHistory => self.history_panel.handle_mouse(m, &mut cx),
            PanelId::Tasks => self.tasks.handle_mouse(m, &self.yman, &mut cx),
            PanelId::Todo => self.todo.handle_mouse(m, &mut cx),
            PanelId::Hierarchy => self.hierarchy_panel.handle_mouse(m, self.hierarchy.as_ref(), &mut cx),
            PanelId::Debug => self.debug_panel.handle_mouse(m, phase, &mut cx),
        };
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    pub(super) fn click_status(&mut self, m: &Mouse) {
        let p = ratatui::layout::Position::new(m.x, m.y);
        let hit = self.status_hits.iter().find(|(_, r)| r.contains(p)).map(|(h, _)| *h);
        match hit {
            Some(StatusHit::Branch) => self.perform(Action::Git(crate::actions::GitAction::Branches)),
            Some(StatusHit::Position) => self.perform(Action::Editor(EditorAction::GotoLine)),
            Some(StatusHit::LineEnding) => self.dialog = self.editor.line_ending_dialog(),
            Some(StatusHit::Language) => self.perform(Action::Editor(EditorAction::SetLanguage)),
            Some(StatusHit::Indent) => self.dialog = self.editor.indent_dialog(),
            // Shown for information; other encodings come later.
            Some(StatusHit::Encoding) => {}
            // The status bar shows the newest entry.
            Some(StatusHit::Notification) if !self.notifications.is_empty() => self.open_event_log(self.notifications.len() - 1),
            Some(StatusHit::Notification) => {}
            Some(StatusHit::Problems) => self.show_problems(),
            None => {}
        }
    }

    pub(super) fn close_tab_slot(&mut self, g: GroupId, slot: usize) {
        let mut cx = ctx!(self);
        self.editor.close_slot(g, slot, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::overlay::tests::{close_all, open_pair};
    use crate::app::tests::test_app;
    use crossterm::event::KeyModifiers;

    /// The guards `handle_mouse_inner` had before the port; `open` is indexed
    /// like `Overlay::ALL`: dialog, settings, run configs, menu bar, menu,
    /// palette, switcher.
    fn old_chain(open: [bool; 7]) -> Option<Overlay> {
        let [d, se, rc, mb, m, p, sw] = open;
        if p && !d && !m && !mb {
            Some(Overlay::Palette)
        } else if sw && !d && !m && !mb {
            Some(Overlay::Switcher)
        } else if d {
            Some(Overlay::Dialog)
        } else if se {
            Some(Overlay::Settings)
        } else if rc {
            Some(Overlay::RunConfigs)
        } else if mb {
            Some(Overlay::MenuBar)
        } else if m {
            Some(Overlay::Menu)
        } else {
            None
        }
    }

    #[test]
    fn mouse_target_matches_the_old_chain() {
        let pos = |o: Overlay| Overlay::ALL.iter().position(|&x| x == o).unwrap();
        for mask in 0u8..128 {
            let open: [bool; 7] = std::array::from_fn(|i| mask >> i & 1 == 1);
            assert_eq!(mouse_target(|o| open[pos(o)]), old_chain(open), "mask {mask:07b}");
        }
    }

    #[tokio::test]
    async fn a_click_reaches_the_palette_over_settings() {
        let (mut app, dir) = test_app("mouse-palette-settings");
        open_pair(&mut app, Overlay::Palette, Overlay::Settings);
        app.handle_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 1, row: 1, modifiers: KeyModifiers::NONE });
        assert!(!app.overlay_is_open(Overlay::Palette));
        assert!(app.overlay_is_open(Overlay::Settings));
        close_all(&mut app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_click_stops_at_the_dialog() {
        let (mut app, dir) = test_app("mouse-dialog-stops");
        app.dialog = Some(crate::ui::dialog::Dialog::info("t", "x"));
        app.drag = Some(Drag::Panel(PanelId::Editor, Rect::default()));
        app.handle_mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 1, row: 1, modifiers: KeyModifiers::NONE });
        assert!(matches!(app.drag, Some(Drag::Panel(..))), "the click went on past the dialog");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn right_press_setup(name: &str) -> (App, std::path::PathBuf) {
        let (mut app, dir) = test_app(name);
        app.drag = Some(Drag::Panel(PanelId::Editor, Rect::default()));
        (app, dir)
    }

    fn press(app: &mut App, button: MouseButton) {
        app.handle_mouse(MouseEvent { kind: MouseEventKind::Down(button), column: 1, row: 1, modifiers: KeyModifiers::NONE });
    }

    #[tokio::test]
    async fn a_right_press_outside_a_menu_goes_on_below_it() {
        let (mut app, dir) = right_press_setup("mouse-menu-right");
        app.menu = Some(crate::ui::menu::ContextMenu::new(Vec::new(), 0, 0));
        press(&mut app, MouseButton::Right);
        assert!(app.menu.is_none());
        assert!(app.drag.is_none(), "the press did not go on past the menu");
        assert_eq!(app.last_click.map(|c| c.count), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_left_press_outside_a_menu_only_closes_it() {
        let (mut app, dir) = right_press_setup("mouse-menu-left");
        app.menu = Some(crate::ui::menu::ContextMenu::new(Vec::new(), 0, 0));
        press(&mut app, MouseButton::Left);
        assert!(app.menu.is_none());
        assert!(matches!(app.drag, Some(Drag::Panel(..))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_right_press_outside_a_menu_stops_at_the_palette_below() {
        let (mut app, dir) = right_press_setup("mouse-menu-palette");
        open_pair(&mut app, Overlay::Menu, Overlay::Palette);
        press(&mut app, MouseButton::Right);
        assert!(app.menu.is_none());
        assert!(app.overlay_is_open(Overlay::Palette));
        assert!(matches!(app.drag, Some(Drag::Panel(..))));
        close_all(&mut app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
