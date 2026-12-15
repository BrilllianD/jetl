//! Git operations in progress (Continue / Skip / Abort) and their dialogs.

use super::App;
use crate::actions::{Action, GitAction};
use crate::event::Level;
use crate::git::model::{InProgressKind, ProgressAction, ResetMode};
use crate::git::{GitOp, GitRequest};
use crate::ui::dialog::{Dialog, DialogId, DialogKind, DialogResult};

/// Whether a Git action needs a repository; Escape only moves focus; Init is for exactly
/// that state.
pub(super) fn needs_repo(g: &GitAction) -> bool {
    !matches!(g, GitAction::Escape | GitAction::Init)
}

/// What Stage and Continue shows: `git add <rels> && git <continue args>`,
/// each word shell-quoted, `--` only when a path starts with `-`.
fn stage_and_continue_label(rels: &[String], args: &[String]) -> String {
    let dashes = if rels.iter().any(|r| r.starts_with('-')) { " --" } else { "" };
    let word = |w: &String| crate::util::text::quote_word(w);
    format!(
        "git add{dashes} {} && git {}",
        rels.iter().map(word).collect::<Vec<_>>().join(" "),
        args.iter().map(word).collect::<Vec<_>>().join(" ")
    )
}

/// The arguments a progress step runs with. A rebase Continue strips the `#` lines of the
/// commit message whatever the user's `commit.cleanup` says (git would keep them without an
/// editor session); the label keeps the plain command.
fn progress_steps(kind: InProgressKind, action: ProgressAction, args: Vec<String>) -> Vec<String> {
    if kind == InProgressKind::Rebase && action == ProgressAction::Continue {
        ["-c", "commit.cleanup=strip"].into_iter().map(String::from).chain(args).collect()
    } else {
        args
    }
}

impl App {
    /// The shelf directory of this project root (`git::shelf::root_dir`).
    pub(super) fn shelf_dir(&self) -> std::path::PathBuf {
        crate::git::shelf::root_dir(&self.paths.shelf_dir(), &self.workspace.root)
    }

    /// Git > Continue / Skip / Abort Operation.
    pub(super) fn progress_request(&mut self, action: ProgressAction) {
        let Some(ip) = self.in_progress() else {
            return self.notify(Level::Info, "No merge, rebase, cherry-pick or revert in progress");
        };
        let kind = ip.kind;
        let Some(args) = kind.args(action) else {
            let verb = match action {
                ProgressAction::Continue => "continue",
                ProgressAction::Skip => "skip",
                ProgressAction::Abort => "abort",
            };
            return self.notify(Level::Info, format!("Git cannot {verb} a {}", kind.name()));
        };
        if action == ProgressAction::Continue {
            let rels = self.conflicted();
            if !rels.is_empty() {
                let mut list = rels.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                if rels.len() > 3 {
                    list.push_str(", …");
                }
                let msg = format!(
                    "{} file(s) still have conflicts: {list}.\nStage and Continue stages them as they are, conflict markers included.",
                    rels.len()
                );
                let id = DialogId::ContinueWithConflicts { kind, rels };
                self.dialog = Some(Dialog::confirm(id, "Continue", &msg, &["Resolve…", "Stage and Continue", "Cancel"]));
                return;
            }
        }
        if action == ProgressAction::Abort {
            let msg = format!(
                "Abort the {}?\nThe branch goes back to where it was; Local History keeps a copy of the changed files.",
                kind.name()
            );
            self.dialog = Some(Dialog::confirm(DialogId::AbortOperation(kind), "Abort", &msg, &["Abort", "Cancel"]));
            return;
        }
        let label = format!("git {}", args.join(" "));
        self.git.run_cli_steps_as(GitOp::Progress { kind, action }, vec![progress_steps(kind, action, args)], label);
    }

    /// The interactive rebase plan arrived: its refusal as a warning, else the todo dialog.
    pub(super) fn rebase_plan_loaded(&mut self, result: Result<crate::git::rebase::RebasePlan, String>) {
        match result {
            Err(e) => self.notify(Level::Warn, e),
            Ok(plan) if plan.entries.is_empty() => self.notify(Level::Warn, "Nothing to rebase"),
            Ok(plan) => self.dialog = Some(Dialog::rebase(crate::ui::rebase::RebaseForm::new(plan))),
        }
    }

    /// Whether `action` is a Git action and the root is known to be in no repository.
    pub(super) fn git_repo_missing(&self, action: &Action) -> bool {
        matches!(action, Action::Git(g) if needs_repo(g)) && self.git.has_repo() == Some(false)
    }

    /// Git > Initialize Git Repository: `git init` in the root, only when it is in no repository.
    pub(super) fn git_init(&mut self) {
        match self.git.has_repo() {
            Some(false) => {
                self.git.run_cli_steps_as(GitOp::Init, vec![vec!["init".to_string()]], "git init".to_string());
            }
            Some(true) => self.notify(Level::Info, "Already a git repository"),
            None => self.notify(Level::Info, "Git status is still loading"),
        }
    }

    /// Whether `action` makes sense now: Git actions need a repository, the operation actions
    /// need one in progress.
    pub(super) fn git_action_available(&self, action: &Action) -> bool {
        if self.git_repo_missing(action) {
            return false;
        }
        if let Action::Git(GitAction::Init) = action {
            return self.git.has_repo() == Some(false);
        }
        let wanted = match action {
            Action::Git(GitAction::ContinueOperation) => ProgressAction::Continue,
            Action::Git(GitAction::SkipOperation) => ProgressAction::Skip,
            Action::Git(GitAction::AbortOperation) => ProgressAction::Abort,
            _ => return true,
        };
        self.in_progress().is_some_and(|ip| ip.kind.args(wanted).is_some())
    }

    /// Git > Push…: Push, the two toggles (each reopens the dialog with
    /// its flag flipped and `selected` kept), Cancel.
    pub(super) fn push_dialog(&mut self, tags: bool, force_lease: bool, selected: usize) {
        let mark = |on: bool| if on { "[x]" } else { "[ ]" };
        let branch = self.branch_label().unwrap_or_else(|| "HEAD".into());
        let runs =
            crate::git::cli::push_steps(force_lease, tags).iter().map(|s| format!("git {}", s.join(" "))).collect::<Vec<_>>().join(" && ");
        let msg = format!(
            "Push '{branch}' to its upstream.\nTags: also push every local tag.\nForce with lease: overwrite the remote branch only\nif it is still where it was last fetched.\nRuns: {runs}"
        );
        let tags_b = format!("Tags {}", mark(tags));
        let force_b = format!("Force with lease {}", mark(force_lease));
        let mut d = Dialog::confirm(DialogId::PushOptions { tags, force_lease }, "Push", &msg, &["Push", &tags_b, &force_b, "Cancel"]);
        if let DialogKind::Confirm { selected: s, .. } = &mut d.kind {
            *s = selected;
        }
        self.dialog = Some(d);
    }

    /// The answers of the Continue and Abort dialogs; false for other dialogs.
    pub(super) fn finish_git_ops_dialog(&mut self, id: &DialogId, res: &DialogResult) -> bool {
        match (id, res) {
            (DialogId::ContinueWithConflicts { .. }, DialogResult::Button(0)) => self.resolve_conflicts(),
            (DialogId::ContinueWithConflicts { kind, rels }, DialogResult::Button(1)) => {
                if let Some(args) = kind.args(ProgressAction::Continue) {
                    // `rels` are relative to the work tree, the command runs in the project root.
                    // The label shows the plain paths, not the pathspec magic.
                    let label = stage_and_continue_label(rels, &args);
                    let add = ["add".to_string(), "--".to_string()]
                        .into_iter()
                        .chain(rels.iter().map(|r| format!(":(top,literal){r}")))
                        .collect();
                    self.git.run_cli_steps_as(
                        GitOp::Progress { kind: *kind, action: ProgressAction::Continue },
                        vec![add, progress_steps(*kind, ProgressAction::Continue, args)],
                        label,
                    );
                }
            }
            (DialogId::AbortOperation(kind), DialogResult::Button(0)) => {
                if let Some(args) = kind.args(ProgressAction::Abort) {
                    self.git.run_cli_steps(GitOp::Progress { kind: *kind, action: ProgressAction::Abort }, vec![args]);
                }
            }
            (DialogId::ResetMode { sha }, DialogResult::Choice(i)) => match ResetMode::ALL.get(*i) {
                Some(ResetMode::Hard) => {
                    let msg = format!(
                        "Reset hard to {}?\nUncommitted changes in tracked files are discarded; Local History keeps a copy of the changed files.",
                        &sha[..sha.len().min(8)]
                    );
                    self.dialog = Some(Dialog::confirm(DialogId::ResetHard { sha: sha.clone() }, "Reset Hard", &msg, &["Reset", "Cancel"]));
                }
                Some(&mode) => self.git_request(GitRequest::Reset { sha: sha.clone(), mode }),
                None => {}
            },
            (DialogId::ResetHard { sha }, DialogResult::Button(0)) => {
                self.git_request(GitRequest::Reset { sha: sha.clone(), mode: ResetMode::Hard });
            }
            (DialogId::PushOptions { tags, force_lease }, DialogResult::Button(0)) => {
                self.git_request(GitRequest::PushWith { tags: *tags, force_lease: *force_lease });
            }
            (DialogId::PushOptions { tags, force_lease }, DialogResult::Button(1)) => self.push_dialog(!*tags, *force_lease, 1),
            (DialogId::PushOptions { tags, force_lease }, DialogResult::Button(2)) => self.push_dialog(*tags, !*force_lease, 2),
            (DialogId::ShelveName(what), DialogResult::Text(t)) => {
                let name = t.trim();
                let name = if name.is_empty() { what.fallback_name() } else { name.to_string() };
                self.git_request(GitRequest::Shelve { name, what: what.clone() });
            }
            (DialogId::ShelfDelete { id, name }, DialogResult::Button(0)) => {
                self.git_request(GitRequest::ShelfDelete { id: *id, name: name.clone() });
            }
            (
                DialogId::ShelveName(_)
                | DialogId::ShelfDelete { .. }
                | DialogId::PushOptions { .. }
                | DialogId::ContinueWithConflicts { .. }
                | DialogId::AbortOperation(_)
                | DialogId::ResetMode { .. }
                | DialogId::ResetHard { .. },
                _,
            ) => {}
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::actions::{Action, GitAction};
    use crate::app::App;
    use crate::app::tests::{feed_status, handle_next, init_repo, settle_startup_status, test_app, with_history};
    use crate::event::{AppMsg, Level};
    use crate::git::cli::testing::git;
    use crate::git::model::{InProgress, InProgressKind};
    use crate::git::{GitMsg, GitRequest};
    use crate::ui::dialog::{DialogId, DialogKind, DialogResult};

    fn op_done(m: &AppMsg) -> bool {
        matches!(m, AppMsg::Git(GitMsg::OpDone { .. }))
    }

    fn log_page(m: &AppMsg) -> bool {
        matches!(m, AppMsg::Git(GitMsg::Log { .. }))
    }

    fn last_note(app: &App) -> String {
        app.notifications.last().unwrap().text.clone()
    }

    /// Two branches that change `a.txt` differently; leaves `main` checked
    /// out and returns its name.
    fn diverged(app: &App) -> String {
        init_repo(app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        let main = crate::git::repo::status(&root).unwrap().branch.unwrap();
        git(&root, &["switch", "-qc", "dev"]);
        std::fs::write(root.join("a.txt"), "dev\n").unwrap();
        git(&root, &["commit", "-qam", "dev change"]);
        git(&root, &["switch", "-q", &main]);
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        git(&root, &["commit", "-qam", "main change"]);
        main
    }

    fn has(app: &App, id: &str) -> bool {
        app.palette_actions().iter().any(|e| e.id == id)
    }

    #[tokio::test]
    async fn no_repo_disables_git_rows_until_a_repo_appears() {
        let (mut app, dir) = test_app("no-repo-rows");
        feed_status(&mut app, 1);
        assert_eq!(app.git.has_repo(), Some(false));
        assert!(!has(&app, "git.push"));
        assert!(!has(&app, "git.file_history"));
        assert!(has(&app, "git.escape"));
        assert!(has(&app, "tool_window.git"));
        let git_rows = |app: &App| {
            let bar = app.build_main_menu();
            let menu = bar.menus().iter().find(|m| m.title == "Git").unwrap().clone();
            menu.items.into_iter().filter(|i| matches!(i.action, Some(Action::Git(_)))).collect::<Vec<_>>()
        };
        let rows = git_rows(&app);
        assert!(!rows.is_empty());
        let enabled: Vec<&str> = rows.iter().filter(|i| i.enabled).map(|i| i.label.as_str()).collect();
        assert_eq!(enabled, vec!["Initialize Git Repository"]);
        init_repo(&app, &[("a.txt", "a\n")]);
        feed_status(&mut app, 2);
        assert_eq!(app.git.has_repo(), Some(true));
        assert!(has(&app, "git.push"));
        assert!(git_rows(&app).iter().any(|i| i.label.starts_with("Push") && i.enabled));
        assert!(git_rows(&app).iter().any(|i| i.action == Some(Action::Git(GitAction::Init)) && !i.enabled));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `App::new` already asked for status seq 1, so this `refresh_status` only sets `pending`. `handle_next` skips
    /// seq 1; it must still hand it to `handle_msg`, or the follow-up walk (seq 2) never starts. Catches: the Status
    /// arm removed from `handle_next`.
    #[tokio::test]
    async fn handle_next_passes_a_skipped_git_status_through() {
        let (mut app, dir) = test_app("git-status-through");
        app.git.refresh_status();
        handle_next(&mut app, |m| matches!(m, AppMsg::Git(GitMsg::Status { seq, .. }) if *seq >= 2)).await;
        assert_eq!(app.git.has_repo(), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn init_from_the_menu_turns_the_git_rows_on() {
        let (mut app, dir) = test_app("git-init-flow");
        // `App::new` already asked for the first status: a second request would queue a follow-up that the waits below drop.
        handle_next(&mut app, |m| matches!(m, AppMsg::Git(GitMsg::Status { .. }))).await;
        assert_eq!(app.git.has_repo(), Some(false));
        let git_rows = |app: &App| {
            let bar = app.build_main_menu();
            let menu = bar.menus().iter().find(|m| m.title == "Git").unwrap().clone();
            menu.items.into_iter().filter(|i| matches!(i.action, Some(Action::Git(_)))).collect::<Vec<_>>()
        };
        let rows = git_rows(&app);
        let enabled: Vec<&str> = rows.iter().filter(|i| i.enabled).map(|i| i.label.as_str()).collect();
        assert_eq!(enabled, vec!["Initialize Git Repository"]);
        let init = rows.iter().find(|i| i.enabled).unwrap().action.clone().unwrap();
        app.perform(init);
        handle_next(&mut app, op_done).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::Git(GitMsg::Status { .. }))).await;
        assert!(app.workspace.root.join(".git").is_dir());
        assert!(app.notifications.iter().any(|n| (n.level, n.text.as_str()) == (Level::Info, "Initialized a Git repository")));
        assert_eq!(app.git.has_repo(), Some(true));
        let rows = git_rows(&app);
        let on = |label: &str| rows.iter().any(|i| i.label == label && i.enabled);
        assert!(rows.iter().any(|i| i.action == Some(Action::Git(GitAction::Init)) && !i.enabled));
        for label in ["Commit…", "Push", "Pull", "Fetch", "Branches…"] {
            assert!(on(label), "{label} should be enabled");
        }
        assert!(has(&app, "git.push"));
        assert!(!has(&app, "git.init"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_repo_gates_context_menus_and_keys() {
        use crate::actions::AppAction;
        use crate::event::Effect;
        use crate::ui::focus::ToolWindowId;
        use crate::ui::menu::{ContextMenu, MenuItem};
        let (mut app, dir) = test_app("no-repo-ctx");
        feed_status(&mut app, 1);
        assert_eq!(app.git.has_repo(), Some(false));
        let menu = |rows: Vec<MenuItem>| Effect::ContextMenu(ContextMenu::new(rows, 0, 0));
        app.apply_effects(vec![menu(vec![
            MenuItem::new("Show History", Action::Git(GitAction::FileHistory)),
            MenuItem::new("Hide Toolbar", Action::App(AppAction::ToggleToolbar)),
        ])]);
        let m = app.menu.as_ref().unwrap();
        assert!(!m.items[0].enabled);
        assert!(m.items[1].enabled);
        app.menu = None;
        app.perform(Action::Git(GitAction::Push));
        let n = app.notifications.last().unwrap();
        assert_eq!((n.level, n.text.as_str()), (Level::Info, "Not a git repository"));
        assert!(!app.layout.is_visible(ToolWindowId::Git));
        // TabStash is outside the tool-window show list, so only the gate keeps the window hidden.
        app.perform(Action::Git(GitAction::TabStash));
        assert!(!app.layout.is_visible(ToolWindowId::Git));
        assert!(!app.focus.is(crate::ui::focus::PanelId::Git));
        let count = app.notifications.len();
        app.perform(Action::Git(GitAction::Escape));
        assert_eq!(app.notifications.len(), count);
        init_repo(&app, &[("a.txt", "a\n")]);
        feed_status(&mut app, 2);
        app.apply_effects(vec![menu(vec![
            MenuItem::new("Continue", Action::Git(GitAction::ContinueOperation)),
            MenuItem::new("History", Action::Git(GitAction::FileHistory)),
        ])]);
        let m = app.menu.as_ref().unwrap();
        assert!(m.items.iter().all(|i| i.enabled));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn context_menu_is_untouched_unless_the_repo_is_known_missing() {
        use crate::event::Effect;
        use crate::ui::menu::{ContextMenu, MenuItem};
        let (mut app, dir) = test_app("ctx-untouched");
        assert_eq!(app.git.has_repo(), None);
        let mut off = MenuItem::new("Off", Action::Git(GitAction::Fetch));
        off.enabled = false;
        let build = || {
            let mut first = MenuItem::new("Plain", Action::Git(GitAction::Push));
            first.enabled = false;
            let mut sub = MenuItem::submenu("Sub", vec![off.clone()]);
            sub.enabled = true;
            Effect::ContextMenu(ContextMenu::new(vec![first, sub], 0, 0))
        };
        for repo in [None, Some(true)] {
            if repo.is_some() {
                init_repo(&app, &[("a.txt", "a\n")]);
                feed_status(&mut app, 1);
            }
            assert_eq!(app.git.has_repo(), repo);
            app.apply_effects(vec![build()]);
            let m = app.menu.take().unwrap();
            assert!(m.items[1].enabled, "{repo:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rebase_conflict_stage_and_continue() {
        let (mut app, dir) = test_app("rebase-continue");
        settle_startup_status(&mut app).await;
        with_history(&mut app);
        let main = diverged(&app);
        let root = app.workspace.root.clone();
        git(&root, &["switch", "-q", "dev"]);
        feed_status(&mut app, 1);
        assert!(!has(&app, "git.continue_operation"));
        app.git_request(GitRequest::Rebase(main));
        handle_next(&mut app, op_done).await;
        let note = last_note(&app);
        assert!(note.starts_with("Rebase stopped on conflicts") && note.contains("Continue Operation"), "{note}");
        feed_status(&mut app, 2);
        let d = app.dialog.take().expect("resolve conflicts");
        assert!(matches!(d.id, DialogId::ResolveConflictPick(_)), "{:?}", d.id);
        assert_eq!(app.in_progress(), Some(InProgress { kind: InProgressKind::Rebase, step: Some((1, 1)) }));
        for id in ["git.continue_operation", "git.skip_operation", "git.abort_operation"] {
            assert!(has(&app, id), "{id}");
        }
        std::fs::write(root.join("a.txt"), "both\n").unwrap();
        app.perform(Action::Git(GitAction::ContinueOperation));
        let d = app.dialog.take().expect("continue dialog");
        assert_eq!(d.id, DialogId::ContinueWithConflicts { kind: InProgressKind::Rebase, rels: vec!["a.txt".into()] });
        app.finish_dialog(d.id, DialogResult::Button(1));
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Rebase finished");
        let st = crate::git::repo::status(&root).unwrap();
        assert_eq!(st.branch.as_deref(), Some("dev"));
        assert_eq!(st.in_progress, None);
        assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "dev change");
        assert_eq!(git(&root, &["log", "-1", "--format=%s", "HEAD~1"]), "main change");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "both\n");
        let rows = crate::app::history::tests::snapshots(&app, &root.join("a.txt"));
        assert!(rows.iter().any(|(label, text)| label == "Before git add a.txt && git rebase --continue" && text == "both\n"), "{rows:?}");
        assert!(rows.iter().all(|(label, _)| !label.contains(":(top")), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_and_continue_label_is_the_plain_command() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let cont = s(&["rebase", "--continue"]);
        assert_eq!(super::stage_and_continue_label(&s(&["a.txt"]), &cont), "git add a.txt && git rebase --continue");
        assert_eq!(super::stage_and_continue_label(&s(&["a.txt", "sub/c.txt"]), &cont), "git add a.txt sub/c.txt && git rebase --continue");
        assert_eq!(super::stage_and_continue_label(&s(&["a b.txt", "-x"]), &cont), "git add -- 'a b.txt' -x && git rebase --continue");
    }

    #[tokio::test]
    async fn rebase_stage_and_continue_from_a_subdirectory_project() {
        let (mut app, dir) = test_app("rebase-subdir");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("top.txt", "t\n")]);
        let top = app.workspace.root.clone();
        let main = crate::git::repo::status(&top).unwrap().branch.unwrap();
        let sub = top.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), "a\n").unwrap();
        git(&top, &["add", "."]);
        git(&top, &["commit", "-qm", "sub"]);
        git(&top, &["switch", "-qc", "dev"]);
        std::fs::write(sub.join("a.txt"), "dev\n").unwrap();
        git(&top, &["commit", "-qam", "dev change"]);
        git(&top, &["switch", "-q", &main]);
        std::fs::write(sub.join("a.txt"), "main\n").unwrap();
        git(&top, &["commit", "-qam", "main change"]);
        git(&top, &["switch", "-q", "dev"]);
        app.workspace.root = sub.clone();
        app.git.root = sub.clone();
        app.git_request(GitRequest::Rebase(main));
        handle_next(&mut app, op_done).await;
        feed_status(&mut app, 1);
        app.dialog.take();
        std::fs::write(sub.join("a.txt"), "both\n").unwrap();
        app.perform(Action::Git(GitAction::ContinueOperation));
        let d = app.dialog.take().expect("continue dialog");
        assert_eq!(d.id, DialogId::ContinueWithConflicts { kind: InProgressKind::Rebase, rels: vec!["sub/a.txt".into()] });
        app.finish_dialog(d.id, DialogResult::Button(1));
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Rebase finished");
        assert_eq!(crate::git::repo::status(&top).unwrap().in_progress, None);
        assert_eq!(git(&top, &["log", "-1", "--format=%s"]), "dev change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn staging_runs_the_clean_filter_driver() {
        let (mut app, dir) = test_app("stage-filter");
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        git(&root, &["config", "filter.up.clean", "tr a-z A-Z"]);
        std::fs::write(root.join(".gitattributes"), "*.txt filter=up\n").unwrap();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        app.git_request(GitRequest::Stage(vec!["a.txt".into()]));
        handle_next(&mut app, op_done).await;
        assert_eq!(git(&root, &["show", ":a.txt"]), "HELLO");
        std::fs::write(root.join("b.txt"), "bee\n").unwrap();
        app.git_request(GitRequest::StageAll);
        handle_next(&mut app, op_done).await;
        assert_eq!(git(&root, &["show", ":b.txt"]), "BEE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn staging_reports_a_failing_required_filter() {
        let (mut app, dir) = test_app("stage-filter-bad");
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        git(&root, &["config", "filter.bad.clean", "false"]);
        git(&root, &["config", "filter.bad.required", "true"]);
        std::fs::write(root.join(".gitattributes"), "*.txt filter=bad\n").unwrap();
        std::fs::write(root.join("a.txt"), "edited\n").unwrap();
        app.git_request(GitRequest::Stage(vec!["a.txt".into()]));
        handle_next(&mut app, op_done).await;
        let n = app.notifications.last().unwrap();
        assert_eq!(n.level, Level::Error, "{}", n.text);
        assert!(n.text.contains("external filter 'false' failed"), "{}", n.text);
        assert_eq!(git(&root, &["show", ":a.txt"]), "a");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn staging_records_a_deletion_and_works_from_a_subdirectory() {
        let (mut app, dir) = test_app("stage-subdir");
        init_repo(&app, &[("a.txt", "a\n")]);
        let top = app.workspace.root.clone();
        let sub = top.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("b.txt"), "b\n").unwrap();
        git(&top, &["add", "."]);
        git(&top, &["commit", "-qm", "sub"]);
        std::fs::remove_file(top.join("a.txt")).unwrap();
        std::fs::write(sub.join("b.txt"), "b2\n").unwrap();
        std::fs::write(top.join("-x.txt"), "x\n").unwrap();
        app.workspace.root = sub.clone();
        app.git.root = sub.clone();
        app.git_request(GitRequest::Stage(vec!["a.txt".into(), "sub/b.txt".into(), "-x.txt".into()]));
        handle_next(&mut app, op_done).await;
        let staged = git(&top, &["diff", "--cached", "--name-status"]);
        let mut lines: Vec<&str> = staged.lines().collect();
        lines.sort();
        assert_eq!(lines, vec!["A\t-x.txt", "D\ta.txt", "M\tsub/b.txt"]);
        std::fs::write(top.join("c.txt"), "c\n").unwrap();
        app.git_request(GitRequest::StageAll);
        handle_next(&mut app, op_done).await;
        assert!(git(&top, &["diff", "--cached", "--name-status"]).lines().any(|l| l == "A\tc.txt"));
        app.git_request(GitRequest::Stage(vec![]));
        assert!(app.git.busy.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stage_resolved_runs_git_add() {
        let (mut app, dir) = test_app("stage-resolved");
        diverged(&app);
        let root = app.workspace.root.clone();
        app.git_request(GitRequest::Merge("dev".into()));
        handle_next(&mut app, op_done).await;
        std::fs::write(root.join("a.txt"), "both\n").unwrap();
        app.git_request(GitRequest::StageResolved("a.txt".into()));
        handle_next(&mut app, op_done).await;
        assert_eq!(git(&root, &["ls-files", "-u"]), "");
        assert_eq!(git(&root, &["show", ":a.txt"]), "both");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rebase_abort_restores_the_branch() {
        let (mut app, dir) = test_app("rebase-abort");
        settle_startup_status(&mut app).await;
        with_history(&mut app);
        let main = diverged(&app);
        let root = app.workspace.root.clone();
        git(&root, &["switch", "-q", "dev"]);
        let before = git(&root, &["rev-parse", "dev"]);
        app.git_request(GitRequest::Rebase(main));
        handle_next(&mut app, op_done).await;
        feed_status(&mut app, 1);
        app.dialog.take();
        app.perform(Action::Git(GitAction::AbortOperation));
        let d = app.dialog.take().expect("abort dialog");
        assert_eq!(d.id, DialogId::AbortOperation(InProgressKind::Rebase));
        assert!(d.message.contains("Local History"), "{}", d.message);
        app.finish_dialog(d.id, DialogResult::Button(0));
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Rebase aborted");
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), before);
        let st = crate::git::repo::status(&root).unwrap();
        assert_eq!(st.branch.as_deref(), Some("dev"));
        assert_eq!(st.in_progress, None);
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "dev\n");
        let rows = crate::app::history::tests::snapshots(&app, &root.join("a.txt"));
        assert!(rows.iter().any(|(label, text)| label == "Before git rebase --abort" && text.contains("<<<<<<<")), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cherry_pick_conflict_skip_and_commit_refused() {
        let (mut app, dir) = test_app("cherry-skip");
        settle_startup_status(&mut app).await;
        diverged(&app);
        let root = app.workspace.root.clone();
        let dev = git(&root, &["rev-parse", "dev"]);
        app.git_request(GitRequest::CherryPick(dev));
        handle_next(&mut app, op_done).await;
        feed_status(&mut app, 1);
        app.dialog.take();
        assert_eq!(app.in_progress().map(|ip| ip.kind), Some(InProgressKind::CherryPick));
        app.git_request(GitRequest::Commit { message: "x".into(), push: false, amend: false });
        assert_eq!(last_note(&app), "A cherry-pick is in progress: Git > Continue Operation commits it");
        assert!(app.git.busy.is_empty());
        app.perform(Action::Git(GitAction::SkipOperation));
        assert!(app.dialog.is_none());
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Skipped the commit");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "main\n");
        assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "main change");
        assert_eq!(crate::git::repo::status(&root).unwrap().in_progress, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn merge_has_no_skip() {
        let (mut app, dir) = test_app("merge-no-skip");
        settle_startup_status(&mut app).await;
        diverged(&app);
        app.git_request(GitRequest::Merge("dev".into()));
        handle_next(&mut app, op_done).await;
        feed_status(&mut app, 1);
        app.dialog.take();
        app.perform(Action::Git(GitAction::SkipOperation));
        assert_eq!(last_note(&app), "Git cannot skip a merge");
        assert!(app.git.busy.is_empty());
        assert!(has(&app, "git.continue_operation") && has(&app, "git.abort_operation"));
        assert!(!has(&app, "git.skip_operation"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `a.txt` is `b\n` after a second commit; returns the first commit.
    fn two_commits(app: &App) -> String {
        init_repo(app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        std::fs::write(root.join("a.txt"), "b\n").unwrap();
        git(&root, &["commit", "-qam", "second"]);
        git(&root, &["rev-parse", "HEAD~1"])
    }

    #[tokio::test]
    async fn reset_soft_from_the_log_menu_keeps_changes_staged() {
        let (mut app, dir) = test_app("reset-soft");
        settle_startup_status(&mut app).await;
        let first = two_commits(&app);
        let root = app.workspace.root.clone();
        feed_status(&mut app, 1);
        app.perform(Action::Git(GitAction::TabLog));
        let filter = app.git_panel.log_filter().clone();
        let out = crate::git::cli::test_git().args(crate::git::cli::log_args(0, 100, true, &filter)).current_dir(&root).output().unwrap();
        let rows = crate::git::cli::parse_log(&String::from_utf8_lossy(&out.stdout));
        let g = app.git.generation;
        app.handle_msg(AppMsg::Git(GitMsg::Log { generation: g, skip: 0, filter, result: Ok(rows) }));
        app.perform(Action::Git(GitAction::Down));
        assert_eq!(app.git_panel.log_cursor(), 1);
        app.perform(Action::Git(GitAction::LogReset));
        let d = app.dialog.take().expect("reset dialog");
        assert!(matches!(&d.id, DialogId::ResetMode { sha } if *sha == first), "{:?}", d.id);
        assert!(d.message.contains("init") && d.message.contains("reflog"), "{}", d.message);
        app.finish_dialog(d.id, DialogResult::Choice(0));
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), format!("Reset to {} (soft)", &first[..8]));
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), first);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "a.txt");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reset_mixed_keeps_changes_unstaged() {
        let (mut app, dir) = test_app("reset-mixed");
        let first = two_commits(&app);
        let root = app.workspace.root.clone();
        app.finish_dialog(DialogId::ResetMode { sha: first.clone() }, DialogResult::Choice(1));
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), format!("Reset to {} (mixed)", &first[..8]));
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), first);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(&root, &["diff", "--name-only"]), "a.txt");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "b\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reset_hard_asks_and_snapshots_first() {
        use crate::ui::dialog::DialogKind;
        let (mut app, dir) = test_app("reset-hard");
        with_history(&mut app);
        let first = two_commits(&app);
        let root = app.workspace.root.clone();
        std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
        app.finish_dialog(DialogId::ResetMode { sha: first.clone() }, DialogResult::Choice(2));
        let d = app.dialog.take().expect("hard confirm");
        assert_eq!(d.id, DialogId::ResetHard { sha: first.clone() });
        assert!(matches!(&d.kind, DialogKind::Confirm { buttons, .. } if buttons == &["Reset", "Cancel"]), "{:?}", d.kind);
        assert!(d.message.contains("Local History"), "{}", d.message);
        app.finish_dialog(d.id, DialogResult::Button(0));
        handle_next(&mut app, op_done).await;
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), first);
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
        let rows = crate::app::history::tests::snapshots(&app, &root.join("a.txt"));
        assert!(rows.contains(&(format!("Before git reset --hard {first}"), "dirty\n".to_string())), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn push_tags_and_force_with_lease_against_a_bare_remote() {
        let (mut app, dir) = test_app("push-options");
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        let main = crate::git::repo::status(&root).unwrap().branch.unwrap();
        let remote = dir.join("remote.git");
        git(&dir, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        crate::git::repo::tests::isolate(&remote);
        git(&root, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&root, &["push", "-q", "-u", "origin", &main]);
        git(&root, &["tag", "v1"]);
        let head_ref = format!("refs/heads/{main}");

        app.git_request(GitRequest::PushWith { tags: true, force_lease: false });
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Pushed");
        assert!(git(&root, &["ls-remote", "--tags", "origin"]).contains("refs/tags/v1"));

        git(&root, &["commit", "-q", "--amend", "-m", "rewritten"]);
        let before = git(&root, &["ls-remote", "origin", &head_ref]);
        app.git_request(GitRequest::PushWith { tags: false, force_lease: false });
        handle_next(&mut app, op_done).await;
        let n = app.notifications.last().unwrap();
        assert_eq!(n.level, Level::Error);
        assert!(n.text.contains("failed to push"), "{}", n.text);
        assert_eq!(git(&root, &["ls-remote", "origin", &head_ref]), before);

        app.git_request(GitRequest::PushWith { tags: false, force_lease: true });
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Pushed");
        let head = git(&root, &["rev-parse", "HEAD"]);
        assert_eq!(git(&root, &["ls-remote", "origin", &head_ref]).split_whitespace().next(), Some(head.as_str()));

        let other = dir.join("other");
        git(&dir, &["clone", "-q", "-b", &main, remote.to_str().unwrap(), other.to_str().unwrap()]);
        crate::git::repo::tests::isolate(&other);
        std::fs::write(other.join("b.txt"), "b\n").unwrap();
        git(&other, &["add", "b.txt"]);
        git(&other, &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-qm", "other"]);
        git(&other, &["push", "-q"]);
        let theirs = git(&other, &["rev-parse", "HEAD"]);
        git(&root, &["commit", "-q", "--amend", "-m", "again"]);
        app.git_request(GitRequest::PushWith { tags: false, force_lease: true });
        handle_next(&mut app, op_done).await;
        assert_eq!(app.notifications.last().unwrap().level, Level::Error);
        assert_eq!(git(&root, &["ls-remote", "origin", &head_ref]).split_whitespace().next(), Some(theirs.as_str()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn stash_include_untracked_round_trip() {
        let (mut app, dir) = test_app("stash-untracked");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        feed_status(&mut app, 1);
        app.perform(Action::Git(GitAction::StashIncludeUntracked));
        app.perform(Action::Git(GitAction::StashPush));
        let d = app.dialog.take().unwrap();
        assert_eq!(d.id, DialogId::StashMessage { untracked: true });
        assert!(d.message.contains("untracked files included"), "{}", d.message);
        app.finish_dialog(d.id, DialogResult::Text("wip".into()));
        handle_next(&mut app, op_done).await;
        assert!(!root.join("new.txt").exists());
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
        assert!(git(&root, &["stash", "list"]).contains("wip"));
        assert_eq!(git(&root, &["show", "--name-only", "--format=", "stash@{0}^3"]), "new.txt");

        let oid = git(&root, &["rev-parse", "stash@{0}"]);
        app.git_request(GitRequest::Stash(crate::git::repo::StashOp::Pop { oid }));
        handle_next(&mut app, op_done).await;
        assert_eq!(std::fs::read_to_string(root.join("new.txt")).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "changed\n");

        app.perform(Action::Git(GitAction::StashIncludeUntracked));
        app.perform(Action::Git(GitAction::StashPush));
        assert_eq!(app.dialog.take().unwrap().id, DialogId::StashMessage { untracked: false });
        std::fs::remove_dir_all(dir).ok();
    }

    /// `init` (base.txt) then `one`..`four`, each adding `<n>.txt`; shas oldest first.
    fn four_commits(app: &App) -> Vec<String> {
        init_repo(app, &[("base.txt", "b\n")]);
        let root = app.workspace.root.clone();
        let mut shas = vec![git(&root, &["rev-parse", "HEAD"])];
        for n in ["one", "two", "three", "four"] {
            std::fs::write(root.join(format!("{n}.txt")), format!("body {n}\n")).unwrap();
            git(&root, &["add", "."]);
            git(&root, &["commit", "-q", "-m", n, "-m", &format!("body {n}")]);
            shas.push(git(&root, &["rev-parse", "HEAD"]));
        }
        shas
    }

    /// Run an interactive rebase from `shas[from]` after `edit` changed the plan;
    /// returns the one-line-per-field log, oldest at the bottom.
    async fn rebase_with(name: &str, from: usize, edit: impl FnOnce(&mut crate::git::rebase::RebasePlan)) -> String {
        use crate::git::rebase::load_plan;
        let (mut app, dir) = test_app(name);
        let shas = four_commits(&app);
        let root = app.workspace.root.clone();
        let mut plan = load_plan(&root, &shas[from]).await.unwrap();
        edit(&mut plan);
        app.git_request(GitRequest::InteractiveRebase(plan));
        handle_next(&mut app, op_done).await;
        assert_eq!(app.notifications.last().unwrap().level, Level::Info);
        assert_eq!(last_note(&app), "Interactive rebase done");
        assert_eq!(crate::git::repo::status(&root).unwrap().in_progress, None);
        let log = git(&root, &["log", "--format=%s%n%b"]);
        let _ = std::fs::remove_dir_all(&dir);
        log
    }

    #[tokio::test]
    async fn interactive_rebase_reorders() {
        let log = rebase_with("irb-reorder", 1, |p| p.entries.swap(0, 1)).await;
        assert_eq!(log, "four\nbody four\n\nthree\nbody three\n\none\nbody one\n\ntwo\nbody two\n\ninit");
    }

    #[tokio::test]
    async fn interactive_rebase_squashes_two() {
        use crate::git::rebase::TodoAction;
        let log = rebase_with("irb-squash", 1, |p| p.entries[1].action = TodoAction::Squash).await;
        assert_eq!(log, "four\nbody four\n\nthree\nbody three\n\none\nbody one\n\ntwo\n\nbody two\n\ninit");
    }

    #[tokio::test]
    async fn interactive_rebase_fixes_up() {
        use crate::git::rebase::TodoAction;
        let log = rebase_with("irb-fixup", 1, |p| p.entries[1].action = TodoAction::Fixup).await;
        assert_eq!(log, "four\nbody four\n\nthree\nbody three\n\none\nbody one\n\ninit");
    }

    #[tokio::test]
    async fn interactive_rebase_rewords_with_a_multiline_message() {
        use crate::git::rebase::TodoAction;
        let log = rebase_with("irb-reword", 1, |p| {
            p.entries[1].action = TodoAction::Reword;
            p.entries[1].new_message = Some("Two \"quoted\" it's\n\nsecond line\nthird line\n".into());
        })
        .await;
        assert_eq!(log, "four\nbody four\n\nthree\nbody three\n\nTwo \"quoted\" it's\nsecond line\nthird line\n\none\nbody one\n\ninit");
    }

    #[tokio::test]
    async fn interactive_rebase_drops_one() {
        use crate::git::rebase::TodoAction;
        let log = rebase_with("irb-drop", 1, |p| p.entries[2].action = TodoAction::Drop).await;
        assert_eq!(log, "four\nbody four\n\ntwo\nbody two\n\none\nbody one\n\ninit");
    }

    #[tokio::test]
    async fn interactive_rebase_from_the_root_commit() {
        use crate::git::rebase::TodoAction;
        let log = rebase_with("irb-root", 0, |p| {
            assert_eq!(p.base, None);
            p.entries[0].action = TodoAction::Reword;
            p.entries[0].new_message = Some("start".into());
            p.entries[4].action = TodoAction::Drop;
        })
        .await;
        assert_eq!(log, "three\nbody three\n\ntwo\nbody two\n\none\nbody one\n\nstart");
    }

    #[tokio::test]
    async fn interactive_rebase_conflict_takes_the_rebase_path() {
        let (mut app, dir) = test_app("irb-conflict");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        let mut shas = Vec::new();
        for (n, text) in [("one", "1\n"), ("two", "2\n")] {
            std::fs::write(root.join("a.txt"), text).unwrap();
            git(&root, &["commit", "-qam", n]);
            shas.push(git(&root, &["rev-parse", "HEAD"]));
        }
        let mut plan = crate::git::rebase::load_plan(&root, &shas[0]).await.unwrap();
        plan.entries.reverse();
        app.git_request(GitRequest::InteractiveRebase(plan));
        handle_next(&mut app, op_done).await;
        assert!(last_note(&app).starts_with("Rebase stopped on conflicts"), "{}", last_note(&app));
        assert!(app.pending_conflicts);
        feed_status(&mut app, 1);
        assert_eq!(app.in_progress().map(|i| i.kind), Some(InProgressKind::Rebase));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interactive_rebase_refuses_when_head_moved() {
        let (mut app, dir) = test_app("irb-moved");
        let shas = four_commits(&app);
        let root = app.workspace.root.clone();
        let plan = crate::git::rebase::load_plan(&root, &shas[1]).await.unwrap();
        std::fs::write(root.join("five.txt"), "5\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "five"]);
        let five = git(&root, &["rev-parse", "HEAD"]);
        app.git_request(GitRequest::InteractiveRebase(plan));
        handle_next(&mut app, op_done).await;
        let note = app.notifications.last().unwrap();
        assert_eq!(note.level, Level::Error);
        assert!(note.text.ends_with("HEAD moved since the rebase was planned; start it again"), "{}", note.text);
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), five);
        assert!(!root.join(".git/rebase-merge").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interactive_rebase_refused_mid_operation() {
        let (mut app, dir) = test_app("irb-mid-op");
        let shas = four_commits(&app);
        let root = app.workspace.root.clone();
        let plan = crate::git::rebase::load_plan(&root, &shas[1]).await.unwrap();
        std::fs::write(root.join(".git/MERGE_HEAD"), format!("{}\n", shas[4])).unwrap();
        feed_status(&mut app, 1);
        app.git_request(GitRequest::InteractiveRebase(plan));
        assert_eq!(app.notifications.last().unwrap().level, Level::Warn);
        assert!(app.git.busy.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn new_branch_answer_refused_when_an_operation_started_meanwhile() {
        let (mut app, dir) = test_app("new-branch-mid-op");
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        let head = git(&root, &["rev-parse", "HEAD"]);
        feed_status(&mut app, 1);
        std::fs::write(root.join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
        feed_status(&mut app, 2);
        app.finish_dialog(DialogId::NewBranchName, DialogResult::Text("feature".into()));
        assert_eq!(app.notifications.last().unwrap().level, Level::Warn);
        assert_eq!(last_note(&app), "A merge is in progress: finish or abort it first");
        assert!(app.git.busy.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn new_branch_answer_creates_the_branch() {
        let (mut app, dir) = test_app("new-branch-answer");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        feed_status(&mut app, 1);
        app.finish_dialog(DialogId::NewBranchName, DialogResult::Text(" feature ".into()));
        handle_next(&mut app, op_done).await;
        assert_eq!(git(&root, &["branch", "--show-current"]), "feature");
        assert_eq!(last_note(&app), "Created and switched to feature");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fills the Log tab from real git (newest first).
    fn load_log(app: &mut App) {
        let root = app.workspace.root.clone();
        feed_status(app, 1);
        app.perform(Action::Git(GitAction::TabLog));
        let filter = app.git_panel.log_filter().clone();
        let out = crate::git::cli::test_git().args(crate::git::cli::log_args(0, 100, true, &filter)).current_dir(&root).output().unwrap();
        let rows = crate::git::cli::parse_log(&String::from_utf8_lossy(&out.stdout));
        let g = app.git.generation;
        app.handle_msg(AppMsg::Git(GitMsg::Log { generation: g, skip: 0, filter, result: Ok(rows) }));
    }

    fn plan_loaded(m: &AppMsg) -> bool {
        matches!(m, AppMsg::Git(GitMsg::RebasePlan { .. }))
    }

    /// The Log cursor on `one` (row 3 after `four_commits`).
    fn select_one(app: &mut App) {
        for _ in 0..3 {
            app.perform(Action::Git(GitAction::Down));
        }
        assert_eq!(app.git_panel.log_cursor(), 3);
    }

    fn rebase_form(app: &App) -> &crate::ui::rebase::RebaseForm {
        let Some(DialogKind::Rebase(f)) = app.dialog.as_ref().map(|d| &d.kind) else { panic!("no rebase dialog") };
        f
    }

    #[tokio::test]
    async fn log_menu_row_opens_the_rebase_dialog() {
        let (mut app, dir) = test_app("irb-menu");
        let shas = four_commits(&app);
        load_log(&mut app);
        select_one(&mut app);
        app.perform(Action::Git(GitAction::ContextMenu));
        let menu = app.menu.as_ref().expect("context menu");
        let at = menu.items.iter().position(|i| i.label == "Reset Current Branch to Here…").unwrap();
        let row = &menu.items[at + 1];
        assert_eq!(row.label, "Interactively Rebase from Here…");
        assert!(row.enabled);
        assert_eq!(row.action, Some(Action::Git(GitAction::LogInteractiveRebase)));
        app.menu = None;
        app.perform(Action::Git(GitAction::LogInteractiveRebase));
        handle_next(&mut app, plan_loaded).await;
        let d = app.dialog.as_ref().expect("dialog");
        assert_eq!(d.id, DialogId::InteractiveRebase);
        assert_eq!(d.title, format!("Interactive Rebase from {}", &shas[1][..8]));
        let subjects: Vec<_> = rebase_form(&app).entries().iter().map(|e| e.subject.as_str()).collect();
        assert_eq!(subjects, ["one", "two", "three", "four"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn alt_shift_i_opens_the_rebase_dialog() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, dir) = test_app("irb-key");
        let shas = four_commits(&app);
        load_log(&mut app);
        select_one(&mut app);
        app.focus.set(crate::ui::focus::PanelId::Git);
        app.handle_key(KeyEvent::new(KeyCode::Char('I'), KeyModifiers::ALT | KeyModifiers::SHIFT));
        handle_next(&mut app, plan_loaded).await;
        assert_eq!(app.dialog.as_ref().expect("dialog").title, format!("Interactive Rebase from {}", &shas[1][..8]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_plan_warns_and_opens_nothing() {
        let (mut app, dir) = test_app("irb-dirty");
        let _ = four_commits(&app);
        let root = app.workspace.root.clone();
        load_log(&mut app);
        std::fs::write(root.join("one.txt"), "changed\n").unwrap();
        select_one(&mut app);
        app.perform(Action::Git(GitAction::LogInteractiveRebase));
        handle_next(&mut app, plan_loaded).await;
        assert!(app.dialog.is_none());
        let note = app.notifications.last().unwrap();
        assert_eq!(note.level, Level::Warn);
        assert_eq!(note.text, "Commit or stash your changes before an interactive rebase");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_menu_row_is_disabled_mid_operation() {
        let (mut app, dir) = test_app("irb-mid-menu");
        let shas = four_commits(&app);
        let root = app.workspace.root.clone();
        std::fs::write(root.join(".git/MERGE_HEAD"), format!("{}\n", shas[4])).unwrap();
        load_log(&mut app);
        app.perform(Action::Git(GitAction::Down));
        app.perform(Action::Git(GitAction::ContextMenu));
        let menu = app.menu.as_ref().expect("context menu");
        let row = menu.items.iter().find(|i| i.label == "Interactively Rebase from Here…").expect("row");
        assert!(!row.enabled);
        app.menu = None;
        app.perform(Action::Git(GitAction::LogInteractiveRebase));
        let note = app.notifications.last().unwrap();
        assert_eq!(note.level, Level::Warn);
        assert_eq!(note.text, app.in_progress().unwrap().refusal());
        assert!(app.dialog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_dialog_runs_reword_squash_and_drop() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (mut app, dir) = test_app("irb-dialog");
        let _ = four_commits(&app);
        let root = app.workspace.root.clone();
        load_log(&mut app);
        select_one(&mut app);
        app.perform(Action::Git(GitAction::LogInteractiveRebase));
        handle_next(&mut app, plan_loaded).await;
        let mut press = |code: KeyCode| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        press(KeyCode::Down);
        press(KeyCode::Char('r'));
        for _ in 0..13 {
            press(KeyCode::Backspace);
        }
        for c in "Two again".chars() {
            press(KeyCode::Char(c));
        }
        press(KeyCode::Tab);
        press(KeyCode::Down);
        press(KeyCode::Char('s'));
        press(KeyCode::Down);
        press(KeyCode::Char('d'));
        press(KeyCode::Enter);
        handle_next(&mut app, op_done).await;
        assert_eq!(last_note(&app), "Interactive rebase done");
        assert_eq!(git(&root, &["log", "--format=%s%n%b"]), "Two again\nthree\n\nbody three\n\none\nbody one\n\ninit");
        assert!(!root.join("four.txt").exists());
        assert!(root.join("three.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interactive_rebase_continue_keeps_the_cleanup() {
        use crate::git::rebase::TodoAction::*;
        let (mut app, dir) = test_app("irb-continue");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        git(&root, &["config", "commit.cleanup", "verbatim"]);
        let mut shas = Vec::new();
        for (n, text) in [("one", "1\n"), ("two", "2\n")] {
            std::fs::write(root.join("a.txt"), text).unwrap();
            git(&root, &["commit", "-qam", n]);
            shas.push(git(&root, &["rev-parse", "HEAD"]));
        }
        std::fs::write(root.join("three.txt"), "3\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "three", "-m", "body three"]);
        let mut plan = crate::git::rebase::load_plan(&root, &shas[0]).await.unwrap();
        plan.entries.swap(0, 1);
        plan.entries[0].action = Pick;
        plan.entries[1].action = Drop;
        plan.entries[2].action = Squash;
        app.git_request(GitRequest::InteractiveRebase(plan));
        handle_next(&mut app, op_done).await;
        assert!(last_note(&app).starts_with("Rebase stopped on conflicts"), "{}", last_note(&app));
        std::fs::write(root.join("a.txt"), "2\n").unwrap();
        feed_status(&mut app, 1);
        app.dialog.take();
        app.perform(Action::Git(GitAction::ContinueOperation));
        let d = app.dialog.take().expect("continue dialog");
        assert!(matches!(d.id, DialogId::ContinueWithConflicts { .. }), "{:?}", d.id);
        app.finish_dialog(d.id, DialogResult::Button(1));
        handle_next(&mut app, op_done).await;
        let msg = git(&root, &["log", "-1", "--format=%B"]);
        assert!(msg.starts_with("two") && msg.lines().all(|l| !l.starts_with('#')), "{msg}");
        assert!(root.join("three.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_reloads_a_shown_log() {
        let (mut app, dir) = test_app("log-refresh");
        settle_startup_status(&mut app).await;
        init_repo(&app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        feed_status(&mut app, 1);
        // A Log never shown stays unloaded.
        app.perform(Action::Git(GitAction::Refresh));
        assert!(!app.git_panel.log_loading());
        assert!(!app.git_panel.log_loaded());
        app.perform(Action::Git(GitAction::TabLog));
        handle_next(&mut app, log_page).await;
        assert!(app.git_panel.log_loaded());
        assert_eq!(app.git_panel.log_cursor(), 0);
        // A commit made outside jetl.
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "outside"]);
        // F5 in the Git window.
        app.perform(Action::Git(GitAction::Refresh));
        assert!(app.git_panel.log_loading(), "F5 asks for the log again");
        handle_next(&mut app, log_page).await;
        // The new commit is row 0; the selected `init` moved down to row 1.
        assert_eq!(app.git_panel.log_cursor(), 1);
        // The app-wide Refresh reloads it too.
        app.perform(Action::App(crate::actions::AppAction::Refresh));
        assert!(app.git_panel.log_loading(), "app.refresh asks for the log again");
        handle_next(&mut app, log_page).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Install hook `name` (a shell `body`) in a hooks dir of its own and point `core.hooksPath` at it.
    #[cfg(unix)]
    fn hook(root: &Path, name: &str, body: &str) {
        let dir = root.join(".git/test-hooks");
        script(&dir.join(name), body);
        git(root, &["config", "core.hooksPath", dir.to_str().unwrap()]);
    }

    /// Send a Commit request and wait for its `OpDone`; returns `(ok, output)` after the app handled it.
    async fn commit_done(app: &mut App, message: &str, amend: bool) -> (bool, String) {
        app.git_request(GitRequest::Commit { message: message.into(), push: false, amend });
        let msg = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                match app.bus_rx.recv().await {
                    Some(m @ AppMsg::Git(GitMsg::OpDone { .. })) => break m,
                    Some(m @ AppMsg::LocalHistory(crate::history::HistoryMsg::Diff { .. })) => app.handle_msg(m),
                    Some(_) => {}
                    None => panic!("bus closed"),
                }
            }
        })
        .await
        .expect("OpDone in time");
        let AppMsg::Git(GitMsg::OpDone { ok, output, .. }) = &msg else { unreachable!() };
        let done = (*ok, output.clone());
        app.handle_msg(msg);
        done
    }

    /// A repo with `a.txt` committed and `b\n` staged into it; returns HEAD.
    fn staged(app: &App) -> String {
        init_repo(app, &[("a.txt", "a\n")]);
        let root = app.workspace.root.clone();
        std::fs::write(root.join("a.txt"), "b\n").unwrap();
        git(&root, &["add", "a.txt"]);
        git(&root, &["rev-parse", "HEAD"])
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_stops_on_a_failing_pre_commit_hook() {
        let (mut app, dir) = test_app("commit-hook-fails");
        let head = staged(&app);
        let root = app.workspace.root.clone();
        hook(&root, "pre-commit", "echo hook-said-no >&2; exit 1");
        let (ok, output) = commit_done(&mut app, "m", false).await;
        assert!(!ok && output.contains("hook-said-no"), "{ok} {output}");
        assert!(last_note(&app).contains("hook-said-no"), "{}", last_note(&app));
        assert_eq!(app.notifications.last().unwrap().level, Level::Error);
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "a.txt");
        let (ok, output) = commit_done(&mut app, "m2", true).await;
        assert!(!ok && output.contains("hook-said-no"), "{ok} {output}");
        assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "init");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_keeps_the_message_a_commit_msg_hook_wrote() {
        let (mut app, dir) = test_app("commit-msg-hook");
        staged(&app);
        let root = app.workspace.root.clone();
        hook(&root, "commit-msg", "printf 'rewritten by hook\\n' > \"$1\"");
        let (ok, output) = commit_done(&mut app, "original", false).await;
        assert!(ok, "{output}");
        assert_eq!(git(&root, &["log", "-1", "--format=%B"]), "rewritten by hook");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_commit_hook_that_rewrites_a_file_reloads_and_snapshots_it() {
        let (mut app, dir) = test_app("commit-hook-rewrites");
        with_history(&mut app);
        staged(&app);
        let root = app.workspace.root.clone();
        let a = root.join("a.txt");
        app.editor.open_text(a.clone(), "b\n", false, &app.theme);
        hook(&root, "pre-commit", "printf 'hooked\\n' > a.txt");
        let (ok, output) = commit_done(&mut app, "m", false).await;
        assert!(ok, "{output}");
        assert_eq!(git(&root, &["show", "HEAD:a.txt"]), "b");
        crate::app::tests::handle_next(&mut app, |m| matches!(m, AppMsg::CleanTexts { .. })).await;
        crate::app::tests::drain_clean_reloads(&mut app);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "hooked\n");
        assert_eq!(app.editor.active_buffer().unwrap().text(), "hooked\n");
        let snaps = crate::app::history::tests::snapshots(&app, &a);
        assert!(snaps.contains(&("Before commit: m".to_string(), "b\n".to_string())), "{snaps:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_honours_commit_gpg_sign() {
        let (mut app, dir) = test_app("commit-gpg-sign");
        let head = staged(&app);
        let root = app.workspace.root.clone();
        let gpg = root.join(".git/test-gpg");
        script(&gpg, "echo gpg-said-no >&2; exit 1");
        git(&root, &["config", "commit.gpgSign", "true"]);
        git(&root, &["config", "gpg.program", gpg.to_str().unwrap()]);
        let (ok, output) = commit_done(&mut app, "signed", false).await;
        assert!(!ok, "{output}");
        assert!(last_note(&app).contains("gpg failed to sign"), "{}", last_note(&app));
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_without_hooks_stores_index_and_message_verbatim() {
        let (mut app, dir) = test_app("commit-verbatim");
        let head = staged(&app);
        let root = app.workspace.root.clone();
        let tree = git(&root, &["write-tree"]);
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        app.workspace.root = sub.clone();
        app.git.root = sub;
        let (ok, output) = commit_done(&mut app, "\nsubject  \n\n\n# kept\n-dash\nbody\t \n\n", false).await;
        assert!(ok, "{output}");
        let new = git(&root, &["rev-parse", "HEAD"]);
        assert_eq!(last_note(&app), format!("Committed {}", &new[..8]));
        let raw = crate::git::cli::test_git().args(["cat-file", "commit", "HEAD"]).current_dir(&root).output().unwrap();
        let raw = String::from_utf8(raw.stdout).unwrap();
        let (headers, body) = raw.split_once("\n\n").unwrap();
        assert!(headers.starts_with(&format!("tree {tree}\nparent {head}\nauthor Test <test@example.com> ")), "{headers}");
        assert!(headers.contains("\ncommitter Test <test@example.com> ") && !headers.contains("gpgsig"), "{headers}");
        assert_eq!(body, "\nsubject  \n\n\n# kept\n-dash\nbody\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_amend_keeps_parent_and_author() {
        let (mut app, dir) = test_app("commit-amend-verbatim");
        let first = two_commits(&app);
        let root = app.workspace.root.clone();
        let who = git(&root, &["log", "-1", "--format=%an %ae %at"]);
        let tree = git(&root, &["log", "-1", "--format=%T"]);
        let (ok, output) = commit_done(&mut app, "second reworded", true).await;
        assert!(ok, "{output}");
        let new = git(&root, &["rev-parse", "HEAD"]);
        assert_eq!(last_note(&app), format!("Amended {}", &new[..8]));
        assert_eq!(git(&root, &["rev-parse", "HEAD^"]), first);
        assert_eq!(git(&root, &["log", "-1", "--format=%an %ae %at"]), who);
        assert_eq!(git(&root, &["log", "-1", "--format=%T"]), tree);
        assert_eq!(git(&root, &["log", "-1", "--format=%B"]), "second reworded");
        std::fs::write(root.join("c.txt"), "c\n").unwrap();
        git(&root, &["add", "c.txt"]);
        let (ok, output) = commit_done(&mut app, "with c", true).await;
        assert!(ok, "{output}");
        assert!(git(&root, &["ls-tree", "--name-only", "HEAD"]).contains("c.txt"));
        git(&root, &["commit", "--allow-empty", "-qm", "empty"]);
        let (ok, output) = commit_done(&mut app, "empty 2", true).await;
        assert!(ok, "{output}");
        assert_eq!(git(&root, &["log", "-1", "--format=%s"]), "empty 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_prechecks_keep_their_texts() {
        let (mut app, dir) = test_app("commit-prechecks");
        let root = app.workspace.root.clone();
        let repo = git2::Repository::init(&root).unwrap();
        let mut cfg = git2::Config::open(&root.join(".git/config")).unwrap();
        cfg.set_str("user.name", "Test").unwrap();
        cfg.set_str("user.email", "test@example.com").unwrap();
        crate::git::repo::tests::isolate(&root);
        drop(repo);
        assert_eq!(commit_done(&mut app, "m", true).await, (false, "Nothing to amend: no commit yet".into()));
        assert_eq!(commit_done(&mut app, "m", false).await, (false, "Nothing to commit: no staged changes".into()));
        assert_eq!(commit_done(&mut app, "  ", false).await, (false, "Commit message is empty".into()));
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "a.txt"]);
        let (ok, output) = commit_done(&mut app, "root", false).await;
        assert!(ok, "{output}");
        assert!(!git(&root, &["cat-file", "commit", "HEAD"]).contains("\nparent "));
        // A stash pop that conflicts leaves conflicts in the index.
        std::fs::write(root.join("a.txt"), "stashed\n").unwrap();
        git(&root, &["stash", "-q"]);
        std::fs::write(root.join("a.txt"), "other\n").unwrap();
        git(&root, &["commit", "-qam", "other"]);
        let _ = crate::git::cli::test_git().args(["stash", "pop"]).current_dir(&root).output().unwrap();
        assert_eq!(commit_done(&mut app, "m", false).await, (false, "Cannot commit: resolve merge conflicts first".into()));
        assert_eq!(commit_done(&mut app, "m", true).await, (false, "Cannot amend: resolve merge conflicts first".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_reports_a_missing_identity() {
        if std::env::var_os("GIT_AUTHOR_NAME").is_some() || std::env::var_os("GIT_COMMITTER_NAME").is_some() {
            return;
        }
        let (mut app, dir) = test_app("commit-no-identity");
        let head = staged(&app);
        let root = app.workspace.root.clone();
        git(&root, &["config", "--unset", "user.name"]);
        git(&root, &["config", "user.useConfigOnly", "true"]);
        let (ok, output) = commit_done(&mut app, "m", false).await;
        assert!(!ok, "{output}");
        assert!(last_note(&app).starts_with("fatal:"), "{}", last_note(&app));
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn git_init_is_offered_only_without_a_repository() {
        let (mut app, dir) = test_app("git-init-offer");
        assert_eq!(app.git.has_repo(), None);
        assert!(!has(&app, "git.init"));
        app.perform(Action::Git(GitAction::Init));
        let n = app.notifications.last().unwrap();
        assert_eq!((n.level, n.text.as_str()), (Level::Info, "Git status is still loading"));
        feed_status(&mut app, 1);
        assert!(has(&app, "git.init"));
        assert!(!has(&app, "git.push"));
        init_repo(&app, &[("a.txt", "a\n")]);
        feed_status(&mut app, 2);
        assert!(!has(&app, "git.init"));
        assert!(has(&app, "git.push"));
        app.perform(Action::Git(GitAction::Init));
        let n = app.notifications.last().unwrap();
        assert_eq!((n.level, n.text.as_str()), (Level::Info, "Already a git repository"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
