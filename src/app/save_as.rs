//! Save As: the path prompt (`Effect::SaveAs`, `DialogId::SaveAs`), the
//! checks on the typed path, the write, and what was waiting for it.
//!
//! What follows a save (`AfterSave`) travels inside the dialog's id, so Esc
//! at any prompt drops it and nothing is left behind in `App`. Untitled
//! buffers are asked about one at a time: quitting, closing tabs, switching
//! roots and Save All first save the buffers that have a file, then prompt
//! for the next untitled one after each successful Save As.
//!
//! With `[format] on_save`, a Save As of unsaved edits writes first, then
//! formats for the new path and writes again, unless what follows needs
//! the file written at once (`AfterSave::formats`).
//!
//! Tab completes the typed path (`App::complete_dialog_path`, `files::complete`).

use std::path::PathBuf;

use super::{App, Ctx};
use crate::editor::buffer::BufferId;
use crate::event::{AfterSave, Level};
use crate::git::BlobWhich;
use crate::ui::dialog::{Dialog, DialogId};

impl App {
    /// Ask where to save buffer `id`, prefilled with its path relative to
    /// the root (absolute outside it), or for an untitled buffer its name
    /// without " (recovered)".
    pub(super) fn ask_save_as(&mut self, id: BufferId, then: AfterSave) {
        let Some(b) = self.editor.index_of_id(id).map(|i| &self.editor.buffers[i]) else { return };
        let prefill = match &b.path {
            Some(p) => crate::ui::palette::display_path(p, &self.workspace.root),
            None => match b.name.strip_suffix(" (recovered)").unwrap_or(&b.name) {
                "" => "untitled.txt".to_string(),
                name => name.to_string(),
            },
        };
        let msg = format!("Where to save {}?\nPath relative to the project root (Tab completes):", b.name);
        self.dialog = Some(
            Dialog::input(DialogId::SaveAs { id, then }, "Save As", &msg, &prefill, "Save")
                .with_path_completion(self.workspace.root.clone()),
        );
    }

    /// The typed path made absolute: `~` expanded, joined to the root,
    /// `.` and `..` applied, the parent directory canonicalized when it
    /// exists (so an open buffer of the same file is found).
    pub(super) fn resolve_save_as(&self, text: &str) -> Result<PathBuf, String> {
        let t = text.trim();
        if t.is_empty() {
            return Err("no path given".into());
        }
        let path = crate::util::fs::normalize(&self.workspace.root.join(crate::util::fs::expand_tilde(t)));
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(format!("{} is not a file path", path.display()));
        };
        let path = std::fs::canonicalize(dir).map_or_else(|_| path.clone(), |d| d.join(name));
        if t.ends_with('/') || path.is_dir() {
            return Err(format!("{} is a directory", path.display()));
        }
        Ok(path)
    }

    /// The Save As prompt's answer for buffer `id`.
    pub(super) fn finish_save_as(&mut self, id: BufferId, text: String, then: AfterSave) {
        let Some(i) = self.editor.index_of_id(id) else { return };
        let path = match self.resolve_save_as(&text) {
            Ok(p) => p,
            Err(e) => return self.notify(Level::Warn, format!("Save As: {e}")),
        };
        let shown = crate::ui::palette::display_path(&path, &self.workspace.root);
        if self.editor.buffers[i].path.as_deref() == Some(path.as_path()) {
            // Its own file: a plain save, formatted only when nothing needs
            // it written at once.
            let mut cx = ctx!(self);
            let saved = if then.formats() {
                let format = self.editor.format.on_save;
                self.editor.save_with(i, &mut cx, format)
            } else {
                self.editor.save(i, &mut cx)
            };
            let fx = cx.effects;
            self.apply_effects(fx);
            if saved {
                self.resume(then);
            }
            return;
        }
        // One buffer per path.
        if self.editor.index_of(&path).is_some() {
            return self.notify(Level::Warn, format!("{shown} is open in another tab; close it first"));
        }
        if path.exists() {
            let msg = format!("{shown} already exists.\nOverwrite it?");
            self.dialog = Some(Dialog::confirm(DialogId::SaveAsOverwrite { id, path, then }, "Save As", &msg, &["Overwrite", "Cancel"]));
            return;
        }
        self.save_as_write(id, path, then);
    }

    /// Write buffer `id` to `path` (missing directories are created), make
    /// it that file's buffer, then go on with `then`.
    pub(super) fn save_as_write(&mut self, id: BufferId, path: PathBuf, then: AfterSave) {
        let Some(i) = self.editor.index_of_id(id) else { return };
        let dir = path.parent();
        let made = dir.and_then(|d| d.ancestors().take_while(|a| !a.exists()).last().map(std::path::Path::to_path_buf));
        if let Some(dir) = dir
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            return self.notify(Level::Error, format!("Save As: cannot create {}: {e}", dir.display()));
        }
        // A formatter's late answer must not be written to the new path.
        // Before `Editor::save_as`, which may start the new path's format.
        let force_format = self.save_format_pending(id);
        self.abort_format(id);
        // The file about to be overwritten (after `SaveAsOverwrite`).
        if path.is_file() {
            self.capture_disk(&path, crate::history::Kind::BeforeSaveAs);
        }
        let mut cx = ctx!(self);
        // `FileSaved` syncs the language server (the old document closes
        // and the new one opens) before the format request behind it.
        let format = self.editor.format.on_save && then.formats();
        let saved = self.editor.save_as(i, path.clone(), &mut cx, format, force_format);
        let fx = cx.effects;
        self.apply_effects(fx);
        if !saved {
            if let Some(dir) = dir {
                remove_made(dir, made.as_deref());
            }
            return;
        }
        self.reload_parents(&path);
        self.git.load_blob(path, BlobWhich::Head, None);
        self.resume(then);
    }

    /// "Save" in a dialog about unsaved changes: save the buffers that have
    /// a file, then ask about the untitled ones. A failed save or a file
    /// changed on disk stops here, as it did before Save As.
    pub(super) fn save_then(&mut self, then: AfterSave) {
        match then {
            AfterSave::CloseTab(id) => {
                let Some(i) = self.editor.index_of_id(id) else { return };
                if self.editor.buffers[i].path.is_none() {
                    return self.ask_save_as(id, AfterSave::CloseTab(id));
                }
                let mut cx = ctx!(self);
                if self.editor.save(i, &mut cx) {
                    self.editor.force_close(i);
                }
                let fx = cx.effects;
                self.apply_effects(fx);
            }
            AfterSave::CloseTabs(ids) => {
                let mut cx = ctx!(self);
                self.editor.save_and_close_ids(&ids, &mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
                self.resume(AfterSave::CloseTabs(ids));
            }
            then => {
                let mut cx = ctx!(self);
                let saved = self.editor.save_all(&mut cx);
                let fx = cx.effects;
                self.apply_effects(fx);
                if saved {
                    self.resume(then);
                }
            }
        }
    }

    /// Go on after a successful save: the next untitled buffer's prompt,
    /// else what was asked for. A dialog that came up meanwhile (a file
    /// changed on disk) ends the chain.
    pub(super) fn resume(&mut self, then: AfterSave) {
        if self.dialog.is_some() {
            return;
        }
        match then {
            AfterSave::Nothing => {}
            AfterSave::CloseTab(id) => {
                if let Some(i) = self.editor.index_of_id(id) {
                    self.editor.force_close(i);
                }
            }
            AfterSave::CloseTabs(ids) => match self.editor.untitled_dirty(Some(&ids)) {
                Some(id) => self.ask_save_as(id, AfterSave::CloseTabs(ids)),
                None => {
                    // Clean ones only: saving again would ask again about
                    // a file changed on disk.
                    let ed = &self.editor;
                    let clean: Vec<BufferId> =
                        ids.iter().copied().filter(|id| ed.index_of_id(*id).is_some_and(|i| !ed.buffers[i].dirty())).collect();
                    self.editor.force_close_ids(&clean);
                }
            },
            then => match self.editor.untitled_dirty(None) {
                Some(id) => self.ask_save_as(id, then),
                None => match then {
                    AfterSave::Quit => self.should_quit = true,
                    AfterSave::CloseAll => self.editor.force_close_all(),
                    AfterSave::SwitchRoot(root) => self.do_switch_root(root),
                    _ => {}
                },
            },
        }
    }
}

/// Remove the folders `create_dir_all` made for a save that failed: `dir`
/// and its ancestors up to and including `top`. Empty folders only.
fn remove_made(dir: &std::path::Path, top: Option<&std::path::Path>) {
    let Some(top) = top else { return };
    for a in dir.ancestors() {
        let _ = std::fs::remove_dir(a);
        if a == top {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::actions::{Action, AppAction, EditorAction};
    use crate::app::tests::{load, test_app};
    use crate::editor::undo::TxKind;
    use crate::ui::dialog::{DialogKind, DialogResult};

    /// [`test_app`] without the startup notifications (the terminal's
    /// keyboard protocol).
    fn fresh_app(name: &str) -> (App, PathBuf) {
        let (mut app, dir) = test_app(name);
        app.notifications.clear();
        (app, dir)
    }

    /// An untitled buffer named `name` with unsaved `text`, made active.
    fn untitled(app: &mut App, name: &str, text: &str) -> BufferId {
        let i = app.editor.open_untitled(name);
        app.editor.buffers[i].insert(text, TxKind::Typing);
        app.editor.buffers[i].id
    }

    fn edit(app: &mut App, text: &str) {
        app.perform(Action::Editor(EditorAction::InsertText(text.into())));
    }

    /// The Save As prompt that is up: its buffer, continuation and prefill.
    fn prompt(app: &mut App) -> (BufferId, AfterSave, String) {
        let d = app.dialog.take().expect("a dialog");
        let DialogId::SaveAs { id, then } = d.id else { panic!("not Save As: {:?}", d.id) };
        let DialogKind::Input { input, .. } = d.kind else { panic!("not an input") };
        (id, then, input.text)
    }

    /// Answer the Save As prompt that is up with `text`.
    fn answer(app: &mut App, text: &str) -> BufferId {
        let (id, then, _) = prompt(app);
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Text(text.into()));
        id
    }

    fn path_of(app: &App, id: BufferId) -> Option<PathBuf> {
        app.editor.index_of_id(id).and_then(|i| app.editor.buffers[i].path.clone())
    }

    fn errors(app: &App) -> Vec<String> {
        app.notifications.iter().filter(|n| n.level != Level::Info).map(|n| n.text.clone()).collect()
    }

    #[tokio::test]
    async fn save_of_an_untitled_buffer_prompts_and_creates_folders() {
        let (mut app, dir) = fresh_app("save-as-untitled");
        let id = untitled(&mut app, "notes (recovered)", "hello\n");
        app.perform(Action::Editor(EditorAction::Save));
        assert!(errors(&app).is_empty(), "{:?}", errors(&app));
        let (_, then, prefill) = prompt(&mut app);
        assert_eq!((then, prefill.as_str()), (AfterSave::Nothing, "notes"));
        app.finish_dialog(DialogId::SaveAs { id, then: AfterSave::Nothing }, DialogResult::Text("sub/deeper/notes.txt".into()));
        let path = app.workspace.root.join("sub/deeper/notes.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
        assert_eq!(path_of(&app, id), Some(path));
        let b = app.editor.active_buffer().unwrap();
        assert!(!b.dirty() && b.name == "notes.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_save_as_removes_the_folders_it_made() {
        let (mut app, dir) = fresh_app("save-as-fails");
        let root = app.workspace.root.clone();
        let id = untitled(&mut app, "notes", "hi\n");
        app.save_as_write(id, root.join("made/deeper").join("x".repeat(300)), AfterSave::Nothing);
        assert!(!root.join("made").exists());
        assert!(!errors(&app).is_empty());
        assert_eq!(path_of(&app, id), None);
        std::fs::create_dir(root.join("kept")).unwrap();
        app.save_as_write(id, root.join("kept/new").join("x".repeat(300)), AfterSave::Nothing);
        assert!(root.join("kept").exists());
        assert!(!root.join("kept/new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn saving_a_patch_tab_makes_it_an_ordinary_editable_file() {
        let (mut app, dir) = fresh_app("save-as-patch");
        let i = app.editor.open_patch("Diff 1a2b3c4d", Vec::new(), "@@ -1 +1 @@\n-a\n+b\n");
        let id = app.editor.buffers[i].id;
        app.perform(Action::Editor(EditorAction::Save));
        let (_, then, _) = prompt(&mut app);
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Text("p.diff".into()));
        let path = app.workspace.root.join("p.diff");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "@@ -1 +1 @@\n-a\n+b\n");
        let b = app.editor.active_buffer().unwrap();
        assert!(b.patch.is_none() && !b.read_only);
        edit(&mut app, "x");
        assert!(app.editor.active_buffer().unwrap().dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn saving_a_search_tab_makes_it_an_ordinary_file() {
        let (mut app, dir) = fresh_app("save-as-search-tab");
        std::fs::write(app.workspace.root.join("a.txt"), "foo\n").unwrap();
        app.perform(Action::Find(crate::actions::FindAction::InFiles));
        for c in "foo".chars() {
            app.handle_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char(c), crossterm::event::KeyModifiers::NONE));
        }
        app.perform(Action::Find(crate::actions::FindAction::OpenInTab));
        crate::app::tests::run_search_tab(&mut app);
        let (id, text) = {
            let b = app.editor.active_buffer().unwrap();
            assert!(b.search_tab.is_some());
            (b.id, b.text())
        };
        app.perform(Action::Editor(EditorAction::Save));
        let (_, then, _) = prompt(&mut app);
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Text("r.txt".into()));
        assert_eq!(std::fs::read_to_string(app.workspace.root.join("r.txt")).unwrap(), text);
        let b = app.editor.active_buffer().unwrap();
        assert!(b.search_tab.is_none() && !b.read_only);
        edit(&mut app, "x");
        assert!(app.editor.active_buffer().unwrap().dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quit_asks_for_each_untitled_buffer_in_turn() {
        let (mut app, dir) = fresh_app("save-as-quit");
        app.config.files.hot_exit = false;
        let a = load(&mut app, "a.txt", "a\n");
        edit(&mut app, "1");
        let u1 = untitled(&mut app, "one", "1\n");
        let u2 = untitled(&mut app, "two", "2\n");
        app.perform(Action::App(AppAction::Quit));
        assert_eq!(app.dialog.take().map(|d| d.id), Some(DialogId::QuitDirty));
        app.finish_dialog(DialogId::QuitDirty, DialogResult::Button(0));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "1a\n", "files are saved first");
        assert_eq!(answer(&mut app, "one.txt"), u1);
        // Esc at the second prompt: still open, the first one stays saved.
        let (id, then, _) = prompt(&mut app);
        assert_eq!((id, &then), (u2, &AfterSave::Quit));
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Cancel);
        assert!(!app.should_quit && app.dialog.is_none());
        assert!(app.workspace.root.join("one.txt").is_file());
        // Quit again: only the second one is left.
        app.perform(Action::App(AppAction::Quit));
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, DialogResult::Button(0));
        assert!(!app.should_quit);
        assert_eq!(answer(&mut app, "two.txt"), u2);
        assert!(app.should_quit);
        assert_eq!(std::fs::read_to_string(app.workspace.root.join("two.txt")).unwrap(), "2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn closing_an_untitled_tab_saves_it_then_closes() {
        let (mut app, dir) = fresh_app("save-as-close-tab");
        let id = untitled(&mut app, "untitled", "x\n");
        app.finish_dialog(DialogId::CloseTabDirty(id), DialogResult::Button(0));
        let (_, then, prefill) = prompt(&mut app);
        assert_eq!((then, prefill.as_str()), (AfterSave::CloseTab(id), "untitled"));
        app.finish_dialog(DialogId::SaveAs { id, then: AfterSave::CloseTab(id) }, DialogResult::Text("x.txt".into()));
        assert!(app.editor.index_of_id(id).is_none(), "closed");
        assert_eq!(std::fs::read_to_string(app.workspace.root.join("x.txt")).unwrap(), "x\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn closing_several_tabs_saves_files_and_asks_for_untitled_ones() {
        let (mut app, dir) = fresh_app("save-as-close-tabs");
        let keep = load(&mut app, "keep.txt", "k\n");
        let a = load(&mut app, "a.txt", "a\n");
        edit(&mut app, "1");
        let c = load(&mut app, "c.txt", "c\n");
        let u = untitled(&mut app, "u", "u\n");
        let id_of = |app: &App, p: &Path| app.editor.buffers[app.editor.index_of(p).unwrap()].id;
        let ids = vec![id_of(&app, &a), u, id_of(&app, &c)];
        app.finish_dialog(DialogId::CloseTabsDirty(ids.clone()), DialogResult::Button(0));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "1a\n");
        assert!(app.editor.index_of(&a).is_none() && app.editor.index_of(&c).is_none(), "saved and clean ones close at once");
        let (id, then, _) = prompt(&mut app);
        assert_eq!((id, &then), (u, &AfterSave::CloseTabs(ids)));
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Text("u.txt".into()));
        assert!(app.editor.index_of_id(u).is_none());
        assert_eq!(app.editor.buffers.len(), 1);
        assert!(app.editor.index_of(&keep).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn switching_roots_asks_for_untitled_buffers_first() {
        let (mut app, dir) = fresh_app("save-as-switch");
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let other = std::fs::canonicalize(&other).unwrap();
        let root = app.workspace.root.clone();
        untitled(&mut app, "u", "u\n");
        app.switch_root(other.clone());
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, DialogResult::Button(0));
        assert_eq!(app.workspace.root, root, "not before the prompt is answered");
        answer(&mut app, "u.txt");
        assert_eq!(app.workspace.root, other);
        assert!(root.join("u.txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_all_saves_files_then_asks_for_untitled_buffers() {
        let (mut app, dir) = fresh_app("save-as-save-all");
        let a = load(&mut app, "a.txt", "a\n");
        edit(&mut app, "1");
        let u = untitled(&mut app, "u", "u\n");
        app.perform(Action::Editor(EditorAction::SaveAll));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "1a\n");
        assert!(errors(&app).is_empty(), "{:?}", errors(&app));
        let (id, then, _) = prompt(&mut app);
        assert_eq!((id, then), (u, AfterSave::SaveAll));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_existing_file_asks_before_it_is_overwritten() {
        let (mut app, dir) = fresh_app("save-as-overwrite");
        let b = app.workspace.root.join("b.txt");
        std::fs::write(&b, "old\n").unwrap();
        let id = untitled(&mut app, "u", "new\n");
        app.perform(Action::Editor(EditorAction::SaveAs));
        answer(&mut app, "b.txt");
        let d = app.dialog.take().expect("overwrite?");
        assert_eq!(d.id, DialogId::SaveAsOverwrite { id, path: b.clone(), then: AfterSave::Nothing });
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old\n", "not before the answer");
        app.finish_dialog(d.id, DialogResult::Button(0));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new\n");
        assert_eq!(path_of(&app, id), Some(b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_path_open_in_another_tab_is_refused() {
        let (mut app, dir) = fresh_app("save-as-open-elsewhere");
        let a = load(&mut app, "a.txt", "a\n");
        let id = untitled(&mut app, "u", "u\n");
        app.perform(Action::Editor(EditorAction::SaveAs));
        answer(&mut app, "./a.txt");
        assert!(app.dialog.is_none());
        assert_eq!(path_of(&app, id), None);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a\n");
        assert!(errors(&app).iter().any(|e| e.contains("open in another tab")), "{:?}", errors(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_as_onto_its_own_path_is_a_plain_save() {
        let (mut app, dir) = fresh_app("save-as-same");
        let a = load(&mut app, "a.txt", "a\n");
        edit(&mut app, "1");
        app.perform(Action::Editor(EditorAction::SaveAs));
        let (id, then, prefill) = prompt(&mut app);
        assert_eq!(prefill, "a.txt", "relative to the root");
        app.finish_dialog(DialogId::SaveAs { id, then }, DialogResult::Text("a.txt".into()));
        assert!(app.dialog.is_none(), "no overwrite question");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "1a\n");
        assert!(!app.editor.active_buffer().unwrap().dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn typed_paths_resolve_against_the_root() {
        let (app, dir) = fresh_app("save-as-resolve");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        assert_eq!(app.resolve_save_as(" ./x/../y.txt "), Ok(root.join("y.txt")));
        assert_eq!(app.resolve_save_as("new/z.txt"), Ok(root.join("new/z.txt")), "a missing folder is fine");
        let outside = dir.join("out.txt");
        assert_eq!(app.resolve_save_as(outside.to_str().unwrap()), Ok(std::fs::canonicalize(&dir).unwrap().join("out.txt")));
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from).and_then(|h| std::fs::canonicalize(h).ok()) {
            assert_eq!(app.resolve_save_as("~/jetl-save-as.txt"), Ok(home.join("jetl-save-as.txt")));
        }
        assert!(app.resolve_save_as("  ").is_err());
        assert!(app.resolve_save_as("sub").is_err(), "a directory");
        assert!(app.resolve_save_as("newdir/").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn save_as_moves_the_document_on_the_language_server() {
        use crate::app::lsp::tests::{incremental, open_on_server, with_fake_servers};
        let (mut app, dir) = fresh_app("save-as-lsp");
        let mut servers = with_fake_servers(&mut app, incremental());
        let mut server = open_on_server(&mut app, &mut servers, "a.rs", "fn a() {}\n").await;
        let old = crate::lsp::sync::uri(&app.workspace.root.join("a.rs")).unwrap();
        app.perform(Action::Editor(EditorAction::SaveAs));
        answer(&mut app, "b.rs");
        let new = crate::lsp::sync::uri(&app.workspace.root.join("b.rs")).unwrap();
        assert_eq!(server.recv("textDocument/didClose").await["params"]["textDocument"]["uri"], old.as_str());
        let open = server.recv("textDocument/didOpen").await;
        assert_eq!(open["params"]["textDocument"]["uri"], new.as_str());
        assert_eq!(open["params"]["textDocument"]["text"], "fn a() {}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod completion {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        use super::*;
        use crate::ui::dialog::{Dialog, PathHint};

        fn key(app: &mut App, code: KeyCode) {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }

        fn tab(app: &mut App) {
            key(app, KeyCode::Tab);
        }

        /// The open input dialog's text and cursor.
        fn typed(app: &App) -> (String, usize) {
            match &app.dialog.as_ref().expect("a dialog").kind {
                DialogKind::Input { input, .. } => (input.text.clone(), input.cursor),
                k => panic!("not an input: {k:?}"),
            }
        }

        fn text(app: &App) -> String {
            typed(app).0
        }

        fn hint(app: &App) -> Option<PathHint> {
            app.dialog.as_ref().unwrap().paths.as_ref().unwrap().hint.clone()
        }

        fn set_text(app: &mut App, t: &str) {
            let Some(Dialog { kind: DialogKind::Input { input, .. }, .. }) = &mut app.dialog else { panic!("no input dialog") };
            input.set_text(t);
        }

        fn note(s: &str) -> Option<PathHint> {
            Some(PathHint::Note(s.into()))
        }

        fn list(names: &[&str]) -> Option<PathHint> {
            Some(PathHint::List(names.iter().map(|s| s.to_string()).collect()))
        }

        /// A Save As prompt for a new untitled buffer, its text `t`.
        fn prompt_with(app: &mut App, t: &str) -> BufferId {
            let id = untitled(app, "u", "u\n");
            app.ask_save_as(id, AfterSave::Nothing);
            set_text(app, t);
            id
        }

        #[tokio::test]
        async fn tab_completes_save_as_path() {
            let (mut app, dir) = fresh_app("save-as-tab");
            let root = app.workspace.root.clone();
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/main.rs"), "").unwrap();
            std::fs::write(root.join("src/lib.rs"), "").unwrap();
            std::fs::write(root.join("notes.txt"), "").unwrap();
            let id = prompt_with(&mut app, "s");
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("src/".to_string(), None));
            // Nothing more to add right after a Tab: the list at once.
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("src/".to_string(), list(&["lib.rs", "main.rs"])));
            key(&mut app, KeyCode::Char('m'));
            assert_eq!(hint(&app), None, "another key clears it");
            tab(&mut app);
            assert_eq!(text(&app), "src/main.rs");
            key(&mut app, KeyCode::Enter);
            let d = app.dialog.take().expect("overwrite?");
            assert_eq!(d.id, DialogId::SaveAsOverwrite { id, path: root.join("src/main.rs"), then: AfterSave::Nothing });
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn first_ambiguous_tab_completes_then_lists() {
            let (mut app, dir) = fresh_app("save-as-tab-list");
            std::fs::write(app.workspace.root.join("notes.txt"), "").unwrap();
            std::fs::write(app.workspace.root.join("notes.md"), "").unwrap();
            prompt_with(&mut app, "no");
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("notes.".to_string(), note("2 matches; Tab again lists them")));
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("notes.".to_string(), list(&["notes.md", "notes.txt"])));
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("notes.".to_string(), list(&["notes.md", "notes.txt"])), "no cycling");
            key(&mut app, KeyCode::Backspace);
            assert_eq!((text(&app), hint(&app)), ("notes".to_string(), None));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn select_all_in_save_as() {
            let (mut app, dir) = fresh_app("save-as-select-all");
            let root = app.workspace.root.clone();
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/main.rs"), "").unwrap();
            std::fs::write(root.join("src/lib.rs"), "").unwrap();
            let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
            prompt_with(&mut app, "s");
            app.handle_key(ctrl_a);
            tab(&mut app);
            assert_eq!(text(&app), "src/");
            key(&mut app, KeyCode::Char('x'));
            assert_eq!(text(&app), "src/x", "Tab dropped the selection");
            set_text(&mut app, "zz");
            app.handle_key(ctrl_a);
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("zz".to_string(), note("No match")));
            set_text(&mut app, "abc");
            app.handle_key(ctrl_a);
            app.handle_paste("new\nname".into());
            assert_eq!(text(&app), "new name");
            set_text(&mut app, "abc");
            app.handle_key(ctrl_a);
            key(&mut app, KeyCode::Char('x'));
            assert_eq!(text(&app), "x");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn tab_keeps_text_after_cursor() {
            let (mut app, dir) = fresh_app("save-as-tab-cursor");
            std::fs::create_dir_all(app.workspace.root.join("src")).unwrap();
            prompt_with(&mut app, "sr.bak");
            key(&mut app, KeyCode::Left);
            key(&mut app, KeyCode::Left);
            key(&mut app, KeyCode::Left);
            key(&mut app, KeyCode::Left);
            tab(&mut app);
            assert_eq!(typed(&app), ("src/.bak".to_string(), 4));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn tab_no_match_and_paste_clear() {
            let (mut app, dir) = fresh_app("save-as-tab-none");
            prompt_with(&mut app, "zz");
            tab(&mut app);
            assert_eq!((text(&app), hint(&app)), ("zz".to_string(), note("No match")));
            app.handle_paste("x".into());
            assert_eq!((text(&app), hint(&app)), ("zzx".to_string(), None));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn tab_in_other_dialogs_unchanged() {
            let (mut app, dir) = fresh_app("save-as-tab-other");
            let root = app.workspace.root.clone();
            std::fs::write(root.join("abc.txt"), "").unwrap();
            app.dialog = Some(Dialog::input(DialogId::TreeRename(root.join("abc.txt")), "Rename", "New name:", "ab", "Rename"));
            tab(&mut app);
            assert_eq!(text(&app), "ab", "no completion without opting in");
            // The overwrite confirm still moves between its buttons.
            let id = prompt_with(&mut app, "abc.txt");
            key(&mut app, KeyCode::Enter);
            let d = app.dialog.as_ref().unwrap();
            assert_eq!(d.id, DialogId::SaveAsOverwrite { id, path: root.join("abc.txt"), then: AfterSave::Nothing });
            assert!(matches!(d.kind, DialogKind::Confirm { selected: 0, .. }));
            tab(&mut app);
            assert!(matches!(app.dialog.as_ref().unwrap().kind, DialogKind::Confirm { selected: 1, .. }));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Save As with `[format] on_save`: Rust files format with a script in
    /// the test dir (outside the root) that upper-cases its input, or
    /// fails, and records each `{path}` it got in `dir/seen`.
    #[cfg(feature = "lang-rust")]
    mod format {
        use super::*;
        use crate::app::tests::handle_next;
        use crate::event::AppMsg;

        fn fmt_app(name: &str, fails: bool) -> (App, PathBuf) {
            let (mut app, dir) = fresh_app(name);
            let script = dir.join("fmt.sh");
            let body = if fails { "cat >/dev/null; echo 'error: bad' >&2; exit 1" } else { "tr a-z A-Z" };
            std::fs::write(&script, format!("printf '%s\\n' \"$1\" >> \"$(dirname \"$0\")/seen\"\n{body}\n")).unwrap();
            let argv = vec!["sh".into(), script.display().to_string(), "{path}".into()];
            app.editor.format.on_save = true;
            app.editor.format.commands.insert("rust".into(), argv);
            (app, dir)
        }

        fn formatted(m: &AppMsg) -> bool {
            matches!(m, AppMsg::Formatted { .. })
        }

        fn read(path: &Path) -> String {
            std::fs::read_to_string(path).unwrap()
        }

        fn save_as(app: &mut App, to: &str) {
            app.perform(Action::Editor(EditorAction::SaveAs));
            answer(app, to);
        }

        #[tokio::test]
        async fn save_as_formats_for_the_new_path() {
            let (mut app, dir) = fmt_app("save-as-fmt", false);
            let a = load(&mut app, "a.txt", "fn a() {}\n");
            edit(&mut app, "x");
            save_as(&mut app, "b.rs");
            let b = app.workspace.root.join("b.rs");
            assert_eq!(read(&b), "xfn a() {}\n", "written first");
            let id = app.editor.active_buffer().unwrap().id;
            assert_eq!(path_of(&app, id), Some(b.clone()));
            handle_next(&mut app, formatted).await;
            assert_eq!(read(&b), "XFN A() {}\n");
            let buf = app.editor.active_buffer().unwrap();
            assert_eq!(buf.text(), "XFN A() {}\n");
            assert!(!buf.dirty());
            assert_eq!(read(&a), "fn a() {}\n");
            assert_eq!(read(&dir.join("seen")), format!("{}\n", b.display()), "the new path");
            assert!(errors(&app).is_empty(), "{:?}", errors(&app));
            app.perform(Action::Editor(EditorAction::Undo));
            let buf = app.editor.active_buffer().unwrap();
            assert_eq!(buf.text(), "xfn a() {}\n", "one undo step");
            assert!(buf.dirty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn untitled_save_as_is_formatted_by_its_new_language() {
            let (mut app, dir) = fmt_app("save-as-fmt-untitled", false);
            untitled(&mut app, "u", "fn a() {}\n");
            app.perform(Action::Editor(EditorAction::Save));
            answer(&mut app, "u.rs");
            handle_next(&mut app, formatted).await;
            assert_eq!(read(&app.workspace.root.join("u.rs")), "FN A() {}\n");
            assert!(!app.editor.active_buffer().unwrap().dirty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_as_to_a_path_without_a_formatter_writes_once() {
            let (mut app, dir) = fmt_app("save-as-fmt-txt", false);
            load(&mut app, "a.rs", "fn a() {}\n");
            edit(&mut app, "x");
            save_as(&mut app, "b.txt");
            assert!(!app.format.running(None));
            assert_eq!(read(&app.workspace.root.join("b.txt")), "xfn a() {}\n");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn clean_save_as_is_a_plain_copy() {
            let (mut app, dir) = fmt_app("save-as-fmt-clean", false);
            let a = load(&mut app, "a.rs", "fn a() {}\n");
            save_as(&mut app, "b.rs");
            assert!(!app.format.running(None));
            assert_eq!(read(&app.workspace.root.join("b.rs")), read(&a));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn failing_formatter_after_save_as_keeps_the_unformatted_file() {
            let (mut app, dir) = fmt_app("save-as-fmt-fail", true);
            load(&mut app, "a.rs", "fn a() {}\n");
            edit(&mut app, "x");
            save_as(&mut app, "b.rs");
            handle_next(&mut app, formatted).await;
            let w = errors(&app);
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].starts_with("Format b.rs:") && w[0].ends_with("; saved unformatted"), "{w:?}");
            assert_eq!(read(&app.workspace.root.join("b.rs")), "xfn a() {}\n");
            assert!(!app.editor.active_buffer().unwrap().dirty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_as_waited_on_by_quit_or_close_does_not_format() {
            let (mut app, dir) = fmt_app("save-as-fmt-quit", false);
            app.config.files.hot_exit = false;
            let id = untitled(&mut app, "u", "fn a() {}\n");
            app.perform(Action::App(AppAction::Quit));
            assert_eq!(app.dialog.take().map(|d| d.id), Some(DialogId::QuitDirty));
            app.finish_dialog(DialogId::QuitDirty, DialogResult::Button(0));
            answer(&mut app, "u.rs");
            assert!(app.should_quit && !app.format.running(None));
            assert_eq!(read(&app.workspace.root.join("u.rs")), "fn a() {}\n");
            assert!(app.editor.index_of_id(id).is_some());
            // Closing its tab.
            let v = untitled(&mut app, "v", "fn v() {}\n");
            app.finish_dialog(DialogId::CloseTabDirty(v), DialogResult::Button(0));
            answer(&mut app, "v.rs");
            assert!(app.editor.index_of_id(v).is_none() && !app.format.running(None));
            assert_eq!(read(&app.workspace.root.join("v.rs")), "fn v() {}\n");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_all_formats_the_untitled_buffers_it_asks_about() {
            let (mut app, dir) = fmt_app("save-as-fmt-save-all", false);
            let u = untitled(&mut app, "u", "fn a() {}\n");
            app.perform(Action::Editor(EditorAction::SaveAll));
            answer(&mut app, "u.rs");
            assert!(app.format.running(Some(u)));
            handle_next(&mut app, formatted).await;
            assert_eq!(read(&app.workspace.root.join("u.rs")), "FN A() {}\n");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn edits_while_the_save_as_format_runs_drop_it() {
            let (mut app, dir) = fmt_app("save-as-fmt-edit", false);
            load(&mut app, "a.txt", "fn a() {}\n");
            edit(&mut app, "x");
            save_as(&mut app, "b.rs");
            let b = app.workspace.root.join("b.rs");
            std::fs::remove_file(&b).unwrap();
            edit(&mut app, "y");
            handle_next(&mut app, formatted).await;
            let buf = app.editor.active_buffer().unwrap();
            assert_eq!(buf.text(), "xyfn a() {}\n");
            assert!(buf.dirty());
            assert!(!b.exists(), "the snapshot was saved already");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_second_save_as_drops_the_first_format() {
            let (mut app, dir) = fmt_app("save-as-fmt-twice", false);
            load(&mut app, "a.txt", "fn a() {}\n");
            edit(&mut app, "x");
            save_as(&mut app, "b.rs");
            // Unsaved edits again, so the second Save As formats too.
            edit(&mut app, "y");
            save_as(&mut app, "c.rs");
            handle_next(&mut app, formatted).await;
            let (b, c) = (app.workspace.root.join("b.rs"), app.workspace.root.join("c.rs"));
            assert_eq!(read(&c), "XYFN A() {}\n");
            assert_eq!(read(&b), "xfn a() {}\n", "its format was stopped");
            let buf = app.editor.active_buffer().unwrap();
            assert_eq!(buf.path.as_deref(), Some(c.as_path()));
            assert!(!buf.dirty());
            assert!(!app.format.running(None));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
