//! Formatter runs (`Effect::Format`), one per buffer at a time: the
//! `[format]` command off the main thread, or the buffer's language server
//! (`textDocument/formatting`; `textDocument/rangeFormatting` for a
//! selection when the server has it, else the whole file; given up after
//! `[lsp] request_timeout_ms`, or when the server goes away). A save whose
//! server is still starting waits for it, within the same timeout counted
//! from the save. A request that inherits a pending save formats the whole
//! file. Results are checked against the
//! generation and the request's seq before the editor applies them
//! (`Editor::format_done`); a save waiting for one writes either way.
//!
//! Pipe Through Command (`editor.pipe_selection`) shares the seq counter: it
//! asks for a `sh -c` command, runs it on each range one after another off
//! the main thread, and the editor applies the outputs as one edit
//! (`Editor::pipe_done`) while the buffer is as it was. One run per buffer;
//! `FormatState::pipes` holds it, `FormatState::pipe_history` the commands.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use lsp_types::{Position, TextEdit};
use serde_json::{Value, json};

use super::lsp::Inflight;
use super::lsp_nav::{FORMATTING, RANGE_FORMATTING};
use super::{App, Ctx};
use crate::dispatch::Mode;
use crate::editor::buffer::BufferId;
use crate::editor::format::{FormatRequest, Formatter, PipeRequest, Snapshot, fit_output, pipe_ranges};
use crate::event::{AppMsg, Level};
use crate::lsp::client::State;
use crate::lsp::transport::ResponseError;
use crate::lsp::{DocTag, PendingTag, pos};
use crate::ui::dialog::{Dialog, DialogId};
use crate::ui::focus::PanelId;
use crate::util::format::Failure;

#[derive(Debug, Default)]
pub struct FormatState {
    /// Requests so far; only a buffer's newest one applies.
    seq: u64,
    /// The run in flight per buffer.
    jobs: HashMap<BufferId, Job>,
    /// The Pipe Through Command run in flight per buffer.
    pipes: HashMap<BufferId, PipeJob>,
    /// Commands run this session, newest first, without repeats, at most
    /// [`PIPE_HISTORY`]. Not persisted; a root switch keeps it.
    pub(crate) pipe_history: Vec<String>,
}

/// Most commands the Pipe Through Command prompt remembers.
const PIPE_HISTORY: usize = 20;

#[derive(Debug)]
struct PipeJob {
    seq: u64,
    req: PipeRequest,
    /// Aborting drops the run, which kills the command's process group.
    task: tokio::task::AbortHandle,
}

#[derive(Debug)]
struct Job {
    seq: u64,
    save: bool,
    snapshot: Snapshot,
    run: Run,
}

#[derive(Debug)]
enum Run {
    /// Aborting drops the run, which kills the formatter.
    Command(tokio::task::AbortHandle),
    /// A language server request, and when to stop waiting for it.
    Lsp { req: Inflight, deadline: Instant },
    /// A save waiting for language server `server` to start, and when to
    /// give up; the request goes out on [`App::format_server_started`].
    Starting { server: String, deadline: Instant, range: Option<Range<usize>> },
}

impl FormatState {
    /// Whether buffer `id` (any buffer: `None`) has a run in flight.
    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    #[cfg(test)]
    pub(super) fn running(&self, id: Option<BufferId>) -> bool {
        id.map_or(!self.jobs.is_empty(), |id| self.jobs.contains_key(&id))
    }

    /// Stop every run (root switch, quit).
    pub(crate) fn abort_all(&mut self) {
        for (_, job) in self.jobs.drain() {
            if let Run::Command(task) = job.run {
                task.abort();
            }
        }
        for (_, job) in self.pipes.drain() {
            job.task.abort();
        }
    }
}

fn failure(summary: String) -> Failure {
    Failure { summary, stderr: String::new() }
}

impl App {
    /// Run `req`'s formatter. A newer request for the same buffer replaces
    /// one in flight (killing or cancelling it) and keeps its save.
    pub(super) fn start_format(&mut self, req: FormatRequest) {
        self.format.seq += 1;
        let seq = self.format.seq;
        let mut save = req.save;
        if let Some(old) = self.format.jobs.remove(&req.id) {
            self.stop_format_run(old.run);
            save |= old.save;
        }
        // A save always writes a whole-file format.
        let range = if save { None } else { req.range };
        let argv = match req.via {
            Formatter::Command(argv) => argv,
            Formatter::Lsp => return self.start_lsp_format(req.id, seq, save, req.snapshot, range, None),
        };
        let (generation, tx, root) = (self.workspace.generation, self.bus_tx.clone(), self.workspace.root.clone());
        let (id, timeout, input) = (req.id, req.timeout, req.snapshot.text.clone());
        tracing::debug!("formatting buffer {id} with {argv:?}");
        let task = tokio::spawn(async move {
            let result = crate::util::format::run(&argv, &root, input, timeout).await;
            let _ = tx.send(AppMsg::Formatted { generation, id, seq, result });
        });
        self.format.jobs.insert(id, Job { seq, save, snapshot: req.snapshot, run: Run::Command(task.abort_handle()) });
    }

    /// Stop buffer `id`'s run, if any (Save As: its result is for the old
    /// path). The command is killed, a language server request cancelled;
    /// a late answer finds no job and is dropped.
    pub(super) fn abort_format(&mut self, id: BufferId) {
        if let Some(job) = self.format.jobs.remove(&id) {
            self.stop_format_run(job.run);
        }
    }

    fn stop_format_run(&self, run: Run) {
        match run {
            Run::Command(task) => task.abort(),
            Run::Starting { .. } => {}
            Run::Lsp { req, .. } => {
                if let Some(c) = self.lsp.clients.get(&req.server) {
                    c.cancel(req.id);
                }
            }
        }
    }

    /// Ask buffer `id`'s language server to format it, or only char
    /// `range` of it when the server formats ranges. Without one that
    /// formats, a save writes the text as it is, and a manual format says
    /// how to get a formatter. A save whose server is still starting waits
    /// for it until `deadline` (default: the request timeout from now).
    fn start_lsp_format(
        &mut self,
        id: BufferId,
        seq: u64,
        save: bool,
        snapshot: Snapshot,
        range: Option<Range<usize>>,
        deadline: Option<Instant>,
    ) {
        let Some(b) = self.editor.index_of_id(id).map(|i| &self.editor.buffers[i]) else { return };
        let (language, indent) = (b.language().map_or("", |l| l.name).to_string(), b.indent);
        let lsp_range =
            range.clone().map(|r| lsp_types::Range { start: pos::position(b.rope(), r.start), end: pos::position(b.rope(), r.end) });
        let opts = json!({"tabSize": indent.width, "insertSpaces": !indent.hard_tabs});
        let ranged = lsp_range.filter(|_| self.lsp_check(id, RANGE_FORMATTING).is_ok());
        let (method, params) = match ranged {
            Some(r) => (RANGE_FORMATTING, json!({"range": r, "options": opts})),
            None => (FORMATTING, json!({"options": opts})),
        };
        match self.lsp_send(id, Position::default(), method, params, PendingTag::Formatting, false) {
            Ok(req) => {
                let deadline = deadline.unwrap_or_else(|| self.format_deadline());
                self.format.jobs.insert(id, Job { seq, save, snapshot, run: Run::Lsp { req, deadline } });
            }
            Err(_) if save => {
                if let Some(server) = self.starting_server(id) {
                    let deadline = deadline.unwrap_or_else(|| self.format_deadline());
                    self.format.jobs.insert(id, Job { seq, save, snapshot, run: Run::Starting { server, deadline, range } });
                    return;
                }
                let text = snapshot.text.clone();
                self.finish_format(id, save, snapshot, Ok(text));
            }
            Err(why) => {
                let mut msg = format!("No formatter for {language} files: add `{language} = [...]` under [format] in config.toml");
                if !why.is_empty() {
                    msg = format!("{msg} ({why})");
                }
                self.notify(Level::Warn, msg);
            }
        }
    }

    fn format_deadline(&self) -> Instant {
        Instant::now() + Duration::from_millis(self.config.lsp.request_timeout_ms)
    }

    /// Buffer `id`'s server, when its client is still starting.
    fn starting_server(&self, id: BufferId) -> Option<String> {
        let b = self.editor.index_of_id(id).map(|i| &self.editor.buffers[i])?;
        let name = self.buffer_server(b)?;
        let client = self.lsp.clients.get(&name)?;
        matches!(client.state, State::Starting).then_some(name)
    }

    /// Server `name` is up: the saves waiting for it format now.
    pub(super) fn format_server_started(&mut self, name: &str) {
        let ids: Vec<BufferId> = self
            .format
            .jobs
            .iter()
            .filter(|(_, j)| matches!(&j.run, Run::Starting { server, .. } if server == name))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(Job { seq, save, snapshot, run: Run::Starting { deadline, range, .. } }) = self.format.jobs.remove(&id) else {
                continue;
            };
            self.start_lsp_format(id, seq, save, snapshot, range, Some(deadline));
        }
    }

    /// Whether buffer `id` has a save waiting on its formatter.
    pub(super) fn save_format_pending(&self, id: BufferId) -> bool {
        self.format.jobs.get(&id).is_some_and(|j| j.save)
    }

    /// A formatter finished. Dropped when the root changed or a newer
    /// request for the buffer is in flight.
    pub(super) fn format_done(&mut self, generation: u64, id: BufferId, seq: u64, result: Result<String, Failure>) {
        if generation != self.workspace.generation || self.format.jobs.get(&id).is_none_or(|j| j.seq != seq) {
            tracing::debug!("dropping a stale format result for buffer {id}");
            return;
        }
        let Some(job) = self.format.jobs.remove(&id) else { return };
        self.finish_format(id, job.save, job.snapshot, result);
    }

    /// `editor.pipe_selection`: ask for the command to pipe the selection (or
    /// the caret line) through.
    pub(super) fn pipe_prompt(&mut self) {
        let ready =
            self.focus.is(PanelId::Editor) && !self.editor.find_focused() && !self.editor.merge_active() && self.mode == Mode::Insert;
        let Some(b) = self.editor.active_buffer().filter(|_| ready) else {
            return self.lsp_hint("Pipe Through Command needs a writable editor");
        };
        let (ranges, line_mode) = match pipe_ranges(b) {
            Ok(r) => r,
            Err(t) => return self.lsp_hint(t),
        };
        let what = match (ranges.len(), line_mode) {
            (1, false) => "the selection".to_string(),
            (1, true) => "the caret line".to_string(),
            (n, false) => format!("{n} selections"),
            (n, true) => format!("{n} caret lines"),
        };
        let msg = format!("Replace {what} with the output of this command (sh -c, in the project root):");
        let id = DialogId::PipeSelection(b.id);
        self.dialog = Some(Dialog::input(id, "Pipe Through Command", &msg, "", "Run").with_history(self.format.pipe_history.clone()));
        self.dispatcher.reset();
    }

    /// The Pipe Through Command dialog answered `t` for buffer `id`.
    pub(super) fn pipe_answer(&mut self, id: BufferId, t: String) {
        let cmd = t.trim();
        if cmd.is_empty() {
            return;
        }
        self.format.pipe_history.retain(|c| c != cmd);
        self.format.pipe_history.insert(0, cmd.to_string());
        self.format.pipe_history.truncate(PIPE_HISTORY);
        match self.editor.pipe_request(id, cmd) {
            Ok(req) => self.start_pipe(req),
            Err(t) => self.lsp_hint(t),
        }
    }

    /// Run `req`'s command on each range, one after another, within one
    /// budget. A newer pipe for the same buffer replaces one in flight.
    fn start_pipe(&mut self, mut req: PipeRequest) {
        self.format.seq += 1;
        let seq = self.format.seq;
        if let Some(old) = self.format.pipes.remove(&req.id) {
            old.task.abort();
        }
        let inputs = std::mem::take(&mut req.inputs);
        let (generation, tx, root) = (self.workspace.generation, self.bus_tx.clone(), self.workspace.root.clone());
        let (id, command, timeout, n) = (req.id, req.command.clone(), req.timeout, inputs.len());
        tracing::debug!("piping {n} range(s) of buffer {id} through {command:?}");
        let task = tokio::spawn(async move {
            let work = async {
                let mut outs = Vec::with_capacity(n);
                // The outer budget below always fires first, so its toast is the one shown.
                let each = timeout + std::time::Duration::from_secs(1);
                for (k, input) in inputs.into_iter().enumerate() {
                    match crate::util::format::pipe(&command, &root, input.clone(), each).await {
                        Ok(o) => outs.push(fit_output(&input, &o)),
                        Err(mut f) => {
                            if n > 1 {
                                f.summary = format!("selection {} of {n}: {}", k + 1, f.summary);
                            }
                            return Err(f);
                        }
                    }
                }
                Ok(outs)
            };
            let result = match tokio::time::timeout(timeout, work).await {
                Ok(r) => r,
                Err(_) => Err(failure(format!("sh did not finish within {} ms", timeout.as_millis()))),
            };
            let _ = tx.send(AppMsg::Piped { generation, id, seq, result });
        });
        self.format.pipes.insert(id, PipeJob { seq, req, task: task.abort_handle() });
    }

    /// A Pipe Through Command run ended: the editor applies it unless it is
    /// stale (another workspace, or a newer pipe on the buffer).
    pub(super) fn pipe_done(&mut self, generation: u64, id: BufferId, seq: u64, result: Result<Vec<String>, Failure>) {
        if generation != self.workspace.generation || self.format.pipes.get(&id).is_none_or(|j| j.seq != seq) {
            return tracing::debug!("dropping a stale pipe result for buffer {id}");
        }
        let Some(job) = self.format.pipes.remove(&id) else { return };
        let mut cx = ctx!(self);
        self.editor.pipe_done(&job.req, result, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    fn finish_format(&mut self, id: BufferId, save: bool, snapshot: Snapshot, result: Result<String, Failure>) {
        let mut cx = ctx!(self);
        self.editor.format_done(id, save, snapshot, result, &mut cx);
        let fx = cx.effects;
        self.apply_effects(fx);
    }

    /// A language server's formatting answer: the text with its edits made
    /// (applied by the editor while the buffer is as it was sent).
    pub(super) fn lsp_format_answer(&mut self, name: &str, t: DocTag, result: Result<Value, ResponseError>) {
        let current = self.format.jobs.get(&t.buffer).is_some_and(|j| matches!(&j.run, Run::Lsp { req, .. } if req.seq == t.seq));
        if !current {
            return tracing::debug!("dropping a stale formatting answer for buffer {}", t.buffer);
        }
        let Some(job) = self.format.jobs.remove(&t.buffer) else { return };
        let result = match result.map(serde_json::from_value::<Option<Vec<TextEdit>>>) {
            Ok(Ok(edits)) => crate::lsp::edits::edit_text(&job.snapshot.text, &edits.unwrap_or_default())
                .map(|(text, _)| text)
                .map_err(|_| failure(format!("{name}: overlapping edits"))),
            Ok(Err(e)) => Err(failure(format!("{name}: unexpected answer ({e})"))),
            Err(e) => Err(failure(format!("{name}: {}", e.message))),
        };
        self.finish_format(t.buffer, job.save, job.snapshot, result);
    }

    /// Give up on language server formats unanswered by `now` (the tick):
    /// a save waiting for one writes the text unformatted.
    pub(super) fn format_timeout(&mut self, now: Instant) {
        let secs = Duration::from_millis(self.config.lsp.request_timeout_ms).as_secs_f32();
        self.fail_lsp_formats(|server, deadline, starting| {
            (now >= deadline)
                .then(|| if starting { format!("{server}: not started in {secs} s") } else { format!("{server}: no answer in {secs} s") })
        });
    }

    /// Server `name` went away: its formats fail.
    pub(super) fn format_server_gone(&mut self, name: &str) {
        self.fail_lsp_formats(|server, _, _| (server == name).then(|| format!("{name} stopped")));
    }

    fn fail_lsp_formats(&mut self, why: impl Fn(&str, Instant, bool) -> Option<String>) {
        let failed: Vec<(BufferId, String)> = self
            .format
            .jobs
            .iter()
            .filter_map(|(id, j)| match &j.run {
                Run::Lsp { req, deadline } => why(&req.server, *deadline, false).map(|w| (*id, w)),
                Run::Starting { server, deadline, .. } => why(server, *deadline, true).map(|w| (*id, w)),
                Run::Command(_) => None,
            })
            .collect();
        for (id, why) in failed {
            let Some(job) = self.format.jobs.remove(&id) else { continue };
            self.stop_format_run(job.run);
            self.finish_format(id, job.save, job.snapshot, Err(failure(why)));
        }
    }
}

// Every test here opens a Rust file (a language server needs a language).
#[cfg(all(test, feature = "lang-rust"))]
mod tests {
    use super::*;
    use crate::actions::{Action, EditorAction};
    use crate::app::tests::{handle_next, load, test_app};
    use crate::config::Config;
    use crate::editor::Editor;
    use crate::event::Level;

    /// An app whose Rust files format with `script` (`sh -c`), saves
    /// formatting them, and a.rs open with `text`.
    fn app_with(name: &str, script: &str, text: &str) -> (App, std::path::PathBuf, std::path::PathBuf) {
        let (mut app, dir) = test_app(name);
        let mut config = Config::default();
        config.format.on_save = true;
        config.format.commands.insert("rust".into(), vec!["sh".into(), "-c".into(), script.into()]);
        app.editor = Editor::new(&config);
        let path = load(&mut app, "a.rs", text);
        (app, dir, path)
    }

    fn text(app: &App) -> String {
        app.editor.active_buffer().unwrap().text()
    }

    fn formatted(m: &AppMsg) -> bool {
        matches!(m, AppMsg::Formatted { .. })
    }

    fn act(app: &mut App, a: EditorAction) {
        app.perform(Action::Editor(a));
    }

    fn warnings(app: &App) -> Vec<String> {
        // Not the terminal's own startup warning.
        app.notifications.iter().filter(|n| n.level == Level::Warn && !n.text.starts_with("Terminal")).map(|n| n.text.clone()).collect()
    }

    #[tokio::test]
    async fn save_writes_the_formatted_text_as_one_undo_step() {
        // Strips indentation: the caret stays on its code.
        let (mut app, dir, path) = app_with("format-save", "sed 's/^ *//'", "fn a() {\n}\n");
        act(&mut app, EditorAction::Move(crate::actions::Motion::Down, false));
        act(&mut app, EditorAction::InsertText("        x();\n".into()));
        act(&mut app, EditorAction::Move(crate::actions::Motion::Up, false));
        for _ in 0..8 {
            act(&mut app, EditorAction::Move(crate::actions::Motion::Right, false));
        }
        let caret = |app: &App| app.editor.active_buffer().unwrap().cursor_line_col();
        assert_eq!(caret(&app), (1, 8), "before x");
        let typed = text(&app);
        act(&mut app, EditorAction::Save);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fn a() {\n}\n", "written once formatted");
        handle_next(&mut app, formatted).await;
        assert_eq!(text(&app), "fn a() {\nx();\n}\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fn a() {\nx();\n}\n");
        assert!(!app.editor.active_buffer().unwrap().dirty());
        assert_eq!(caret(&app), (1, 0), "still before x");
        act(&mut app, EditorAction::Undo);
        assert_eq!(text(&app), typed, "the format is one undo step");
        assert!(app.editor.active_buffer().unwrap().dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unchanged_output_and_manual_format() {
        let (mut app, dir, path) = app_with("format-same", "cat", "fn a() {}\n");
        act(&mut app, EditorAction::Format);
        handle_next(&mut app, formatted).await;
        let b = app.editor.active_buffer().unwrap();
        assert!(b.undo.is_empty() && !b.dirty(), "no transaction");
        assert!(app.notifications.iter().any(|n| n.text == "a.rs is already formatted"));
        // A manual format changes the buffer, not the file.
        app.editor.format.commands.insert("rust".into(), vec!["tr".into(), "a-z".into(), "A-Z".into()]);
        act(&mut app, EditorAction::Format);
        handle_next(&mut app, formatted).await;
        assert_eq!(text(&app), "FN A() {}\n");
        assert!(app.editor.active_buffer().unwrap().dirty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fn a() {}\n");
        // No formatter for the language: a warning, no request.
        app.editor.format.commands.clear();
        act(&mut app, EditorAction::Format);
        assert!(warnings(&app).iter().any(|w| w.starts_with("No formatter for rust files")));
        assert!(app.format.jobs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edits_while_formatting_drop_the_format() {
        let (mut app, dir, path) = app_with("format-stale", "tr a-z A-Z", "fn a() {}\n");
        crate::app::tests::with_history(&mut app);
        act(&mut app, EditorAction::Format);
        act(&mut app, EditorAction::InsertText("x".into()));
        handle_next(&mut app, formatted).await;
        assert_eq!(text(&app), "xfn a() {}\n", "not formatted over the edit");
        // A save edited meanwhile writes what was saved, unformatted.
        act(&mut app, EditorAction::Save);
        act(&mut app, EditorAction::InsertText("y".into()));
        handle_next(&mut app, formatted).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xfn a() {}\n");
        // Local history has what was written, not the buffer.
        let snaps = crate::app::history::tests::snapshots(&app, &path);
        assert_eq!(snaps.first().map(|(_, t)| t.as_str()), Some("xfn a() {}\n"));
        let b = app.editor.active_buffer().unwrap();
        assert_eq!(b.text(), "xyfn a() {}\n");
        assert!(b.dirty(), "the later edit is not saved");
        // A superseded run or one from another root is dropped.
        let (id, g) = (b.id, app.workspace.generation);
        act(&mut app, EditorAction::Format);
        let seq = app.format.seq;
        app.handle_msg(AppMsg::Formatted { generation: g, id, seq: seq - 1, result: Ok("old".into()) });
        app.handle_msg(AppMsg::Formatted { generation: g + 1, id, seq, result: Ok("other root".into()) });
        assert_eq!(text(&app), "xyfn a() {}\n");
        app.handle_msg(AppMsg::Formatted { generation: g, id, seq, result: Ok("new\n".into()) });
        assert_eq!(text(&app), "new\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failing_formatter_saves_unformatted_and_warns() {
        let script = "cat >/dev/null; echo 'error: expected item' >&2; echo ' --> <stdin>:2:1' >&2; exit 1";
        let (mut app, dir, path) = app_with("format-fail", script, "fn a() {}\n");
        app.config.files.hot_exit = false;
        act(&mut app, EditorAction::InsertText("x".into()));
        act(&mut app, EditorAction::Save);
        handle_next(&mut app, formatted).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xfn a() {}\n");
        assert!(!app.editor.active_buffer().unwrap().dirty());
        let w = warnings(&app);
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(w[0], "Format a.rs: sh: error: expected item; saved unformatted\nerror: expected item\n --> <stdin>:2:1");
        // Closing and quitting save at once, without the formatter.
        act(&mut app, EditorAction::InsertText("y".into()));
        app.perform(Action::App(crate::actions::AppAction::Quit));
        let d = app.dialog.take().unwrap();
        app.finish_dialog(d.id, crate::ui::dialog::DialogResult::Button(0));
        assert!(app.should_quit && app.format.jobs.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "xyfn a() {}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rename_while_formatting_drops_the_format() {
        let (mut app, dir, path) = app_with("format-rename", "tr a-z A-Z", "fn a() {}\n");
        act(&mut app, EditorAction::InsertText("x".into()));
        act(&mut app, EditorAction::Save);
        let moved = app.workspace.root.join("b.rs");
        std::fs::rename(&path, &moved).unwrap();
        app.editor.retarget(&path, &moved, &app.theme);
        handle_next(&mut app, formatted).await;
        assert_eq!(text(&app), "xfn a() {}\n", "not formatted after the move");
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "xfn a() {}\n", "the save writes the text as it was");
        assert!(!app.editor.active_buffer().unwrap().dirty());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod lsp {
        use super::*;
        use crate::app::lsp::tests::{incremental, is_lsp, open_on_server, sent, with_fake_servers};
        use crate::editor::selection::{Selection, Selections};
        use crate::lsp::fake::FakeServer;
        use serde_json::json;

        const UGLY: &str = "fn a(){\nx( 1,2 );\n}\n";
        const PRETTY: &str = "fn a() {\n    x(1, 2);\n}\n";

        /// The edits a server makes of `UGLY` into `PRETTY`.
        fn edits() -> serde_json::Value {
            let r =
                |l0: u32, c0: u32, l1: u32, c1: u32| json!({"start": {"line": l0, "character": c0}, "end": {"line": l1, "character": c1}});
            json!([
                {"range": r(0, 6, 0, 6), "newText": " "},
                {"range": r(1, 0, 1, 0), "newText": "    "},
                {"range": r(1, 2, 1, 3), "newText": ""},
                {"range": r(1, 5, 1, 5), "newText": " "},
                {"range": r(1, 6, 1, 7), "newText": ""},
            ])
        }

        /// a.rs open on a server that formats (or not), saves formatting.
        async fn setup(name: &str, formats: bool) -> (App, FakeServer, std::path::PathBuf, std::path::PathBuf) {
            setup_with(name, formats, false).await
        }

        /// [`setup`], with a server that formats ranges (or not).
        async fn setup_with(name: &str, formats: bool, range: bool) -> (App, FakeServer, std::path::PathBuf, std::path::PathBuf) {
            let (mut app, dir) = test_app(name);
            let mut caps = incremental();
            caps["documentFormattingProvider"] = json!(formats);
            caps["documentRangeFormattingProvider"] = json!(range);
            let mut servers = with_fake_servers(&mut app, caps);
            app.editor.format.on_save = true;
            let server = open_on_server(&mut app, &mut servers, "a.rs", UGLY).await;
            let path = app.workspace.root.join("a.rs");
            (app, server, dir, path)
        }

        #[tokio::test]
        async fn without_a_command_the_language_server_formats() {
            let (mut app, mut server, dir, path) = setup("format-lsp", true).await;
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/formatting").await;
            assert_eq!(req["params"]["options"], json!({"tabSize": 4, "insertSpaces": true}));
            assert!(req["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/a.rs"));
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), PRETTY);
            assert!(app.editor.active_buffer().unwrap().dirty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), UGLY, "a manual format does not save");
            act(&mut app, EditorAction::Undo);
            assert_eq!(text(&app), UGLY, "one undo step");
            // Nothing to change: said so.
            act(&mut app, EditorAction::Redo);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/formatting").await;
            server.respond(req["id"].as_i64().unwrap(), json!(null));
            handle_next(&mut app, is_lsp).await;
            assert!(app.notifications.iter().any(|n| n.text == "a.rs is already formatted"));

            // A [format] command wins over the server.
            app.editor.format.commands.insert("rust".into(), vec!["tr".into(), "a-z".into(), "A-Z".into()]);
            act(&mut app, EditorAction::Format);
            handle_next(&mut app, formatted).await;
            assert_eq!(text(&app), PRETTY.to_uppercase());
            app.lsp_sync();
            assert!(sent(&app, &mut server).await.iter().all(|m| m["method"] != "textDocument/formatting"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_waits_for_the_server_and_writes_the_formatted_text() {
            let (mut app, mut server, dir, path) = setup("format-lsp-save", true).await;
            // Edited (dirty) back to the text the edits are for.
            act(&mut app, EditorAction::InsertText(" ".into()));
            act(&mut app, EditorAction::Backspace);
            act(&mut app, EditorAction::Save);
            let req = server.recv("textDocument/formatting").await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), UGLY, "not written before the answer");
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), PRETTY);
            assert!(!app.editor.active_buffer().unwrap().dirty());
            assert!(warnings(&app).is_empty(), "{:?}", warnings(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_server_that_does_not_answer_in_time_saves_unformatted() {
            let (mut app, mut server, dir, path) = setup("format-lsp-timeout", true).await;
            app.config.files.hot_exit = false;
            act(&mut app, EditorAction::InsertText("// x\n".into()));
            act(&mut app, EditorAction::Save);
            let req = server.recv("textDocument/formatting").await;
            let late = Duration::from_millis(app.config.lsp.request_timeout_ms);
            app.format_timeout(Instant::now() + late);
            let saved = format!("// x\n{UGLY}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
            assert!(!app.editor.active_buffer().unwrap().dirty());
            assert_eq!(warnings(&app), ["Format a.rs: rust-analyzer: no answer in 5 s; saved unformatted"]);
            assert_eq!(server.recv("$/cancelRequest").await["params"]["id"], req["id"]);
            // The late answer changes nothing.
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), saved);
            // Quitting with unsaved edits saves at once, without the server.
            act(&mut app, EditorAction::InsertText("y".into()));
            app.perform(Action::App(crate::actions::AppAction::Quit));
            let d = app.dialog.take().unwrap();
            app.finish_dialog(d.id, crate::ui::dialog::DialogResult::Button(0));
            assert!(app.should_quit && app.format.jobs.is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("// x\ny{UGLY}"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn without_a_formatter_save_writes_at_once_and_format_says_so() {
            let (mut app, mut server, dir, path) = setup("format-lsp-none", false).await;
            act(&mut app, EditorAction::InsertText("x".into()));
            act(&mut app, EditorAction::Save);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("x{UGLY}"));
            assert!(warnings(&app).is_empty(), "{:?}", warnings(&app));
            act(&mut app, EditorAction::Format);
            assert_eq!(
                warnings(&app),
                [
                    "No formatter for rust files: add `rust = [...]` under [format] in config.toml (rust-analyzer does not support formatting)"
                ]
            );
            assert!(app.format.jobs.is_empty());
            app.lsp_sync();
            assert!(sent(&app, &mut server).await.iter().all(|m| m["method"] != "textDocument/formatting"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_formatter_registered_later_formats_until_unregistered() {
            use crate::app::lsp_nav::{FORMATTING, RENAME};
            let (mut app, mut server, dir, _) = setup("format-lsp-dynamic", false).await;
            let id = app.editor.active_buffer().unwrap().id;
            assert_eq!(app.lsp_check(id, FORMATTING), Err("rust-analyzer does not support formatting".into()));
            let selector = json!([{"language": "rust", "scheme": "file", "pattern": "**/*.rs"}]);
            let fmt = json!({"id": "fmt", "method": "textDocument/formatting", "registerOptions": {"documentSelector": selector}});
            server.request(1, "client/registerCapability", json!({"registrations": [fmt]}));
            handle_next(&mut app, is_lsp).await;
            assert_eq!(server.response(1).await["result"], serde_json::Value::Null);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/formatting").await;
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), PRETTY);

            // A registration for another language does not apply.
            let py =
                json!({"id": "py", "method": "textDocument/rename", "registerOptions": {"documentSelector": [{"language": "python"}]}});
            server.request(2, "client/registerCapability", json!({"registrations": [py]}));
            handle_next(&mut app, is_lsp).await;
            assert_eq!(server.response(2).await["result"], serde_json::Value::Null);
            assert!(app.lsp_check(id, RENAME).is_err());

            server.request(
                3,
                "client/unregisterCapability",
                json!({"unregisterations": [{"id": "fmt", "method": "textDocument/formatting"}]}),
            );
            handle_next(&mut app, is_lsp).await;
            assert_eq!(server.response(3).await["result"], serde_json::Value::Null);
            assert_eq!(app.lsp_check(id, FORMATTING), Err("rust-analyzer does not support formatting".into()));
            act(&mut app, EditorAction::Format);
            assert!(warnings(&app).iter().any(|w| w.starts_with("No formatter for rust files")), "{:?}", warnings(&app));
            app.lsp_sync();
            assert!(sent(&app, &mut server).await.iter().all(|m| m["method"] != "textDocument/formatting"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        fn pos(line: u32, character: u32) -> serde_json::Value {
            json!({"line": line, "character": character})
        }

        fn select(app: &mut App, sels: Vec<Selection>) {
            app.editor.active_buffer_mut().unwrap().view.sels = Selections::new(sels, 0);
        }

        #[tokio::test]
        async fn the_server_formats_only_the_selection() {
            let (mut app, mut server, dir, _) = setup_with("format-lsp-range", true, true).await;
            // Line 1, `x( 1,2 );\n`.
            select(&mut app, vec![Selection::new(8, 18)]);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/rangeFormatting").await;
            assert_eq!(req["params"]["range"], json!({"start": pos(1, 0), "end": pos(2, 0)}));
            assert_eq!(req["params"]["options"], json!({"tabSize": 4, "insertSpaces": true}));
            assert!(req["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/a.rs"));
            let line1: Vec<_> = edits().as_array().unwrap()[1..].to_vec();
            server.respond(req["id"].as_i64().unwrap(), json!(line1));
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), "fn a(){\n    x(1, 2);\n}\n");
            act(&mut app, EditorAction::Undo);
            assert_eq!(text(&app), UGLY, "one undo step");

            // No selection: the whole file.
            select(&mut app, vec![Selection::point(0)]);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/formatting").await;
            assert!(req["params"]["range"].is_null());
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), PRETTY);
            act(&mut app, EditorAction::Undo);

            // Several selections: the span from the first to the last.
            select(&mut app, vec![Selection::new(0, 3), Selection::new(9, 12)]);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/rangeFormatting").await;
            assert_eq!(req["params"]["range"], json!({"start": pos(0, 0), "end": pos(1, 4)}));
            server.respond(req["id"].as_i64().unwrap(), json!(null));
            handle_next(&mut app, is_lsp).await;
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn without_range_support_the_whole_file_is_formatted() {
            let (mut app, mut server, dir, _) = setup_with("format-lsp-no-range", true, false).await;
            select(&mut app, vec![Selection::new(8, 18)]);
            act(&mut app, EditorAction::Format);
            let req = server.recv("textDocument/formatting").await;
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), PRETTY);
            app.lsp_sync();
            assert!(sent(&app, &mut server).await.iter().all(|m| m["method"] != "textDocument/rangeFormatting"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_pending_save_makes_a_selection_format_the_whole_file() {
            let (mut app, mut server, dir, path) = setup_with("format-lsp-range-save", true, true).await;
            act(&mut app, EditorAction::InsertText(" ".into()));
            act(&mut app, EditorAction::Backspace);
            act(&mut app, EditorAction::Save);
            let first = server.recv("textDocument/formatting").await;
            select(&mut app, vec![Selection::new(8, 18)]);
            act(&mut app, EditorAction::Format);
            assert_eq!(server.recv("$/cancelRequest").await["params"]["id"], first["id"]);
            let req = server.recv("textDocument/formatting").await;
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(text(&app), PRETTY);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), PRETTY);
            app.lsp_sync();
            assert!(sent(&app, &mut server).await.iter().all(|m| m["method"] != "textDocument/rangeFormatting"));
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Answer the Save As prompt for the active buffer with `to`.
        fn save_as(app: &mut App, to: &str) {
            act(app, EditorAction::SaveAs);
            let d = app.dialog.take().expect("Save As prompt");
            app.finish_dialog(d.id, crate::ui::dialog::DialogResult::Text(to.into()));
        }

        #[tokio::test]
        async fn save_as_formats_through_the_new_documents_server() {
            let (mut app, mut server, dir, _) = setup("format-lsp-save-as", true).await;
            act(&mut app, EditorAction::InsertText(" ".into()));
            act(&mut app, EditorAction::Backspace);
            save_as(&mut app, "b.rs");
            let b = app.workspace.root.join("b.rs");
            assert_eq!(std::fs::read_to_string(&b).unwrap(), UGLY, "written first");
            let close = server.recv("textDocument/didClose").await;
            assert!(close["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/a.rs"));
            let open = server.recv("textDocument/didOpen").await;
            assert!(open["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/b.rs"));
            let req = server.recv("textDocument/formatting").await;
            assert!(req["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/b.rs"));
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(std::fs::read_to_string(&b).unwrap(), PRETTY);
            assert_eq!(text(&app), PRETTY);
            assert!(!app.editor.active_buffer().unwrap().dirty());
            assert!(warnings(&app).is_empty(), "{:?}", warnings(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }

        fn started(m: &AppMsg) -> bool {
            matches!(m, AppMsg::Lsp(crate::lsp::LspMsg::Started { .. }))
        }

        /// `name` open (not yet started server) with `text` edited back to
        /// itself, saves formatting.
        fn starting(name: &str, file: &str) -> (App, tokio::sync::mpsc::UnboundedReceiver<FakeServer>, std::path::PathBuf) {
            let (mut app, dir) = test_app(name);
            let mut caps = incremental();
            caps["documentFormattingProvider"] = json!(true);
            let servers = with_fake_servers(&mut app, caps);
            app.editor.format.on_save = true;
            load(&mut app, file, UGLY);
            act(&mut app, EditorAction::InsertText(" ".into()));
            act(&mut app, EditorAction::Backspace);
            (app, servers, dir)
        }

        #[tokio::test]
        async fn a_save_waits_for_a_starting_server_and_formats() {
            let (mut app, mut servers, dir) = starting("format-lsp-starting", "a.rs");
            let path = app.workspace.root.join("a.rs");
            act(&mut app, EditorAction::Save);
            let mut server = servers.try_recv().expect("the save started the server");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), UGLY, "not written while waiting");
            assert!(app.editor.active_buffer().unwrap().dirty());
            assert!(app.format.running(None));
            handle_next(&mut app, started).await;
            let req = server.recv("textDocument/formatting").await;
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), PRETTY);
            assert!(!app.editor.active_buffer().unwrap().dirty());
            assert!(warnings(&app).is_empty(), "{:?}", warnings(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_server_that_does_not_start_in_time_saves_unformatted() {
            let (mut app, mut servers, dir) = starting("format-lsp-starting-late", "a.rs");
            let path = app.workspace.root.join("a.rs");
            act(&mut app, EditorAction::InsertText("// x\n".into()));
            act(&mut app, EditorAction::Save);
            let _server = servers.try_recv().expect("started");
            app.format_timeout(Instant::now());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), UGLY, "still waiting before the deadline");
            let late = Duration::from_millis(app.config.lsp.request_timeout_ms + 1);
            app.format_timeout(Instant::now() + late);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("// x\n{UGLY}"));
            assert!(!app.editor.active_buffer().unwrap().dirty());
            assert_eq!(warnings(&app), ["Format a.rs: rust-analyzer: not started in 5 s; saved unformatted"]);
            assert!(app.format.jobs.is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_as_to_a_new_language_waits_for_its_server() {
            let (mut app, mut servers, dir) = starting("format-lsp-starting-save-as", "notes.txt");
            assert!(servers.try_recv().is_err(), "no server for text");
            save_as(&mut app, "x.rs");
            let x = app.workspace.root.join("x.rs");
            let mut server = servers.try_recv().expect("x.rs starts the server");
            assert_eq!(std::fs::read_to_string(&x).unwrap(), UGLY, "written first");
            handle_next(&mut app, started).await;
            let req = server.recv("textDocument/formatting").await;
            assert!(req["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/x.rs"));
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(std::fs::read_to_string(&x).unwrap(), PRETTY);
            assert_eq!(text(&app), PRETTY);
            assert!(warnings(&app).is_empty(), "{:?}", warnings(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn a_second_save_as_during_a_pending_format_formats_too() {
            let (mut app, mut servers, dir) = starting("format-lsp-starting-twice", "notes.txt");
            save_as(&mut app, "b.rs");
            let mut server = servers.try_recv().expect("b.rs starts the server");
            assert!(app.format.running(None));
            // The buffer is clean now; the format of b.rs still waits.
            save_as(&mut app, "c.rs");
            let c = app.workspace.root.join("c.rs");
            assert_eq!(std::fs::read_to_string(&c).unwrap(), UGLY);
            handle_next(&mut app, started).await;
            let req = server.recv("textDocument/formatting").await;
            assert!(req["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/c.rs"));
            server.respond(req["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            assert_eq!(std::fs::read_to_string(&c).unwrap(), PRETTY);
            assert_eq!(std::fs::read_to_string(app.workspace.root.join("b.rs")).unwrap(), UGLY, "the first copy stays as written");
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn save_as_cancels_the_servers_format_in_flight() {
            let (mut app, mut server, dir, path) = setup("format-lsp-save-as-cancel", true).await;
            act(&mut app, EditorAction::InsertText(" ".into()));
            act(&mut app, EditorAction::Backspace);
            act(&mut app, EditorAction::Save);
            let first = server.recv("textDocument/formatting").await;
            save_as(&mut app, "b.rs");
            assert_eq!(server.recv("$/cancelRequest").await["params"]["id"], first["id"]);
            let second = server.recv("textDocument/formatting").await;
            assert!(second["params"]["textDocument"]["uri"].as_str().unwrap().ends_with("/b.rs"));
            // The late answer for a.rs changes nothing.
            server.respond(first["id"].as_i64().unwrap(), edits());
            handle_next(&mut app, is_lsp).await;
            let b = app.workspace.root.join("b.rs");
            assert_eq!(text(&app), UGLY);
            assert_eq!(std::fs::read_to_string(&b).unwrap(), UGLY);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), UGLY);
            // No answer for b.rs: the file stays as Save As wrote it.
            std::fs::remove_file(&b).unwrap();
            let late = Duration::from_millis(app.config.lsp.request_timeout_ms);
            app.format_timeout(Instant::now() + late);
            assert_eq!(warnings(&app), ["Format b.rs: rust-analyzer: no answer in 5 s; saved unformatted"]);
            assert!(!b.exists(), "not written again");
            assert!(!app.editor.active_buffer().unwrap().dirty());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;
    use crate::actions::{Action, EditorAction};
    use crate::app::tests::{handle_next, load, test_app};
    use crate::editor::format::short_command;
    use crate::editor::selection::{Selection, Selections};
    use crate::event::Level;
    use crate::ui::dialog::{DialogKind, DialogResult};

    fn piped(m: &AppMsg) -> bool {
        matches!(m, AppMsg::Piped { .. })
    }

    fn text(app: &App) -> String {
        app.editor.active_buffer().unwrap().text()
    }

    fn open(name: &str, file: &str, text: &str) -> (App, std::path::PathBuf) {
        let (mut app, dir) = test_app(name);
        load(&mut app, file, text);
        app.focus.set(PanelId::Editor);
        (app, dir)
    }

    fn select(app: &mut App, ranges: &[(usize, usize)]) {
        let sels = ranges.iter().map(|&(a, h)| Selection::new(a, h)).collect();
        app.editor.active_buffer_mut().unwrap().view.sels = Selections::new(sels, 0);
    }

    /// Open the prompt and answer it with `cmd`.
    fn run_pipe(app: &mut App, cmd: &str) {
        app.perform(Action::Editor(EditorAction::PipeSelection));
        let d = app.dialog.take().expect("the prompt opens");
        assert!(matches!(d.id, DialogId::PipeSelection(_)));
        app.finish_dialog(d.id, DialogResult::Text(cmd.into()));
    }

    fn texts(app: &App, level: Level) -> Vec<String> {
        app.notifications.iter().filter(|n| n.level == level && !n.text.starts_with("Terminal")).map(|n| n.text.clone()).collect()
    }

    fn undo_len(app: &App) -> usize {
        app.editor.active_buffer().unwrap().undo.len()
    }

    #[tokio::test]
    async fn pipe_sorts_the_selection_as_one_undo_step() {
        let (mut app, dir) = open("pipe-sort", "a.txt", "c\nb\na\nz\n");
        select(&mut app, &[(0, 6)]);
        run_pipe(&mut app, "sort");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "a\nb\nc\nz\n");
        app.perform(Action::Editor(EditorAction::Undo));
        assert_eq!(text(&app), "c\nb\na\nz\n");
        assert_eq!(app.format.pipe_history, ["sort"]);
        app.perform(Action::Editor(EditorAction::PipeSelection));
        let d = app.dialog.take().unwrap();
        let DialogKind::Input { input, .. } = &d.kind else { panic!() };
        assert_eq!(input.text, "sort");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_without_selection_takes_each_caret_line() {
        let (mut app, dir) = open("pipe-lines", "a.txt", "ab\ncd\nef\n");
        select(&mut app, &[(0, 0), (6, 6)]);
        run_pipe(&mut app, "tr a-z A-Z");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "AB\ncd\nEF\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_fits_the_output_to_the_input_line_break() {
        // A caret line keeps its break; a selection inside a line gets none.
        let (mut app, dir) = open("pipe-fit", "a.txt", "ab\ncd\n");
        run_pipe(&mut app, "printf X");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "X\ncd\n");
        select(&mut app, &[(2, 4)]);
        run_pipe(&mut app, "echo Y");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "X\nY\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_several_selections() {
        let (mut app, dir) = open("pipe-multi", "a.txt", "x one\nx two\n");
        select(&mut app, &[(0, 1), (6, 7)]);
        run_pipe(&mut app, "tr x Y");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "Y one\nY two\n");
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, dir) = open("pipe-multi-fail", "a.txt", "x\ny\n");
        select(&mut app, &[(0, 1), (2, 3)]);
        let cmd = r#"read l; [ "$l" = x ] && echo X || { echo nope >&2; exit 1; }"#;
        run_pipe(&mut app, cmd);
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "x\ny\n");
        assert_eq!(texts(&app, Level::Warn), [format!("Pipe `{}`: selection 2 of 2: sh: nope", short_command(cmd))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_failure_leaves_the_buffer() {
        let (mut app, dir) = open("pipe-fail", "a.txt", "abc\n");
        run_pipe(&mut app, "false");
        handle_next(&mut app, piped).await;
        run_pipe(&mut app, "echo bad >&2; exit 3");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "abc\n");
        assert_eq!(texts(&app, Level::Warn), ["Pipe `false`: sh failed (exit status: 1)", "Pipe `echo bad >&2; exit 3`: sh: bad"]);
        assert_eq!(undo_len(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_timeout() {
        let (mut app, dir) = open("pipe-timeout", "a.txt", "abc\n");
        app.editor.format.timeout_ms = 300;
        let start = std::time::Instant::now();
        run_pipe(&mut app, "sleep 5");
        handle_next(&mut app, piped).await;
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(texts(&app, Level::Warn), ["Pipe `sleep 5`: sh did not finish within 300 ms"]);
        assert_eq!(text(&app), "abc\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_drops_stale_results() {
        let (mut app, dir) = open("pipe-stale", "a.txt", "abc\n");
        let cmd = "sleep 0.3; tr a-z A-Z";
        run_pipe(&mut app, cmd);
        app.perform(Action::Editor(EditorAction::InsertText("x".into())));
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "xabc\n", "the edit stays, nothing is uppercased");
        assert_eq!(texts(&app, Level::Warn), [format!("a.txt changed while `{cmd}` ran; nothing replaced")]);

        run_pipe(&mut app, "sleep 2; echo old");
        let (generation, seq, id) = {
            let (id, job) = app.format.pipes.iter().next().unwrap();
            (app.workspace.generation, job.seq, *id)
        };
        let notes = app.notifications.len();
        let msg = |generation, seq| AppMsg::Piped { generation, id, seq, result: Ok(vec!["Z\n".into()]) };
        app.handle_msg(msg(generation, seq - 1));
        app.handle_msg(msg(generation + 1, seq));
        assert_eq!(text(&app), "xabc\n");
        assert_eq!(app.notifications.len(), notes, "no toast");
        assert_eq!(app.format.pipes.len(), 1, "the dropped answers did not end the run");

        let old = app.format.pipes.values().next().unwrap().task.clone();
        run_pipe(&mut app, "echo new");
        assert_eq!(app.format.pipes.len(), 1, "the old run is replaced");
        for _ in 0..100 {
            if old.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(old.is_finished(), "the old run is aborted, not left to finish its `sleep 2`");
        handle_next(&mut app, piped).await;
        assert_eq!(text(&app), "new\n");
        assert!(app.format.pipes.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pipe_refusals() {
        let (mut app, dir) = open("pipe-refuse", "a.txt", "abc\n");
        app.editor.active_buffer_mut().unwrap().read_only = true;
        app.perform(Action::Editor(EditorAction::PipeSelection));
        assert!(app.dialog.is_none());
        let toasts: Vec<String> = app.toasts.items().iter().map(|t| t.text.clone()).collect();
        assert!(toasts.contains(&"Pipe Through Command needs a writable editor".to_string()), "{toasts:?}");
        app.editor.active_buffer_mut().unwrap().read_only = false;

        app.format.pipe_history = vec!["sort".into()];
        let id = app.editor.active_buffer().unwrap().id;
        app.finish_dialog(DialogId::PipeSelection(id), DialogResult::Text("   ".into()));
        assert!(app.format.pipes.is_empty());
        assert_eq!(app.format.pipe_history, ["sort"]);

        run_pipe(&mut app, "sleep 5");
        assert_eq!(app.format.pipes.len(), 1);
        app.format.abort_all();
        assert!(app.format.pipes.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
