//! The overlays over the main window. Declaration order of `Overlay` is the
//! key routing order, top first. A new overlay adds a variant and its arm in
//! `App::overlay_is_open`.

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
}
