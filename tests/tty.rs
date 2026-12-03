#![cfg(target_os = "linux")]

use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// Stdout `/dev/full` is no terminal, so jetl stops before raw mode and the terminal stays cooked.
#[test]
fn no_terminal_on_stdout_fails_and_leaves_the_tty_cooked() {
    let dir = std::env::temp_dir().join(format!("jetl-tty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["root", "home/config", "home/cache", "home/state"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let pair = native_pty_system().openpty(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 }).unwrap();
    let mut cmd = CommandBuilder::new("sh");
    cmd.args(["-c", "\"$0\" \"$1\" >/dev/full; stty -a", env!("CARGO_BIN_EXE_jetl")]);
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
    let _ = std::fs::remove_dir_all(&dir);
    let text = String::from_utf8_lossy(&out).into_owned();
    let tokens: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == ';').collect();
    assert!(tokens.contains(&"icanon") && tokens.contains(&"echo"), "terminal left raw: {text:?}");
    assert!(text.contains("stdout is not a terminal"), "no message: {text:?}");
}

/// `--doctor DIR` probes DIR's root and exits 1 when a tool is missing; a bad DIR fails.
#[test]
fn doctor_takes_a_root_and_exits_1_when_a_tool_is_missing() {
    use std::process::{Command, Stdio};
    let dir = std::env::temp_dir().join(format!("jetl-doctor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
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
    let _ = std::fs::remove_dir_all(&dir);
}
