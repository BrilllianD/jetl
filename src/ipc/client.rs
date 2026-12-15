//! Blocking client of the daemon of one root and binary: connect, handshake, one `Ask`, one `Reply`.
//! Any failure is an `Err`; the caller falls back to the headless answer.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use super::{Ask, Hello, PROTOCOL, build_id_of, read_frame, socket_path, write_frame};
use crate::query::cli::Reply;

/// Read and write timeout until the daemon's `Hello` is read; the write timeout stays after.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Read timeout for the `Reply`; none when a line is a `gates` request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(20);
const LOCK_WAIT: Duration = Duration::from_secs(3);
const MISMATCH_WAIT: Duration = Duration::from_secs(2);
const CONNECT_WAIT: Duration = Duration::from_secs(3);

pub(crate) enum Session {
    Reply(Reply),
    Mismatch,
}

/// Connect error kinds that mean no daemon listens on the socket path.
pub(crate) fn not_there(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

/// Asks the daemon of `root` (socket under `runtime_dir`), starting one when none runs.
pub fn ask(runtime_dir: &Path, root: &Path, lines: &[String]) -> anyhow::Result<Reply> {
    let exe = super::exe_path();
    ask_locked(runtime_dir, root, lines, &|| build_id_of(&exe), &exe, &mut || spawn_daemon(runtime_dir, root, &exe), LOCK_WAIT)
}

/// One connect and `session`: `Ok(None)` when no daemon is there. `release` runs once the
/// handshake matched, before the `Ask` is sent.
fn probe(sock: &Path, build: &str, lines: &[String], release: impl FnOnce()) -> anyhow::Result<Option<Session>> {
    match UnixStream::connect(sock) {
        Ok(s) => Ok(Some(session_with(s, build, lines, release)?)),
        Err(e) if not_there(&e) => Ok(None),
        Err(e) => Err(e).context("connect"),
    }
}

fn wait_for(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// Test entry: `ask_locked` on the socket of `exe_path()` with a fixed build (so it never
/// refreshes) and the caller's spawn.
#[cfg(test)]
pub(crate) fn ask_with(
    runtime_dir: &Path,
    root: &Path,
    lines: &[String],
    build: &str,
    spawn: &mut dyn FnMut() -> io::Result<()>,
) -> anyhow::Result<Reply> {
    ask_locked(runtime_dir, root, lines, &|| build.to_string(), &super::exe_path(), spawn, LOCK_WAIT)
}

/// The spawn lock covers deciding, spawning and the wait until the socket accepts; the `Ask`
/// (which may wait for a cold index) runs without it.
fn ask_locked(
    runtime_dir: &Path,
    root: &Path,
    lines: &[String],
    build: &dyn Fn() -> String,
    exe: &Path,
    spawn: &mut dyn FnMut() -> io::Result<()>,
    lock_wait: Duration,
) -> anyhow::Result<Reply> {
    let sock = socket_path(runtime_dir, root, exe);
    let mut build_now = build();
    let first = probe(&sock, &build_now, lines, || {})?;
    if let Some(Session::Reply(r)) = first {
        return Ok(r);
    }
    let mut mismatch = matches!(first, Some(Session::Mismatch));
    let lock = std::cell::RefCell::new(Some(SpawnLock::acquire(&sock.with_extension("lock"), lock_wait).context("spawn lock")?));
    let release = || drop(lock.borrow_mut().take());
    // Another client may have started the daemon while this one waited for the lock.
    match probe(&sock, &build_now, lines, release) {
        Ok(Some(Session::Reply(r))) => return Ok(r),
        Ok(Some(Session::Mismatch)) => mismatch = true,
        Ok(None) | Err(_) => {}
    }
    if mismatch {
        // The old daemon leaves after a mismatched handshake and removes its socket.
        wait_for(MISMATCH_WAIT, || !sock.exists());
    }
    match spawn_session(&sock, &build_now, lines, spawn, release)? {
        Session::Reply(r) => return Ok(r),
        Session::Mismatch => {}
    }
    // The binary may have been replaced between the first lookup and the spawn.
    let fresh = build();
    if fresh == build_now {
        return Err(anyhow!("daemon build differs"));
    }
    build_now = fresh;
    wait_for(MISMATCH_WAIT, || !sock.exists());
    match spawn_session(&sock, &build_now, lines, spawn, release)? {
        Session::Reply(r) => Ok(r),
        Session::Mismatch => Err(anyhow!("daemon build differs")),
    }
}

/// Spawns a daemon, waits for its socket to accept and runs the handshake and `Ask`.
fn spawn_session(
    sock: &Path,
    build: &str,
    lines: &[String],
    spawn: &mut dyn FnMut() -> io::Result<()>,
    release: impl FnOnce(),
) -> anyhow::Result<Session> {
    spawn().context("spawn daemon")?;
    let mut stream = None;
    let up = wait_for(CONNECT_WAIT, || match UnixStream::connect(sock) {
        Ok(s) => {
            stream = Some(s);
            true
        }
        Err(_) => false,
    });
    let Some(stream) = stream.filter(|_| up) else { return Err(anyhow!("daemon did not come up")) };
    session_with(stream, build, lines, release)
}

/// Starts `exe --serve root` detached, in its own session, and reaps it.
fn spawn_daemon(runtime_dir: &Path, root: &Path, exe: &Path) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(exe);
    cmd.arg("--serve")
        .arg(root)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("JETL_NO_DAEMON");
    if let Some(parent) = runtime_dir.parent() {
        cmd.env("XDG_RUNTIME_DIR", parent);
    }
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Exclusive `flock` on the file of one root and binary; released when dropped.
struct SpawnLock(#[allow(dead_code)] std::fs::File);

impl SpawnLock {
    fn acquire(path: &Path, wait: Duration) -> io::Result<SpawnLock> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = path.parent() {
            super::ensure_dir(parent)?;
        }
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).open(path)?;
        let end = Instant::now() + wait;
        loop {
            // SAFETY: the fd is valid and owned by `file` for the whole call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(SpawnLock(file));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::WouldBlock {
                return Err(e);
            }
            if Instant::now() >= end {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "spawn lock busy"));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// Handshake, then one `Ask` and its `Reply`; `release` runs when the handshake matched,
/// before the `Ask` is sent.
fn session_with(stream: UnixStream, build: &str, lines: &[String], release: impl FnOnce()) -> anyhow::Result<Session> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let ours = Hello { hello: PROTOCOL, build: build.to_string() };
    write_frame(&mut writer, &ours)?;
    let theirs: Hello = read_frame(&mut reader)?.ok_or_else(|| anyhow!("daemon closed during handshake"))?;
    if theirs != ours {
        return Ok(Session::Mismatch);
    }
    release();
    let gates = lines.iter().any(|l| l.split_whitespace().next() == Some("gates"));
    writer.set_read_timeout((!gates).then_some(REPLY_TIMEOUT))?;
    write_frame(&mut writer, &Ask { lines: lines.to_vec() })?;
    let reply = read_frame(&mut reader)?.ok_or_else(|| anyhow!("daemon closed before the reply"))?;
    Ok(Session::Reply(reply))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::ipc::server::serve_with;
    use crate::ipc::server::tests::{opts, start, tmp};
    use crate::query::cli::{Settings, headless};

    fn session(stream: UnixStream, build: &str, lines: &[String]) -> anyhow::Result<Session> {
        session_with(stream, build, lines, || {})
    }

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ask_matches_headless() {
        let root = tmp("client-ask");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        let (handle, _) = start(opts(&root, &rt, "b")).await;
        let req = lines(&["grep alpha", "frobnicate x"]);
        let (r2, rt2, req2) = (root.clone(), rt.clone(), req.clone());
        let got = tokio::task::spawn_blocking(move || ask_with(&rt2, &r2, &req2, "b", &mut || Err(io::Error::other("no spawn"))))
            .await
            .unwrap()
            .unwrap();
        let want = headless(&root, &req, &Settings { show_hidden: false, show_ignored: false, cache_dir: None });
        assert_eq!(got, want);
        assert_eq!(got.code, 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    type Spawned = Arc<AtomicUsize>;

    /// Spawn closure that starts an in-process daemon and counts its calls.
    fn spawner(handle: tokio::runtime::Handle, root: &Path, rt: &Path, count: &Spawned) -> impl FnMut() -> io::Result<()> + use<> {
        let (root, rt, count) = (root.to_path_buf(), rt.to_path_buf(), count.clone());
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            handle.spawn(serve_with(opts(&root, &rt, "b")));
            Ok(())
        }
    }

    fn st() -> Settings {
        Settings { show_hidden: false, show_ignored: false, cache_dir: None }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_daemon_spawns_one() {
        let root = tmp("client-spawn");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let count = Spawned::default();
        let mut spawn = spawner(tokio::runtime::Handle::current(), &root, &rt, &count);
        let (r2, rt2) = (root.clone(), rt.clone());
        let got =
            tokio::task::spawn_blocking(move || ask_with(&rt2, &r2, &lines(&["grep alpha"]), "b", &mut spawn)).await.unwrap().unwrap();
        assert_eq!(got, headless(&root, &lines(&["grep alpha"]), &st()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        stop_daemon(&rt, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Mismatched handshake makes the daemon leave.
    fn stop_daemon(rt: &Path, root: &Path) {
        if let Ok(s) = UnixStream::connect(socket_path(rt, root, &crate::ipc::exe_path())) {
            let _ = session(s, "stop", &lines(&["grep x"]));
        }
        let sock = socket_path(rt, root, &crate::ipc::exe_path());
        wait_for(Duration::from_secs(5), || !sock.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mismatch_respawns() {
        let root = tmp("client-respawn");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let (old, _) = start(opts(&root, &rt, "old")).await;
        let count = Spawned::default();
        let mut spawn = spawner(tokio::runtime::Handle::current(), &root, &rt, &count);
        let (r2, rt2) = (root.clone(), rt.clone());
        let got =
            tokio::task::spawn_blocking(move || ask_with(&rt2, &r2, &lines(&["grep alpha"]), "b", &mut spawn)).await.unwrap().unwrap();
        assert_eq!(got, headless(&root, &lines(&["grep alpha"]), &st()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), old).await.unwrap().unwrap(), 0);
        stop_daemon(&rt, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Catches: no refresh after a spawned daemon mismatched (Err "daemon build differs"), a
    /// respawn before the mismatched daemon's socket is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respawn_after_replace_between_lookup_and_spawn() {
        let root = tmp("client-replace");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let count = Spawned::default();
        let mut spawn = spawner(tokio::runtime::Handle::current(), &root, &rt, &count);
        let (r2, rt2) = (root.clone(), rt.clone());
        let (got, builds) = tokio::task::spawn_blocking(move || {
            let calls = std::cell::Cell::new(0u32);
            let build = || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 { "old".to_string() } else { "b".to_string() }
            };
            let got = ask_locked(&rt2, &r2, &lines(&["grep alpha"]), &build, &crate::ipc::exe_path(), &mut spawn, LOCK_WAIT);
            (got, calls.get())
        })
        .await
        .unwrap();
        assert_eq!(got.unwrap(), headless(&root, &lines(&["grep alpha"]), &st()));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(builds, 2);
        stop_daemon(&rt, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Catches: a retry when the build did not change (count 2), a recompute loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unchanged_build_after_mismatch_is_err() {
        let root = tmp("client-same");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let count = Spawned::default();
        let mut spawn = spawner(tokio::runtime::Handle::current(), &root, &rt, &count);
        let (r2, rt2) = (root.clone(), rt.clone());
        let (got, builds) = tokio::task::spawn_blocking(move || {
            let calls = std::cell::Cell::new(0u32);
            let build = || {
                calls.set(calls.get() + 1);
                "old".to_string()
            };
            let got = ask_locked(&rt2, &r2, &lines(&["grep alpha"]), &build, &crate::ipc::exe_path(), &mut spawn, LOCK_WAIT);
            (got, calls.get())
        })
        .await
        .unwrap();
        let err = got.unwrap_err();
        assert!(err.to_string().contains("daemon build differs"), "{err}");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(builds, 2);
        // The spawned daemon exits by itself on the mismatch.
        let sock = socket_path(&rt, &root, &crate::ipc::exe_path());
        assert!(wait_for(Duration::from_secs(5), || !sock.exists()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_clients_spawn_once() {
        let root = tmp("client-conc");
        let rt = root.join("rt");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let count = Spawned::default();
        let handle = tokio::runtime::Handle::current();
        let (r2, rt2, c2) = (root.clone(), rt.clone(), count.clone());
        let replies = tokio::task::spawn_blocking(move || {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let (root, rt) = (r2.clone(), rt2.clone());
                    let mut spawn = spawner(handle.clone(), &root, &rt, &c2);
                    std::thread::spawn(move || ask_with(&rt, &root, &lines(&["grep alpha"]), "b", &mut spawn).unwrap())
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
        })
        .await
        .unwrap();
        let want = headless(&root, &lines(&["grep alpha"]), &st());
        assert!(replies.iter().all(|r| *r == want));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        stop_daemon(&rt, &root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Fake daemon: binds `sock` now, answers one connection; with `hold` it reads the `Ask`,
    /// signals `asked` and replies only after `hold` fires.
    fn fake_daemon(sock: &Path, hold: Option<std::sync::mpsc::Receiver<()>>, asked: std::sync::mpsc::Sender<()>) {
        let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            let hello = Hello { hello: PROTOCOL, build: "b".into() };
            let _ = read_frame::<Hello>(&mut reader);
            write_frame(&mut w, &hello).unwrap();
            let _ = read_frame::<Ask>(&mut reader);
            let _ = asked.send(());
            if let Some(h) = hold {
                let _ = h.recv();
            }
            let _ = write_frame(&mut w, &Reply { out: "x".into(), err: String::new(), code: 0 });
        });
    }

    #[test]
    fn slow_reply_does_not_hold_the_spawn_lock() {
        use std::sync::mpsc::channel;
        let root = tmp("client-lock");
        let rt = root.join("rt");
        let sock = socket_path(&rt, &root, &crate::ipc::exe_path());
        let (asked_tx, asked_rx) = channel();
        let (hold_tx, hold_rx) = channel();
        let (sock1, asked1) = (sock.clone(), asked_tx.clone());
        let mut hold_rx = Some(hold_rx);
        let (rt1, root1) = (rt.clone(), root.clone());
        let first = std::thread::spawn(move || {
            let mut spawn = move || {
                fake_daemon(&sock1, hold_rx.take(), asked1.clone());
                Ok(())
            };
            ask_locked(
                &rt1,
                &root1,
                &lines(&["grep a"]),
                &|| "b".to_string(),
                &crate::ipc::exe_path(),
                &mut spawn,
                Duration::from_millis(300),
            )
        });
        asked_rx.recv_timeout(Duration::from_secs(5)).expect("first client reached the daemon");
        // The first daemon's socket is gone; the second client must spawn its own, under the lock.
        std::fs::remove_file(&sock).unwrap();
        let sock2 = sock.clone();
        let mut spawn2 = move || {
            fake_daemon(&sock2, None, asked_tx.clone());
            Ok(())
        };
        let second = ask_locked(
            &rt,
            &root,
            &lines(&["grep a"]),
            &|| "b".to_string(),
            &crate::ipc::exe_path(),
            &mut spawn2,
            Duration::from_millis(300),
        );
        hold_tx.send(()).unwrap();
        let first = first.join().unwrap();
        assert_eq!(second.expect("second client got the lock while the first reply was pending").out, "x");
        assert_eq!(first.unwrap().out, "x");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Catches: `ask_locked` hashing `exe_path()` instead of the given `exe` (it then waits
    /// `CONNECT_WAIT` and fails with `daemon did not come up`).
    #[test]
    fn ask_locked_uses_the_given_exe() {
        let root = tmp("client-exe");
        let rt = root.join("rt");
        let exe = Path::new("/nonexistent/jetl-657");
        let sock = socket_path(&rt, &root, exe);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut spawn = move || {
            fake_daemon(&sock, None, tx.clone());
            Ok(())
        };
        let got = ask_locked(&rt, &root, &lines(&["grep a"]), &|| "b".to_string(), exe, &mut spawn, Duration::from_millis(300));
        assert_eq!(got.expect("daemon on the given exe's socket").out, "x");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn spawn_failure_is_err() {
        let root = tmp("client-nospawn");
        let got = ask_with(&root.join("rt"), &root, &lines(&["grep a"]), "b", &mut || Err(io::Error::other("no spawn")));
        assert!(got.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Catches: `spawn_daemon` running `exe_path()` (or anything but `exe`), lost `--serve` or
    /// root arguments, a lost `XDG_RUNTIME_DIR`.
    #[test]
    fn spawn_daemon_runs_the_given_exe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("client-spawn-exe");
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let script = dir.join("fake-jetl");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n%s\\n%s\\n' \"$1\" \"$2\" \"$XDG_RUNTIME_DIR\" > \"$0.tmp\"\nmv \"$0.tmp\" \"$0.ran\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let end = Instant::now() + Duration::from_secs(1);
        loop {
            match spawn_daemon(&dir.join("rt/jetl"), &root, &script) {
                Ok(()) => break,
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("spawn_daemon: {e}"),
            }
        }
        let ran = dir.join("fake-jetl.ran");
        assert!(wait_for(Duration::from_secs(5), || ran.exists()), "the given exe did not run");
        let want = format!("--serve\n{}\n{}\n", root.display(), dir.join("rt").display());
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), want);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
