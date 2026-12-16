#![cfg(unix)]

use std::io::BufReader;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use jetl::ipc::{Hello, PROTOCOL, read_frame, socket_path, write_frame};

/// Runs `f` again for up to a second while it fails with `ETXTBSY`: a freshly written binary
/// cannot be executed while another thread's fork still holds its write fd.
fn retry_busy<T>(what: &str, mut f: impl FnMut() -> std::io::Result<T>) -> T {
    let end = Instant::now() + Duration::from_secs(1);
    loop {
        match f() {
            Ok(v) => return v,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => panic!("{what}: {err}"),
        }
    }
}

/// Replaces `bin` the way a rebuild does: copies the test binary to a temp name, waits until that
/// copy can be executed (no forked child still holds its write fd), then renames it into place.
fn replace_binary(bin: &Path) {
    let tmp = bin.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &tmp).unwrap();
    retry_busy("exec rebuilt binary", || Command::new(&tmp).arg("--version").stdout(Stdio::null()).status());
    std::fs::rename(&tmp, bin).unwrap();
}

struct Env {
    dir: PathBuf,
    rt: PathBuf,
    root: PathBuf,
    /// The binary whose daemon the helpers name: canonical, as the daemon hashes it.
    exe: PathBuf,
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("jetl-daemon-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("rt")).unwrap();
    std::fs::create_dir_all(dir.join("root")).unwrap();
    std::fs::write(dir.join("root/a.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(dir.join("root/.h.rs"), "fn alpha() {}\n").unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_jetl")).unwrap();
    Env { rt: dir.join("rt"), root: dir.join("root"), exe, dir }
}

impl Env {
    fn sock(&self) -> PathBuf {
        socket_path(&self.rt.join("jetl"), &self.root, &self.exe)
    }

    fn jetl(&self, exe: &Path) -> Command {
        let mut c = Command::new(exe);
        c.env("XDG_RUNTIME_DIR", &self.rt)
            .env("XDG_CONFIG_HOME", self.dir.join("home/config"))
            .env("XDG_CACHE_HOME", self.dir.join("home/cache"))
            .env("XDG_STATE_HOME", self.dir.join("home/state"))
            .env_remove("JETL_NO_DAEMON");
        c
    }

    fn query(&self, no_daemon: bool) -> Output {
        self.query_with(no_daemon, None)
    }

    /// `config_home` replaces `XDG_CONFIG_HOME` for this one process: a headless answer follows it,
    /// a daemon keeps the config path it started with.
    fn query_with(&self, no_daemon: bool, config_home: Option<&Path>) -> Output {
        let mut c = self.jetl(&self.exe);
        if let Some(home) = config_home {
            c.env("XDG_CONFIG_HOME", home);
        }
        if no_daemon {
            c.env("JETL_NO_DAEMON", "1");
        }
        c.args(["--query", "--root"]).arg(&self.root).arg("grep alpha");
        retry_busy("run query", || c.output())
    }

    /// The config is re-read by a headless query per process and by a running daemon at its next
    /// ask: after this call both hide the dotfiles.
    fn hide_dotfiles(&self) {
        let cfg = self.dir.join("home/config/jetl");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("config.toml"), "[lsp]\nenabled = false\n[files]\nshow_hidden = false\n").unwrap();
    }

    /// Asserts that after a config edit the running daemon answers like a headless query.
    fn assert_daemon_answers(&self, daemon_out: &[u8]) {
        let ino = std::fs::metadata(self.sock()).unwrap().ino();
        self.hide_dotfiles();
        let headless = self.query(true);
        assert_ne!(headless.stdout, daemon_out, "headless must hide the dotfile");
        assert_eq!(self.query(false).stdout, headless.stdout, "the daemon reloads [files] at the next ask");
        assert_eq!(std::fs::metadata(self.sock()).unwrap().ino(), ino, "answered by the same daemon");
    }

    fn connects(&self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if UnixStream::connect(self.sock()).is_ok() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A different build in the handshake makes the daemon leave; waits until its socket is gone.
    fn stop(&self) {
        if let Ok(s) = UnixStream::connect(self.sock()) {
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            let _ = write_frame(&mut w, &Hello { hello: PROTOCOL, build: "stop".into() });
            let _ = read_frame::<Hello>(&mut reader);
        }
        let end = Instant::now() + Duration::from_secs(5);
        while self.sock().exists() {
            assert!(Instant::now() < end, "daemon did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn query_spawns_a_daemon() {
    let e = env("spawn");
    let want = e.query(true);
    let got = e.query(false);
    assert_eq!(want.status.code(), Some(0));
    assert_eq!(got.status.code(), Some(0));
    assert_eq!(got.stdout, want.stdout);
    assert!(e.connects(5), "no daemon after --query");
    e.assert_daemon_answers(&want.stdout);
    e.stop();
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn other_build_is_replaced() {
    let mut e = env("replace");
    let bin = e.dir.join("bin/jetl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &bin).unwrap();
    std::fs::File::options().write(true).open(&bin).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    e.exe = std::fs::canonicalize(&bin).unwrap();
    let mut old: Child = retry_busy("spawn old daemon", || {
        e.jetl(&e.exe).arg("--serve").arg(&e.root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    });
    assert!(e.connects(5), "old daemon did not come up");
    // A rebuild replaces the file at the same path (new inode, current mtime), as cargo does.
    replace_binary(&bin);
    let want = e.query(true);
    let got = e.query(false);
    assert_eq!(got.stdout, want.stdout);
    let end = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = old.try_wait().unwrap() {
            break s;
        }
        if Instant::now() >= end {
            let _ = old.kill();
            panic!("old daemon did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));
    assert!(e.connects(5), "new daemon not listening");
    e.assert_daemon_answers(&want.stdout);
    e.stop();
    let _ = std::fs::remove_dir_all(&e.dir);
}

#[test]
fn two_binaries_keep_their_own_daemons() {
    let mut e = env("two");
    let b = e.exe.clone();
    let a = e.dir.join("a/jetl");
    std::fs::create_dir_all(a.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &a).unwrap();
    std::fs::File::options().write(true).open(&a).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    let a = std::fs::canonicalize(&a).unwrap();
    e.exe = a.clone();
    let want = e.query(true).stdout;
    let sock_of = |e: &mut Env, exe: &Path| {
        e.exe = exe.to_path_buf();
        e.sock()
    };
    let (sa, sb) = (sock_of(&mut e, &a), sock_of(&mut e, &b));
    assert_ne!(sa, sb, "one socket per binary path");
    for exe in [&a, &b] {
        e.exe = exe.clone();
        assert_eq!(e.query(false).stdout, want);
        assert!(e.connects(5), "no daemon for {}", exe.display());
    }
    // A daemon keeps the config path it started with, a headless answer reads the one of its own
    // process: with this config the headless answer hides the dotfile, so an answer that still
    // shows it came from the daemon.
    let alt = e.dir.join("alt");
    std::fs::create_dir_all(alt.join("jetl")).unwrap();
    std::fs::write(alt.join("jetl/config.toml"), "[lsp]\nenabled = false\n[files]\nshow_hidden = false\n").unwrap();
    assert_ne!(e.query_with(true, Some(&alt)).stdout, want, "headless must follow its own config");
    let inodes = (std::fs::metadata(&sa).unwrap().ino(), std::fs::metadata(&sb).unwrap().ino());
    for exe in [&a, &b, &a, &b] {
        e.exe = exe.clone();
        assert_eq!(e.query_with(false, Some(&alt)).stdout, want, "not answered by the daemon of {}", exe.display());
    }
    assert_eq!((std::fs::metadata(&sa).unwrap().ino(), std::fs::metadata(&sb).unwrap().ino()), inodes, "no daemon was replaced");
    for exe in [&a, &b] {
        e.exe = exe.clone();
        e.stop();
    }
    let _ = std::fs::remove_dir_all(&e.dir);
}

/// Waits until the main thread of `pid` sleeps on a pipe. `--query` loads its settings before it
/// reads stdin on the main thread, so once that thread sleeps on the stdin pipe the client's
/// settings are fixed. Returns `false` where `/proc/<pid>/wchan` is unreadable or always `0`.
fn wait_blocked_on_stdin(pid: u32) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    let mut last = String::new();
    while Instant::now() < end {
        last = std::fs::read_to_string(format!("/proc/{pid}/wchan")).unwrap_or_default();
        if last.contains("pipe") {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Restricted kernels hide the wait channel or report `0` for good: nothing to wait on there.
    if last.is_empty() || last.trim() == "0" {
        return false;
    }
    panic!("client {pid} never blocked on stdin, last wchan: {last:?}");
}

/// Catches `ask` or `exe_path` using the raw `current_exe` (the socket and the spawn then name
/// "<path> (deleted)", no daemon comes up and the answer is headless) and a client that answers
/// in-process after the replace. The dotfile marker works because the client fixes its settings
/// (dotfile shown) before it reads stdin, while the daemon reads the config at the ask (dotfile
/// hidden): an answer equal to the hidden headless one came from the daemon.
#[test]
fn replaced_client_uses_the_new_daemon() {
    use std::io::Write;
    let mut e = env("replaced-client");
    let bin = e.dir.join("bin/jetl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &bin).unwrap();
    std::fs::File::options().write(true).open(&bin).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    e.exe = std::fs::canonicalize(&bin).unwrap();
    let shown = e.query(true).stdout;
    let mut client: Child = retry_busy("spawn client", || {
        e.jetl(&e.exe).args(["--query", "--root"]).arg(&e.root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    });
    // The running client's /proc/self/exe now ends in " (deleted)".
    replace_binary(&bin);
    if !wait_blocked_on_stdin(client.id()) {
        eprintln!("skipped: /proc/{}/wchan is unreadable or reports 0 on this kernel", client.id());
        drop(client.stdin.take());
        let _ = client.wait();
        e.stop();
        let _ = std::fs::remove_dir_all(&e.dir);
        return;
    }
    e.hide_dotfiles();
    client.stdin.take().unwrap().write_all(b"grep alpha\n").unwrap();
    let got = client.wait_with_output().unwrap();
    let hidden = e.query(true).stdout;
    assert_ne!(hidden, shown, "headless must hide the dotfile");
    assert_eq!(got.stdout, hidden, "the replaced client answered in-process, not via the daemon");
    assert!(e.connects(5), "no daemon of the replaced path came up");
    e.stop();
    let _ = std::fs::remove_dir_all(&e.dir);
}

/// Catches a daemon that advertises the build of the path on disk instead of the loaded binary: a
/// daemon whose binary was replaced after its exec must report the id of the one it runs, or a
/// client of the new build would take the stale daemon for its own. The daemon reads `config.toml`
/// before it takes its build id; the config here is a FIFO, so the daemon waits there while the
/// binary is replaced.
#[test]
fn daemon_advertises_the_loaded_binary() {
    let mut e = env("loaded-build");
    let bin = e.dir.join("bin/jetl");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &bin).unwrap();
    std::fs::File::options().write(true).open(&bin).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    e.exe = std::fs::canonicalize(&bin).unwrap();
    let old_id = jetl::ipc::build_id_of(&e.exe);
    let cfg = e.dir.join("home/config/jetl");
    std::fs::create_dir_all(&cfg).unwrap();
    let fifo = std::ffi::CString::new(cfg.join("config.toml").to_str().unwrap()).unwrap();
    // SAFETY: `fifo` is a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "mkfifo");
    let mut daemon: Child = retry_busy("spawn daemon", || {
        e.jetl(&e.exe).arg("--serve").arg(&e.root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    });
    replace_binary(&bin);
    assert_ne!(jetl::ipc::build_id_of(&e.exe), old_id, "the file on disk must differ");
    // Opening the FIFO for writing lets the daemon go on: it reads the config, takes its build id.
    std::fs::write(cfg.join("config.toml"), "[lsp]\nenabled = false\n").unwrap();
    assert!(e.connects(5), "daemon did not come up");
    let s = UnixStream::connect(e.sock()).unwrap();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    write_frame(&mut w, &Hello { hello: PROTOCOL, build: "probe".into() }).unwrap();
    let reply: Hello = read_frame(&mut reader).unwrap().unwrap();
    assert_eq!(reply.build, old_id, "the daemon advertised the build of the replaced file");
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&e.dir);
}
