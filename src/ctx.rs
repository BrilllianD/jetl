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
