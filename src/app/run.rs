//! Run tasks (`run.pick`, `run.select`, `run.rerun`, `run.stop`): one at a time, each in
//! its own process group, output streamed into the Run window. Starting a
//! task while one runs kills the old one first; quitting and switching
//! roots kill it too, and so does dropping the app.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::App;
use crate::actions::PaletteKind;
use crate::event::{AppMsg, Level};
use crate::run::caret::{self, RustTest};
use crate::run::matcher::{Matcher, RunLine};
use crate::run::panel::Status;
use crate::run::process::{self, RunEnd, RunGate, Spec};
use crate::run::testing::{Runner, rerun_failed};
use crate::run::{MatcherKind, Origin, RunTask, TaskCommand};
use crate::ui::focus::{PanelId, ToolWindowId};
use crate::ui::palette::Source;
use crate::util::proc::kill_group;
use crate::util::seq::{Applied, is_newest};
use crate::util::text::quote_word;

/// The process words to start and the command shown in the Run window. A
/// word-list command whose output is read as tests gets the flag its runner
/// needs (`-v`, `--reporter=tap-flat`); a shell string is never rewritten.
fn spawn_argv(task: &RunTask) -> (Vec<String>, String) {
    let argv = task.argv();
    if task.matcher_kind() == MatcherKind::Tests
        && matches!(task.command, TaskCommand::Argv(_))
        && let Some(r) = Runner::detect(task)
    {
        let argv = r.prepare(argv);
        let shown = argv.iter().map(|w| quote_word(w)).collect::<Vec<_>>().join(" ");
        return (argv, shown);
    }
    (argv, task.display())
}

/// The bytes a run got on stdin. They may hold secrets (request headers), so `Debug` prints the length only.
#[derive(Clone, Default)]
pub(crate) struct StdinBytes(Vec<u8>);

impl std::fmt::Debug for StdinBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StdinBytes({} bytes)", self.0.len())
    }
}

impl From<Vec<u8>> for StdinBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

#[derive(Debug, Default)]
pub struct RunState {
    /// Runs started so far; output of any but the current one is dropped.
    pub(crate) seq: u64,
    job: Option<Job>,
    /// What `run.rerun` starts.
    pub(crate) last: Option<RunTask>,
    /// The bytes `last` got on stdin; Rerun sends them again.
    last_input: Option<StdinBytes>,
    /// Run id of the SCIP build (`run.build_scip_index` or its Rerun); only its clean exit reloads the index.
    pub(crate) scip_run: Option<u64>,
    /// `last` is the SCIP build, so Rerun marks its run.
    pub(crate) last_is_scip: bool,
    /// The picker's tasks from the last load, and the loads' order.
    pub(crate) tasks: Vec<RunTask>,
    tasks_requested: u64,
    tasks_seq: Applied,
    /// The Run window's selected configuration, by name: the last one
    /// picked, kept in the session.
    pub(crate) selected: Option<String>,
    /// A task list has arrived for this root.
    tasks_loaded: bool,
    /// `run.run_selected` waits for the list.
    run_selected_pending: bool,
    /// The dropdown waits for the list: its anchor.
    menu_pending: Option<(u16, u16)>,
    /// The launch.json warnings of the last list; only new ones are toasted.
    launch_warned: Vec<String>,
}

#[derive(Debug)]
struct Job {
    run: u64,
    name: String,
    /// The process group; 0 once its leader was reaped.
    pid: Arc<AtomicU32>,
    task: tokio::task::AbortHandle,
    /// The gauge over the output lines on their way to the panel; `run_output` gives their charge back.
    gate: Arc<RunGate>,
    /// `run.stop` killed it.
    stopped: bool,
}

impl Job {
    fn kill(&self) {
        kill_group(self.pid.load(Ordering::SeqCst));
    }
}

impl RunState {
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn current_id(&self) -> Option<u64> {
        self.job.as_ref().map(|j| j.run)
    }

    /// A loaded task list without the background load, for tests that draw.
    #[cfg(test)]
    pub(crate) fn set_loaded_tasks(&mut self, tasks: Vec<RunTask>) {
        self.tasks = tasks;
        self.tasks_loaded = true;
    }

    /// The running task's name.
    pub fn running_name(&self) -> Option<&str> {
        self.job.as_ref().map(|j| j.name.as_str())
    }

    /// A running job without a process (pid 0, so kill does nothing), for
    /// tests of the running state. Needs a tokio runtime.
    #[cfg(test)]
    pub(crate) fn fake_running(&mut self, name: &str) {
        self.seq += 1;
        let task = tokio::spawn(std::future::pending::<()>()).abort_handle();
        self.job = Some(Job {
            run: self.seq,
            name: name.to_string(),
            pid: Arc::new(AtomicU32::new(0)),
            task,
            gate: Arc::new(RunGate::new(process::MAX_QUEUED)),
            stopped: false,
        });
    }

    /// `run.stop` was pressed on the running job (the exit may not have arrived).
    #[cfg(test)]
    pub(crate) fn stop_requested(&self) -> bool {
        self.job.as_ref().is_some_and(|j| j.stopped)
    }

    /// The running task's process group id, if any.
    #[cfg(test)]
    pub fn pid(&self) -> Option<u32> {
        self.job.as_ref().map(|j| j.pid.load(Ordering::SeqCst)).filter(|p| *p != 0)
    }

    /// Kill the running task's process group and forget it: its remaining
    /// output and exit are dropped (quit, root switch, a new run).
    pub(crate) fn kill(&mut self) {
        if let Some(job) = self.job.take() {
            job.kill();
            job.task.abort();
        }
    }
}

impl Drop for RunState {
    fn drop(&mut self) {
        self.kill();
    }
}

impl App {
    /// Start `task` in the Run window, killing a task that still runs.
    pub(crate) fn run_task(&mut self, task: RunTask) {
        self.run_task_with_input(task, None);
    }

    /// [`Self::run_task`], with `input` written to the task's stdin and then closed.
    pub(crate) fn run_task_with_input(&mut self, task: RunTask, input: Option<Vec<u8>>) {
        if task.origin == Origin::LaunchJson {
            self.notify(Level::Info, format!("'{}' comes from .vscode/launch.json and can only be debugged: Run > Debug", task.name));
            return;
        }
        self.run.kill();
        let root = self.workspace.root.clone();
        let cwd = match task.cwd.as_deref() {
            Some(d) if !d.is_empty() => root.join(d),
            _ => root.clone(),
        };
        let (argv, shown) = spawn_argv(&task);
        self.run_panel.start(&task.name, &shown, task.matcher_kind() == MatcherKind::Tests);
        self.show_run_window();
        self.run.last = Some(task.clone());
        self.run.last_is_scip = false;
        self.run.last_input = input.clone().map(StdinBytes::from);
        let matcher_kind = task.matcher_kind();
        let spec = Spec { argv, cwd: cwd.clone(), env: task.env.into_iter().collect() };
        tracing::debug!("running {:?} in {}", spec.argv, cwd.display());
        let started = if cwd.is_dir() {
            process::spawn_with_input(&spec, input).map_err(|e| format!("cannot run {}: {e}", spec.argv.first().map_or("", |s| s.as_str())))
        } else {
            Err(format!("{} is not a directory", cwd.display()))
        };
        let spawned = match started {
            Ok(s) => s,
            Err(e) => {
                self.run_panel.finish(Status::Failed(e.clone()));
                self.notify(Level::Error, format!("Run {}: {e}", task.name));
                return;
            }
        };
        self.run.seq += 1;
        let run = self.run.seq;
        let pid = Arc::new(AtomicU32::new(spawned.pid));
        let matcher = match matcher_kind {
            MatcherKind::Plain => None,
            _ => Some(Matcher::new(&cwd, &root)),
        };
        let (generation, tx) = (self.workspace.generation, self.bus_tx.clone());
        let gate = Arc::new(RunGate::new(process::MAX_QUEUED));
        let handle = tokio::spawn(process::drive(spawned, matcher, gate.clone(), generation, run, tx, pid.clone()));
        self.run.job = Some(Job { run, name: task.name, pid, task: handle.abort_handle(), gate, stopped: false });
    }

    /// Show the Run window; it takes the focus only from the window it
    /// replaces.
    fn show_run_window(&mut self) {
        if self.layout.is_visible(ToolWindowId::Run) {
            return;
        }
        self.layout.show(ToolWindowId::Run);
        if self.focus.current.tool_window().is_some_and(|tw| !self.layout.is_visible(tw)) {
            self.focus.set(PanelId::Run);
        }
    }

    /// `run.rerun`: the last task, or the picker when nothing ran yet.
    pub(super) fn rerun(&mut self) {
        match self.run.last.clone() {
            Some(task) => {
                let input = self.run.last_input.clone().map(|b| b.0);
                let scip = self.run.last_is_scip;
                self.run_task_with_input(task, input);
                if scip {
                    self.run.last_is_scip = true;
                    self.run.scip_run = self.run.current_id();
                }
            }
            None => self.open_palette(PaletteKind::RunTasks),
        }
    }

    /// `run.rerun_failed`: the last task again, for its failed tests only.
    pub(super) fn rerun_failed_run(&mut self) {
        let Some(task) = self.run.last.clone() else { return self.notify(Level::Info, "Nothing has run yet") };
        let Some(tests) = self.run_panel.tests() else { return self.notify(Level::Info, "The last run has no test results") };
        match rerun_failed(&task, tests) {
            Ok(t) => self.run_task(t),
            Err(e) => self.notify(Level::Info, e),
        }
    }

    /// `run.test_at_caret`: run the test around the caret of the active editor.
    pub(super) fn run_test_at_caret(&mut self) {
        match self.test_at_caret_task() {
            Ok(task) => {
                if let Some(b) = self.editor.active_buffer().filter(|b| b.dirty()) {
                    let name = b.path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.notify(Level::Info, format!("Running the saved version of {name}"));
                }
                self.run_task(task);
            }
            Err(e) => self.notify(Level::Info, e),
        }
    }

    /// The task that runs the test around the caret; reads `package.json` for JavaScript, nothing else.
    pub(crate) fn test_at_caret_task(&mut self) -> Result<RunTask, String> {
        const SUPPORTED: &str = "Run Test at Caret supports Rust, Python, JavaScript and TypeScript";
        self.caret_test("Run Test at Caret", &["rust", "python", "javascript", "typescript", "tsx"], SUPPORTED).map(|(t, _)| t)
    }

    /// The test around the caret as a task, for the languages in `langs` (`unsupported` is the refusal for any
    /// other). For Rust, also the `RustTest` the task was made from.
    pub(super) fn caret_test(&mut self, feature: &str, langs: &[&str], unsupported: &str) -> Result<(RunTask, Option<RustTest>), String> {
        let root = self.workspace.root.clone();
        // Edits reparse at once, a freshly opened file waits for its first frame.
        if let Some(b) = self.editor.active_buffer_mut()
            && let rope = b.rope().clone()
            && let Some(s) = &mut b.syntax
        {
            s.reparse(&rope);
        }
        let saved = || format!("{feature} needs a saved file");
        let b = self.editor.active_buffer().ok_or_else(saved)?;
        let file = b.path.clone().ok_or_else(saved)?;
        let lang = b.language().map_or("", |l| l.name);
        if !langs.contains(&lang) {
            return Err(unsupported.into());
        }
        let caret = b.view.sels.primary().head;
        let tree = b.syntax.as_ref().and_then(|s| s.tree_at_char(b.rope(), caret));
        let byte = b.rope().char_to_byte(caret.min(b.rope().len_chars()));
        let none = || "No test at the caret".to_string();
        let tree = tree.ok_or_else(none)?;
        let (found, command, rust) = match lang {
            "rust" => {
                let f = caret::rust_test_at(tree, b.rope(), byte).ok_or_else(none)?;
                let t = caret::rust_test(&file, &root, &f);
                let c = (t.dir.clone(), t.command());
                (f, c, Some(t))
            }
            "python" => {
                let f = caret::python_test_at(tree, b.rope(), byte).ok_or_else(none)?;
                let c = caret::python_command(&file, &root, &f);
                (f, c, None)
            }
            _ => {
                let f = caret::js_test_at(tree, b.rope(), byte).ok_or_else(none)?;
                let c = caret::js_command(&file, &root, &f)?;
                (f, c, None)
            }
        };
        let (cwd, argv) = command;
        let cwd = match cwd.strip_prefix(&root) {
            Ok(rel) if rel.as_os_str().is_empty() => None,
            Ok(rel) => Some(rel.to_string_lossy().into_owned()),
            Err(_) => Some(cwd.to_string_lossy().into_owned()),
        };
        let task = RunTask {
            name: format!("Test {}", found.names.join("::")),
            command: TaskCommand::Argv(argv),
            cwd,
            env: Default::default(),
            args: Vec::new(),
            matcher: None,
            origin: Origin::Detected,
        };
        Ok((task, rust))
    }

    /// `run.stop`: kill the task's process group; the exit still arrives.
    pub(super) fn stop_run(&mut self) {
        match &mut self.run.job {
            Some(job) => {
                job.stopped = true;
                job.kill();
            }
            None => self.notify(Level::Info, "No task is running"),
        }
    }

    fn current_run(&self, generation: u64, run: u64) -> bool {
        generation == self.workspace.generation && self.run.job.as_ref().is_some_and(|j| j.run == run)
    }

    pub(super) fn run_output(&mut self, generation: u64, run: u64, lines: Vec<RunLine>) {
        if !self.current_run(generation, run) {
            tracing::debug!("dropping output of an old run");
            return;
        }
        if let Some(job) = &self.run.job {
            job.gate.release(&lines);
        }
        self.run_panel.push(lines);
    }

    /// A task ended: show its status, and notify once when it failed.
    pub(super) fn run_exited(&mut self, generation: u64, run: u64, end: RunEnd) {
        if !self.current_run(generation, run) {
            tracing::debug!("dropping the exit of an old run");
            return;
        }
        let Some(job) = self.run.job.take() else { return };
        let status = match end {
            RunEnd::Code(c) => Status::Exited(c),
            RunEnd::Signal(_) if job.stopped => Status::Stopped,
            RunEnd::Signal(s) => Status::Signal(s),
            RunEnd::Failed(e) => Status::Failed(e),
        };
        let name = &job.name;
        match &status {
            Status::Exited(0) | Status::Stopped | Status::Running => {}
            Status::Exited(c) => self.notify(Level::Error, format!("Run {name} failed with exit code {c}")),
            Status::Signal(s) => self.notify(Level::Error, format!("Run {name} was killed by signal {s}")),
            Status::Failed(e) => self.notify(Level::Error, format!("Run {name}: {e}")),
        }
        let built = self.run.scip_run == Some(run) && status == Status::Exited(0);
        if self.run.scip_run == Some(run) {
            self.run.scip_run = None;
        }
        self.run_panel.finish(status);
        if built {
            self.scip_built();
        }
    }

    /// Load the picker's tasks off the main thread (they read project files).
    pub(crate) fn load_run_tasks(&mut self) {
        self.run.tasks_requested += 1;
        let seq = self.run.tasks_requested;
        let (root, generation, tx) = (self.workspace.root.clone(), self.workspace.generation, self.bus_tx.clone());
        let configured = self.config.run.all();
        tokio::task::spawn_blocking(move || {
            let (mut tasks, error) = crate::run::load_tasks(&root, &configured);
            let imported = crate::dap::launch_json::load(&root, &|k| std::env::var(k).ok());
            crate::dap::launch_json::append_tasks(&mut tasks, &imported.entries);
            let mut warnings = crate::run::project_warnings(&root);
            warnings.extend(imported.warnings);
            let _ = tx.send(AppMsg::RunTasks { generation, seq, tasks, error, warnings });
        });
    }

    pub(super) fn run_tasks_loaded(
        &mut self,
        generation: u64,
        seq: u64,
        tasks: Vec<RunTask>,
        error: Option<String>,
        warnings: Vec<String>,
    ) {
        // Any list newer than the last applied one applies (Applied); only the newest request's answer
        // settles the pending run and menu (is_newest).
        if generation != self.workspace.generation || !self.run.tasks_seq.accept(seq) {
            tracing::debug!("dropping a stale task list");
            return;
        }
        self.run.tasks_loaded = true;
        self.run.tasks = tasks;
        if let Some(e) = error {
            self.notify(Level::Warn, e);
        }
        for w in &warnings {
            if !self.run.launch_warned.contains(w) {
                self.notify(Level::Warn, w.clone());
            }
        }
        self.run.launch_warned = warnings;
        let loading = !is_newest(seq, self.run.tasks_requested);
        if let Some(p) = self.palette.as_mut().filter(|p| p.wants(Source::Tasks)) {
            p.set_tasks(self.run.tasks.clone(), loading);
        }
        if is_newest(seq, self.run.tasks_requested) && std::mem::take(&mut self.run.run_selected_pending) {
            self.run_selected();
        }
        if is_newest(seq, self.run.tasks_requested)
            && let Some((x, y)) = self.run.menu_pending.take()
            && !crate::ui::tool_strip::overlay_open(self)
        {
            self.run_config_menu(x, y);
        }
    }

    /// The dropdown under the toolbar's run widget and the Run window's
    /// picker. Waits for the list when it has not loaded yet.
    pub(super) fn run_config_menu(&mut self, x: u16, y: u16) {
        use crate::actions::{Action, RunAction};
        use crate::event::Effect;
        use crate::ui::menu::{ContextMenu, MenuItem};
        if !self.run.tasks_loaded {
            self.run.menu_pending = Some((x, y));
            self.load_run_tasks();
            return;
        }
        let mut items: Vec<MenuItem> =
            self.run.tasks.iter().map(|t| MenuItem::new(t.name.clone(), Action::Run(RunAction::Select(t.name.clone())))).collect();
        if items.is_empty() {
            items.push(MenuItem::new("No Configurations", Action::Run(RunAction::EditConfigs)).enabled(false));
        }
        items.push(MenuItem::separator());
        items.push(MenuItem::new("Edit Configurations…", Action::Run(RunAction::EditConfigs)));
        items.push(MenuItem::new("Rerun Failed Tests", Action::Run(RunAction::RerunFailed)).enabled(self.run_panel.has_failed()));
        items.push(MenuItem::new("Stop", Action::Run(RunAction::Stop)).enabled(self.run.running()));
        self.apply_effects(vec![Effect::ContextMenu(ContextMenu::new(items, x, y).shifted())]);
    }

    /// Make a configuration the selected one; nothing runs.
    pub(super) fn select_run_config(&mut self, name: String) {
        self.run.selected = Some(name);
    }

    /// `run.run_selected`: the selected configuration; the picker when none
    /// is selected or it no longer exists. Waits for the list when it has
    /// not loaded yet.
    pub(super) fn run_selected(&mut self) {
        let Some(name) = self.run.selected.clone() else { return self.open_palette(PaletteKind::RunTasks) };
        if !self.run.tasks_loaded {
            self.run.run_selected_pending = true;
            self.load_run_tasks();
            return;
        }
        match self.run.tasks.iter().find(|t| t.name == name).cloned() {
            Some(t) => self.run_task(t),
            None => {
                self.notify(Level::Warn, format!("Run configuration '{name}' no longer exists"));
                self.open_palette(PaletteKind::RunTasks);
            }
        }
    }

    /// A root switch: the task belongs to the old root.
    pub(crate) fn run_root_changed(&mut self) {
        self.run.kill();
        self.run.last = None;
        self.run.last_input = None;
        self.run.tasks.clear();
        self.run.selected = None;
        self.run.tasks_loaded = false;
        self.run.run_selected_pending = false;
        self.run.menu_pending = None;
        self.run.launch_warned.clear();
        self.run_configs = None;
        self.run_panel.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::actions::{Action, PaletteAction, RunAction};
    use crate::app::tests::{handle_next, test_app};
    use crate::files::watch::Changes;
    use crate::run::matcher::Severity;
    #[cfg(target_os = "linux")]
    use crate::util::process_gone;

    #[tokio::test]
    async fn older_task_list_is_dropped() {
        let (mut app, dir) = test_app("run-older-tasks");
        let g = app.workspace.generation;
        app.run_tasks_loaded(g, 2, vec![], None, vec![]);
        app.run_tasks_loaded(g, 1, vec![], Some("older".into()), vec![]);
        assert_eq!(app.run.tasks_seq.get(), 2);
        assert!(app.notifications.iter().all(|n| !n.text.contains("older")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn shell(name: &str, script: &str) -> RunTask {
        let text = format!("[[run.tasks]]\nname = {name:?}\ncommand = {script:?}\n");
        crate::config::Config::parse(&text).unwrap().run.tasks.remove(0)
    }

    /// Handle run messages until the current run's exit.
    async fn until_exit(app: &mut App) {
        while app.run.running() {
            handle_next(app, |m| matches!(m, AppMsg::RunOutput { .. } | AppMsg::RunExited { .. })).await;
        }
    }

    fn errors(app: &App) -> Vec<String> {
        app.notifications.iter().filter(|n| n.level == Level::Error).map(|n| n.text.clone()).collect()
    }

    /// Wait until `file` has a line and return it.
    async fn read_pid(file: &std::path::Path) -> u32 {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = std::fs::read_to_string(file)
                && s.ends_with('\n')
            {
                return s.trim().parse().unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "no pid in {}", file.display());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)] // RunState has a Drop impl: struct update syntax cannot move out of it
    fn run_state_debug_never_prints_the_input() {
        let input = b"Authorization: Bearer s3cr3t".to_vec();
        let mut run = RunState::default();
        run.last_input = Some(input.into());
        let shown = format!("{run:?}");
        assert!(!shown.contains("s3cr3t"), "the stored input leaked as text: {shown}");
        assert!(!shown.contains("115, 51, 99"), "the stored input leaked as a byte list: {shown}");
    }

    #[tokio::test]
    async fn run_task_with_input_feeds_stdin_and_rerun_repeats_it() {
        let (mut app, dir) = test_app("run-input");
        let texts = |app: &App| app.run_panel.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>();
        app.run_task_with_input(shell("cat", "cat"), Some(b"hi\n".to_vec()));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["hi"], "stdin bytes must reach the child");
        app.perform(Action::Run(RunAction::Rerun));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["hi"], "Rerun must send the same stdin");
        app.run_task(shell("closed", "cat; echo end"));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["end"], "run_task keeps stdin closed");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn prepared_command_shows_in_the_header() {
        let argv = |w: &[&str]| RunTask { command: TaskCommand::Argv(w.iter().map(|s| s.to_string()).collect()), ..shell("t", "x") };
        let (words, shown) = spawn_argv(&argv(&["pytest"]));
        assert_eq!((words, shown.as_str()), (vec!["pytest".to_string(), "-v".into()], "pytest -v"));
        assert_eq!(spawn_argv(&argv(&["npx", "vitest", "run"])).1, "npx vitest run --reporter=tap-flat");
        assert_eq!(spawn_argv(&argv(&["npx", "jest"])).1, "npx jest --verbose");
        assert_eq!(spawn_argv(&argv(&["pytest", "-vv"])).1, "pytest -vv");
        assert_eq!(spawn_argv(&RunTask { matcher: Some(MatcherKind::Problems), ..argv(&["pytest"]) }).1, "pytest");
        assert_eq!(spawn_argv(&shell("t", "pytest tests")).1, "pytest tests");
        assert_eq!(spawn_argv(&argv(&["cargo", "test"])).1, "cargo test");
    }

    #[tokio::test]
    async fn picked_task_streams_output_fails_once_and_jumps_to_the_problem() {
        let (mut app, dir) = test_app("run-task");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn main() {\n    let x = 1;\n}\n").unwrap();
        app.config.run.tasks = vec![shell("check", r#"printf 'Compiling\nerror: x\n --> src/a.rs:2:3\n' >&2; echo done; exit 1"#)];
        app.perform(Action::App(crate::actions::AppAction::OpenPalette(PaletteKind::RunTasks)));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let res = app.palette.as_mut().unwrap().handle_action(&PaletteAction::Accept).unwrap();
        app.finish_palette(res);
        assert!(app.layout.is_visible(ToolWindowId::Run));
        until_exit(&mut app).await;
        let texts: Vec<&str> = app.run_panel.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["Compiling", "error: x", " --> src/a.rs:2:3", "done"], "stderr and stdout in order");
        let problem = &app.run_panel.lines[2];
        assert_eq!(problem.severity, Some(Severity::Error));
        let link = problem.link.as_ref().unwrap();
        assert_eq!((link.path.clone(), link.line, link.col), (root.join("src/a.rs"), 1, 2));
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(1)));
        assert_eq!(errors(&app), ["Run check failed with exit code 1"]);
        // The next problem opens the file at its line and column.
        app.perform(Action::Run(RunAction::NextProblem));
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        let b = app.editor.active_buffer().unwrap();
        assert_eq!(b.path.as_deref(), Some(root.join("src/a.rs").as_path()));
        assert_eq!(b.cursor_line_col(), (1, 2));
        assert!(app.focus.is(PanelId::Editor));
        // Rerun runs it again; a passing run does not notify.
        app.run.last = Some(shell("check", "echo ok"));
        app.perform(Action::Run(RunAction::Rerun));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["ok"]);
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(0)));
        assert_eq!(errors(&app).len(), 1);
        // A command that cannot start fails at once.
        app.run_task(RunTask { command: crate::run::TaskCommand::Argv(vec!["jetl-no-such-program".into()]), ..shell("bad", "") });
        assert!(!app.run.running());
        assert!(matches!(app.run_panel.status(), Some(Status::Failed(e)) if e.starts_with("cannot run jetl-no-such-program")));
        assert_eq!(errors(&app).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_output_gives_every_charge_back() {
        let (mut app, dir) = test_app("run-gate");
        app.run_task(shell("t", "for i in $(seq 1 2000); do echo line$i; done"));
        let gate = app.run.job.as_ref().unwrap().gate.clone();
        until_exit(&mut app).await;
        assert_eq!(gate.queued(), 0);
        let texts: Vec<&str> = app.run_panel.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts.last(), Some(&"line2000"));
        assert!(texts.iter().all(|t| !t.contains("of output dropped")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_kills_the_process_group() {
        let (mut app, dir) = test_app("run-stop");
        let pid_file = dir.join("pid");
        app.run_task(shell("wait", &format!("echo started; sleep 30 & echo $! > '{}'; wait", pid_file.display())));
        let leader = app.run.pid().unwrap();
        let child = read_pid(&pid_file).await;
        // The first line arrives before the stop, so it cannot be cut off by
        // the exit report's drain timeout on a busy machine.
        while app.run_panel.lines.is_empty() {
            handle_next(&mut app, |m| matches!(m, AppMsg::RunOutput { .. })).await;
        }
        app.perform(Action::Run(RunAction::Stop));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.status(), Some(&Status::Stopped));
        assert_eq!(app.run_panel.lines.front().map(|l| l.text.as_str()), Some("started"));
        assert!(errors(&app).is_empty(), "a stop is no failure");
        #[cfg(target_os = "linux")]
        {
            assert!(process_gone(child).await, "sleep {child} still runs");
            assert!(process_gone(leader).await, "the shell {leader} still runs");
        }
        let _ = (leader, child);
        app.perform(Action::Run(RunAction::Stop));
        assert!(app.notifications.last().unwrap().text == "No task is running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_new_run_or_root_kills_the_old_one_and_drops_its_output() {
        let (mut app, dir) = test_app("run-stale");
        let (first, second) = (dir.join("pid1"), dir.join("pid2"));
        app.run_task(shell("one", &format!("sleep 30 & echo $! > '{}'; wait", first.display())));
        let old = app.run.seq;
        let child = read_pid(&first).await;
        app.run_task(shell("two", &format!("echo two; sleep 30 & echo $! > '{}'; wait", second.display())));
        #[cfg(target_os = "linux")]
        assert!(process_gone(child).await, "the old run's sleep {child} still runs");
        // Late output and exit of the old run, or of another root, are dropped.
        let g = app.workspace.generation;
        app.handle_msg(AppMsg::RunOutput { generation: g, run: old, lines: vec![RunLine::plain("old")] });
        app.handle_msg(AppMsg::RunOutput { generation: g - 1, run: app.run.seq, lines: vec![RunLine::plain("other root")] });
        app.handle_msg(AppMsg::RunExited { generation: g, run: old, end: RunEnd::Code(3) });
        assert!(app.run.running() && app.run_panel.running());
        assert!(app.run_panel.lines.iter().all(|l| l.text != "old" && l.text != "other root"));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunOutput { .. })).await;
        assert_eq!(app.run_panel.lines.back().map(|l| l.text.as_str()), Some("two"));
        // A root switch kills the task and clears the window.
        let child = read_pid(&second).await;
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(!app.run.running() && app.run_panel.status().is_none() && app.run.last.is_none());
        #[cfg(target_os = "linux")]
        assert!(process_gone(child).await, "sleep {child} survived the root switch");
        let _ = child;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_with_args_env_and_cwd_runs_there() {
        let (mut app, dir) = test_app("run-config");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let command = vec!["sh", "-c", "pwd -P; printf '%s\\n' \"$FOO\" \"$@\"", "sh"];
        let text = format!(
            "[[run.configs]]\nname = \"where\"\ncommand = {command:?}\nargs = [\"a b\", \"c\"]\ncwd = \"sub\"\nenv = {{ FOO = \"bar\" }}\n"
        );
        let task = crate::config::Config::parse(&text).unwrap().run.configs.remove(0);
        let shown = task.display();
        app.run_task(task);
        until_exit(&mut app).await;
        let texts: Vec<String> = app.run_panel.lines.iter().map(|l| l.text.clone()).collect();
        let sub = std::fs::canonicalize(root.join("sub")).unwrap();
        assert_eq!(texts, [sub.display().to_string(), "bar".into(), "a b".into(), "c".into()]);
        assert_eq!(app.run_panel.command(), Some(shown.as_str()));
        assert!(shown.ends_with("sh 'a b' c"), "{shown}");
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn matcher_none_shows_plain_lines() {
        let (mut app, dir) = test_app("run-plain");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn main() {}\n").unwrap();
        let script = "printf 'error: x\\n --> src/a.rs:1:1\\n'";
        let plain = RunTask { matcher: Some(crate::run::MatcherKind::Plain), ..shell("plain", script) };
        app.run_task(plain);
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.lines.len(), 2);
        assert!(app.run_panel.lines.iter().all(|l| l.link.is_none() && l.severity.is_none()));
        app.run_task(shell("linked", script));
        until_exit(&mut app).await;
        assert!(app.run_panel.lines.iter().any(|l| l.link.is_some()), "the default matcher links the location");
        assert_eq!(app.run_panel.lines[0].severity, Some(Severity::Error));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn project_file_and_config_changes_reload_the_list() {
        let (mut app, dir) = test_app("run-reload");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join(".jetl")).unwrap();
        let file = crate::run::edit::project_file(&root);
        std::fs::write(&file, "[[configs]]\nname = \"x\"\ncommand = \"true\"\n").unwrap();
        let generation = app.workspace.generation;
        app.handle_msg(AppMsg::FsChanged { generation, changes: Changes { paths: vec![file], ..Default::default() } });
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let names = |app: &App| app.run.tasks.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&app), ["x"]);
        std::fs::create_dir_all(&app.paths.config_dir).unwrap();
        std::fs::write(app.paths.config_file(), "[lsp]\nenabled = false\n[[run.configs]]\nname = \"c\"\ncommand = \"true\"\n").unwrap();
        app.config_changed(vec![crate::config::watch::ConfigFile::Config]);
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        assert_eq!(names(&app), ["c", "x"]);
        let requested = app.run.tasks_requested;
        app.handle_msg(AppMsg::FsChanged { generation, changes: Changes { paths: vec![root.join("src/other.rs")], ..Default::default() } });
        assert_eq!(app.run.tasks_requested, requested, "an unrelated path reloads nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_launch_json(root: &std::path::Path, text: &str) {
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(root.join(".vscode/launch.json"), text).unwrap();
    }

    fn gdb_entry(name: &str, extra: &str) -> String {
        format!(r#"{{"name": {name:?}, "type": "gdb", "request": "launch", "program": "${{workspaceFolder}}/demo"{extra}}}"#)
    }

    #[tokio::test]
    async fn launch_json_entries_are_listed_after_the_project_ones() {
        let (mut app, dir) = test_app("run-launch-json-list");
        let root = app.workspace.root.clone();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join(".jetl")).unwrap();
        std::fs::write(crate::run::edit::project_file(&root), "[[configs]]\nname = \"b\"\ncommand = \"true\"\n").unwrap();
        write_launch_json(&root, &format!(r#"{{"configurations": [{}, {}]}}"#, gdb_entry("b", ""), gdb_entry("lj", "")));
        app.load_run_tasks();
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let got: Vec<(&str, Origin)> = app.run.tasks.iter().map(|t| (t.name.as_str(), t.origin)).collect();
        assert_eq!(got, [("b", Origin::Project), ("lj", Origin::LaunchJson)]);
        // Detection depends on config.toml and run.toml only: with neither, Cargo.toml still gives its defaults.
        std::fs::remove_dir_all(root.join(".jetl")).unwrap();
        app.load_run_tasks();
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let got: Vec<(&str, Origin)> = app.run.tasks.iter().map(|t| (t.name.as_str(), t.origin)).collect();
        assert!(got.contains(&("cargo build", Origin::Detected)), "{got:?}");
        assert_eq!(got.last(), Some(&("lj", Origin::LaunchJson)));
        assert_eq!(got.iter().filter(|(n, _)| *n == "b").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn launch_json_warnings_toast_once() {
        let (mut app, dir) = test_app("run-launch-json-warn");
        let root = app.workspace.root.clone();
        write_launch_json(&root, &format!(r#"{{"configurations": [{}]}}"#, gdb_entry("v", r#", "cwd": "${fileDirname}""#)));
        let var_text = ".vscode/launch.json: skipped 'v': ${fileDirname} is not supported (only ${workspaceFolder}, ${file}, ${env:NAME} and a processId of ${command:pickProcess})";
        let warns = |app: &App| -> Vec<String> {
            app.notifications.iter().filter(|n| n.level == Level::Warn && n.text.starts_with(".vscode/")).map(|n| n.text.clone()).collect()
        };
        for _ in 0..2 {
            app.load_run_tasks();
            handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        }
        assert_eq!(warns(&app), [var_text]);
        write_launch_json(&root, &format!(r#"{{"configurations": [{}]}}"#, gdb_entry("p", r#", "preLaunchTask": "build""#)));
        app.load_run_tasks();
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let pre = ".vscode/launch.json: 'p': preLaunchTask is not run by jetl; build before debugging";
        assert_eq!(warns(&app), [var_text, pre]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn running_a_launch_json_entry_refuses() {
        let (mut app, dir) = test_app("run-launch-json-refuse");
        let lj = RunTask { origin: Origin::LaunchJson, ..shell("lj", "true") };
        app.run_task(lj.clone());
        let last = app.notifications.last().unwrap();
        assert_eq!(
            (last.level, last.text.as_str()),
            (Level::Info, "'lj' comes from .vscode/launch.json and can only be debugged: Run > Debug")
        );
        assert!(app.run.last.is_none() && !app.run.running());
        app.run_task(shell("long", "sleep 30"));
        assert!(app.run.running());
        app.run_task(lj);
        assert!(app.run.running(), "the refusal kills nothing");
        assert_eq!(app.run.last.as_ref().map(|t| t.name.as_str()), Some("long"));
        app.run.kill();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn editing_launch_json_reloads_the_tasks() {
        let (mut app, dir) = test_app("run-launch-json-reload");
        let root = app.workspace.root.clone();
        write_launch_json(&root, &format!(r#"{{"configurations": [{}]}}"#, gdb_entry("lj", "")));
        let generation = app.workspace.generation;
        let change = |app: &mut App, p: std::path::PathBuf| {
            app.handle_msg(AppMsg::FsChanged { generation, changes: Changes { paths: vec![p], ..Default::default() } });
        };
        change(&mut app, root.join(".vscode/launch.json"));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        assert!(app.run.tasks.iter().any(|t| t.name == "lj"));
        let requested = app.run.tasks_requested;
        change(&mut app, root.join(".vscode/settings.json"));
        assert_eq!(app.run.tasks_requested, requested, "another file of .vscode reloads nothing");
        change(&mut app, root.join(".vscode"));
        assert_eq!(app.run.tasks_requested, requested + 1, "the directory itself does");
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `cargo` first on `PATH` for one config, `unit`: a full run prints the
    /// libtest fixture with one failed test and exits 101, as cargo does; a run
    /// with `--exact` passes. Every call's arguments go to `dir/args.txt`.
    #[cfg(unix)]
    fn fake_cargo(dir: &std::path::Path) -> RunTask {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("libtest.txt"), include_str!("../run/fixtures/libtest.txt")).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{d}/args.txt'\ncase \" $* \" in\n*' --exact '*) printf 'running 1 test\\ntest tests::nested::fails ... ok\\n\\ntest result: ok. 1 passed; 0 failed\\n';;\n*) cat '{d}/libtest.txt'; exit 101;;\nesac\n",
            d = dir.display()
        );
        let bin = dir.join("bin/cargo");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let text = format!("[[run.configs]]\nname = \"unit\"\ncommand = [\"cargo\", \"test\"]\nenv = {{ PATH = {path:?} }}\n");
        crate::config::Config::parse(&text).unwrap().run.configs.remove(0)
    }

    /// Whether the dropdown's Rerun Failed row is enabled now. The list must be loaded.
    #[cfg(unix)]
    fn rerun_failed_row(app: &mut App) -> bool {
        app.perform(Action::Run(RunAction::ConfigMenu { x: 5, y: 0 }));
        let menu = app.menu.take().expect("the dropdown opens at once");
        menu.items.iter().find(|i| i.label == "Rerun Failed Tests").expect("the row").enabled
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rerun_failed_row_follows_the_failed_tests() {
        let (mut app, dir) = test_app("run-rerun-row");
        app.run.set_loaded_tasks(vec![]);
        assert!(!rerun_failed_row(&mut app), "nothing has run");
        app.run_task(fake_cargo(&dir));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(101)));
        assert!(rerun_failed_row(&mut app), "a failed test enables it");
        app.perform(Action::Run(RunAction::RerunFailed));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(0)));
        assert!(!rerun_failed_row(&mut app), "the rerun passed");
        app.run_task(shell("plain", "exit 1"));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.status(), Some(&Status::Exited(1)));
        assert!(!rerun_failed_row(&mut app), "a failing command has no failed tests");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn two_configs(app: &mut App) {
        app.config.run.tasks = vec![shell("a", "echo a"), shell("b", "echo b")];
    }

    #[tokio::test]
    async fn config_menu_waits_for_the_list_then_selects_without_running() {
        let (mut app, dir) = test_app("run-config-menu");
        two_configs(&mut app);
        assert!(!app.run.tasks_loaded);
        app.perform(Action::Run(RunAction::ConfigMenu { x: 5, y: 0 }));
        assert!(app.menu.is_none());
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let menu = app.menu.as_ref().unwrap();
        let labels: Vec<&str> = menu.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["a", "b", "", "Edit Configurations…", "Rerun Failed Tests", "Stop"]);
        assert!(!menu.items[4].enabled && !menu.items[5].enabled);
        let pick = menu.items[1].action.clone().unwrap();
        app.menu = None;
        app.perform(pick);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        assert!(!app.run.running());
        assert!(app.palette.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_menu_opens_at_once_once_loaded() {
        let (mut app, dir) = test_app("run-config-menu-loaded");
        app.run.set_loaded_tasks(vec![]);
        app.run.fake_running("nap");
        app.perform(Action::Run(RunAction::ConfigMenu { x: 5, y: 0 }));
        let menu = app.menu.as_ref().unwrap();
        assert_eq!(menu.items[0].label, "No Configurations");
        assert!(!menu.items[0].enabled);
        let stop = menu.items.last().unwrap();
        assert_eq!(stop.label, "Stop");
        assert!(stop.enabled);
        app.run.menu_pending = Some((1, 1));
        app.run_root_changed();
        assert!(app.run.menu_pending.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_menu_pending_drops_under_an_overlay() {
        let (mut app, dir) = test_app("run-config-menu-overlay");
        two_configs(&mut app);
        app.perform(Action::Run(RunAction::ConfigMenu { x: 5, y: 0 }));
        app.open_palette(PaletteKind::Files);
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        assert!(app.menu.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn texts(app: &App) -> Vec<String> {
        app.run_panel.lines.iter().map(|l| l.text.clone()).collect()
    }

    #[tokio::test]
    async fn shift_f10_runs_the_selected_configuration() {
        let (mut app, dir) = test_app("run-shift-f10");
        two_configs(&mut app);
        app.perform(Action::App(crate::actions::AppAction::OpenPalette(PaletteKind::RunTasks)));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        app.palette.as_mut().unwrap().set_query("b");
        let res = app.palette.as_mut().unwrap().handle_action(&PaletteAction::Accept).unwrap();
        app.finish_palette(res);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        until_exit(&mut app).await;
        app.run.last = Some(shell("other", "echo other"));
        app.handle_key(KeyEvent::new(KeyCode::F(10), KeyModifiers::SHIFT));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["b"], "Shift+F10 runs the selected configuration, not the last run");
        app.run.last = Some(shell("other", "echo other"));
        app.handle_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::CONTROL));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["other"], "Ctrl+F5 reruns the last run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_selected_waits_for_the_list_and_handles_a_missing_name() {
        let (mut app, dir) = test_app("run-selected-wait");
        two_configs(&mut app);
        app.run.selected = Some("b".into());
        assert!(!app.run.tasks_loaded);
        app.perform(Action::Run(RunAction::RunSelected));
        assert!(!app.run.running(), "nothing runs before the list is there");
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        assert!(app.run.running());
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["b"]);
        // The name is gone: a warning and the picker.
        app.run.selected = Some("gone".into());
        app.perform(Action::Run(RunAction::RunSelected));
        assert!(app.notifications.iter().any(|n| n.level == Level::Warn && n.text == "Run configuration 'gone' no longer exists"));
        assert!(app.palette.is_some());
        assert!(!app.run.running());
        // Nothing selected: the picker, nothing runs.
        app.palette = None;
        app.run.selected = None;
        app.perform(Action::Run(RunAction::RunSelected));
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::RunTasks));
        assert!(!app.run.running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn selection_survives_through_the_session() {
        let (mut app, dir) = test_app("run-selected-session");
        two_configs(&mut app);
        app.run.selected = Some("b".into());
        let session = app.session();
        assert_eq!(session.run_config.as_deref(), Some("b"));
        app.run_root_changed();
        assert_eq!(app.run.selected, None, "a root switch clears it");
        let generation = app.workspace.generation;
        app.session_loaded(generation, session, vec![]);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        assert!(!app.run.running(), "restoring runs nothing");
        assert!(app.run_panel.status().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn open_select_picker(app: &mut App) {
        app.perform(Action::App(crate::actions::AppAction::OpenPalette(PaletteKind::SelectRunConfig)));
        handle_next(app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
    }

    fn selected_toasts(app: &App) -> Vec<(Level, String)> {
        app.notifications.iter().filter(|n| n.text.starts_with("Selected run configuration")).map(|n| (n.level, n.text.clone())).collect()
    }

    #[tokio::test]
    async fn select_picker_selects_and_runs_nothing() {
        let (mut app, dir) = test_app("run-select-picker");
        two_configs(&mut app);
        open_select_picker(&mut app).await;
        app.palette.as_mut().unwrap().set_query("b");
        let res = app.palette.as_mut().unwrap().handle_action(&PaletteAction::Accept).unwrap();
        app.finish_palette(res);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        assert!(!app.run.running(), "nothing started");
        assert!(app.run_panel.status().is_none());
        assert!(app.run.last.is_none());
        assert!(!app.layout.is_visible(ToolWindowId::Run));
        assert!(app.palette.is_none());
        assert_eq!(selected_toasts(&app), [(Level::Info, "Selected run configuration 'b'".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn select_picker_double_click_selects_and_runs_nothing() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let (mut app, dir) = test_app("run-select-click");
        two_configs(&mut app);
        open_select_picker(&mut app).await;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let buf = term.draw(|f| crate::ui::render(&mut app, f)).unwrap().buffer.clone();
        let row = (0..24).find(|&y| (0..80).map(|x| buf[(x, y)].symbol()).collect::<String>().contains(" b  ")).unwrap();
        let click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 20, row, modifiers: KeyModifiers::NONE };
        app.handle_mouse(click);
        assert!(app.palette.is_some(), "one click only moves the row");
        assert_eq!(app.run.selected, None);
        app.handle_mouse(click);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        assert!(!app.run.running(), "nothing started");
        assert!(app.run.last.is_none());
        assert!(app.palette.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn select_picker_cancel_keeps_the_selection() {
        use crate::ui::palette::PaletteResult;

        let (mut app, dir) = test_app("run-select-cancel");
        two_configs(&mut app);
        app.run.selected = Some("a".into());
        open_select_picker(&mut app).await;
        app.finish_palette(PaletteResult::Cancel);
        assert_eq!(app.run.selected.as_deref(), Some("a"));
        assert!(!app.run.running());
        assert!(selected_toasts(&app).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn alt_shift_f9_opens_the_selecting_picker_and_the_keys_switch() {
        let (mut app, dir) = test_app("run-alt-shift-f9");
        two_configs(&mut app);
        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let kind = |app: &App| app.palette.as_ref().map(|p| p.kind);
        app.handle_key(KeyEvent::new(KeyCode::F(9), alt_shift));
        assert_eq!(kind(&app), Some(PaletteKind::SelectRunConfig));
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        app.palette.as_mut().unwrap().set_query("b");
        app.handle_key(KeyEvent::new(KeyCode::F(10), alt_shift));
        assert_eq!(kind(&app), Some(PaletteKind::RunTasks));
        assert_eq!(app.palette.as_ref().unwrap().input.text, "b", "the query is kept");
        app.handle_key(KeyEvent::new(KeyCode::F(9), alt_shift));
        assert_eq!(kind(&app), Some(PaletteKind::SelectRunConfig));
        assert_eq!(app.palette.as_ref().unwrap().input.text, "b");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        assert!(!app.run.running());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_pick_still_runs_after_switching_from_the_selecting_picker() {
        let (mut app, dir) = test_app("run-pick-after-select");
        two_configs(&mut app);
        open_select_picker(&mut app).await;
        app.palette.as_mut().unwrap().set_query("b");
        app.handle_key(KeyEvent::new(KeyCode::F(10), KeyModifiers::ALT | KeyModifiers::SHIFT));
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::RunTasks));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        until_exit(&mut app).await;
        assert_eq!(texts(&app), ["b"]);
        assert_eq!(app.run.selected.as_deref(), Some("b"));
        assert!(selected_toasts(&app).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_action_is_registered() {
        use crate::actions::AppAction;

        assert_eq!(Action::from_id("run.select"), Some(Action::App(AppAction::OpenPalette(PaletteKind::SelectRunConfig))));
        assert_eq!(Action::from_id("run.pick"), Some(Action::App(AppAction::OpenPalette(PaletteKind::RunTasks))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rerun_failed_runs_only_the_failed_test() {
        use crate::run::panel::View;

        let (mut app, dir) = test_app("run-rerun-failed");
        app.run_task(fake_cargo(&dir));
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.view(), View::Tests);
        let failed: Vec<String> = app.run_panel.tests().unwrap().failed().map(|c| c.id.clone()).collect();
        assert_eq!(failed, ["tests::nested::fails"]);
        let seq = app.run.seq;
        app.perform(Action::Run(RunAction::RerunFailed));
        assert_eq!(app.run.seq, seq + 1);
        until_exit(&mut app).await;
        let args = std::fs::read_to_string(dir.join("args.txt")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), ["test", "test -- --exact tests::nested::fails"]);
        let t = app.run_panel.tests().unwrap();
        assert_eq!((t.cases().len(), t.counts().passed), (1, 1));
        assert_eq!(app.run.last.as_ref().map(|t| t.name.as_str()), Some("unit (failed)"));
        // Nothing failed now: a note, no process.
        let seq = app.run.seq;
        app.perform(Action::Run(RunAction::RerunFailed));
        assert_eq!(app.run.seq, seq);
        assert!(!app.run.running());
        assert_eq!(app.notifications.last().map(|n| n.text.as_str()), Some("No failed tests"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn jest_run_shows_the_tree_and_reruns_the_failed_tests() {
        use crate::run::panel::View;
        use std::os::unix::fs::PermissionsExt;

        let (mut app, dir) = test_app("run-jest");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("jest.txt"), include_str!("../run/fixtures/jest_verbose.txt")).unwrap();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{d}/args.txt'\ncase \" $* \" in\n*' -t '*) printf 'PASS src/math.test.js\\n  math\\n    ✓ f(x) [1] b.c (1 ms)\\n    nested\\n      ✓ fails (1 ms)\\n';;\n*) cat '{d}/jest.txt';;\nesac\n",
            d = dir.display()
        );
        let bin = dir.join("bin/jest");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let text = format!("[[run.configs]]\nname = \"jest\"\ncommand = [\"jest\"]\nenv = {{ PATH = {path:?} }}\n");
        let task = crate::config::Config::parse(&text).unwrap().run.configs.remove(0);
        app.run_task(task);
        until_exit(&mut app).await;
        assert_eq!(app.run_panel.view(), View::Tests);
        let failed: Vec<String> = app.run_panel.tests().unwrap().failed().map(|c| c.id.clone()).collect();
        assert_eq!(failed, ["math › f(x) [1] b.c", "math › nested › fails", ""]);
        app.perform(Action::Run(RunAction::RerunFailed));
        until_exit(&mut app).await;
        let args = std::fs::read_to_string(dir.join("args.txt")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            ["--verbose", r"src/math\.test\.js src/broken\.test\.js -t ^(?:math f\(x\) \[1\] b\.c|math nested fails)$ --verbose"]
        );
        let t = app.run_panel.tests().unwrap();
        assert_eq!((t.cases().len(), t.counts().passed), (2, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn test_at_caret_builds_the_task_without_running_cargo() {
        let (mut app, dir) = test_app("run-test-at-caret");
        let root = app.workspace.root.clone();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src = "pub fn add() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn top() { assert!(true); }\n}\n";
        crate::app::tests::load(&mut app, "src/lib.rs", src);
        app.run.selected = Some("keep".into());
        let goto = |app: &mut App, needle: &str| {
            let at = src.find(needle).unwrap();
            app.editor.active_buffer_mut().unwrap().view.sels.primary_mut().head = src[..at].chars().count();
        };
        goto(&mut app, "assert!");
        let task = app.test_at_caret_task().unwrap();
        assert_eq!(task.name, "Test tests::top");
        assert_eq!(task.argv(), ["cargo", "test", "tests::top", "--", "--exact"]);
        assert_eq!((task.cwd.as_deref(), task.origin), (None, Origin::Detected));
        assert_eq!(task.matcher_kind(), MatcherKind::Tests);
        assert_eq!(app.run.selected.as_deref(), Some("keep"));
        goto(&mut app, "add()");
        assert_eq!(app.test_at_caret_task().unwrap_err(), "No test at the caret");
        assert!(!app.run.running());
        crate::app::tests::load(&mut app, "notes.txt", "hello\n");
        assert_eq!(app.test_at_caret_task().unwrap_err(), "Run Test at Caret supports Rust, Python, JavaScript and TypeScript");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn test_at_caret_of_a_dirty_buffer_says_it_runs_the_saved_file() {
        let (mut app, dir) = test_app("run-test-at-caret-dirty");
        let root = app.workspace.root.clone();
        // An unusable manifest: cargo fails at once, no build.
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn top() { assert!(true); }\n}\n";
        crate::app::tests::load(&mut app, "src/lib.rs", src);
        let at = src.find("assert!").unwrap();
        let sel = app.editor.active_buffer_mut().unwrap().view.sels.primary_mut();
        (sel.anchor, sel.head) = (at, at);
        let toast = |app: &App| app.notifications.iter().any(|n| n.text == "Running the saved version of lib.rs");
        app.run_test_at_caret();
        assert!(!toast(&app), "a clean buffer needs no note");
        assert!(app.run.running());
        until_exit(&mut app).await;
        app.perform(Action::Editor(crate::actions::EditorAction::InsertText(" ".into())));
        assert!(app.editor.active_buffer().unwrap().dirty());
        app.run_test_at_caret();
        assert!(toast(&app));
        until_exit(&mut app).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
