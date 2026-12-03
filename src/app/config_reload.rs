//! Hot reload of `config.toml`, `keymap.toml`, the theme files and the
//! snippet files.
//!
//! The config watcher (`config::watch`) sends `AppMsg::ConfigChanged` with
//! the kinds of files that changed. Each file reloads on its own: its text
//! is compared with what it held when last processed (repeats, `touch` and
//! jetl's own writes are silent), a file that cannot be read or parsed
//! keeps the current value and reports the error, and a valid one replaces
//! it. `apply_config` swaps `App::config` and applies the keys that take
//! effect at once (`config::reload` classes); keys that need a restart are
//! named in the notification. The snippet files reload like the others,
//! compared as a set: a bad file's error is reported once per change of its
//! text, and the built-ins and the other files stay.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::{App, Ctx};
use crate::config::edit::Edit;
use crate::config::reload::{self, ConfigDiff, ReloadClass};
use crate::config::snippets::{SnippetInputs, SnippetSet};
use crate::config::theme::{OnBadFile, Theme};
use crate::config::watch::{self, ConfigFile, ConfigWatcher};
use crate::config::{ColorMode, Config, FileText, Paths};
use crate::dispatch::Mode;
use crate::event::Level;

/// What the theme was last built from: the settings that pick it and the
/// text of each of its files.
#[derive(Debug, Clone, PartialEq)]
struct ThemeInputs {
    theme: String,
    colors: ColorMode,
    files: Vec<(PathBuf, FileText)>,
}

impl ThemeInputs {
    fn read(config: &Config, paths: &Paths) -> Self {
        let files = Theme::sources(config, &paths.config_dir, paths.omarchy_dir.as_deref())
            .into_iter()
            .map(|p| (p.clone(), FileText::read(&p)))
            .collect();
        Self { theme: config.ui.theme.clone(), colors: config.ui.colors, files }
    }
}

/// The config watcher and what each file held when last processed.
#[derive(Debug, Default)]
pub(crate) struct ConfigReload {
    /// `None` when it could not start (changes then apply at the next start).
    watcher: Option<ConfigWatcher>,
    config_text: FileText,
    keymap_text: FileText,
    theme_inputs: Option<ThemeInputs>,
    /// The snippet files as last read.
    pub(super) snippet_inputs: SnippetInputs,
}

impl ConfigReload {
    /// Nothing watched yet; the snippet files as `App::new` read them.
    pub(super) fn new(snippet_inputs: SnippetInputs) -> Self {
        Self { snippet_inputs, ..Self::default() }
    }
}

/// What one batch reloaded and the problems it found.
#[derive(Default)]
struct Report {
    /// File names, for the summary.
    reloaded: Vec<String>,
    errors: Vec<String>,
}

pub(super) use crate::config::edit::SETTINGS_STUB;

impl App {
    /// Write settings into `config.toml` (comments and order kept) and apply
    /// them through the reload path.
    pub(crate) fn write_settings(&mut self, edits: &[(&str, Edit)]) -> Result<(), String> {
        crate::config::edit::write_config(&self.paths.config_file(), edits)?;
        // The reload path applies it: the text differs from `config_text`, so
        // this applies once; the watcher's event for the same text is silent.
        self.config_changed(vec![ConfigFile::Config]);
        Ok(())
    }

    /// Remember what the config files hold now and start watching them.
    /// `keymap_text` is the text the keymap was just loaded from; the
    /// config and theme files are read again here. The config directory is
    /// created if missing, so that it can be watched.
    pub(super) fn start_config_reload(&mut self, keymap_text: FileText) {
        let r = &mut self.config_reload;
        r.keymap_text = keymap_text;
        r.config_text = FileText::read(&self.paths.config_file());
        r.theme_inputs = Some(ThemeInputs::read(&self.config, &self.paths));
        if let Err(e) = std::fs::create_dir_all(&self.paths.config_dir) {
            tracing::warn!("cannot create {}: {e}", self.paths.config_dir.display());
        }
        let started = ConfigWatcher::start(watch::targets(&self.paths, &self.config), self.bus_tx.clone());
        self.config_watcher_started(started);
    }

    /// Keep the config watcher, or tell the user once (it is started only
    /// here) that config changes apply at the next start.
    fn config_watcher_started(&mut self, result: anyhow::Result<ConfigWatcher>) {
        match result {
            Ok(w) => self.config_reload.watcher = Some(w),
            Err(e) => {
                tracing::warn!("config watcher unavailable ({e:#}); config changes apply at the next start");
                self.notify(Level::Warn, format!("Config hot reload unavailable ({e:#}); config changes apply at the next start"));
            }
        }
    }

    /// Reload the files of `files` whose text changed, then notify: one
    /// summary first, then each error, so the status bar ends on an error.
    pub(super) fn config_changed(&mut self, files: Vec<ConfigFile>) {
        let mut report = Report::default();
        let mut force_theme = false;
        let mut diff = ConfigDiff::default();
        if files.contains(&ConfigFile::Config) {
            if let Some(d) = self.reload_config_file(&mut report) {
                force_theme = d.has(reload::keys::ui::theme) || d.has(reload::keys::ui::colors);
                diff = d;
            }
            // Also retries directories that could not be watched before.
            self.retarget_config_watch();
            if let Some(w) = &mut self.settings {
                let path = self.paths.config_file();
                w.file_changed(&FileText::read(&path), &path);
            }
        }
        if files.contains(&ConfigFile::Keymap) {
            self.reload_keymap_file(&mut report);
        }
        if files.contains(&ConfigFile::Theme) || force_theme {
            self.reload_theme(force_theme, &mut report);
        }
        if files.contains(&ConfigFile::Snippets) {
            self.reload_snippets(&mut report);
        }
        if !report.reloaded.is_empty() {
            let (level, text) = reload_message(&report.reloaded, &diff);
            self.notify(level, text);
        }
        for e in report.errors {
            self.notify(Level::Error, e);
        }
        self.dirty_frame = true;
    }

    /// `config.toml`, when its text changed: the diff it applied, or `None`
    /// (unchanged, or rejected with an error in `report`).
    fn reload_config_file(&mut self, report: &mut Report) -> Option<ConfigDiff> {
        let file = self.paths.config_file();
        let text = FileText::read(&file);
        if text == self.config_reload.config_text {
            return None;
        }
        let parsed = Config::from_file_text(&text, &file);
        let warnings = Config::file_warnings(&text, &file);
        self.config_reload.config_text = text;
        let out = match parsed {
            Ok(new) => {
                report.reloaded.push("config.toml".into());
                Some(self.apply_config(new))
            }
            Err(e) => {
                report.errors.push(format!("{e}; keeping the current settings"));
                None
            }
        };
        report.errors.extend(warnings);
        out
    }

    /// `keymap.toml`, when its text changed.
    fn reload_keymap_file(&mut self, report: &mut Report) {
        let file = self.paths.keymap_file();
        let text = FileText::read(&file);
        if text == self.config_reload.keymap_text {
            return;
        }
        let loaded = crate::config::keymap::Keymap::from_file_text(&text, &file);
        self.config_reload.keymap_text = text;
        match loaded {
            Ok((keymap, errors)) => {
                self.keymap = keymap;
                if let Some(w) = &mut self.settings {
                    w.set_keymap(&self.keymap);
                }
                self.dispatcher.reset();
                report.errors.extend(errors);
                report.reloaded.push("keymap.toml".into());
            }
            Err(e) => report.errors.push(format!("{e}; keeping the current keymap")),
        }
    }

    /// The theme, when one of its files changed, or always with `force`
    /// (`ui.theme` or `ui.colors` changed). A document that fails as a
    /// whole keeps the current theme.
    fn reload_theme(&mut self, force: bool, report: &mut Report) {
        let inputs = ThemeInputs::read(&self.config, &self.paths);
        let old = self.config_reload.theme_inputs.replace(inputs.clone());
        if !force && old.as_ref() == Some(&inputs) {
            return;
        }
        let omarchy = self.paths.omarchy_dir.as_deref();
        let mut names: Vec<String> = inputs
            .files
            .iter()
            .filter(|f| !old.as_ref().is_some_and(|o| o.files.contains(f)))
            .map(|(p, _)| match p.file_name() {
                _ if omarchy.is_some_and(|d| p.starts_with(d)) => "the Omarchy theme".to_string(),
                Some(n) => n.to_string_lossy().into_owned(),
                None => p.display().to_string(),
            })
            .collect();
        names.dedup();
        let colorterm = crate::config::color::colorterm_env();
        let r = Theme::load_report(
            &self.config,
            &self.paths.config_dir,
            self.paths.omarchy_dir.as_deref(),
            colorterm.as_deref(),
            OnBadFile::Reject,
        );
        report.errors.extend(r.messages);
        if r.rejected {
            return;
        }
        if r.theme != self.theme {
            self.theme = r.theme;
            self.editor.restyle(&self.theme);
            self.git_panel.theme_changed();
            self.history_panel.theme_changed();
        }
        report.reloaded.extend(names);
    }

    /// The snippet files, when their texts changed. Only errors of files
    /// whose text changed are reported.
    fn reload_snippets(&mut self, report: &mut Report) {
        // The folder may have just appeared.
        self.retarget_config_watch();
        let inputs = SnippetSet::read(&self.paths.snippets_dir());
        if inputs == self.config_reload.snippet_inputs {
            return;
        }
        let old = std::mem::replace(&mut self.config_reload.snippet_inputs, inputs.clone());
        let (set, errors) = SnippetSet::build(&inputs);
        self.snippets = set;
        for (path, e) in errors {
            let unchanged = inputs.iter().find(|(p, _)| *p == path).is_some_and(|entry| old.contains(entry));
            if !unchanged {
                report.errors.push(e);
            }
        }
        report.reloaded.push("snippets".into());
    }

    /// Copy `ui.file_icons` into every component that draws file names.
    pub(crate) fn sync_file_icons(&mut self) {
        let mode = self.config.ui.file_icons;
        self.project.file_icons = mode;
        self.editor.file_icons = mode;
        self.git_panel.file_icons = mode;
        self.find.file_icons = mode;
        self.problems.file_icons = mode;
        self.todo.file_icons = mode;
    }

    /// A Warn toast naming the unknown entries of `[ui] toolbar_items`, if any.
    pub(crate) fn warn_toolbar_items(&mut self) {
        if let Some(w) = crate::ui::toolbar::items_warning(&self.config.ui.toolbar_items) {
            self.notify(Level::Warn, w);
        }
    }

    /// Swap in `new` and apply what changed at once (the table in
    /// docs/CONFIG.md); returns what changed. Keys of other classes are
    /// stored and used when they are next read.
    pub(crate) fn apply_config(&mut self, new: Config) -> ConfigDiff {
        let diff = reload::diff(&self.config, &new);
        self.config = new;
        if diff.is_empty() {
            return diff;
        }
        // The row reads `config` every frame; only the unknown names need a word.
        if diff.has(reload::keys::ui::toolbar_items) {
            self.warn_toolbar_items();
        }
        self.editor.apply_config(&self.config);
        self.sync_file_icons();
        self.git.tab_width = self.config.editor.tab_width;
        self.git_panel.set_log_page(self.config.git.log_page);
        self.git_panel.set_log_all(self.config.git.log_all);
        if diff.has(reload::keys::git::log_all) && self.git_panel.log_loaded() {
            let mut cx = ctx!(self);
            self.git_panel.request_log(&mut cx);
            let fx = cx.effects;
            self.apply_effects(fx);
        }
        self.dispatcher.double_tap = Duration::from_millis(self.config.ui.double_click_ms);
        if diff.has(reload::keys::keymap::mode) {
            let modal = self.config.keymap.mode == "vim";
            self.dispatcher.modal = modal;
            self.dispatcher.reset();
            self.mode = if modal { Mode::Normal } else { Mode::Insert };
        }
        self.terminal.set_scrollback(self.config.terminal.scrollback);
        // The theme follows through `reload_theme`; a shell already running
        // keeps the COLORTERM it started with.
        self.theme_truecolor = self.config.ui.colors.truecolor(crate::config::color::colorterm_env().as_deref());
        if diff.has_section(reload::keys::clipboard::SECTION) {
            // Detected again, from the new commands, on next use.
            self.clipboard.tools = None;
        }
        if diff.has(reload::keys::files::watch) {
            self.start_watcher();
        }
        if diff.has(reload::keys::lsp::enabled) || diff.has(reload::keys::lsp::scratches) {
            self.lsp_restart();
        }
        if diff.has(reload::keys::lsp::inlay_hints) {
            self.set_inlays_shown(self.config.lsp.inlay_hints);
        }
        if diff.has(reload::keys::debug::inline_values) {
            if self.config.debug.inline_values {
                self.debug_panel.fetch_auto_scopes();
            }
            self.debug_sync_vars();
        }
        if diff.has(reload::keys::lsp::semantic_tokens) {
            self.set_semantic_tokens(self.config.lsp.semantic_tokens);
        }
        if diff.has_section(reload::keys::local_history::SECTION) {
            self.history.set_settings(self.config.local_history.clone());
            if diff.has(reload::keys::local_history::keep_days) || diff.has(reload::keys::local_history::max_total_mb) {
                self.history.prune();
            }
            if diff.has(reload::keys::local_history::snapshot_unsaved_secs) {
                self.unsaved_due = self.config.local_history.unsaved_every().map(|d| Instant::now() + d);
            }
        }
        if diff.has(reload::keys::index::scip) {
            // Another file: the old one's index must not answer while it loads or if it fails.
            self.scip.index = None;
            self.scip.failed_mtime = None;
            self.load_scip();
        }
        if diff.has(reload::keys::coverage::lcov) {
            self.coverage_restart();
        }
        if diff.has_section(reload::keys::run::SECTION) {
            self.load_run_tasks();
        }
        tracing::info!("config reloaded: {:?}", diff.changed);
        diff
    }

    /// Watch the files the current config names (the `ui.theme` file may
    /// have moved).
    fn retarget_config_watch(&mut self) {
        let targets = watch::targets(&self.paths, &self.config);
        if let Some(w) = self.config_reload.watcher.as_mut() {
            w.set_targets(targets);
        }
    }

    /// Open Settings created `config.toml` with `text`: its own write is
    /// not a change.
    pub(super) fn settings_created(&mut self, text: &str) {
        self.config_reload.config_text = FileText::Text(text.to_string());
    }
}

/// "a", "a and b", "a, b and c".
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The summary of a batch: "Reloaded config.toml and keymap.toml", a
/// warning naming the changed keys that need a restart of jetl or of the
/// language servers.
fn reload_message(names: &[String], diff: &ConfigDiff) -> (Level, String) {
    let mut text = format!("Reloaded {}", join_names(names));
    let restart = diff.keys(ReloadClass::Restart);
    let lsp = diff.keys(ReloadClass::LspRestart);
    if !restart.is_empty() {
        text.push_str(&format!("; restart jetl to apply {}", restart.join(", ")));
    }
    if !lsp.is_empty() {
        text.push_str(&format!("; Restart Language Servers (Help menu) to apply {}", lsp.join(", ")));
    }
    let level = if restart.is_empty() && lsp.is_empty() { Level::Info } else { Level::Warn };
    (level, text)
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;
    use crate::actions::{Action, AppAction, EditorAction};
    use crate::app::tests::test_app;
    use crate::config::edit::Value;
    use crate::config::keymap::parse_chord;
    use crate::config::theme::LIGHT;
    use crate::event::AppMsg;

    /// Every config.toml a test writes keeps the language servers off: a
    /// reload to the default would start real servers.
    const NO_LSP: &str = "[lsp]\nenabled = false\n";

    fn write(app: &App, name: &str, text: &str) {
        std::fs::write(app.paths.config_dir.join(name), text).unwrap();
    }

    fn reload(app: &mut App, files: &[ConfigFile]) {
        app.handle_msg(AppMsg::ConfigChanged { files: files.to_vec() });
    }

    fn last(app: &App) -> (Level, String) {
        let n = app.notifications.last().expect("a notification");
        (n.level, n.text.clone())
    }

    #[tokio::test]
    async fn coverage_lcov_reloads_live() {
        use crate::app::tests::{handle_next, load};
        assert_eq!(crate::config::reload::class_of("coverage.lcov"), Some(crate::config::reload::ReloadClass::Live));
        let (mut app, dir) = test_app("coverage-live");
        let a = load(&mut app, "a.rs", "fn a() {}\n");
        std::fs::create_dir_all(app.workspace.root.join("cov")).unwrap();
        let out = app.workspace.root.join("cov/out.info");
        std::fs::write(&out, "SF:a.rs\nDA:1,1\nend_of_record\n").unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(100);
        std::fs::File::options().write(true).open(&a).unwrap().set_modified(past).unwrap();
        let before = app.coverage.seq;
        write(&app, "config.toml", &format!("[coverage]\nlcov = \"cov/out.info\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.editor.coverage().is_none());
        assert!(app.coverage.seq > before);
        let seq = app.coverage.seq;
        handle_next(&mut app, move |m| matches!(m, AppMsg::Coverage { seq: s, .. } if *s == seq)).await;
        assert!(app.editor.coverage().unwrap().file(&a).is_some());
        write(&app, "config.toml", &format!("[coverage]\nlcov = \"\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.editor.coverage().is_none());
        assert!(!app.coverage.loading);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_icons_apply_live() {
        use crate::config::FileIcons;
        let (mut app, dir) = test_app("file-icons-live");
        assert_eq!(app.project.file_icons, FileIcons::None, "the test_app pin");
        write(&app, "config.toml", &format!("{NO_LSP}[ui]\nfile_icons = \"ascii\"\n"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.project.file_icons, FileIcons::Ascii);
        assert_eq!(app.editor.file_icons, FileIcons::Ascii);
        assert_eq!(app.git_panel.file_icons, FileIcons::Ascii);
        assert_eq!(app.find.file_icons, FileIcons::Ascii);
        assert_eq!(app.problems.file_icons, FileIcons::Ascii);
        assert_eq!(app.todo.file_icons, FileIcons::Ascii);
        write(&app, "config.toml", NO_LSP);
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.project.file_icons, FileIcons::Nerd);
        assert_eq!(app.editor.file_icons, FileIcons::Nerd);
        assert_eq!(app.git_panel.file_icons, FileIcons::Nerd);
        assert_eq!(app.find.file_icons, FileIcons::Nerd);
        assert_eq!(app.problems.file_icons, FileIcons::Nerd);
        assert_eq!(app.todo.file_icons, FileIcons::Nerd);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toolbar_applies_live() {
        use crate::ui::layout::StripButton;
        let (mut app, dir) = test_app("toolbar-live");
        let draw = |app: &mut App| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            term.draw(|f| crate::ui::render(app, f)).unwrap();
        };
        write(&app, "config.toml", &format!("{NO_LSP}[ui]\ntoolbar = true\n"));
        reload(&mut app, &[ConfigFile::Config]);
        draw(&mut app);
        assert!(!app.layout.toolbar_hits.is_empty());
        write(&app, "config.toml", &format!("{NO_LSP}[ui]\ntoolbar = false\n"));
        reload(&mut app, &[ConfigFile::Config]);
        draw(&mut app);
        assert!(app.layout.toolbar_hits.is_empty());
        assert_eq!(app.layout.strip_hits[0].0, StripButton::Menu);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toolbar_items_apply_live_and_warn() {
        use crate::ui::layout::ToolbarButton as B;
        let (mut app, dir) = test_app("toolbar-items-live");
        let draw = |app: &mut App| {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            term.draw(|f| crate::ui::render(app, f)).unwrap();
        };
        let hits = |app: &App| app.layout.toolbar_hits.iter().map(|(b, _)| *b).collect::<Vec<_>>();
        let x = |app: &App, b: B| app.layout.toolbar_hits.iter().find(|(k, _)| *k == b).unwrap().1.x;
        let warns = |app: &App| app.notifications.iter().filter(|n| n.level == Level::Warn).count();
        let before = warns(&app);
        write(&app, "config.toml", &format!("{NO_LSP}[ui]\ntoolbar = true\ntoolbar_items = [\"settings\", \"run\", \"project\"]\n"));
        reload(&mut app, &[ConfigFile::Config]);
        draw(&mut app);
        assert_eq!(hits(&app), [B::Menu, B::Settings, B::RunConfig, B::Run, B::Project]);
        assert!(x(&app, B::Settings) < x(&app, B::RunConfig));
        assert_eq!(x(&app, B::Project), 4);
        assert_eq!(warns(&app), before);
        write(
            &app,
            "config.toml",
            &format!("{NO_LSP}[ui]\ntoolbar = true\ntoolbar_items = [\"nope\", \"run\"]\n[editor]\nscrolloff = 9\n"),
        );
        reload(&mut app, &[ConfigFile::Config]);
        let want = "[ui] toolbar_items: unknown \"nope\" skipped; known: project, branch, vcs, run, debug, search, settings";
        let new: Vec<_> = app.notifications.iter().skip(before).filter(|n| n.level == Level::Warn).map(|n| n.text.clone()).collect();
        assert_eq!(new, [want]);
        assert_eq!(app.config.editor.scrolloff, 9);
        draw(&mut app);
        assert_eq!(hits(&app), [B::Menu, B::RunConfig, B::Run]);
        let n = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.notifications.len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_settings_applies_once() {
        let (mut app, dir) = test_app("write-settings-live");
        write(&app, "config.toml", "# mine\n[lsp]\nenabled = false\n[editor]\nscrolloff = 3 # keep\n");
        reload(&mut app, &[ConfigFile::Config]);
        app.write_settings(&[("editor.scrolloff", Edit::Set(Value::Int(7)))]).unwrap();
        assert_eq!(app.config.editor.scrolloff, 7);
        let text = std::fs::read_to_string(app.paths.config_file()).unwrap();
        assert!(text.contains("# mine") && text.contains("# keep"), "{text}");
        assert_eq!(last(&app), (Level::Info, "Reloaded config.toml".into()));
        let n = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.notifications.len(), n, "the watcher event is silent");
        assert_eq!(app.config.editor.scrolloff, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_settings_restart_key_is_named() {
        let (mut app, dir) = test_app("write-settings-restart");
        write(&app, "config.toml", NO_LSP);
        reload(&mut app, &[ConfigFile::Config]);
        app.write_settings(&[("ui.left_width", Edit::Set(Value::Int(40)))]).unwrap();
        let (level, text) = last(&app);
        assert_eq!(level, Level::Warn);
        assert!(text.contains("ui.left_width"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_settings_invalid_writes_nothing() {
        let (mut app, dir) = test_app("write-settings-invalid");
        write(&app, "config.toml", NO_LSP);
        reload(&mut app, &[ConfigFile::Config]);
        let n = app.notifications.len();
        let r = app.write_settings(&[("editor.tab_width", Edit::Set(Value::Str("wide".into())))]);
        assert!(r.is_err());
        assert_eq!(std::fs::read_to_string(app.paths.config_file()).unwrap(), NO_LSP);
        assert_eq!(app.notifications.len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn write_settings_creates_missing_file() {
        let (mut app, dir) = test_app("write-settings-missing");
        app.write_settings(&[("lsp.enabled", Edit::Set(Value::Bool(false))), ("editor.scrolloff", Edit::Set(Value::Int(6)))]).unwrap();
        let text = std::fs::read_to_string(app.paths.config_file()).unwrap();
        assert!(text.starts_with(SETTINGS_STUB), "{text}");
        assert_eq!(app.config.editor.scrolloff, 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watcher_failure_is_reported() {
        let (mut app, dir) = test_app("config-watch-fails");
        app.config_reload.watcher = None;
        let before = app.notifications.len();
        app.config_watcher_started(Err(anyhow::anyhow!("inotify instance limit reached")));
        assert!(app.config_reload.watcher.is_none());
        assert_eq!(app.notifications.len(), before + 1);
        assert_eq!(
            last(&app),
            (Level::Warn, "Config hot reload unavailable (inotify instance limit reached); config changes apply at the next start".into())
        );
        // A later config change (here, by hand) still reloads without a watcher.
        write(&app, "config.toml", &format!("{NO_LSP}[editor]\ntab_width = 8\n"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.tab_width, 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn bound(app: &App, keys: &str) -> Option<Action> {
        app.keymap.table("global").unwrap().bindings.get(&parse_chord(keys).unwrap()).cloned()
    }

    #[tokio::test]
    async fn config_reload_applies_live_settings() {
        let (mut app, dir) = test_app("reload-live");
        write(&app, "config.toml", &format!("[editor]\nscrolloff = 7\n[ui]\ndouble_click_ms = 250\n[keymap]\nmode = \"vim\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.scrolloff, 7);
        assert_eq!(app.editor.scrolloff(), 7, "the editor took it");
        assert_eq!(app.dispatcher.double_tap, Duration::from_millis(250));
        assert!(app.dispatcher.modal);
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(last(&app), (Level::Info, "Reloaded config.toml".into()));
        // The same text again (a duplicate event, a touch) is silent.
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.notifications.len(), count);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_reload_warns_about_unknown_keys_and_clamps() {
        let (mut app, dir) = test_app("reload-warnings");
        write(&app, "config.toml", &format!("[editor]\ntab_width = 0\ntab_widht = 2\n{NO_LSP}"));
        let before = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.tab_width, 1);
        let file = app.paths.config_file();
        let errors: Vec<_> = app.notifications.iter().skip(before).filter(|n| n.level == Level::Error).map(|n| n.text.clone()).collect();
        assert_eq!(
            errors,
            [
                format!("{}: editor.tab_width = 0 is outside 1..=32; using 1", file.display()),
                format!("{}: unknown key \"editor.tab_widht\" (ignored)", file.display()),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn indent_guides_reload_live() {
        let (mut app, dir) = test_app("reload-guides");
        write(&app, "config.toml", &format!("[editor]\nindent_guides = false\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.config.editor.indent_guides);
        assert!(!app.editor.indent_guides(), "the editor took it");
        write(&app, "config.toml", &format!("[editor]\nindent_guides = true\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.config.editor.indent_guides);
        assert!(app.editor.indent_guides());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rulers_reload_live() {
        let (mut app, dir) = test_app("reload-rulers");
        assert_eq!(reload::class_of("editor.rulers"), Some(ReloadClass::Live));
        write(&app, "config.toml", &format!("[editor]\nrulers = [100, 0, 80, 80]\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.rulers, [100, 0, 80, 80]);
        assert_eq!(app.editor.rulers(), [80, 100], "cleaned: no 0, ascending, no duplicates");
        write(&app, "config.toml", &format!("[editor]\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.editor.rulers().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bracket_pair_colours_reload_live() {
        let (mut app, dir) = test_app("reload-bracket-colours");
        assert_eq!(reload::class_of("editor.bracket_pair_colours"), Some(ReloadClass::Live));
        write(&app, "config.toml", &format!("[editor]\nbracket_pair_colours = true\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.config.editor.bracket_pair_colours);
        assert!(app.editor.bracket_pair_colours(), "the editor took it");
        write(&app, "config.toml", &format!("[editor]\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.config.editor.bracket_pair_colours);
        assert!(!app.editor.bracket_pair_colours());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn semantic_tokens_reload_live() {
        let (mut app, dir) = test_app("reload-semantic");
        crate::app::tests::load(&mut app, "a.rs", "fn main() {}\n");
        app.editor.active_buffer_mut().unwrap().semantic.set(vec![(3..7, "function".into())]);
        write(&app, "config.toml", "[lsp]\nenabled = false\nsemantic_tokens = false\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.config.lsp.semantic_tokens);
        assert!(app.editor.active_buffer().unwrap().semantic.is_empty(), "the tokens went");
        write(&app, "config.toml", "[lsp]\nenabled = false\nsemantic_tokens = true\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.config.lsp.semantic_tokens);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inlay_hints_reload_live() {
        let (mut app, dir) = test_app("reload-inlay");
        assert!(app.lsp.inlays_shown);
        crate::app::tests::load(&mut app, "a.rs", "fn main() {}\n");
        let hint = crate::editor::inlay::Inlay::new(3, ": T", false, false, false).unwrap();
        app.editor.active_buffer_mut().unwrap().inlays.set(vec![hint], 0, 0..1);
        write(&app, "config.toml", "[lsp]\nenabled = false\ninlay_hints = false\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.config.lsp.inlay_hints);
        assert!(!app.lsp.inlays_shown);
        assert!(app.editor.active_buffer().unwrap().inlays.is_empty(), "the hints went");
        write(&app, "config.toml", "[lsp]\nenabled = false\ninlay_hints = true\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.lsp.inlays_shown);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inline_values_reload_live() {
        let (mut app, dir) = test_app("reload-inline-values");
        assert!(app.config.debug.inline_values);
        write(&app, "config.toml", "[lsp]\nenabled = false\n[debug]\ninline_values = false\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.config.debug.inline_values);
        write(&app, "config.toml", "[lsp]\nenabled = false\n[debug]\ninline_values = true\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.config.debug.inline_values);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toggle_survives_an_unrelated_reload() {
        let (mut app, dir) = test_app("reload-inlay-toggle");
        app.perform(crate::actions::Action::Lsp(crate::actions::LspAction::ToggleInlayHints));
        assert!(!app.lsp.inlays_shown);
        write(&app, "config.toml", &format!("{NO_LSP}[editor]\nindent_guides = false\n"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.lsp.inlays_shown, "an unrelated key keeps the toggle");
        write(&app, "config.toml", "[lsp]\nenabled = false\ninlay_hints = false\n");
        reload(&mut app, &[ConfigFile::Config]);
        write(&app, "config.toml", "[lsp]\nenabled = false\ninlay_hints = true\n");
        reload(&mut app, &[ConfigFile::Config]);
        assert!(app.lsp.inlays_shown);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restart_keys_are_named_once() {
        let (mut app, dir) = test_app("reload-restart");
        let base = "[ui]\nleft_width = 50\n[lsp]\nenabled = false\nstartup_timeout_ms = 1\n";
        write(&app, "config.toml", base);
        reload(&mut app, &[ConfigFile::Config]);
        let (level, text) = last(&app);
        assert_eq!(level, Level::Warn);
        assert!(text.contains("restart jetl to apply ui.left_width"), "{text}");
        assert!(text.contains("Restart Language Servers (Help menu) to apply lsp.startup_timeout_ms"), "{text}");
        write(&app, "config.toml", &format!("{base}[editor]\nscrolloff = 5\n"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(last(&app), (Level::Info, "Reloaded config.toml".into()));
        assert_eq!(app.config.editor.scrolloff, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn broken_config_keeps_the_old_one() {
        let (mut app, dir) = test_app("reload-broken-config");
        write(&app, "config.toml", &format!("[editor]\nscrolloff = 7\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        write(&app, "config.toml", &format!("[editor\nscrolloff = 1\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.scrolloff, 7);
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.contains("config.toml") && text.ends_with("keeping the current settings"), "{text}");
        // A wrong type rejects the file too.
        write(&app, "config.toml", &format!("[editor]\nscrolloff = \"x\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.scrolloff, 7);
        assert_eq!(last(&app).0, Level::Error);
        write(&app, "config.toml", &format!("[editor]\nscrolloff = 1\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.config.editor.scrolloff, 1);
        assert_eq!(last(&app), (Level::Info, "Reloaded config.toml".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn keymap_reload_and_errors() {
        let (mut app, dir) = test_app("reload-keymap");
        let about = Some(Action::App(AppAction::About));
        assert_ne!(bound(&app, "f2"), about);
        write(&app, "keymap.toml", "[global]\n\"f2\" = \"app.about\"\n");
        reload(&mut app, &[ConfigFile::Keymap]);
        assert_eq!(bound(&app, "f2"), about);
        assert_eq!(last(&app), (Level::Info, "Reloaded keymap.toml".into()));
        write(&app, "keymap.toml", "[global\n");
        reload(&mut app, &[ConfigFile::Keymap]);
        assert_eq!(bound(&app, "f2"), about, "the current keymap stays");
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.ends_with("keeping the current keymap"), "{text}");
        write(&app, "keymap.toml", "[global]\n\"f3\" = \"no.such\"\n\"f4\" = \"app.about\"\n");
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Keymap]);
        assert_eq!(bound(&app, "f4"), about);
        assert_ne!(bound(&app, "f2"), about, "back to the default");
        let new: Vec<_> = app.notifications[count..].iter().map(|n| (n.level, n.text.clone())).collect();
        assert_eq!(new.len(), 2, "{new:?}");
        assert_eq!(new[0], (Level::Info, "Reloaded keymap.toml".into()));
        assert_eq!(new[1].0, Level::Error);
        assert!(new[1].1.ends_with("(entry ignored)"), "{new:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn files_reload_independently() {
        let (mut app, dir) = test_app("reload-independent");
        let ctrl_q = bound(&app, "ctrl-q");
        write(&app, "keymap.toml", "[global]\n\"ctrl-q\" = \"none\"\n[[[");
        write(&app, "config.toml", &format!("[editor]\nscrolloff = 6\n{NO_LSP}"));
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config, ConfigFile::Keymap]);
        assert_eq!(app.config.editor.scrolloff, 6);
        assert_eq!(bound(&app, "ctrl-q"), ctrl_q);
        let new: Vec<_> = app.notifications[count..].iter().map(|n| (n.level, n.text.clone())).collect();
        assert_eq!(new.len(), 2, "{new:?}");
        assert_eq!(new[0], (Level::Info, "Reloaded config.toml".into()));
        assert_eq!(new[1].0, Level::Error);
        assert!(new[1].1.contains("keymap.toml") && new[1].1.ends_with("keeping the current keymap"), "{new:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deleted_keymap_restores_defaults() {
        let (mut app, dir) = test_app("reload-deleted-keymap");
        write(&app, "keymap.toml", "[global]\n\"ctrl-q\" = \"none\"\n");
        reload(&mut app, &[ConfigFile::Keymap]);
        assert_eq!(bound(&app, "ctrl-q"), None);
        std::fs::remove_file(app.paths.keymap_file()).unwrap();
        reload(&mut app, &[ConfigFile::Keymap]);
        assert_eq!(bound(&app, "ctrl-q"), Some(Action::App(AppAction::Quit)));
        assert_eq!(last(&app), (Level::Info, "Reloaded keymap.toml".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn config_theme_change_reloads_theme() {
        let (mut app, dir) = test_app("reload-ui-theme");
        write(&app, "config.toml", &format!("[ui]\ntheme = \"light\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.theme, Theme::builtin(&LIGHT, false));
        assert_eq!(last(&app), (Level::Info, "Reloaded config.toml".into()));
        write(&app, "config.toml", &format!("[ui]\ntheme = \"nope\"\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.theme, Theme::builtin(&LIGHT, false));
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.contains("unknown theme") && text.ends_with("keeping the current theme"), "{text}");
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let mine = other.join("mine.toml");
        std::fs::write(&mine, "bg = \"#010203\"\n").unwrap();
        write(&app, "config.toml", &format!("[ui]\ntheme = {:?}\n{NO_LSP}", mine.display().to_string()));
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.theme.bg, Color::Rgb(1, 2, 3));
        if let Some(w) = &app.config_reload.watcher {
            assert!(w.dirs().contains(&other), "{:?}", w.dirs());
        }
        // The theme file itself reloads too.
        std::fs::write(&mine, "bg = \"#040506\"\n").unwrap();
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.bg, Color::Rgb(4, 5, 6));
        assert_eq!(last(&app), (Level::Info, "Reloaded mine.toml".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn omarchy_theme_switch_restyles() {
        use crate::config::omarchy::{self, fixtures};
        let (mut app, dir) = test_app("reload-omarchy");
        let current = dir.join("omarchy-current");
        let set_theme = |colors: &str, name: &str| {
            // As omarchy-theme-set does: a new theme directory renamed over
            // the old one, then theme.name.
            let next = current.join("next-theme");
            std::fs::create_dir_all(&next).unwrap();
            std::fs::write(next.join(omarchy::COLORS_FILE), colors).unwrap();
            let _ = std::fs::remove_dir_all(current.join(omarchy::THEME_DIR));
            std::fs::rename(&next, current.join(omarchy::THEME_DIR)).unwrap();
            std::fs::write(current.join(omarchy::NAME_FILE), name).unwrap();
        };
        set_theme(fixtures::DARK, "catppuccin");
        app.paths.omarchy_dir = Some(current.clone());
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.bg, Color::Rgb(0x1e, 0x1e, 0x2e));
        assert_eq!(last(&app), (Level::Info, "Reloaded the Omarchy theme".into()));
        set_theme(fixtures::LIGHT, "light");
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.bg, Color::Rgb(0xfa, 0xfa, 0xfa));
        // A broken palette keeps the current theme.
        set_theme("[[[", "broken");
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.bg, Color::Rgb(0xfa, 0xfa, 0xfa));
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.starts_with("Omarchy theme: ") && text.ends_with("keeping the current theme"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn broken_theme_toml_keeps_the_old_theme() {
        let (mut app, dir) = test_app("reload-broken-theme");
        write(&app, "theme.toml", "selection_bg = \"#123456\"\n");
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.selection_bg, Color::Rgb(0x12, 0x34, 0x56));
        assert_eq!(last(&app), (Level::Info, "Reloaded theme.toml".into()));
        write(&app, "theme.toml", "[[[");
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Theme]);
        assert_eq!(app.theme.selection_bg, Color::Rgb(0x12, 0x34, 0x56));
        assert_eq!(app.notifications.len(), count + 1, "only the error");
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.contains("theme.toml") && text.ends_with("keeping the current theme"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn theme_reload_restyles_buffers() {
        let (mut app, dir) = test_app("reload-restyle");
        let path = app.workspace.root.join("a.rs");
        app.editor.open_text(path, "fn main() {}\n", false, &app.theme);
        write(&app, "theme.toml", "[syntax]\nkeyword = \"#010203\"\n");
        reload(&mut app, &[ConfigFile::Theme]);
        let b = app.editor.active_buffer_mut().unwrap();
        let rope = b.rope().clone();
        let style = b.syntax.as_mut().unwrap().highlights(&rope, 0, 1).style_at(0).unwrap();
        assert_eq!(style.fg, Some(Color::Rgb(1, 2, 3)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn soft_wrap_default_keeps_each_views_wrap() {
        let (mut app, dir) = test_app("reload-wrap");
        let root = app.workspace.root.clone();
        app.editor.open_text(root.join("a.rs"), "fn main() {}\n", false, &app.theme);
        app.perform(Action::Editor(EditorAction::SplitRight));
        write(&app, "config.toml", &format!("[editor]\nsoft_wrap = true\n{NO_LSP}"));
        reload(&mut app, &[ConfigFile::Config]);
        assert!(!app.editor.active_buffer().unwrap().view.wrap.on);
        app.perform(Action::Editor(EditorAction::NextGroup));
        assert!(!app.editor.active_buffer().unwrap().view.wrap.on, "the other group's view too");
        app.editor.check_invariants();
        app.editor.open_text(root.join("b.rs"), "fn b() {}\n", false, &app.theme);
        assert!(app.editor.active_buffer().unwrap().view.wrap.on, "a file opened now wraps");
        app.editor.check_invariants();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn open_settings_write_is_silent() {
        let (mut app, dir) = test_app("reload-open-settings");
        app.perform(Action::App(AppAction::OpenSettings));
        assert_eq!(std::fs::read_to_string(app.paths.config_file()).unwrap(), SETTINGS_STUB);
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Config]);
        assert_eq!(app.notifications.len(), count);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn snippet_errors(app: &App) -> usize {
        app.notifications.iter().filter(|n| n.level == Level::Error && n.text.starts_with("snippets/")).count()
    }

    #[tokio::test]
    async fn snippet_files_reload_and_report_once() {
        let (mut app, dir) = test_app("reload-snippets");
        let snippets = app.paths.snippets_dir();
        std::fs::create_dir_all(&snippets).unwrap();
        let file = |name: &str, text: &str| std::fs::write(snippets.join(name), text).unwrap();
        let good = "[[snippet]]\nprefix = \"pp\"\nbody = \"PP\"\n";
        file("rust.toml", good);
        reload(&mut app, &[ConfigFile::Snippets]);
        assert!(app.snippets.exact(Some("rust"), "pp").is_some());
        assert_eq!(last(&app), (Level::Info, "Reloaded snippets".into()));
        file("rust.toml", "[[snippet]\n");
        reload(&mut app, &[ConfigFile::Snippets]);
        let (level, text) = last(&app);
        assert_eq!(level, Level::Error);
        assert!(text.starts_with("snippets/rust.toml is invalid"), "{text}");
        assert!(app.snippets.exact(Some("rust"), "pp").is_none());
        assert!(app.snippets.exact(Some("rust"), "fn").is_some(), "built-ins stay");
        let count = app.notifications.len();
        reload(&mut app, &[ConfigFile::Snippets]);
        assert_eq!(app.notifications.len(), count, "unchanged inputs are silent");
        file("all.toml", "[[snippet]]\nprefix = \"aa\"\nbody = \"AA\"\n");
        reload(&mut app, &[ConfigFile::Snippets]);
        assert_eq!(app.notifications.len(), count + 1, "one Info, the bad text did not change");
        assert_eq!(last(&app), (Level::Info, "Reloaded snippets".into()));
        assert_eq!(snippet_errors(&app), 1);
        file("rust.toml", good);
        reload(&mut app, &[ConfigFile::Snippets]);
        assert_eq!(last(&app), (Level::Info, "Reloaded snippets".into()));
        assert!(app.snippets.exact(Some("rust"), "pp").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn snippet_reload_reaches_tab() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, dir) = test_app("reload-snippets-tab");
        std::fs::create_dir_all(app.paths.snippets_dir()).unwrap();
        std::fs::write(app.paths.snippets_dir().join("rust.toml"), "[[snippet]]\nprefix = \"pp\"\nbody = \"PP\"\n").unwrap();
        reload(&mut app, &[ConfigFile::Snippets]);
        let path = app.workspace.root.join("a.rs");
        app.editor.open_text(path, "", false, &app.theme);
        app.focus.set(crate::ui::focus::PanelId::Editor);
        for c in ['p', 'p'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.active_buffer().unwrap().text(), "PP");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_message_wording() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let none = ConfigDiff::default();
        assert_eq!(reload_message(&names(&["config.toml"]), &none), (Level::Info, "Reloaded config.toml".into()));
        assert_eq!(
            reload_message(&names(&["config.toml", "keymap.toml"]), &none),
            (Level::Info, "Reloaded config.toml and keymap.toml".into())
        );
        assert_eq!(
            reload_message(&names(&["config.toml", "keymap.toml", "theme.toml"]), &none).1,
            "Reloaded config.toml, keymap.toml and theme.toml"
        );
        let diff = ConfigDiff {
            changed: vec![
                ("ui.left_width", ReloadClass::Restart),
                ("ui.bottom_height", ReloadClass::Restart),
                ("lsp.servers", ReloadClass::LspRestart),
                ("editor.scrolloff", ReloadClass::Live),
            ],
        };
        assert_eq!(
            reload_message(&names(&["config.toml"]), &diff),
            (
                Level::Warn,
                "Reloaded config.toml; restart jetl to apply ui.left_width, ui.bottom_height; \
                 Restart Language Servers (Help menu) to apply lsp.servers"
                    .into()
            )
        );
        let lsp_only = ConfigDiff { changed: vec![("lsp.request_timeout_ms", ReloadClass::LspRestart)] };
        assert_eq!(
            reload_message(&names(&["config.toml"]), &lsp_only).1,
            "Reloaded config.toml; Restart Language Servers (Help menu) to apply lsp.request_timeout_ms"
        );
    }
}
