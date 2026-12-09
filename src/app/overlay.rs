//! The overlays over the main window. Declaration order of `Overlay` is the
//! key routing order, top first. A new overlay adds a variant, its place in
//! `Overlay::ALL` in that same key routing order (and the array length), its
//! arm in `App::overlay_is_open` and in every other exhaustive `match` the
//! compiler then names, its place in `OVERLAY_DRAW` in `src/ui/mod.rs` (draw
//! order), and a decision on `mouse_target` in `src/app/mouse.rs`,
//! `takes_caret`, `swallows_paste` and `tool_strip::overlay_open`.

use super::App;

/// One overlay field of `App`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overlay {
    Dialog,
    Settings,
    RunConfigs,
    MenuBar,
    Menu,
    Palette,
    Switcher,
}

impl Overlay {
    /// Every overlay in key routing order, top first.
    pub const ALL: [Overlay; 7] =
        [Overlay::Dialog, Overlay::Settings, Overlay::RunConfigs, Overlay::MenuBar, Overlay::Menu, Overlay::Palette, Overlay::Switcher];

    /// Whether the overlay takes the terminal caret from the editor. A menu
    /// or the menu bar leaves the editor caret in place.
    pub fn takes_caret(self) -> bool {
        !matches!(self, Overlay::Menu | Overlay::MenuBar)
    }

    /// Whether an open overlay drops a bracketed paste before the palette
    /// is asked.
    pub fn swallows_paste(self) -> bool {
        matches!(self, Overlay::Settings | Overlay::RunConfigs | Overlay::Switcher)
    }
}

impl App {
    /// Whether the field of `o` is set.
    pub(crate) fn overlay_is_open(&self, o: Overlay) -> bool {
        match o {
            Overlay::Dialog => self.dialog.is_some(),
            Overlay::Settings => self.settings.is_some(),
            Overlay::RunConfigs => self.run_configs.is_some(),
            Overlay::MenuBar => self.menu_bar.is_some(),
            Overlay::Menu => self.menu.is_some(),
            Overlay::Palette => self.palette.is_some(),
            Overlay::Switcher => self.switcher.is_some(),
        }
    }

    /// The open overlay that gets keys first.
    pub(crate) fn top_overlay(&self) -> Option<Overlay> {
        Overlay::ALL.into_iter().find(|&o| self.overlay_is_open(o))
    }

    /// An open overlay drops a bracketed paste before the palette is asked.
    pub(crate) fn paste_swallowed(&self) -> bool {
        Overlay::ALL.into_iter().any(|o| o.swallows_paste() && self.overlay_is_open(o))
    }

    /// Any overlay is open.
    pub(crate) fn overlay_open(&self) -> bool {
        self.top_overlay().is_some()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::actions::PaletteKind;
    use crate::app::tests::test_app;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    /// Open `o` through its usual opener.
    pub(crate) fn open(app: &mut App, o: Overlay) {
        match o {
            Overlay::Dialog => app.dialog = Some(crate::ui::dialog::Dialog::info("t", "x")),
            Overlay::Settings => app.open_settings_window(),
            Overlay::RunConfigs => app.open_run_configs(),
            Overlay::MenuBar => app.toggle_main_menu(),
            Overlay::Menu => app.menu = Some(crate::ui::menu::ContextMenu::new(Vec::new(), 0, 0)),
            Overlay::Palette => app.open_palette(PaletteKind::Actions),
            Overlay::Switcher => app.open_switcher(false, false),
        }
    }

    /// Open both, in an order in which no opener closes the other one.
    pub(crate) fn open_pair(app: &mut App, a: Overlay, b: Overlay) {
        const ORDER: [Overlay; 7] =
            [Overlay::Settings, Overlay::RunConfigs, Overlay::Switcher, Overlay::Palette, Overlay::MenuBar, Overlay::Menu, Overlay::Dialog];
        for o in ORDER {
            if o == a || o == b {
                open(app, o);
            }
        }
        assert!(app.overlay_is_open(a) && app.overlay_is_open(b), "{a:?} and {b:?} not both open");
    }

    pub(crate) fn close_all(app: &mut App) {
        app.dialog = None;
        app.settings = None;
        app.run_configs = None;
        app.menu_bar = None;
        app.menu = None;
        app.palette = None;
        app.switcher = None;
    }

    #[tokio::test]
    async fn nothing_open_has_no_top() {
        let (app, dir) = test_app("overlay-none");
        assert_eq!(app.top_overlay(), None);
        assert!(!app.overlay_open());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn each_overlay_alone_is_the_top() {
        let (mut app, dir) = test_app("overlay-alone");
        for o in Overlay::ALL {
            open(&mut app, o);
            assert_eq!(app.top_overlay(), Some(o));
            assert!(app.overlay_open(), "{o:?}");
            close_all(&mut app);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn top_overlay_follows_key_routing_order() {
        let (mut app, dir) = test_app("overlay-order");
        use Overlay::*;
        assert_eq!(Overlay::ALL, [Dialog, Settings, RunConfigs, MenuBar, Menu, Palette, Switcher]);
        for i in 0..Overlay::ALL.len() {
            for j in i + 1..Overlay::ALL.len() {
                open_pair(&mut app, Overlay::ALL[i], Overlay::ALL[j]);
                assert_eq!(app.top_overlay(), Some(Overlay::ALL[i]), "{:?} over {:?}", Overlay::ALL[i], Overlay::ALL[j]);
                close_all(&mut app);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn menus_leave_the_caret_alone() {
        let (mut app, dir) = test_app("overlay-caret");
        for o in Overlay::ALL {
            open(&mut app, o);
            assert!(app.editor_overlay_open(), "{o:?}");
            let menu = matches!(o, Overlay::Menu | Overlay::MenuBar);
            assert_eq!(app.caret_overlay_open(), !menu, "{o:?}");
            close_all(&mut app);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn esc() -> KeyEvent {
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn esc_goes_to_the_top_of_each_pair() {
        let (mut app, dir) = test_app("overlay-esc");
        for i in 0..Overlay::ALL.len() {
            for j in i + 1..Overlay::ALL.len() {
                let (a, b) = (Overlay::ALL[i], Overlay::ALL[j]);
                open_pair(&mut app, a, b);
                app.handle_key(esc());
                assert!(!app.overlay_is_open(a), "{a:?} over {b:?}");
                assert!(app.overlay_is_open(b), "{a:?} over {b:?}");
                close_all(&mut app);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn releases_reach_only_palette_and_switcher() {
        let (mut app, dir) = test_app("overlay-release");
        for o in [Overlay::Dialog, Overlay::Settings, Overlay::RunConfigs, Overlay::MenuBar, Overlay::Menu] {
            open(&mut app, o);
            app.handle_key(KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release));
            assert!(app.overlay_is_open(o), "{o:?} closed on a release");
            close_all(&mut app);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bare_modifiers_reach_only_palette_and_switcher() {
        use crate::ui::dialog::{Dialog, DialogId, PathHint};
        use crossterm::event::ModifierKeyCode;
        let (mut app, dir) = test_app("overlay-modifier");
        let ev = || KeyEvent::new_with_kind(KeyCode::Modifier(ModifierKeyCode::LeftControl), KeyModifiers::CONTROL, KeyEventKind::Press);
        for o in [Overlay::Dialog, Overlay::Settings, Overlay::RunConfigs, Overlay::MenuBar, Overlay::Menu] {
            open(&mut app, o);
            app.handle_key(ev());
            assert!(app.overlay_is_open(o), "{o:?} closed on a bare modifier");
            close_all(&mut app);
        }
        // A dialog clears its path hint on any key it sees; it must not see this one.
        let mut d = Dialog::input(DialogId::QuitDirty, "t", "m", "", "OK").with_path_completion(dir.clone());
        d.paths.as_mut().unwrap().hint = Some(PathHint::Note("n".into()));
        app.dialog = Some(d);
        app.handle_key(ev());
        assert!(app.dialog.as_ref().unwrap().paths.as_ref().unwrap().hint.is_some(), "the dialog saw a bare modifier");
        close_all(&mut app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_tool_strip_set_leaves_out_the_switcher() {
        let (mut app, dir) = test_app("overlay-strip");
        for o in Overlay::ALL {
            open(&mut app, o);
            assert_eq!(crate::ui::tool_strip::overlay_open(&app), o != Overlay::Switcher, "{o:?}");
            close_all(&mut app);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn paste_keeps_its_own_order() {
        let (mut app, dir) = test_app("overlay-paste");
        // K2: the switcher swallows a paste before the palette is asked.
        open_pair(&mut app, Overlay::Palette, Overlay::Switcher);
        app.handle_term_event(Event::Paste("zz".into()));
        assert_eq!(app.palette.as_ref().unwrap().input.text, "");
        assert!(app.overlay_is_open(Overlay::Palette) && app.overlay_is_open(Overlay::Switcher));
        close_all(&mut app);
        // K1: an open menu drops a paste before the dialog is asked.
        app.dialog = Some(crate::ui::dialog::Dialog::input(crate::ui::dialog::DialogId::QuitDirty, "t", "m", "", "OK"));
        app.menu = Some(crate::ui::menu::ContextMenu::new(Vec::new(), 0, 0));
        app.handle_term_event(Event::Paste("zz".into()));
        match &app.dialog.as_ref().unwrap().kind {
            crate::ui::dialog::DialogKind::Input { input, .. } => assert_eq!(input.text, ""),
            _ => panic!("not an input dialog"),
        }
        close_all(&mut app);
        // The palette alone gets the paste.
        open(&mut app, Overlay::Palette);
        app.handle_term_event(Event::Paste("zz".into()));
        assert_eq!(app.palette.as_ref().unwrap().input.text, "zz");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
