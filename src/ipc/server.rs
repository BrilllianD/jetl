//! `jetl --serve`: the per-root daemon. Binds the socket (the bind is the one-per-root lock),
//! answers [`Ask`] frames from one [`LiveSource`], and removes its socket file on the way out.

use std::io::{BufReader, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UnixListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Notify;

use super::{Ask, Hello, PROTOCOL, build_id, ensure_dir, read_frame, runtime_dir, socket_path, write_frame};
use crate::event::AppMsg;
use crate::query::cli::{Settings, answer_lines, resolve_root};
use crate::query::live::LiveSource;
use crate::query::section;

pub const IDLE_EXIT: Duration = Duration::from_secs(30 * 60);

pub struct ServeOpts {
    pub root: PathBuf,
    pub runtime_dir: PathBuf,
    pub settings: Settings,
    pub idle: Duration,
    pub build: String,
}

/// Counts the work in flight and wakes the idle timer when it starts or ends.
struct Activity {
    busy: AtomicUsize,
    tick: Notify,
}

struct Busy<'a>(&'a Activity);

impl Activity {
    fn busy(&self) -> Busy<'_> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        self.tick.notify_one();
        Busy(self)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
        self.0.tick.notify_one();
    }
}

/// Waits for the next signal; never completes when the stream could not be installed.
async fn next(s: &mut Option<Signal>) {
    match s {
        Some(sig) => {
            if sig.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

/// Binds the socket for `opts.root` and serves until a handshake mismatch, SIGTERM, SIGINT,
/// SIGHUP or `opts.idle` without an `Ask` ends it. Returns the exit code: 0 on any of those, or 1
/// when another daemon already serves the root.
pub async fn serve_with(opts: ServeOpts) -> i32 {
    if let Err(e) = ensure_dir(&opts.runtime_dir) {
        eprintln!("jetl --serve: {e}");
        return 1;
    }
    let path = socket_path(&opts.runtime_dir, &opts.root);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) if e.kind() == ErrorKind::AddrInUse => match UnixStream::connect(&path) {
            Ok(_) => {
                eprintln!("jetl --serve: already running for {}", opts.root.display());
                return 1;
            }
            Err(c) if matches!(c.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {
                let _ = std::fs::remove_file(&path);
                match UnixListener::bind(&path) {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("jetl --serve: {e}");
                        return 1;
                    }
                }
            }
            Err(c) => {
                eprintln!("jetl --serve: {c}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("jetl --serve: {e}");
            return 1;
        }
    };
    let bound_ino = std::fs::metadata(&path).ok().map(|m| m.ino());
    let mut term = signal(SignalKind::terminate()).ok();
    let mut int = signal(SignalKind::interrupt()).ok();
    let mut hup = signal(SignalKind::hangup()).ok();

    let cache = opts.settings.cache_dir.as_deref().map(|d| crate::symbols::cache::file(d, &opts.root));
    let live = Arc::new(Mutex::new(LiveSource::new(opts.root.clone(), opts.settings.show_hidden, opts.settings.show_ignored, cache)));
    let stop = Arc::new(Notify::new());
    let build = Arc::new(opts.build);

    // `tx` stays in scope so `rx.recv()` never yields `None` when the watcher failed to start.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // The start runs beside the accept loop: on a big tree it can take long, and asks must not wait.
    let watcher = tokio::task::spawn_blocking({
        let (root, tx) = (opts.root.clone(), tx.clone());
        move || crate::files::watch::start(&root, 0, tx)
    });

    let activity = Arc::new(Activity { busy: AtomicUsize::new(0), tick: Notify::new() });
    let idle = tokio::time::sleep(opts.idle);
    tokio::pin!(idle);

    loop {
        tokio::select! {
            _ = stop.notified() => break,
            () = next(&mut term) => break,
            () = next(&mut int) => break,
            () = next(&mut hup) => break,
            _ = activity.tick.notified() => idle.as_mut().reset(tokio::time::Instant::now() + opts.idle),
            () = &mut idle => {
                if activity.busy.load(Ordering::SeqCst) == 0 {
                    break;
                }
                idle.as_mut().reset(tokio::time::Instant::now() + opts.idle);
            }
            Some(msg) = rx.recv() => {
                let AppMsg::FsChanged { changes, .. } = msg else { continue };
                let rels: Vec<String> = changes
                    .paths
                    .iter()
                    .filter_map(|p| p.strip_prefix(&opts.root).ok())
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .collect();
                if rels.is_empty() {
                    continue;
                }
                let live = live.clone();
                tokio::task::spawn_blocking(move || {
                    live.lock().unwrap_or_else(|e| e.into_inner()).invalidate(&rels);
                    save_cache(&live, false);
                });
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let Ok(stream) = stream.into_std() else { continue };
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let (live, stop, build, activity) = (live.clone(), stop.clone(), build.clone(), activity.clone());
                tokio::task::spawn_blocking(move || handle(stream, &live, &stop, &build, &activity));
            }
        }
    }

    drop(listener);
    // A start still walking a big tree cannot be cancelled; wait a second at most, `main` then
    // leaves through `std::process::exit` and the OS drops the watch.
    if let Ok(started) = tokio::time::timeout(Duration::from_secs(1), watcher).await {
        if let Ok(Err(e)) = &started {
            tracing::warn!("watcher: {e}");
        }
        drop(started);
    }
    drop(tx);
    let _ = tokio::task::spawn_blocking({
        let live = live.clone();
        move || save_cache(&live, true)
    })
    .await;
    if bound_ino.is_some() && std::fs::metadata(&path).ok().map(|m| m.ino()) == bound_ino {
        let _ = std::fs::remove_file(&path);
    }
    0
}

/// Takes the cache entries under the lock and writes them after releasing it.
fn save_cache(live: &Mutex<LiveSource>, force: bool) {
    let write = live.lock().unwrap_or_else(|e| e.into_inner()).cache_write(Instant::now(), force);
    if let Some(w) = write {
        w.save();
    }
}

fn handle(stream: UnixStream, live: &Mutex<LiveSource>, stop: &Notify, build: &str, activity: &Activity) {
    let Ok(read_half) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read_half);
    let mut writer = stream;
    let Ok(Some(client)) = read_frame::<Hello>(&mut reader) else { return };
    let ours = Hello { hello: PROTOCOL, build: build.to_string() };
    if write_frame(&mut writer, &ours).is_err() {
        return;
    }
    if client != ours {
        stop.notify_one();
        return;
    }
    while let Ok(Some(ask)) = read_frame::<Ask>(&mut reader) {
        let _busy = activity.busy();
        live.lock().unwrap_or_else(|e| e.into_inner()).begin_request();
        let reply = answer_lines(&ask.lines, |l| {
            let mut g = live.lock().unwrap_or_else(|e| e.into_inner());
            section(l, &mut *g)
        });
        if write_frame(&mut writer, &reply).is_err() {
            return;
        }
        save_cache(live, false);
    }
}

/// Entry of `jetl --serve [ROOT]`; `args` come after `--serve`.
pub async fn run(args: &[String]) -> i32 {
    if args.len() > 1 || args.first().is_some_and(|a| a.starts_with('-')) {
        eprintln!("jetl --serve: usage: jetl --serve [ROOT]");
        return 2;
    }
    let Some(runtime_dir) = runtime_dir() else {
        eprintln!("jetl --serve: XDG_RUNTIME_DIR is not set");
        return 2;
    };
    let root = match resolve_root(args.first().map(Path::new)) {
        Ok(r) => r,
        Err(m) => {
            eprintln!("jetl --serve: {m}");
            return 2;
        }
    };
    serve_with(ServeOpts { root, runtime_dir, settings: Settings::load(), idle: IDLE_EXIT, build: build_id() }).await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::BufReader;

    use super::*;
    use crate::query::cli::{HeadlessSource, Reply};

    pub(crate) fn tmp(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jetl-serve-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    pub(crate) fn opts(root: &Path, rt: &Path, build: &str) -> ServeOpts {
        ServeOpts {
            root: root.to_path_buf(),
            runtime_dir: rt.to_path_buf(),
            settings: Settings { show_hidden: false, show_ignored: false, cache_dir: None },
            idle: IDLE_EXIT,
            build: build.to_string(),
        }
    }

    /// Spawns `serve_with` and waits until the socket accepts a connection.
    pub(crate) async fn start(opts: ServeOpts) -> (tokio::task::JoinHandle<i32>, PathBuf) {
        let sock = socket_path(&opts.runtime_dir, &opts.root);
        let handle = tokio::spawn(serve_with(opts));
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&sock).is_err() {
            assert!(Instant::now() < deadline, "daemon did not come up");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (handle, sock)
    }

    /// Blocking client: sends `hello`, reads the daemon's, then one reply per ask.
    pub(crate) fn exchange(sock: &Path, hello: Hello, asks: &[Vec<String>]) -> (Hello, Vec<Reply>) {
        let stream = UnixStream::connect(sock).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        write_frame(&mut writer, &hello).unwrap();
        let theirs = read_frame::<Hello>(&mut reader).unwrap().unwrap();
        let mut replies = Vec::new();
        for lines in asks {
            write_frame(&mut writer, &Ask { lines: lines.clone() }).unwrap();
            let Some(r) = read_frame::<Reply>(&mut reader).unwrap() else { break };
            replies.push(r);
        }
        (theirs, replies)
    }

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    fn hello(build: &str) -> Hello {
        Hello { hello: PROTOCOL, build: build.into() }
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_answers_like_headless() {
        let root = tmp("ans");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let asks = vec![lines(&["outline a.rs", "defs beta"]), lines(&["frobnicate x"])];
        let (theirs, replies) = {
            let asks = asks.clone();
            tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &asks)).await.unwrap()
        };
        assert_eq!(theirs, hello("b"));
        assert_eq!(replies.len(), 2);
        for (ask, reply) in asks.iter().zip(&replies) {
            let mut h = HeadlessSource::new(root.clone(), false, false, None);
            assert_eq!(*reply, answer_lines(ask, |l| section(l, &mut h)));
        }
        assert_eq!(replies[1].code, 2);
        assert_eq!(replies[1].err, "jetl --query: unknown verb: frobnicate x\n");
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_file_reaches_the_daemon() {
        let root = tmp("newf");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let (handle, sock) = start(opts(&root, &root.join("rt"), "b")).await;
        let ask =
            |sock: PathBuf| tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["defs gamma"])]).1.remove(0).out);
        assert!(!ask(sock.clone()).await.unwrap().contains("c.rs"));
        let deadline = Instant::now() + Duration::from_secs(10);
        // The watcher may start after the first write, so write again (a pause longer than the
        // debounce between writes) until an event lands.
        for n in 0.. {
            std::fs::write(root.join("c.rs"), format!("fn gamma() {{}} // {n}\n")).unwrap();
            if ask(sock.clone()).await.unwrap().contains("c.rs") {
                break;
            }
            assert!(Instant::now() < deadline, "new file never reached the daemon");
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cache_written_then_flushed_at_exit() {
        let root = tmp("cachex");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut o = opts(&root, &root.join("rt"), "b");
        o.settings.cache_dir = Some(root.join("cache"));
        let cache = crate::symbols::cache::file(&root.join("cache"), &root);
        let (handle, sock) = start(o).await;
        let ask = |sock: PathBuf| tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["refs alpha"])]));
        ask(sock.clone()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cache.exists() {
            assert!(Instant::now() < deadline, "cache file not written");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::remove_file(&cache).unwrap();
        std::fs::write(root.join("a.rs"), "fn alpha() { let x = 1; }\n").unwrap();
        ask(sock.clone()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!cache.exists(), "write was not throttled");
        let bad = Hello { hello: PROTOCOL, build: "other".into() };
        tokio::task::spawn_blocking(move || exchange(&sock, bad, &[])).await.unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
        assert_eq!(code, 0);
        assert!(cache.exists(), "exit did not flush the cache");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_exit_flushes_and_removes_socket() {
        let root = tmp("idle");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut o = opts(&root, &root.join("rt"), "b");
        o.settings.cache_dir = Some(root.join("cache"));
        o.idle = Duration::from_secs(1);
        let cache = crate::symbols::cache::file(&root.join("cache"), &root);
        let (handle, sock) = start(o).await;
        let ask = |sock: PathBuf| tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["refs alpha"])]));
        ask(sock.clone()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cache.exists() {
            assert!(Instant::now() < deadline, "cache file not written");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::remove_file(&cache).unwrap();
        std::fs::write(root.join("a.rs"), "fn alpha() { let x = 1; }\n").unwrap();
        ask(sock.clone()).await.unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
        assert_eq!(code, 0);
        assert!(!sock.exists());
        assert!(cache.exists(), "idle exit did not flush the cache");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ask_restarts_the_idle_timer() {
        let root = tmp("idle2");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\n").unwrap();
        let mut o = opts(&root, &root.join("rt"), "b");
        o.idle = Duration::from_secs(1);
        let (handle, sock) = start(o).await;
        let end = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < end {
            let sock = sock.clone();
            tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["outline a.rs"])])).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        assert!(!handle.is_finished(), "daemon left while asks kept coming");
        let code = tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
        assert_eq!(code, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_daemon_exits_one() {
        let root = tmp("two");
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        assert_eq!(serve_with(opts(&root, &rt, "b")).await, 1);
        let (theirs, _) = tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[])).await.unwrap();
        assert_eq!(theirs, hello("b"));
        assert!(!handle.is_finished());
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_socket_file_is_rebound() {
        let root = tmp("stale");
        let rt = root.join("rt");
        ensure_dir(&rt).unwrap();
        let sock = socket_path(&rt, &root);
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        assert!(sock.exists());
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let (theirs, _) = tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[])).await.unwrap();
        assert_eq!(theirs, hello("b"));
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshake_mismatch_stops_the_daemon() {
        let root = tmp("mis");
        let rt = root.join("rt");
        for (n, bad) in
            [Hello { hello: PROTOCOL, build: "other".into() }, Hello { hello: PROTOCOL + 1, build: "b".into() }].into_iter().enumerate()
        {
            let sub = rt.join(n.to_string());
            let (handle, sock) = start(opts(&root, &sub, "b")).await;
            let probe = sock.clone();
            let (theirs, replies) = tokio::task::spawn_blocking(move || exchange(&probe, bad, &[])).await.unwrap();
            assert_eq!(theirs, hello("b"));
            assert!(replies.is_empty());
            let code = tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
            assert_eq!(code, 0);
            assert!(!sock.exists());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
