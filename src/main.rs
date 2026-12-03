use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use jetl::{
    App, AppMsg, Config, Level, Paths, TermCaps, abandon_terminal, default_keymap, init_logging, init_terminal, install_panic_hook,
    print_dump_note, probe, restore_terminal,
};

/// How long quit waits for `spawn_blocking` jobs still running after the loop ends.
const QUIT_GRACE: Duration = Duration::from_secs(2);

/// Runs `fut` on a fresh multi-thread runtime (all drivers enabled, as `#[tokio::main]`),
/// then shuts the runtime down waiting at most `grace` for blocking jobs.
fn run_bounded<F: std::future::Future>(fut: F, grace: Duration) -> std::io::Result<F::Output> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let out = rt.block_on(fut);
    rt.shutdown_timeout(grace);
    Ok(out)
}

fn main() -> Result<()> {
    run_bounded(app_main(), QUIT_GRACE)?
}

/// Options `app_main` handles itself; skipped when the positional is read.
const FLAGS: [&str; 6] = ["-h", "--help", "-V", "--version", "--dump-keymap", "--doctor"];

/// Whether one of `names` is given before any `--`.
fn flag(args: &[String], names: &[&str]) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| names.contains(&a.as_str()))
}

/// The `PATH[:LINE[:COL]]` argument, if any. Options end at `--`; `-` alone is a path;
/// an option not in `FLAGS` or a second positional is an error.
fn positional(args: &[String]) -> Result<Option<&str>> {
    let mut found = None;
    let mut options = true;
    for a in args {
        if options && a == "--" {
            options = false;
            continue;
        }
        if options && FLAGS.contains(&a.as_str()) {
            continue;
        }
        if options && a.starts_with('-') && a.len() > 1 {
            anyhow::bail!("unknown option {a} (see jetl --help)");
        }
        if found.is_some() {
            anyhow::bail!("unexpected argument {a} (see jetl --help)");
        }
        found = Some(a.as_str());
    }
    Ok(found)
}

async fn app_main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--query") {
        std::process::exit(jetl::query::cli::run(&args[i + 1..]));
    }
    #[cfg(unix)]
    if let Some(i) = args.iter().position(|a| a == "--serve") {
        std::process::exit(jetl::ipc::server::run(&args[i + 1..]).await);
    }
    #[cfg(unix)]
    if let Some(i) = args.iter().position(|a| a == "--mcp") {
        std::process::exit(jetl::ipc::mcp::run(&args[i + 1..]));
    }
    if flag(&args, &["--help", "-h"]) {
        println!(
            "jetl {}\n\nUsage: jetl [--] [PATH[:LINE[:COL]]]\n       jetl --query [--root DIR] REQUEST...\n       jetl --serve [ROOT]\n       jetl --mcp\n\nOpens a terminal IDE rooted at PATH (default: current directory). A file\nopens at LINE and COL, rooted at its git repository (else its directory).\nStarted without PATH outside a git repository, it offers the recent projects.\n\nOptions:\n  -h, --help         Show this help\n  -V, --version      Show the version\n      --dump-keymap  Print the default key bindings as Markdown (docs/KEYMAP.md)\n      --doctor [DIR] Check the optional tools jetl uses in DIR (language servers, debug adapters, formatters, clipboard, grammars, terminal); exits 1 when one is missing\n      --query REQ... Answer code-reading requests without the TUI: outline, body, defs, refs, grep (docs/AGENT_QUERY.md)\n      --serve [ROOT] Answer --query requests for ROOT from a live index over a per-project socket\n      --mcp          Serve the query tool to coding agents over MCP on stdin/stdout\n\nConfig: $XDG_CONFIG_HOME/jetl/{{config,keymap,theme}}.toml (see docs/CONFIG.md)\nLog:    $XDG_STATE_HOME/jetl/jetl.log",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }
    if flag(&args, &["--dump-keymap"]) {
        print!("{}", default_keymap().markdown());
        return Ok(());
    }
    if flag(&args, &["--doctor"]) {
        let paths = Paths::new()?;
        let (cfg, cfg_error) = Config::load(&paths);
        if let Some(e) = cfg_error {
            eprintln!("config: {e}");
        }
        let root = match positional(&args)? {
            Some(p) => resolve_target(p)?.0,
            None => std::env::current_dir()?,
        };
        let report = probe(&cfg, &root, &TermCaps::query());
        print!("{}", report.table());
        if report.missing() > 0 {
            // `process::exit` skips the buffered stdout.
            std::io::stdout().flush()?;
            std::process::exit(1);
        }
        return Ok(());
    }
    if flag(&args, &["--version", "-V"]) {
        println!("jetl {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let arg = positional(&args)?;
    let (root, open) = resolve_target(arg.unwrap_or("."))?;
    // Started bare outside a repository: likely not in a project yet.
    let pick_project = arg.is_none() && git2::Repository::discover(&root).is_err();
    // Stdout only: crossterm reads keys from /dev/tty when stdin is not a terminal.
    if !std::io::stdout().is_terminal() {
        anyhow::bail!("stdout is not a terminal (see jetl --help)");
    }

    let paths = Paths::new()?;
    let _log_guard = init_logging(&paths)?;
    let (cfg, cfg_error) = Config::load(&paths);

    install_panic_hook();
    let mut terminal = init_terminal(&root)?;
    let mut app = App::new(root, cfg, paths, open);
    app.arm_recovery();
    app.prune_recovery_dumps();
    app.start_recent_projects();
    app.load_layouts();
    app.load_macros();
    // Debug builds only: panic tokio tasks to exercise the worker-panic path.
    if cfg!(debug_assertions)
        && let Some(n) = std::env::var("JETL_DEBUG_WORKER_PANIC").ok().and_then(|v| v.parse::<usize>().ok())
    {
        for i in 0..n.min(9) {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(500 * (i as u64 + 1))).await;
                panic!("debug worker panic {i}");
            });
        }
    }
    if pick_project {
        app.pick_project_at_startup();
    }
    if let Some(e) = cfg_error {
        app.notify(Level::Error, e);
    }
    #[cfg(unix)]
    listen_exit_signals(app.bus_tx.clone());
    let result = app.run(&mut terminal).await;
    // A draw error other than EIO ends the loop without the quit prompt: keep
    // the unsaved buffers the way the panic hook does, then clean up as a
    // quit does, without drawing. An EIO from the terminal means the tty is
    // gone: it is a hot exit like a quit, and nothing more is written to the
    // terminal. A SIGHUP alone restores with errors ignored.
    let saved = if result.is_err() { app.finish_after_error().await } else { None };
    if app.terminal_gone() {
        abandon_terminal();
    } else {
        restore_terminal();
    }
    if let Some((dir, n)) = saved {
        print_dump_note(&dir, n);
    }
    result
}

/// SIGHUP and SIGTERM become `AppMsg::ExitSignal`. Both handlers are
/// installed before this returns; the task keeps looping after a send, so a
/// later signal is absorbed instead of killing jetl mid-shutdown.
#[cfg(unix)]
fn listen_exit_signals(bus: tokio::sync::mpsc::UnboundedSender<AppMsg>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut hup, mut term) = match (signal(SignalKind::hangup()), signal(SignalKind::terminate())) {
        (Ok(h), Ok(t)) => (h, t),
        (h, t) => {
            let e = h.err().or(t.err());
            tracing::warn!("exit signal handlers not installed: {e:?}");
            return;
        }
    };
    tokio::spawn(async move {
        loop {
            let hangup = tokio::select! {
                Some(()) = hup.recv() => true,
                Some(()) = term.recv() => false,
                else => break,
            };
            if bus.send(AppMsg::ExitSignal { hangup }).is_err() {
                break;
            }
        }
    });
}

/// A file to open with its 1-based line and column.
type OpenAt = (PathBuf, usize, usize);

/// The project root and the file to open for a `PATH[:LINE[:COL]]`
/// argument. A file is rooted at its repository's work tree, else at its
/// directory.
fn resolve_target(arg: &str) -> Result<(PathBuf, Option<OpenAt>)> {
    let (path, line, col) = parse_target(arg, |p| p.exists());
    let path = std::fs::canonicalize(&path).map_err(|e| anyhow::anyhow!("cannot open {}: {e}", path.display()))?;
    if path.is_dir() {
        return Ok((path, None));
    }
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let toplevel = git2::Repository::discover(&parent).ok().and_then(|r| r.workdir().and_then(|w| std::fs::canonicalize(w).ok()));
    let root = toplevel.filter(|t| path.starts_with(t)).unwrap_or(parent);
    Ok((root, Some((path, line.unwrap_or(1), col.unwrap_or(1)))))
}

/// Split `PATH[:LINE[:COL]]`. Trailing numeric parts are stripped only
/// while the argument as given does not exist, so a file named `notes:12`
/// is opened as is.
fn parse_target(arg: &str, exists: impl Fn(&Path) -> bool) -> (PathBuf, Option<usize>, Option<usize>) {
    fn split_num(s: &str) -> Option<(&str, usize)> {
        let (head, tail) = s.rsplit_once(':')?;
        let n = tail.parse().ok().filter(|_| !head.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))?;
        Some((head, n))
    }
    if exists(Path::new(arg)) {
        return (PathBuf::from(arg), None, None);
    }
    let Some((one, a)) = split_num(arg) else { return (PathBuf::from(arg), None, None) };
    match split_num(one) {
        Some((two, l)) if !exists(Path::new(one)) => (PathBuf::from(two), Some(l), Some(a)),
        _ => (PathBuf::from(one), Some(a), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_does_not_wait_for_a_sleeping_blocking_job() {
        let t = std::time::Instant::now();
        run_bounded(
            async {
                let (tx, rx) = tokio::sync::oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(());
                    std::thread::sleep(Duration::from_secs(5));
                });
                rx.await.unwrap();
            },
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(t.elapsed() < Duration::from_secs(3), "quit waited {:?}", t.elapsed());
    }

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn positional_picks_the_path() {
        assert_eq!(positional(&s(&[])).unwrap(), None);
        assert_eq!(positional(&s(&["a"])).unwrap(), Some("a"));
        assert_eq!(positional(&s(&["--", "-x"])).unwrap(), Some("-x"));
        assert_eq!(positional(&s(&["-"])).unwrap(), Some("-"));
        assert_eq!(positional(&s(&["--doctor", "d"])).unwrap(), Some("d"));
    }

    #[test]
    fn positional_rejects_unknown_options_and_extra_arguments() {
        let err = |a: &[&str]| positional(&s(a)).unwrap_err().to_string();
        assert_eq!(err(&["-x"]), "unknown option -x (see jetl --help)");
        assert_eq!(err(&["a", "b"]), "unexpected argument b (see jetl --help)");
        assert_eq!(err(&["--", "a", "--"]), "unexpected argument -- (see jetl --help)");
    }

    #[test]
    fn flag_stops_at_double_dash() {
        assert!(flag(&s(&["--help"]), &["-h", "--help"]));
        assert!(!flag(&s(&["--", "--help"]), &["-h", "--help"]));
    }

    fn parse(arg: &str, existing: &[&str]) -> (PathBuf, Option<usize>, Option<usize>) {
        parse_target(arg, |p| existing.iter().any(|e| Path::new(e) == p))
    }

    #[test]
    fn parses_line_and_column_suffixes() {
        assert_eq!(parse("src/a.rs", &["src/a.rs"]), (PathBuf::from("src/a.rs"), None, None));
        assert_eq!(parse("src/a.rs:40", &["src/a.rs"]), (PathBuf::from("src/a.rs"), Some(40), None));
        assert_eq!(parse("src/a.rs:40:5", &["src/a.rs"]), (PathBuf::from("src/a.rs"), Some(40), Some(5)));
        // Nothing exists: the suffixes are still taken, so the error names the file.
        assert_eq!(parse("gone.rs:3:1", &[]), (PathBuf::from("gone.rs"), Some(3), Some(1)));
    }

    #[test]
    fn existing_names_with_colons_are_kept() {
        assert_eq!(parse("notes:12", &["notes:12"]), (PathBuf::from("notes:12"), None, None));
        assert_eq!(parse("notes:12:7", &["notes:12"]), (PathBuf::from("notes:12"), Some(7), None));
        assert_eq!(parse("notes:12:7:2", &["notes:12"]), (PathBuf::from("notes:12"), Some(7), Some(2)));
    }

    #[test]
    fn non_numeric_suffixes_are_kept() {
        assert_eq!(parse("a.rs:x", &[]), (PathBuf::from("a.rs:x"), None, None));
        assert_eq!(parse("a.rs:+3", &[]), (PathBuf::from("a.rs:+3"), None, None));
        assert_eq!(parse("a.rs:", &[]), (PathBuf::from("a.rs:"), None, None));
        assert_eq!(parse(":12", &[]), (PathBuf::from(":12"), None, None));
        assert_eq!(parse("a.rs:x:3", &[]), (PathBuf::from("a.rs:x"), Some(3), None));
    }

    #[test]
    fn missing_file_is_an_error_and_a_file_is_rooted_at_its_directory() {
        let dir = std::env::temp_dir().join(format!("jetl-test-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("nonexistent.rs");
        let err = resolve_target(&format!("{}:3", missing.display())).unwrap_err().to_string();
        assert!(err.starts_with(&format!("cannot open {}:", missing.display())), "{err}");

        let dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let (root, open) = resolve_target(&format!("{}:2:4", file.display())).unwrap();
        let expected = git2::Repository::discover(&dir).ok().and_then(|r| r.workdir().map(|w| std::fs::canonicalize(w).unwrap()));
        assert_eq!(root, expected.unwrap_or_else(|| dir.clone()));
        assert_eq!(open, Some((file, 2, 4)));
        assert_eq!(resolve_target(&dir.display().to_string()).unwrap(), (dir.clone(), None));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
