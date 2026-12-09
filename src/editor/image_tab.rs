//! The image tab: a file whose bytes decode as an image, shown read-only as
//! half-block cells under a size header.
//!
//! An image tab is an ordinary pathful `Buffer` with empty text and
//! `read_only` set; its `image` holds an `ImageTab`. Its text never changes,
//! so it is never dirty, autosaved or recovered. Rendering hands an image tab
//! to this module before any text-view code runs.

use std::path::PathBuf;

use ratatui::buffer::Buffer as Screen;
use ratatui::layout::Rect;
use ratatui::text::Line;

use super::Editor;
use super::diff_tab::passes_through;
use crate::actions::EditorAction;
use crate::config::theme::Theme;
use crate::ui::image::{Image, cells};

/// Cell sets kept per image: a frame at a known size and colour mode costs a lookup.
const CACHE_MAX: usize = 4;

/// What an image tab shows: the decoded image and its cells per `(cols, rows, ansi256)`.
#[derive(Debug)]
pub(crate) struct ImageTab {
    image: Image,
    cache: Vec<((u16, u16, bool), Vec<Line<'static>>)>,
}

impl ImageTab {
    pub(crate) fn new(image: Image) -> Self {
        Self { image, cache: Vec::new() }
    }

    #[allow(dead_code, reason = "read by the tests; no other caller yet (yman 652)")]
    pub(crate) fn image(&self) -> &Image {
        &self.image
    }

    /// Swap in a new image; the cached cells belong to the old one.
    #[allow(dead_code, reason = "first caller is the clean reload (yman 652, Task 4), which removes this allow")]
    pub(crate) fn set_image(&mut self, image: Image) {
        self.image = image;
        self.cache.clear();
    }

    fn lines(&mut self, cols: u16, rows: u16, ansi256: bool) -> &[Line<'static>] {
        let key = (cols, rows, ansi256);
        let at = match self.cache.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                if self.cache.len() == CACHE_MAX {
                    self.cache.remove(0);
                }
                self.cache.push((key, cells(&self.image, cols, rows, ansi256)));
                self.cache.len() - 1
            }
        };
        &self.cache[at].1
    }

    /// The size header on the first row, the cells centred in the rest.
    pub(crate) fn render(&mut self, screen: &mut Screen, area: Rect, ansi256: bool, theme: &Theme) {
        if area.height == 0 {
            return;
        }
        let text = format!("{} × {} px", self.image.width(), self.image.height());
        screen.set_stringn(area.x + 1, area.y, &text, area.width.saturating_sub(1) as usize, theme.dim);
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        let lines = self.lines(body.width, body.height, ansi256);
        let n = lines.len() as u16;
        let top = body.y + body.height.saturating_sub(n) / 2;
        for (r, line) in lines.iter().enumerate() {
            let x = body.x + body.width.saturating_sub(line.width() as u16) / 2;
            screen.set_line(x, top + r as u16, line, body.width);
        }
    }
}

impl Editor {
    /// Open `path` as an image tab and make it active. A tab already open for
    /// the path is activated and left as it is.
    pub(crate) fn open_image(&mut self, path: PathBuf, image: Image, theme: &Theme) -> usize {
        if self.index_of(&path).is_some() {
            return self.open_text(path, "", false, theme);
        }
        let i = self.open_text(path, "", false, theme);
        self.buffers[i].read_only = true;
        self.buffers[i].image = Some(Box::new(ImageTab::new(image)));
        i
    }
}

/// A PNG of one colour, the fixture of every image test.
impl Editor {
    /// An action on the active image tab: `None` when it is not one, or when
    /// the action works as on any tab; every other action is swallowed, so
    /// typing, Save As, Find and the LSP actions do nothing.
    pub(super) fn image_tab_action(&mut self, a: &EditorAction) -> Option<bool> {
        let i = self.active()?;
        self.buffers[i].image.as_ref()?;
        if passes_through(a) {
            return None;
        }
        Some(true)
    }
}

#[cfg(test)]
pub(crate) fn test_png(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    let img = ::image::RgbaImage::from_pixel(w, h, ::image::Rgba(px));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, ::image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ratatui::style::Color;
    use std::path::Path;

    fn png(w: u32, h: u32) -> Image {
        crate::ui::image::decode(&test_png(w, h, [255, 0, 0, 255])).unwrap()
    }

    #[test]
    fn open_image_gives_a_read_only_clean_tab() {
        let mut ed = Editor::new(&Config::default());
        let i = ed.open_image(PathBuf::from("/tmp/a.png"), png(3, 5), &Theme::default());
        let b = &ed.buffers[i];
        assert_eq!(b.path.as_deref(), Some(Path::new("/tmp/a.png")));
        assert!(b.read_only && !b.dirty() && b.rope().len_chars() == 0);
        let t = b.image.as_deref().unwrap();
        assert_eq!((t.image().width(), t.image().height()), (3, 5));
    }

    #[test]
    fn open_image_leaves_an_open_text_tab_alone() {
        let mut ed = Editor::new(&Config::default());
        let p = PathBuf::from("/tmp/a.png");
        ed.open_text(p.clone(), "abc", false, &Theme::default());
        ed.open_image(p, png(2, 2), &Theme::default());
        assert_eq!(ed.buffers.len(), 1);
        assert!(ed.buffers[0].image.is_none());
        assert_eq!(ed.buffers[0].rope().to_string(), "abc");
    }

    #[test]
    fn render_centres_the_cells() {
        let mut ed = Editor::new(&Config::default());
        let theme = Theme::default();
        ed.open_image(PathBuf::from("/tmp/a.png"), png(2, 2), &theme);
        let (w, h) = (20u16, 12u16);
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| ed.render(f, Rect::new(0, 0, w, 1), Rect::new(0, 1, w, h - 1), true, &theme)).unwrap();
        let screen = term.backend().buffer();
        let header: String = (1..12).map(|x| screen[(x, 1)].symbol().to_string()).collect();
        assert_eq!(header, "2 × 2 px   ");
        // Body: rows 2..12 (10 rows), one line of 2 cells: x = (20 - 2) / 2, y = 2 + (10 - 1) / 2.
        let red = Color::Rgb(255, 0, 0);
        for x in [9, 10] {
            let c = &screen[(x, 6)];
            assert_eq!((c.symbol(), c.fg, c.bg), ("▀", red, red), "x {x}");
        }
        assert_ne!(screen[(8, 6)].symbol(), "▀");
        assert_ne!(screen[(11, 6)].symbol(), "▀");
        assert_ne!(screen[(9, 5)].symbol(), "▀");
        assert_ne!(screen[(9, 7)].symbol(), "▀");
    }

    #[test]
    fn cache_keys_on_size_and_colour_mode() {
        let mut t = ImageTab::new(png(4, 4));
        t.lines(10, 10, false);
        t.lines(10, 10, false);
        assert_eq!(t.cache.len(), 1);
        t.lines(8, 8, false);
        assert_eq!(t.cache.len(), 2);
        t.lines(10, 10, true);
        assert_eq!(t.cache.len(), 3);
        t.lines(9, 9, true);
        t.lines(7, 7, true);
        assert_eq!(t.cache.len(), CACHE_MAX);
        t.set_image(png(2, 2));
        assert!(t.cache.is_empty());
    }

    #[test]
    fn edit_keys_do_nothing_on_an_image_tab() {
        use crate::actions::EditorAction as A;
        use crate::ctx::with_cx;
        let mut ed = Editor::new(&Config::default());
        let theme = Theme::default();
        ed.open_text(PathBuf::from("/tmp/t.txt"), "", false, &theme);
        ed.open_image(PathBuf::from("/tmp/a.png"), png(2, 2), &theme);
        assert_eq!(ed.active(), Some(1));
        let fx = with_cx(|cx| {
            for a in [A::InsertChar('x'), A::InsertNewline, A::Save, A::SaveAs, A::Find] {
                assert!(ed.handle_action(&a, cx));
            }
        });
        assert!(fx.is_empty());
        assert_eq!(ed.buffers[1].rope().len_chars(), 0);
        assert!(!ed.buffers[1].dirty());
        with_cx(|cx| {
            ed.handle_action(&A::NextTab, cx);
        });
        assert_eq!(ed.active(), Some(0));
    }
}
