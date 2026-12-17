//! The Markdown mode actions and the tick that keeps previews current.

use super::*;
use crate::editor::buffer::BufferId;
use crate::editor::preview::MarkdownMode;
use crate::editor::rows::Row;
use crate::editor::selection::Selection;

/// The hint for a buffer that is not Markdown.
const NEEDS_MARKDOWN: &str = "Markdown preview needs a Markdown file";

/// What following a preview link does (C8).
#[derive(Debug)]
enum LinkAction {
    /// Open this file in a tab.
    Open(PathBuf),
    /// Show this text as an info toast.
    Toast(String),
    /// Start the platform opener with this command.
    External(std::process::Command),
}

/// Whether `t` starts with an RFC 3986 scheme: letter, then letters, digits, `+`, `-`, `.`, then `:`.
fn has_scheme(t: &str) -> bool {
    let Some((scheme, _)) = t.split_once(':') else { return false };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Each `%XX` with two hex digits becomes that byte; anything else stays.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl App {
    /// `markdown.preview`: Source or Preview becomes Split; Split goes back
    /// to Source and closes the preview. A Preview whose source is no longer
    /// Markdown (Save As) goes back to Source too.
    pub(super) fn markdown_preview(&mut self) {
        let mode = self.markdown_mode();
        let leave = mode == MarkdownMode::Split || (mode == MarkdownMode::Preview && !self.focused_tab_is_markdown());
        self.set_markdown_mode(if leave { MarkdownMode::Source } else { MarkdownMode::Split });
    }

    /// Whether the focused group's shown tab is a Markdown file.
    fn focused_tab_is_markdown(&self) -> bool {
        let Some(src) = self.editor.focused_group().tab_id() else { return false };
        self.editor.index_of_id(src).is_some_and(|i| crate::editor::preview::is_markdown(&self.editor.buffers[i]))
    }

    /// `markdown.toggle_view`: Source or Split becomes Preview; Preview goes
    /// back to Source.
    pub(super) fn markdown_toggle_view(&mut self) {
        let to = if self.markdown_mode() == MarkdownMode::Preview { MarkdownMode::Source } else { MarkdownMode::Preview };
        self.set_markdown_mode(to);
    }

    /// The mode the focused group's shown tab is in.
    fn markdown_mode(&self) -> MarkdownMode {
        let g = self.editor.focused_group();
        g.active.and_then(|a| g.views.get(a)).and_then(|v| v.md.as_ref()).map_or(MarkdownMode::Source, |f| f.mode)
    }

    /// Show the Markdown file just opened at `path` in `editor.markdown_open`.
    pub(super) fn open_markdown_in_mode(&mut self, path: &std::path::Path) {
        let mode = self.config.editor.markdown_open;
        if mode == MarkdownMode::Source {
            return;
        }
        let Some(src) = self.editor.focused_group().tab_id() else { return };
        let Some(si) = self.editor.index_of_id(src) else { return };
        let b = &self.editor.buffers[si];
        if b.path.as_deref() != Some(path) || !crate::editor::preview::is_markdown(b) {
            return;
        }
        self.set_markdown_mode(mode);
    }

    /// Switch the focused group's shown Markdown tab to `mode`, mapping the
    /// top line through the render's line map. Source closes the preview.
    pub(super) fn set_markdown_mode(&mut self, mode: MarkdownMode) {
        let fg = self.editor.focused_group();
        let (g, Some(slot), Some(src)) = (fg.id, fg.active, fg.tab_id()) else { return };
        if self.editor.merge_active() {
            self.notify(Level::Info, crate::editor::merge::BUSY);
            return;
        }
        let Some(si) = self.editor.index_of_id(src) else { return };
        let faced = self.editor.focused_group().views[slot].md.is_some();
        // A faced tab whose path no longer says Markdown (Save As) must still reach Source.
        if !crate::editor::preview::is_markdown(&self.editor.buffers[si]) && !(faced && mode == MarkdownMode::Source) {
            self.lsp_hint(NEEDS_MARKDOWN);
            return;
        }
        if self.markdown_mode() == mode {
            return;
        }
        let face = self.editor.focused_group().views[slot].md.clone();
        if face.as_ref().is_some_and(|f| f.mode == MarkdownMode::Preview) {
            // A source edited since the last tick must not map through stale marks.
            self.editor.refresh_markdown_previews(&self.theme);
        }
        if let Some(f) = face.as_ref().filter(|f| f.mode == MarkdownMode::Preview)
            && let Some(pi) = self.editor.index_of_id(f.preview)
            && let Some(p) = self.editor.buffers[pi].preview.as_ref()
        {
            let line = p.marks.source_line(self.editor.buffers[pi].view.scroll_line);
            let b = &mut self.editor.buffers[si];
            b.view.set_top(Row::line(line.min(b.len_lines() - 1)));
            // The mapped top stays: the next draw must not scroll back to the caret.
            let (head, version) = (b.view.sel().head, b.version());
            b.view.follow_key = b.view.follow_key.map(|(_, _, w, h)| (head, version, w, h));
        }
        match (face, mode) {
            (_, MarkdownMode::Source) => {
                if let Some(p) = self.editor.unface(g, slot)
                    && let Some(pi) = self.editor.index_of_id(p)
                {
                    self.editor.force_close(pi);
                }
            }
            (None, _) => {
                let rendered = crate::ui::markdown::render(&self.editor.buffers[si].text(), &self.theme);
                let line = rendered.marks.preview_line(self.editor.buffers[si].view.scroll_line);
                let p = self.editor.new_markdown_preview(src, rendered, &self.theme);
                if mode == MarkdownMode::Preview {
                    let pi = self.editor.index_of_id(p).expect("the preview was just pushed");
                    let b = &mut self.editor.buffers[pi];
                    let line = line.min(b.len_lines() - 1);
                    let at = b.rope().line_to_char(line);
                    b.view.set_top(Row::line(line));
                    b.view.set_sel(Selection::point(at));
                }
                self.editor.face_markdown(g, slot, p, mode);
            }
            (Some(f), _) => {
                self.editor.face_markdown(g, slot, f.preview, mode);
            }
        }
        self.dirty_frame = true;
    }

    /// What a link `target` in the Markdown file `source` means: a `scheme:` target is
    /// opened by the platform opener when allowlisted (C8), else unsupported; a path (anchor cut, `%XX` decoded) is resolved against the
    /// source file's directory, or the workspace root when the source has no path.
    fn resolve_link(&self, source: BufferId, target: &str) -> LinkAction {
        if has_scheme(target) {
            return match crate::util::open_url::opener(target) {
                Some(cmd) => LinkAction::External(cmd),
                None => LinkAction::Toast(format!("Unsupported link: {target}")),
            };
        }
        let path_part = target.split('#').next().unwrap_or("");
        let decoded = percent_decode(path_part);
        let base = self
            .editor
            .index_of_id(source)
            .and_then(|i| self.editor.buffers[i].path.as_ref())
            .and_then(|p| p.parent())
            .map_or_else(|| self.workspace.root.clone(), |p| p.to_path_buf());
        let full = base.join(&decoded);
        if full.is_file() { LinkAction::Open(full) } else { LinkAction::Toast(format!("Link target not found: {decoded}")) }
    }

    /// Follow a link of the preview of `source` (`Effect::MarkdownLink`).
    pub(super) fn follow_markdown_link(&mut self, source: BufferId, target: &str) {
        match self.resolve_link(source, target) {
            LinkAction::Open(p) => self.open_file(p, true),
            LinkAction::Toast(t) => self.notify(Level::Info, t),
            LinkAction::External(cmd) => self.spawn_opener(cmd, target.to_string()),
        }
    }

    /// Run the opener off the loop and wait for it; a spawn error comes back as an error toast.
    fn spawn_opener(&self, cmd: std::process::Command, url: String) {
        let mut cmd = tokio::process::Command::from(cmd);
        let tx = self.bus_tx.clone();
        tokio::spawn(async move {
            match cmd.spawn() {
                Ok(mut child) => {
                    let _ = child.wait().await;
                }
                Err(e) => {
                    let _ = tx.send(AppMsg::Notify(Level::Error, format!("Cannot open {url}: {e}")));
                }
            }
        });
    }

    /// Render again the previews whose source changed (the app tick).
    pub(super) fn markdown_preview_tick(&mut self) {
        if self.editor.refresh_markdown_previews(&self.theme) {
            self.dirty_frame = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{Action, EditorAction};
    use crate::app::tests::{load, test_app};
    use crate::editor::selection::Selections;

    fn preview(app: &mut App) {
        app.perform(Action::Editor(EditorAction::MarkdownPreview));
    }

    fn toasts(app: &App) -> Vec<String> {
        app.toasts.items().iter().map(|t| t.text.clone()).collect()
    }

    fn active_id(app: &App) -> crate::editor::buffer::BufferId {
        app.editor.active_buffer().unwrap().id
    }

    fn render_text(app: &App, src: &str) -> String {
        crate::ui::markdown::render(src, &app.theme).text
    }

    /// Face the shown source tab with a fresh Preview-side preview; returns (source, preview).
    fn face_preview(app: &mut App) -> (crate::editor::buffer::BufferId, crate::editor::buffer::BufferId) {
        use crate::editor::preview::MarkdownMode;
        let source = app.editor.focused_group().tab_id().unwrap();
        let text = app.editor.buffers[app.editor.index_of_id(source).unwrap()].text();
        let rendered = crate::ui::markdown::render(&text, &app.theme);
        let preview = app.editor.new_markdown_preview(source, rendered, &app.theme);
        let (g, slot) = (app.editor.focused_group().id, app.editor.focused_group().active.unwrap());
        app.editor.face_markdown(g, slot, preview, MarkdownMode::Preview);
        (source, preview)
    }

    #[tokio::test]
    async fn markdown_open_switches_a_new_markdown_file() {
        for mode in [MarkdownMode::Split, MarkdownMode::Preview] {
            let (mut app, dir) = test_app("md-open-mode");
            app.config.editor.markdown_open = mode;
            load(&mut app, "README.md", "# T\n\nx\n");
            assert_eq!(app.markdown_mode(), mode);
            load(&mut app, "main.rs", "fn main() {}\n");
            assert_eq!(app.markdown_mode(), MarkdownMode::Source);
            assert!(!toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn markdown_open_leaves_an_open_file_alone() {
        let (mut app, dir) = test_app("md-open-twice");
        app.config.editor.markdown_open = MarkdownMode::Split;
        load(&mut app, "README.md", "# T\n\nx\n");
        assert_eq!(app.markdown_mode(), MarkdownMode::Split);
        app.set_markdown_mode(MarkdownMode::Source);
        load(&mut app, "README.md", "# T\n\nx\n");
        assert_eq!(app.markdown_mode(), MarkdownMode::Source);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn markdown_open_skips_session_restore() {
        let (mut app, dir) = test_app("md-open-session");
        app.config.editor.markdown_open = MarkdownMode::Preview;
        let root = app.workspace.root.clone();
        let readme = root.join("README.md");
        let session = crate::session::Session {
            root,
            files: vec![crate::session::SessionFile { path: readme.clone(), ..Default::default() }],
            active: Some(0),
            recent: vec![0],
            ..Default::default()
        };
        let generation = app.workspace.generation;
        app.session_loaded(generation, session, crate::session::unstamped(vec![Ok(b"# T\n".to_vec())]));
        assert_eq!(app.editor.active_buffer().unwrap().path.as_deref(), Some(readme.as_path()));
        assert_eq!(app.markdown_mode(), MarkdownMode::Source);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn markdown_open_default_is_source() {
        let (mut app, dir) = test_app("md-open-default");
        let readme = load(&mut app, "README.md", "# T\n\nx\n");
        assert_eq!(app.editor.active_buffer().unwrap().path.as_deref(), Some(readme.as_path()));
        assert_eq!(app.markdown_mode(), MarkdownMode::Source);
        let main = load(&mut app, "main.rs", "fn main() {}\n");
        assert_eq!(app.editor.active_buffer().unwrap().path.as_deref(), Some(main.as_path()));
        assert_eq!(app.markdown_mode(), MarkdownMode::Source);
        assert!(app.editor.buffers.iter().all(|b| b.preview.is_none()));
        assert!(!toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn save_from_the_preview_side_writes_the_source() {
        let (mut app, dir) = test_app("md-face-save");
        let path = load(&mut app, "README.md", "# T\n");
        app.editor.active_buffer_mut().unwrap().select_all();
        app.perform(Action::Editor(EditorAction::InsertText("edited\n".into())));
        let (source, preview) = face_preview(&mut app);
        assert_eq!(active_id(&app), preview);
        app.perform(Action::Editor(EditorAction::Save));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited\n");
        assert!(!app.editor.buffers[app.editor.index_of_id(source).unwrap()].dirty());
        assert!(app.dialog.is_none());
        app.perform(Action::Editor(EditorAction::SaveAs));
        let Some(crate::ui::dialog::DialogId::SaveAs { id, .. }) = app.dialog.as_ref().map(|d| d.id.clone()) else {
            panic!("no Save As dialog")
        };
        assert_eq!(id, source);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn session_and_hot_exit_keep_the_source_only() {
        let (mut app, dir) = test_app("md-face-session");
        load(&mut app, "README.md", "# T\n");
        app.perform(Action::Editor(EditorAction::InsertText("x".into())));
        face_preview(&mut app);
        let set = app.editor_set();
        assert_eq!(set.files.len(), 1);
        assert!(set.files[0].path.ends_with("README.md"));
        assert_eq!(set.active, Some(0));
        assert_eq!(app.hot_exit_write(), Ok(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn opens_a_read_only_rendered_preview() {
        let (mut app, dir) = test_app("md-open");
        let src = "# Title\n\n- one\n";
        load(&mut app, "README.md", src);
        let (source, count) = (active_id(&app), app.editor.buffers.len());
        preview(&mut app);
        app.editor.check_invariants();
        assert_eq!(app.editor.tab_names(), ["README.md"]);
        let f = face(&app).unwrap();
        assert_eq!(f.mode, MarkdownMode::Split);
        let b = buf(&app, f.preview);
        assert_eq!(b.name, "Preview README.md");
        assert!(b.path.is_none() && b.read_only && b.view.wrap.on);
        assert_eq!(b.preview.as_ref().unwrap().source, source);
        assert_eq!(b.text(), render_text(&app, src));
        assert_eq!(app.editor.buffers.len(), count + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn alt_shift_v_cycles() {
        let (mut app, dir) = test_app("md-cycle");
        load(&mut app, "README.md", "# Title\n");
        let (count, toasted) = (app.editor.buffers.len(), toasts(&app));
        preview(&mut app);
        app.editor.check_invariants();
        assert_eq!(face(&app).unwrap().mode, MarkdownMode::Split);
        preview(&mut app);
        app.editor.check_invariants();
        assert!(face(&app).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        preview(&mut app);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        preview(&mut app);
        app.editor.check_invariants();
        let f = face(&app).unwrap();
        assert_eq!((f.mode, f.preview), (MarkdownMode::Split, p));
        assert_eq!(toasts(&app), toasted);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn toggle(app: &mut App) {
        app.perform(Action::Editor(EditorAction::MarkdownToggleView));
    }

    #[tokio::test]
    async fn toggle_view_cycles() {
        let (mut app, dir) = test_app("md-toggle");
        load(&mut app, "README.md", &fenced());
        let count = app.editor.buffers.len();
        let toasted = toasts(&app);
        toggle(&mut app);
        app.editor.check_invariants();
        assert_eq!(face(&app).unwrap().mode, MarkdownMode::Preview);
        assert!(app.editor.tab_names()[0].ends_with(" · Preview"), "{:?}", app.editor.tab_names());
        toggle(&mut app);
        app.editor.check_invariants();
        assert!(face(&app).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        app.set_markdown_mode(MarkdownMode::Split);
        let p = face(&app).unwrap().preview;
        toggle(&mut app);
        app.editor.check_invariants();
        let f = face(&app).unwrap();
        assert_eq!((f.mode, f.preview), (MarkdownMode::Preview, p));
        toggle(&mut app);
        app.editor.check_invariants();
        assert!(face(&app).is_none());
        assert_eq!(toasts(&app), toasted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn alt_shift_o_toggles_and_needs_markdown() {
        use crate::config::keymap::{default_keymap, parse_chord};
        let km = default_keymap();
        let bound = km.table("editor").unwrap().bindings.get(&parse_chord("alt-shift-o").unwrap());
        assert_eq!(bound, Some(&Action::Editor(EditorAction::MarkdownToggleView)));
        let (mut app, dir) = test_app("md-toggle-hint");
        load(&mut app, "main.rs", "fn main() {}\n");
        let count = app.editor.buffers.len();
        toggle(&mut app);
        assert!(face(&app).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        assert!(toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_non_markdown_buffer_gives_the_hint() {
        let (mut app, dir) = test_app("md-hint");
        load(&mut app, "main.rs", "fn main() {}\n");
        let count = app.editor.buffers.len();
        preview(&mut app);
        assert_eq!(app.editor.buffers.len(), count);
        assert!(toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_source_edit_rerenders_on_the_tick_and_keeps_the_scroll() {
        let (mut app, dir) = test_app("md-follow");
        let src: String = (0..60).map(|i| format!("# h{i}\n")).collect();
        load(&mut app, "README.md", &src);
        preview(&mut app);
        app.editor.check_invariants();
        let pid = face(&app).unwrap().preview;
        {
            let b = buf_mut(&mut app, pid);
            b.view.scroll_line = 20;
            let at = b.rope().line_to_char(25);
            b.view.sels = Selections::single(Selection::point(at));
        }
        let at = app.editor.active_buffer().unwrap().rope().line_to_char(40);
        app.editor.active_buffer_mut().unwrap().view.sels = Selections::single(Selection::point(at));
        app.perform(Action::Editor(EditorAction::InsertText("new ".into())));
        let source = app.editor.active_buffer().unwrap();
        let (new_src, version) = (source.text(), source.version());
        app.markdown_preview_tick();
        app.editor.check_invariants();
        let i = app.editor.index_of_id(pid).unwrap();
        let b = &mut app.editor.buffers[i];
        assert_eq!(b.text(), crate::ui::markdown::render(&new_src, &crate::config::theme::Theme::default()).text);
        assert_eq!(b.preview.as_ref().unwrap().version, version);
        assert_eq!(b.view.scroll_line, 20);
        assert_eq!(b.cursor_line_col().0, 25);
        assert!(!b.dirty());
        assert!(!b.undo(), "undo must not reach the render");
        let v = b.version();
        assert!(!app.editor.refresh_markdown_previews(&app.theme), "nothing is due on the second tick");
        assert_eq!(app.editor.buffers[i].version(), v);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refresh_carries_the_new_marks() {
        let theme = crate::config::theme::Theme::default();
        let (mut app, dir) = test_app("md-marks");
        let old_src = "# a\ntext\n";
        load(&mut app, "README.md", old_src);
        preview(&mut app);
        app.editor.check_invariants();
        let pid = face(&app).unwrap().preview;
        assert_eq!(buf(&app, pid).preview.as_ref().unwrap().marks, crate::ui::markdown::render(old_src, &theme).marks);
        app.editor.active_buffer_mut().unwrap().view.sels = Selections::single(Selection::point(0));
        app.perform(Action::Editor(EditorAction::InsertText("# b\n".into())));
        let new_src = app.editor.active_buffer().unwrap().text();
        app.markdown_preview_tick();
        app.editor.check_invariants();
        let marks = &buf(&app, pid).preview.as_ref().unwrap().marks;
        assert_eq!(*marks, crate::ui::markdown::render(&new_src, &theme).marks);
        assert_eq!(marks.anchors, [("b".to_string(), 0), ("a".to_string(), 1)]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn typing_in_the_preview_changes_nothing() {
        let (mut app, dir) = test_app("md-readonly");
        load(&mut app, "README.md", "# Title\n\ntext\n");
        app.set_markdown_mode(MarkdownMode::Preview);
        let (source, preview) = (src_id(&app), face(&app).unwrap().preview);
        let state = |app: &App| {
            let (s, p) = (buf(app, source), buf(app, preview));
            (s.text(), s.version(), s.dirty(), p.text(), p.version(), p.dirty())
        };
        let before = state(&app);
        for a in [EditorAction::InsertText("x".into()), EditorAction::Backspace, EditorAction::Undo, EditorAction::Redo] {
            app.perform(Action::Editor(a));
        }
        app.editor.check_invariants();
        assert_eq!(state(&app), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn closing_the_source_closes_its_preview() {
        let (mut app, dir) = test_app("md-closed");
        load(&mut app, "README.md", "# Title\n");
        let src = active_id(&app);
        preview(&mut app);
        let at = app.editor.index_of_id(src).unwrap();
        app.editor.force_close(at);
        app.editor.check_invariants();
        assert!(app.editor.markdown_preview_of(src).is_none());
        assert!(!app.editor.refresh_markdown_previews(&app.theme));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_theme_change_rerenders() {
        let (mut app, dir) = test_app("md-theme");
        load(&mut app, "README.md", "# Title\n");
        let source = app.editor.active_buffer().unwrap().version();
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        let pid = face(&app).unwrap().preview;
        let mut theme = app.theme.clone();
        let marked = ratatui::style::Color::Rgb(1, 2, 3);
        theme.syntax.insert("text.title".into(), ratatui::style::Style::default().fg(marked));
        app.editor.restyle(&theme);
        assert_eq!(buf(&app, pid).preview.as_ref().unwrap().version, u64::MAX);
        app.theme = theme;
        app.markdown_preview_tick();
        let p = buf(&app, pid).preview.as_ref().unwrap();
        assert_eq!(p.version, source);
        assert!(!p.spans.is_empty());
        assert!(p.spans.iter().any(|(_, s)| s.fg == Some(marked)), "spans carry the new theme's heading style");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_preview_is_not_in_the_session() {
        let (mut app, dir) = test_app("md-session");
        let path = load(&mut app, "README.md", "# Title\n");
        preview(&mut app);
        app.editor.check_invariants();
        let files = app.session().files;
        assert_eq!(files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), vec![path]);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn draw(app: &mut App, w: u16, h: u16) {
        let theme = app.theme.clone();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            app.editor.render(f, ratatui::layout::Rect::new(0, 0, w, 1), ratatui::layout::Rect::new(0, 1, w, h - 1), true, &theme)
        })
        .unwrap();
    }

    /// A heading, then blocks whose fence lines the render drops, so the line map is not the identity.
    fn fenced() -> String {
        let mut s = String::from("# Title\n\n");
        for i in 0..30 {
            s.push_str(&format!("```\ncode {i}\n```\ntext {i}\n"));
        }
        s
    }

    fn buf(app: &App, id: crate::editor::buffer::BufferId) -> &crate::editor::buffer::Buffer {
        &app.editor.buffers[app.editor.index_of_id(id).unwrap()]
    }

    fn buf_mut(app: &mut App, id: crate::editor::buffer::BufferId) -> &mut crate::editor::buffer::Buffer {
        let i = app.editor.index_of_id(id).unwrap();
        &mut app.editor.buffers[i]
    }

    fn face(app: &App) -> Option<crate::editor::preview::MdFace> {
        let g = app.editor.focused_group();
        g.views[g.active.unwrap()].md.clone()
    }

    fn src_id(app: &App) -> crate::editor::buffer::BufferId {
        app.editor.focused_group().tab_id().unwrap()
    }

    #[tokio::test]
    async fn source_to_preview_maps_top_and_caret() {
        let (mut app, dir) = test_app("md-mode-top");
        let src = fenced();
        load(&mut app, "README.md", &src);
        let id = src_id(&app);
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 40;
        let e = crate::ui::markdown::render(&src, &app.theme).marks.preview_line(40);
        assert_ne!(e, 40);
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        assert_eq!(active_id(&app), p);
        assert_eq!(app.editor.tab_names(), ["README.md · Preview"]);
        let b = buf(&app, p);
        assert_eq!((b.view.scroll_line, b.cursor_line_col().0), (e, e));
        draw(&mut app, 80, 24);
        app.editor.check_invariants();
        let b = buf(&app, p);
        assert_eq!(b.cursor_line_col().0, e);
        assert!((e - 3..=e).contains(&b.view.scroll_line), "top {} for {e}", b.view.scroll_line);
        assert_eq!(src_id(&app), id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn preview_to_source_maps_back_and_closes_the_preview() {
        let (mut app, dir) = test_app("md-mode-back");
        load(&mut app, "README.md", &fenced());
        let src = src_id(&app);
        let (count, text) = (app.editor.buffers.len(), buf(&app, src).text());
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        buf_mut(&mut app, p).view.scroll_line = 10;
        let expect = buf(&app, p).preview.as_ref().unwrap().marks.source_line(10);
        assert_ne!(expect, 10);
        app.set_markdown_mode(MarkdownMode::Source);
        app.editor.check_invariants();
        let b = buf(&app, src);
        assert_eq!(b.view.scroll_line, expect);
        assert!(face(&app).is_none());
        assert!(app.editor.index_of_id(p).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        assert_eq!((b.text(), b.dirty()), (text, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_faced_tab_saved_as_text_still_returns_to_source() {
        let (mut app, dir) = test_app("md-mode-saveas");
        load(&mut app, "README.md", "# Title\n");
        let (src, count) = (src_id(&app), app.editor.buffers.len());
        app.set_markdown_mode(MarkdownMode::Split);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        // What Save As does: the path changes and the language is detected again.
        let b = buf_mut(&mut app, src);
        b.path = Some(dir.join("x.txt"));
        b.syntax = None;
        b.detected_language = None;
        assert!(!crate::editor::preview::is_markdown(b));
        app.set_markdown_mode(MarkdownMode::Source);
        app.editor.check_invariants();
        assert!(face(&app).is_none());
        assert!(app.editor.index_of_id(p).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn alt_shift_v_on_a_preview_saved_as_text_returns_to_source() {
        let (mut app, dir) = test_app("md-v-saveas");
        load(&mut app, "README.md", "# Title\n");
        let (src, count) = (src_id(&app), app.editor.buffers.len());
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        let b = buf_mut(&mut app, src);
        b.path = Some(dir.join("x.txt"));
        b.syntax = None;
        b.detected_language = None;
        assert!(!crate::editor::preview::is_markdown(b));
        app.perform(Action::Editor(EditorAction::MarkdownPreview));
        app.editor.check_invariants();
        assert!(face(&app).is_none());
        assert!(app.editor.index_of_id(p).is_none());
        assert_eq!(app.editor.buffers.len(), count);
        assert!(!toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn leaving_preview_maps_through_a_fresh_render_after_a_line_insert() {
        let (mut app, dir) = test_app("md-fresh-marks");
        load(&mut app, "README.md", &fenced());
        let src = src_id(&app);
        app.set_markdown_mode(MarkdownMode::Split);
        draw(&mut app, 80, 10);
        let at = buf(&app, src).rope().line_to_char(0);
        app.editor.active_buffer_mut().unwrap().view.sels = Selections::single(Selection::point(at));
        app.perform(Action::Editor(EditorAction::InsertText("new\n\nmore\n\n".into())));
        app.set_markdown_mode(MarkdownMode::Preview);
        let p = face(&app).unwrap().preview;
        assert_ne!(buf(&app, p).preview.as_ref().unwrap().version, buf(&app, src).version());
        buf_mut(&mut app, p).view.scroll_line = 40;
        let stale = buf(&app, p).preview.as_ref().unwrap().marks.source_line(40);
        let fresh = crate::ui::markdown::render(&buf(&app, src).text(), &app.theme).marks.source_line(40);
        assert_ne!(stale, fresh);
        app.set_markdown_mode(MarkdownMode::Source);
        app.editor.check_invariants();
        draw(&mut app, 80, 10);
        assert_eq!(buf(&app, src).view.scroll_line, fresh);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn preview_to_source_keeps_the_mapped_top_after_an_edit() {
        let (mut app, dir) = test_app("md-mode-edited-top");
        load(&mut app, "README.md", &fenced());
        let src = src_id(&app);
        draw(&mut app, 80, 10);
        let at = app.editor.active_buffer().unwrap().rope().line_to_char(0);
        app.editor.active_buffer_mut().unwrap().view.sels = Selections::single(Selection::point(at));
        app.perform(Action::Editor(EditorAction::InsertText("x".into())));
        app.set_markdown_mode(MarkdownMode::Preview);
        draw(&mut app, 80, 10);
        let p = face(&app).unwrap().preview;
        buf_mut(&mut app, p).view.scroll_line = 40;
        let expect = buf(&app, p).preview.as_ref().unwrap().marks.source_line(40);
        assert!(expect > 20);
        app.set_markdown_mode(MarkdownMode::Source);
        app.editor.check_invariants();
        draw(&mut app, 80, 10);
        assert_eq!(buf(&app, src).view.scroll_line, expect);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn split_and_preview_share_one_preview() {
        use crate::editor::preview::Side;
        let (mut app, dir) = test_app("md-mode-share");
        let text = fenced();
        load(&mut app, "README.md", &text);
        let src = src_id(&app);
        let count = app.editor.buffers.len();
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 7;
        app.set_markdown_mode(MarkdownMode::Split);
        app.editor.check_invariants();
        let f = face(&app).unwrap();
        let p = f.preview;
        assert_eq!((f.mode, f.side, f.synced), (MarkdownMode::Split, Side::Source, None));
        assert_eq!(active_id(&app), src);
        assert_eq!(buf(&app, p).text(), render_text(&app, &text));
        assert_eq!(buf(&app, src).view.scroll_line, 7);
        assert_eq!(app.editor.buffers.len(), count + 1);
        buf_mut(&mut app, p).view.scroll_line = 5;
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        assert_eq!(buf(&app, p).view.scroll_line, 5);
        let f = face(&app).unwrap();
        assert_eq!((f.preview, f.mode, f.side), (p, MarkdownMode::Preview, Side::Preview));
        assert_eq!(app.editor.buffers.len(), count + 1);
        buf_mut(&mut app, p).view.scroll_line = 12;
        let expect = buf(&app, p).preview.as_ref().unwrap().marks.source_line(12);
        app.set_markdown_mode(MarkdownMode::Split);
        app.editor.check_invariants();
        let f = face(&app).unwrap();
        assert_eq!((f.preview, f.mode, f.side), (p, MarkdownMode::Split, Side::Source));
        assert_eq!(buf(&app, src).view.scroll_line, expect);
        assert_eq!(buf(&app, p).view.scroll_line, 12);
        assert_eq!(app.editor.buffers.len(), count + 1);
        let toasted = toasts(&app);
        app.set_markdown_mode(MarkdownMode::Split);
        assert_eq!((face(&app), toasts(&app)), (Some(f), toasted));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_guards_refuse() {
        let (mut app, dir) = test_app("md-mode-guards");
        load(&mut app, "main.rs", "fn main() {}\n");
        let count = app.editor.buffers.len();
        for mode in [MarkdownMode::Split, MarkdownMode::Preview] {
            app.toasts = Default::default();
            app.set_markdown_mode(mode);
            app.editor.check_invariants();
            assert!(toasts(&app).iter().any(|t| t == NEEDS_MARKDOWN), "{:?}", toasts(&app));
            assert_eq!(app.editor.buffers.len(), count);
            assert!(face(&app).is_none());
        }
        let a = load(&mut app, "a.md", "one\n");
        let texts = crate::git::merge::MergeTexts { base: "x\n".into(), ours: "y\n".into(), theirs: "z\n".into() };
        app.editor.open_merge(a, "a.md".into(), texts, ["main".into(), "dev".into()], "x\n".into(), &app.theme);
        let count = app.editor.buffers.len();
        app.set_markdown_mode(MarkdownMode::Split);
        app.editor.check_invariants();
        assert_eq!(app.notifications.last().map(|n| n.text.as_str()), Some(crate::editor::merge::BUSY));
        assert_eq!(app.editor.buffers.len(), count);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn key_check_modes_keep_the_source() {
        let (mut app, dir) = test_app("md-key-check");
        let path = load(&mut app, "README.md", &fenced());
        let key = |app: &mut App, a: EditorAction| app.perform(Action::Editor(a));
        let src = src_id(&app);
        // 1. an edit first
        key(&mut app, EditorAction::InsertText("edited ".into()));
        app.editor.check_invariants();
        assert!(buf(&app, src).dirty());
        // 2. Alt+Shift+V: Split
        key(&mut app, EditorAction::MarkdownPreview);
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        assert_eq!(app.editor.tab_names(), ["README.md"]);
        assert!(app.editor.focused_group().split_rects().is_some());
        let p = face(&app).unwrap().preview;
        let (before, preview_text) = (buf(&app, src).text(), buf(&app, p).text());
        key(&mut app, EditorAction::InsertText("k".into()));
        app.editor.check_invariants();
        let after = buf(&app, src).text();
        assert_ne!(after, before);
        assert_eq!(buf(&app, p).text(), preview_text);
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        // 3. Preview mode ignores typing
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        let version = buf(&app, src).version();
        key(&mut app, EditorAction::InsertText("z".into()));
        key(&mut app, EditorAction::Backspace);
        app.editor.check_invariants();
        assert_eq!((buf(&app, src).text(), buf(&app, src).version()), (after.clone(), version));
        assert!(app.editor.tab_names()[0].ends_with(" · Preview"));
        // 4. back to Source: top mapped, text and dirty kept
        buf_mut(&mut app, p).view.scroll_line = 10;
        let expect = buf(&app, p).preview.as_ref().unwrap().marks.source_line(10);
        assert_ne!(expect, 10);
        app.set_markdown_mode(MarkdownMode::Source);
        app.editor.check_invariants();
        let b = buf(&app, src);
        assert_eq!((b.text(), b.dirty(), b.view.scroll_line), (after.clone(), true, expect));
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        assert_eq!(buf(&app, src).view.scroll_line, expect);
        // 5. Save from Preview mode writes the source
        app.set_markdown_mode(MarkdownMode::Preview);
        app.editor.check_invariants();
        key(&mut app, EditorAction::Save);
        app.editor.check_invariants();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
        assert!(app.dialog.is_none());
        assert!(!buf(&app, src).dirty());
        // 6. SplitRight in Preview mode forks the source, not the preview
        let count = app.editor.buffers.len();
        let old = app.editor.focused_group().id;
        key(&mut app, EditorAction::SplitRight);
        app.editor.check_invariants();
        let g = app.editor.focused_group();
        assert_ne!(g.id, old);
        assert_eq!((g.tab_id(), g.active_id()), (Some(src), Some(src)));
        assert!(g.views[g.active.unwrap()].md.is_none());
        assert_eq!(app.editor.buffers.len(), count);
        assert_eq!(face(&app), None);
        key(&mut app, EditorAction::PrevGroup);
        app.editor.check_invariants();
        assert_eq!(app.editor.focused_group().id, old);
        assert_eq!(face(&app).map(|f| f.mode), Some(MarkdownMode::Preview));
        // 7. closing the faced tab closes its preview, the source stays in the other group
        key(&mut app, EditorAction::CloseTab);
        app.editor.check_invariants();
        assert!(app.editor.markdown_preview_of(src).is_none());
        assert!(app.editor.index_of_id(src).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn caret_at(app: &mut App, line: usize) {
        let b = app.editor.active_buffer_mut().unwrap();
        let at = b.rope().line_to_char(line);
        b.view.sels = Selections::single(Selection::point(at));
    }

    #[tokio::test]
    async fn split_sync_maps_the_preview_on_the_first_frame() {
        let (mut app, dir) = test_app("md-sync-first");
        let src = fenced();
        load(&mut app, "README.md", &src);
        caret_at(&mut app, 50);
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 40;
        app.set_markdown_mode(MarkdownMode::Split);
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        let p = face(&app).unwrap().preview;
        let marks = &buf(&app, p).preview.as_ref().unwrap().marks;
        let want = marks.preview_line(40);
        assert_ne!(want, 40, "the map is not the identity");
        assert_eq!(buf(&app, p).view.scroll_line, want);
        assert_eq!(buf(&app, src_id(&app)).view.scroll_line, 40);
        assert_eq!(face(&app).unwrap().synced, Some((40, want)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn split_sync_skips_a_stale_preview() {
        let (mut app, dir) = test_app("md-sync-stale");
        load(&mut app, "README.md", &fenced());
        caret_at(&mut app, 50);
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 40;
        app.set_markdown_mode(MarkdownMode::Split);
        draw(&mut app, 100, 30);
        let p = face(&app).unwrap().preview;
        let before = buf(&app, p).view.scroll_line;
        let stale = buf(&app, p).preview.as_ref().unwrap().marks.clone();
        caret_at(&mut app, 2);
        app.perform(Action::Editor(EditorAction::InsertText("x\n".into())));
        caret_at(&mut app, 55);
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 51;
        let fresh = crate::ui::markdown::render(&app.editor.active_buffer().unwrap().text(), &app.theme).marks;
        assert_ne!(stale.preview_line(51), fresh.preview_line(51));
        draw(&mut app, 100, 30);
        assert_eq!(buf(&app, p).view.scroll_line, before, "a stale preview is left alone");
        app.markdown_preview_tick();
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        assert_eq!(buf(&app, p).view.scroll_line, fresh.preview_line(51));
        assert_eq!(buf(&app, src_id(&app)).view.scroll_line, 51);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn draw_ui(app: &mut App) {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::ui::render(app, f)).unwrap();
    }

    fn mouse(app: &mut App, kind: crossterm::event::MouseEventKind, at: ratatui::layout::Rect) {
        app.handle_mouse(crossterm::event::MouseEvent { kind, column: at.x + 1, row: at.y + at.height / 2, modifiers: KeyModifiers::NONE });
    }

    fn tops(app: &App) -> (usize, usize) {
        let f = face(app).unwrap();
        (buf(app, src_id(app)).view.scroll_line, buf(app, f.preview).view.scroll_line)
    }

    #[tokio::test]
    async fn key_check_split_scroll_sync() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let (mut app, dir) = test_app("md-sync-key");
        load(&mut app, "README.md", &fenced());
        caret_at(&mut app, 50);
        app.editor.active_buffer_mut().unwrap().view.scroll_line = 40;
        app.set_markdown_mode(MarkdownMode::Split);
        draw_ui(&mut app);
        let src = src_id(&app);
        let p = face(&app).unwrap().preview;
        let marks = buf(&app, p).preview.as_ref().unwrap().marks.clone();
        assert_ne!(marks.preview_line(40), 40, "the map is not the identity");
        assert_eq!(tops(&app), (40, marks.preview_line(40)));

        // Wheel the preview (the aside): it keeps its top and the source follows.
        let aside = app.editor.focused_group().aside_pane().unwrap();
        assert_eq!(aside.0, p);
        mouse(&mut app, MouseEventKind::ScrollDown, aside.1);
        let q = buf(&app, p).view.scroll_line;
        assert_ne!(q, marks.preview_line(40));
        draw_ui(&mut app);
        assert_eq!(tops(&app), (marks.source_line(q), q));
        let settled = tops(&app);

        // No input: nothing moves.
        draw_ui(&mut app);
        draw_ui(&mut app);
        assert_eq!(tops(&app), settled);

        // The other direction: focus the preview, so the source becomes the aside.
        let aside = app.editor.focused_group().aside_pane().unwrap();
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), aside.1);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), aside.1);
        assert_eq!(face(&app).unwrap().side, crate::editor::preview::Side::Preview);
        draw_ui(&mut app);
        let aside = app.editor.focused_group().aside_pane().unwrap();
        assert_eq!(aside.0, src);
        mouse(&mut app, MouseEventKind::ScrollDown, aside.1);
        let t = buf(&app, src).view.scroll_line;
        assert_ne!(t, settled.0);
        draw_ui(&mut app);
        assert_eq!(tops(&app), (t, marks.preview_line(t)));

        // Back to the source side, then an edit on screen keeps both tops.
        let aside = app.editor.focused_group().aside_pane().unwrap();
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), aside.1);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), aside.1);
        draw_ui(&mut app);
        assert_eq!(face(&app).unwrap().side, crate::editor::preview::Side::Source);
        let before = tops(&app);
        caret_at(&mut app, before.0 + 3);
        app.perform(Action::Editor(EditorAction::InsertText("new ".into())));
        draw_ui(&mut app);
        app.markdown_preview_tick();
        draw_ui(&mut app);
        app.editor.check_invariants();
        assert_eq!(tops(&app), before);
        assert_eq!(buf(&app, p).preview.as_ref().unwrap().version, buf(&app, src).version());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Click the preview pane of the Split tab, as a user does.
    fn focus_preview(app: &mut App) {
        use crossterm::event::{MouseButton, MouseEventKind};
        draw_ui(app);
        let aside = app.editor.focused_group().aside_pane().unwrap();
        mouse(app, MouseEventKind::Down(MouseButton::Left), aside.1);
        mouse(app, MouseEventKind::Up(MouseButton::Left), aside.1);
        assert_eq!(face(app).unwrap().side, crate::editor::preview::Side::Preview);
    }

    #[tokio::test]
    async fn split_sync_follows_a_focused_preview_that_scrolls_to_its_caret() {
        let (mut app, dir) = test_app("md-sync-focused");
        load(&mut app, "README.md", &fenced());
        app.set_markdown_mode(MarkdownMode::Split);
        draw(&mut app, 100, 30);
        let src = src_id(&app);
        let p = face(&app).unwrap().preview;
        focus_preview(&mut app);
        draw(&mut app, 100, 30);
        assert_eq!(buf(&app, p).view.scroll_line, 0);
        // A key moves the preview caret far below the view; its draw scrolls it.
        app.perform(Action::Editor(EditorAction::Move(crate::actions::Motion::DocEnd, false)));
        draw(&mut app, 100, 30);
        draw(&mut app, 100, 30);
        app.editor.check_invariants();
        let pt = buf(&app, p).view.scroll_line;
        assert!(pt > 0, "the focused preview scrolled to its caret");
        let want = buf(&app, p).preview.as_ref().unwrap().marks.source_line(pt);
        assert_ne!(want, 0);
        assert_eq!(buf(&app, src).view.scroll_line, want);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn split_sync_keeps_the_mapped_top_when_the_pane_shrinks() {
        let (mut app, dir) = test_app("md-sync-shrink");
        load(&mut app, "README.md", &fenced());
        app.set_markdown_mode(MarkdownMode::Split);
        draw(&mut app, 100, 30);
        let src = src_id(&app);
        let p = face(&app).unwrap().preview;
        // The source top moves; the preview caret sits near the bottom of the
        // view that top maps to, so it is on screen at 30 rows and off at 14.
        buf_mut(&mut app, src).view.scroll_line = 40;
        let want = buf(&app, p).preview.as_ref().unwrap().marks.preview_line(40);
        assert!(want > 0, "the mapped top is below the first line");
        let at = buf(&app, p).rope().line_to_char(want + 20);
        buf_mut(&mut app, p).view.sels = Selections::single(Selection::point(at));
        draw(&mut app, 100, 14);
        app.editor.check_invariants();
        assert_eq!(buf(&app, p).view.scroll_line, want);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_link_opens_relative_to_the_source() {
        let (mut app, dir) = test_app("md-link-open");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("notes/docs")).unwrap();
        std::fs::write(root.join("notes/docs/a b.md"), "x").unwrap();
        std::fs::write(root.join("notes/a#b.md"), "x").unwrap();
        load(&mut app, "notes/README.md", "# R\n");
        let source = active_id(&app);
        std::fs::create_dir_all(root.join("other")).unwrap();
        load(&mut app, "other/x.md", "# X\n");
        assert_ne!(active_id(&app), source);
        assert!(matches!(app.resolve_link(source, "docs/a%20b.md#x"), LinkAction::Open(p) if p == root.join("notes/docs/a b.md")));
        assert!(matches!(app.resolve_link(source, "a%23b.md"), LinkAction::Open(p) if p == root.join("notes/a#b.md")));
        app.apply_effects(vec![Effect::MarkdownLink { source, target: "docs/a%20b.md".into() }]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let msg = tokio::time::timeout_at(deadline, app.bus_rx.recv()).await.expect("no file load").expect("bus closed");
            let loaded = matches!(msg, AppMsg::FileLoaded { .. });
            app.handle_msg(msg);
            if loaded {
                break;
            }
        }
        assert_eq!(app.editor.active_buffer().unwrap().path.as_deref(), Some(root.join("notes/docs/a b.md").as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn other_link_targets_toast() {
        let (mut app, dir) = test_app("md-link-toast");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("notes/docs")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("notes/docs/a b.md"), "x").unwrap();
        std::fs::write(root.join("docs/a b.md"), "x").unwrap();
        load(&mut app, "notes/README.md", "# R\n");
        let source = active_id(&app);
        let before = app.editor.buffers.len();
        for (target, text) in [
            ("missing.md#y", "Link target not found: missing.md"),
            ("docs", "Link target not found: docs"),
            ("javascript:alert(1)", "Unsupported link: javascript:alert(1)"),
        ] {
            app.follow_markdown_link(source, target);
            assert_eq!(toasts(&app).last().map(String::as_str), Some(text));
        }
        assert_eq!(app.editor.buffers.len(), before);
        let i = app.editor.open_untitled("u");
        let untitled = app.editor.buffers[i].id;
        for id in [untitled, u64::MAX] {
            assert!(matches!(app.resolve_link(id, "docs/a%20b.md"), LinkAction::Open(p) if p == root.join("docs/a b.md")));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn web_links_resolve_to_the_opener() {
        let (mut app, dir) = test_app("md-link-web");
        load(&mut app, "README.md", "# R\n");
        let source = active_id(&app);
        let LinkAction::External(cmd) = app.resolve_link(source, "https://e.com/a") else { panic!("not External") };
        assert_eq!(cmd.get_program(), if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["https://e.com/a"]);
        assert!(matches!(app.resolve_link(source, "ftp://e.com"), LinkAction::Toast(t) if t == "Unsupported link: ftp://e.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn key_check_only_allowlisted_urls_reach_the_opener() {
        use crate::util::open_url::opener;
        fn expected_program() -> &'static str {
            if cfg!(target_os = "macos") { "open" } else { "xdg-open" }
        }
        fn one_arg(cmd: &std::process::Command, url: &str) {
            assert_eq!(cmd.get_program(), expected_program());
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), [url]);
        }
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://e.com/\nrm -rf ~",
            "https://e.com/\u{7f}",
            "ftp://e.com",
            "",
            "//e.com",
            "-https://e.com",
            "sh:x",
        ] {
            assert!(opener(url).is_none(), "{url:?}");
        }
        for url in ["https://e.com/a b?q=1;rm -rf ~", "Http://E.com", "MAILTO:a@b.c"] {
            one_arg(&opener(url).unwrap_or_else(|| panic!("{url:?}")), url);
        }

        let (mut app, dir) = test_app("md-key-check");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("notes/docs")).unwrap();
        std::fs::write(root.join("notes/docs/a b.md"), "x").unwrap();
        load(&mut app, "notes/README.md", "# R\n");
        let source = active_id(&app);
        assert!(matches!(app.resolve_link(source, "docs/a%20b.md"), LinkAction::Open(p) if p == root.join("notes/docs/a b.md")));
        for target in ["javascript:alert(1)", "file:///etc/passwd"] {
            assert!(matches!(app.resolve_link(source, target), LinkAction::Toast(t) if t.starts_with("Unsupported link: ")), "{target}");
        }
        let LinkAction::External(cmd) = app.resolve_link(source, "MAILTO:a@b.c") else { panic!("not External") };
        one_arg(&cmd, "MAILTO:a@b.c");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn key_check_no_mailto_attachment_reaches_the_opener() {
        fn expected_program() -> &'static str {
            if cfg!(target_os = "macos") { "open" } else { "xdg-open" }
        }
        fn one_arg(cmd: &std::process::Command, url: &str) {
            assert_eq!(cmd.get_program(), expected_program());
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), [url]);
        }
        let (mut app, dir) = test_app("md-key-check-attach");
        load(&mut app, "README.md", "# R\n");
        let source = active_id(&app);
        for url in [
            "mailto:a@b.c?attach=/etc/passwd",
            "MAILTO:a@b.c?x=1&Attachment=f",
            "mailto:a@b.c?%61ttach=f",
            "mailto:a@b.c#?attach=/home/u/.ssh/id_rsa",
            "mailto:a@b.c?subject=x#&attach=f",
            "mailto:a@b.c? attach=f",
            "mailto:a@b.c?%20attach=f",
            "mailto:a@b.c?subject=x%26attach=f",
            "mailto:a@b.c?%2561ttach=f",
        ] {
            let LinkAction::Toast(t) = app.resolve_link(source, url) else { panic!("not Toast: {url}") };
            assert_eq!(t, format!("Unsupported link: {url}"));
        }
        for url in ["mailto:a@b.c?subject=hi&body=x", "https://e.com/?attach=f", "http://e.com/a"] {
            let LinkAction::External(cmd) = app.resolve_link(source, url) else { panic!("not External: {url}") };
            one_arg(&cmd, url);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_opener_spawn_toasts_an_error() {
        let (mut app, dir) = test_app("md-link-spawn");
        app.spawn_opener(std::process::Command::new("/nonexistent/jetl-no-opener"), "https://e.com".into());
        loop {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(5), app.bus_rx.recv())
                .await
                .expect("no error toast")
                .expect("bus closed");
            if let AppMsg::Notify(Level::Error, text) = msg {
                assert!(text.starts_with("Cannot open https://e.com: "), "{text}");
                break;
            }
        }
        app.spawn_opener(std::process::Command::new("true"), "https://e.com".into());
        let end = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while let Ok(Some(msg)) = tokio::time::timeout_at(end, app.bus_rx.recv()).await {
            assert!(!matches!(msg, AppMsg::Notify(Level::Error, _)));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
