#![cfg(unix)]

use std::io::BufReader;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use jetl::ipc::{Hello, PROTOCOL, read_frame, socket_path, write_frame};

struct Env {
    dir: PathBuf,
    rt: PathBuf,
    root: PathBuf,
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("jetl-daemon-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("rt")).unwrap();
    std::fs::create_dir_all(dir.join("root")).unwrap();
    std::fs::write(dir.join("root/a.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(dir.join("root/.h.rs"), "fn alpha() {}\n").unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    Env { rt: dir.join("rt"), root: dir.join("root"), dir }
}

impl Env {
    fn sock(&self) -> PathBuf {
        socket_path(&self.rt.join("jetl"), &self.root)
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
        let mut c = self.jetl(Path::new(env!("CARGO_BIN_EXE_jetl")));
        if no_daemon {
            c.env("JETL_NO_DAEMON", "1");
        }
        c.args(["--query", "--root"]).arg(&self.root).arg("grep alpha").output().unwrap()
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
    let e = env("replace");
    let old_exe = e.dir.join("old-jetl");
    std::fs::copy(env!("CARGO_BIN_EXE_jetl"), &old_exe).unwrap();
    std::fs::File::options().write(true).open(&old_exe).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    let end = Instant::now() + Duration::from_secs(1);
    let mut old: Child = loop {
        match e.jetl(&old_exe).arg("--serve").arg(&e.root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(c) => break c,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => panic!("spawn old daemon: {err}"),
        }
    };
    assert!(e.connects(5), "old daemon did not come up");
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
