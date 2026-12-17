//! Configuration, paths and logging.

pub mod catalog;
pub mod color;
pub mod edit;
pub mod keymap;
pub mod omarchy;
pub mod reload;
pub mod snippets;
pub mod templates;
pub mod theme;
pub mod watch;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::Deserialize;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Omarchy's `current/` directory, when Omarchy is installed
    /// ([`omarchy::current_dir`]).
    pub omarchy_dir: Option<PathBuf>,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let dirs = ProjectDirs::from("", "", "jetl").context("no home directory")?;
        let state_dir = dirs.state_dir().map(|p| p.to_path_buf()).unwrap_or_else(|| dirs.data_local_dir().to_path_buf());
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            state_dir,
            cache_dir: dirs.cache_dir().to_path_buf(),
            omarchy_dir: omarchy::current_dir(),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn keymap_file(&self) -> PathBuf {
        self.config_dir.join("keymap.toml")
    }
    pub fn theme_file(&self) -> PathBuf {
        self.config_dir.join("theme.toml")
    }
    /// User snippet files (`config/snippets.rs`).
    pub fn snippets_dir(&self) -> PathBuf {
        self.config_dir.join(snippets::SNIPPETS_DIR)
    }
    /// File templates (`config/templates.rs`).
    pub fn templates_dir(&self) -> PathBuf {
        self.config_dir.join(templates::TEMPLATES_DIR)
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.state_dir.join("sessions")
    }
    /// Scratch files (`scratch.rs`), shared by every project; made by the
    /// first scratch.
    pub fn scratches_dir(&self) -> PathBuf {
        self.state_dir.join("scratches")
    }
    /// Local history snapshots (`history/store.rs`), shared by every
    /// project; made by the first snapshot.
    pub fn history_dir(&self) -> PathBuf {
        self.state_dir.join("history")
    }
    pub fn recent_projects_file(&self) -> PathBuf {
        self.state_dir.join("recent_projects.json")
    }

    /// Named tool window layouts (`layouts.rs`), shared by every project.
    pub fn layouts_file(&self) -> PathBuf {
        self.state_dir.join("layouts.json")
    }
    /// Named keyboard macros (`macros.rs`), shared by every project.
    pub fn macros_file(&self) -> PathBuf {
        self.state_dir.join("macros.json")
    }
    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("jetl.log")
    }
    /// Crash dumps of unsaved buffers, one directory per process
    /// (`recovery.rs`).
    pub fn recovery_dir(&self) -> PathBuf {
        self.state_dir.join("recovery")
    }

    /// Shelved changes (`git/shelf.rs`): `<key>/<n>.patch` and `<key>/index.json` per project root.
    pub fn shelf_dir(&self) -> PathBuf {
        self.state_dir.join("shelf")
    }

    /// Unsaved buffers kept by a quit (hot exit), one directory per root (`recovery.rs`).
    pub fn hot_exit_dir(&self) -> PathBuf {
        self.state_dir.join("hot_exit")
    }
}

/// A `jetl.log` larger than this moves to `jetl.log.1` at start.
const LOG_CAP: u64 = 10 * 1024 * 1024;

/// Rename `path` to `path` with extension `log.1` (replacing an older one) when it is larger
/// than `cap`. `Ok(false)`: missing or not over the cap.
fn rotate_log(path: &Path, cap: u64) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > cap => {
            std::fs::rename(path, path.with_extension("log.1"))?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Install a file logger. Returns a guard that must live until exit so the
/// non-blocking writer flushes.
pub fn init_logging(paths: &Paths) -> Result<tracing_appender::non_blocking::WorkerGuard> {
    std::fs::create_dir_all(&paths.state_dir)?;
    let rotated = rotate_log(&paths.log_file(), LOG_CAP);
    let file = std::fs::OpenOptions::new().create(true).append(true).open(paths.log_file())?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("jetl=info"));
    tracing_subscriber::registry().with(filter).with(fmt::layer().with_writer(writer).with_ansi(false).with_target(true)).init();
    tracing::info!("jetl {} starting", env!("CARGO_PKG_VERSION"));
    match rotated {
        Ok(true) => tracing::info!("previous log moved to jetl.log.1"),
        Ok(false) => {}
        Err(e) => tracing::warn!("log rotation failed: {e}"),
    }
    Ok(guard)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    pub editor: EditorConfig,
    pub ui: UiConfig,
    pub git: GitConfig,
    pub worktree: WorktreeConfig,
    pub keymap: KeymapConfig,
    pub files: FilesConfig,
    pub clipboard: ClipboardConfig,
    pub format: FormatConfig,
    pub run: crate::run::RunConfig,
    pub terminal: crate::terminal::TerminalConfig,
    pub lsp: crate::lsp::LspConfig,
    pub debug: crate::dap::config::DebugConfig,
    pub local_history: crate::history::LocalHistoryConfig,
    pub index: IndexConfig,
    pub coverage: CoverageConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    pub tab_width: usize,
    pub max_highlight_bytes: usize,
    pub scrolloff: usize,
    pub hscrolloff: usize,
    pub auto_close: bool,
    pub highlight_occurrences: bool,
    /// Draw a vertical guide at each indent stop of a line's leading whitespace.
    pub indent_guides: bool,
    /// Columns after which a vertical ruler is drawn (0-based cell n) on rows whose text does not reach it; 0 is ignored.
    pub rulers: Vec<usize>,
    /// Colour (), [] and {} by nesting depth (theme styles bracket_1 to bracket_3) in files with a tree-sitter grammar.
    pub bracket_pair_colours: bool,
    /// Show the caret line's blame (author, date, summary) after its text in the focused pane.
    pub inline_blame: bool,
    /// A row at the bottom of each editor pane naming the definitions around the caret.
    pub breadcrumbs: bool,
    /// Pin the header lines of the definitions scrolled past at the top of each editor pane.
    pub sticky_scroll: bool,
    /// Live templates: Tab after a snippet prefix, snippet rows in completion (config/snippets.rs).
    /// Read where used (`app/snippets.rs`), so `apply_config` has nothing to do.
    pub snippets: bool,
    /// The mode a newly opened Markdown file shows in; read where used, so `apply_config` has nothing to do.
    pub markdown_open: crate::editor::preview::MarkdownMode,
    pub trim_trailing_whitespace: bool,
    pub final_newline: bool,
    pub autosave: Autosave,
    pub autosave_idle_ms: u64,
    /// Open tabs beyond this close the least recently used clean, unpinned
    /// tab; 0 means no limit.
    pub max_tabs: usize,
    /// Soft-wrap every file when opened.
    pub soft_wrap: bool,
    /// Files soft-wrapped when opened even with `soft_wrap` off: `*.ext`
    /// matches a name ending in `.ext`, anything else a whole file name.
    pub soft_wrap_files: Vec<String>,
    /// Extra cells the continuation rows of a wrapped line are shifted by,
    /// after the line's own indent (at most half the width together).
    pub soft_wrap_extra_indent: usize,
}

/// When dirty buffers with a path are written without Ctrl+S.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Autosave {
    Off,
    /// When the terminal loses focus (needs focus reporting, which most
    /// terminals and tmux with `focus-events on` provide).
    #[default]
    Focus,
    /// After `autosave_idle_ms` without edits.
    Idle,
}

/// The toolbar widgets of the default `[ui] toolbar_items`, in order (`ui::toolbar::Widget::name`).
pub const DEFAULT_TOOLBAR_ITEMS: [&str; 7] = ["project", "branch", "vcs", "run", "debug", "search", "settings"];

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: String,
    pub left_width: u16,
    pub bottom_height: u16,
    pub double_click_ms: u64,
    pub icons: Icons,
    /// File-type icons before file names (project tree, tabs, file lists).
    pub file_icons: FileIcons,
    /// Color depth: true color or the 256-color palette.
    pub colors: ColorMode,
    /// The top row with the main menu button and the toolbar widgets; hidden in
    /// zen mode and below 12 rows.
    pub toolbar: bool,
    /// The toolbar's widgets by name, ordered within their group (`ui::toolbar::resolve`); unknown names are skipped
    /// with a warning, the menu button is always first and the run widget always shows.
    pub toolbar_items: Vec<String>,
}

/// Color depth of the theme (`ui.colors`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum ColorMode {
    /// True color when `$COLORTERM` is `truecolor` or `24bit`, else 256 colors.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "truecolor")]
    TrueColor,
    /// Every RGB color drawn as the nearest color of the 256-color palette.
    #[serde(rename = "256")]
    Ansi256,
}

impl ColorMode {
    /// Whether RGB colors are drawn as they are, given `$COLORTERM`.
    pub fn truecolor(self, colorterm: Option<&str>) -> bool {
        match self {
            ColorMode::Auto => color::truecolor_from_env(colorterm),
            ColorMode::TrueColor => true,
            ColorMode::Ansi256 => false,
        }
    }
}

/// Symbols on the tool strip and the main menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Icons {
    /// Color emoji, two cells each (needs a color emoji font).
    Emoji,
    /// One-cell symbols that any monospace font has.
    #[default]
    Unicode,
}

/// File-type icons before file names (`ui.file_icons`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileIcons {
    /// No icon; what a component draws until the app sets its mode.
    #[default]
    None,
    /// One ASCII character per file kind.
    Ascii,
    /// Nerd Font glyphs (needs a Nerd Font).
    Nerd,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GitConfig {
    pub pull_mode: String,
    pub log_all: bool,
    pub log_page: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorktreeConfig {
    /// Template for new worktree paths. `{parent}`, `{repo}`, `{branch}` expand.
    pub default_dir: String,
    pub switch_closes_tabs: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KeymapConfig {
    pub mode: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FilesConfig {
    pub show_hidden: bool,
    pub show_ignored: bool,
    /// Watch the project for changes made outside jetl.
    pub watch: bool,
    /// Quitting keeps unsaved changes for the next session instead of asking (hot exit).
    pub hot_exit: bool,
    /// Moving the Project panel's selection onto a file opens it in the preview tab.
    pub preview_on_select: bool,
}

/// System clipboard tools for paste (`util::clipboard`). Empty means
/// detect from the environment; `"none"` turns the tool off.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Prints the clipboard text on stdout.
    pub paste_command: String,
    /// Reads text to put on the clipboard from stdin.
    pub copy_command: String,
}

/// Precomputed code indexes, used for navigation without a language server.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct IndexConfig {
    /// A SCIP index file (`index.scip`), relative to the project root; empty: none.
    pub scip: String,
    /// A shell command that writes the SCIP index, run in the project root by `run.build_scip_index`; empty: none.
    pub scip_command: String,
}

/// Line coverage from an lcov report (`coverage.rs`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CoverageConfig {
    /// An lcov report, relative to the project root or absolute; empty: none.
    pub lcov: String,
}

impl Default for CoverageConfig {
    fn default() -> Self {
        Self { lcov: "lcov.info".into() }
    }
}

/// External formatters (`editor::format`): the buffer text goes in on
/// stdin and the formatted text comes back on stdout.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FormatConfig {
    /// Format before an explicit save (Ctrl+S, save all, Save As).
    pub on_save: bool,
    /// A formatter that has not finished by then is killed.
    pub timeout_ms: u64,
    /// Command and arguments per language id (`LanguageDef::name`); `{path}`
    /// in an argument becomes the file's path. Keys that are not language ids
    /// are dropped here and named by `Config::warnings`.
    #[serde(flatten, deserialize_with = "format_commands")]
    pub commands: std::collections::HashMap<String, Vec<String>>,
}

impl Default for FormatConfig {
    fn default() -> Self {
        Self { on_save: false, timeout_ms: 5000, commands: Default::default() }
    }
}

impl Default for EditorConfig {
    fn default() -> Self {
        Self {
            tab_width: 4,
            max_highlight_bytes: 2 * 1024 * 1024,
            scrolloff: 3,
            hscrolloff: 5,
            auto_close: true,
            highlight_occurrences: true,
            indent_guides: true,
            rulers: Vec::new(),
            bracket_pair_colours: false,
            inline_blame: false,
            breadcrumbs: false,
            sticky_scroll: false,
            snippets: true,
            markdown_open: crate::editor::preview::MarkdownMode::Source,
            trim_trailing_whitespace: true,
            final_newline: true,
            autosave: Autosave::Focus,
            autosave_idle_ms: 1500,
            max_tabs: 0,
            soft_wrap: false,
            soft_wrap_files: ["*.md", "*.txt", "*.rst", "*.adoc"].map(String::from).to_vec(),
            soft_wrap_extra_indent: 0,
        }
    }
}
impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: theme::AUTO.into(),
            left_width: 32,
            bottom_height: 14,
            double_click_ms: 400,
            icons: Icons::Unicode,
            file_icons: FileIcons::Nerd,
            colors: ColorMode::Auto,
            toolbar: true,
            toolbar_items: DEFAULT_TOOLBAR_ITEMS.map(String::from).to_vec(),
        }
    }
}
impl Default for GitConfig {
    fn default() -> Self {
        Self { pull_mode: "ff-only".into(), log_all: true, log_page: 500 }
    }
}
impl Default for WorktreeConfig {
    fn default() -> Self {
        Self { default_dir: "{parent}/{repo}.{branch}".into(), switch_closes_tabs: true }
    }
}
impl Default for KeymapConfig {
    fn default() -> Self {
        Self { mode: "default".into() }
    }
}
impl Default for FilesConfig {
    fn default() -> Self {
        Self { show_hidden: true, show_ignored: false, watch: true, hot_exit: true, preview_on_select: false }
    }
}

/// What reading a config file gave: hot reload compares it with what the
/// file held when it was last processed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FileText {
    /// The file does not exist.
    #[default]
    Missing,
    Text(String),
    /// It exists but cannot be read (or is not UTF-8): the reason.
    Unreadable(String),
}

impl FileText {
    pub fn read(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(t) => FileText::Text(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileText::Missing,
            Err(e) => FileText::Unreadable(e.to_string()),
        }
    }
}

impl Config {
    /// Load `config.toml`. A missing file gives the defaults silently; an
    /// unreadable or invalid one is logged and also gives the defaults, with
    /// a message for a startup notification.
    pub fn load(paths: &Paths) -> (Self, Option<String>) {
        let file = paths.config_file();
        let text = FileText::read(&file);
        let mut parts = Vec::new();
        let cfg = match Self::from_file_text(&text, &file) {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::error!("{e}; using defaults");
                parts.push(format!("{e}; using defaults"));
                Config::default()
            }
        };
        for w in Self::file_warnings(&text, &file) {
            tracing::warn!("{w}");
            parts.push(w);
        }
        (cfg, (!parts.is_empty()).then(|| parts.join("; ")))
    }

    /// [`Config::warnings`] of `text`, each prefixed with `file`; none when
    /// the file is missing or unreadable.
    pub(crate) fn file_warnings(text: &FileText, file: &Path) -> Vec<String> {
        match text {
            FileText::Text(t) => Self::warnings(t).into_iter().map(|w| format!("{}: {w}", file.display())).collect(),
            _ => Vec::new(),
        }
    }

    /// What `parse` ignores or changes silently, in file order: unknown
    /// keys and sections, and integer settings outside their bounds.
    /// `[format]` keys other than `on_save`, `timeout_ms` and language ids
    /// are named too. Text that is not valid TOML gives none (`parse` reports it).
    pub fn warnings(text: &str) -> Vec<String> {
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (section, item) in doc.iter() {
            let Some(table) = item.as_table_like() else {
                out.push(format!("unknown key \"{section}\" (ignored)"));
                continue;
            };
            let prefix = format!("{section}.");
            if !reload::KEYS.iter().any(|(k, _)| k.starts_with(&prefix)) {
                out.push(format!("unknown section [{section}] (ignored)"));
                continue;
            }
            for (key, sub) in table.iter() {
                let full = format!("{section}.{key}");
                if reload::KEYS.iter().any(|(k, _)| *k == full) {
                    if let Some(v) = sub.as_integer()
                        && let Some((min, max, c)) = clamp_int(&full, v)
                    {
                        out.push(format!("{full} = {v} is outside {min}..={max}; using {c}"));
                    }
                } else if section == "format" {
                    if !known_language(key) {
                        out.push(format!("unknown key \"{full}\" (ignored): [format] takes on_save, timeout_ms and language ids"));
                    }
                } else if section == "debug" && sub.is_table_like() {
                    out.push(format!(
                        "unknown key \"{full}\" (ignored): a debug configuration is [run.debug.{key}] in config.toml or [debug.{key}] in .jetl/run.toml"
                    ));
                } else {
                    out.push(format!("unknown key \"{full}\" (ignored)"));
                }
            }
        }
        language_warnings(&doc, &mut out);
        out
    }

    /// The config `text` (read from `file`) holds: the defaults when the
    /// file is missing. The error starts with the path and says nothing
    /// about a fallback; the caller decides that.
    pub fn from_file_text(text: &FileText, file: &Path) -> Result<Config, String> {
        match text {
            FileText::Missing => Ok(Config::default()),
            FileText::Unreadable(e) => Err(format!("{}: {e}", file.display())),
            FileText::Text(t) => Self::parse(t).map_err(|e| format!("{}: {}", file.display(), theme::error_summary(&e.to_string()))),
        }
    }

    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let cfg = toml::from_str::<Config>(text)?;
        let mut raw: toml::Table = toml::from_str(text)?;
        let mut changed = false;
        for (section, value) in raw.iter_mut() {
            let toml::Value::Table(t) = value else { continue };
            for (key, v) in t.iter_mut() {
                if let toml::Value::Integer(i) = v
                    && let Some((_, _, c)) = clamp_int(&format!("{section}.{key}"), *i)
                {
                    *i = c;
                    changed = true;
                }
            }
        }
        if changed { toml::Value::Table(raw).try_into::<Config>() } else { Ok(cfg) }
    }
}

/// Whether `name` is a language id (`LanguageDef::name`). Forces the
/// `LANGUAGES` table, so call it only for a name that needs checking.
pub(crate) fn known_language(name: &str) -> bool {
    crate::editor::syntax::LANGUAGES.iter().any(|l| l.name == name)
}

/// Names every language id in `[lsp.servers.*] languages` and
/// `[debug.adapters.*] languages` that is not in `LANGUAGES` (LSP also takes
/// `"*"` and `"plaintext"`). Entries of another shape are `parse`'s to report.
fn language_warnings(doc: &toml_edit::DocumentMut, out: &mut Vec<String>) {
    for (section, lsp) in [("lsp", true), ("debug", false)] {
        let group = if lsp { "servers" } else { "adapters" };
        let Some(entries) = doc.get(section).and_then(|t| t.as_table_like()).and_then(|t| t.get(group)).and_then(|t| t.as_table_like())
        else {
            continue;
        };
        for (name, entry) in entries.iter() {
            let Some(langs) = entry.as_table_like().and_then(|t| t.get("languages")).and_then(|l| l.as_array()) else { continue };
            for lang in langs.iter().filter_map(|l| l.as_str()) {
                let special = lsp && (lang == crate::lsp::ANY_LANGUAGE || lang == crate::lsp::PLAIN_TEXT);
                if !special && !known_language(lang) {
                    out.push(format!("unknown language \"{lang}\" in {section}.{group}.{name}.languages"));
                }
            }
        }
    }
}

/// `[format]` commands: only language ids are kept, and their value must be a
/// list of words; any other key is dropped (`Config::warnings` names it).
fn format_commands<'de, D: serde::Deserializer<'de>>(d: D) -> Result<std::collections::HashMap<String, Vec<String>>, D::Error> {
    use serde::de::Error;
    let raw = std::collections::HashMap::<String, toml::Value>::deserialize(d)?;
    let mut out = std::collections::HashMap::new();
    for (k, v) in raw {
        if !known_language(&k) {
            continue;
        }
        let words = v
            .try_into::<Vec<String>>()
            .map_err(|_| D::Error::custom(format!("format.{k}: a command is a list of words, like [\"rustfmt\"]")))?;
        out.insert(k, words);
    }
    Ok(out)
}

/// `(min, max, clamped)` for an integer setting `key` whose value `v` is
/// outside its catalog bounds; `None` when in range or not an integer setting.
fn clamp_int(key: &str, v: i64) -> Option<(i64, i64, i64)> {
    let catalog::Kind::Int { min, max } = catalog::setting(key)?.kind else {
        return None;
    };
    (v < min || v > max).then(|| (min, max, v.clamp(min, max)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn coverage_lcov_parses() {
        assert_eq!(Config::default().coverage.lcov, "lcov.info");
        let cfg = Config::parse("[coverage]\nlcov = \"/abs/x.info\"\n").unwrap();
        assert_eq!(cfg.coverage.lcov, "/abs/x.info");
    }

    #[test]
    fn index_scip_command_parses() {
        assert_eq!(Config::default().index.scip_command, "");
        let cfg = Config::parse("[index]\nscip_command = \"rust-analyzer scip .\"\n").unwrap();
        assert_eq!(cfg.index.scip_command, "rust-analyzer scip .");
    }

    use super::*;

    #[test]
    fn int_settings_are_clamped() {
        assert_eq!(Config::parse("[editor]\ntab_width = 0").unwrap().editor.tab_width, 1);
        assert_eq!(Config::parse("[editor]\ntab_width = 99").unwrap().editor.tab_width, 32);
        assert_eq!(Config::parse("[ui]\nleft_width = 0").unwrap().ui.left_width, 1);
        assert_eq!(Config::parse("[editor]\ntab_width = 4").unwrap().editor.tab_width, 4);
        assert!(Config::parse("[editor]\ntab_width = \"wide\"").is_err());
    }

    #[test]
    fn warnings_name_unknown_keys_sections_and_clamps() {
        let text = "[editor]\ntab_widht = 2\ntab_width = 0\n[edtor]\nx = 1\n[format]\nrust = [\"rustfmt\"]\ntimeout_ms = 5\n[[run.tasks]]\nname = \"a\"\n";
        assert_eq!(
            Config::warnings(text),
            [
                "unknown key \"editor.tab_widht\" (ignored)",
                "editor.tab_width = 0 is outside 1..=32; using 1",
                "unknown section [edtor] (ignored)",
            ]
        );
        assert!(Config::warnings("[editor\n").is_empty());
        assert!(Config::warnings("").is_empty());
    }

    #[test]
    fn partial_config_keeps_other_defaults() {
        let cfg = Config::parse("[editor]\ntab_width = 2\n[worktree]\nswitch_closes_tabs = false\n").unwrap();
        assert_eq!(cfg.editor.tab_width, 2);
        assert_eq!(cfg.editor.scrolloff, EditorConfig::default().scrolloff);
        assert!(!cfg.worktree.switch_closes_tabs);
        assert_eq!(cfg.git.pull_mode, "ff-only");
        assert_eq!(cfg.editor.autosave, Autosave::Focus);
        assert_eq!(Config::parse("[editor]\nautosave = \"off\"\n").unwrap().editor.autosave, Autosave::Off);
        assert_eq!(Config::parse("[editor]\nautosave = \"idle\"\n").unwrap().editor.autosave, Autosave::Idle);
        assert!(Config::parse("[editor]\nautosave = \"Idle\"\n").is_err());
        use crate::editor::preview::MarkdownMode;
        assert_eq!(cfg.editor.markdown_open, MarkdownMode::Source);
        assert_eq!(Config::parse("[editor]\nmarkdown_open = \"split\"\n").unwrap().editor.markdown_open, MarkdownMode::Split);
        assert_eq!(Config::parse("[editor]\nmarkdown_open = \"preview\"\n").unwrap().editor.markdown_open, MarkdownMode::Preview);
        assert!(Config::parse("[editor]\nmarkdown_open = \"Split\"\n").is_err());
        assert!(Config::warnings("[editor]\nmarkdown_open = \"preview\"\n").is_empty());
        assert_eq!(cfg.ui.icons, Icons::Unicode);
        assert_eq!(Config::parse("[ui]\nicons = \"emoji\"\n").unwrap().ui.icons, Icons::Emoji);
        assert_eq!(cfg.ui.file_icons, FileIcons::Nerd);
        assert!(!cfg.files.preview_on_select);
        assert!(Config::parse("[files]\npreview_on_select = true\n").unwrap().files.preview_on_select);
        assert!(Config::warnings("[files]\npreview_on_select = true\n").is_empty());
        assert_eq!(Config::parse("[ui]\nfile_icons = \"ascii\"\n").unwrap().ui.file_icons, FileIcons::Ascii);
    }

    #[test]
    fn removed_keys_are_ignored() {
        // `editor.cjk_ambiguous_wide` was reserved and removed; old configs still load.
        let cfg = Config::parse("[editor]\ncjk_ambiguous_wide = true\ntab_width = 2\n").unwrap();
        assert_eq!(cfg.editor.tab_width, 2);
        assert_eq!(Config::parse("[editor]\ntab_width = 3\n").unwrap().editor.tab_width, 3);
        assert_eq!(
            Config::warnings("[editor]\ncjk_ambiguous_wide = true\ntab_width = 2\n"),
            [r#"unknown key "editor.cjk_ambiguous_wide" (ignored)"#]
        );
    }

    #[test]
    fn toolbar_items_parse() {
        assert_eq!(Config::default().ui.toolbar_items, DEFAULT_TOOLBAR_ITEMS);
        let c = Config::parse("[ui]\ntoolbar_items = [\"run\", \"nope\"]\n").unwrap();
        assert_eq!(c.ui.toolbar_items, ["run", "nope"]);
        assert!(Config::parse("[ui]\ntoolbar_items = []\n").unwrap().ui.toolbar_items.is_empty());
    }

    #[test]
    fn color_mode_parses() {
        assert_eq!(Config::default().ui.colors, ColorMode::Auto);
        assert_eq!(Config::parse("[ui]\ncolors = \"256\"\n").unwrap().ui.colors, ColorMode::Ansi256);
        assert_eq!(Config::parse("[ui]\ncolors = \"truecolor\"\n").unwrap().ui.colors, ColorMode::TrueColor);
        assert_eq!(Config::parse("[ui]\ncolors = \"auto\"\n").unwrap().ui.colors, ColorMode::Auto);
        assert!(Config::parse("[ui]\ncolors = \"16\"\n").is_err());
        assert!(ColorMode::Auto.truecolor(Some("24bit")));
        assert!(!ColorMode::Auto.truecolor(None));
        assert!(ColorMode::TrueColor.truecolor(None));
        assert!(!ColorMode::Ansi256.truecolor(Some("truecolor")));
    }

    #[cfg(all(feature = "lang-rust", feature = "lang-ts"))]
    #[test]
    fn format_commands_are_keyed_by_language() {
        let cfg = Config::default().format;
        assert!(!cfg.on_save && cfg.commands.is_empty(), "off unless configured");
        let text = "[format]\non_save = true\ntimeout_ms = 900\nrust = [\"rustfmt\", \"--emit\", \"stdout\"]\n\
                    typescript = [\"prettier\", \"--stdin-filepath\", \"{path}\"]\n";
        let cfg = Config::parse(text).unwrap().format;
        assert!(cfg.on_save);
        assert_eq!(cfg.timeout_ms, 900);
        assert_eq!(cfg.commands["rust"], ["rustfmt", "--emit", "stdout"]);
        assert_eq!(cfg.commands["typescript"][2], "{path}");
        assert_eq!(cfg.commands.len(), 2);
        assert!(Config::parse("[format]\nrust = \"rustfmt\"\n").is_err(), "a command is a list of words");
    }

    #[test]
    fn format_and_debug_misplacements_warn() {
        assert!(Config::parse("[format]\nfoo = 1\n").is_ok());
        let text = "[format]\non_save = true\nrust = [\"rustfmt\"]\nrustt = [\"x\"]\n";
        assert_eq!(Config::warnings(text), ["unknown key \"format.rustt\" (ignored): [format] takes on_save, timeout_ms and language ids"]);
        assert_eq!(Config::parse(text).unwrap().format.commands.len(), 1);
        assert_eq!(
            Config::warnings("[debug]\ninline_values = true\n[debug.app]\nadapter = \"gdb\"\n"),
            [
                "unknown key \"debug.app\" (ignored): a debug configuration is [run.debug.app] in config.toml or [debug.app] in .jetl/run.toml"
            ]
        );
    }

    #[test]
    fn unknown_language_names_warn() {
        let text = "[lsp.servers.py]\ncommand = [\"p\"]\nlanguages = [\"pythn\", \"*\", \"plaintext\"]\nextra = true\n[debug.adapters.x]\ncommand = [\"x\"]\nlanguages = [\"rust\", \"rst\"]\n";
        assert_eq!(
            Config::warnings(text),
            ["unknown language \"pythn\" in lsp.servers.py.languages", "unknown language \"rst\" in debug.adapters.x.languages"]
        );
    }

    /// A fresh directory for one test case.
    fn test_dir(case: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-test-config-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn log_over_the_cap_moves_to_dot_one() {
        let dir = test_dir("log-rotate");
        let log = dir.join("jetl.log");
        std::fs::write(dir.join("jetl.log.1"), "old").unwrap();
        std::fs::write(&log, [b'x'; 17]).unwrap();
        assert!(rotate_log(&log, 16).unwrap());
        assert!(!log.exists());
        assert_eq!(std::fs::read(dir.join("jetl.log.1")).unwrap(), vec![b'x'; 17]);
    }

    #[test]
    fn log_at_or_under_the_cap_stays() {
        let dir = test_dir("log-stay");
        let log = dir.join("jetl.log");
        std::fs::write(&log, [b'x'; 16]).unwrap();
        assert!(!rotate_log(&log, 16).unwrap());
        assert_eq!(std::fs::read(&log).unwrap(), vec![b'x'; 16]);
        assert!(!rotate_log(&dir.join("missing.log"), 16).unwrap());
    }

    #[test]
    fn file_text_read_kinds() {
        let dir = test_dir("filetext");
        assert_eq!(FileText::read(&dir.join("nope.toml")), FileText::Missing);
        std::fs::write(dir.join("a.toml"), "x = 1\n").unwrap();
        assert_eq!(FileText::read(&dir.join("a.toml")), FileText::Text("x = 1\n".into()));
        assert!(matches!(FileText::read(&dir), FileText::Unreadable(_)), "a directory");
        std::fs::write(dir.join("bin.toml"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(FileText::read(&dir.join("bin.toml")), FileText::Unreadable(_)), "not UTF-8");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_from_file_text_errors_have_no_fallback_wording() {
        let file = Path::new("/cfg/config.toml");
        let cfg = Config::from_file_text(&FileText::Missing, file).unwrap();
        assert_eq!(cfg.editor.tab_width, EditorConfig::default().tab_width);
        let ok = Config::from_file_text(&FileText::Text("[editor]\ntab_width = 2\n".into()), file).unwrap();
        assert_eq!(ok.editor.tab_width, 2);
        for text in [
            FileText::Text("[editor\n".into()),
            FileText::Text("[editor]\ntab_width = \"x\"\n".into()),
            FileText::Unreadable("denied".into()),
        ] {
            let e = Config::from_file_text(&text, file).unwrap_err();
            assert!(e.starts_with("/cfg/config.toml: "), "{e}");
            assert!(!e.contains("using defaults"), "{e}");
        }
    }

    #[test]
    fn invalid_config_falls_back() {
        assert!(Config::parse("[editor]\ntab_width = \"wide\"\n").is_err());
        let dir = std::env::temp_dir().join(format!("jetl-test-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths { config_dir: dir.clone(), state_dir: dir.clone(), cache_dir: dir.clone(), omarchy_dir: None };
        assert!(Config::load(&paths).1.is_none());
        std::fs::write(paths.config_file(), "[editor\ntab_width = 2").unwrap();
        let (cfg, msg) = Config::load(&paths);
        assert!(msg.unwrap().contains("using defaults"));
        assert_eq!(cfg.editor.tab_width, 4);
        std::fs::write(paths.config_file(), "[editor]\ntab_widht = 2\n").unwrap();
        let (cfg, msg) = Config::load(&paths);
        assert_eq!(cfg.editor.tab_width, 4);
        let msg = msg.unwrap();
        assert!(msg.ends_with(r#"config.toml: unknown key "editor.tab_widht" (ignored)"#), "{msg}");
        assert!(msg.contains(&dir.display().to_string()), "{msg}");
        std::fs::write(paths.config_file(), "[editor]\nautosave = \"Idle\"\nnope = 1\n").unwrap();
        let (_, msg) = Config::load(&paths);
        let msg = msg.unwrap();
        assert!(msg.contains("using defaults; "), "{msg}");
        let (head, tail) = msg.split_once("using defaults; ").unwrap();
        assert!(!head.contains("editor.nope"), "{msg}");
        assert!(tail.contains(r#"unknown key "editor.nope" (ignored)"#), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
