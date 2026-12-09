//! The context panels get while handling input.

use std::path::PathBuf;

use tokio::sync::mpsc::UnboundedSender;

use crate::config::Config;
use crate::config::theme::Theme;
use crate::event::{AppMsg, Effect, Level};
use crate::ui::focus::PanelId;
use crate::workspace::Workspace;

/// What panels get while handling input.
pub struct Ctx<'a> {
    pub effects: Vec<Effect>,
    pub config: &'a Config,
    pub theme: &'a Theme,
    pub workspace: &'a Workspace,
    /// Read-only git state: the status snapshot the Git panel shows.
    pub git: &'a crate::git::GitService,
    /// Lets a panel start background work that reports back as an
    /// `AppMsg`; the Find in Files and TODO panels send their search results
    /// through it.
    pub bus: UnboundedSender<AppMsg>,
}

impl Ctx<'_> {
    pub fn notify(&mut self, level: Level, text: impl Into<String>) {
        self.effects.push(Effect::Notify(level, text.into()));
    }
    pub fn open_file(&mut self, p: PathBuf) {
        self.effects.push(Effect::OpenFile(p));
    }
    pub fn focus(&mut self, p: PanelId) {
        self.effects.push(Effect::Focus(p));
    }
}

#[cfg(test)]
pub(crate) use testing::{TestCtx, with_cx};

#[cfg(test)]
mod testing {
    use std::path::Path;

    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    use super::Ctx;
    use crate::config::Config;
    use crate::config::theme::Theme;
    use crate::event::{AppMsg, Effect};
    use crate::git::GitService;
    use crate::workspace::Workspace;

    /// The owned pieces a `Ctx` borrows, for panel tests.
    pub(crate) struct TestCtx {
        pub config: Config,
        pub theme: Theme,
        pub workspace: Workspace,
        pub git: GitService,
        pub bus: UnboundedSender<AppMsg>,
        #[allow(dead_code)] // keeps the channel open; Slice 13 tests may read it
        pub rx: UnboundedReceiver<AppMsg>,
    }

    impl TestCtx {
        pub(crate) fn new() -> Self {
            Self::at(Path::new("/tmp"))
        }

        pub(crate) fn at(root: &Path) -> Self {
            let (bus, rx) = unbounded_channel();
            let git = GitService::new(root.to_path_buf(), 0, bus.clone());
            Self { config: Config::default(), theme: Theme::default(), workspace: Workspace::new(root.to_path_buf()), git, bus, rx }
        }

        pub(crate) fn cx(&self) -> Ctx<'_> {
            Ctx {
                effects: Vec::new(),
                config: &self.config,
                theme: &self.theme,
                workspace: &self.workspace,
                git: &self.git,
                bus: self.bus.clone(),
            }
        }

        /// Runs `f` with a fresh `Ctx`; the effects it left.
        pub(crate) fn run<T>(&self, f: impl FnOnce(&mut Ctx) -> T) -> Vec<Effect> {
            let mut cx = self.cx();
            let _ = f(&mut cx);
            cx.effects
        }
    }

    /// Runs `f` with a throwaway `Ctx` on the `/tmp` workspace; the effects it left.
    pub(crate) fn with_cx<T>(f: impl FnOnce(&mut Ctx) -> T) -> Vec<Effect> {
        TestCtx::new().run(f)
    }
}
