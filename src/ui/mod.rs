pub mod completion;
pub mod dialog;
pub mod diff;
pub mod event_log;
pub mod file_icons;
pub mod focus;
pub mod hierarchy;
pub mod hover;
#[allow(dead_code)] // first caller is the image tab (yman 652, Slice 29), which removes this allow
pub mod image;
pub mod key_capture;
pub mod layout;
pub mod markdown;
pub mod menu;
pub mod menu_bar;
pub mod new_task;
pub mod palette;
pub mod rebase;
pub mod run_configs;
pub mod settings;
pub mod settings_keymap;
pub mod signature;
pub mod status_bar;
pub mod switcher;
pub mod tabs;
pub mod toasts;
pub mod tool_strip;
pub mod toolbar;
pub mod widgets;

#[cfg(test)]
pub(crate) mod snapshot;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, BorderType, Borders};

use crate::app::App;
use crate::app::overlay::Overlay;
use crate::config::theme::Theme;
use crate::ui::focus::{Dock, PanelId, ToolWindowId};

/// Draw order of the overlays, bottom first. Not the key order
/// (`Overlay::ALL`); each variant appears exactly once.
const OVERLAY_DRAW: [Overlay; 7] =
    [Overlay::Palette, Overlay::Switcher, Overlay::Menu, Overlay::MenuBar, Overlay::Settings, Overlay::RunConfigs, Overlay::Dialog];

/// A bordered tool window frame. Returns the inner area.
pub fn tool_window_block<'a>(title: &'a str, focused: bool, theme: &Theme) -> Block<'a> {
    let (border, title_style) = if focused { (theme.border_focused, theme.title_focused) } else { (theme.border, theme.title) };
    Block::default().borders(Borders::ALL).border_type(BorderType::Plain).border_style(border).title(title).title_style(title_style)
}

/// The one place that maps a tool window to its panel's render call, so any
/// window renders on any side.
pub fn render_tool_window(app: &mut App, frame: &mut Frame, tw: ToolWindowId, r: Rect, theme: &Theme) {
    let focused = app.focus.is(tw.panel());
    if r.width > 0 && r.height > 0 {
        app.drawn.push((tw, r));
    }
    match tw {
        ToolWindowId::Project => app.project.render(frame, r, focused, theme, app.git.snapshot().map(|s| &s.tree)),
        ToolWindowId::Worktrees => app.worktrees.render(frame, r, focused, theme),
        ToolWindowId::Structure => app.structure.render(frame, r, focused, theme),
        ToolWindowId::Git => app.git_panel.render(frame, r, focused, theme, &app.git),
        ToolWindowId::Find => app.find.render(frame, r, focused, theme),
        ToolWindowId::EventLog => app.event_log.render(frame, r, focused, theme, &app.notifications),
        ToolWindowId::Run => app.run_panel.render(frame, r, focused, theme, app.run.selected.as_deref()),
        ToolWindowId::Terminal => app.terminal.render(frame, r, focused, theme, app.theme_truecolor),
        ToolWindowId::Problems => {
            let hint = if app.config.lsp.enabled {
                "No problems reported by the language servers"
            } else {
                "Language servers are off ([lsp] enabled = false in config.toml)"
            };
            let active = app.editor.active_path();
            app.problems.render(frame, r, focused, theme, &app.lsp.diagnostics, &app.workspace.root, active, hint);
        }
        ToolWindowId::LocalHistory => app.history_panel.render(frame, r, focused, theme),
        ToolWindowId::Tasks => app.tasks.render(frame, r, focused, theme, &app.yman),
        ToolWindowId::Todo => app.todo.render(frame, r, focused, theme),
        ToolWindowId::Hierarchy => app.hierarchy_panel.render(frame, r, focused, theme, app.hierarchy.as_ref()),
        ToolWindowId::Debug => {
            let phase = app.debug.phase();
            let line = app.debug.session_line();
            app.debug_panel.set_session_line(line);
            app.debug_panel.render(frame, r, focused, theme, phase);
        }
    }
}

pub fn render(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    app.drawn.clear();
    let theme = app.theme.clone();
    frame.buffer_mut().set_style(area, Style::default().bg(theme.bg).fg(theme.fg));
    app.layout.keep_unpinned(&app.focus);
    app.layout.keep_maximized(app.focus.current);
    app.layout.toolbar_enabled = app.config.ui.toolbar;
    app.layout.compute(area);
    let rects = app.layout.rects.clone();

    toolbar::render(app, frame, rects.toolbar);
    tool_strip::render(app, frame, rects.strip, rects.strip_right);
    app.sync_structure();
    app.sync_diag_marks();

    for dock in Dock::ALL {
        let r = rects.of(dock);
        if let Some(tw) = app.layout.slot(dock)
            && r.width > 0
            && r.height > 0
        {
            render_tool_window(app, frame, tw, r, &theme);
        }
    }

    for (_, r) in &rects.splitters {
        frame.buffer_mut().set_style(*r, theme.splitter);
        if r.width == 1 {
            for y in r.y..r.bottom() {
                frame.buffer_mut()[(r.x, y)].set_symbol("│");
            }
        } else {
            for x in r.x..r.right() {
                frame.buffer_mut()[(x, r.y)].set_symbol("─");
            }
        }
    }

    let editor_focused = app.focus.is(PanelId::Editor);
    app.editor.covered = rects.overlay;
    app.editor.render(frame, rects.tabs, rects.editor, editor_focused, &theme);
    // An Undocked window slides over the editor; the popups below still draw over it.
    if let Some(tw) = app.layout.overlay_window()
        && !rects.overlay.is_empty()
    {
        frame.render_widget(ratatui::widgets::Clear, rects.overlay);
        frame.buffer_mut().set_style(rects.overlay, Style::default().bg(theme.bg).fg(theme.fg));
        render_tool_window(app, frame, tw, rects.overlay, &theme);
    }

    status_bar::render(app, frame, rects.status);
    // The hover popup sits at the caret, over everything but the overlays.
    app.hover_check();
    if let (Some(h), Some(anchor)) = (&mut app.hover, app.editor.caret_cell()) {
        let above_status = ratatui::layout::Rect { height: rects.status.y.saturating_sub(area.y), ..area };
        h.render(frame, above_status, anchor, &theme);
    }
    // The completion popup too, its rows under the word being completed.
    app.completion_check();
    if let (Some(c), Some(anchor)) = (&mut app.completion, app.editor.caret_cell()) {
        let above_status = ratatui::layout::Rect { height: rects.status.y.saturating_sub(area.y), ..area };
        let word = unicode_width::UnicodeWidthStr::width(c.state.prefix.as_str()) as u16;
        c.render(frame, above_status, anchor, word, &theme);
    }
    // The Parameter Info popup, above the caret line.
    app.signature_check();
    if let (Some(s), Some(anchor)) = (&mut app.signature, app.editor.caret_cell()) {
        let above_status = ratatui::layout::Rect { height: rects.status.y.saturating_sub(area.y), ..area };
        s.render(frame, above_status, anchor, &theme);
    }
    tool_strip::render_tooltip(app, frame, area);
    toolbar::render_tooltip(app, frame, area);

    for o in OVERLAY_DRAW {
        match o {
            Overlay::Palette => {
                if let Some(p) = &mut app.palette {
                    p.render(frame, area, &theme);
                }
            }
            Overlay::Switcher => {
                if let Some(s) = &mut app.switcher {
                    s.render(frame, area, &theme);
                }
            }
            Overlay::Menu => {
                if let Some(m) = &mut app.menu {
                    m.render(frame, area, &theme);
                }
            }
            Overlay::MenuBar => {
                if let Some(m) = &mut app.menu_bar {
                    m.render(frame, area, &theme);
                }
            }
            Overlay::Settings => {
                let covered = app.dialog.is_some();
                if let Some(s) = &mut app.settings {
                    s.covered = covered;
                    s.render(frame, area, &theme);
                }
            }
            Overlay::RunConfigs => {
                if let Some(s) = &mut app.run_configs {
                    s.render(frame, area, &theme);
                }
            }
            Overlay::Dialog => {
                if let Some(d) = &mut app.dialog {
                    d.render(frame, area, &theme);
                }
            }
        }
    }
    // Toasts are drawn last but never over an overlay, so a visible toast is
    // always clickable. The menu bar's own row is row 0, which toasts never use.
    let mut avoid: Vec<Rect> = Vec::new();
    for o in Overlay::ALL {
        match o {
            Overlay::Palette => avoid.extend(app.palette.as_ref().map(|p| p.rect())),
            Overlay::Switcher => avoid.extend(app.switcher.as_ref().map(|s| s.rect())),
            Overlay::Settings => avoid.extend(app.settings.as_ref().map(|s| s.rect())),
            Overlay::RunConfigs => avoid.extend(app.run_configs.as_ref().map(|s| s.rect())),
            Overlay::Dialog => avoid.extend(app.dialog.as_ref().map(|d| d.rect())),
            Overlay::MenuBar => avoid.extend(app.menu_bar.as_ref().map(|b| b.dropdown().rect())),
            Overlay::Menu => {
                if let Some(m) = &app.menu {
                    avoid.extend(m.rects());
                }
            }
        }
    }
    // Toasts keep left of the right strip so its buttons stay visible and clickable.
    let strip = app.layout.rects.strip_right;
    let mut toast_area = area;
    if !strip.is_empty() && strip.x > area.x {
        toast_area.width = strip.x - area.x;
    }
    app.toasts.render(frame, toast_area, &theme, &avoid, &app.editor.gutter_rects(), std::time::Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_draw_lists_each_overlay_once() {
        assert_eq!(OVERLAY_DRAW.len(), Overlay::ALL.len());
        for o in Overlay::ALL {
            assert_eq!(OVERLAY_DRAW.iter().filter(|&&d| d == o).count(), 1, "{o:?}");
        }
    }
}
