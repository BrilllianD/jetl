//! Blocking client of the per-root daemon: connect, handshake, one `Ask`, one `Reply`.
//! Any failure is an `Err`; the caller falls back to the headless answer.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use super::{Ask, Hello, PROTOCOL, build_id, read_frame, socket_path, write_frame};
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
    ask_with(runtime_dir, root, lines, &build_id(), &mut || spawn_daemon(runtime_dir, root))
}

/// One connect and `session`: `Ok(None)` when no daemon is there.
fn probe(sock: &Path, build: &str, lines: &[String]) -> anyhow::Result<Option<Session>> {
    match UnixStream::connect(sock) {
        Ok(s) => Ok(Some(session(s, build, lines)?)),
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

pub(crate) fn ask_with(
    runtime_dir: &Path,
    root: &Path,
    lines: &[String],
    build: &str,
    spawn: &mut dyn FnMut() -> io::Result<()>,
) -> anyhow::Result<Reply> {
    let sock = socket_path(runtime_dir, root);
    let first = probe(&sock, build, lines)?;
    if let Some(Session::Reply(r)) = first {
        return Ok(r);
    }
    let mut mismatch = matches!(first, Some(Session::Mismatch));
    let _lock = SpawnLock::acquire(&sock.with_extension("lock")).context("spawn lock")?;
    // Another client may have started the daemon while this one waited for the lock.
    match probe(&sock, build, lines) {
        Ok(Some(Session::Reply(r))) => return Ok(r),
        Ok(Some(Session::Mismatch)) => mismatch = true,
        Ok(None) | Err(_) => {}
    }
    if mismatch {
        // The old daemon leaves after a mismatched handshake and removes its socket.
        wait_for(MISMATCH_WAIT, || !sock.exists());
    }
    spawn().context("spawn daemon")?;
    let mut stream = None;
    let up = wait_for(CONNECT_WAIT, || match UnixStream::connect(&sock) {
        Ok(s) => {
            stream = Some(s);
            true
        }
        Err(_) => false,
    });
    let Some(stream) = stream.filter(|_| up) else { return Err(anyhow!("daemon did not come up")) };
    match session(stream, build, lines)? {
        Session::Reply(r) => Ok(r),
        Session::Mismatch => Err(anyhow!("daemon build differs")),
    }
}

/// Starts `current_exe() --serve root` detached, in its own session, and reaps it.
fn spawn_daemon(runtime_dir: &Path, root: &Path) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(std::env::current_exe()?);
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

/// Exclusive `flock` on a per-root file; released when dropped.
struct SpawnLock(#[allow(dead_code)] std::fs::File);

impl SpawnLock {
    fn acquire(path: &Path) -> io::Result<SpawnLock> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = path.parent() {
            super::ensure_dir(parent)?;
        }
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).open(path)?;
        let end = Instant::now() + LOCK_WAIT;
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

/// Handshake, then one `Ask` and its `Reply`.
pub(crate) fn session(stream: UnixStream, build: &str, lines: &[String]) -> anyhow::Result<Session> {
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
        if let Ok(s) = UnixStream::connect(socket_path(rt, root)) {
            let _ = session(s, "stop", &lines(&["grep x"]));
        }
        let sock = socket_path(rt, root);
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

    #[test]
    fn spawn_failure_is_err() {
        let root = tmp("client-nospawn");
        let got = ask_with(&root.join("rt"), &root, &lines(&["grep a"]), "b", &mut || Err(io::Error::other("no spawn")));
        assert!(got.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
