//! Stored widths of the left pane of each Git tool window split.

use serde::{Deserialize, Serialize};

/// Columns each side of a separator keeps at least.
pub const MIN_PANE: u16 = 10;

#[cfg_attr(not(test), allow(dead_code))] // Commit, Stash, Shelf: run 42 Slice 2 Task 2
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitSplit {
    Branches,
    Log,
    Commit,
    Stash,
    Shelf,
}

/// Width in columns of the pane left of each separator; `None` keeps the built-in formula.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSplits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branches: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stash: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shelf: Option<u16>,
}

impl GitSplits {
    #[cfg_attr(not(test), allow(dead_code))] // no product reader yet (C3 accessor)
    pub fn get(&self, s: GitSplit) -> Option<u16> {
        match s {
            GitSplit::Branches => self.branches,
            GitSplit::Log => self.log,
            GitSplit::Commit => self.commit,
            GitSplit::Stash => self.stash,
            GitSplit::Shelf => self.shelf,
        }
    }

    pub fn set(&mut self, s: GitSplit, cols: Option<u16>) {
        match s {
            GitSplit::Branches => self.branches = cols,
            GitSplit::Log => self.log = cols,
            GitSplit::Commit => self.commit = cols,
            GitSplit::Stash => self.stash = cols,
            GitSplit::Shelf => self.shelf = cols,
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "session skip_serializing_if, run 42 Slice 3"))]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Width of the pane left of a separator in a body `body_w` wide: `default` without a
/// stored width, else the stored one clamped so both panes keep `MIN_PANE` columns.
pub(super) fn pane_cols(stored: Option<u16>, body_w: u16, default: u16) -> u16 {
    match stored {
        None => default,
        Some(c) => c.clamp(MIN_PANE, body_w.saturating_sub(1 + MIN_PANE).max(MIN_PANE)),
    }
}

#[cfg(test)]
pub(super) fn draw(p: &mut super::GitPanel, w: u16, h: u16) -> ratatui::buffer::Buffer {
    use crate::config::theme::Theme;
    use crate::git::GitService;
    use std::path::PathBuf;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let git = GitService::new(PathBuf::from("/tmp/root"), 0, tx);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    term.draw(|f| p.render(f, f.area(), true, &Theme::default(), &git)).unwrap();
    term.backend().buffer().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [GitSplit; 5] = [GitSplit::Branches, GitSplit::Log, GitSplit::Commit, GitSplit::Stash, GitSplit::Shelf];

    #[test]
    fn get_after_set_for_every_variant() {
        for (i, s) in ALL.into_iter().enumerate() {
            let mut g = GitSplits::default();
            assert_eq!(g.get(s), None);
            g.set(s, Some(i as u16 + 20));
            assert_eq!(g.get(s), Some(i as u16 + 20));
            for o in ALL.into_iter().filter(|o| *o != s) {
                assert_eq!(g.get(o), None);
            }
        }
    }

    #[test]
    fn is_default_only_when_all_none() {
        let mut g = GitSplits::default();
        assert!(g.is_default());
        g.set(GitSplit::Stash, Some(12));
        assert!(!g.is_default());
    }

    #[test]
    fn pane_cols_clamps_and_never_panics() {
        assert_eq!(pane_cols(None, 100, 60), 60);
        assert_eq!(pane_cols(Some(30), 100, 60), 30);
        assert_eq!(pane_cols(Some(3), 100, 60), 10);
        assert_eq!(pane_cols(Some(500), 100, 60), 89);
        assert_eq!(pane_cols(Some(50), 15, 15), 10);
    }

    #[test]
    fn serde_skips_none_and_reads_partial() {
        assert_eq!(serde_json::to_string(&GitSplits::default()).unwrap(), "{}");
        let g: GitSplits = serde_json::from_str(r#"{"log":40}"#).unwrap();
        assert_eq!(g, GitSplits { log: Some(40), ..Default::default() });
    }
}
