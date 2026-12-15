#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// Temp dir removed when it drops, also when the test panics. Bind it (`let dir = ..`), never `let _ =`.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stdout `/dev/full` is no terminal, so jetl stops before raw mode and the terminal stays cooked.
#[test]
fn no_terminal_on_stdout_fails_and_leaves_the_tty_cooked() {
    let dir = TempDir::new("jetl-tty");
    let dir = dir.path();
    for d in ["root", "home/config", "home/cache", "home/state"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let pair = native_pty_system().openpty(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 }).unwrap();
    let mut cmd = CommandBuilder::new("sh");
    cmd.args(["-c", "\"$0\" \"$1\" >/dev/full; echo jetl-stty-begin; stty -a; echo jetl-stty-end", env!("CARGO_BIN_EXE_jetl")]);
    cmd.arg(dir.join("root"));
    cmd.env("XDG_CONFIG_HOME", dir.join("home/config"));
    cmd.env("XDG_CACHE_HOME", dir.join("home/cache"));
    cmd.env("XDG_STATE_HOME", dir.join("home/state"));
    cmd.env("TERM", "xterm-256color");
    cmd.env("JETL_NO_DAEMON", "1");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => all.extend_from_slice(&buf[..n]),
            }
        }
        let _ = tx.send(all);
    });
    let out = rx.recv_timeout(Duration::from_secs(30)).expect("pty output");
    let _ = child.wait();
    let text = String::from_utf8_lossy(&out).into_owned();
    assert_cooked(&text);
    assert!(text.contains("stdout is not a terminal"), "no message: {text:?}");
}

/// The `stty -a` part of `text` (between the last `jetl-stty-begin` and the next `jetl-stty-end`) shows
/// icanon and echo on.
fn assert_cooked(text: &str) {
    const BEGIN: &str = "jetl-stty-begin";
    let section = text
        .rfind(BEGIN)
        .map(|b| &text[b + BEGIN.len()..])
        .and_then(|rest| rest.find("jetl-stty-end").map(|e| &rest[..e]))
        .unwrap_or_else(|| panic!("no stty section: {text:?}"));
    let tokens: Vec<&str> = section.split(|c: char| c.is_whitespace() || c == ';').collect();
    assert!(tokens.contains(&"icanon") && tokens.contains(&"echo"), "terminal left raw: {text:?}");
}

/// Catches the cooked check reading the whole output instead of the stty section.
#[test]
#[should_panic(expected = "terminal left raw")]
fn cooked_check_reads_only_the_stty_section() {
    assert_cooked("icanon echo jetl-stty-begin\r\nspeed 38400; -icanon -echo\r\njetl-stty-end\r\n");
}

/// How often `run_session` sends its key while the alternate screen is up.
const KEY_EVERY: Duration = Duration::from_millis(500);

/// Run jetl on a PTY under `sh`, send `key` until the alternate screen is left, return all output
/// (jetl's, then its exit status as `jetl-status=N`, then `stty -a` of the terminal it gave back, between
/// the lines `jetl-stty-begin` and `jetl-stty-end`).
fn run_session(dir: &Path, key: &[u8]) -> String {
    for d in ["root", "home/config/jetl", "home/cache", "home/state"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("home/config/jetl/config.toml"), "[lsp]\nenabled = false\n").unwrap();
    let pair = native_pty_system().openpty(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 }).unwrap();
    let mut cmd = CommandBuilder::new("sh");
    cmd.args([
        "-c",
        "\"$0\" \"$1\"; echo \"jetl-status=$?\"; echo jetl-stty-begin; stty -a; echo jetl-stty-end",
        env!("CARGO_BIN_EXE_jetl"),
    ]);
    cmd.arg(dir.join("root"));
    cmd.env("XDG_CONFIG_HOME", dir.join("home/config"));
    cmd.env("XDG_CACHE_HOME", dir.join("home/cache"));
    cmd.env("XDG_STATE_HOME", dir.join("home/state"));
    cmd.env("TERM", "xterm-256color");
    cmd.env("JETL_NO_DAEMON", "1");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let contains = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut out = Vec::new();
    let mut last_key: Option<Instant> = None;
    loop {
        if Instant::now() >= deadline {
            kill_session(&mut child);
            panic!("jetl did not exit: {:?}", String::from_utf8_lossy(&out));
        }
        let now = Instant::now();
        let next_due = last_key.map(|t| t + KEY_EVERY).filter(|d| *d > now);
        let wait = next_due.map_or(KEY_EVERY, |d| d - now).min(deadline.saturating_duration_since(now));
        match rx.recv_timeout(wait) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let due = last_key.is_none_or(|t| t.elapsed() >= KEY_EVERY);
        if due && contains(&out, b"\x1b[?1049h") && !contains(&out, b"\x1b[?1049l") {
            last_key = Some(Instant::now());
            let _ = writer.write_all(key);
            let _ = writer.flush();
        }
    }
    // The output ended; the child must exit before the same deadline.
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            kill_session(&mut child);
            panic!("jetl did not exit: {:?}", String::from_utf8_lossy(&out));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The shell is the PTY session leader: kill its whole process group, then reap it.
fn kill_session(child: &mut Box<dyn portable_pty::Child + Send + Sync>) {
    if let Some(pid) = child.process_id() {
        let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{pid}")]).status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Cooked again (the `stty -a` section), alternate screen left after it was entered, cursor shown after the
/// screen was left and after its last hide.
fn assert_restored(text: &str) {
    assert_cooked(text);
    let enter = text.rfind("\x1b[?1049h");
    assert!(enter.is_some(), "alternate screen never entered: {text:?}");
    assert!(text.rfind("\x1b[?1049l") > enter, "alternate screen not left: {text:?}");
    // `tui::restore` writes `Show` right after `LeaveAlternateScreen`.
    let shown = text.rfind("\x1b[?25h");
    assert!(shown.is_some(), "cursor never shown: {text:?}");
    assert!(shown > text.rfind("\x1b[?1049l"), "cursor not shown after the alternate screen was left: {text:?}");
    assert!(shown > text.rfind("\x1b[?25l"), "cursor hidden again after its last show: {text:?}");
}

/// Catches `assert_restored` without the last-hide check.
#[test]
#[should_panic(expected = "cursor hidden again")]
fn restored_check_rejects_a_hide_after_the_last_show() {
    assert_restored("\x1b[?1049h\x1b[?25l\x1b[?1049l\x1b[?25h\x1b[?25ljetl-stty-begin\r\nicanon echo\r\njetl-stty-end\r\n");
}

/// Ctrl+Q ends a real session and gives the terminal back. Catches: `LeaveAlternateScreen` or
/// `disable_raw_mode()` removed from `tui::restore`.
#[test]
fn quit_leaves_the_tty_cooked_and_the_main_screen_back() {
    let dir = TempDir::new("jetl-tty-quit");
    let text = run_session(dir.path(), b"\x11");
    assert!(text.contains("jetl-status=0"), "jetl did not exit 0: {text:?}");
    assert_restored(&text);
}

/// A main-thread panic restores the terminal through the panic hook (no `Drop` guard exists).
/// Catches: `restore()` removed from `install_panic_hook`.
#[cfg(debug_assertions)]
#[test]
fn main_thread_panic_leaves_the_tty_cooked_and_the_main_screen_back() {
    let dir = TempDir::new("jetl-tty-panic");
    let dir = dir.path();
    std::fs::create_dir_all(dir.join("home/config/jetl")).unwrap();
    std::fs::write(dir.join("home/config/jetl/keymap.toml"), "[global]\n\"f9\" = \"app.debug_panic\"\n").unwrap();
    let text = run_session(dir, b"\x1b[20~");
    assert!(text.contains("debug panic requested via keymap"), "no panic message: {text:?}");
    assert_restored(&text);
}

/// `--doctor DIR` probes DIR's root and exits 1 when a tool is missing; a bad DIR fails.
#[test]
fn doctor_takes_a_root_and_exits_1_when_a_tool_is_missing() {
    use std::process::{Command, Stdio};
    let dir = TempDir::new("jetl-doctor");
    let dir = dir.path();
    for d in ["root", "home/config", "home/cache", "home/state"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let run = |target: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_jetl"))
            .arg("--doctor")
            .arg(target)
            .env("PATH", "")
            .env("XDG_CONFIG_HOME", dir.join("home/config"))
            .env("XDG_CACHE_HOME", dir.join("home/cache"))
            .env("XDG_STATE_HOME", dir.join("home/state"))
            .env("JETL_NO_DAEMON", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let found = run(&dir.join("root"));
    let stdout = String::from_utf8_lossy(&found.stdout).into_owned();
    assert_eq!(found.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains(" missing."), "{stdout}");
    let bad = run(&dir.join("nope"));
    let stderr = String::from_utf8_lossy(&bad.stderr).into_owned();
    assert!(!bad.status.success(), "{stderr}");
    assert!(stderr.contains("cannot open"), "{stderr}");
}
