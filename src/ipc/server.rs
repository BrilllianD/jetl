//! `jetl --serve`: the daemon of one root and binary. Binds the socket (the bind is the lock),
//! answers [`Ask`] frames from one [`LiveSource`], and removes its socket file on the way out.

use std::io::{BufReader, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UnixListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Notify;

use super::{Ask, Hello, PROTOCOL, build_id, ensure_dir, read_frame, runtime_dir, socket_path, write_frame};
use crate::event::AppMsg;
use crate::query::cli::{Io, Settings, answer_lines, resolve_root, route};
use crate::query::gates::{self, GateCache, GateGroup, GateRun};
use crate::query::live::LiveSource;
use crate::query::{Source, section};
use crate::symbols::index::FileSymbols;

pub const IDLE_EXIT: Duration = Duration::from_secs(30 * 60);

pub struct ServeOpts {
    pub root: PathBuf,
    pub runtime_dir: PathBuf,
    pub settings: Settings,
    pub idle: Duration,
    pub build: String,
    /// `None`: the start-time `settings` stay, no reload. `Some`: `[files]` is re-read from
    /// `config.toml` when its stamp changes, checked at the start of each ask. `cache_dir` is
    /// never reloaded, because the cache file is chosen at start.
    pub config: Option<crate::config::Paths>,
}

/// `(modified, len, inode)` of `config.toml`. A rewrite that keeps the mtime still changes the
/// length or the inode, except an in-place rewrite of equal length that keeps the mtime and the
/// inode: that one goes unseen.
type Stamp = (std::time::SystemTime, u64, u64);

fn stamp(file: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len(), m.ino()))
}

/// Watches `config.toml` for the running daemon.
struct Reload {
    paths: crate::config::Paths,
    /// `None` until the first ask, which always reloads (also when `config.toml` is missing then): the start-time `Settings::load` may be older than the file.
    stamp: Option<Option<Stamp>>,
}

impl Reload {
    /// Call under the `live` lock, before `begin_request`.
    fn check(&mut self, live: &mut LiveSource) {
        let now = stamp(&self.paths.config_file());
        if self.stamp != Some(now) {
            self.stamp = Some(now);
            let s = Settings::from_paths(&self.paths);
            live.set_files(s.show_hidden, s.show_ignored);
            tracing::debug!(show_hidden = s.show_hidden, show_ignored = s.show_ignored, "config.toml changed, [files] reloaded");
        }
    }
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
    let path = socket_path(&opts.runtime_dir, &opts.root, &crate::ipc::exe_path());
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
    let reload = Arc::new(opts.config.clone().map(|paths| Mutex::new(Reload { stamp: None, paths })));
    let stop = Arc::new(Notify::new());
    let build = Arc::new(opts.build);

    // `tx` stays in scope so `rx.recv()` never yields `None` when the watcher failed to start.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // The start runs beside the accept loop: on a big tree it can take long, and asks must not wait.
    let watcher = tokio::task::spawn_blocking({
        let (root, tx) = (opts.root.clone(), tx.clone());
        move || crate::files::watch::start(&root, 0, tx).map_err(|e| tracing::warn!("watcher: {e}")).ok()
    });

    let activity = Arc::new(Activity { busy: AtomicUsize::new(0), tick: Notify::new() });
    let gates = Arc::new(GateSlot {
        state: Mutex::new(GateState { running: false, runs: 0, last: None, cache: GateCache::new() }),
        done: Condvar::new(),
        group: GateGroup::own_session(),
    });
    let root = Arc::new(opts.root.clone());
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
                let (gates, root, reload) = (gates.clone(), root.clone(), reload.clone());
                tokio::task::spawn_blocking(move || handle(stream, &live, &stop, &build, &activity, &gates, &root, reload.as_ref().as_ref()));
            }
        }
    }

    drop(listener);
    // The running gate's group dies with the daemon, and no later gate of its chain starts.
    gates.group.close();
    // A start still walking a big tree cannot be cancelled; wait a second at most, `main` then
    // leaves through `std::process::exit` and the OS drops the watch.
    if let Ok(started) = tokio::time::timeout(Duration::from_secs(1), watcher).await {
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

struct GateState {
    running: bool,
    runs: u64,
    last: Option<(GateRun, bool)>,
    cache: GateCache,
}

/// One gate chain at a time: a request during a run waits for it and shares its result. Passing
/// results are cached by tree key; a repeat on an unchanged tree answers from the cache.
struct GateSlot {
    state: Mutex<GateState>,
    done: Condvar,
    group: GateGroup,
}

/// Publishes the run's result and wakes the waiters, also when the run panicked (result `None`).
struct Finish<'a> {
    slot: &'a GateSlot,
    result: Option<(GateRun, bool)>,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut st = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        st.running = false;
        st.runs += 1;
        st.last = self.result.take();
        self.slot.done.notify_all();
    }
}

impl GateSlot {
    /// Runs the chain, or waits for the run in progress and returns its result.
    fn run(&self, root: &Path) -> Result<(GateRun, bool), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.running {
            let n = st.runs;
            while st.runs == n {
                st = self.done.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            return st.last.clone().ok_or_else(|| "gate run failed".to_string());
        }
        st.running = true;
        drop(st);
        let mut fin = Finish { slot: self, result: None };
        let before = gates::tree_key(root);
        let hit = before.and_then(|k| self.state.lock().unwrap_or_else(|e| e.into_inner()).cache.get(k).cloned());
        let answer = match hit {
            Some(run) => (run, true),
            None => {
                let run = gates::run(root, &self.group);
                if let Some(k) = before
                    && run.passed()
                    && gates::tree_key(root) == Some(k)
                {
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).cache.put(k, run.clone());
                }
                (run, false)
            }
        };
        fin.result = Some(answer.clone());
        Ok(answer)
    }
}

struct DaemonIo<'a> {
    slot: &'a GateSlot,
    root: &'a Path,
    live: &'a Mutex<LiveSource>,
}

impl Io for DaemonIo<'_> {
    fn gates(&mut self) -> Result<(GateRun, bool), String> {
        self.slot.run(self.root)
    }

    fn root(&self) -> &Path {
        self.root
    }

    fn file(&mut self, rel: &str) -> Option<Arc<FileSymbols>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner()).file(rel)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle(
    stream: UnixStream,
    live: &Mutex<LiveSource>,
    stop: &Notify,
    build: &str,
    activity: &Activity,
    slot: &GateSlot,
    root: &Path,
    reload: Option<&Mutex<Reload>>,
) {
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
        {
            let mut g = live.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(r) = reload {
                r.lock().unwrap_or_else(|e| e.into_inner()).check(&mut g);
            }
            g.begin_request();
        }
        let mut io = DaemonIo { slot, root, live };
        let reply = answer_lines(&ask.lines, |l| {
            route(l, &mut io, |l| {
                let mut g = live.lock().unwrap_or_else(|e| e.into_inner());
                section(l, &mut *g)
            })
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
    serve_with(ServeOpts {
        root,
        runtime_dir,
        settings: Settings::load(),
        idle: IDLE_EXIT,
        build: build_id(),
        config: crate::config::Paths::new().ok(),
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::BufReader;

    use super::*;
    #[cfg_attr(not(feature = "lang-rust"), allow(unused_imports))]
    use crate::query::cli::HeadlessSource;
    use crate::query::cli::Reply;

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
            config: None,
        }
    }

    /// Spawns `serve_with` and waits until the socket accepts a connection.
    pub(crate) async fn start(opts: ServeOpts) -> (tokio::task::JoinHandle<i32>, PathBuf) {
        let sock = socket_path(&opts.runtime_dir, &opts.root, &crate::ipc::exe_path());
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

    fn gate_file(root: &Path, gates: &[(&str, &str)]) {
        let mut text = String::new();
        for (name, run) in gates {
            text.push_str(&format!("[[gate]]\nname = \"{name}\"\nrun = \"{run}\"\n"));
        }
        std::fs::create_dir_all(root.join(".jetl")).unwrap();
        std::fs::write(root.join(".jetl/gates.toml"), text).unwrap();
    }

    /// Drops a trailing ` <digits>.<digit>s` timing from each line.
    fn strip_secs(s: &str) -> String {
        let one = |l: &str| -> String {
            let timing = l.strip_suffix('s').and_then(|t| t.rsplit_once(' ')).filter(|(_, tail)| {
                tail.split_once('.').is_some_and(|(a, b)| {
                    !a.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.len() == 1 && b.bytes().all(|c| c.is_ascii_digit())
                })
            });
            timing.map_or_else(|| l.to_string(), |(head, _)| head.to_string())
        };
        s.lines().map(one).collect::<Vec<_>>().join("\n")
    }

    async fn wait_for(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < deadline, "counter file never appeared");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn gates_ask(sock: PathBuf) -> tokio::task::JoinHandle<Reply> {
        tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["gates"])]).1.remove(0))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_gates_like_headless() {
        let root = tmp("gl");
        gate_file(&root, &[("a", "true"), ("b", "echo boom; false")]);
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let got = gates_ask(sock).await.unwrap();
        let want =
            crate::query::cli::headless(&root, &lines(&["gates"]), &Settings { show_hidden: false, show_ignored: false, cache_dir: None });
        assert_eq!((got.code, want.code), (0, 0));
        assert_eq!(strip_secs(&got.out), strip_secs(&want.out));
        assert!(got.out.contains("boom"));
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gates_waiter_shares_the_run() {
        let root = tmp("gw");
        let count = tmp("gw-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}; sleep 1", count.display()))]);
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let a = gates_ask(sock.clone());
        wait_for(&count).await;
        let b = gates_ask(sock);
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert_eq!(a, b);
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    fn git_root(what: &str) -> PathBuf {
        let root = tmp(what);
        let g = |a: &[&str]| {
            let out = crate::git::cli::test_git().args(a).current_dir(&root).output().unwrap();
            assert!(out.status.success(), "{a:?}");
        };
        g(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "1\n").unwrap();
        g(&["add", "a.txt"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "i"]);
        root
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gates_repeat_answers_cached() {
        let root = git_root("gc");
        let count = tmp("gc-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}", count.display()))]);
        let rt = tmp("gc-rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let first = gates_ask(sock.clone()).await.unwrap();
        assert!(first.out.contains("verdict: pass (ran)"), "{}", first.out);
        let second = gates_ask(sock.clone()).await.unwrap();
        assert_eq!(second.out, first.out.replace("(ran)", "(cached)"));
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
        std::fs::write(root.join("a.txt"), "2\n").unwrap();
        let third = gates_ask(sock).await.unwrap();
        assert!(third.out.contains("(ran)"), "{}", third.out);
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&rt);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gates_failure_not_cached() {
        let root = git_root("gf");
        let count = tmp("gf-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}; false", count.display()))]);
        let rt = tmp("gf-rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        for _ in 0..2 {
            let r = gates_ask(sock.clone()).await.unwrap();
            assert!(r.out.contains("verdict: fail (ran)"), "{}", r.out);
        }
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&rt);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gates_run_that_changes_tree_not_cached() {
        let root = git_root("gt");
        let count = tmp("gt-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}; rm -f inside.txt", count.display()))]);
        std::fs::write(root.join("inside.txt"), "in\n").unwrap();
        let rt = tmp("gt-rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        for _ in 0..2 {
            let r = gates_ask(sock.clone()).await.unwrap();
            assert!(r.out.contains("verdict: pass (ran)"), "{}", r.out);
            std::fs::write(root.join("inside.txt"), "in\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&rt);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gates_nested_repo_cached_until_it_changes() {
        let root = git_root("gn");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(crate::git::cli::test_git().args(["init", "-q"]).current_dir(&sub).output().unwrap().status.success());
        std::fs::write(sub.join("f"), "x").unwrap();
        let count = tmp("gn-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}", count.display()))]);
        let rt = tmp("gn-rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let first = gates_ask(sock.clone()).await.unwrap();
        assert!(first.out.contains("verdict: pass (ran)"), "{}", first.out);
        let second = gates_ask(sock.clone()).await.unwrap();
        assert_eq!(second.out, first.out.replace("(ran)", "(cached)"));
        std::fs::write(sub.join("f"), "y").unwrap();
        let third = gates_ask(sock).await.unwrap();
        assert!(third.out.contains("(ran)"), "{}", third.out);
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&rt);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn engine_answers_during_gate_run() {
        let root = tmp("ge");
        std::fs::write(root.join("a.rs"), "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        let count = tmp("ge-count").join("count");
        gate_file(&root, &[("a", &format!("echo x >> {}; sleep 2", count.display()))]);
        let rt = root.join("rt");
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let a = gates_ask(sock.clone());
        wait_for(&count).await;
        let sock_b = sock.clone();
        let out =
            tokio::task::spawn_blocking(move || exchange(&sock_b, hello("b"), &[lines(&["outline a.rs"])]).1.remove(0)).await.unwrap();
        assert_eq!(out.code, 0);
        assert!(out.out.contains("alpha"), "{}", out.out);
        assert!(!a.is_finished());
        a.await.unwrap();
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(count.parent().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_run_holds_off_idle() {
        let root = tmp("gi");
        gate_file(&root, &[("a", "sleep 1.2")]);
        let rt = root.join("rt");
        let mut o = opts(&root, &rt, "b");
        o.idle = Duration::from_millis(400);
        let (handle, sock) = start(o).await;
        let r = gates_ask(sock).await.unwrap();
        assert_eq!(r.code, 0);
        assert!(!handle.is_finished());
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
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
        let sock = socket_path(&rt, &root, &crate::ipc::exe_path());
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

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_kills_the_running_gate_group() {
        let root = tmp("killgrp");
        let rt = root.join("rt");
        gate_file(&root, &[("long", "sleep 30 & echo $! > sleep.pid; wait"), ("next", "touch next-ran")]);
        let (handle, sock) = start(opts(&root, &rt, "b")).await;
        let ask = gates_ask(sock.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(root.join("sleep.pid")).ok().and_then(|t| t.trim().parse::<u32>().ok()) {
                break pid;
            }
            assert!(Instant::now() < deadline, "sleep.pid never appeared");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let probe = sock.clone();
        let bad = Hello { hello: PROTOCOL, build: "other".into() };
        tokio::task::spawn_blocking(move || exchange(&probe, bad, &[])).await.unwrap();
        let code = tokio::time::timeout(Duration::from_secs(5), handle).await.unwrap().unwrap();
        assert_eq!(code, 0);
        assert!(crate::util::process_gone(pid).await, "sleep {pid} lives on");
        let reply = tokio::time::timeout(Duration::from_secs(10), ask).await.unwrap().unwrap();
        assert!(reply.out.contains("long fail"), "{}", reply.out);
        assert!(!root.join("next-ran").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The config was edited after the start-time `Settings::load`: the first ask already sees it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_reloads_files_on_the_first_ask() {
        let root = tmp("rf");
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(root.join(".h.txt"), "alpha\n").unwrap();
        let cfg = tmp("rf-cfg");
        let paths =
            crate::config::Paths { config_dir: cfg.clone(), state_dir: cfg.join("state"), cache_dir: cfg.join("cache"), omarchy_dir: None };
        std::fs::write(paths.config_file(), "[lsp]\nenabled = false\n[files]\nshow_hidden = false\n").unwrap();
        let rt = tmp("rf-rt");
        let mut o = opts(&root, &rt, "b");
        o.settings.show_hidden = true;
        o.config = Some(paths);
        let (handle, sock) = start(o).await;
        let first = tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["grep alpha"])]).1.remove(0)).await.unwrap();
        assert!(!first.out.contains(".h.txt"), "{}", first.out);
        assert!(first.out.contains("a.txt"), "{}", first.out);
        handle.abort();
        for d in [&root, &cfg, &rt] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// The config was deleted after the start-time `Settings::load`: the first ask uses the defaults.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_reloads_files_when_config_is_gone_at_the_first_ask() {
        let root = tmp("rg");
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(root.join(".h.txt"), "alpha\n").unwrap();
        let cfg = tmp("rg-cfg");
        let paths =
            crate::config::Paths { config_dir: cfg.clone(), state_dir: cfg.join("state"), cache_dir: cfg.join("cache"), omarchy_dir: None };
        std::fs::write(paths.config_file(), "[files]\nshow_hidden = false\n").unwrap();
        let rt = tmp("rg-rt");
        let mut o = opts(&root, &rt, "b");
        o.settings.show_hidden = false;
        o.config = Some(paths.clone());
        let (handle, sock) = start(o).await;
        std::fs::remove_file(paths.config_file()).unwrap();
        let first = tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["grep alpha"])]).1.remove(0)).await.unwrap();
        assert!(first.out.contains(".h.txt"), "{}", first.out);
        assert!(first.out.contains("a.txt"), "{}", first.out);
        let want = crate::query::cli::headless(
            &root,
            &lines(&["grep alpha"]),
            &Settings { show_hidden: true, show_ignored: false, cache_dir: None },
        );
        assert_eq!(first.out, want.out);
        handle.abort();
        for d in [&root, &cfg, &rt] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_reloads_files_on_config_edit() {
        let root = tmp("rl");
        std::fs::write(root.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(root.join(".h.txt"), "alpha\n").unwrap();
        let cfg = tmp("rl-cfg");
        let paths =
            crate::config::Paths { config_dir: cfg.clone(), state_dir: cfg.join("state"), cache_dir: cfg.join("cache"), omarchy_dir: None };
        std::fs::write(paths.config_file(), "[lsp]\nenabled = false\n[files]\nshow_hidden = true\n").unwrap();
        let rt = tmp("rl-rt");
        let mut o = opts(&root, &rt, "b");
        o.settings.show_hidden = true;
        o.config = Some(paths.clone());
        let (handle, sock) = start(o).await;
        let ask = |sock: PathBuf| tokio::task::spawn_blocking(move || exchange(&sock, hello("b"), &[lines(&["grep alpha"])]).1.remove(0));
        let first = ask(sock.clone()).await.unwrap();
        assert!(first.out.contains(".h.txt"), "{}", first.out);
        let before = std::fs::metadata(paths.config_file()).unwrap().modified().unwrap();
        std::fs::write(paths.config_file(), "[lsp]\nenabled = false\n[files]\nshow_hidden = false\n").unwrap();
        std::fs::File::options().write(true).open(paths.config_file()).unwrap().set_modified(before).unwrap();
        let second = ask(sock).await.unwrap();
        assert!(!second.out.contains(".h.txt"), "{}", second.out);
        assert!(second.out.contains("a.txt"), "{}", second.out);
        let want = crate::query::cli::headless(
            &root,
            &lines(&["grep alpha"]),
            &Settings { show_hidden: false, show_ignored: false, cache_dir: None },
        );
        assert_eq!(second.out, want.out);
        handle.abort();
        for d in [&root, &cfg, &rt] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
