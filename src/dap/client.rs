//! The driver of one debug session: it owns the process, the frames and the clock, and feeds `session::Session`, which
//! decides everything about order. It reports through a closure, so it needs no App. One `select!` over commands, incoming
//! frames, child exit and a tick. `Group` makes every way out of it kill the process group; EOF in particular
//! has no `Action::Kill`. A panic in it also reports the end (`Driver`'s `Drop`).

use std::ffi::OsString;
use std::fs::DirBuilder;
use std::future::Future;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::process::Child;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use super::protocol::Incoming;
use super::session::{Action, Command, Input, Phase, STOP_STAGE, Session, SessionId, SessionSpec};
use super::{DapBody, DapMsg};
use crate::lsp::client::Conn;
use crate::lsp::transport::{read_frame, write_frame};
use crate::util::proc::kill_group;

/// What moves the machine's deadlines; they can be this late.
const TICK: Duration = Duration::from_millis(250);
/// How long frames are awaited after the adapter exited, when something outside its group holds its stdout open.
const CHILD_DRAIN: Duration = Duration::from_millis(500);
/// The tokio clock, so a paused test runtime drives the machine's deadlines.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}
/// The most [`DapClient::shutdown`] waits: both stop stages, each up to a `TICK` late, and a margin.
pub const SHUTDOWN_LIMIT: Duration = Duration::from_secs(STOP_STAGE.as_secs() * 2 + 2);
/// Why a session ended when its driver panicked; the hook has written the panic to the log.
const DRIVER_PANIC: &str = "driver panicked, see jetl.log";

/// The process group, while it is ours to signal; 0 when none, or once killed, so a reused id is never signalled.
/// Owned by the driver's future, so that a panic, an abort or the runtime's shutdown kill the group as well.
struct Group(Arc<AtomicU32>);

impl Group {
    fn kill(&self) {
        kill_group(self.0.swap(0, Ordering::SeqCst));
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The App's handle on a session. Dropping it kills the process group at once and reports nothing more;
/// [`DapClient::shutdown`] asks the adapter to stop first.
#[derive(Debug)]
pub struct DapClient {
    pid: Arc<AtomicU32>,
    cmds: UnboundedSender<Command>,
    driver: Option<JoinHandle<()>>,
}

impl DapClient {
    /// Start the driver over `conn`. `emit` runs on a runtime thread and must not block.
    pub fn start(spec: SessionSpec, conn: Conn, emit: impl Fn(DapMsg) + Send + 'static) -> Self {
        let pid = Arc::new(AtomicU32::new(conn.child.as_ref().and_then(|c| c.id()).unwrap_or(0)));
        let (cmds, rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(drive(spec, conn, rx, emit, Group(Arc::clone(&pid))));
        Self { pid, cmds, driver: Some(driver) }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmds.send(cmd);
    }

    /// The process group; `None` for an in-process adapter and once the group is killed.
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::SeqCst)).filter(|p| *p != 0)
    }

    /// Stop, then resolves when the driver ended ([`SHUTDOWN_LIMIT`] at most), and the group is killed either way.
    /// Do not send `Command::Stop` first: a second one skips a stage.
    pub fn shutdown(mut self) -> impl Future<Output = ()> + Send + 'static {
        let _ = self.cmds.send(Command::Stop);
        // Dropping `self` must neither kill the group nor close `cmds`, which ends the driver, before the adapter could stop.
        let pid = std::mem::take(&mut self.pid);
        let driver = self.driver.take();
        let cmds = self.cmds.clone();
        async move {
            if let Some(driver) = driver
                && tokio::time::timeout(SHUTDOWN_LIMIT, driver).await.is_err()
            {
                tracing::info!("dap: the adapter did not stop in time; killing it");
            }
            drop(cmds);
            kill_group(pid.swap(0, Ordering::SeqCst));
        }
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        kill_group(self.pid.swap(0, Ordering::SeqCst));
    }
}

/// The longest socket path jetl binds, in bytes: Linux `sun_path` holds 108 with its NUL, macOS 104.
pub const MAX_SOCKET_PATH: usize = 100;

/// How many times a taken directory name is replaced by a new one.
const SOCKET_DIR_TRIES: u32 = 8;

/// A private directory (mode 0700) holding the debug socket. Dropping it removes the directory and the socket in it.
#[derive(Debug)]
pub struct SocketDir {
    dir: PathBuf,
}

impl SocketDir {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("sock")
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!("removing {}: {e}", self.dir.display());
        }
    }
}

/// Where a socket directory may go, best first: the runtime dir when set and absolute, then the temp dir.
fn socket_bases(runtime_dir: Option<OsString>) -> Vec<PathBuf> {
    let runtime = runtime_dir.map(PathBuf::from).filter(|p| p.is_absolute());
    runtime.into_iter().chain(std::iter::once(std::env::temp_dir())).collect()
}

fn socket_dir_name() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    format!("jetl-dap-{}-{}-{nanos:x}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Make a fresh 0700 directory under the first of `bases` where the socket path fits [`MAX_SOCKET_PATH`], and listen on
/// `<dir>/sock`. A base where `mkdir` fails (not there, not writable) is skipped unless it is the last. The exclusive
/// `mkdir` fails on an existing file or link, so a planted name is never reused. Must run inside the runtime.
pub fn listen_in(bases: &[PathBuf]) -> std::io::Result<(UnixListener, SocketDir)> {
    let mut last = None;
    for (i, base) in bases.iter().enumerate() {
        let mut taken = 0;
        loop {
            let dir = base.join(socket_dir_name());
            let sock = dir.join("sock");
            let fits = sock.to_str().is_some_and(|s| s.len() <= MAX_SOCKET_PATH);
            last = Some(sock.clone());
            if !fits {
                break;
            }
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && taken < SOCKET_DIR_TRIES => {
                    taken += 1;
                    continue;
                }
                // A base that cannot be written to (a stale or missing `XDG_RUNTIME_DIR`) gives way to the next one.
                Err(_) if i + 1 < bases.len() => break,
                Err(e) => return Err(std::io::Error::new(e.kind(), format!("making {}: {e}", dir.display()))),
            }
            // From here the guard removes the directory on every way out, a bind error included.
            let guard = SocketDir { dir };
            // The umask may have cut the mode `mkdir` was given, never widened it; set it as meant.
            std::fs::set_permissions(guard.dir(), std::fs::Permissions::from_mode(0o700))?;
            let listener = UnixListener::bind(&sock)?;
            return Ok((listener, guard));
        }
    }
    let shown = last.map(|p| p.display().to_string()).unwrap_or_default();
    Err(std::io::Error::other(format!("no directory for the debug socket: {shown} is too long or not UTF-8")))
}

/// [`listen_in`] under `$XDG_RUNTIME_DIR`, else the temp dir.
pub fn listen_local() -> std::io::Result<(UnixListener, SocketDir)> {
    listen_in(&socket_bases(std::env::var_os("XDG_RUNTIME_DIR")))
}

/// A [`Conn`] for an adapter that dials `listener` (`client-addr`) instead of speaking on its stdio. The adapter is
/// not there yet, so the connection comes later: a task accepts one connection within `wait` and copies bytes
/// between it and one end of a `duplex`, whose other end is the `Conn` the driver reads and writes at once.
/// One connection only: the listener and the directory go as soon as it is accepted.
///
/// The task ends when the connection closes either way, when `accept` fails and when `wait` runs out (`on_fail` runs
/// first, once, with the reason: "did not connect within {wait}" or "could not accept its connection: {error}"). Ending
/// drops the task's end of the `duplex`, which the driver reads as EOF: the session ends as when an adapter exits, and
/// the driver's `Group` kills the process group; this task does not kill. The listener and the directory live in the
/// task, so the runtime's shutdown removes the directory too.
pub fn accept_conn(
    listener: UnixListener,
    dir: SocketDir,
    child: Option<Child>,
    wait: Duration,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> Conn {
    let (client_end, mut bridge_end) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        match tokio::time::timeout(wait, listener.accept()).await {
            Ok(Ok((mut stream, _))) => {
                drop(listener);
                drop(dir);
                if let Err(e) = tokio::io::copy_bidirectional(&mut stream, &mut bridge_end).await {
                    tracing::debug!("debug socket bridge: {e}");
                }
            }
            Ok(Err(e)) => {
                tracing::warn!("accepting the debug adapter: {e}");
                on_fail(format!("could not accept its connection: {e}"));
            }
            Err(_) => on_fail(format!("did not connect within {wait:?}")),
        }
    });
    let (reader, writer) = tokio::io::split(client_end);
    Conn { reader: Box::new(reader), writer: Box::new(writer), child }
}

/// Where an adapter that listens (`transport = "listen"`) is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialAddr {
    /// `host:port`, or `[v6]:port`.
    Tcp(String),
    Unix(PathBuf),
}

impl std::fmt::Display for DialAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(s) => f.write_str(s),
            Self::Unix(p) => write!(f, "{}", p.display()),
        }
    }
}

/// The address a `listen` root session dialed, set once the dial succeeded.
pub type ListenAddr = Arc<std::sync::OnceLock<DialAddr>>;

/// `host:port` or `[v6]:port` (TCP; `[a.b.c.d]:port`, as lldb-dap prints it, becomes `a.b.c.d:port`), `unix:/path` or `/path`
/// (a unix socket). The port is a non-zero `u16`; the host is not empty and holds no whitespace.
pub fn parse_address(s: &str) -> Option<DialAddr> {
    let s = s.trim();
    if let Some(path) = s.strip_prefix("unix:") {
        return path.starts_with('/').then(|| DialAddr::Unix(PathBuf::from(path)));
    }
    if s.starts_with('/') {
        return Some(DialAddr::Unix(PathBuf::from(s)));
    }
    let (host, port) = s.rsplit_once(':')?;
    if port.parse::<u16>().ok()? == 0 || host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    let v4 = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).filter(|h| h.parse::<std::net::Ipv4Addr>().is_ok());
    Some(DialAddr::Tcp(format!("{}:{port}", v4.unwrap_or(host))))
}

/// The address a line an adapter prints says it listens on: the line holds `listening` (any case), and its last word,
/// less one trailing `:` or `.` and a `connection://`, `unix-connect://` or `tcp://` prefix, is a [`parse_address`] address.
pub fn parse_listening(line: &str) -> Option<DialAddr> {
    if !line.to_ascii_lowercase().contains("listening") {
        return None;
    }
    let word = line.split_whitespace().next_back()?;
    let word = word.strip_suffix([':', '.']).unwrap_or(word);
    let word = ["connection://", "unix-connect://", "tcp://"].iter().find_map(|p| word.strip_prefix(p)).unwrap_or(word);
    parse_address(word)
}

/// Dials `addr` once; `Late` when `deadline` passes first.
enum Dialed {
    Done,
    Failed(std::io::Error),
    Late,
}

async fn dial_once(
    addr: &DialAddr,
    bridge_end: &mut tokio::io::DuplexStream,
    resolved: &ListenAddr,
    deadline: tokio::time::Instant,
) -> Dialed {
    async fn copy<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, bridge_end: &mut tokio::io::DuplexStream) {
        if let Err(e) = tokio::io::copy_bidirectional(&mut stream, bridge_end).await {
            tracing::debug!("debug socket bridge: {e}");
        }
    }
    match addr {
        DialAddr::Tcp(s) => match tokio::time::timeout_at(deadline, TcpStream::connect(s.as_str())).await {
            Ok(Ok(stream)) => {
                let _ = resolved.set(addr.clone());
                copy(stream, bridge_end).await;
                Dialed::Done
            }
            Ok(Err(e)) => Dialed::Failed(e),
            Err(_) => Dialed::Late,
        },
        DialAddr::Unix(p) => match tokio::time::timeout_at(deadline, UnixStream::connect(p)).await {
            Ok(Ok(stream)) => {
                let _ = resolved.set(addr.clone());
                copy(stream, bridge_end).await;
                Dialed::Done
            }
            Ok(Err(e)) => Dialed::Failed(e),
            Err(_) => Dialed::Late,
        },
    }
}

/// A [`Conn`] for an adapter that listens (`listen`) instead of speaking on its stdio. Neither the address nor the listener
/// is there yet, so the connection comes later: a task waits for the address on `addr`, dials it every 50 ms until `wait`
/// (counted from this call) runs out, sets `resolved` and copies bytes between the connection and one end of a `duplex`,
/// whose other end is the `Conn` the driver reads and writes at once. One connection only.
///
/// The task ends when the connection closes either way, when `addr` is dropped unsent (the adapter's output ended without
/// an address; no waiting out `wait`) and when `wait` runs out; the last two call `on_fail` first, once, with the toast text
/// without its `Debug adapter '<name>' ` prefix. Ending drops the task's end of the `duplex`, which the driver reads as EOF:
/// the session ends as when an adapter exits, and the driver's `Group` kills the process group; this task does not kill.
pub fn dial_conn(
    addr: oneshot::Receiver<DialAddr>,
    child: Option<Child>,
    wait: Duration,
    resolved: ListenAddr,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> Conn {
    let (client_end, mut bridge_end) = tokio::io::duplex(64 * 1024);
    let deadline = tokio::time::Instant::now() + wait;
    tokio::spawn(async move {
        let Ok(Ok(addr)) = tokio::time::timeout_at(deadline, addr).await else {
            return on_fail(format!("printed no address to connect to within {wait:?}"));
        };
        loop {
            match dial_once(&addr, &mut bridge_end, &resolved, deadline).await {
                Dialed::Done => return,
                Dialed::Failed(e) => tracing::debug!("dialing the debug adapter at {addr}: {e}"),
                Dialed::Late => {}
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return on_fail(format!("did not accept a connection at {addr} within {wait:?}"));
            }
            tokio::time::sleep_until((now + Duration::from_millis(50)).min(deadline)).await;
        }
    });
    let (reader, writer) = tokio::io::split(client_end);
    Conn { reader: Box::new(reader), writer: Box::new(writer), child }
}

/// Everything the loop acts on between awaits. `feed` and `apply` are synchronous on purpose: `emit` is not
/// `Sync`, so no reference to it may be held across an `.await`.
struct Driver<F: Fn(DapMsg)> {
    session: Session,
    out: UnboundedSender<Value>,
    // Before `emit`: `pid()` is `None` by the time the channel behind `emit` closes.
    group: Group,
    emit: F,
    generation: u64,
    id: SessionId,
}

impl<F: Fn(DapMsg)> Driver<F> {
    /// True once the session is over.
    fn feed(&mut self, input: Input) -> bool {
        if let Input::Incoming(msg) = &input {
            log_incoming(self.id, msg);
        }
        let actions = self.session.on_input(input, now());
        self.apply(actions)
    }

    /// Carries out the machine's actions in order. True when they hold `Finish`, always the last.
    fn apply(&mut self, actions: Vec<Action>) -> bool {
        let mut finished = false;
        for action in actions {
            match action {
                Action::Send(msg) => {
                    tracing::debug!("dap {}: -> {}", self.id.0, msg.command());
                    let _ = self.out.send(msg.to_json());
                }
                Action::Emit(body) => (self.emit)(DapMsg { generation: self.generation, session: self.id, body }),
                Action::Kill => self.group.kill(),
                Action::Finish => finished = true,
            }
        }
        finished
    }
}

impl<F: Fn(DapMsg)> Drop for Driver<F> {
    /// A panic is the one way out the App would not hear of: its `Live` would stay active, with nobody to hear Ctrl+F2.
    /// Only a panic unwinds, so a dropped handle, an abort and the runtime's shutdown stay silent. The machine may be what
    /// panicked, so nothing here asks it. The group goes right after this, with the fields.
    fn drop(&mut self) {
        if std::thread::panicking() {
            for body in [DapBody::Phase(Phase::Ended), DapBody::Ended { reason: DRIVER_PANIC.to_string() }] {
                (self.emit)(DapMsg { generation: self.generation, session: self.id, body });
            }
        }
    }
}

/// Names only: a body can hold what the launch arguments carried.
fn log_incoming(id: SessionId, msg: &Incoming) {
    match msg {
        Incoming::Response(r) => tracing::debug!("dap {}: <- response {} success {}", id.0, r.command, r.success),
        Incoming::Event(e) => tracing::debug!("dap {}: <- event {}", id.0, e.event),
        Incoming::Request(r) => tracing::debug!("dap {}: <- request {}", id.0, r.command),
    }
}

async fn drive<F: Fn(DapMsg)>(spec: SessionSpec, conn: Conn, mut cmds: UnboundedReceiver<Command>, emit: F, group: Group) {
    let Conn { reader, writer, mut child } = conn;
    let (in_tx, mut incoming) = mpsc::unbounded_channel();
    let (out, out_rx) = mpsc::unbounded_channel();
    let reader = spawn_reader(reader, in_tx);
    let writer = spawn_writer(writer, out_rx);
    let (generation, id) = (spec.generation, spec.id);
    let session = Session::new(spec, now());
    let mut d = Driver { session, out, group, emit, generation, id };
    let first = d.session.start();
    d.apply(first);
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut drain: Option<Instant> = None;
    loop {
        // Not `biased`: a debuggee printing without pause must not starve a Stop.
        let finished = tokio::select! {
            // `select!` may pick this with the handle already gone, and nobody may hear of it then.
            msg = incoming.recv() => match msg {
                _ if cmds.is_closed() => true,
                Some(msg) => d.feed(Input::Incoming(msg)),
                None => d.feed(Input::Eof),
            },
            cmd = cmds.recv() => match cmd {
                // The handle was dropped; a command it queued before that still arrives here.
                _ if cmds.is_closed() => true,
                Some(cmd) => d.feed(Input::Command(cmd)),
                None => true,
            },
            _ = child_exit(&mut child), if child.is_some() => {
                child = None;
                // Its frames may still be in the pipe, so this is not EOF yet. What it left running goes with its
                // group, which closes the stdout those hold, and the reader gets to the real end.
                d.group.kill();
                drain = Some(now() + CHILD_DRAIN);
                false
            }
            _ = tick.tick() => {
                let due = drain.is_some_and(|at| now() >= at);
                cmds.is_closed() || d.feed(if due { Input::Eof } else { Input::Tick })
            }
        };
        if finished {
            break;
        }
    }
    // Kills the group first (EOF has no `Action::Kill`), since waiting for a live leader would hang, and closes the writer.
    drop(d);
    reader.abort();
    if let Some(mut c) = child {
        let _ = c.wait().await;
    }
    // A write stuck on a stdin that an outsider still holds open must not outlive the session.
    writer.abort();
}

async fn child_exit(child: &mut Option<Child>) {
    match child {
        Some(c) => match c.wait().await {
            Ok(status) => tracing::debug!("dap: the adapter exited: {status}"),
            Err(e) => tracing::warn!("dap: waiting for the adapter: {e}"),
        },
        None => std::future::pending().await,
    }
}

/// Frames until the stream ends or breaks; a body that does not parse is logged and skipped. Dropping `tx` is the EOF.
fn spawn_reader(reader: Box<dyn AsyncRead + Send + Unpin>, tx: UnboundedSender<Incoming>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut r = BufReader::new(reader);
        loop {
            match read_frame(&mut r).await {
                Ok(Some(body)) => match Incoming::parse(&body) {
                    Ok(msg) => {
                        if tx.send(msg).is_err() {
                            return;
                        }
                    }
                    Err(e) => tracing::warn!("dap: unreadable message: {e}"),
                },
                Ok(None) => return,
                Err(e) => {
                    tracing::warn!("dap: reading from the adapter: {e}");
                    return;
                }
            }
        }
    })
}

/// In its own task, so that an adapter not reading its stdin cannot block the loop.
fn spawn_writer(mut writer: Box<dyn AsyncWrite + Send + Unpin>, mut rx: UnboundedReceiver<Value>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Err(e) = write_frame(&mut writer, &msg).await {
                tracing::warn!("dap: writing to the adapter: {e}");
                return;
            }
        }
        let _ = writer.shutdown().await;
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::dap::DapBody;
    use crate::dap::fake::{self, FakeAdapter, Order};
    use crate::dap::session::{DapTag, Phase, ResumeKind, SourceBreakpoint, SourceBreakpoints, TagKind};

    const GEN: u64 = 3;
    const SESSION: SessionId = SessionId(7);
    const WAIT: Duration = Duration::from_secs(5);

    fn caps() -> Value {
        json!({
            "supportsConfigurationDoneRequest": true, "supportsTerminateRequest": true, "supportTerminateDebuggee": true,
            "exceptionBreakpointFilters": [{"filter": "on", "label": "On", "default": true}],
        })
    }

    fn spec(breakpoints: &[(&str, &[usize])]) -> SessionSpec {
        SessionSpec {
            id: SESSION,
            generation: GEN,
            adapter_id: "fake".into(),
            request: crate::dap::config::StartRequest::Launch,
            launch: json!({"program": "/p"}),
            exception_filters: std::collections::BTreeMap::new(),
            breakpoints: breakpoints
                .iter()
                .map(|(p, l)| {
                    (
                        PathBuf::from(p),
                        SourceBreakpoints { breakpoints: l.iter().map(|l| SourceBreakpoint::at(*l)).collect(), modified: false },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn collector() -> (impl Fn(DapMsg) + Send + 'static, UnboundedReceiver<DapMsg>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            move |m| {
                let _ = tx.send(m);
            },
            rx,
        )
    }

    /// An `emit` with a bug: it panics inside the driver on the first `Output`, as close as a test gets to a bug in the driver.
    fn panics_on_output() -> (impl Fn(DapMsg) + Send + 'static, UnboundedReceiver<DapMsg>) {
        let (send, rx) = collector();
        (
            move |m: DapMsg| {
                let bug = matches!(m.body, DapBody::Output(_));
                send(m);
                if bug {
                    panic!("a bug in the driver");
                }
            },
            rx,
        )
    }

    async fn next_body(rx: &mut UnboundedReceiver<DapMsg>) -> DapBody {
        let msg = tokio::time::timeout(WAIT, rx.recv()).await.expect("a report in time").expect("the session is open");
        assert_eq!((msg.generation, msg.session), (GEN, SESSION));
        msg.body
    }

    /// Every body up to and including the first match.
    async fn until(rx: &mut UnboundedReceiver<DapMsg>, want: impl Fn(&DapBody) -> bool) -> Vec<DapBody> {
        let mut seen = Vec::new();
        loop {
            let body = next_body(rx).await;
            let hit = want(&body);
            seen.push(body);
            if hit {
                return seen;
            }
        }
    }

    /// Every body until the channel closes, 5 s between each.
    async fn rest(rx: &mut UnboundedReceiver<DapMsg>) -> Vec<DapBody> {
        let mut seen = Vec::new();
        while let Some(msg) = tokio::time::timeout(WAIT, rx.recv()).await.expect("the session to end") {
            assert_eq!((msg.generation, msg.session), (GEN, SESSION));
            seen.push(msg.body);
        }
        seen
    }

    fn commands(seen: &[Value]) -> Vec<String> {
        seen.iter().map(|m| m["command"].as_str().unwrap_or("").to_string()).collect()
    }

    /// Answers configuration requests as they come; returns each request up to and including `configurationDone`.
    async fn answer_configuration(adapter: &mut FakeAdapter) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let msg = adapter.next().await;
            match msg["command"].as_str() {
                Some("setBreakpoints") => {
                    let n = msg["arguments"]["breakpoints"].as_array().map_or(0, Vec::len);
                    let list: Vec<Value> = (0..n).map(|i| json!({"id": i + 1, "verified": true})).collect();
                    adapter.respond(&msg, json!({"breakpoints": list}));
                }
                Some("setExceptionBreakpoints") => adapter.respond(&msg, Value::Null),
                _ => {}
            }
            let done = msg["command"] == "configurationDone";
            seen.push(msg);
            if done {
                return seen;
            }
        }
    }

    async fn running(order: Order, c: Value) -> (DapClient, FakeAdapter, UnboundedReceiver<DapMsg>) {
        let (conn, mut adapter) = fake::connect(c, order);
        let (emit, mut rx) = collector();
        let client = DapClient::start(spec(&[]), conn, emit);
        answer_configuration(&mut adapter).await;
        until(&mut rx, |b| *b == DapBody::Phase(Phase::Running)).await;
        (client, adapter, rx)
    }

    #[tokio::test]
    async fn start_in_every_order() {
        for order in fake::ORDERS {
            let (conn, mut adapter) = fake::connect(caps(), order);
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[("/a.c", &[2, 4]), ("/b.c", &[0])]), conn, emit);

            // `launch` comes right after the initialize response. Under `LaunchDeferred` the fake has sent no
            // `initialized`, and under the first two orders no launch reply, so a client that waits for either
            // never gets this far and `next` panics after 5 s.
            let seen = answer_configuration(&mut adapter).await;
            assert_eq!(
                commands(&seen),
                ["initialize", "launch", "setBreakpoints", "setBreakpoints", "setExceptionBreakpoints", "configurationDone"],
                "{order:?}"
            );
            let seqs: Vec<i64> = seen.iter().map(|m| m["seq"].as_i64().unwrap()).collect();
            assert_eq!(seqs, [1, 2, 3, 4, 5, 6], "{order:?}");
            assert_eq!(seen[1]["arguments"], json!({"program": "/p"}), "{order:?}");
            assert_eq!(seen[2]["arguments"]["source"]["path"], "/a.c", "{order:?}");
            assert_eq!(seen[2]["arguments"]["breakpoints"], json!([{"line": 3}, {"line": 5}]), "{order:?}");
            assert_eq!(seen[3]["arguments"]["source"]["path"], "/b.c", "{order:?}");

            // The fake refuses a `configurationDone` it gets before `initialized`; that would be an `Error`, a stop, and
            // never `Running`, so reaching `Running` with no `Error` is the proof that none preceded it.
            let mut bodies = Vec::new();
            let is_bps = |b: &DapBody| matches!(b, DapBody::Breakpoints { .. });
            while !(bodies.contains(&DapBody::Phase(Phase::Running)) && bodies.iter().filter(|b| is_bps(b)).count() == 2) {
                bodies.push(next_body(&mut rx).await);
            }
            assert!(matches!(bodies[0], DapBody::Started { .. }), "{order:?}");

            client.send(Command::Stop);
            let terminate = adapter.recv("terminate").await;
            adapter.respond(&terminate, Value::Null);
            adapter.event("terminated", Value::Null);
            let disconnect = adapter.recv("disconnect").await;
            assert_eq!(disconnect["arguments"], json!({"terminateDebuggee": true}), "{order:?}");
            adapter.respond(&disconnect, Value::Null);
            bodies.extend(rest(&mut rx).await);

            let phases: Vec<Phase> = bodies.iter().filter_map(|b| if let DapBody::Phase(p) = b { Some(*p) } else { None }).collect();
            assert_eq!(phases, [Phase::Starting, Phase::Running, Phase::Stopping, Phase::Ended], "{order:?}");
            assert!(!bodies.iter().any(|b| matches!(b, DapBody::Error(_))), "{order:?}: {bodies:?}");
            assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: String::new() }), "{order:?}");
            adapter.closed().await;
        }
    }

    /// A test's own base directory for socket directories; the test removes it.
    fn socket_base(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("jetl-test-dap-sock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[tokio::test]
    async fn a_socket_session_runs_in_every_order() {
        for order in fake::ORDERS {
            let (listener, dir) = listen_local().unwrap();
            let path = dir.socket();
            let conn = accept_conn(listener, dir, None, Duration::from_secs(5), |_| panic!("the adapter dials at once"));
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[("/a.c", &[2, 4]), ("/b.c", &[0])]), conn, emit);
            let mut adapter = fake::dial(&path, caps(), order).await;

            let seen = answer_configuration(&mut adapter).await;
            assert_eq!(
                commands(&seen),
                ["initialize", "launch", "setBreakpoints", "setBreakpoints", "setExceptionBreakpoints", "configurationDone"],
                "{order:?}"
            );
            let mut bodies = Vec::new();
            let is_bps = |b: &DapBody| matches!(b, DapBody::Breakpoints { .. });
            while !(bodies.contains(&DapBody::Phase(Phase::Running)) && bodies.iter().filter(|b| is_bps(b)).count() == 2) {
                bodies.push(next_body(&mut rx).await);
            }
            assert!(matches!(bodies[0], DapBody::Started { .. }), "{order:?}");

            client.send(Command::Stop);
            let terminate = adapter.recv("terminate").await;
            adapter.respond(&terminate, Value::Null);
            adapter.event("terminated", Value::Null);
            let disconnect = adapter.recv("disconnect").await;
            adapter.respond(&disconnect, Value::Null);
            bodies.extend(rest(&mut rx).await);

            let phases: Vec<Phase> = bodies.iter().filter_map(|b| if let DapBody::Phase(p) = b { Some(*p) } else { None }).collect();
            assert_eq!(phases, [Phase::Starting, Phase::Running, Phase::Stopping, Phase::Ended], "{order:?}");
            assert!(!bodies.iter().any(|b| matches!(b, DapBody::Error(_))), "{order:?}: {bodies:?}");
            assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: String::new() }), "{order:?}");
            adapter.closed().await;
        }
    }

    #[tokio::test]
    async fn the_socket_dir_is_private_and_goes_after_the_accept() {
        let base = socket_base("private");
        let (listener, dir) = listen_in(std::slice::from_ref(&base)).unwrap();
        let (path, dir_path) = (dir.socket(), dir.dir().to_path_buf());
        assert_eq!(dir_path.parent(), Some(base.as_path()));
        assert_eq!(std::fs::metadata(&dir_path).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(path, dir_path.join("sock"));
        assert!(path.exists());

        let conn = accept_conn(listener, dir, None, Duration::from_secs(5), |_| panic!("the adapter dials at once"));
        let (emit, _rx) = collector();
        let _client = DapClient::start(spec(&[]), conn, emit);
        let mut adapter = fake::dial(&path, caps(), Order::LaunchDeferred).await;
        adapter.recv("initialize").await;
        assert!(!dir_path.exists(), "the directory goes at the accept");
        assert!(tokio::net::UnixStream::connect(&path).await.is_err(), "a second connection finds nothing");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn nobody_dialing_ends_the_session_after_the_wait() {
        let base = socket_base("nobody");
        let (listener, dir) = listen_in(std::slice::from_ref(&base)).unwrap();
        let dir_path = dir.dir().to_path_buf();
        let why: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
        let slot = Arc::clone(&why);
        let conn = accept_conn(listener, dir, None, Duration::from_millis(200), move |text| *slot.lock().unwrap() = Some(text));
        let (emit, mut rx) = collector();
        let _client = DapClient::start(spec(&[]), conn, emit);
        let bodies = tokio::time::timeout(Duration::from_secs(2), rest(&mut rx)).await.expect("the session ends well before INIT_TIMEOUT");
        assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }), "{bodies:?}");
        assert_eq!(why.lock().unwrap().as_deref(), Some("did not connect within 200ms"));
        assert!(!dir_path.exists(), "the directory goes after the wait");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn parse_address_reads_tcp_and_unix() {
        let tcp = |s: &str| Some(DialAddr::Tcp(s.into()));
        let unix = |s: &str| Some(DialAddr::Unix(PathBuf::from(s)));
        assert_eq!(parse_address("127.0.0.1:4711"), tcp("127.0.0.1:4711"));
        assert_eq!(parse_address("localhost:9"), tcp("localhost:9"));
        assert_eq!(parse_address("[::1]:4711"), tcp("[::1]:4711"));
        assert_eq!(parse_address("[127.0.0.1]:4711"), tcp("127.0.0.1:4711"));
        assert_eq!(parse_address("unix:/tmp/a.sock"), unix("/tmp/a.sock"));
        assert_eq!(parse_address("/tmp/a.sock"), unix("/tmp/a.sock"));
        for bad in ["", "host", "host:", ":80", "host:x", "host:70000", "host:0", "unix:rel", "rel/a.sock", "a b:1"] {
            assert_eq!(parse_address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn parse_listening_reads_the_known_adapters() {
        let tcp = |s: &str| Some(DialAddr::Tcp(s.into()));
        let unix = |s: &str| Some(DialAddr::Unix(PathBuf::from(s)));
        let cases = [
            ("Debug server listening at 127.0.0.1:33469", tcp("127.0.0.1:33469")),
            ("Debug server listening at /tmp/x.sock", unix("/tmp/x.sock")),
            ("DAP server listening at: 127.0.0.1:4711", tcp("127.0.0.1:4711")),
            ("Listening for: connection://[127.0.0.1]:4711", tcp("127.0.0.1:4711")),
            ("Listening for: unix-connect:///tmp/l.sock", unix("/tmp/l.sock")),
            ("2026/11/16 13:21:13 socat[2033658] N listening on AF=2 127.0.0.1:35001", tcp("127.0.0.1:35001")),
            ("Listening for:", None),
            ("Debug server listening", None),
            ("connected to 127.0.0.1:1", None),
        ];
        for (line, want) in cases {
            assert_eq!(parse_listening(line), want, "{line:?}");
        }
    }

    /// A port that refuses connections until `listen` is called on the returned socket, and that no other socket can
    /// bind while the socket lives (no SO_REUSEADDR). Keep it alive for as long as the port must stay dead.
    fn reserved_port() -> tokio::net::TcpSocket {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        socket
    }

    /// Writes `ping` into `conn`, reads it on `server`, answers `pong` and reads that from `conn`.
    async fn ping_pong(conn: &mut Conn, server: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
        use tokio::io::AsyncReadExt;
        conn.writer.write_all(b"ping").await.unwrap();
        conn.writer.flush().await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(WAIT, server.read_exact(&mut buf)).await.expect("ping in time").unwrap();
        assert_eq!(&buf, b"ping");
        server.write_all(b"pong").await.unwrap();
        tokio::time::timeout(WAIT, conn.reader.read_exact(&mut buf)).await.expect("pong in time").unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn dial_conn_reaches_a_tcp_listener_bound_late() {
        let socket = reserved_port();
        let addr = socket.local_addr().unwrap().to_string();
        let (tx, rx) = oneshot::channel();
        let resolved = ListenAddr::default();
        let mut conn = dial_conn(rx, None, WAIT, resolved.clone(), |t| panic!("{t}"));
        tx.send(DialAddr::Tcp(addr.clone())).unwrap();
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let listener = socket.listen(1).unwrap();
            listener.accept().await.unwrap().0
        });
        let mut accepted = tokio::time::timeout(WAIT, server).await.expect("the bridge dials the listener once it is up").unwrap();
        ping_pong(&mut conn, &mut accepted).await;
        assert_eq!(resolved.get(), Some(&DialAddr::Tcp(addr)));
    }

    #[tokio::test]
    async fn dial_conn_reaches_a_unix_listener_bound_late() {
        let base = socket_base("dial-unix");
        let path = base.join("late.sock");
        let (tx, rx) = oneshot::channel();
        let resolved = ListenAddr::default();
        let mut conn = dial_conn(rx, None, WAIT, resolved.clone(), |t| panic!("{t}"));
        tx.send(DialAddr::Unix(path.clone())).unwrap();
        let bind = path.clone();
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let listener = UnixListener::bind(bind).unwrap();
            listener.accept().await.unwrap().0
        });
        let mut accepted = tokio::time::timeout(WAIT, server).await.expect("the bridge dials the listener once it is up").unwrap();
        ping_pong(&mut conn, &mut accepted).await;
        assert_eq!(resolved.get(), Some(&DialAddr::Unix(path)));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_dialed_session_runs_in_every_order() {
        for order in fake::ORDERS {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let (tx, rx) = oneshot::channel();
            tx.send(DialAddr::Tcp(addr)).unwrap();
            let conn = dial_conn(rx, None, WAIT, ListenAddr::default(), |t| panic!("{t}"));
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[("/a.c", &[2])]), conn, emit);
            let (stream, _) = tokio::time::timeout(WAIT, listener.accept()).await.expect("the client dials in time").unwrap();
            let mut adapter = fake::over_stream(stream, caps(), order);

            let seen = answer_configuration(&mut adapter).await;
            assert_eq!(
                commands(&seen),
                ["initialize", "launch", "setBreakpoints", "setExceptionBreakpoints", "configurationDone"],
                "{order:?}"
            );
            let mut bodies = Vec::new();
            while !bodies.contains(&DapBody::Phase(Phase::Running)) {
                bodies.push(next_body(&mut rx).await);
            }

            client.send(Command::Stop);
            let terminate = adapter.recv("terminate").await;
            adapter.respond(&terminate, Value::Null);
            adapter.event("terminated", Value::Null);
            let disconnect = adapter.recv("disconnect").await;
            adapter.respond(&disconnect, Value::Null);
            bodies.extend(rest(&mut rx).await);
            assert!(!bodies.iter().any(|b| matches!(b, DapBody::Error(_))), "{order:?}: {bodies:?}");
            assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: String::new() }), "{order:?}");
            adapter.closed().await;
        }
    }

    /// An `on_fail` that sends its text.
    fn failure() -> (impl FnOnce(String) + Send + 'static, UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (move |t| drop(tx.send(t)), rx)
    }

    #[tokio::test]
    async fn no_address_within_the_wait_ends_the_session() {
        let (_tx, rx) = oneshot::channel();
        let (on_fail, mut failed) = failure();
        let resolved = ListenAddr::default();
        let conn = dial_conn(rx, None, Duration::from_millis(200), resolved.clone(), on_fail);
        let (emit, mut reports) = collector();
        let _client = DapClient::start(spec(&[]), conn, emit);
        let bodies =
            tokio::time::timeout(Duration::from_secs(2), rest(&mut reports)).await.expect("the session ends well before INIT_TIMEOUT");
        assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }), "{bodies:?}");
        assert_eq!(failed.try_recv().unwrap(), "printed no address to connect to within 200ms");
        assert_eq!(resolved.get(), None);
    }

    #[tokio::test]
    async fn a_dropped_sender_fails_at_once() {
        let (tx, rx) = oneshot::channel();
        drop(tx);
        let (on_fail, mut failed) = failure();
        let _conn = dial_conn(rx, None, Duration::from_secs(5), ListenAddr::default(), on_fail);
        let text = tokio::time::timeout(Duration::from_secs(1), failed.recv()).await.expect("no waiting out the wait").unwrap();
        assert_eq!(text, "printed no address to connect to within 5s");
    }

    #[tokio::test]
    async fn no_listener_within_the_wait_ends_the_session() {
        let base = socket_base("dial-none");
        let path = base.join("none.sock");
        let (tx, rx) = oneshot::channel();
        tx.send(DialAddr::Unix(path.clone())).unwrap();
        let (on_fail, mut failed) = failure();
        let started = Instant::now();
        let conn = dial_conn(rx, None, Duration::from_millis(300), ListenAddr::default(), on_fail);
        let (emit, mut reports) = collector();
        let _client = DapClient::start(spec(&[]), conn, emit);
        let bodies =
            tokio::time::timeout(Duration::from_secs(2), rest(&mut reports)).await.expect("the session ends well before INIT_TIMEOUT");
        assert_eq!(bodies.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }), "{bodies:?}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(failed.try_recv().unwrap(), format!("did not accept a connection at {} within 300ms", path.display()));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_too_long_base_falls_back() {
        let short = socket_base("fallback");
        let long = PathBuf::from(format!("/tmp/{}", "a".repeat(115)));
        assert_eq!(long.as_os_str().len(), 120);
        let (_listener, dir) = listen_in(&[long.clone(), short.clone()]).unwrap();
        assert_eq!(dir.dir().parent(), Some(short.as_path()));
        let err = listen_in(std::slice::from_ref(&long)).unwrap_err();
        assert!(err.to_string().starts_with("no directory for the debug socket:"), "{err}");
        assert!(!long.exists(), "nothing is created under a base that is too long");
        drop(dir);
        std::fs::remove_dir_all(&short).unwrap();
    }

    #[tokio::test]
    async fn a_missing_base_falls_back_and_the_last_error_names_the_directory() {
        let short = socket_base("missing");
        let missing = PathBuf::from(format!("/tmp/jetl-missing-{}/run", std::process::id()));
        let (_listener, dir) = listen_in(&[missing.clone(), short.clone()]).unwrap();
        assert_eq!(dir.dir().parent(), Some(short.as_path()));
        let err = listen_in(std::slice::from_ref(&missing)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
        assert!(err.to_string().contains(missing.to_str().unwrap()), "{err}");
        drop(dir);
        std::fs::remove_dir_all(&short).unwrap();
    }

    #[tokio::test]
    async fn an_unwritable_base_falls_back() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes anywhere
        }
        let short = socket_base("unwritable-ok");
        let locked = socket_base("unwritable");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = listen_in(&[locked.clone(), short.clone()]);
        let err = listen_in(std::slice::from_ref(&locked)).unwrap_err();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (_listener, dir) = result.unwrap();
        assert_eq!(dir.dir().parent(), Some(short.as_path()));
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert!(err.to_string().contains(locked.to_str().unwrap()), "{err}");
        drop(dir);
        std::fs::remove_dir_all(&short).unwrap();
        std::fs::remove_dir_all(&locked).unwrap();
    }

    #[test]
    fn socket_bases_prefer_the_runtime_dir() {
        let tmp = std::env::temp_dir();
        assert_eq!(socket_bases(Some("/run/user/1".into())), [PathBuf::from("/run/user/1"), tmp.clone()]);
        assert_eq!(socket_bases(None), std::slice::from_ref(&tmp));
        assert_eq!(socket_bases(Some("".into())), std::slice::from_ref(&tmp));
        assert_eq!(socket_bases(Some("rel".into())), std::slice::from_ref(&tmp));
    }

    #[tokio::test]
    async fn not_capable_of_configuration_done_runs_in_every_order() {
        for order in fake::ORDERS {
            let (conn, mut adapter) = fake::connect(json!({}), order);
            let (emit, mut rx) = collector();
            let _client = DapClient::start(spec(&[]), conn, emit);
            let mut seen = Vec::new();
            loop {
                let msg = adapter.next().await;
                if msg["command"] == "setExceptionBreakpoints" {
                    assert_eq!(msg["arguments"], json!({"filters": []}), "{order:?}");
                    adapter.respond(&msg, Value::Null);
                    seen.push(msg);
                    break;
                }
                seen.push(msg);
            }
            until(&mut rx, |b| *b == DapBody::Phase(Phase::Running)).await;
            assert!(!commands(&seen).contains(&"configurationDone".to_string()), "{order:?}");
            assert_eq!(commands(&seen).last().map(String::as_str), Some("setExceptionBreakpoints"), "{order:?}");
        }
    }

    #[tokio::test]
    async fn commands_and_events_go_through() {
        let (client, mut adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        adapter.event("stopped", json!({"reason": "breakpoint", "threadId": 1}));
        let stopped = until(&mut rx, |b| matches!(b, DapBody::Stopped { .. })).await.pop().unwrap();
        assert!(matches!(&stopped, DapBody::Stopped { epoch: 1, event } if event.reason == "breakpoint"), "{stopped:?}");

        let tag = DapTag { epoch: 1, kind: TagKind::Threads };
        client.send(Command::Request { command: "threads".into(), arguments: Value::Null, tag: tag.clone() });
        let threads = adapter.recv("threads").await;
        adapter.respond(&threads, json!({"threads": [{"id": 1, "name": "t"}]}));
        let answer = until(&mut rx, |b| matches!(b, DapBody::Response { .. })).await.pop().unwrap();
        assert_eq!(answer, DapBody::Response { tag, result: Ok(json!({"threads": [{"id": 1, "name": "t"}]})) });

        client.send(Command::SetBreakpoints { source: PathBuf::from("/x.c"), breakpoints: vec![SourceBreakpoint::at(4)], modified: false });
        let bps = adapter.recv("setBreakpoints").await;
        assert_eq!(bps["arguments"]["breakpoints"], json!([{"line": 5}]));
        assert_eq!(bps["arguments"]["source"]["path"], "/x.c");

        client.send(Command::Resume { kind: ResumeKind::Next, thread: 1 });
        let next = adapter.recv("next").await;
        assert_eq!(next["arguments"]["threadId"], 1);
        assert_eq!(until(&mut rx, |b| matches!(b, DapBody::Running { .. })).await.pop(), Some(DapBody::Running { epoch: 2 }));

        adapter.event("output", json!({"category": "stdout", "output": "hi\n"}));
        let out = until(&mut rx, |b| matches!(b, DapBody::Output(_))).await.pop();
        assert!(matches!(out, Some(DapBody::Output(o)) if o.output == "hi\n"));
        adapter.event("exited", json!({"exitCode": 3}));
        assert_eq!(until(&mut rx, |b| matches!(b, DapBody::Exited(_))).await.pop(), Some(DapBody::Exited(3)));
    }

    #[tokio::test]
    async fn reverse_request_is_answered() {
        let (_client, mut adapter, _rx) = running(Order::InitializedFirst, caps()).await;
        let seq = adapter.request("runInTerminal", json!({}));
        let answer = adapter.response_to(seq).await;
        assert_eq!((answer["success"].as_bool(), answer["message"].as_str()), (Some(false), Some("not supported")));
        // One counter serves requests and answers: `running` sent four requests, so this answer is the fifth.
        assert_eq!(answer["seq"], 5, "{answer}");
    }

    #[tokio::test]
    async fn unparsable_frames_are_skipped() {
        let (_client, adapter, mut rx) = running(Order::InitializedFirst, caps()).await;
        adapter.raw(json!({"type": "bogus"}));
        adapter.raw(json!({"seq": 1}));
        adapter.event("output", json!({"output": "still here"}));
        assert!(matches!(next_body(&mut rx).await, DapBody::Output(_)));
    }

    #[tokio::test]
    async fn broken_frame_ends_the_session() {
        let (client_end, adapter_end) = tokio::io::duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_end);
        let (_adapter_read, mut adapter_write) = tokio::io::split(adapter_end);
        let conn = Conn { reader: Box::new(client_read), writer: Box::new(client_write), child: None };
        let (emit, mut rx) = collector();
        let _client = DapClient::start(spec(&[]), conn, emit);
        adapter_write.write_all(b"Content-Length: x\r\n\r\n").await.unwrap();
        assert_eq!(rest(&mut rx).await, [DapBody::Phase(Phase::Ended), DapBody::Ended { reason: "adapter exited".into() }]);
    }

    #[tokio::test]
    async fn eof_ends_the_session() {
        let (_client, mut adapter, mut rx) = running(Order::LaunchEarly, caps()).await;
        adapter.close();
        assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }));
        adapter.closed().await;
    }

    #[tokio::test]
    async fn eof_after_stop_is_a_normal_end() {
        let (client, mut adapter, mut rx) = running(Order::LaunchEarly, caps()).await;
        client.send(Command::Stop);
        adapter.recv("terminate").await;
        adapter.close();
        assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: String::new() }));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_against_a_silent_adapter_resolves_within_its_bound() {
        let (client, mut adapter, mut rx) = running(Order::InitializedFirst, caps()).await;
        let started = tokio::time::Instant::now();
        let stop = tokio::spawn(client.shutdown());
        adapter.recv("terminate").await;
        adapter.recv("disconnect").await;
        stop.await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed >= 2 * STOP_STAGE, "{elapsed:?}");
        assert!(elapsed < SHUTDOWN_LIMIT + Duration::from_secs(1), "{elapsed:?}");
        // The machine ended it, not `SHUTDOWN_LIMIT`: that path closes the driver with no `Ended`.
        assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: String::new() }));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_with_a_cooperating_adapter_is_quick() {
        let (client, mut adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        let started = tokio::time::Instant::now();
        let stop = tokio::spawn(client.shutdown());
        let terminate = adapter.recv("terminate").await;
        adapter.respond(&terminate, Value::Null);
        adapter.event("terminated", Value::Null);
        let disconnect = adapter.recv("disconnect").await;
        adapter.respond(&disconnect, Value::Null);
        stop.await.unwrap();
        assert!(started.elapsed() < STOP_STAGE, "{:?}", started.elapsed());
        assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: String::new() }));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_after_the_end_resolves_at_once() {
        let (client, adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        adapter.close();
        rest(&mut rx).await;
        assert!(tokio::time::timeout(Duration::from_secs(1), client.shutdown()).await.is_ok());
    }

    #[tokio::test]
    async fn dropping_an_unpolled_shutdown_ends_the_driver() {
        let (client, mut adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        drop(client.shutdown());
        assert_eq!(rest(&mut rx).await, []);
        adapter.closed().await;
    }

    #[tokio::test]
    async fn a_command_queued_before_the_drop_is_not_acted_on() {
        let (client, mut adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        client.send(Command::Stop);
        drop(client);
        assert_eq!(rest(&mut rx).await, []);
        adapter.closed().await;
    }

    #[tokio::test]
    async fn drop_ends_the_driver_silently() {
        let (client, mut adapter, mut rx) = running(Order::LaunchDeferred, caps()).await;
        drop(client);
        assert_eq!(rest(&mut rx).await, []);
        adapter.closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_in_the_driver_reports_the_end() {
        let (conn, mut adapter) = fake::connect(caps(), Order::LaunchDeferred);
        let (emit, mut rx) = panics_on_output();
        let client = DapClient::start(spec(&[]), conn, emit);
        answer_configuration(&mut adapter).await;
        until(&mut rx, |b| *b == DapBody::Phase(Phase::Running)).await;
        adapter.event("output", json!({"output": "x"}));
        let seen = rest(&mut rx).await;
        assert!(matches!(seen[0], DapBody::Output(_)), "{seen:?}");
        assert_eq!(seen[1..], [DapBody::Phase(Phase::Ended), DapBody::Ended { reason: DRIVER_PANIC.into() }]);
        adapter.closed().await;
        // A dead driver does not hold up a quit.
        assert!(tokio::time::timeout(Duration::from_secs(1), client.shutdown()).await.is_ok());
    }

    #[tokio::test]
    async fn nothing_is_reported_once_the_handle_is_gone() {
        let (conn, mut adapter) = fake::connect(caps(), Order::LaunchDeferred);
        let (send, mut rx) = collector();
        let handle: Arc<std::sync::Mutex<Option<DapClient>>> = Arc::default();
        let held = Arc::clone(&handle);
        let emit = move |m: DapMsg| {
            let output = matches!(m.body, DapBody::Output(_));
            send(m);
            if output {
                drop(held.lock().unwrap().take());
            }
        };
        *handle.lock().unwrap() = Some(DapClient::start(spec(&[]), conn, emit));
        answer_configuration(&mut adapter).await;
        until(&mut rx, |b| *b == DapBody::Phase(Phase::Running)).await;
        for i in 0..64 {
            adapter.event("output", json!({"category": "console", "output": format!("{i}\n")}));
        }
        let seen = rest(&mut rx).await;
        assert_eq!(seen.len(), 1, "{seen:?}");
    }

    #[tokio::test]
    async fn pid_is_none_in_process() {
        let (client, _adapter, _rx) = running(Order::LaunchDeferred, caps()).await;
        assert_eq!(client.pid(), None);
    }

    #[tokio::test]
    async fn emit_needs_only_send() {
        let (conn, _adapter) = fake::connect(caps(), Order::LaunchDeferred);
        let n = Cell::new(0);
        let _client = DapClient::start(spec(&[]), conn, move |_| n.set(n.get() + 1));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[cfg(target_os = "linux")]
    mod process {
        use std::path::Path;

        use super::*;
        use crate::lsp::client::{spawn_process, spawn_tied_to_thread};

        fn sh(script: &str, args: &[&str]) -> Conn {
            let mut argv: Vec<String> = ["sh", "-c", script].map(String::from).to_vec();
            argv.extend(args.iter().map(|a| a.to_string()));
            spawn_process("test", &argv, Path::new("/tmp")).expect("sh starts")
        }

        fn frame(msg: &Value) -> String {
            let body = msg.to_string();
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        }

        /// Processes of group `pgid` that still run. A zombie does not count: it only waits for a reaper.
        fn group_members(pgid: u32) -> usize {
            let Ok(dir) = std::fs::read_dir("/proc") else { return 0 };
            dir.flatten()
                .filter(|e| e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
                .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
                .filter(|stat| {
                    // `pid (comm) state ppid pgrp ...`; comm can hold spaces and parentheses.
                    let Some((_, rest)) = stat.rsplit_once(')') else { return false };
                    let mut f = rest.split_whitespace();
                    let (state, _ppid, pgrp) = (f.next(), f.next(), f.next());
                    !matches!(state, Some("Z" | "X")) && pgrp.and_then(|p| p.parse::<u32>().ok()) == Some(pgid)
                })
                .count()
        }

        async fn members_at_least(pgid: u32, n: usize) {
            let deadline = std::time::Instant::now() + WAIT;
            while group_members(pgid) < n {
                assert!(std::time::Instant::now() < deadline, "group {pgid} never had {n} members");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn group_gone(pgid: u32) {
            let deadline = std::time::Instant::now() + WAIT;
            while group_members(pgid) > 0 {
                assert!(std::time::Instant::now() < deadline, "group {pgid} still runs");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        fn members_at_least_blocking(pgid: u32, n: usize) {
            let deadline = std::time::Instant::now() + WAIT;
            while group_members(pgid) < n {
                assert!(std::time::Instant::now() < deadline, "group {pgid} never had {n} members");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn group_gone_blocking(pgid: u32) {
            let deadline = std::time::Instant::now() + WAIT;
            while group_members(pgid) > 0 {
                assert!(std::time::Instant::now() < deadline, "group {pgid} still runs");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
        }

        fn ended(reason: &str) -> [DapBody; 2] {
            [DapBody::Phase(Phase::Ended), DapBody::Ended { reason: reason.into() }]
        }

        #[tokio::test]
        async fn child_exit_ends_the_session() {
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[]), sh("exit 3", &[]), emit);
            let bodies = rest(&mut rx).await;
            assert_eq!(bodies, ended("adapter exited"));
            assert_eq!(client.pid(), None);
        }

        #[tokio::test]
        async fn a_panic_in_the_driver_kills_the_group() {
            let out = frame(&json!({"seq": 1, "type": "event", "event": "output", "body": {"output": "x"}}));
            let (emit, mut rx) = panics_on_output();
            let client = DapClient::start(spec(&[]), sh(r#"printf %s "$0"; sleep 100 & sleep 100"#, &[&out]), emit);
            let pgid = client.pid().unwrap();
            let seen = rest(&mut rx).await;
            assert!(seen.ends_with(&ended(DRIVER_PANIC)), "{seen:?}");
            group_gone(pgid).await;
            assert_eq!(client.pid(), None);
        }

        #[tokio::test]
        async fn frames_written_before_the_exit_are_not_lost() {
            let mut frames = String::new();
            for i in 0..200 {
                frames += &frame(&json!({"seq": i + 1, "type": "event", "event": "output", "body": {"output": i.to_string()}}));
            }
            frames += &frame(&json!({"seq": 201, "type": "event", "event": "exited", "body": {"exitCode": 7}}));
            let (emit, mut rx) = collector();
            let _client = DapClient::start(spec(&[]), sh(r#"printf %s "$0"; exit 0"#, &[&frames]), emit);
            let bodies = rest(&mut rx).await;
            let outputs: Vec<String> =
                bodies.iter().filter_map(|b| if let DapBody::Output(o) = b { Some(o.output.clone()) } else { None }).collect();
            let want: Vec<String> = (0..200).map(|i| i.to_string()).collect();
            assert_eq!(outputs, want);
            let n = bodies.len();
            assert_eq!(bodies[n - 3], DapBody::Exited(7), "{:?}", &bodies[n.saturating_sub(5)..]);
            assert_eq!(bodies[n - 2..], ended("adapter exited"));
        }

        #[tokio::test]
        async fn child_exit_kills_a_survivor_holding_stdout() {
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[]), sh("sleep 100 & sleep 0.2; exit 0", &[]), emit);
            let pgid = client.pid().unwrap();
            assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }));
            group_gone(pgid).await;
        }

        #[tokio::test]
        async fn child_exit_with_an_outsider_holding_stdout_ends_by_the_deadline() {
            let (emit, mut rx) = collector();
            let _client = DapClient::start(spec(&[]), sh("setsid sleep 20 & sleep 0.2; exit 0", &[]), emit);
            assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: "adapter exited".into() }));
        }

        #[tokio::test]
        async fn eof_with_a_live_adapter_kills_the_group() {
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[]), sh("exec 1>&-; sleep 100 & sleep 100", &[]), emit);
            let pgid = client.pid().unwrap();
            assert_eq!(rest(&mut rx).await, ended("adapter exited"));
            group_gone(pgid).await;
            assert_eq!(client.pid(), None);
        }

        #[tokio::test]
        async fn drop_kills_the_group() {
            let (emit, _rx) = collector();
            let client = DapClient::start(spec(&[]), sh("sleep 100 & sleep 100", &[]), emit);
            let pgid = client.pid().unwrap();
            members_at_least(pgid, 2).await;
            drop(client);
            group_gone(pgid).await;
        }

        #[tokio::test]
        async fn stop_in_initializing_kills_the_group() {
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[]), sh("sleep 100 & sleep 100", &[]), emit);
            let pgid = client.pid().unwrap();
            members_at_least(pgid, 2).await;
            client.send(Command::Stop);
            assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: String::new() }));
            group_gone(pgid).await;
        }

        #[tokio::test]
        async fn shutdown_kills_a_process_that_never_answers() {
            let reply =
                frame(&json!({"seq": 1, "type": "response", "request_seq": 1, "success": true, "command": "initialize", "body": {}}));
            let (emit, mut rx) = collector();
            let client = DapClient::start(spec(&[]), sh(r#"printf %s "$0"; sleep 100 & sleep 100"#, &[&reply]), emit);
            let pgid = client.pid().unwrap();
            until(&mut rx, |b| *b == DapBody::Phase(Phase::Starting)).await;
            members_at_least(pgid, 2).await;
            let started = std::time::Instant::now();
            client.shutdown().await;
            assert!(started.elapsed() >= STOP_STAGE, "{:?}", started.elapsed());
            group_gone(pgid).await;
            assert_eq!(rest(&mut rx).await.last(), Some(&DapBody::Ended { reason: String::new() }));
        }

        /// The handle's `Drop` kills on the caller's thread, with nothing driving the runtime: an App dropped just before
        /// the process exits must not depend on the driver being scheduled.
        #[test]
        fn drop_kills_at_once_with_no_driver_running() {
            let rt = runtime();
            let client = rt.block_on(async { DapClient::start(spec(&[]), sh("sleep 100 & sleep 100", &[]), |_| {}) });
            let pgid = client.pid().unwrap();
            members_at_least_blocking(pgid, 2);
            drop(client); // `rt` is not running here
            group_gone_blocking(pgid);
        }

        /// The driver's own `Drop`: the runtime going away cancels the task, and `kill_on_drop` reaches the leader only.
        #[test]
        fn runtime_shutdown_kills_the_group() {
            let rt = runtime();
            let client = rt.block_on(async {
                let client = DapClient::start(spec(&[]), sh("sleep 100 & sleep 100", &[]), |_| {});
                tokio::time::sleep(Duration::from_millis(50)).await;
                client
            });
            let pgid = client.pid().unwrap();
            members_at_least_blocking(pgid, 2);
            drop(rt); // `client` is still alive
            group_gone_blocking(pgid);
            assert_eq!(client.pid(), None);
        }

        type Spawn = fn(&str, &[String], &Path) -> std::io::Result<Conn>;

        /// Starts `sleep` from a thread of its own, stops it (as a `kill -STOP` of the adapter does), and returns its pid
        /// and what ends the thread. A process's death is out of a test's reach, and the kernel's rule is about the thread that
        /// forked: its end stands for jetl's death. The handle is leaked: its `kill_on_drop` is not what this is about.
        fn stopped_child_of_a_thread(spawn: Spawn) -> (u32, std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
            let (pid_tx, pid_rx) = std::sync::mpsc::channel();
            let (end, ended) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                let rt = runtime();
                let _in_runtime = rt.enter();
                let argv: Vec<String> = ["sleep", "100"].map(String::from).to_vec();
                let conn = spawn("test", &argv, Path::new("/tmp")).expect("sleep starts");
                pid_tx.send(conn.child.as_ref().and_then(|c| c.id()).unwrap()).unwrap();
                std::mem::forget(conn);
                let _ = ended.recv();
            });
            let pid = pid_rx.recv().unwrap();
            members_at_least_blocking(pid, 1);
            // SAFETY: `kill` takes plain integers, and this is a child that has not been reaped, so the pid is its own.
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) }, 0);
            (pid, end, thread)
        }

        #[test]
        fn a_tied_child_lives_with_its_thread_and_dies_with_it_even_stopped() {
            let (pid, end, thread) = stopped_child_of_a_thread(spawn_tied_to_thread);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(group_members(pid), 1, "the thread still runs");
            drop(end);
            thread.join().unwrap();
            group_gone_blocking(pid);
        }

        #[test]
        fn an_untied_child_outlives_its_thread() {
            let (pid, end, thread) = stopped_child_of_a_thread(spawn_process);
            drop(end);
            thread.join().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(group_members(pid), 1, "only `spawn_tied_to_thread` ties a child");
            kill_group(pid);
            group_gone_blocking(pid);
        }
    }
}
